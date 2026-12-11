//! A filesystem that runs in the sandbox as a guest of its own, mounted by
//! routing a mount's descriptors to it: see [`GuestFsMount`].
//!
//! A filesystem guest exports plain `wasi:filesystem` and
//! `eryx:guest-fs/mount` (`wit-guest-fs/guest-fs.wit`), and imports the
//! wall clock, the `wasi:io` types the filesystem interface refers to, and
//! the disk it is kept on (`eryx:disk/device`, `wit-disk`), nothing else.
//! For each descriptor the sandbox holds on the mount, the hybrid VFS keeps
//! the guest's own descriptor and forwards each call to it. A path goes on as
//! the sandbox gave it: the host never resolves one, and `.`, `..`, links
//! and the layout are the guest's business.
//!
//! ```text
//!  the sandbox's program            the host                     the filesystem guest
//!        |  wasi:filesystem            |                              |
//!        +---- descriptor, path -----> | the guest's descriptor ----> | paths, inodes, layout
//!                                      | <------ get/put(index) ----- |
//!                                      |  the disk: chunks by index,  |
//!                                      |  stored under their hash     |
//! ```
//!
//! The disk stays the host's (`eryx_disk::Disk`): the guest names chunks
//! by their index and the host decides which object each is, so a guest can
//! only ever reach the chunks of the version it was given and what it wrote,
//! and the root of what a run leaves is computed here, from what was stored.

use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::disk::{Device, DeviceError};
use bytes::{Bytes, BytesMut};
use futures::future::{BoxFuture, FutureExt as _};
use tokio::sync::Mutex;
use wasmtime::component::{Component, HasData, HasSelf, Linker, ResourceAny, ResourceTable};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi_io::poll::Pollable;
use wasmtime_wasi_io::streams::{InputStream, OutputStream, StreamError, StreamResult};

use crate::error::{VfsError, VfsResult};
use crate::guest_common::{Carried, Memory, stopped};
use crate::hybrid::HybridDescriptor;
use crate::hybrid_bindings::{HybridFsError, HybridFsResult, types as st};
use crate::hybrid_host::Op;
use crate::streams::MAX_READ_CHUNK;

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit-guest-fs",
        world: "eryx:guest-fs/guest-fs",
        imports: { default: async },
        exports: { default: async },
        with: {
            "wasi:io/error": wasmtime_wasi_io::bindings::wasi::io::error,
            "wasi:io/streams": wasmtime_wasi_io::bindings::wasi::io::streams,
            "wasi:io/poll": wasmtime_wasi_io::bindings::wasi::io::poll,
        },
    });
}

mod disk_bindings {
    wasmtime::component::bindgen!({
        path: "wit-disk",
        world: "on-disk",
        imports: { default: async },
    });
}

use bindings::exports::eryx::guest_fs::mount as gm;
use bindings::exports::wasi::filesystem::types as pt;
use bindings::wasi::clocks::wall_clock;
use disk_bindings::eryx::disk::device;

/// The interfaces a filesystem guest must export.
const EXPORTS: [&str; 2] = ["wasi:filesystem/types@0.2.12", "eryx:guest-fs/mount@0.3.0"];
/// How often a guest that is computing lets other tasks run, and how finely
/// its time limit is checked.
const TICK: Duration = Duration::from_millis(10);
/// Most bytes a write stream buffers before it sends them to the guest,
/// matching what the other storages' streams advertise through
/// `check-write`.
const WRITE_CHUNK: usize = 64 * 1024;
/// Entries one call takes from a guest's directory listing.
const LIST_PAGE: usize = 256;
/// Longest name a directory listing passes on, in bytes: POSIX's
/// `PATH_MAX`, far longer than any name a filesystem keeps.
const MAX_NAME: usize = 4096;

// ============================================================================
// The guest, compiled
// ============================================================================

/// A filesystem guest, compiled: shared by every mount of it.
#[derive(Clone)]
pub struct GuestFs {
    engine: Engine,
    pre: bindings::GuestFsPre<GuestFsState>,
}

impl std::fmt::Debug for GuestFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestFs").finish_non_exhaustive()
    }
}

