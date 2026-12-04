//! Storage on a volume, with the filesystem in the sandbox: see
//! [`VolumeStorage`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use eryx_volume::{Device, DeviceError};
use futures::future::BoxFuture;
use tokio::sync::Mutex;
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Config, Engine, ResourceLimiter, Store};

use crate::error::{VfsError, VfsResult};
use crate::storage::{DirEntry, Metadata, VfsStorage};

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit-volume",
        world: "filesystem-guest",
        imports: { default: async },
        exports: { default: async },
    });
}

use bindings::eryx::volume::{clock, device};
use bindings::exports::eryx::volume::filesystem::{Attr, Errno, Kind};

/// The volume's root directory, as the guest numbers it.
const ROOT: u64 = 1;
/// Most bytes passed to or asked of the guest in one call.
const PIECE: usize = 1 << 20;
/// Directory entries asked of the guest in one call.
const PAGE: u32 = 1024;
/// The longest path the filesystem resolves, in bytes.
const MAX_PATH: usize = 4096;
/// How often a guest that is computing lets other tasks run, and how finely
/// its time limit is checked.
const TICK: Duration = Duration::from_millis(10);

/// The filesystem guest, compiled: shared by every volume mounted with it.
#[derive(Clone)]
pub struct VolumeFs {
    engine: Engine,
    component: Component,
}

impl std::fmt::Debug for VolumeFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeFs").finish_non_exhaustive()
    }
}

impl VolumeFs {
    /// Compile the filesystem guest from the bytes of its component
    /// (`eryx-guest-fs`, built with `mise run build-fs-guest`).
    ///
    /// # Errors
    ///
    /// If the bytes are not a component, or it imports anything but a volume
    /// and a clock.
    pub fn new(component: &[u8]) -> anyhow::Result<Self> {
        let mut config = Config::new();
        // The guest yields at every tick, which is what lets a call that
        // never returns be stopped.
        config.epoch_interruption(true);
        let engine = Engine::new(&config).map_err(anyhow::Error::from)?;
        let component = Component::new(&engine, component).map_err(anyhow::Error::from)?;
        // Nothing else is offered, so nothing else may be asked for: the
        // filesystem gets chunks and the time.
        let allowed = ["eryx:volume/device@0.1.0", "eryx:volume/clock@0.1.0"];
        let kind = component.component_type();
        if let Some((other, _)) = kind
            .imports(&engine)
            .find(|(name, _)| !allowed.contains(name))
        {
            anyhow::bail!("the filesystem guest imports {other}");
        }

        let weak = engine.weak();
        std::thread::Builder::new()
            .name("eryx-volume-fs".to_string())
            .spawn(move || {
                // Ends with the engine.
                while let Some(engine) = weak.upgrade() {
                    engine.increment_epoch();
                    drop(engine);
                    std::thread::sleep(TICK);
                }
            })?;
        Ok(Self { engine, component })
    }
}

/// How to mount a volume.
#[derive(Debug, Clone)]
pub struct VolumeMountOptions {
    /// Refuse every change. The guest writes nothing to the volume.
    pub read_only: bool,
    /// Start an empty filesystem if the volume holds none.
    pub format: bool,
    /// Most memory the filesystem guest may use. Default 512 MiB.
    pub max_memory: usize,
    /// Longest one call into the guest may take, storage included. Default
    /// two minutes.
    pub call_timeout: Duration,
    /// Most bytes one `read` or `read_at` returns. What a read returns is
    /// held in host memory, which `max_memory` doesn't bound, and a file's
    /// size is whatever the sandbox set it to: a read that would return
    /// more fails. Default 64 MiB.
    pub max_read: u64,
}

impl Default for VolumeMountOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            format: false,
            max_memory: 512 << 20,
            call_timeout: Duration::from_secs(120),
            max_read: 64 << 20,
        }
    }
}

/// Bounds the guest's memory, and remembers the most it had.
struct Memory {
    limit: usize,
    peak: usize,
}

impl ResourceLimiter for Memory {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.limit {
            return Ok(false);
        }
        self.peak = self.peak.max(desired);
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        _desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        // A table's entries are a few bytes each, and the guest's own
        // maximum bounds them.
        Ok(true)
    }
}

/// What the filesystem guest's store holds: its one volume.
struct State<D> {
    device: D,
    memory: Memory,
}

