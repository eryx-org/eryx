//! Object stores that are plugins: WebAssembly components that export
//! `eryx:object-store/objects` (`wit/object-store.wit`).
//!
//! A plugin moves bytes to and from its store over `wasi:http`. Everything
//! else stays here: which objects to fetch or store, checking each fetched
//! object against its hash, the cache, and where the plugin may connect. A
//! plugin gets an empty WASI context (no files, no sockets, no environment)
//! and the HTTP its [`PluginPolicy`] allows, sent by the host.
//!
//! What a plugin says (a refusal, an object's failure) reaches the client
//! and the server's log, so it is cut to one short line here.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use http_body_util::BodyExt as _;
use tokio::sync::{mpsc, oneshot};
use wasmtime::component::{Accessor, Component, Linker, ResourceAny, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView};

use crate::objects::{Hash, ObjectError, ObjectStore};

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit/object-store.wit",
        world: "store-plugin",
        // `open` is called from outside a run, with the store itself.
        exports: { default: async },
    });
}

use bindings::exports::eryx::object_store::objects as wit;

/// How often a plugin's engine ticks: how soon a call that never yields is
/// stopped after its time is up.
const TICK: Duration = Duration::from_millis(10);

/// The interface packages a plugin may import. Anything else (files,
/// sockets) and it isn't started.
const IMPORTS: [&str; 4] = ["wasi:cli/", "wasi:clocks/", "wasi:random/", "wasi:http/"];

/// The most a plugin's message may hold, in bytes: one line of it.
const MAX_MESSAGE: usize = 512;

/// Which addresses a plugin's requests may go to.
#[derive(Clone)]
pub struct AddressFilter(pub Arc<dyn Fn(IpAddr) -> bool + Send + Sync>);

impl std::fmt::Debug for AddressFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AddressFilter")
    }
}

/// What a plugin may do.
#[derive(Debug, Clone)]
pub struct PluginPolicy {
    /// The hosts a plugin may make requests of: a name (`s3.amazonaws.com`),
    /// or `*.` and a suffix (`*.amazonaws.com`). Empty: any host.
    pub allowed_hosts: Vec<String>,
    /// The addresses a request may go to, checked on every address a host
    /// resolves to and on a host that is an address. `None`: any.
    pub addresses: Option<AddressFilter>,
    /// Most bytes in one response's body.
    pub max_response_bytes: usize,
    /// Most memory one instance may use.
    pub max_memory: usize,
    /// Longest one call into the plugin may take, its requests included.
    pub call_timeout: Duration,
}

impl Default for PluginPolicy {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            addresses: None,
            max_response_bytes: 64 << 20,
            max_memory: 256 << 20,
            call_timeout: Duration::from_secs(120),
        }
    }
}

impl PluginPolicy {
    fn allows(&self, host: &str) -> bool {
        self.allowed_hosts.is_empty()
            || self
                .allowed_hosts
                .iter()
                .any(|allowed| match allowed.strip_prefix("*.") {
                    Some(suffix) => host
                        .strip_suffix(suffix)
                        .is_some_and(|sub| sub.ends_with('.') && sub.len() > 1),
                    None => host.eq_ignore_ascii_case(allowed),
                })
    }

    fn allows_address(&self, ip: IpAddr) -> bool {
        self.addresses.as_ref().is_none_or(|filter| (filter.0)(ip))
    }
}

/// When each call into an instance must be done by. A call that waits on
/// a request is stopped by its timeout; one that computes and never yields
/// to the runtime is stopped by the engine's tick, which checks this.
#[derive(Default)]
struct Deadlines(Mutex<(u64, HashMap<u64, Instant>)>);

impl Deadlines {
    /// A call starts, with `timeout` to run: its id.
    fn start(&self, timeout: Duration) -> u64 {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (next, calls) = &mut *guard;
        *next += 1;
        calls.insert(*next, Instant::now() + timeout);
        *next
    }

    fn end(&self, id: u64) {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.1.remove(&id);
    }

    /// Whether a call has run past its time.
    fn passed(&self) -> bool {
        let guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        guard.1.values().any(|deadline| *deadline < now)
    }
}