impl GuestFs {
    /// Compile a filesystem guest from the bytes of its component, such as
    /// `eryx-guest-fs` (built with `mise run build-fs-guest`).
    ///
    /// # Errors
    ///
    /// If the bytes are not a component, it doesn't export `wasi:filesystem`
    /// and `eryx:guest-fs/mount`, or it imports anything but its disk, the
    /// wall clock and `wasi:io`.
    pub fn new(component: &[u8]) -> anyhow::Result<Self> {
        let mut config = Config::new();
        // The guest yields at every tick, which is what lets a call that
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
        // Nothing else is offered, so a guest that imports anything else
        // isn't started.
        let mut linker = Linker::<GuestFsState>::new(&engine);
        wasmtime_wasi_io::add_to_linker_async(&mut linker).map_err(anyhow::Error::from)?;
        wall_clock::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(anyhow::Error::from)?;
        device::add_to_linker::<_, Attached>(&mut linker, |state| Host(&state.device))
            .map_err(anyhow::Error::from)?;
        let pre = linker
            .instantiate_pre(&component)
            .map_err(anyhow::Error::from)?;
        let pre = bindings::GuestFsPre::new(pre).map_err(anyhow::Error::from)?;

        let weak = engine.weak();
        std::thread::Builder::new()
            .name("eryx-guest-fs".to_string())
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
// A guest's store
// ============================================================================

/// What a filesystem guest keeps its files in, shared with whoever mounted
/// it: they keep their own handle, typed, and have the device to themselves
/// again once the mount has ended.
pub type SharedDevice = Arc<Mutex<dyn Device>>;

/// What a guest's store holds.
pub(crate) struct GuestFsState {
    table: ResourceTable,
    device: SharedDevice,
    memory: Memory,
}

impl wasmtime_wasi_io::IoView for GuestFsState {
    fn table(&mut self) -> &mut ResourceTable {
        &mut self.table
    }
}

impl wall_clock::Host for GuestFsState {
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

/// The device a guest's calls go to.
struct Host<'a>(&'a SharedDevice);

/// Says that a guest's calls to its disk are served by a [`Host`].
struct Attached;

impl HasData for Attached {
    type Data<'a> = Host<'a>;
}

fn device_error(e: DeviceError) -> device::Error {
    match e {
        DeviceError::OutOfRange => device::Error::OutOfRange,
        DeviceError::TooLarge => device::Error::TooLarge,
        DeviceError::ReadOnly => device::Error::ReadOnly,
        DeviceError::NoSpace => device::Error::NoSpace,
        DeviceError::Failed => device::Error::Failed,
    }
}

// Everything the guest passes here is a number, which the device checks
// against its geometry, or bytes, which go to the device as they are.
impl device::Host for Host<'_> {
    async fn get_geometry(&mut self) -> device::Geometry {
        let geometry = self.0.lock().await.geometry();
        device::Geometry {
            chunk_max: geometry.chunk_max,
            chunk_count: geometry.chunk_count,
        }
    }

    async fn get(&mut self, index: u32) -> Result<Option<Vec<u8>>, device::Error> {
        let chunk = self.0.lock().await.get(index).await;
        chunk
            .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
            .map_err(device_error)
    }

    async fn put(&mut self, index: u32, data: Vec<u8>) -> Result<(), device::Error> {
        let mut device = self.0.lock().await;
        device
            .put(index, Bytes::from(data))
            .await
            .map_err(device_error)
    }

    async fn discard(&mut self, first: u32, count: u32) -> Result<(), device::Error> {
        let mut device = self.0.lock().await;
        device.discard(first, count).await.map_err(device_error)
    }

    async fn flush(&mut self) -> Result<(), device::Error> {
        self.0.lock().await.flush().await.map_err(device_error)
    }
}

// ============================================================================
// A mount
// ============================================================================

/// How to mount a filesystem guest.
#[derive(Debug, Clone)]
pub struct GuestFsOptions {
    /// Refuse every change. The guest is told so, descriptors with write
    /// access are refused here too, and nothing is stored.
    pub read_only: bool,
    /// Start an empty filesystem if the disk holds none.
    pub format: bool,
    /// Most memory the guest may use. Default 512 MiB.
    pub max_memory: usize,
    /// Most of that memory the guest keeps of the file data it decoded,
    /// for reads that come back to it. A run that reads more than this, in
    /// no order, decodes the same chunks again and again. Default 32 MiB.
    pub pack_cache_bytes: usize,
    /// Longest one call into the guest may take, the disk included.
    /// Default two minutes.
    pub call_timeout: Duration,
}

impl Default for GuestFsOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            format: false,
            max_memory: 512 << 20,
            pack_cache_bytes: 32 << 20,
            call_timeout: Duration::from_secs(120),
        }
    }
}

