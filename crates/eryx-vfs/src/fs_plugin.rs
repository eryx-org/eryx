//! Filesystem plugins: a component that is a filesystem, mounted by routing
//! a mount's descriptors to it.
//!
//! A plugin exports plain `wasi:filesystem` and `eryx:fs-plugin/plugin`, and
//! imports content-addressed objects, the wall clock and the `wasi:io` types
//! the filesystem interface refers to (`wit-fs-plugin/fs-plugin.wit`). For
//! each descriptor the sandbox holds on a plugin mount, the hybrid VFS keeps
//! the plugin's own descriptor and forwards each call to it. A path goes on
//! as the sandbox gave it: the host never resolves one, and `..`, links and
//! the layout are the plugin's business.
//!
//! ```text
//!  the sandbox's program            the host                     the plugin
//!        |  wasi:filesystem            |                              |
//!        +---- descriptor, path -----> | the plugin's descriptor ---> | paths, inodes, layout
//!                                      | <------ put/get objects ---- |
//!                                      | (keys computed and checked   |
//!                                      |  here, bytes never read)     |
//! ```
//!
//! What a mount starts from (`config`) and what it leaves (what
//! [`PluginMount::commit`] returns) are bytes the host passes between the
//! plugin and whoever mounted it, without reading them.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{Bytes, BytesMut};
use eryx_disk::{Access, Cache, Hash, ObjectRef, ObjectStore};
use futures::StreamExt as _;
use futures::future::{BoxFuture, FutureExt as _, Shared};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use wasmtime::component::{Component, HasSelf, Linker, ResourceAny, ResourceTable};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi_io::poll::Pollable;
use wasmtime_wasi_io::streams::{InputStream, OutputStream, StreamError, StreamResult};

use crate::error::{VfsError, VfsResult};
use crate::guest_common::{Carried, Memory, stopped};
use crate::hybrid::HybridDescriptor;
use crate::hybrid_bindings::{HybridFsError, HybridFsResult, types as st};
use crate::hybrid_host::{DirectoryListing, Op};
use crate::streams::MAX_READ_CHUNK;

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit-fs-plugin",
        world: "eryx:fs-plugin/fs-plugin",
        imports: { default: async },
        exports: { default: async },
        with: {
            "wasi:io/error": wasmtime_wasi_io::bindings::wasi::io::error,
            "wasi:io/streams": wasmtime_wasi_io::bindings::wasi::io::streams,
            "wasi:io/poll": wasmtime_wasi_io::bindings::wasi::io::poll,
        },
    });
}

use bindings::eryx::fs_plugin::objects;
use bindings::exports::wasi::filesystem::types as pt;
use bindings::wasi::clocks::wall_clock;

/// The interfaces a plugin must export.
const EXPORTS: [&str; 2] = [
    "wasi:filesystem/types@0.2.12",
    "eryx:fs-plugin/plugin@0.1.0",
];
/// How often a plugin that is computing lets other tasks run, and how finely
/// its time limit is checked.
const TICK: Duration = Duration::from_millis(10);
/// Objects fetched or stored at once.
const CONCURRENCY: usize = 32;
/// Objects a plugin may have fetched ahead and not yet asked for.
// ponytail: a count, not bytes; bound by bytes if plugins prefetch big objects
const AHEAD_MAX: usize = 64;
/// Most bytes a write stream buffers before it sends them to the plugin,
/// matching what the other storages' streams advertise through
/// `check-write`.
const WRITE_CHUNK: usize = 64 * 1024;

// ============================================================================
// The plugin, compiled
// ============================================================================

/// A filesystem plugin, compiled: shared by every mount of it.
#[derive(Clone)]
pub struct FsPlugin {
    engine: Engine,
    pre: bindings::FsPluginPre<PluginState>,
}

impl std::fmt::Debug for FsPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsPlugin").finish_non_exhaustive()
    }
}

impl FsPlugin {
    /// Compile a filesystem plugin from the bytes of its component.
    ///
    /// # Errors
    ///
    /// If the bytes are not a component, it doesn't export `wasi:filesystem`
    /// and `eryx:fs-plugin/plugin`, or it imports anything but objects, the
    /// wall clock and `wasi:io`.
    pub fn new(component: &[u8]) -> anyhow::Result<Self> {
        let mut config = Config::new();
        // The plugin yields at every tick, which is what lets a call that
        // never returns be stopped.
        config.epoch_interruption(true);
        let engine = Engine::new(&config).map_err(anyhow::Error::from)?;
        let component = Component::new(&engine, component).map_err(anyhow::Error::from)?;
        let kind = component.component_type();
        for name in EXPORTS {
            if !kind.exports(&engine).any(|(export, _)| export == name) {
                anyhow::bail!("the component exports no {name}");
            }
        }
        // Nothing else is offered, so a plugin that imports anything else
        // isn't started.
        let mut linker = Linker::new(&engine);
        wasmtime_wasi_io::add_to_linker_async(&mut linker).map_err(anyhow::Error::from)?;
        wall_clock::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(anyhow::Error::from)?;
        objects::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(anyhow::Error::from)?;
        let pre = linker
            .instantiate_pre(&component)
            .map_err(anyhow::Error::from)?;
        let pre = bindings::FsPluginPre::new(pre).map_err(anyhow::Error::from)?;

        let weak = engine.weak();
        std::thread::Builder::new()
            .name("eryx-fs-plugin".to_string())
            .spawn(move || {
                // Ends with the engine.
                while let Some(engine) = weak.upgrade() {
                    engine.increment_epoch();
                    drop(engine);
                    std::thread::sleep(TICK);
                }
            })?;
        Ok(Self { engine, pre })
    }
}