/// Why a plugin's store could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// The plugin refused the config: the client's to fix.
    #[error("{0}")]
    Refused(String),
    /// The plugin failed: it trapped, or took too long.
    #[error("{0}")]
    Failed(String),
}

/// What a plugin said, as it may be passed on: its first line, without
/// control characters, cut to [`MAX_MESSAGE`] bytes.
fn words(message: &str) -> String {
    let line = message.lines().next().unwrap_or_default();
    let mut out: String = line.chars().filter(|c| !c.is_control()).collect();
    if out.len() > MAX_MESSAGE {
        let mut end = MAX_MESSAGE;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push('…');
    }
    out
}

/// What a plugin's failure reads as: that it took too long, or the trap
/// (not wasmtime's backtrace, whose first line says nothing).
fn trapped(e: &wasmtime::Error) -> String {
    match e.downcast_ref::<wasmtime::Trap>() {
        Some(wasmtime::Trap::Interrupt) => "the store plugin took too long".to_string(),
        Some(trap) => words(&format!("the store plugin trapped: {trap}")),
        None => words(&format!("the store plugin: {}", e.root_cause())),
    }
}

/// What a resolver's refusal of every address a host has reads as, so the
/// gate can tell it from a failure to connect.
#[derive(Debug, thiserror::Error)]
#[error("no address the store plugin may reach")]
struct AddressRefused;

/// Resolves a plugin's hosts, and keeps only the addresses its policy
/// allows: reqwest connects to nothing else.
struct Resolver(Arc<PluginPolicy>);