impl<D: Device> State<D> {
    /// The volume attached as `device`. There is one, numbered 0.
    fn device(&mut self, device: u32) -> Result<&mut D, device::Error> {
        match device {
            0 => Ok(&mut self.device),
            _ => Err(device::Error::OutOfRange),
        }
    }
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
impl<D: Device> device::Host for State<D> {
    async fn get_geometry(&mut self, device: u32) -> Result<device::Geometry, device::Error> {
        let geometry = self.device(device)?.geometry();
        Ok(device::Geometry {
            chunk_max: geometry.chunk_max,
            chunk_count: geometry.chunk_count,
        })
    }

    async fn get(&mut self, device: u32, index: u32) -> Result<Option<Vec<u8>>, device::Error> {
        let chunk = self.device(device)?.get(index).await;
        chunk
            .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
            .map_err(device_error)
    }

    async fn put(&mut self, device: u32, index: u32, data: Vec<u8>) -> Result<(), device::Error> {
        let device = self.device(device)?;
        device
            .put(index, Bytes::from(data))
            .await
            .map_err(device_error)
    }

    async fn discard(&mut self, device: u32, first: u32, count: u32) -> Result<(), device::Error> {
        let device = self.device(device)?;
        device.discard(first, count).await.map_err(device_error)
    }

    async fn flush(&mut self, device: u32) -> Result<(), device::Error> {
        self.device(device)?.flush().await.map_err(device_error)
    }
}

impl<D: Device> clock::Host for State<D> {
    async fn now(&mut self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64)
    }
}

/// Why an operation failed, without the path: a path in this storage is the
/// sandbox's, and the host has no use for it.
fn error(e: Errno) -> VfsError {
    let what = "in a volume".to_string();
    match e {
        Errno::NotFound => VfsError::NotFound(what),
        Errno::Exists => VfsError::AlreadyExists(what),
        Errno::NotDirectory => VfsError::NotDirectory(what),
        Errno::IsDirectory => VfsError::NotFile(what),
        Errno::NotEmpty => VfsError::DirectoryNotEmpty(what),
        Errno::Invalid | Errno::Loop => VfsError::InvalidPath(what),
        Errno::NotPermitted => VfsError::PermissionDenied(what),
        Errno::NameTooLong => VfsError::NameTooLong(what),
        Errno::NoSpace | Errno::TooBig => VfsError::QuotaExceeded("the volume is full".to_string()),
        Errno::ReadOnly => VfsError::PermissionDenied("the volume is read-only".to_string()),
        Errno::Io => VfsError::Io("the volume's filesystem failed".to_string()),
        Errno::NotFormatted => VfsError::Storage("the volume holds no filesystem".to_string()),
        Errno::BadVolume => {
            VfsError::Storage("the volume does not hold this filesystem".to_string())
        }
        Errno::NotMounted => VfsError::Storage("the volume is not mounted".to_string()),
    }
}

fn stopped() -> VfsError {
    VfsError::Io("the volume's filesystem has stopped".to_string())
}

fn time(nanos: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(nanos)
}

fn nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos().min(u128::from(u64::MAX)) as u64)
}

fn metadata(attr: &Attr) -> Metadata {
    Metadata {
        is_dir: attr.kind == Kind::Directory,
        size: attr.size,
        created: time(attr.created),
        modified: time(attr.modified),
        accessed: time(attr.accessed),
    }
}

/// The running filesystem guest of one volume.
struct Mounted<D: 'static> {
    store: Store<State<D>>,
    world: bindings::FilesystemGuest,
    timeout: Duration,
    /// Most bytes one read returns.
    max_read: u64,
    /// The guest trapped or ran out of time: its memory is in no known
    /// state, so it is not called again.
    failed: bool,
}

/// Make one call into the guest of `$mounted`: `$call` is the call, with
/// `$fs` the guest's filesystem and `$store` its store.
macro_rules! call {
    ($mounted:expr, |$fs:ident, $store:ident| $call:expr) => {{
        let mounted: &mut Mounted<_> = $mounted;
        if mounted.failed {
            Err(stopped())
        } else {
            let timeout = mounted.timeout;
            let answer = {
                let ($fs, $store) = (mounted.world.eryx_volume_filesystem(), &mut mounted.store);
                tokio::time::timeout(timeout, $call).await
            };
            mounted.answered(answer)
        }
    }};
}