// ============================================================================
// Objects: the host's whole side of what a plugin keeps
// ============================================================================

/// Where a plugin mount's objects are kept.
///
/// Every object is stored under the SHA-256 of its bytes, computed here, and
/// what comes back is checked against its key before the plugin sees it. So
/// a plugin can't put one object under another's name, and a store or cache
/// that hands out other bytes is found out, not trusted.
#[derive(Clone)]
pub struct PluginObjects {
    store: Arc<dyn ObjectStore>,
    cache: Option<Arc<Cache>>,
    /// Objects fetched because the plugin said it would want them.
    ahead: Arc<StdMutex<HashMap<Hash, Fetch>>>,
}

/// An object being fetched, which more than one asker can wait for.
type Fetch = Shared<BoxFuture<'static, Result<Bytes, String>>>;

impl std::fmt::Debug for PluginObjects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginObjects")
            .field("cache", &self.cache.is_some())
            .finish_non_exhaustive()
    }
}

fn key_of(data: &[u8]) -> Hash {
    Sha256::digest(data).into()
}

impl PluginObjects {
    /// Objects kept in `store`.
    #[must_use]
    pub fn new(store: Arc<dyn ObjectStore>) -> Self {
        Self {
            store,
            cache: None,
            ahead: Arc::default(),
        }
    }

    /// Keep a local copy of what is fetched and stored in `cache`.
    #[must_use]
    pub fn with_cache(mut self, cache: Cache) -> Self {
        self.cache = Some(Arc::new(cache));
        self
    }

    /// The object `key`, from the cache or the store, checked.
    async fn fetch(
        store: Arc<dyn ObjectStore>,
        cache: Option<Arc<Cache>>,
        key: Hash,
    ) -> Result<Bytes, String> {
        if let Some(cache) = &cache
            && let Some(data) = cache.get(&key).await
        {
            return Ok(data);
        }
        let data = store.get(&key).await.map_err(|e| e.to_string())?;
        if key_of(&data) != key {
            return Err("the store returned other bytes than were stored".to_string());
        }
        if let Some(cache) = &cache {
            cache.insert(&key, &data).await;
        }
        Ok(data)
    }

    /// Tell the store about the objects in `keys` it will be asked for that
    /// neither the cache nor a fetch already under way has.
    async fn prepare_gets(&self, keys: &[Hash]) -> Result<(), String> {
        let refs: Vec<ObjectRef> = keys
            .iter()
            .filter(|key| !self.cache.as_ref().is_some_and(|cache| cache.contains(key)))
            .map(|key| ObjectRef::to_get(*key))
            .collect();
        if refs.is_empty() {
            return Ok(());
        }
        self.store
            .prepare(Access::Get, &refs)
            .await
            .map_err(|e| e.to_string())
    }

    async fn get_many(&self, keys: Vec<Hash>) -> Result<Vec<Bytes>, String> {
        let mut fetches = Vec::with_capacity(keys.len());
        let mut fresh = Vec::new();
        {
            let mut ahead = self.ahead.lock().unwrap_or_else(|e| e.into_inner());
            for key in &keys {
                match ahead.remove(key) {
                    Some(fetch) => fetches.push(Some(fetch)),
                    None => {
                        fetches.push(None);
                        fresh.push(*key);
                    }
                }
            }
        }
        self.prepare_gets(&fresh).await?;
        let gets: Vec<BoxFuture<'static, Result<Bytes, String>>> = keys
            .into_iter()
            .zip(fetches)
            .map(|(key, fetch)| match fetch {
                Some(fetch) => fetch.boxed(),
                None => Self::fetch(self.store.clone(), self.cache.clone(), key).boxed(),
            })
            .collect();
        futures::stream::iter(gets)
            .buffered(CONCURRENCY)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect()
    }