/// How full a mounted filesystem is, in bytes of its disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestFsUsage {
    /// All it has to keep things in.
    pub total_bytes: u64,
    /// What file data can still be given.
    pub free_bytes: u64,
    /// What its own records take: names, inodes, where a file's bytes are.
    pub meta_bytes: u64,
    /// File data in use.
    pub used_bytes: u64,
    /// File data nothing refers to any more, and not yet free.
    pub dead_bytes: u64,
    /// Files, directories and links.
    pub entries: u64,
}

/// What a guest's answer to a call is: its own, a trap, or none in time.
type Answer<T> = wasmtime::Result<Result<T, pt::ErrorCode>>;

struct Mounted {
    store: Store<GuestFsState>,
    world: bindings::GuestFs,
    timeout: Duration,
    /// The guest trapped or ran out of time: its memory is in no known
    /// state, so it is not called again.
    failed: bool,
}

impl Mounted {
    async fn call<T, F>(&mut self, call: F) -> VfsResult<T>
    where
        F: for<'a> FnOnce(
            &'a bindings::GuestFs,
            &'a mut Store<GuestFsState>,
        ) -> BoxFuture<'a, Answer<T>>,
    {
        if self.failed {
            return Err(stopped());
        }
        let answer = tokio::time::timeout(self.timeout, call(&self.world, &mut self.store)).await;
        match answer {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(code))) => Err(VfsError::Guest(error_code(code))),
            // A trap, or a call cut off part-way: either way the guest is
            // not where it should be.
            Ok(Err(_)) | Err(_) => {
                self.failed = true;
                Err(stopped())
            }
        }
    }

    /// Make one call of the guest's `mount` interface, whose errors are
    /// words: what it answered, a trap, or none in time.
    async fn lifecycle<T, F>(&mut self, call: F) -> VfsResult<T>
    where
        F: for<'a> FnOnce(
            &'a gm::Guest,
            &'a mut Store<GuestFsState>,
        ) -> BoxFuture<'a, wasmtime::Result<Result<T, String>>>,
    {
        if self.failed {
            return Err(stopped());
        }
        let answer = tokio::time::timeout(
            self.timeout,
            call(self.world.eryx_guest_fs_mount(), &mut self.store),
        )
        .await;
        match answer {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(why))) => Err(VfsError::Storage(why)),
            Ok(Err(_)) | Err(_) => {
                self.failed = true;
                Err(stopped())
            }
        }
    }
}

struct Inner {
    mounted: Mutex<Option<Mounted>>,
    /// The guest's root directory.
    root: ResourceAny,
    read_only: bool,
    runtime: tokio::runtime::Handle,
}

/// A filesystem a guest serves: one instance of the guest, mounted on a
/// disk. Mount it in a sandbox with a volume mount; its clones are the same
/// mount.
///
/// Operations run one at a time, in the order they began, and one that has
/// begun is carried to its end whatever becomes of its caller (where it was
/// first polled if it finishes there, and otherwise on a task of its own).
/// A guest that traps or runs out of time is not called again, and what it
/// had not stored is lost.
#[derive(Clone)]
pub struct GuestFsMount {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for GuestFsMount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestFsMount")
            .field("read_only", &self.inner.read_only)
            .finish_non_exhaustive()
    }
}

/// What a mount left, once unmounted.
#[derive(Debug)]
pub struct Unmounted {
    /// Whether everything the filesystem held reached its disk as one
    /// consistent state. If not, the disk still has every state flushed
    /// before.
    pub synced: VfsResult<()>,
    /// The most memory the guest had, in bytes: what
    /// [`GuestFsOptions::max_memory`] is a limit on.
    pub memory_peak: usize,
}