impl<D: Device + 'static> Mounted<D> {
    /// What a call into the guest came back with: its own answer, a trap,
    /// or nothing in time.
    fn answered<T>(
        &mut self,
        answer: Result<wasmtime::Result<Result<T, Errno>>, tokio::time::error::Elapsed>,
    ) -> VfsResult<T> {
        match answer {
            Ok(Ok(answer)) => answer.map_err(error),
            // A trap, or a call cut off part-way: either way the guest is
            // not where it should be.
            Ok(Err(_)) | Err(_) => {
                self.failed = true;
                Err(stopped())
            }
        }
    }

    async fn stat(&mut self, path: &str) -> VfsResult<Attr> {
        call!(self, |fs, store| fs.call_stat(store, ROOT, path, true))
    }

    async fn read_at(&mut self, path: &str, offset: u64, len: u64) -> VfsResult<Vec<u8>> {
        // A file is as long as the sandbox says, holes and all, and what is
        // read of it is held here: asked for more than a read may return,
        // find out first how much there is.
        if len > self.max_read {
            let size = self.stat(path).await?.size;
            if size.saturating_sub(offset).min(len) > self.max_read {
                return Err(VfsError::Storage(
                    "the file is too large to read at once".to_string(),
                ));
            }
        }
        let mut out = Vec::new();
        while (out.len() as u64) < len {
            let want = (len - out.len() as u64).min(PIECE as u64) as u32;
            let at = offset.saturating_add(out.len() as u64);
            let piece = call!(self, |fs, store| fs.call_read(store, ROOT, path, at, want))?;
            let end = piece.len() < want as usize;
            out.extend_from_slice(&piece);
            if end {
                break;
            }
        }
        Ok(out)
    }

    /// Write all of `data` at `offset`, a piece at a time, making the file
    /// if it isn't there.
    async fn write_at(&mut self, path: &str, offset: u64, data: &[u8]) -> VfsResult<()> {
        if data.is_empty() {
            // Nothing to write, but the file is made.
            return self.create(path, false, false).await.map(drop);
        }
        let mut done = 0;
        while done < data.len() {
            let piece = &data[done..data.len().min(done + PIECE)];
            let at = offset
                .checked_add(done as u64)
                .ok_or_else(|| error(Errno::TooBig))?;
            let written = call!(self, |fs, store| fs
                .call_write(store, ROOT, path, at, piece, true))?;
            if (written as usize) < piece.len() {
                return Err(error(Errno::NoSpace));
            }
            done += written as usize;
        }
        Ok(())
    }

    /// Make a file unless something is there. Returns whether it was made.
    async fn create(&mut self, path: &str, exclusive: bool, truncate: bool) -> VfsResult<bool> {
        call!(self, |fs, store| fs
            .call_create(store, ROOT, path, 0o644, exclusive, truncate))
        .map(|(_, made)| made)
    }

    /// Make `data` the file's whole contents: all of it, or the file is
    /// left as it was. The volume needs room for the new contents while it
    /// still holds the old ones.
    async fn write(&mut self, path: &str, data: &[u8]) -> VfsResult<()> {
        if data.is_empty() {
            return self.create(path, false, true).await.map(drop);
        }
        // The guest empties the file only once it knows the new contents
        // fit, and nothing else gets between that and the writes: this is
        // one job.
        let room = data.len() as u64;
        call!(self, |fs, store| fs.call_replace(store, ROOT, path, room))?;
        self.write_at(path, 0, data).await
    }

    async fn append(&mut self, path: &str, data: &[u8]) -> VfsResult<u64> {
        // The first piece finds the end; the rest follows it. Nothing else
        // runs in between: this is one job.
        let first = &data[..data.len().min(PIECE)];
        let end = call!(self, |fs, store| fs
            .call_append(store, ROOT, path, first, true))?;
        if data.len() > first.len() {
            self.write_at(path, end, &data[first.len()..]).await?;
        }
        Ok(end + (data.len() - first.len()) as u64)
    }

    async fn list(&mut self, path: &str) -> VfsResult<Vec<DirEntry>> {
        let mut out: Vec<DirEntry> = Vec::new();
        loop {
            let after = out.last().map(|entry| entry.name.clone());
            let page = call!(self, |fs, store| fs.call_entries(
                store,
                ROOT,
                path,
                after.as_deref(),
                PAGE
            ))?;
            let end = page.len() < PAGE as usize;
            out.extend(page.into_iter().map(|entry| DirEntry {
                metadata: metadata(&entry.attr),
                name: entry.name,
            }));
            if end {
                return Ok(out);
            }
        }
    }

    async fn sync(&mut self) -> VfsResult<()> {
        call!(self, |fs, store| fs.call_sync(store))
    }
}