    async fn put_many(&self, data: Vec<Vec<u8>>) -> Result<Vec<Hash>, String> {
        let objects: Vec<(Hash, Bytes)> = data
            .into_iter()
            .map(|data| (key_of(&data), Bytes::from(data)))
            .collect();
        let refs: Vec<ObjectRef> = objects
            .iter()
            .map(|(key, data)| ObjectRef::to_put(*key, data))
            .collect();
        self.store
            .prepare(Access::Put, &refs)
            .await
            .map_err(|e| e.to_string())?;
        let puts: Vec<BoxFuture<'static, Result<(), String>>> = objects
            .iter()
            .map(|(key, data)| {
                let (store, cache) = (self.store.clone(), self.cache.clone());
                let (key, data) = (*key, data.clone());
                async move {
                    store
                        .put(&key, data.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(cache) = &cache {
                        cache.insert(&key, &data).await;
                    }
                    Ok(())
                }
                .boxed()
            })
            .collect();
        futures::stream::iter(puts)
            .buffered(CONCURRENCY)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<()>, String>>()?;
        Ok(objects.into_iter().map(|(key, _)| key).collect())
    }

    /// Start fetching the objects in `keys`, for a later [`get_many`](Self::get_many).
    fn prefetch(&self, keys: Vec<Hash>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut ahead = self.ahead.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<Hash> = keys
            .into_iter()
            .filter(|key| {
                !ahead.contains_key(key)
                    && !self.cache.as_ref().is_some_and(|cache| cache.contains(key))
            })
            .take(AHEAD_MAX.saturating_sub(ahead.len()))
            .collect();
        if keys.is_empty() {
            return;
        }
        // One prepare for the batch, which every fetch in it waits for.
        let prepared: Shared<BoxFuture<'static, Result<(), String>>> = {
            let this = self.clone();
            let keys = keys.clone();
            async move { this.prepare_gets(&keys).await }
                .boxed()
                .shared()
        };
        for key in keys {
            let (store, cache, prepared) =
                (self.store.clone(), self.cache.clone(), prepared.clone());
            let fetch: Fetch = async move {
                prepared.await?;
                Self::fetch(store, cache, key).await
            }
            .boxed()
            .shared();
            runtime.spawn(fetch.clone().map(drop));
            ahead.insert(key, fetch);
        }
    }
}

// ============================================================================
// A plugin's store
// ============================================================================

/// What a plugin's store holds.
pub(crate) struct PluginState {
    table: ResourceTable,
    objects: PluginObjects,
    memory: Memory,
}

impl wasmtime_wasi_io::IoView for PluginState {
    fn table(&mut self) -> &mut ResourceTable {
        &mut self.table
    }
}

impl wall_clock::Host for PluginState {
    async fn now(&mut self) -> wall_clock::Datetime {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        wall_clock::Datetime {
            seconds: since.as_secs(),
            nanoseconds: since.subsec_nanos(),
        }
    }

    async fn resolution(&mut self) -> wall_clock::Datetime {
        wall_clock::Datetime {
            seconds: 0,
            nanoseconds: 1,
        }
    }
}

fn parse_keys(keys: Vec<Vec<u8>>) -> Result<Vec<Hash>, String> {
    keys.into_iter()
        .map(|key| Hash::try_from(key.as_slice()).map_err(|_| "a key is 32 bytes".to_string()))
        .collect()
}

impl objects::Host for PluginState {
    async fn put_many(&mut self, data: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>, String> {
        let keys = self.objects.put_many(data).await?;
        Ok(keys.into_iter().map(|key| key.to_vec()).collect())
    }

    async fn get_many(&mut self, keys: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>, String> {
        let objects = self.objects.get_many(parse_keys(keys)?).await?;
        Ok(objects.into_iter().map(|data| data.to_vec()).collect())
    }

    async fn prefetch(&mut self, keys: Vec<Vec<u8>>) {
        if let Ok(keys) = parse_keys(keys) {
            self.objects.prefetch(keys);
        }
    }
}

// ============================================================================
// A mount
// ============================================================================

/// How to mount a filesystem plugin.
#[derive(Debug, Clone)]
pub struct PluginMountOptions {
    /// Refuse every change. The mount is told so, descriptors with write
    /// access are refused, and nothing it does is committed.
    pub read_only: bool,
    /// Most memory the plugin may use. Default 512 MiB.
    pub max_memory: usize,
    /// Longest one call into the plugin may take, objects included. Default
    /// two minutes.
    pub call_timeout: Duration,
}

impl Default for PluginMountOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            max_memory: 512 << 20,
            call_timeout: Duration::from_secs(120),
        }
    }
}

/// What a plugin's answer to a call is: its own, a trap, or none in time.
type Answer<T> = wasmtime::Result<Result<T, pt::ErrorCode>>;

struct Mounted {
    store: Store<PluginState>,
    world: bindings::FsPlugin,
    timeout: Duration,
    /// The plugin trapped or ran out of time: its memory is in no known
    /// state, so it is not called again.
    failed: bool,
}

impl Mounted {
    async fn call<T, F>(&mut self, call: F) -> VfsResult<T>
    where
        F: for<'a> FnOnce(
            &'a bindings::FsPlugin,
            &'a mut Store<PluginState>,
        ) -> BoxFuture<'a, Answer<T>>,
    {
        if self.failed {
            return Err(stopped());
        }
        let answer = tokio::time::timeout(self.timeout, call(&self.world, &mut self.store)).await;
        match answer {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(code))) => Err(VfsError::Plugin(error_code(code))),
            // A trap, or a call cut off part-way: either way the plugin is
            // not where it should be.
            Ok(Err(_)) | Err(_) => {
                self.failed = true;
                Err(stopped())
            }
        }
    }
}