impl GuestFsMount {
    /// Start `fs` on `device` and mount the filesystem it holds. Whoever
    /// mounts keeps their own handle on `device`, and has it to themselves
    /// again once the mount has ended ([`unmount`](Self::unmount) or
    /// [`abandon`](Self::abandon)): with `eryx_disk::Disk`, that is when
    /// the run's version is made from what was stored.
    ///
    /// Must be called within a Tokio runtime: an operation whose caller goes
    /// away is finished on it.
    ///
    /// # Errors
    ///
    /// If the guest doesn't start, or can't mount what the disk holds.
    pub async fn mount<D: Device + 'static>(
        fs: &GuestFs,
        device: Arc<Mutex<D>>,
        options: GuestFsOptions,
    ) -> VfsResult<Self> {
        let start =
            |e: wasmtime::Error| VfsError::Storage(format!("the filesystem did not start: {e}"));
        let state = GuestFsState {
            table: ResourceTable::new(),
            device,
            memory: Memory {
                limit: options.max_memory,
                peak: 0,
            },
        };
        let mut store = Store::new(&fs.engine, state);
        store.limiter(|state| &mut state.memory);
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);
        let world = fs.pre.instantiate_async(&mut store).await.map_err(start)?;
        let mounting = tokio::time::timeout(
            options.call_timeout,
            world.eryx_guest_fs_mount().call_mount(
                &mut store,
                options.read_only,
                options.format,
                options.pack_cache_bytes as u64,
            ),
        )
        .await;
        let root = match mounting {
            Ok(Ok(Ok(root))) => root,
            Ok(Ok(Err(refusal))) => {
                return Err(VfsError::Storage(format!(
                    "the filesystem could not be mounted: {refusal}"
                )));
            }
            Ok(Err(e)) => return Err(start(e)),
            Err(_) => {
                return Err(VfsError::Storage(
                    "the filesystem took too long to mount".to_string(),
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

    /// Store everything the filesystem holds on its disk, as one consistent
    /// state, and end the mount. Every operation on it fails afterwards, and
    /// the device is no longer the mount's, whether or not it was all
    /// stored ([`Unmounted::synced`]). A read-only mount stores nothing: it
    /// is ended.
    ///
    /// # Errors
    ///
    /// If the mount already ended.
    pub async fn unmount(&self) -> VfsResult<Unmounted> {
        let mut mounted = self.inner.mounted.lock().await.take().ok_or_else(stopped)?;
        let synced = if self.inner.read_only {
            Ok(())
        } else {
            mounted
                .lifecycle(|g, s| Box::pin(async move { g.call_unmount(s).await }))
                .await
        };
        Ok(Unmounted {
            synced,
            memory_peak: mounted.store.data().memory.peak,
        })
    }

    /// End the mount without storing anything more. Every operation on it
    /// fails afterwards, and the device is no longer the mount's.
    pub async fn abandon(&self) {
        self.inner.mounted.lock().await.take();
    }

    /// How full the filesystem is.
    ///
    /// # Errors
    ///
    /// If the mount ended, or the guest could not say.
    pub async fn usage(&self) -> VfsResult<GuestFsUsage> {
        let usage = self
            .lifecycle(|g, s| Box::pin(async move { g.call_get_usage(s).await }))
            .await?;
        Ok(GuestFsUsage {
            total_bytes: usage.total_bytes,
            free_bytes: usage.free_bytes,
            meta_bytes: usage.meta_bytes,
            used_bytes: usage.used_bytes,
            dead_bytes: usage.dead_bytes,
            entries: usage.nodes,
        })
    }

    /// What doesn't hold of the filesystem: a line for each problem, none
    /// if it is sound. With `data`, every file's data is read too.
    ///
    /// # Errors
    ///
    /// If the mount ended, or the guest could not check.
    pub async fn check(&self, data: bool) -> VfsResult<Vec<String>> {
        self.lifecycle(move |g, s| Box::pin(async move { g.call_check(s, data).await }))
            .await
    }

    /// A call of the guest's `mount` interface, carried to its end.
    async fn lifecycle<T, F>(&self, call: F) -> VfsResult<T>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a gm::Guest,
                &'a mut Store<GuestFsState>,
            ) -> BoxFuture<'a, wasmtime::Result<Result<T, String>>>
            + Send
            + 'static,
    {
        let inner = self.inner.clone();
        let operation = async move {
            let mut mounted = inner.mounted.lock().await;
            match mounted.as_mut() {
                Some(mounted) => mounted.lifecycle(call).await,
                None => Err(stopped()),
            }
        }
        .boxed();
        Carried {
            operation: Some(operation),
            task: None,
            runtime: self.inner.runtime.clone(),
        }
        .await
    }

    /// The root directory, as a sandbox descriptor, for the mount at `at`
    /// (a normalized sandbox path).
    pub(crate) fn root_descriptor(&self, at: &str) -> GuestFsDescriptor {
        let mut flags = st::DescriptorFlags::READ;
        if !self.inner.read_only {
            flags |= st::DescriptorFlags::MUTATE_DIRECTORY;
        }
        GuestFsDescriptor {
            mount: self.clone(),
            at: Arc::from(at),
            guest: Arc::new(GuestHandle {
                mount: self.clone(),
                handle: self.inner.root,
                root: true,
            }),
            kind: st::DescriptorType::Directory,
            flags,
        }
    }

    /// Make `call` on the guest: one at a time, carried to its end.
    fn run<T, F>(&self, call: F) -> Carried<T>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a bindings::GuestFs,
                &'a mut Store<GuestFsState>,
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

/// The guest's descriptor operations, given its exports.
macro_rules! descriptor {
    ($world:ident) => {
        $world.wasi_filesystem_types().descriptor()
    };
}

// ============================================================================
// Descriptors
// ============================================================================

/// A descriptor the sandbox holds on a guest filesystem's mount: the guest's handle,
/// and nothing of a path.
pub struct GuestFsDescriptor {
    mount: GuestFsMount,
    /// Where the sandbox has the mount: see [`GuestFsDescriptor::symlink_at`].
    at: Arc<str>,
    guest: Arc<GuestHandle>,
    kind: st::DescriptorType,
    flags: st::DescriptorFlags,
}

impl std::fmt::Debug for GuestFsDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestFsDescriptor")
            .field("kind", &self.kind)
            .field("flags", &self.flags)
            .field("root", &self.guest.root)
            .finish_non_exhaustive()
    }
}

/// The guest's own descriptor behind a sandbox's, shared with the streams
/// opened on it. The guest drops it once the last of them goes, so a stream
/// may outlive its descriptor, as WASI has it. A descriptor its sandbox
/// never closed (a program that exits with files open, an open whose
/// caller went away) is dropped all the same, so the guest lets go of what
/// it held for it.
struct GuestHandle {
    mount: GuestFsMount,
    handle: ResourceAny,
    /// The mount's root, which outlives the sandbox's handles on it.
    root: bool,
}

impl Drop for GuestHandle {
    fn drop(&mut self) {
        if self.root {
            return;
        }
        // After whatever the guest was asked before: its calls are made one
        // at a time, in the order they began.
        let handle = self.handle;
        let mut closing = self
            .mount
            .run(move |_, s| Box::pin(async move { handle.resource_drop_async(s).await.map(Ok) }));
        let _ = poll_once(&mut closing);
    }
}

/// A link's target as the guest keeps it, for a mount at `at`: see
/// [`GuestFsDescriptor::symlink_at`].
fn target_inside(at: &str, target: String) -> HybridFsResult<String> {
    if !target.starts_with('/') || at == "/" {
        return Ok(target);
    }
    match target.strip_prefix(at) {
        Some("") => Ok("/".to_string()),
        Some(rest) if rest.starts_with('/') => Ok(rest.to_string()),
        _ => Err(VfsError::PermissionDenied(format!(
            "{target}: a symbolic link out of the filesystem mounted at {at}"
        ))
        .into()),
    }
}

/// A target the guest keeps, as the sandbox reads it.
fn target_outside(at: &str, target: String) -> String {
    if !target.starts_with('/') || at == "/" {
        return target;
    }
    match target.as_str() {
        "/" => at.to_string(),
        _ => format!("{at}{target}"),
    }
}

fn refused(code: st::ErrorCode) -> HybridFsError {
    VfsError::Guest(code).into()
}

impl GuestFsDescriptor {
    pub(crate) fn kind(&self) -> st::DescriptorType {
        self.kind
    }

    pub(crate) fn flags(&self) -> st::DescriptorFlags {
        self.flags
    }

    /// Whether `other` is on the same mount, which a rename or link needs.
    fn same_mount(&self, other: &GuestFsDescriptor) -> HybridFsResult<()> {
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

    /// Check a path the sandbox gives this descriptor as the hybrid VFS
    /// checks one on any of its mounts: relative, and not out of the mount
    /// (`EPERM`). A path that climbs above a directory below the mount's
    /// root is the guest's to resolve, which takes the root as its own
    /// parent: nothing leads out of a filesystem. The sandbox's absolute
    /// paths, and those from its working directory, come to the root.
    fn inside(&self, path: &str) -> HybridFsResult<()> {
        let escapes = || VfsError::PermissionDenied(format!("{path}: out of the mount")).into();
        if path.starts_with('/') {
            return Err(escapes());
        }
        if self.guest.root {
            let mut depth = 0usize;
            for name in path.split('/') {
                match name {
                    "" | "." => {}
                    ".." => depth = depth.checked_sub(1).ok_or_else(escapes)?,
                    _ => depth += 1,
                }
            }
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
        let handle = self.guest.handle;
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_stat(s, handle).await })
            }),
            stat,
        )
    }

    pub(crate) fn stat_at(
        &self,
        flags: st::PathFlags,
        path: String,
    ) -> HybridFsResult<Op<st::DescriptorStat>> {
        self.inside(&path)?;
        let (handle, flags) = (self.guest.handle, path_flags(flags));
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_stat_at(s, handle, flags, &path).await })
            }),
            stat,
        ))
    }

    pub(crate) fn set_size(&self, size: u64) -> HybridFsResult<Op<()>> {
        self.writable_file()?;
        let handle = self.guest.handle;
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
        let (handle, atim, mtim) = (self.guest.handle, timestamp(atim), timestamp(mtim));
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
        self.inside(&path)?;
        let (handle, flags) = (self.guest.handle, path_flags(flags));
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
        let (handle, len) = (self.guest.handle, len.min(MAX_READ_CHUNK as u64));
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_read(s, handle, len, offset).await })
            }),
            // No more than was asked for, whatever the guest answers.
            move |(mut data, end)| {
                let more = data.len() as u64 > len;
                data.truncate(len as usize);
                (data, end && !more)
            },
        )
    }

    pub(crate) fn write(&self, buf: Vec<u8>, offset: u64) -> HybridFsResult<Op<u64>> {
        self.writable_file()?;
        let handle = self.guest.handle;
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_write(s, handle, &buf, offset).await })
            }),
            |written| written,
        ))
    }

    pub(crate) fn create_directory_at(&self, path: String) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        self.inside(&path)?;
        let handle = self.guest.handle;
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
        self.inside(&path)?;
        let writes = flags.contains(st::DescriptorFlags::WRITE)
            || oflags.intersects(st::OpenFlags::CREATE | st::OpenFlags::TRUNCATE);
        if writes {
            self.mutable()?;
        }
        let handle = self.guest.handle;
        let (pflags, oflags_, dflags) = (
            path_flags(path_flags_),
            open_flags(oflags),
            to_guest_flags(flags),
        );
        let (mount, at, inherited) = (self.mount.clone(), self.at.clone(), self.flags);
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
                let kind = dtype(kind);
                // As the guest has it: a directory may be changed through
                // if its parent may.
                let flags = match kind {
                    st::DescriptorType::Directory => {
                        flags | (inherited & st::DescriptorFlags::MUTATE_DIRECTORY)
                    }
                    _ => flags,
                };
                HybridDescriptor::GuestFs(GuestFsDescriptor {
                    guest: Arc::new(GuestHandle {
                        mount: mount.clone(),
                        handle: opened,
                        root: false,
                    }),
                    mount,
                    at,
                    kind,
                    flags,
                })
            },
        ))
    }

    /// A link's target, as [`symlink_at`](Self::symlink_at) was given it.
    pub(crate) fn readlink_at(&self, path: String) -> HybridFsResult<Op<String>> {
        self.inside(&path)?;
        let handle = self.guest.handle;
        let at = self.at.clone();
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_readlink_at(s, handle, &path).await })
            }),
            move |target| target_outside(&at, target),
        ))
    }

    pub(crate) fn remove_directory_at(&self, path: String) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        self.inside(&path)?;
        let handle = self.guest.handle;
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
        self.inside(&path)?;
        let handle = self.guest.handle;
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_unlink_file_at(s, handle, &path).await })
            }),
            drop,
        ))
    }

    /// Make a symbolic link to `target`.
    ///
    /// The guest follows a link itself, from the link's directory, or from
    /// the filesystem's root for an absolute target: a filesystem is its
    /// own namespace, wherever it is mounted. An absolute target is a path
    /// in the sandbox, though, so the guest keeps one inside the mount
    /// without the mount point (and [`readlink_at`](Self::readlink_at) puts
    /// it back), and one outside the mount, which the guest can't follow,
    /// can't be made (`EPERM`).
    pub(crate) fn symlink_at(&self, target: String, path: String) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        self.inside(&path)?;
        let target = target_inside(&self.at, target)?;
        let handle = self.guest.handle;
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
        new: &GuestFsDescriptor,
        new_path: String,
    ) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        self.same_mount(new)?;
        self.inside(&old_path)?;
        new.inside(&new_path)?;
        let (handle, to, flags) = (self.guest.handle, new.guest.handle, path_flags(old_flags));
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
        new: &GuestFsDescriptor,
        new_path: String,
    ) -> HybridFsResult<Op<()>> {
        self.mutable()?;
        self.same_mount(new)?;
        self.inside(&old_path)?;
        new.inside(&new_path)?;
        let (handle, to) = (self.guest.handle, new.guest.handle);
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
        let handle = self.guest.handle;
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
    ) -> HybridFsResult<Op<st::MetadataHashValue>> {
        self.inside(&path)?;
        let (handle, flags) = (self.guest.handle, path_flags(flags));
        Ok(op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    descriptor!(w)
                        .call_metadata_hash_at(s, handle, flags, &path)
                        .await
                })
            }),
            metadata_hash,
        ))
    }

    /// Whether `other` is the same file or directory: never one on another
    /// mount.
    pub(crate) fn is_same_object(&self, other: &GuestFsDescriptor) -> Op<bool> {
        if self.same_mount(other).is_err() {
            return Box::pin(std::future::ready(Ok(false)));
        }
        let (handle, other) = (self.guest.handle, other.guest.handle);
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

    /// Start the guest's listing of the directory, which is read a page at
    /// a time as the sandbox reads it.
    pub(crate) fn read_directory(&self) -> Op<GuestFsListing> {
        let handle = self.guest.handle;
        let mount = self.mount.clone();
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move { descriptor!(w).call_read_directory(s, handle).await })
            }),
            move |stream| GuestFsListing { mount, stream },
        )
    }

    /// Close the descriptor. The guest's own goes once nothing uses it
    /// (see [`GuestHandle`]): now, unless a stream opened on it is still
    /// open. The root stays the mount's.
    pub(crate) fn close(self) -> Option<Op<()>> {
        drop(self);
        None
    }

    pub(crate) fn input_stream(&self, offset: u64) -> HybridFsResult<GuestFsInputStream> {
        if self.kind == st::DescriptorType::Directory {
            return Err(refused(st::ErrorCode::IsDirectory));
        }
        Ok(GuestFsInputStream {
            mount: self.mount.clone(),
            guest: Arc::clone(&self.guest),
            offset,
            buf: Bytes::new(),
            end: false,
            failed: None,
            pending: None,
        })
    }

    /// A write stream at `offset`, or appending when it is `None`.
    pub(crate) fn output_stream(&self, offset: Option<u64>) -> HybridFsResult<GuestFsOutputStream> {
        self.writable_file()?;
        Ok(GuestFsOutputStream {
            mount: self.mount.clone(),
            guest: Arc::clone(&self.guest),
            offset,
            buf: BytesMut::new(),
            failed: None,
            pending: None,
        })
    }
}