/// An operation on the filesystem guest that, once begun, is carried to its
/// end whatever becomes of whoever asked for it.
///
/// It runs where it is first polled, and most operations finish there. One
/// that can't (the guest is busy with another, its storage has to be
/// waited for, it has computed for a while) is handed to a task of its own
/// at that point, and what is awaited from then on is the task. So an
/// operation never depends on its caller to make progress: a caller that
/// stops polling it, as a stream does between a write and the next time
/// its program looks, or one that goes away, holds up nothing and leaves
/// nothing half done. A guest left part-way through a call could not be
/// used again, and a run that was cut short would lose what it had not
/// yet synced.
struct Carried<T: Send + 'static> {
    /// The operation, until it is first polled.
    operation: Option<BoxFuture<'static, VfsResult<T>>>,
    /// The task that took it over, if it did not finish there and then.
    task: Option<tokio::task::JoinHandle<VfsResult<T>>>,
    runtime: tokio::runtime::Handle,
}

impl<T: Send + 'static> Future for Carried<T> {
    type Output = VfsResult<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<VfsResult<T>> {
        if let Some(mut operation) = self.operation.take() {
            if let Poll::Ready(result) = operation.as_mut().poll(cx) {
                return Poll::Ready(result);
            }
            self.task = Some(self.runtime.spawn(operation));
        }
        let Some(task) = self.task.as_mut() else {
            // Polled again after it finished.
            return Poll::Pending;
        };
        let joined = match Pin::new(task).poll(cx) {
            Poll::Ready(joined) => joined,
            Poll::Pending => return Poll::Pending,
        };
        self.task = None;
        Poll::Ready(match joined {
            Ok(result) => result,
            // A bug in the operation is its caller's to hear of, as it
            // would have been had it run there.
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            // The runtime is shutting down, and the guest with it.
            Err(_) => Err(stopped()),
        })
    }
}

/// What is left of a volume once it is unmounted.
#[derive(Debug)]
pub struct Unmounted<D> {
    /// The volume's device, for the caller to finish.
    pub device: D,
    /// Whether everything the filesystem held reached the device and was
    /// flushed. If not, the device still has every state flushed before.
    pub synced: VfsResult<()>,
    /// The most memory the filesystem guest had, in bytes: what
    /// [`VolumeMountOptions::max_memory`] is a limit on.
    pub memory_peak: usize,
}

/// A storage whose files are in a volume, and whose filesystem runs in the
/// sandbox.
///
/// Every other storage in this crate keeps files on the host: in a map keyed
/// by path, or in a host directory. This one keeps none. The filesystem is a
/// WebAssembly guest of its own (`eryx-guest-fs`), run here under Wasmtime,
/// and what it keeps its data in is a [`Device`]: numbered chunks of bytes
/// that the host stores without reading. A path that reaches this storage
/// is passed to the guest as it is; what it means is decided inside the
/// sandbox.
///
/// ```text
///  the sandbox's program          the filesystem guest          the host
///        |  wasi:filesystem              |                         |
///        +----> HybridVfsCtx ---path---> | (paths, inodes, layout) |
///               VolumeStorage            | --- get/put(index) ---> | Device: chunks by index,
///                                        |                         | stored under their hash
/// ```
///
/// The guest imports the device and a clock and nothing else: no WASI, no
/// host directory. It gets a memory limit and a time limit for each call,
/// like any other guest. One that traps or runs out of time is not used
/// again: everything after fails, and what it last flushed is what the
/// volume has.
///
/// Operations run one at a time, in the order they began. One that has
/// begun is finished whatever becomes of its caller: where it was first
/// polled if it can finish there, and otherwise on a task of its own, so a
/// caller that leaves it unpolled or goes away holds up no other
/// operation. See [`VfsStorage::runs_to_completion`].
///
/// The files are at their guest paths below `mount_path`, as for any storage
/// volume: mount it with a volume mount at the same path.
///
/// A run's changes are in no version of the volume until
/// [`sync`](Self::sync) or [`unmount`](Self::unmount).
pub struct VolumeStorage<D: Device + 'static> {
    mount_path: String,
    /// The guest: used by one operation at a time, in the order they began.
    /// Gone once the volume is unmounted.
    mounted: Arc<Mutex<Option<Mounted<D>>>>,
    runtime: tokio::runtime::Handle,
}