struct Inner {
    mounted: Mutex<Option<Mounted>>,
    /// The plugin's root directory.
    root: ResourceAny,
    read_only: bool,
    runtime: tokio::runtime::Handle,
}

/// A filesystem a plugin serves: one instance of the plugin, mounted. Mount
/// it in a sandbox with a volume mount; its clones are the same mount.
///
/// Operations run one at a time, in the order they began, and one that has
/// begun is carried to its end whatever becomes of its caller (where it was
/// first polled if it finishes there, and otherwise on a task of its own).
/// A plugin that traps or runs out of time is not called again, and nothing
/// of the mount is committed.
#[derive(Clone)]
pub struct PluginMount {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for PluginMount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginMount")
            .field("read_only", &self.inner.read_only)
            .finish_non_exhaustive()
    }
}

/// What a mount left, once committed.
#[derive(Debug)]
pub struct PluginCommit {
    /// What the plugin said it left: its own bytes, for whoever mounted it.
    pub outcome: Vec<u8>,
    /// The most memory the plugin had, in bytes: what
    /// [`PluginMountOptions::max_memory`] is a limit on.
    pub memory_peak: usize,
}

impl PluginMount {
    /// Start `plugin` on `objects` and mount the filesystem `config`
    /// describes. `config` goes to the plugin unread.
    ///
    /// Must be called within a Tokio runtime: an operation whose caller goes
    /// away is finished on it.
    ///
    /// # Errors
    ///
    /// If the plugin doesn't start, or refuses the mount.
    pub async fn mount(
        plugin: &FsPlugin,
        objects: PluginObjects,
        config: &[u8],
        options: PluginMountOptions,
    ) -> VfsResult<Self> {
        let start = |e: wasmtime::Error| {
            VfsError::Storage(format!("the filesystem plugin did not start: {e}"))
        };
        let state = PluginState {
            table: ResourceTable::new(),
            objects,
            memory: Memory {
                limit: options.max_memory,
                peak: 0,
            },
        };
        let mut store = Store::new(&plugin.engine, state);
        store.limiter(|state| &mut state.memory);
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);
        let world = plugin
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(start)?;
        let mounting = tokio::time::timeout(
            options.call_timeout,
            world
                .eryx_fs_plugin_plugin()
                .call_mount(&mut store, config, options.read_only),
        )
        .await;
        let root = match mounting {
            Ok(Ok(Ok(root))) => root,
            Ok(Ok(Err(refusal))) => {
                return Err(VfsError::Storage(format!(
                    "the filesystem plugin refused the mount: {refusal}"
                )));
            }
            Ok(Err(e)) => return Err(start(e)),
            Err(_) => {
                return Err(VfsError::Storage(
                    "the filesystem plugin took too long to mount".to_string(),
                ));
            }
        };
        Ok(Self {
            inner: Arc::new(Inner {
                mounted: Mutex::new(Some(Mounted {
                    store,
                    world,
                    timeout: options.call_timeout,
                    failed: false,
                })),
                root,
                read_only: options.read_only,
                runtime: tokio::runtime::Handle::current(),
            }),
        })
    }

    /// Whether the mount refuses every change.
    #[must_use]
    pub fn read_only(&self) -> bool {
        self.inner.read_only
    }

    /// Store everything and end the mount. Every operation on it fails
    /// afterwards. A read-only mount commits nothing: it is ended, and the
    /// plugin isn't asked.
    ///
    /// # Errors
    ///
    /// If the mount already ended, the plugin stopped, or it could not
    /// store what it held. Then nothing of the mount is kept.
    pub async fn commit(&self) -> VfsResult<PluginCommit> {
        let mut mounted = self.inner.mounted.lock().await.take().ok_or_else(stopped)?;
        if mounted.failed {
            return Err(stopped());
        }
        let peak = |mounted: &Mounted| mounted.store.data().memory.peak;
        if self.inner.read_only {
            return Ok(PluginCommit {
                outcome: Vec::new(),
                memory_peak: peak(&mounted),
            });
        }
        let answer = tokio::time::timeout(
            mounted.timeout,
            mounted
                .world
                .eryx_fs_plugin_plugin()
                .call_commit(&mut mounted.store),
        )
        .await;
        match answer {
            Ok(Ok(Ok(outcome))) => Ok(PluginCommit {
                outcome,
                memory_peak: peak(&mounted),
            }),
            Ok(Ok(Err(e))) => Err(VfsError::Storage(format!(
                "the filesystem plugin could not commit: {e}"
            ))),
            Ok(Err(_)) | Err(_) => Err(stopped()),
        }
    }

    /// End the mount without committing anything. Every operation on it
    /// fails afterwards.
    pub async fn abandon(&self) {
        self.inner.mounted.lock().await.take();
    }

    /// The root directory, as a sandbox descriptor.
    pub(crate) fn root_descriptor(&self) -> PluginDescriptor {
        let mut flags = st::DescriptorFlags::READ;
        if !self.inner.read_only {
            flags |= st::DescriptorFlags::MUTATE_DIRECTORY;
        }
        PluginDescriptor {
            mount: self.clone(),
            handle: self.inner.root,
            kind: st::DescriptorType::Directory,
            flags,
            root: true,
        }
    }

    /// Make `call` on the plugin: one at a time, carried to its end.
    fn run<T, F>(&self, call: F) -> Carried<T>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a bindings::FsPlugin,
                &'a mut Store<PluginState>,
            ) -> BoxFuture<'a, Answer<T>>
            + Send
            + 'static,
    {
        let inner = self.inner.clone();
        let operation = async move {
            let mut mounted = inner.mounted.lock().await;
            match mounted.as_mut() {
                Some(mounted) => mounted.call(call).await,
                None => Err(stopped()),
            }
        }
        .boxed();
        Carried {
            operation: Some(operation),
            task: None,
            runtime: self.inner.runtime.clone(),
        }
    }
}

