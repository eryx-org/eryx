//! Object stores that are plugins: WebAssembly components that export
//! `eryx:object-store/objects` (`wit/object-store.wit`).
//!
//! A plugin moves bytes to and from its store over `wasi:http`. Everything
//! else stays here: which objects to fetch or store, checking each fetched
//! object against its hash, the cache, and where the plugin may connect. A
//! plugin gets an empty WASI context (no files, no sockets, no environment)
//! and the HTTP its [`PluginPolicy`] allows, through the caller's client.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use http_body_util::BodyExt as _;
use tokio::sync::{mpsc, oneshot};
use wasmtime::component::{Accessor, Component, Linker, ResourceAny, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};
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

/// What a plugin may do.
#[derive(Debug, Clone)]
pub struct PluginPolicy {
    /// The hosts a plugin may make requests of: a name (`s3.amazonaws.com`),
    /// or `*.` and a suffix (`*.amazonaws.com`). Empty: any host.
    pub allowed_hosts: Vec<String>,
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
    /// Compile a plugin from its component's bytes. Its requests go through
    /// `client`, which should not follow redirects: a redirect would lead
    /// past [`PluginPolicy::allowed_hosts`].
    ///
    /// # Errors
    ///
    /// If the bytes are not a component, it doesn't export
    /// `eryx:object-store/objects`, or it imports anything but `wasi:cli`,
    /// `wasi:clocks`, `wasi:random` and `wasi:http`.
    pub fn new(
        component: &[u8],
        client: reqwest::Client,
        policy: PluginPolicy,
    ) -> wasmtime::Result<Self> {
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
            policy: Arc::new(policy),
        })
    }

    /// Open a store with a request's `config`. Must be called within a Tokio
    /// runtime: the plugin's instance runs on a task of its own.
    ///
    /// # Errors
    ///
    /// If the plugin doesn't start, or refuses `config` (its words).
    pub async fn open(&self, config: Vec<u8>) -> Result<PluginObjects, ObjectError> {
        let failed = |e: wasmtime::Error| ObjectError::Failed(format!("the store plugin: {e}"));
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
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);
        let world = self
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(failed)?;
        let timeout = self.policy.call_timeout;
        let opening = tokio::time::timeout(
            timeout,
            world
                .eryx_object_store_objects()
                .store()
                .call_open(&mut store, &config),
        )
        .await;
        let resource = match opening {
            Ok(Ok(Ok(resource))) => resource,
            Ok(Ok(Err(refusal))) => return Err(ObjectError::Failed(refusal)),
            Ok(Err(e)) => return Err(failed(e)),
            Err(_) => return Err(ObjectError::Failed("the store plugin took too long".into())),
        };
        let (jobs, queue) = mpsc::channel(64);
        tokio::spawn(drive(store, world, resource, queue, timeout));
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
            let host = request.uri().host().unwrap_or_default();
            if !policy.allows(host) {
                return Err(HttpError::HttpRequestDenied);
            }
            let (parts, body) = request.into_parts();
            // ponytail: the body is collected before it is sent; objects are
            // a chunk at most (1 MiB), stream it if plugins send more.
            let body = body.collect().await?.to_bytes();
            let url = parts.uri.to_string();
            let mut outgoing = client.request(parts.method, url).body(body);
            for (name, value) in &parts.headers {
                if name != http::header::HOST {
                    outgoing = outgoing.header(name, value);
                }
            }
            let response = outgoing.send().await.map_err(|e| {
                if e.is_timeout() {
                    HttpError::ConnectionTimeout
                } else if e.is_connect() {
                    HttpError::ConnectionRefused
                } else {
                    HttpError::HttpProtocolError
                }
            })?;
            let mut answer = http::Response::builder().status(response.status());
            for (name, value) in response.headers() {
                answer = answer.header(name, value);
            }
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
        wit::Error::Failed(message) => ObjectError::Failed(message),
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
) {
    let ran = store
        .run_concurrent(async |accessor| {
            let mut running = FuturesUnordered::new();
            loop {
                tokio::select! {
                    job = queue.recv() => match job {
                        Some(job) => running.push(call(accessor, &world, resource, job, timeout)),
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
        let _ = resource.resource_drop_async(&mut store).await;
    }
}

/// Make one call; whether the plugin can still be called.
async fn call(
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
}