/// A directory's entries as its guest lists them, taken a page at a time as
/// the sandbox reads them: the host holds one page of a listing, however
/// many entries the directory has or the guest gives.
pub(crate) struct GuestFsListing {
    mount: GuestFsMount,
    stream: ResourceAny,
}

impl GuestFsListing {
    /// The next entries, at most [`LIST_PAGE`] of them, and whether the
    /// listing ends with them.
    pub(crate) fn page(&self) -> Op<(Vec<st::DirectoryEntry>, bool)> {
        let stream = self.stream;
        op(
            self.mount.run(move |w, s| {
                Box::pin(async move {
                    let listing = w.wasi_filesystem_types().directory_entry_stream();
                    let mut page = Vec::new();
                    while page.len() < LIST_PAGE {
                        match listing.call_read_directory_entry(&mut *s, stream).await? {
                            Ok(Some(entry)) if entry.name.len() > MAX_NAME => {
                                return Ok(Err(pt::ErrorCode::NameTooLong));
                            }
                            Ok(Some(entry)) => page.push(entry),
                            Ok(None) => return Ok(Ok((page, true))),
                            Err(code) => return Ok(Err(code)),
                        }
                    }
                    Ok(Ok((page, false)))
                })
            }),
            |(page, ended)| {
                let page = page
                    .into_iter()
                    .map(|entry| st::DirectoryEntry {
                        type_: dtype(entry.type_),
                        name: entry.name,
                    })
                    .collect();
                (page, ended)
            },
        )
    }
}