/// `run` a call, as an operation of the hybrid VFS.
fn op<T: Send + 'static, U: Send + 'static>(
    carried: Carried<T>,
    then: impl FnOnce(T) -> U + Send + 'static,
) -> Op<U> {
    Box::pin(async move { carried.await.map(then).map_err(HybridFsError::from) })
}

/// The plugin's descriptor operations, given its exports.
macro_rules! descriptor {
    ($world:ident) => {
        $world.wasi_filesystem_types().descriptor()
    };
}

// ============================================================================
// Descriptors
// ============================================================================

/// A descriptor the sandbox holds on a plugin mount: the plugin's handle,
/// and nothing of a path.
pub struct PluginDescriptor {
    mount: PluginMount,
    handle: ResourceAny,
    kind: st::DescriptorType,
    flags: st::DescriptorFlags,
    /// The mount's root, which outlives the sandbox's handles on it.
    root: bool,
}

impl std::fmt::Debug for PluginDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginDescriptor")
            .field("kind", &self.kind)
            .field("flags", &self.flags)
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

fn refused(code: st::ErrorCode) -> HybridFsError {
    VfsError::Plugin(code).into()
}

impl PluginDescriptor {
    pub(crate) fn kind(&self) -> st::DescriptorType {
        self.kind
    }

    pub(crate) fn flags(&self) -> st::DescriptorFlags {
        self.flags
    }

    /// Whether `other` is on the same mount, which a rename or link needs.
    fn same_mount(&self, other: &PluginDescriptor) -> HybridFsResult<()> {
        if Arc::ptr_eq(&self.mount.inner, &other.mount.inner) {
            Ok(())
        } else {
            Err(VfsError::CrossDevice("between filesystems".to_string()).into())
        }
    }

    fn writable_file(&self) -> HybridFsResult<()> {
        if self.kind == st::DescriptorType::Directory {
            return Err(refused(st::ErrorCode::IsDirectory));
        }
        if !self.flags.contains(st::DescriptorFlags::WRITE) {
            return Err(refused(st::ErrorCode::BadDescriptor));
        }
        Ok(())
    }

    fn mutable(&self) -> HybridFsResult<()> {
        if self.mount.inner.read_only {
            Err(refused(st::ErrorCode::ReadOnly))
        } else {
            Ok(())
        }
    }