impl reqwest::dns::Resolve for Resolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = Arc::clone(&self.0);
        Box::pin(async move {
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| policy.allows_address(address.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(Box::new(AddressRefused) as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// An object-store plugin, compiled: shared by every store opened with it.
#[derive(Clone)]
pub struct StorePlugin {
    engine: Engine,
    pre: bindings::StorePluginPre<State>,
    client: reqwest::Client,
    policy: Arc<PluginPolicy>,
}

impl std::fmt::Debug for StorePlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorePlugin")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl StorePlugin {
    /// Compile a plugin from its component's bytes. Its requests are sent
    /// with a client made from `client` (timeouts, TLS), which follows no
    /// redirect and resolves hosts to the addresses the policy allows.
    ///
    /// # Errors
    ///
    /// If the bytes are not a component, it doesn't export
    /// `eryx:object-store/objects`, it imports anything but `wasi:cli`,
    /// `wasi:clocks`, `wasi:random` and `wasi:http`, or the client can't be
    /// made.
    pub fn new(
        component: &[u8],
        client: reqwest::ClientBuilder,
        policy: PluginPolicy,
    ) -> wasmtime::Result<Self> {
        let policy = Arc::new(policy);
        let client = client
            // A redirect would lead past the policy's hosts.
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(Resolver(Arc::clone(&policy))))
            .build()?;
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        config.epoch_interruption(true);
        let engine = Engine::new(&config)?;
        let component = Component::new(&engine, component)?;
        for (name, _) in component.component_type().imports(&engine) {
            if !IMPORTS.iter().any(|allowed| name.starts_with(allowed)) {
                wasmtime::bail!("the plugin imports {name}, which a store plugin isn't given");
            }
        }
        let mut linker = Linker::<State>::new(&engine);
        wasmtime_wasi::p3::add_to_linker(&mut linker)?;
        wasmtime_wasi_http::p3::add_to_linker(&mut linker)?;
        let pre = bindings::StorePluginPre::new(linker.instantiate_pre(&component)?)?;

        let weak = engine.weak();
        std::thread::Builder::new()
            .name("eryx-store-plugin".to_string())
            .spawn(move || {
                while let Some(engine) = weak.upgrade() {
                    engine.increment_epoch();
                    drop(engine);
                    std::thread::sleep(TICK);
                }
            })?;
        Ok(Self {
            engine,
            pre,
            client,
            policy,
        })
    }

    /// Open a store with a request's `config`. Must be called within a Tokio
    /// runtime: the plugin's instance runs on a task of its own.
    ///
    /// # Errors
    ///
    /// If the plugin refuses `config` (in its words, cut short), or fails.
    pub async fn open(&self, config: Vec<u8>) -> Result<PluginObjects, OpenError> {
        let failed = |e: wasmtime::Error| OpenError::Failed(trapped(&e));
        let state = State {
            table: ResourceTable::new(),
            wasi: WasiCtx::builder().build(),
            http: WasiHttpCtx::new(),
            gate: Gate {
                client: self.client.clone(),
                policy: Arc::clone(&self.policy),
            },
            limits: StoreLimitsBuilder::new()
                .memory_size(self.policy.max_memory)
                .build(),
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limits);
        let deadlines = Arc::new(Deadlines::default());
        let watched = Arc::clone(&deadlines);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(move |_| {
            Ok(if watched.passed() {
                UpdateDeadline::Interrupt
            } else {
                UpdateDeadline::Yield(1)
            })
        });
        let timeout = self.policy.call_timeout;
        // Instantiating runs the plugin's code too: it shares open's time.
        let id = deadlines.start(timeout);
        let opening = tokio::time::timeout(timeout, async {
            let world = self.pre.instantiate_async(&mut store).await?;
            let opened = world
                .eryx_object_store_objects()
                .store()
                .call_open(&mut store, &config)
                .await?;
            Ok::<_, wasmtime::Error>((world, opened))
        })
        .await;
        deadlines.end(id);
        let (world, resource) = match opening {
            Ok(Ok((world, Ok(resource)))) => (world, resource),
            Ok(Ok((_, Err(refusal)))) => return Err(OpenError::Refused(words(&refusal))),
            Ok(Err(e)) => return Err(failed(e)),
            Err(_) => return Err(OpenError::Failed("the store plugin took too long".into())),
        };
        let (jobs, queue) = mpsc::channel(64);
        tokio::spawn(drive(store, world, resource, queue, timeout, deadlines));
        Ok(PluginObjects { jobs })
    }
}

/// What a plugin's store holds.
struct State {
    table: ResourceTable,
    wasi: WasiCtx,
    http: WasiHttpCtx,
    gate: Gate,
    limits: StoreLimits,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for State {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.gate,
        }
    }
}

/// Every request a plugin makes comes through here.
struct Gate {
    client: reqwest::Client,
    policy: Arc<PluginPolicy>,
}

type HttpBody = wasmtime_wasi_http::WasiBody;
type HttpError = wasmtime_wasi_http::Error;
type Sent = Box<dyn Future<Output = Result<(), HttpError>> + Send>;

impl WasiHttpHooks for Gate {
    fn send_request(
        &mut self,
        request: http::Request<HttpBody>,
        _options: Option<wasmtime_wasi_http::RequestOptions>,
        _fut: Box<dyn Future<Output = Result<(), HttpError>> + Send>,
    ) -> Box<dyn Future<Output = Result<(http::Response<HttpBody>, Sent), HttpError>> + Send> {
        let (client, policy) = (self.client.clone(), Arc::clone(&self.policy));
        Box::new(async move {
            // Parsed as reqwest will: it reads `2130706433` or `0x7f.1` as
            // an address, which is never resolved, so checked here.
            let Ok(url) = reqwest::Url::parse(&request.uri().to_string()) else {
                return Err(HttpError::HttpRequestUriInvalid);
            };
            let host = url.host_str().unwrap_or_default();
            let address = host.trim_start_matches('[').trim_end_matches(']').parse();
            if !policy.allows(host) || address.is_ok_and(|ip| !policy.allows_address(ip)) {
                return Err(HttpError::HttpRequestDenied);
            }
            let (parts, body) = request.into_parts();
            // ponytail: the body is collected before it is sent; objects are
            // a chunk at most (1 MiB), stream it if plugins send more.
            let body = body.collect().await?.to_bytes();
            let mut outgoing = client.request(parts.method, url).body(body);
            for (name, value) in &parts.headers {
                if name != http::header::HOST {
                    outgoing = outgoing.header(name, value);
                }
            }
            let response = outgoing.send().await.map_err(|e| {
                if refused_address(&e) {
                    HttpError::HttpRequestDenied
                } else if e.is_timeout() {
                    HttpError::ConnectionTimeout
                } else if e.is_connect() {
                    HttpError::ConnectionRefused
                } else {
                    HttpError::HttpProtocolError
                }
            })?;
            // The status and the body: what a plugin needs of an answer.
            // Not the store's headers, which a store a client named can
            // fill with anything.
            let answer = http::Response::builder().status(response.status());
            let max = policy.max_response_bytes;
            let mut seen = 0usize;
            let frames = response.bytes_stream().map(move |chunk| {
                let chunk = chunk.map_err(|_| HttpError::HttpResponseIncomplete)?;
                seen += chunk.len();
                if seen > max {
                    return Err(HttpError::HttpResponseBodySize(Some(seen as u64)));
                }
                Ok(http_body::Frame::data(chunk))
            });
            let body = http_body_util::StreamBody::new(frames).boxed_unsync();
            let answer = answer
                .body(body)
                .map_err(|_| HttpError::HttpProtocolError)?;
            Ok((answer, Box::new(async { Ok(()) }) as Sent))
        })
    }
}

/// Whether reqwest failed because the resolver refused every address.
fn refused_address(e: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(error) = source {
        if error.is::<AddressRefused>() {
            return true;
        }
        source = error.source();
    }
    false
}

/// A store a plugin serves: the plugin's instance, which runs on a task of
/// its own, where every call to it is made, concurrently.
///
/// A plugin that traps or runs out of time isn't called again: every call
/// after it fails.
#[derive(Debug, Clone)]
pub struct PluginObjects {
    jobs: mpsc::Sender<Job>,
}

enum Job {
    Get(
        Vec<Hash>,
        oneshot::Sender<Result<Vec<Result<Bytes, ObjectError>>, ObjectError>>,
    ),
    Put(
        Vec<(Hash, Bytes)>,
        oneshot::Sender<Result<Vec<Result<(), ObjectError>>, ObjectError>>,
    ),
}

fn stopped() -> ObjectError {
    ObjectError::Failed("the store plugin stopped".to_string())
}

fn object_error(e: wit::Error) -> ObjectError {
    match e {
        wit::Error::NotFound => ObjectError::NotFound,
        wit::Error::Failed(message) => ObjectError::Failed(words(&message)),
    }
}

impl PluginObjects {
    /// Fetch each of `hashes` in one call of the plugin's.
    ///
    /// # Errors
    ///
    /// If the plugin trapped, took too long, or answered for the wrong
    /// number of objects. Each object's own failure is in the list.
    pub async fn get_many(
        &self,
        hashes: Vec<Hash>,
    ) -> Result<Vec<Result<Bytes, ObjectError>>, ObjectError> {
        let (tx, rx) = oneshot::channel();
        self.jobs
            .send(Job::Get(hashes, tx))
            .await
            .map_err(|_| stopped())?;
        rx.await.map_err(|_| stopped())?
    }

    /// Store each of `objects` in one call of the plugin's.
    ///
    /// # Errors
    ///
    /// As [`get_many`](Self::get_many).
    pub async fn put_many(
        &self,
        objects: Vec<(Hash, Bytes)>,
    ) -> Result<Vec<Result<(), ObjectError>>, ObjectError> {
        let (tx, rx) = oneshot::channel();
        self.jobs
            .send(Job::Put(objects, tx))
            .await
            .map_err(|_| stopped())?;
        rx.await.map_err(|_| stopped())?
    }
}

fn one<T>(answers: Result<Vec<Result<T, ObjectError>>, ObjectError>) -> Result<T, ObjectError> {
    let mut answers = answers?;
    match (answers.pop(), answers.is_empty()) {
        (Some(answer), true) => answer,
        _ => Err(ObjectError::Failed(
            "the store plugin answered for the wrong number of objects".to_string(),
        )),
    }
}

// ponytail: one object a call. The disk asks for objects one at a time,
// concurrently, so each is a call of its own into the one instance; batch
// them here if calls turn out to cost more than the plugin's requests.
#[async_trait::async_trait]
impl ObjectStore for PluginObjects {
    async fn get(&self, hash: &Hash) -> Result<Bytes, ObjectError> {
        one(self.get_many(vec![*hash]).await)
    }

    async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError> {
        one(self.put_many(vec![(*hash, data)]).await)
    }
}

/// Run every call on one plugin store, concurrently, until its handles are
/// all gone or the plugin fails.
async fn drive(
    mut store: Store<State>,
    world: bindings::StorePlugin,
    resource: ResourceAny,
    mut queue: mpsc::Receiver<Job>,
    timeout: Duration,
    deadlines: Arc<Deadlines>,
) {
    let ran = store
        .run_concurrent(async |accessor| {
            let mut running = FuturesUnordered::new();
            loop {
                tokio::select! {
                    job = queue.recv() => match job {
                        Some(job) => running.push(call(accessor, &world, resource, job, timeout, &deadlines)),
                        None => break,
                    },
                    Some(ok) = running.next(), if !running.is_empty() => {
                        if !ok {
                            return;
                        }
                    }
                }
            }
            while let Some(ok) = running.next().await {
                if !ok {
                    return;
                }
            }
        })
        .await;
    if ran.is_ok() {
        // The plugin's destructor is its code too, and as bounded.
        let id = deadlines.start(timeout);
        let _ = tokio::time::timeout(timeout, resource.resource_drop_async(&mut store)).await;
        deadlines.end(id);
    }
}

/// Make one call; whether the plugin can still be called.
async fn call(
    accessor: &Accessor<State>,
    world: &bindings::StorePlugin,
    resource: ResourceAny,
    job: Job,
    timeout: Duration,
    deadlines: &Deadlines,
) -> bool {
    let id = deadlines.start(timeout);
    let ok = call_once(accessor, world, resource, job, timeout).await;
    deadlines.end(id);
    ok
}

/// One call, as [`call`] makes it.
async fn call_once(
    accessor: &Accessor<State>,
    world: &bindings::StorePlugin,
    resource: ResourceAny,
    job: Job,
    timeout: Duration,
) -> bool {
    let store = world.eryx_object_store_objects().store();
    match job {
        Job::Get(hashes, answer) => {
            let count = hashes.len();
            let hashes = hashes.iter().map(|hash| hash.to_vec()).collect();
            let called =
                tokio::time::timeout(timeout, store.call_get_many(accessor, resource, hashes))
                    .await;
            let (result, ok) = match called {
                Ok(Ok(objects)) if objects.len() == count => (
                    Ok(objects
                        .into_iter()
                        .map(|object| object.map(Bytes::from).map_err(object_error))
                        .collect()),
                    true,
                ),
                Ok(Ok(_)) => (
                    Err(ObjectError::Failed(
                        "the store plugin answered for the wrong number of objects".to_string(),
                    )),
                    true,
                ),
                Ok(Err(_)) | Err(_) => (Err(stopped()), false),
            };
            let _ = answer.send(result);
            ok
        }
        Job::Put(objects, answer) => {
            let count = objects.len();
            let objects = objects
                .into_iter()
                .map(|(hash, data)| (hash.to_vec(), data.to_vec()))
                .collect();
            let called =
                tokio::time::timeout(timeout, store.call_put_many(accessor, resource, objects))
                    .await;
            let (result, ok) = match called {
                Ok(Ok(results)) if results.len() == count => (
                    Ok(results
                        .into_iter()
                        .map(|result| result.map_err(object_error))
                        .collect()),
                    true,
                ),
                Ok(Ok(_)) => (
                    Err(ObjectError::Failed(
                        "the store plugin answered for the wrong number of objects".to_string(),
                    )),
                    true,
                ),
                Ok(Err(_)) | Err(_) => (Err(stopped()), false),
            };
            let _ = answer.send(result);
            ok
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_allowed_by_name_or_suffix() {
        let policy = PluginPolicy {
            allowed_hosts: vec!["minio".into(), "*.amazonaws.com".into()],
            ..PluginPolicy::default()
        };
        assert!(policy.allows("minio"));
        assert!(policy.allows("s3.eu-west-1.amazonaws.com"));
        assert!(!policy.allows("amazonaws.com"));
        assert!(!policy.allows("evilamazonaws.com"));
        assert!(!policy.allows("169.254.169.254"));
        assert!(PluginPolicy::default().allows("anything"));
    }

    #[test]
    fn a_plugins_words_are_one_short_line() {
        assert_eq!(words("refused\nsecret: hunter2"), "refused");
        assert_eq!(words("a\x1b[31mb\tc"), "a[31mbc");
        let long = words(&"é".repeat(1000));
        assert!(long.len() <= MAX_MESSAGE + '…'.len_utf8() && long.ends_with('…'));
        assert_eq!(words(""), "");
    }
}