impl<D: Device + 'static> std::fmt::Debug for VolumeStorage<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeStorage")
            .field("mount_path", &self.mount_path)
            .finish_non_exhaustive()
    }
}

impl<D: Device + 'static> VolumeStorage<D> {
    /// Start a filesystem guest on `device` and mount the volume, to be
    /// served at `mount_path` in the sandbox.
    ///
    /// Must be called within a Tokio runtime: an operation whose caller
    /// goes away is finished on it.
    ///
    /// # Errors
    ///
    /// If the guest can't be started, or the volume holds no filesystem (and
    /// `options.format` is not set) or one this guest can't mount.
    pub async fn mount(
        fs: &VolumeFs,
        device: D,
        mount_path: impl Into<String>,
        options: VolumeMountOptions,
    ) -> VfsResult<Self> {
        let start = |e: wasmtime::Error| {
            VfsError::Storage(format!("the volume's filesystem did not start: {e}"))
        };
        let mut linker = Linker::<State<D>>::new(&fs.engine);
        bindings::FilesystemGuest::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(start)?;
        let memory = Memory {
            limit: options.max_memory,
            peak: 0,
        };
        let mut store = Store::new(&fs.engine, State { device, memory });
        store.limiter(|state| &mut state.memory);
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);
        let world =
            bindings::FilesystemGuest::instantiate_async(&mut store, &fs.component, &linker)
                .await
                .map_err(start)?;
        let mut mounted = Mounted {
            store,
            world,
            timeout: options.call_timeout,
            max_read: options.max_read,
            failed: false,
        };
        let (read_only, format) = (options.read_only, options.format);
        call!(&mut mounted, |fs, store| fs
            .call_mount(store, 0, read_only, format))?;

        Ok(Self {
            mount_path: normalize(&mount_path.into()),
            mounted: Arc::new(Mutex::new(Some(mounted))),
            runtime: tokio::runtime::Handle::current(),
        })
    }

    /// Store everything on the volume and flush it: what the volume's next
    /// version would hold.
    ///
    /// # Errors
    ///
    /// If the volume could not store it. Then the filesystem has stopped.
    pub async fn sync(&self) -> VfsResult<()> {
        self.run(|mounted| Box::pin(mounted.sync())).await
    }

    /// Sync, stop the filesystem guest and give the device back. Everything
    /// asked of the storage after this fails.
    ///
    /// # Errors
    ///
    /// If the volume was already unmounted.
    pub async fn unmount(&self) -> VfsResult<Unmounted<D>> {
        self.take(true).await
    }

    /// Stop the filesystem guest without storing what it holds, and give
    /// the device back: it has what was last synced and nothing after.
    /// Everything asked of the storage after this fails.
    ///
    /// # Errors
    ///
    /// If the volume was already unmounted.
    pub async fn abandon(&self) -> VfsResult<D> {
        Ok(self.take(false).await?.device)
    }

    /// Take the guest away, after a last sync if `sync`.
    async fn take(&self, sync: bool) -> VfsResult<Unmounted<D>> {
        let mounted = self.mounted.clone();
        self.carry(async move {
            let mut mounted = mounted.lock().await.take().ok_or_else(stopped)?;
            let synced = match sync {
                true => mounted.sync().await,
                false => Ok(()),
            };
            let state = mounted.store.into_data();
            Ok(Unmounted {
                device: state.device,
                synced,
                memory_peak: state.memory.peak,
            })
        })
        .await
    }

    /// How full the volume is: chunks it has, chunks free for file data,
    /// and bytes of file data in use.
    ///
    /// # Errors
    ///
    /// If the filesystem has stopped.
    pub async fn usage(&self) -> VfsResult<VolumeUsage> {
        self.run(|mounted| {
            Box::pin(async move {
                let usage = call!(mounted, |fs, store| fs.call_get_usage(store))?;
                Ok(VolumeUsage {
                    chunk_bytes: usage.chunk_bytes,
                    chunks: usage.chunks,
                    meta_chunks: usage.meta_chunks,
                    data_chunks: usage.pack_chunks,
                    free_chunks: usage.free_chunks,
                    entries: usage.nodes,
                    live_bytes: usage.live_bytes,
                    dead_bytes: usage.dead_bytes,
                })
            })
        })
        .await
    }

    /// Have the guest check its filesystem, reading every chunk of file data
    /// too if `data`. Returns what is wrong, a line for each problem, and
    /// nothing for a sound filesystem.
    ///
    /// The lines are the guest's words and may quote names from the volume:
    /// show them, don't act on them.
    ///
    /// # Errors
    ///
    /// If the filesystem has stopped.
    pub async fn check(&self, data: bool) -> VfsResult<Vec<String>> {
        self.run(move |mounted| {
            Box::pin(async move { call!(mounted, |fs, store| fs.call_check(store, data)) })
        })
        .await
    }

    /// Run `job` on the guest, after the operations begun before it.
    async fn run<T: Send + 'static>(
        &self,
        job: impl for<'a> FnOnce(&'a mut Mounted<D>) -> BoxFuture<'a, VfsResult<T>> + Send + 'static,
    ) -> VfsResult<T> {
        let mounted = self.mounted.clone();
        self.carry(async move {
            match mounted.lock().await.as_mut() {
                Some(mounted) => job(mounted).await,
                None => Err(stopped()),
            }
        })
        .await
    }

    /// `operation`, to be finished whether or not what this returns is.
    fn carry<T: Send + 'static>(
        &self,
        operation: impl Future<Output = VfsResult<T>> + Send + 'static,
    ) -> Carried<T> {
        Carried {
            operation: Some(Box::pin(operation)),
            task: None,
            runtime: self.runtime.clone(),
        }
    }

    /// `path` as the guest knows it: below the volume's root, not the
    /// sandbox's.
    ///
    /// The one thing done to a path here is taking the mount point, which
    /// the host chose, off its front. What is left is the guest's to read.
    fn inside(&self, path: &str) -> VfsResult<String> {
        // Longer than any path the filesystem takes: not worth copying into
        // the guest to be told so.
        if path.len() > self.mount_path.len() + MAX_PATH {
            return Err(VfsError::NameTooLong("in a volume".to_string()));
        }
        let rest = if self.mount_path == "/" {
            Some(path)
        } else {
            path.strip_prefix(self.mount_path.as_str())
                .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        rest.map(|rest| rest.trim_start_matches('/').to_string())
            .ok_or_else(|| VfsError::NotFound("outside the volume".to_string()))
    }
}