    pub(crate) fn stat(&self) -> Op<st::DescriptorStat> {
        let handle = self.handle;
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_stat(s, handle).await })
            }),
            stat,
        )
    }

    pub(crate) fn stat_at(&self, flags: st::PathFlags, path: String) -> Op<st::DescriptorStat> {
        let (handle, flags) = (self.handle, path_flags(flags));
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_stat_at(s, handle, flags, &path).await })
            }),
            stat,
        )
    }

    pub(crate) fn set_size(&self, size: u64) -> HybridFsResult<Op<()>> {
        self.writable_file()?;
        let handle = self.handle;
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_set_size(s, handle, size).await })
            }),
            drop,
        ))
    }

    pub(crate) fn set_times(
        &self,
        atim: st::NewTimestamp,
        mtim: st::NewTimestamp,
    ) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        let (handle, atim, mtim) = (self.handle, timestamp(atim), timestamp(mtim));
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_set_times(s, handle, atim, mtim).await })
            }),
            drop,
        ))
    }

    pub(crate) fn set_times_at(
        &self,
        flags: st::PathFlags,
        path: String,
        atim: st::NewTimestamp,
        mtim: st::NewTimestamp,
    ) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        let (handle, flags) = (self.handle, path_flags(flags));
        let (atim, mtim) = (timestamp(atim), timestamp(mtim));
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_set_times_at(s, handle, flags, &path, atim, mtim)
                        .await
                })
            }),
            drop,
        ))
    }

    pub(crate) fn read(&self, len: u64, offset: u64) -> Op<(Vec<u8>, bool)> {
        // What is read is held here, and the sandbox chooses how much to
        // ask for.
        let (handle, len) = (self.handle, len.min(MAX_READ_CHUNK as u64));
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_read(s, handle, len, offset).await })
            }),
            |read| read,
        )
    }

    pub(crate) fn write(&self, buf: Vec<u8>, offset: u64) -> HybridFsResult<Op<u64>> {
        self.writable_file()?;
        let handle = self.handle;
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_write(s, handle, &buf, offset).await })
            }),
            |written| written,
        ))
    }

    pub(crate) fn create_directory_at(&self, path: String) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        let handle = self.handle;
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_create_directory_at(s, handle, &path)
                        .await
                })
            }),
            drop,
        ))
    }

    pub(crate) fn open_at(
        &self,
        path_flags_: st::PathFlags,
        path: String,
        oflags: st::OpenFlags,
        flags: st::DescriptorFlags,
    ) -> HybridFsResult<Op<HybridDescriptor>> {
        let writes = flags.contains(st::DescriptorFlags::WRITE)
            || oflags.intersects(st::OpenFlags::CREATE | st::OpenFlags::TRUNCATE);
        if writes {
            self.mutable()?;
        }
        let handle = self.handle;
        let (pflags, oflags_, dflags) = (
            path_flags(path_flags_),
            open_flags(oflags),
            to_plugin_flags(flags),
        );
        let mount = self.mount.clone();
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    let opened = match descriptor!(w)
                        .call_open_at(&mut *s, handle, pflags, &path, oflags_, dflags)
                        .await?
                    {
                        Ok(opened) => opened,
                        Err(code) => return Ok(Err(code)),
                    };
                    match descriptor!(w).call_get_type(&mut *s, opened).await? {
                        Ok(kind) => Ok(Ok((opened, kind))),
                        Err(code) => {
                            opened.resource_drop_async(&mut *s).await?;
                            Ok(Err(code))
                        }
                    }
                })
            }),
            move |(opened, kind)| {
                HybridDescriptor::Plugin(PluginDescriptor {
                    mount,
                    handle: opened,
                    kind: dtype(kind),
                    flags,
                    root: false,
                })
            },
        ))
    }

    pub(crate) fn readlink_at(&self, path: String) -> Op<String> {
        let handle = self.handle;
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_readlink_at(s, handle, &path).await })
            }),
            |target| target,
        )
    }

    pub(crate) fn remove_directory_at(&self, path: String) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        let handle = self.handle;
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_remove_directory_at(s, handle, &path)
                        .await
                })
            }),
            drop,
        ))
    }

    pub(crate) fn unlink_file_at(&self, path: String) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        let handle = self.handle;
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_unlink_file_at(s, handle, &path).await })
            }),
            drop,
        ))
    }

    pub(crate) fn symlink_at(&self, target: String, path: String) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        let handle = self.handle;
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_symlink_at(s, handle, &target, &path)
                        .await
                })
            }),
            drop,
        ))
    }

    pub(crate) fn link_at(
        &self,
        old_flags: st::PathFlags,
        old_path: String,
        new: &PluginDescriptor,
        new_path: String,
    ) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        self.same_mount(new)?;
        let (handle, to, flags) = (self.handle, new.handle, path_flags(old_flags));
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_link_at(s, handle, flags, &old_path, to, &new_path)
                        .await
                })
            }),
            drop,
        ))
    }

    pub(crate) fn rename_at(
        &self,
        old_path: String,
        new: &PluginDescriptor,
        new_path: String,
    ) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        self.same_mount(new)?;
        let (handle, to) = (self.handle, new.handle);
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_rename_at(s, handle, &old_path, to, &new_path)
                        .await
                })
            }),
            drop,
        ))
    }

    pub(crate) fn metadata_hash(&self) -> Op<st::MetadataHashValue> {
        let handle = self.handle;
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_metadata_hash(s, handle).await })
            }),
            metadata_hash,
        )
    }

    pub(crate) fn metadata_hash_at(
        &self,
        flags: st::PathFlags,
        path: String,
    ) -> Op<st::MetadataHashValue> {
        let (handle, flags) = (self.handle, path_flags(flags));
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_metadata_hash_at(s, handle, flags, &path)
                        .await
                })
            }),
            metadata_hash,
        )
    }

    /// Whether `other` is the same file or directory: never one on another
    /// mount.
    pub(crate) fn is_same_object(&self, other: &PluginDescriptor) -> Op<bool> {
        if self.same_mount(other).is_err() {
            return Box::pin(std::future::ready(Ok(false)));
        }
        let (handle, other) = (self.handle, other.handle);
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_is_same_object(s, handle, other)
                        .await
                        .map(Ok)
                })
            }),
            |same| same,
        )
    }

    pub(crate) fn read_directory(&self) -> DirectoryListing {
        let handle = self.handle;
        let listing = self.mount.run(move |w, s| {
            Box::pin(async move {
                let types = w.wasi_filesystem_types();
                let stream = match types
                    .descriptor()
                    .call_read_directory(&mut *s, handle)
                    .await?
                {
                    Ok(stream) => stream,
                    Err(code) => return Ok(Err(code)),
                };
                let mut entries = Vec::new();
                let end = loop {
                    match types
                        .directory_entry_stream()
                        .call_read_directory_entry(&mut *s, stream)
                        .await?
                    {
                        Ok(Some(entry)) => entries.push(entry),
                        Ok(None) => break Ok(entries),
                        Err(code) => break Err(code),
                    }
                };
                stream.resource_drop_async(&mut *s).await?;
                Ok(end)
            })
        });
        Box::pin(async move {
            let entries = listing.await?;
            Ok(entries
                .into_iter()
                .map(|entry| st::DirectoryEntry {
                    type_: dtype(entry.type_),
                    name: entry.name,
                })
                .collect())
        })
    }

    /// Close the descriptor. The root stays the mount's.
    pub(crate) fn close(self) -> Option<Op<()>> {
        if self.root {
            return None;
        }
        let handle = self.handle;
        Some(op(
            self.mount.run(move |_, s| {
                Box::pin(async move { handle.resource_drop_async(s).await.map(Ok) })
            }),
            drop,
        ))
    }

    pub(crate) fn input_stream(&self, offset: u64) -> HybridFsResult<PluginInputStream> {
        if self.kind == st::DescriptorType::Directory {
            return Err(refused(st::ErrorCode::IsDirectory));
        }
        Ok(PluginInputStream {
            mount: self.mount.clone(),
            handle: self.handle,
            offset,
            buf: Bytes::new(),
            end: false,
            failed: None,
            pending: None,
        })
    }

    /// A write stream at `offset`, or appending when it is `None`.
    pub(crate) fn output_stream(&self, offset: Option<u64>) -> HybridFsResult<PluginOutputStream> {
        self.writable_file()?;
        Ok(PluginOutputStream {
            mount: self.mount.clone(),
            handle: self.handle,
            offset,
            buf: BytesMut::new(),
            failed: None,
            pending: None,
        })
    }
}

