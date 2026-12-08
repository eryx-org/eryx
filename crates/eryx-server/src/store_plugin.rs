//! Store plugins: what reaches a disk's objects in an object store whose
//! protocol and credentials the server knows nothing of
//! (`--disk-store-plugin NAME=PATH`, `Disk.plugin`).
//!
//! A plugin is a component that exports `eryx:object-store/authorizer`
//! (`wit-object-store/object-store.wit`) and imports nothing. A request's
//! disk names a plugin and gives it a config, opaque here, that says where
//! the disk's objects are and carries a credential for them, which the
//! client minted. The plugin turns each object the host asks for into a
//! request the store will take: a URL and its headers.
//!
//! What a plugin can do is kept small, as it holds a tenant's credential:
//!
//! - **It names nothing.** The disk names objects by their hash
//!   ([`eryx_disk::Disk`]), and the filesystem in the sandbox only numbers
//!   chunks; the plugin is told which objects to authorize, and is never
//!   reachable from the sandbox or its filesystem.
//! - **It reaches nothing.** It imports nothing: no network, no clock (it is
//!   told the time), no files. The host makes every request
//!   ([`eryx_disk::HttpObjects`]), never follows a redirect, and checks
//!   what comes back against its hash, so an object's bytes never pass
//!   through the plugin, and a plugin that authorizes wrongly makes a disk
//!   fail to read, never read wrong.
//! - **Each store is an instance of its own**, made for one disk's config
//!   and dropped with it, with a memory limit and a fuel limit on each
//!   call, so nothing of one tenant's config is left where another's goes.
//! - **What it hands back is checked**: one request per object, `http` or
//!   `https` URLs, headers that can be sent, and a refusal cut short and
//!   kept to one line.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eryx_disk::{Access, AuthorizedRequest, Authorizer, ObjectError, ObjectRef};
use reqwest::header::{HeaderName, HeaderValue};
use wasmtime::component::{Component, Linker, ResourceAny};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder, Trap};

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit-object-store",
        world: "eryx:object-store/store-plugin",
    });
}

use bindings::exports::eryx::object_store::authorizer as wit;

/// The interface a store plugin must export.
const EXPORT: &str = "eryx:object-store/authorizer@0.1.0";
/// Most memory one store's instance may have.
const MAX_MEMORY: usize = 64 << 20;
/// What opening a store may cost, in fuel: some five hundred times what
/// the plugins in crates/eryx-store-plugins take. Fuel is about a
/// WebAssembly instruction; a core runs some billion and a half a second.
const OPEN_FUEL: u64 = 20_000_000;
/// What a batch of requests may cost, in fuel, and what each object adds:
/// some ten times what Signature Version 4 takes for one, so a plugin that
/// computes without end is stopped within about a second even for a batch
/// as long as a disk's hot list.
const AUTHORIZE_FUEL: u64 = 20_000_000;
const AUTHORIZE_FUEL_PER_OBJECT: u64 = 2_000_000;
/// Most bytes of a plugin's refusal that are passed on.
const MAX_REFUSAL: usize = 512;
/// Longest URL a plugin may hand back.
const MAX_URL: usize = 16 << 10;
/// Most headers on one request, and most bytes of them all.
const MAX_HEADERS: usize = 64;
const MAX_HEADER_BYTES: usize = 16 << 10;

/// A store plugin, compiled: shared by every store opened with it.
#[derive(Clone)]
pub struct StorePlugin {
    engine: Engine,
    pre: bindings::StorePluginPre<StoreLimits>,
    clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
}

impl std::fmt::Debug for StorePlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorePlugin").finish_non_exhaustive()
    }
}

impl StorePlugin {
    /// Compile a store plugin from the bytes of its component.
    ///
    /// # Errors
    ///
    /// If the bytes are not a component, it doesn't export
    /// `eryx:object-store/authorizer`, or it imports anything at all.
    pub fn new(component: &[u8]) -> Result<Self, String> {
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).map_err(|e| format!("{e:#}"))?;
        let component = Component::new(&engine, component).map_err(|e| format!("{e:#}"))?;
        let kind = component.component_type();
        if !kind.exports(&engine).any(|(export, _)| export == EXPORT) {
            return Err(format!("the component exports no {EXPORT}"));
        }
        if let Some((import, _)) = kind.imports(&engine).next() {
            return Err(format!(
                "the component imports {import}, and a store plugin may import nothing"
            ));
        }
        let pre = Linker::new(&engine)
            .instantiate_pre(&component)
            .map_err(|e| format!("{e:#}"))?;
        let pre = bindings::StorePluginPre::new(pre).map_err(|e| format!("{e:#}"))?;
        Ok(Self {
            engine,
            pre,
            clock: Arc::new(SystemTime::now),
        })
    }

    /// Tell the plugin the time `clock` returns, not the system's. For
    /// tests.
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> SystemTime + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Open the store `config` describes, in an instance of its own.
    ///
    /// # Errors
    ///
    /// What the plugin refused the config for, or that it failed.
    pub fn open(&self, config: &[u8]) -> Result<PluginAuthorizer, String> {
        let limits = StoreLimitsBuilder::new().memory_size(MAX_MEMORY).build();
        let mut store = Store::new(&self.engine, limits);
        store.limiter(|limits| limits);
        store.set_fuel(OPEN_FUEL).map_err(|e| e.to_string())?;
        let plugin = self.pre.instantiate(&mut store).map_err(|e| failure(&e))?;
        let opened = plugin
            .eryx_object_store_authorizer()
            .store()
            .call_open(&mut store, config);
        let resource = match opened {
            Ok(Ok(resource)) => resource,
            Ok(Err(refusal)) => return Err(one_line(&refusal)),
            Err(e) => return Err(failure(&e)),
        };
        Ok(PluginAuthorizer {
            opened: Arc::new(Mutex::new(Opened {
                store,
                plugin,
                resource,
                stopped: false,
            })),
            clock: Arc::clone(&self.clock),
        })
    }
}