/// A mount path without a trailing slash.
fn normalize(path: &str) -> String {
    match path.trim_end_matches('/') {
        "" => "/".to_string(),
        path => path.to_string(),
    }
}

/// How full a volume is, as its filesystem counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeUsage {
    /// Bytes of file data one chunk holds.
    pub chunk_bytes: u64,
    /// Chunks in the volume.
    pub chunks: u64,
    /// Chunks that hold names and file metadata.
    pub meta_chunks: u64,
    /// Chunks that hold file data.
    pub data_chunks: u64,
    /// Chunks file data can still be given.
    pub free_chunks: u64,
    /// Files, directories and links.
    pub entries: u64,
    /// Bytes of file data in use.
    pub live_bytes: u64,
    /// Bytes of file data that nothing refers to any more.
    pub dead_bytes: u64,
}

#[async_trait]
impl<D: Device + 'static> VfsStorage for VolumeStorage<D> {
    fn runs_to_completion(&self) -> bool {
        true
    }

    async fn read(&self, path: &str) -> VfsResult<Vec<u8>> {
        let path = self.inside(path)?;
        self.run(|mounted| Box::pin(async move { mounted.read_at(&path, 0, u64::MAX).await }))
            .await
    }

    async fn read_at(&self, path: &str, offset: u64, len: u64) -> VfsResult<Vec<u8>> {
        let path = self.inside(path)?;
        self.run(move |mounted| Box::pin(async move { mounted.read_at(&path, offset, len).await }))
            .await
    }

    async fn write(&self, path: &str, data: &[u8]) -> VfsResult<()> {
        let (path, data) = (self.inside(path)?, data.to_vec());
        self.run(|mounted| Box::pin(async move { mounted.write(&path, &data).await }))
            .await
    }

    async fn write_at(&self, path: &str, offset: u64, data: &[u8]) -> VfsResult<()> {
        let (path, data) = (self.inside(path)?, data.to_vec());
        self.run(move |mounted| {
            Box::pin(async move { mounted.write_at(&path, offset, &data).await })
        })
        .await
    }

    async fn append(&self, path: &str, data: &[u8]) -> VfsResult<u64> {
        let (path, data) = (self.inside(path)?, data.to_vec());
        self.run(|mounted| Box::pin(async move { mounted.append(&path, &data).await }))
            .await
    }

    async fn create_file(&self, path: &str, exclusive: bool) -> VfsResult<bool> {
        let path = self.inside(path)?;
        self.run(move |mounted| {
            Box::pin(async move {
                match mounted.create(&path, exclusive, false).await {
                    // Something is there, which is all a caller that didn't
                    // ask to be the one to make it wants to know.
                    Err(VfsError::NotFile(_)) if !exclusive => Ok(false),
                    made => made,
                }
            })
        })
        .await
    }

    async fn set_size(&self, path: &str, size: u64) -> VfsResult<()> {
        let path = self.inside(path)?;
        self.run(move |mounted| {
            Box::pin(async move {
                call!(mounted, |fs, store| fs
                    .call_set_size(store, ROOT, &path, size))
            })
        })
        .await
    }

    async fn delete(&self, path: &str) -> VfsResult<()> {
        let path = self.inside(path)?;
        self.run(|mounted| {
            Box::pin(
                async move { call!(mounted, |fs, store| fs.call_remove_file(store, ROOT, &path)) },
            )
        })
        .await
    }

    async fn exists(&self, path: &str) -> VfsResult<bool> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(VfsError::NotFound(_) | VfsError::NotDirectory(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn list(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        let path = self.inside(path)?;
        self.run(|mounted| Box::pin(async move { mounted.list(&path).await }))
            .await
    }

    async fn stat(&self, path: &str) -> VfsResult<Metadata> {
        let path = self.inside(path)?;
        self.run(|mounted| Box::pin(async move { Ok(metadata(&mounted.stat(&path).await?)) }))
            .await
    }

    async fn mkdir(&self, path: &str) -> VfsResult<()> {
        let path = self.inside(path)?;
        self.run(|mounted| {
            Box::pin(async move {
                call!(mounted, |fs, store| fs
                    .call_make_directory(store, ROOT, &path, 0o755))
                .map(drop)
            })
        })
        .await
    }

    async fn rmdir(&self, path: &str) -> VfsResult<()> {
        let path = self.inside(path)?;
        if path.is_empty() {
            return Err(VfsError::PermissionDenied(
                "cannot remove the volume's root".to_string(),
            ));
        }
        self.run(|mounted| {
            Box::pin(async move {
                call!(mounted, |fs, store| fs
                    .call_remove_directory(store, ROOT, &path))
            })
        })
        .await
    }

    async fn rename(&self, from: &str, to: &str) -> VfsResult<()> {
        let (from, to) = (self.inside(from)?, self.inside(to)?);
        self.run(|mounted| {
            Box::pin(async move {
                call!(mounted, |fs, store| fs
                    .call_rename(store, ROOT, &from, ROOT, &to))
            })
        })
        .await
    }

    async fn set_times(
        &self,
        path: &str,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> VfsResult<()> {
        let path = self.inside(path)?;
        let (accessed, modified) = (accessed.map(nanos), modified.map(nanos));
        self.run(move |mounted| {
            Box::pin(async move {
                call!(mounted, |fs, store| fs
                    .call_set_times(store, ROOT, &path, true, accessed, modified))
            })
        })
        .await
    }

    /// The mount point is the volume's root, which is always there. Nothing
    /// else can be made without the filesystem's task.
    fn mkdir_sync(&self, path: &str) -> VfsResult<()> {
        match self.inside(path) {
            Ok(rest) if rest.is_empty() => Ok(()),
            _ => Err(VfsError::Unsupported(
                "a volume makes directories only when asked from a task".to_string(),
            )),
        }
    }
}