// ============================================================================
// Streams, over the plugin's positional reads and writes
// ============================================================================

fn stream_error(e: VfsError) -> StreamError {
    StreamError::LastOperationFailed(wasmtime::Error::new(e))
}

/// Poll `carried` once where it is, without waiting: an operation that can't
/// finish here goes on on a task of its own.
fn poll_once<T: Send + 'static>(carried: &mut Carried<T>) -> Option<VfsResult<T>> {
    match std::pin::Pin::new(carried).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => Some(result),
        Poll::Pending => None,
    }
}

/// A read stream over a plugin file. The read it has in flight is its own:
/// a `ready` that is dropped leaves it running, and the next one waits for
/// it.
pub(crate) struct PluginInputStream {
    mount: PluginMount,
    handle: ResourceAny,
    offset: u64,
    buf: Bytes,
    end: bool,
    failed: Option<VfsError>,
    pending: Option<Carried<(Vec<u8>, bool)>>,
}

#[async_trait::async_trait]
impl Pollable for PluginInputStream {
    async fn ready(&mut self) {
        if !self.buf.is_empty() || self.end || self.failed.is_some() {
            return;
        }
        if self.pending.is_none() {
            let (handle, offset) = (self.handle, self.offset);
            self.pending = Some(self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_read(s, handle, MAX_READ_CHUNK as u64, offset)
                        .await
                })
            }));
        }
        let Some(pending) = self.pending.as_mut() else {
            return;
        };
        let done = pending.await;
        self.pending = None;
        match done {
            Ok((data, end)) => {
                self.offset += data.len() as u64;
                self.end = end || data.is_empty();
                self.buf = Bytes::from(data);
            }
            Err(e) => self.failed = Some(e),
        }
    }
}

#[async_trait::async_trait]
impl InputStream for PluginInputStream {
    fn read(&mut self, size: usize) -> StreamResult<Bytes> {
        if let Some(e) = self.failed.take() {
            return Err(stream_error(e));
        }
        if !self.buf.is_empty() {
            let n = size.min(self.buf.len());
            return Ok(self.buf.split_to(n));
        }
        if self.end {
            return Err(StreamError::Closed);
        }
        Ok(Bytes::new())
    }
}

/// A write stream over a plugin file. What is written goes to the plugin
/// when the stream is flushed, polled or dropped, and that write, once
/// begun, is finished whatever becomes of the stream.
pub(crate) struct PluginOutputStream {
    mount: PluginMount,
    handle: ResourceAny,
    /// Where the next byte goes; `None` appends.
    offset: Option<u64>,
    buf: BytesMut,
    failed: Option<VfsError>,
    pending: Option<Carried<u64>>,
}

impl PluginOutputStream {
    /// Send what is buffered to the plugin, if nothing is in flight.
    fn start(&mut self) {
        if self.pending.is_some() || self.buf.is_empty() || self.failed.is_some() {
            return;
        }
        let (handle, offset) = (self.handle, self.offset);
        let data = self.buf.split().to_vec();
        let len = data.len() as u64;
        let mut carried = self.mount.run(move |w, s| {
            Box::pin(async move {
                match offset {
                    Some(at) => {
                        let written = descriptor!(w)
                            .call_write(&mut *s, handle, &data, at)
                            .await?;
                        Ok(written.and_then(|n| {
                            if n == len {
                                Ok(n)
                            } else {
                                Err(pt::ErrorCode::InsufficientSpace)
                            }
                        }))
                    }
                    // The new size is the plugin's to know; the stream only
                    // counts what it wrote.
                    None => Ok(w
                        .eryx_fs_plugin_plugin()
                        .call_append(&mut *s, handle, &data)
                        .await?
                        .map(|_| len)),
                }
            })
        });
        match poll_once(&mut carried) {
            Some(done) => self.finished(done),
            None => self.pending = Some(carried),
        }
    }