/// A store opened with a plugin, authorizing the requests for a disk's
/// objects.
pub struct PluginAuthorizer {
    opened: Arc<Mutex<Opened>>,
    clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
}

impl std::fmt::Debug for PluginAuthorizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginAuthorizer").finish_non_exhaustive()
    }
}

/// A store's instance, and the resource the plugin opened in it.
struct Opened {
    store: Store<StoreLimits>,
    plugin: bindings::StorePlugin,
    resource: ResourceAny,
    /// It trapped or ran out of fuel: it isn't called again.
    stopped: bool,
}

impl Opened {
    fn authorize(
        &mut self,
        access: Access,
        objects: &[ObjectRef],
        now: u64,
    ) -> Result<Vec<AuthorizedRequest>, ObjectError> {
        let failed = |why: String| ObjectError::Failed(format!("store plugin: {why}"));
        if self.stopped {
            return Err(failed("it has stopped".to_string()));
        }
        let fuel = AUTHORIZE_FUEL
            .saturating_add(AUTHORIZE_FUEL_PER_OBJECT.saturating_mul(objects.len() as u64));
        self.store
            .set_fuel(fuel)
            .map_err(|e| failed(e.to_string()))?;
        let access = match access {
            Access::Get => wit::Access::Get,
            Access::Put => wit::Access::Put,
        };
        let asked: Vec<wit::Object> = objects
            .iter()
            .map(|object| wit::Object {
                hash: object.hash.to_vec(),
                len: object.len,
            })
            .collect();
        let authorized = self
            .plugin
            .eryx_object_store_authorizer()
            .store()
            .call_authorize(&mut self.store, self.resource, access, &asked, now);
        match authorized {
            Ok(Ok(authorized)) => checked(authorized, objects.len()).map_err(failed),
            Ok(Err(refusal)) => Err(failed(one_line(&refusal))),
            Err(e) => {
                self.stopped = true;
                Err(failed(failure(&e)))
            }
        }
    }
}

#[async_trait::async_trait]
impl Authorizer for PluginAuthorizer {
    async fn authorize(
        &self,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<AuthorizedRequest>, ObjectError> {
        let now = (self.clock)()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let opened = Arc::clone(&self.opened);
        let objects = objects.to_vec();
        // A batch is authorized in some microseconds an object, but a plugin
        // may compute until its fuel runs out: not on the runtime's threads.
        tokio::task::spawn_blocking(move || {
            let mut opened = opened.lock().unwrap_or_else(PoisonError::into_inner);
            opened.authorize(access, &objects, now)
        })
        .await
        .map_err(|_| ObjectError::Failed("store plugin: the call was lost".to_string()))?
    }
}

/// What a plugin handed back for `asked` objects, checked: one request for
/// each, every one a request the host can make.
fn checked(
    authorized: Vec<wit::AuthorizedRequest>,
    asked: usize,
) -> Result<Vec<AuthorizedRequest>, String> {
    if authorized.len() != asked {
        return Err(format!(
            "it made {} requests for {asked} objects",
            authorized.len()
        ));
    }
    authorized
        .into_iter()
        .map(|request| {
            let url_ok = request.url.len() <= MAX_URL
                && reqwest::Url::parse(&request.url).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https") && url.host().is_some()
                });
            if !url_ok {
                return Err("it made a request that is not to an http or https URL".to_string());
            }
            let header_bytes: usize = request
                .headers
                .iter()
                .map(|(name, value)| name.len() + value.len())
                .sum();
            let headers_ok = request.headers.len() <= MAX_HEADERS
                && header_bytes <= MAX_HEADER_BYTES
                && request.headers.iter().all(|(name, value)| {
                    HeaderName::from_bytes(name.as_bytes()).is_ok()
                        && HeaderValue::from_str(value).is_ok()
                });
            if !headers_ok {
                return Err("it made a request with headers that can't be sent".to_string());
            }
            Ok(AuthorizedRequest {
                url: request.url,
                headers: request.headers,
                valid_for: request.valid_for_ms.map(Duration::from_millis),
            })
        })
        .collect()
}

/// A plugin's refusal as it is passed on: cut short, on one line.
fn one_line(refusal: &str) -> String {
    let mut out: String = refusal
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if out.len() > MAX_REFUSAL {
        let mut end = MAX_REFUSAL;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push_str("...");
    }
    out
}

/// Why a call into a plugin failed, in a word: a trap's own text can quote
/// the plugin's code, which is no business of the client's.
fn failure(error: &wasmtime::Error) -> String {
    match error.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => "it took too long".to_string(),
        Some(_) => "it trapped".to_string(),
        None => "it failed".to_string(),
    }
}