impl Drop for GuestFsListing {
    fn drop(&mut self) {
        // The guest's listing goes too, once a page still being read is.
        let stream = self.stream;
        let mut closing = self
            .mount
            .run(move |_, s| Box::pin(async move { stream.resource_drop_async(s).await.map(Ok) }));
        let _ = poll_once(&mut closing);
    }
}

// ============================================================================
// Streams, over the guest's positional reads and writes
// ============================================================================

fn stream_error(e: VfsError) -> StreamError {
    StreamError::LastOperationFailed(wasmtime::Error::new(e))
}

/// Poll `carried` once where it is, without waiting: an operation that can't
/// finish here goes on on a task of its own.
fn poll_once<T: Send + 'static>(carried: &mut Carried<T>) -> Option<VfsResult<T>> {
    // A drop may be anywhere, and a call into the guest sets a timer.
    let _runtime = carried.runtime.enter();
    match std::pin::Pin::new(carried).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => Some(result),
        Poll::Pending => None,
    }
}

/// A read stream over a guest's file. The read it has in flight is its own:
/// a `ready` that is dropped leaves it running, and the next one waits for
/// it.
pub(crate) struct GuestFsInputStream {
    mount: GuestFsMount,
    /// The guest's descriptor, which the stream keeps open.
    guest: Arc<GuestHandle>,
    offset: u64,
    buf: Bytes,
    end: bool,
    failed: Option<VfsError>,
    pending: Option<Carried<(Vec<u8>, bool)>>,
}