    /// A write to the plugin finished, having written `done` bytes.
    fn finished(&mut self, done: VfsResult<u64>) {
        match done {
            Ok(written) => {
                if let Some(at) = &mut self.offset {
                    *at += written;
                }
            }
            Err(e) => self.failed = Some(e),
        }
    }
}

#[async_trait::async_trait]
impl Pollable for PluginOutputStream {
    async fn ready(&mut self) {
        self.start();
        let Some(pending) = self.pending.as_mut() else {
            return;
        };
        let done = pending.await;
        self.pending = None;
        self.finished(done);
    }
}

#[async_trait::async_trait]
impl OutputStream for PluginOutputStream {
    fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
        if let Some(e) = self.failed.take() {
            return Err(stream_error(e));
        }
        self.buf.extend_from_slice(&bytes);
        Ok(())
    }

    fn flush(&mut self) -> StreamResult<()> {
        self.start();
        Ok(())
    }

    fn check_write(&mut self) -> StreamResult<usize> {
        if let Some(e) = self.failed.take() {
            return Err(stream_error(e));
        }
        if self.pending.is_some() || !self.buf.is_empty() {
            return Ok(0);
        }
        Ok(WRITE_CHUNK)
    }
}

impl Drop for PluginOutputStream {
    fn drop(&mut self) {
        // What was written and not yet flushed still goes to the plugin.
        self.start();
    }
}

// ============================================================================
// Conversions between the plugin's copy of wasi:filesystem's types and the
// sandbox's
// ============================================================================

macro_rules! same_enum {
    ($name:ident: $from:ty => $to:ty { $($v:ident),* $(,)? }) => {
        fn $name(e: $from) -> $to {
            type F = $from;
            type T = $to;
            match e { $(F::$v => T::$v),* }
        }
    };
}

same_enum!(error_code: pt::ErrorCode => st::ErrorCode {
    Access, WouldBlock, Already, BadDescriptor, Busy, Deadlock, Quota, Exist, FileTooLarge,
    IllegalByteSequence, InProgress, Interrupted, Invalid, Io, IsDirectory, Loop, TooManyLinks,
    MessageSize, NameTooLong, NoDevice, NoEntry, NoLock, InsufficientMemory, InsufficientSpace,
    NotDirectory, NotEmpty, NotRecoverable, Unsupported, NoTty, NoSuchDevice, Overflow,
    NotPermitted, Pipe, ReadOnly, InvalidSeek, TextFileBusy, CrossDevice,
});
same_enum!(dtype: pt::DescriptorType => st::DescriptorType {
    Unknown, BlockDevice, CharacterDevice, Directory, Fifo, SymbolicLink, RegularFile, Socket,
});

macro_rules! same_flags {
    ($name:ident: $from:ty => $to:ty { $($f:ident),* $(,)? }) => {
        fn $name(f: $from) -> $to {
            type F = $from;
            type T = $to;
            let mut out = T::empty();
            $(if f.contains(F::$f) { out |= T::$f; })*
            out
        }
    };
}

same_flags!(path_flags: st::PathFlags => pt::PathFlags { SYMLINK_FOLLOW });
same_flags!(open_flags: st::OpenFlags => pt::OpenFlags { CREATE, DIRECTORY, EXCLUSIVE, TRUNCATE });
same_flags!(to_plugin_flags: st::DescriptorFlags => pt::DescriptorFlags {
    READ, WRITE, FILE_INTEGRITY_SYNC, DATA_INTEGRITY_SYNC, REQUESTED_WRITE_SYNC, MUTATE_DIRECTORY,
});

fn datetime(d: wall_clock::Datetime) -> st::Datetime {
    st::Datetime {
        seconds: d.seconds,
        nanoseconds: d.nanoseconds,
    }
}

fn stat(s: pt::DescriptorStat) -> st::DescriptorStat {
    st::DescriptorStat {
        type_: dtype(s.type_),
        link_count: s.link_count,
        size: s.size,
        data_access_timestamp: s.data_access_timestamp.map(datetime),
        data_modification_timestamp: s.data_modification_timestamp.map(datetime),
        status_change_timestamp: s.status_change_timestamp.map(datetime),
    }
}

fn timestamp(t: st::NewTimestamp) -> pt::NewTimestamp {
    match t {
        st::NewTimestamp::NoChange => pt::NewTimestamp::NoChange,
        st::NewTimestamp::Now => pt::NewTimestamp::Now,
        st::NewTimestamp::Timestamp(d) => pt::NewTimestamp::Timestamp(wall_clock::Datetime {
            seconds: d.seconds,
            nanoseconds: d.nanoseconds,
        }),
    }
}

fn metadata_hash(h: pt::MetadataHashValue) -> st::MetadataHashValue {
    st::MetadataHashValue {
        lower: h.lower,
        upper: h.upper,
    }
}