#[async_trait::async_trait]
impl Pollable for GuestFsInputStream {
    async fn ready(&mut self) {
        if !self.buf.is_empty() || self.end || self.failed.is_some() {
            return;
        }
        if self.pending.is_none() {
            let (handle, offset) = (self.guest.handle, self.offset);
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
            Ok((mut data, end)) => {
                // No more than was asked for, whatever the guest answers.
                data.truncate(MAX_READ_CHUNK);
                self.offset += data.len() as u64;
                self.end = end || data.is_empty();
                self.buf = Bytes::from(data);
            }
            Err(e) => self.failed = Some(e),
        }
    }
}

#[async_trait::async_trait]
impl InputStream for GuestFsInputStream {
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

/// A write stream over a guest's file. What is written goes to the guest
/// when the stream is flushed, polled or dropped, and that write, once
/// begun, is finished whatever becomes of the stream. It holds no more than
/// `check-write` permits: a write past that traps, as WASI says it does.
pub(crate) struct GuestFsOutputStream {
    mount: GuestFsMount,
    /// The guest's descriptor, which the stream keeps open.
    guest: Arc<GuestHandle>,
    /// Where the next byte goes; `None` appends.
    offset: Option<u64>,
    buf: BytesMut,
    failed: Option<VfsError>,
    pending: Option<Carried<u64>>,
}

impl GuestFsOutputStream {
    /// Send what is buffered to the guest, if nothing is in flight.
    fn start(&mut self) {
        if self.pending.is_some() || self.buf.is_empty() || self.failed.is_some() {
            return;
        }
        let (handle, offset) = (self.guest.handle, self.offset);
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
                    // The new size is the guest's to know; the stream only
                    // counts what it wrote.
                    None => Ok(w
                        .eryx_guest_fs_mount()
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

    /// A write to the guest finished, having written `done` bytes.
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
impl Pollable for GuestFsOutputStream {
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
impl OutputStream for GuestFsOutputStream {
    fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
        if let Some(e) = self.failed.take() {
            return Err(stream_error(e));
        }
        if bytes.is_empty() {
            return Ok(());
        }
        // The buffer is the host's memory, which only `check_write` bounds:
        // wasmtime passes a WASI 0.2 `write` on without checking it.
        if self.pending.is_some() || self.buf.len() + bytes.len() > WRITE_CHUNK {
            return Err(StreamError::trap(
                "write not permitted: more than check-write allowed",
            ));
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

impl Drop for GuestFsOutputStream {
    fn drop(&mut self) {
        // What was written and not yet flushed still goes to the guest.
        self.start();
    }
}

// ============================================================================
// Conversions between the guest's copy of wasi:filesystem's types and the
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
same_flags!(to_guest_flags: st::DescriptorFlags => pt::DescriptorFlags {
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
