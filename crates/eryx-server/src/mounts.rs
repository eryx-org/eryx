//! Read-only directories a client serves to its run (`ExecuteRequest.mounts`).
//!
//! Each mount is a `RemoteStorage` volume: the sandbox's file operations
//! beneath it become [`FsRequest`]s on the response stream, which the client
//! answers with [`FsResponse`]s. The client decides what each path serves, so
//! it's the security boundary, not us.
//!
//! Ported from eryx-run's `/v1/stream` mounts. Round trips are what's slow, so
//! a run caches what it learns: reads fetch aligned [`BLOCK_SIZE`] blocks, a
//! `list` brings each entry's metadata and small files' contents, and a `stat`
//! is answered from its parent's listing when there is one. The guest polls a
//! storage operation once, drops it and runs it again later (see
//! `VfsStorage`), so every request is a shared future kept in the cache, and
//! the rerun joins it instead of asking again.
//!
//! A writable mount (`Mount.writable`) is an [`OverlayStorage`] over its
//! `RemoteStorage`: the client's files stay as they are, the run's writes stay
//! on the server, and when the run ends [`Mounts::changes`] lists them for the
//! client to apply. Each writable mount has its own upper layer, bounded by
//! its `max_write_bytes` if it has one, and they share the server's
//! [`MountLimits::max_write_bytes`].
//!
//! A mount with `Mount.report_access` also records what the guest used on
//! it, for [`Mounts::accesses`]. That's recorded where the guest's operations
//! reach the client's storage (see `Guest`), so the cache's answers count
//! and the overlay's own lookups don't.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use eryx::vfs::{
    DirEntry, InMemoryStorage, Metadata, OverlayChange, OverlayStorage, SharedLimit, VfsError,
    VfsResult, VfsStorage,
};
use eryx::{CancellationToken, VolumeMount};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use prost::Message as _;
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

/// A block of a file's data, shared by the reads that need it
type Bytes = Arc<Vec<u8>>;

use crate::proto::eryx::v1::{
    FsAccess, FsChange, FsEntry, FsErrorCode, FsList, FsListing, FsMetadata, FsMkdir, FsRead,
    FsRemove, FsRequest, FsResponse, FsStat, FsWrite, Mount, ServerMessage, fs_access, fs_change,
    fs_request, fs_response, server_message,
};

/// The largest `FsWrite` chunk of a changed file
pub const CHUNK: usize = 1024 * 1024;

/// What the guest needs, so no mount root may be at, inside or around one:
/// the server's files and environments (`/eryx`), the scratch storage a
/// request with mounts but no `files` gets (`/data`), the stdlib, `/tmp`
/// (also `HOME`) and the CA certificates. Site-packages directories are checked
/// apart, as there's one per `--site-packages` (`/site-packages`,
/// `/site-packages-1`, ...).
const RESERVED: &[&str] = &["/eryx", "/data", "/python-stdlib", "/tmp", "/etc/ssl/certs"];
/// What a read that misses the cache fetches, aligned to it
// ponytail: fixed block size; adaptive readahead and prefetch when sequential
// reads of big files need fewer round trips
pub const BLOCK_SIZE: u64 = 256 * 1024;
/// Files up to this size are kept when they come with their directory's listing
pub const INLINE_MAX: u64 = 64 * 1024;
/// Most a read fetches at once, as the guest reads at most this much a time
const MAX_READ: u64 = 1024 * 1024;
/// What a listing's entry counts for in the cache, besides its name
const ENTRY_BYTES: u64 = 64;
/// What a nested listing counts for in the cache, besides its path and
/// entries: its own cache entry and allocations
const NESTED_BYTES: u64 = 256;

/// Per-run limits on a request's mounts, set by the operator (the
/// `--max-mount*` flags). Not client-controllable: the cache and listings are
/// host memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountLimits {
    /// Mounts one request may have.
    pub max_mounts: usize,
    /// Round trips to the client (`FsRequest`s) per run.
    pub max_ops: u32,
    /// Bytes of `FsResponse`s the client may send a run.
    pub max_transfer_bytes: usize,
    /// Host memory a run's cache of file data may hold, evicted oldest first.
    pub max_cache_bytes: u64,
    /// Host memory a run's directory listings may hold, kept for the run.
    pub max_listing_bytes: u64,
    /// Entries in one directory's listing.
    pub max_dir_entries: usize,
    /// Host memory a run's changes to its writable mounts may hold, all
    /// together; a mount's `max_write_bytes` can lower its own.
    pub max_write_bytes: u64,
    /// Paths a run's `report_access` mounts may report, all together.
    pub max_access_entries: usize,
}

impl Default for MountLimits {
    /// eryx-run's limits for its `/v1/stream` mounts.
    fn default() -> Self {
        Self {
            max_mounts: 8,
            max_ops: 1000,
            max_transfer_bytes: 256 * 1024 * 1024,
            max_cache_bytes: 16 * 1024 * 1024,
            max_listing_bytes: 16 * 1024 * 1024,
            max_dir_entries: 10_000,
            max_write_bytes: 64 * 1024 * 1024,
            max_access_entries: 10_000,
        }
    }
}

/// What an upper layer charges for a mount's directory and those above it,
/// which the run's writes don't pay for
fn root_charge(path: &str) -> u64 {
    let probe = Arc::new(SharedLimit::new(u64::MAX));
    let storage = InMemoryStorage::with_max_bytes(u64::MAX).with_shared_limit(Arc::clone(&probe));
    // Fails only for a path `check` refuses
    let _ = storage.mkdir_sync(path);
    probe.used()
}

/// `a` is `b` or inside it
pub(crate) fn inside(a: &str, b: &str) -> bool {
    a == b || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
}

/// `rest` is one or more names, without `.`, `..` or empty components
fn plain(rest: &str) -> bool {
    rest.split('/').all(|c| !matches!(c, "" | "." | ".."))
}

/// Where a request's mounts may go, set by the operator (the `--mount-root`
/// flags). A root with a trailing slash, like the default `/mnt/`, takes
/// mounts below it (`/mnt/repo`, not `/mnt`); one without, like
/// `/workspace`, takes a mount at it too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountRoots(Vec<String>);

impl Default for MountRoots {
    fn default() -> Self {
        Self(vec!["/mnt/".to_string()])
    }
}

impl MountRoots {
    /// Check the operator's roots: at least one, each a plain absolute path
    /// (no `.`, `..` or empty components) that isn't `/` and doesn't shadow
    /// anything the guest needs.
    ///
    /// # Errors
    ///
    /// What's wrong with them, for the operator.
    pub fn new(roots: impl IntoIterator<Item = String>) -> Result<Self, String> {
        // Empty entries, as from an empty ERYX_MOUNT_ROOTS, are skipped
        let roots: Vec<String> = roots.into_iter().filter(|r| !r.is_empty()).collect();
        if roots.is_empty() {
            return Err("at least one mount root is needed, like /mnt/".to_string());
        }
        for root in &roots {
            let base = root.strip_suffix('/').unwrap_or(root);
            if base.is_empty() {
                return Err(format!(
                    "mount root {root:?} would shadow the whole filesystem"
                ));
            }
            if !base.strip_prefix('/').is_some_and(plain) {
                return Err(format!(
                    "mount root {root:?} must be an absolute path without `.`, `..` or empty \
                     components, like /mnt/ or /workspace"
                ));
            }
            let site_packages = base.split('/').nth(1).is_some_and(|c| {
                c.strip_prefix("site-packages").is_some_and(|n| {
                    n.is_empty()
                        || n.strip_prefix('-')
                            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                })
            });
            let shadowed = RESERVED
                .iter()
                .copied()
                .find(|r| inside(base, r) || inside(r, base))
                .or(site_packages.then_some("/site-packages"));
            if let Some(reserved) = shadowed {
                return Err(format!(
                    "mount root {root:?} would shadow {reserved}, which the sandbox needs"
                ));
            }
        }
        Ok(Self(roots))
    }

    /// `path` is a plain path a mount may have under one of the roots
    pub(crate) fn allow(&self, path: &str) -> bool {
        self.0.iter().any(|root| {
            let (base, at_root) = match root.strip_suffix('/') {
                Some(base) => (base, false),
                None => (root.as_str(), true),
            };
            path.strip_prefix(base).is_some_and(|rest| {
                (at_root && rest.is_empty()) || rest.strip_prefix('/').is_some_and(plain)
            })
        })
    }
}

impl std::fmt::Display for MountRoots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, root) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(" or ")?;
            }
            match root.strip_suffix('/') {
                Some(_) => write!(f, "a path under {root}")?,
                None => write!(f, "{root} or a path under it")?,
            }
        }
        Ok(())
    }
}

/// Check a request's mounts: at most `max_mounts`, each a plain path (no
/// `.`, `..`, empty components or trailing slash) the `roots` allow, none
/// inside another.
///
/// # Errors
///
/// What's wrong with them, for the client.
pub fn check(mounts: &[Mount], max_mounts: usize, roots: &MountRoots) -> Result<(), String> {
    if mounts.len() > max_mounts {
        return Err(format!("a request can have at most {max_mounts} mounts"));
    }
    for (i, mount) in mounts.iter().enumerate() {
        let path = &mount.path;
        if !roots.allow(path) {
            return Err(format!("mount path {path:?} must be {roots}"));
        }
        if mount.max_write_bytes.is_some() && !mount.writable {
            return Err(format!(
                "mount {path:?} has max_write_bytes but isn't writable"
            ));
        }
        if let Some(other) = mounts[..i]
            .iter()
            .find(|m| inside(path, &m.path) || inside(&m.path, path))
        {
            return Err(format!("mount paths {:?} and {path:?} overlap", other.path));
        }
    }
    Ok(())
}

// ============================================================================
// Answers
// ============================================================================

/// A file's or directory's metadata, as cached for the run
#[derive(Debug, Clone)]
struct Stat {
    is_dir: bool,
    size: u64,
    /// Seconds since the Unix epoch
    modified: Option<f64>,
    /// The client's token for it, reported back in [`FsAccess`]
    version: Option<String>,
}

impl From<FsMetadata> for Stat {
    fn from(m: FsMetadata) -> Self {
        Self {
            is_dir: m.is_dir,
            size: if m.is_dir { 0 } else { m.size },
            modified: m.modified,
            version: m.version,
        }
    }
}

/// Why a remote operation failed, as cached for the run
#[derive(Debug, Clone)]
enum Failure {
    NotFound,
    NotDirectory,
    IsDirectory,
    PermissionDenied,
    Other(String),
}

impl Failure {
    fn into_vfs(self, path: &str) -> VfsError {
        let path = path.to_string();
        match self {
            Failure::NotFound => VfsError::NotFound(path),
            Failure::NotDirectory => VfsError::NotDirectory(path),
            Failure::IsDirectory => VfsError::NotFile(path),
            Failure::PermissionDenied => VfsError::PermissionDenied(path),
            Failure::Other(message) => VfsError::Io(format!("{path}: {message}")),
        }
    }
}

type Answer = Result<fs_response::Result, Failure>;
type Fetch<T> = Shared<BoxFuture<'static, Result<T, Failure>>>;

/// A fetch that has already finished. It's polled once here, since a shared
/// future only shows its output (`peek`, which eviction checks) once polled.
fn fetched<T: Clone + Send + Sync + 'static>(value: T) -> Fetch<T> {
    let fetch = futures::future::ready(Ok(value)).boxed().shared();
    let _ = fetch.clone().now_or_never();
    fetch
}

// ============================================================================
// The run's side of the stream
// ============================================================================

/// A run's mounts: what the sandbox mounts, and what the stream's reader hands
/// the client's answers to
pub struct Mounts {
    remote: Arc<Remote>,
    /// Each mount's path, its overlay if it's writable, and whether it
    /// reports what the guest used
    mounts: Vec<(String, Option<Arc<OverlayStorage>>, bool)>,
}

impl Mounts {
    /// The mounts for `defs` (already [`check`]ed). Their requests go out on
    /// `requests`, and fail at once after `closed`, when the client can no
    /// longer answer. The sender is weak, so the mounts never keep the
    /// response stream open.
    ///
    /// # Errors
    ///
    /// If a writable mount's overlay can't be made.
    pub fn new(
        defs: &[Mount],
        limits: MountLimits,
        requests: mpsc::WeakSender<ServerMessage>,
        closed: CancellationToken,
    ) -> VfsResult<Self> {
        let remote = Arc::new(Remote {
            limits,
            requests,
            closed,
            pending: Mutex::default(),
            ops: AtomicU32::new(0),
            received: AtomicUsize::new(0),
            cache: Mutex::new(Cache::new(limits.max_cache_bytes)),
            accesses: Mutex::default(),
        });
        // Each mount's directory is charged to its own upper layer, so the
        // shared limit grows by them all: the run's writes don't pay for them
        let roots: u64 = defs
            .iter()
            .filter(|d| d.writable)
            .map(|d| root_charge(&d.path))
            .sum();
        let shared = Arc::new(SharedLimit::new(
            limits.max_write_bytes.saturating_add(roots),
        ));
        let mounts = defs
            .iter()
            .map(|def| {
                let overlay = if def.writable {
                    let lower = Arc::new(RemoteStorage {
                        mount: def.path.clone(),
                        remote: Arc::clone(&remote),
                        report: def.report_access,
                    });
                    // The mount's own directory is free, so a budget of 0
                    // still mounts it
                    let max = def
                        .max_write_bytes
                        .map_or(limits.max_write_bytes, |budget| {
                            budget.min(limits.max_write_bytes)
                        })
                        .saturating_add(root_charge(&def.path));
                    let upper =
                        InMemoryStorage::with_max_bytes(max).with_shared_limit(Arc::clone(&shared));
                    let overlay = OverlayStorage::new(&def.path, lower, Arc::new(upper));
                    Some(Arc::new(overlay?))
                } else {
                    None
                };
                Ok((def.path.clone(), overlay, def.report_access))
            })
            .collect::<VfsResult<_>>()?;
        Ok(Self { remote, mounts })
    }

    /// One volume per mount: read-only, or its overlay if it's writable
    pub fn volumes(&self) -> Vec<VolumeMount> {
        self.mounts
            .iter()
            .map(|(path, overlay, report)| {
                let storage: Arc<dyn VfsStorage> = match overlay {
                    Some(overlay) => Arc::clone(overlay) as _,
                    None => Arc::new(RemoteStorage {
                        mount: path.clone(),
                        remote: Arc::clone(&self.remote),
                        report: *report,
                    }),
                };
                let report = report.then(|| Report {
                    remote: Arc::clone(&self.remote),
                    mount: path.clone(),
                });
                let storage: Arc<dyn VfsStorage> = Arc::new(Guest(storage, report));
                if overlay.is_some() {
                    VolumeMount::storage(path.clone(), storage)
                } else {
                    VolumeMount::read_only_storage(path.clone(), storage)
                }
            })
            .collect()
    }

    /// How many `FsRequest`s the run sent its client
    pub fn requests(&self) -> u32 {
        self.remote
            .ops
            .load(Ordering::Relaxed)
            .min(self.remote.limits.max_ops)
    }

    /// Whether any mount has `report_access`
    pub fn report_access(&self) -> bool {
        self.mounts.iter().any(|(_, _, report)| *report)
    }

    /// The paths the guest used on mounts with `report_access`, by mount and
    /// path, and whether there were more than `max_access_entries`
    pub fn accesses(&self) -> (Vec<FsAccess>, bool) {
        let log = lock(&self.remote.accesses);
        let accesses = log
            .paths
            .iter()
            .map(|((mount, path), (kind, version))| FsAccess {
                mount: mount.clone(),
                path: path.clone(),
                kind: *kind as i32,
                version: version.clone(),
            })
            .collect();
        (accesses, log.truncated)
    }

    /// What the run changed in its writable mounts, in the order to apply
    /// them (see [`OverlayStorage::changes`]), each file's whole contents in
    /// [`CHUNK`]s (the first at offset 0, which creates or truncates it)
    ///
    /// # Errors
    ///
    /// If an overlay's changes can't be read.
    pub async fn changes(&self) -> VfsResult<Vec<FsChange>> {
        let mut changes = Vec::new();
        for (mount, overlay, _) in &self.mounts {
            let Some(overlay) = overlay else { continue };
            let change = |path: &str, change| FsChange {
                mount: mount.clone(),
                path: path
                    .strip_prefix(mount.as_str())
                    .unwrap_or(path)
                    .trim_start_matches('/')
                    .to_string(),
                change: Some(change),
            };
            for c in overlay.changes().await? {
                match c {
                    OverlayChange::Remove(p) => {
                        changes.push(change(&p, fs_change::Change::Remove(FsRemove {})));
                    }
                    OverlayChange::Mkdir(p) => {
                        changes.push(change(&p, fs_change::Change::Mkdir(FsMkdir {})));
                    }
                    OverlayChange::Write(p) => {
                        let data = overlay.read(&p).await?;
                        if data.is_empty() {
                            let write = FsWrite::default();
                            changes.push(change(&p, fs_change::Change::Write(write)));
                        }
                        for (i, chunk) in data.chunks(CHUNK).enumerate() {
                            let write = FsWrite {
                                offset: (i * CHUNK) as u64,
                                data: chunk.to_vec(),
                            };
                            changes.push(change(&p, fs_change::Change::Write(write)));
                        }
                    }
                    // OverlayChange is non_exhaustive; a new kind needs a
                    // proto message before it can be sent
                    other => {
                        return Err(VfsError::Io(format!("an unsupported change: {other:?}")));
                    }
                }
            }
        }
        Ok(changes)
    }

    /// Take the client's answer to an operation
    pub fn reply(&self, response: FsResponse) {
        // An answer to an operation we didn't ask for, or one the run has
        // given up on, is dropped, and doesn't count towards the transfer
        let Some(tx) = lock(&self.remote.pending).remove(&response.op_id) else {
            tracing::debug!(op_id = %response.op_id, "fs_response for no pending operation");
            return;
        };
        let len = response.encoded_len();
        let received = self.remote.received.fetch_add(len, Ordering::Relaxed) + len;
        let max = self.remote.limits.max_transfer_bytes;
        let answer = if received > max {
            limit_hit("transfer_bytes");
            Err(Failure::Other(format!(
                "the client sent more than {} MiB",
                max >> 20
            )))
        } else {
            response
                .result
                .ok_or_else(|| Failure::Other("an empty fs_response".into()))
        };
        let _ = tx.send(answer);
    }

    /// When the run is done (it finished, or the client went), operations
    /// still waiting for an answer fail rather than wait out the run's
    /// timeout. The cache goes too: an unfinished fetch in it holds the
    /// `Remote` that holds the cache, which would never be freed.
    pub fn close(&self) {
        lock(&self.remote.pending).clear();
        *lock(&self.remote.cache) = Cache::new(self.remote.limits.max_cache_bytes);
    }
}

impl std::fmt::Debug for Mounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let paths: Vec<_> = self
            .mounts
            .iter()
            .map(|(p, o, _)| (p, o.is_some()))
            .collect();
        f.debug_struct("Mounts").field("mounts", &paths).finish()
    }
}

impl Drop for Mounts {
    fn drop(&mut self) {
        self.close();
    }
}

/// A poisoned lock only means another operation panicked; the maps are
/// still consistent
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What a run's mounts share: the way to the client, and the cache
struct Remote {
    limits: MountLimits,
    requests: mpsc::WeakSender<ServerMessage>,
    closed: CancellationToken,
    pending: Mutex<HashMap<String, oneshot::Sender<Answer>>>,
    /// Round trips so far
    ops: AtomicU32,
    /// Bytes of `FsResponse`s the client has sent
    received: AtomicUsize,
    cache: Mutex<Cache>,
    accesses: Mutex<Accesses>,
}

/// What the guest used on the mounts that report it
#[derive(Default)]
struct Accesses {
    /// By mount and relative path: the strongest use, and the version seen
    paths: BTreeMap<(String, String), (fs_access::Kind, String)>,
    /// Paths weren't recorded, past `max_access_entries`
    truncated: bool,
}

/// What a run has learned from the client, by guest path
struct Cache {
    /// Most bytes of blocks it may hold
    max_bytes: u64,
    stats: HashMap<String, Fetch<Stat>>,
    lists: HashMap<String, Fetch<Arc<BTreeMap<String, Stat>>>>,
    blocks: HashMap<(String, u64), Fetch<Bytes>>,
    /// Blocks in the order they were added, with their sizes, for eviction
    order: VecDeque<((String, u64), u64)>,
    /// Bytes of blocks held
    used: u64,
    /// Bytes of listings held
    listed: u64,
}

impl Cache {
    fn new(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            stats: HashMap::new(),
            lists: HashMap::new(),
            blocks: HashMap::new(),
            order: VecDeque::new(),
            used: 0,
            listed: 0,
        }
    }

    /// Make room for `bytes`, evicting finished blocks oldest first
    fn reserve(&mut self, bytes: u64) -> Result<(), Failure> {
        // Blocks still being fetched go back in the queue: a rerun of their
        // read joins them
        for _ in 0..self.order.len() {
            if self.used + bytes <= self.max_bytes {
                break;
            }
            let Some((key, size)) = self.order.pop_front() else {
                break;
            };
            if self.blocks.get(&key).is_some_and(|b| b.peek().is_none()) {
                self.order.push_back((key, size));
            } else {
                self.blocks.remove(&key);
                self.used -= size;
            }
        }
        if self.used + bytes > self.max_bytes {
            return Err(Failure::Other(format!(
                "the mounts' cache of {} MiB is full",
                self.max_bytes >> 20
            )));
        }
        self.used += bytes;
        Ok(())
    }

    fn add_block(&mut self, key: (String, u64), size: u64, fetch: Fetch<Bytes>) {
        self.order.push_back((key.clone(), size));
        self.blocks.insert(key, fetch);
    }

    /// The client's `listing` of `dir`, once [`check_listings`] passes it,
    /// keeping the listings nested in it for their directories' later
    /// listings
    fn take_listing(
        &mut self,
        limits: MountLimits,
        dir: String,
        listing: FsListing,
    ) -> Result<Arc<BTreeMap<String, Stat>>, Failure> {
        let checked = check_listings(self, limits, dir, listing)?;
        self.listed += checked.bytes;
        // The first is the one asked for, whose fetch this is
        let mut dirs = checked.dirs.into_iter();
        let (dir, entries) = dirs.next().ok_or_else(|| wrong_answer("listing"))?;
        let listing = self.keep_listing(&dir, entries);
        let (mut nested, mut entries_in_them) = (0, 0);
        for (path, entries) in dirs {
            nested += 1;
            entries_in_them += entries.len() as u64;
            let kept = self.keep_listing(&path, entries);
            self.lists.insert(path, fetched(kept));
        }
        if nested + checked.ignored > 0 {
            let dirs = "eryx_mount_nested_listing_dirs_total";
            metrics::counter!(dirs, "outcome" => "kept").increment(nested);
            metrics::counter!(dirs, "outcome" => "ignored").increment(checked.ignored);
            metrics::counter!("eryx_mount_nested_listing_entries_total").increment(entries_in_them);
        }
        Ok(listing)
    }

    /// The listing of `dir` from its [`check_listings`]ed `entries`, keeping
    /// small files' inline contents
    fn keep_listing(&mut self, dir: &str, entries: Vec<FsEntry>) -> Arc<BTreeMap<String, Stat>> {
        let mut listing = BTreeMap::new();
        for entry in entries {
            let stat = Stat::from(entry.metadata.unwrap_or_default());
            if let Some(content) = entry.content
                && !stat.is_dir
            {
                // Small files fit in their first block (bigger ones are read
                // in blocks); without room they're fetched when read. The
                // path counts too, as a nested listing's can be long.
                let key = (format!("{dir}/{}", entry.name), 0);
                let size = stat.size + key.0.len() as u64;
                if stat.size <= INLINE_MAX.min(BLOCK_SIZE)
                    && !self.blocks.contains_key(&key)
                    && self.reserve(size).is_ok()
                {
                    self.add_block(key, size, fetched(Arc::new(content)));
                }
            }
            listing.insert(entry.name, stat);
        }
        Arc::new(listing)
    }
}

/// A directory's cache key and its entries, as the client sent them
type DirListing = (String, Vec<FsEntry>);

/// A listing answer that passed [`check_listings`]
struct Checked {
    /// Each directory to keep, the one asked for first
    dirs: Vec<DirListing>,
    /// The bytes they hold
    bytes: u64,
    /// Nested listings skipped, as the cache already had their directories
    ignored: u64,
}

/// Why a nested listing failed its answer, for
/// `eryx_mount_nested_listings_rejected_total`
#[derive(Debug, Clone, Copy)]
enum Rejection {
    BadName,
    BadContent,
    NotADirectory,
    Duplicate,
    TooManyEntries,
    ListingBytes,
}

impl Rejection {
    const ALL: [Rejection; 6] = [
        Rejection::BadName,
        Rejection::BadContent,
        Rejection::NotADirectory,
        Rejection::Duplicate,
        Rejection::TooManyEntries,
        Rejection::ListingBytes,
    ];

    fn label(self) -> &'static str {
        match self {
            Rejection::BadName => "bad_name",
            Rejection::BadContent => "bad_content",
            Rejection::NotADirectory => "not_a_directory",
            Rejection::Duplicate => "duplicate",
            Rejection::TooManyEntries => "too_many_entries",
            Rejection::ListingBytes => "listing_bytes",
        }
    }

    /// `failure`, counted when it's a nested listing's (a top-level
    /// listing's failures are as before nested listings, and uncounted)
    fn fail(self, nested: bool, failure: Failure) -> Failure {
        if nested {
            metrics::counter!("eryx_mount_nested_listings_rejected_total", "reason" => self.label())
                .increment(1);
        }
        failure
    }
}

/// Check the client's `listing` of `dir` (a cache key) and the listings
/// nested in its entries, before the cache keeps any of them: each
/// directory's entries are plain names, at most `max_dir_entries`, and a file's
/// inline content is its size; only a directory has a nested listing; and
/// together they fit in what's left of `max_listing_bytes`, each nested one
/// counting its path and [`NESTED_BYTES`] too; and no directory is nested
/// twice.
///
/// The cache keeps the first listing it has of a directory, so a nested one
/// it already has (or is fetching) is skipped, with what's nested in it,
/// unchecked: the code may have seen the one it has. One bad nested listing
/// fails the whole answer rather than being dropped, so a client's bug shows.
fn check_listings(
    cache: &Cache,
    limits: MountLimits,
    dir: String,
    listing: FsListing,
) -> Result<Checked, Failure> {
    let mut dirs = Vec::new();
    let mut nested_paths = std::collections::HashSet::new();
    let mut bytes = 0;
    let mut ignored = 0;
    // A stack rather than recursion, so no nesting can overflow ours
    let mut todo = vec![(dir, listing.entries)];
    while let Some((dir, mut entries)) = todo.pop() {
        let nested = !dirs.is_empty();
        if entries.len() > limits.max_dir_entries {
            limit_hit("dir_entries");
            let failure = Failure::Other(format!(
                "a directory can have at most {} entries",
                limits.max_dir_entries
            ));
            return Err(Rejection::TooManyEntries.fail(nested, failure));
        }
        // Names and versions, each held for the run
        let names: u64 = entries
            .iter()
            .map(|e| {
                let version = e.metadata.as_ref().and_then(|m| m.version.as_ref());
                (e.name.len() + version.map_or(0, String::len)) as u64
            })
            .sum();
        let path = if nested {
            NESTED_BYTES + dir.len() as u64
        } else {
            0
        };
        bytes += path + names + ENTRY_BYTES * entries.len() as u64;
        if cache.listed + bytes > limits.max_listing_bytes {
            limit_hit("listing_bytes");
            let failure = Failure::Other(format!(
                "the mounts' listings can hold at most {} MiB",
                limits.max_listing_bytes >> 20
            ));
            return Err(Rejection::ListingBytes.fail(nested, failure));
        }
        for entry in &mut entries {
            let name = &entry.name;
            if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                let failure = Failure::Other(format!("bad entry name {name:?}"));
                return Err(Rejection::BadName.fail(nested, failure));
            }
            let (is_dir, size) = entry
                .metadata
                .as_ref()
                .map_or((false, 0), |m| (m.is_dir, m.size));
            if let Some(content) = &entry.content
                && !is_dir
                && content.len() as u64 != size
            {
                let failure = Failure::Other(format!(
                    "{name:?} has {} bytes of content, not its size of {size}",
                    content.len()
                ));
                return Err(Rejection::BadContent.fail(nested, failure));
            }
            if let Some(listing) = entry.listing.take() {
                if !is_dir {
                    let failure =
                        Failure::Other(format!("{name:?} has a listing but isn't a directory"));
                    return Err(Rejection::NotADirectory.fail(true, failure));
                }
                let path = format!("{dir}/{name}");
                if !nested_paths.insert(path.clone()) {
                    let failure = Failure::Other(format!("{name:?} is listed twice"));
                    return Err(Rejection::Duplicate.fail(true, failure));
                }
                if cache.lists.contains_key(&path) {
                    ignored += 1;
                } else {
                    todo.push((path, listing.entries));
                }
            }
        }
        dirs.push((dir, entries));
    }
    Ok(Checked {
        dirs,
        bytes,
        ignored,
    })
}

impl Remote {
    /// Why a new operation would fail without asking: the client can't
    /// answer, or the run has used up its operations. Checked before a new
    /// entry goes in the cache, so failures past the limit aren't kept, and
    /// the cache holds at most about `max_ops` entries besides blocks and
    /// nested listings (which `max_listing_bytes` bounds).
    fn refusal(&self) -> Option<Failure> {
        if self.closed.is_cancelled() {
            Some(gone())
        } else if self.ops.load(Ordering::Relaxed) >= self.limits.max_ops {
            Some(too_many_ops(self.limits.max_ops))
        } else {
            None
        }
    }

    /// Record that the guest used `rel` on `mount` as `kind`, keeping the
    /// strongest use (the enum's order) and the first version seen: if the
    /// client's answers changed mid-run, the first is the one the client
    /// will find has changed since
    fn saw(&self, mount: &str, rel: &str, kind: fs_access::Kind, version: Option<&str>) {
        let mut log = lock(&self.accesses);
        let log = &mut *log;
        let key = (mount.to_string(), rel.to_string());
        let entry = (kind, version.unwrap_or_default().to_string());
        let full = log.paths.len() >= self.limits.max_access_entries;
        match log.paths.entry(key) {
            std::collections::btree_map::Entry::Occupied(mut old) => {
                let old = old.get_mut();
                old.0 = old.0.max(kind);
                if old.1.is_empty() {
                    old.1 = entry.1;
                }
            }
            std::collections::btree_map::Entry::Vacant(_) if full => log.truncated = true,
            std::collections::btree_map::Entry::Vacant(new) => {
                new.insert(entry);
            }
        }
    }

    /// Ask the client for `op` on `path` (relative to `mount`) and wait for
    /// its answer
    fn request(
        self: &Arc<Self>,
        mount: &str,
        path: &str,
        op: fs_request::Op,
    ) -> BoxFuture<'static, Answer> {
        let remote = Arc::clone(self);
        let (mount, path) = (mount.to_string(), path.to_string());
        let kind = match op {
            fs_request::Op::Stat(_) => "stat",
            fs_request::Op::List(_) => "list",
            fs_request::Op::Read(_) => "read",
        };
        // A child of the guest's operation, whose context the client gets
        let span = tracing::info_span!(
            "fs_request",
            op = kind,
            error = tracing::field::Empty,
            otel.status_description = tracing::field::Empty,
        );
        let trace_context = {
            let cx = span.context();
            let mut fields = HashMap::new();
            opentelemetry::global::get_text_map_propagator(|propagator| {
                propagator.inject_context(&cx, &mut fields);
            });
            fields.remove("traceparent").unwrap_or_default()
        };
        let request_span = span.clone();
        async move {
            if remote.closed.is_cancelled() {
                return Err(gone());
            }
            let max_ops = remote.limits.max_ops;
            if remote.ops.fetch_add(1, Ordering::Relaxed) >= max_ops {
                return Err(too_many_ops(max_ops));
            }
            let requests = remote.requests.upgrade().ok_or_else(gone)?;
            let op_id = uuid::Uuid::new_v4().to_string();
            let (tx, rx) = oneshot::channel();
            lock(&remote.pending).insert(op_id.clone(), tx);
            let message = ServerMessage {
                message: Some(server_message::Message::FsRequest(FsRequest {
                    op_id: op_id.clone(),
                    mount,
                    path,
                    op: Some(op),
                    trace_context,
                })),
            };
            if requests.send(message).await.is_err() {
                lock(&remote.pending).remove(&op_id);
                return Err(gone());
            }
            drop(requests);
            let sent = std::time::Instant::now();
            let answer = tokio::select! {
                answer = rx => answer.map_err(|_| gone()),
                () = remote.closed.cancelled() => return Err(gone()),
            };
            // Only answers the client sent count: not the run giving up
            if answer.is_ok() {
                metrics::histogram!("eryx_mount_request_duration_seconds", "op" => kind)
                    .record(sent.elapsed().as_secs_f64());
            }
            match answer?? {
                fs_response::Result::Error(error) => Err(match error.code() {
                    FsErrorCode::NotFound => Failure::NotFound,
                    FsErrorCode::NotADirectory => Failure::NotDirectory,
                    FsErrorCode::IsADirectory => Failure::IsDirectory,
                    FsErrorCode::PermissionDenied => Failure::PermissionDenied,
                    FsErrorCode::Other => Failure::Other(error.message),
                }),
                answer => Ok(answer),
            }
        }
        .inspect(move |answer| {
            if let Err(failure) = answer {
                request_span.record("error", tracing::field::debug(failure));
                // The client's answers (not found, ...) are results; the
                // request itself failing is an error
                if matches!(failure, Failure::Other(_)) {
                    request_span.record("otel.status_description", "fs request failed");
                }
            }
        })
        .instrument(span)
        .boxed()
    }
}

fn gone() -> Failure {
    Failure::Other("the client can no longer answer".to_string())
}

/// The `limit` label values of `eryx_mount_limit_hits_total`, one per
/// `MountLimits` field that refuses operations
const LIMITS: [&str; 6] = [
    "ops",
    "transfer_bytes",
    "dir_entries",
    "listing_bytes",
    "write_bytes",
    "cache_bytes",
];

/// Register the mounts' counters whose labels are known up front at zero
/// (see [`crate::metrics::register_zero`])
pub(crate) fn register_zero() {
    for limit in LIMITS {
        metrics::counter!("eryx_mount_limit_hits_total", "limit" => limit).increment(0);
    }
    for rejection in Rejection::ALL {
        metrics::counter!("eryx_mount_nested_listings_rejected_total", "reason" => rejection.label())
            .increment(0);
    }
    metrics::counter!("eryx_mount_access_reports_truncated_total").increment(0);
}

/// Count an operation refused at one of the `MountLimits`, by a fixed name
/// from [`LIMITS`]
fn limit_hit(limit: &'static str) {
    debug_assert!(LIMITS.contains(&limit), "unregistered limit {limit}");
    metrics::counter!("eryx_mount_limit_hits_total", "limit" => limit).increment(1);
}

/// Count a lookup the run's cache answered (or joined) without a new
/// `FsRequest`, or one that needed it
fn cache_lookup(op: &'static str, hit: bool) {
    let result = if hit { "hit" } else { "miss" };
    metrics::counter!("eryx_mount_cache_lookups_total", "op" => op, "result" => result)
        .increment(1);
}

fn too_many_ops(max: u32) -> Failure {
    limit_hit("ops");
    Failure::Other(format!(
        "a run can make at most {max} file operations on its mounts"
    ))
}

/// The answer wasn't what the operation asked for
fn wrong_answer(wanted: &str) -> Failure {
    Failure::Other(format!("the answer has no {wanted}"))
}

// ============================================================================
// Storage
// ============================================================================

/// `path` relative to the mount at `mount`, refusing `.` and `..`
fn relative<'a>(mount: &str, path: &'a str) -> VfsResult<&'a str> {
    let rest = path
        .strip_prefix(mount)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?
        .trim_matches('/');
    if rest.split('/').any(|c| c == "." || c == "..") {
        return Err(VfsError::InvalidPath(path.to_string()));
    }
    Ok(rest)
}

/// One mount's storage: asks the client, through its run's cache
struct RemoteStorage {
    /// The mount's guest path
    mount: String,
    remote: Arc<Remote>,
    /// Record the guest's use of it (`Mount.report_access`)
    report: bool,
}

/// A guest operation on a mount, so its storage can tell the guest's use of
/// a path from an overlay's own lookups
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    Read,
    Stat,
    List,
    /// [`VfsStorage::identity`]: only a miss is the guest's use
    Identity,
    /// Creating or writing a path: only a miss is the guest's use, as a
    /// new path depends on the client not having it
    Create,
}

/// The guest's operation in progress on a mount
struct GuestOp {
    op: Use,
    path: String,
    /// The client's storage found `path` missing during it
    missing: std::cell::Cell<bool>,
}

tokio::task_local! {
    static GUEST: GuestOp;
}

/// Where a reporting mount's [`Guest`] records what the guest found missing
struct Report {
    remote: Arc<Remote>,
    mount: String,
}

/// Count a write refused at `max_write_bytes`
fn quota<T>(result: VfsResult<T>) -> VfsResult<T> {
    if let Err(VfsError::QuotaExceeded(_)) = &result {
        limit_hit("write_bytes");
    }
    result
}

/// The storage the guest sees for a mount: counts the writes
/// `max_write_bytes` refuses, and runs each of the guest's reads, stats and
/// listings in [`GUEST`], for the [`RemoteStorage`] below (directly, or
/// under an overlay) to record if the mount reports access. A writable
/// mount's overlay also looks up the client's files to place the
/// guest's writes, copy files up and check renames; those run outside
/// [`GUEST`], or for another path, and aren't recorded. Nor is what the
/// overlay answers from its upper layer, as the client's storage never
/// sees it.
///
/// A path is missing to the guest when its operation fails as not found and
/// the client's storage found it missing too: not when the overlay hid it
/// (the guest deleted it), nor when the overlay's probe of the client's
/// storage failed but the guest's lookup didn't (a directory the guest
/// made). A path the guest creates or writes is missing too when the
/// client's storage found it missing: the change relies on its not being
/// there, so a run that only creates still reports what it relied on.
struct Guest(Arc<dyn VfsStorage>, Option<Report>);

impl Guest {
    /// Run the guest's `op` on `path`, recording it as missing if `missed`
    /// says its result is a miss (for [`Use::Create`], that it succeeded)
    /// and the client's storage found it missing
    async fn reading<T>(
        &self,
        op: Use,
        path: &str,
        run: impl Future<Output = VfsResult<T>> + Send,
        missed: impl FnOnce(&VfsResult<T>) -> bool,
    ) -> VfsResult<T> {
        let guest = GuestOp {
            op,
            path: path.into(),
            missing: std::cell::Cell::new(false),
        };
        let (result, missing) = GUEST
            .scope(guest, async {
                let result = run.await;
                (result, GUEST.with(|g| g.missing.get()))
            })
            .await;
        if missing
            && missed(&result)
            && let Some(report) = &self.1
            && let Ok(rel) = relative(&report.mount, path)
        {
            report
                .remote
                .saw(&report.mount, rel, fs_access::Kind::Missing, None);
        }
        result
    }
}

impl Guest {
    /// Run the guest's creation or write of `path`
    async fn creating<T>(
        &self,
        path: &str,
        run: impl Future<Output = VfsResult<T>> + Send,
    ) -> VfsResult<T> {
        self.reading(Use::Create, path, run, Result::is_ok).await
    }
}

/// The result is a failure that says the path isn't there
fn not_found<T>(result: &VfsResult<T>) -> bool {
    matches!(
        result,
        Err(VfsError::NotFound(_) | VfsError::NotDirectory(_))
    )
}

#[async_trait]
impl VfsStorage for Guest {
    async fn read(&self, path: &str) -> VfsResult<Vec<u8>> {
        self.reading(Use::Read, path, self.0.read(path), not_found)
            .await
    }

    async fn read_at(&self, path: &str, offset: u64, len: u64) -> VfsResult<Vec<u8>> {
        let read = self.0.read_at(path, offset, len);
        self.reading(Use::Read, path, read, not_found).await
    }

    async fn write(&self, path: &str, data: &[u8]) -> VfsResult<()> {
        quota(self.creating(path, self.0.write(path, data)).await)
    }

    async fn write_at(&self, path: &str, offset: u64, data: &[u8]) -> VfsResult<()> {
        quota(
            self.creating(path, self.0.write_at(path, offset, data))
                .await,
        )
    }

    async fn append(&self, path: &str, data: &[u8]) -> VfsResult<u64> {
        quota(self.creating(path, self.0.append(path, data)).await)
    }

    async fn create_file(&self, path: &str, exclusive: bool) -> VfsResult<bool> {
        quota(
            self.creating(path, self.0.create_file(path, exclusive))
                .await,
        )
    }

    async fn set_size(&self, path: &str, size: u64) -> VfsResult<()> {
        quota(self.creating(path, self.0.set_size(path, size)).await)
    }

    async fn delete(&self, path: &str) -> VfsResult<()> {
        self.0.delete(path).await
    }

    async fn exists(&self, path: &str) -> VfsResult<bool> {
        let exists = self.0.exists(path);
        let missed = |r: &VfsResult<bool>| matches!(r, Ok(false)) || not_found(r);
        self.reading(Use::Stat, path, exists, missed).await
    }

    async fn list(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        self.reading(Use::List, path, self.0.list(path), not_found)
            .await
    }

    async fn stat(&self, path: &str) -> VfsResult<Metadata> {
        self.reading(Use::Stat, path, self.0.stat(path), not_found)
            .await
    }

    async fn identity(&self, path: &str) -> VfsResult<Metadata> {
        let identity = self.0.identity(path);
        self.reading(Use::Identity, path, identity, not_found).await
    }

    async fn mkdir(&self, path: &str) -> VfsResult<()> {
        quota(self.creating(path, self.0.mkdir(path)).await)
    }

    async fn rmdir(&self, path: &str) -> VfsResult<()> {
        self.0.rmdir(path).await
    }

    async fn rename(&self, from: &str, to: &str) -> VfsResult<()> {
        quota(self.creating(to, self.0.rename(from, to)).await)
    }

    async fn set_times(
        &self,
        path: &str,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> VfsResult<()> {
        quota(self.0.set_times(path, accessed, modified).await)
    }

    fn mkdir_sync(&self, path: &str) -> VfsResult<()> {
        self.0.mkdir_sync(path)
    }
}

impl RemoteStorage {
    /// `path` relative to the mount, refusing `.` and `..` (eryx resolves
    /// them first, but the client shouldn't have to trust that)
    fn relative<'a>(&self, path: &'a str) -> VfsResult<&'a str> {
        relative(&self.mount, path)
    }

    /// Record the guest's use of `path` as `kind`, if this is the guest's
    /// operation on it ([`GUEST`]) and one that reads it as `kind` does. A
    /// read's own stat, or an overlay's lookup of another path, isn't. A
    /// miss is only noted, for [`Guest`] to record if the guest's operation
    /// fails as one.
    fn saw(&self, path: &str, kind: fs_access::Kind, version: Option<&str>) {
        if !self.report {
            return;
        }
        let guest = GUEST.try_with(|g| {
            g.path == path
                && match kind {
                    // The guest's operation decides, by how it ends
                    fs_access::Kind::Missing => {
                        g.missing.set(true);
                        false
                    }
                    fs_access::Kind::Read => g.op == Use::Read,
                    fs_access::Kind::Stated => g.op == Use::Stat,
                    fs_access::Kind::Listed => g.op == Use::List,
                    fs_access::Kind::Unspecified => false,
                }
        });
        if guest == Ok(true)
            && let Ok(rel) = self.relative(path)
        {
            self.remote.saw(&self.mount, rel, kind, version);
        }
    }

    /// Record a failure that means the guest found `path` missing
    fn saw_err(&self, path: &str, err: &VfsError) {
        if matches!(err, VfsError::NotFound(_) | VfsError::NotDirectory(_)) {
            self.saw(path, fs_access::Kind::Missing, None);
        }
    }

    /// The version the run has for `path`'s metadata, without asking
    fn known_version(&self, path: &str) -> Option<String> {
        let key = self.key(self.relative(path).ok()?);
        let cache = lock(&self.remote.cache);
        if let Some((parent, name)) = key.rsplit_once('/')
            && let Some(Ok(listing)) = cache.lists.get(parent).and_then(|l| l.peek())
            && let Some(stat) = listing.get(name)
        {
            return stat.version.clone();
        }
        match cache.stats.get(&key)?.peek()? {
            Ok(stat) => stat.version.clone(),
            Err(_) => None,
        }
    }

    /// `path`'s directory listing, fetched once per run
    async fn listing(&self, path: &str) -> VfsResult<Arc<BTreeMap<String, Stat>>> {
        let rel = self.relative(path)?;
        let key = self.key(rel);
        let fetch = {
            let mut cache = lock(&self.remote.cache);
            match cache.lists.get(&key) {
                Some(fetch) => {
                    cache_lookup("list", true);
                    fetch.clone()
                }
                None => {
                    if let Some(failure) = self.remote.refusal() {
                        return Err(failure.into_vfs(path));
                    }
                    cache_lookup("list", false);
                    let fetch = self.fetch_listing(&key, rel);
                    cache.lists.insert(key, fetch.clone());
                    fetch
                }
            }
        };
        fetch.await.map_err(|f| f.into_vfs(path))
    }

    fn fetch_listing(&self, key: &str, rel: &str) -> Fetch<Arc<BTreeMap<String, Stat>>> {
        let request = self
            .remote
            .request(&self.mount, rel, fs_request::Op::List(FsList {}));
        let remote = Arc::clone(&self.remote);
        let dir = key.to_string();
        async move {
            let fs_response::Result::Listing(listing) = request.await? else {
                return Err(wrong_answer("listing"));
            };
            lock(&remote.cache).take_listing(remote.limits, dir, listing)
        }
        .boxed()
        .shared()
    }

    /// The cache's key for `rel`: its guest path, normalised
    fn key(&self, rel: &str) -> String {
        if rel.is_empty() {
            self.mount.clone()
        } else {
            format!("{}/{rel}", self.mount)
        }
    }

    async fn stat_remote(&self, path: &str) -> VfsResult<Stat> {
        let rel = self.relative(path)?;
        let key = self.key(rel);
        let fetch = {
            let mut cache = lock(&self.remote.cache);
            // A finished listing of the parent answers without a round trip
            if let Some((parent, name)) = key.rsplit_once('/')
                && let Some(Ok(listing)) = cache.lists.get(parent).and_then(|l| l.peek())
            {
                cache_lookup("stat", true);
                return listing
                    .get(name)
                    .cloned()
                    .ok_or_else(|| VfsError::NotFound(path.to_string()));
            }
            let cached = cache.stats.contains_key(&key);
            if !cached && let Some(failure) = self.remote.refusal() {
                return Err(failure.into_vfs(path));
            }
            cache_lookup("stat", cached);
            let stat = cache.stats.entry(key).or_insert_with(|| {
                let request =
                    self.remote
                        .request(&self.mount, rel, fs_request::Op::Stat(FsStat {}));
                async move {
                    match request.await? {
                        fs_response::Result::Stat(stat) => Ok(Stat::from(stat)),
                        _ => Err(wrong_answer("stat")),
                    }
                }
                .boxed()
                .shared()
            });
            stat.clone()
        };
        fetch.await.map_err(|f| f.into_vfs(path))
    }

    /// Block `index` of the file at `rel`, `size` bytes long, from the cache
    /// or the client
    fn block(&self, rel: &str, index: u64, size: u64) -> Result<Fetch<Bytes>, Failure> {
        let key = (self.key(rel), index);
        let mut cache = lock(&self.remote.cache);
        if let Some(fetch) = cache.blocks.get(&key) {
            cache_lookup("read", true);
            return Ok(fetch.clone());
        }
        if let Some(failure) = self.remote.refusal() {
            return Err(failure);
        }
        cache
            .reserve(size)
            .inspect_err(|_| limit_hit("cache_bytes"))?;
        cache_lookup("read", false);
        let op = fs_request::Op::Read(FsRead {
            offset: index * BLOCK_SIZE,
            len: size,
        });
        let request = self.remote.request(&self.mount, rel, op);
        let fetch = async move {
            let fs_response::Result::Data(data) = request.await? else {
                return Err(wrong_answer("data"));
            };
            // The cache counts what was asked for, so it can't hold more
            if data.len() as u64 > size {
                return Err(Failure::Other(format!(
                    "sent {} bytes for a read of {size}",
                    data.len()
                )));
            }
            Ok(Arc::new(data))
        }
        .boxed()
        .shared();
        cache.add_block(key, size, fetch.clone());
        Ok(fetch)
    }
}

fn metadata(stat: &Stat) -> Metadata {
    let modified = stat
        .modified
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .and_then(|d| SystemTime::UNIX_EPOCH.checked_add(d))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    Metadata {
        is_dir: stat.is_dir,
        size: stat.size,
        created: modified,
        modified,
        accessed: modified,
    }
}

fn read_only(path: &str) -> VfsError {
    VfsError::PermissionDenied(format!("{path}: the mount is read-only"))
}

#[async_trait]
impl VfsStorage for RemoteStorage {
    async fn read(&self, path: &str) -> VfsResult<Vec<u8>> {
        let mut data = Vec::new();
        loop {
            let chunk = self.read_at(path, data.len() as u64, MAX_READ).await?;
            if chunk.is_empty() {
                return Ok(data);
            }
            data.extend_from_slice(&chunk);
        }
    }

    /// Reads the blocks covering the range, up to the size the file had when
    /// it was first stat'd in this run, and at most [`MAX_READ`]
    async fn read_at(&self, path: &str, offset: u64, len: u64) -> VfsResult<Vec<u8>> {
        let file = self
            .stat_remote(path)
            .await
            .inspect_err(|e| self.saw_err(path, e))?;
        if file.is_dir {
            return Err(VfsError::NotFile(path.to_string()));
        }
        let end = offset.saturating_add(len.min(MAX_READ)).min(file.size);
        if offset >= end {
            // Reading at the end still depends on the file's size
            self.saw(path, fs_access::Kind::Read, file.version.as_deref());
            return Ok(Vec::new());
        }
        let rel = self.relative(path)?;
        let first = offset / BLOCK_SIZE;
        let blocks = (first..=(end - 1) / BLOCK_SIZE)
            .map(|i| self.block(rel, i, BLOCK_SIZE.min(file.size - i * BLOCK_SIZE)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|f| f.into_vfs(path))?;
        let blocks = futures::future::try_join_all(blocks)
            .await
            .map_err(|f| f.into_vfs(path))?;
        let mut data = Vec::new();
        for (block_start, block) in (first..).map(|i| i * BLOCK_SIZE).zip(&blocks) {
            // The part of this block in the range, both ends under BLOCK_SIZE
            let wanted = offset.max(block_start) - block_start..(end - block_start).min(BLOCK_SIZE);
            let index = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
            let got = index(wanted.start)..index(wanted.end).min(block.len());
            data.extend_from_slice(block.get(got).unwrap_or_default());
            // A short block means the file shrank on the client
            if (block.len() as u64) < wanted.end {
                break;
            }
        }
        self.saw(path, fs_access::Kind::Read, file.version.as_deref());
        Ok(data)
    }

    async fn write(&self, path: &str, _data: &[u8]) -> VfsResult<()> {
        Err(read_only(path))
    }

    async fn write_at(&self, path: &str, _offset: u64, _data: &[u8]) -> VfsResult<()> {
        Err(read_only(path))
    }

    async fn set_size(&self, path: &str, _size: u64) -> VfsResult<()> {
        Err(read_only(path))
    }

    async fn delete(&self, path: &str) -> VfsResult<()> {
        Err(read_only(path))
    }

    async fn exists(&self, path: &str) -> VfsResult<bool> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(VfsError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn list(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        let listing = self
            .listing(path)
            .await
            .inspect_err(|e| self.saw_err(path, e))?;
        let version = self.known_version(path);
        self.saw(path, fs_access::Kind::Listed, version.as_deref());
        Ok(listing
            .iter()
            .map(|(name, stat)| DirEntry {
                name: name.clone(),
                metadata: metadata(stat),
            })
            .collect())
    }

    async fn stat(&self, path: &str) -> VfsResult<Metadata> {
        let stat = self
            .stat_remote(path)
            .await
            .inspect_err(|e| self.saw_err(path, e))?;
        self.saw(path, fs_access::Kind::Stated, stat.version.as_deref());
        Ok(metadata(&stat))
    }

    async fn mkdir(&self, path: &str) -> VfsResult<()> {
        Err(read_only(path))
    }

    async fn rmdir(&self, path: &str) -> VfsResult<()> {
        Err(read_only(path))
    }

    async fn rename(&self, from: &str, _to: &str) -> VfsResult<()> {
        Err(read_only(from))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::proto::eryx::v1::FsError;
    use eryx::vfs::ENTRY_OVERHEAD_BYTES;

    fn defs(paths: &[&str]) -> Vec<Mount> {
        paths
            .iter()
            .map(|p| Mount {
                path: (*p).to_string(),
                ..Mount::default()
            })
            .collect()
    }

    #[test]
    fn mount_paths_are_plain_and_apart() {
        let check = |m: &[Mount]| check(m, 8, &MountRoots::default());
        assert!(check(&defs(&["/mnt/repo", "/mnt/data/set"])).is_ok());
        for bad in [
            &["/data/x"][..],
            &["/mnt"],
            &["/mnt/"],
            &["/mnt/repo/"],
            &["/mnt/a//b"],
            &["/mnt/../etc"],
            &["/mnt/./a"],
            &["/mnt/a", "/mnt/a"],
            &["/mnt/a", "/mnt/a/b"],
            &["/mnt/a/b", "/mnt/a"],
        ] {
            assert!(check(&defs(bad)).is_err(), "{bad:?}");
        }
        assert!(check(&defs(&["/mnt/ab", "/mnt/a"])).is_ok());
        let many: Vec<String> = (0..=8).map(|i| format!("/mnt/{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(check(&defs(&many)).is_err());
    }

    #[test]
    fn mount_roots_take_mounts_below_or_at_them() {
        let roots = MountRoots::new(["/mnt/".to_string(), "/workspace".to_string()]).unwrap();
        let check = |m: &[Mount]| check(m, 8, &roots);
        for good in ["/mnt/repo", "/workspace", "/workspace/a/b"] {
            assert!(check(&defs(&[good])).is_ok(), "{good}");
        }
        for bad in [
            "/mnt",
            "/workspace/",
            "/workspaces",
            "/workspace/../etc",
            "/workspace//a",
            "/data",
        ] {
            let err = check(&defs(&[bad])).unwrap_err();
            assert!(err.contains("/mnt/ or /workspace"), "{bad}: {err}");
        }
        assert!(check(&defs(&["/workspace", "/workspace/a"])).is_err());
    }

    #[test]
    fn mount_roots_cant_shadow_the_guest() {
        for bad in [
            "/",
            "//",
            "mnt",
            "/mnt//",
            "/a/../b",
            "/eryx",
            "/eryx/environment/x",
            "/etc",
            "/etc/ssl/certs/extra",
            "/python-stdlib",
            "/site-packages",
            "/site-packages-2/",
            "/site-packages/x",
            "/data",
            "/data/repos/",
            "/tmp/",
            "/tmp/work",
        ] {
            assert!(MountRoots::new([bad.to_string()]).is_err(), "{bad:?}");
        }
        assert!(MountRoots::new(Vec::new()).is_err());
        assert!(MountRoots::new([String::new()]).is_err());
        let skipped = MountRoots::new(["".to_string(), "/workspace".to_string()]).unwrap();
        assert_eq!(
            skipped,
            MountRoots::new(["/workspace".to_string()]).unwrap()
        );
        for good in [
            "/mnt/",
            "/workspace",
            "/srv/repos/",
            "/tmpfiles",
            "/etc/app",
            "/site-packages-extra",
            "/site-packagesx",
        ] {
            assert!(MountRoots::new([good.to_string()]).is_ok(), "{good}");
        }
    }

    /// One mount at `/mnt/m` with its stream: the storage, its run's mounts
    /// (to answer with), the requests, and the token that closes them
    fn mount() -> (
        RemoteStorage,
        Arc<Mounts>,
        mpsc::Receiver<ServerMessage>,
        mpsc::Sender<ServerMessage>,
        CancellationToken,
    ) {
        mount_with(MountLimits::default())
    }

    fn mount_with(
        limits: MountLimits,
    ) -> (
        RemoteStorage,
        Arc<Mounts>,
        mpsc::Receiver<ServerMessage>,
        mpsc::Sender<ServerMessage>,
        CancellationToken,
    ) {
        let (tx, rx) = mpsc::channel(16);
        let closed = CancellationToken::new();
        let mounts = Arc::new(
            Mounts::new(&defs(&["/mnt/m"]), limits, tx.downgrade(), closed.clone()).unwrap(),
        );
        let storage = RemoteStorage {
            mount: "/mnt/m".into(),
            remote: Arc::clone(&mounts.remote),
            report: false,
        };
        (storage, mounts, rx, tx, closed)
    }

    fn fs_request(msg: ServerMessage) -> FsRequest {
        match msg.message {
            Some(server_message::Message::FsRequest(req)) => req,
            other => panic!("not an fs_request: {other:?}"),
        }
    }

    fn file(size: usize) -> FsMetadata {
        FsMetadata {
            is_dir: false,
            size: size as u64,
            modified: Some(1.0),
            version: None,
        }
    }

    /// A fake client serving `files` (path → contents), counting the
    /// requests it gets
    fn serve(files: Vec<(&'static str, &'static [u8])>) -> (RemoteStorage, Arc<AtomicUsize>) {
        let (storage, mounts, rx, tx, _closed) = mount();
        let count = client(mounts, rx, tx, files);
        (storage, count)
    }

    /// Answer `rx`'s requests from `files`, each file's version its path
    fn client(
        mounts: Arc<Mounts>,
        mut rx: mpsc::Receiver<ServerMessage>,
        tx: mpsc::Sender<ServerMessage>,
        files: Vec<(&'static str, &'static [u8])>,
    ) -> Arc<AtomicUsize> {
        let file = |path: &str, size| FsMetadata {
            version: Some(path.to_string()),
            ..file(size)
        };
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        tokio::spawn(async move {
            let _tx = tx;
            while let Some(msg) = rx.recv().await {
                let req = fs_request(msg);
                seen.fetch_add(1, Ordering::Relaxed);
                let file_at = files.iter().find(|(p, _)| *p == req.path);
                let is_dir = |p: &str| {
                    p.is_empty() || files.iter().any(|(f, _)| f.starts_with(&format!("{p}/")))
                };
                let result = match (req.op.unwrap(), file_at) {
                    (fs_request::Op::Stat(_), Some((p, c))) => {
                        fs_response::Result::Stat(file(p, c.len()))
                    }
                    (fs_request::Op::Stat(_), None) if is_dir(&req.path) => {
                        fs_response::Result::Stat(FsMetadata {
                            is_dir: true,
                            ..FsMetadata::default()
                        })
                    }
                    (fs_request::Op::List(_), None) if is_dir(&req.path) => {
                        let prefix = if req.path.is_empty() {
                            String::new()
                        } else {
                            format!("{}/", req.path)
                        };
                        let entries = files
                            .iter()
                            .filter_map(|(f, c)| {
                                let name = f.strip_prefix(&prefix)?;
                                (!name.contains('/')).then(|| FsEntry {
                                    name: name.into(),
                                    metadata: Some(file(f, c.len())),
                                    content: (c.len() <= 4).then(|| c.to_vec()),
                                    listing: None,
                                })
                            })
                            .collect();
                        fs_response::Result::Listing(FsListing { entries })
                    }
                    (fs_request::Op::Read(read), Some((_, c))) => {
                        let from = usize::try_from(read.offset).unwrap().min(c.len());
                        let to = (from + usize::try_from(read.len).unwrap()).min(c.len());
                        fs_response::Result::Data(c[from..to].to_vec())
                    }
                    _ => fs_response::Result::Error(FsError {
                        code: FsErrorCode::NotFound.into(),
                        message: String::new(),
                    }),
                };
                mounts.reply(FsResponse {
                    op_id: req.op_id,
                    result: Some(result),
                });
            }
        });
        count
    }

    /// A mount at `/mnt/m` reporting access, as the guest sees it, served
    /// from `files`, and its run's mounts
    fn reporting(
        writable: bool,
        limits: MountLimits,
        files: Vec<(&'static str, &'static [u8])>,
    ) -> (Arc<dyn VfsStorage>, Arc<Mounts>) {
        let (tx, rx) = mpsc::channel(16);
        let def = Mount {
            path: "/mnt/m".into(),
            writable,
            report_access: true,
            ..Mount::default()
        };
        let mounts = Mounts::new(&[def], limits, tx.downgrade(), CancellationToken::new());
        let mounts = Arc::new(mounts.unwrap());
        client(Arc::clone(&mounts), rx, tx, files);
        let eryx::VolumeSource::Storage(storage) = mounts.volumes().remove(0).source else {
            panic!("not a storage volume");
        };
        (Arc::new(storage), mounts)
    }

    fn accesses(mounts: &Mounts) -> Vec<(String, fs_access::Kind, String)> {
        let (accesses, truncated) = mounts.accesses();
        assert!(!truncated);
        accesses
            .into_iter()
            .map(|a| {
                assert_eq!(a.mount, "/mnt/m");
                {
                    let kind = a.kind();
                    (a.path, kind, a.version)
                }
            })
            .collect()
    }

    fn seen(path: &str, kind: fs_access::Kind, version: &str) -> (String, fs_access::Kind, String) {
        (path.into(), kind, version.into())
    }

    /// What the guest used is reported, wherever it was answered from, and
    /// only that: not the files a listing brought, nor a read's own stat
    #[tokio::test]
    async fn the_guests_use_is_reported() {
        use fs_access::Kind::{Listed, Missing, Read, Stated};
        let files = vec![
            ("a.txt", &b"abc"[..]),
            ("b.txt", b"bcd"),
            ("dir/c.txt", b"cde"),
        ];
        let (storage, mounts) = reporting(false, MountLimits::default(), files);
        assert!(storage.exists("/mnt/m/dir").await.unwrap());
        storage.list("/mnt/m").await.unwrap();
        // An entry's identity, as reading a directory asks, isn't a use
        storage.identity("/mnt/m/b.txt").await.unwrap();
        // From the listing's inline content, without a round trip
        assert_eq!(storage.read("/mnt/m/a.txt").await.unwrap(), b"abc");
        storage.stat("/mnt/m/dir/c.txt").await.unwrap();
        assert!(!storage.exists("/mnt/m/nope").await.unwrap());
        assert!(storage.read("/mnt/m/gone").await.is_err());
        // A stat after a read stays a read
        storage.stat("/mnt/m/a.txt").await.unwrap();
        assert_eq!(
            accesses(&mounts),
            [
                seen("", Listed, ""),
                seen("a.txt", Read, "a.txt"),
                seen("dir", Stated, ""),
                seen("dir/c.txt", Stated, "dir/c.txt"),
                seen("gone", Missing, ""),
                seen("nope", Missing, ""),
            ]
        );
    }

    /// On a writable mount, the overlay's own lookups and copy-ups aren't the
    /// guest's use, nor is reading back what it wrote; what it creates where
    /// the client has nothing is missing
    #[tokio::test]
    async fn the_overlays_own_lookups_arent_reported() {
        use fs_access::Kind::{Missing, Read, Stated};
        let files = vec![
            ("a.txt", &b"abc"[..]),
            ("dir/b.txt", b"bcd"),
            ("c.txt", b"x"),
        ];
        let (storage, mounts) = reporting(true, MountLimits::default(), files);
        // A partial write copies a.txt up, reading it whole
        storage.write_at("/mnt/m/a.txt", 3, b"!").await.unwrap();
        assert_eq!(storage.read("/mnt/m/a.txt").await.unwrap(), b"abc!");
        storage.write("/mnt/m/dir/new.txt", b"n").await.unwrap();
        storage.read("/mnt/m/dir/new.txt").await.unwrap();
        storage.delete("/mnt/m/c.txt").await.unwrap();
        assert!(!storage.exists("/mnt/m/c.txt").await.unwrap());
        storage
            .rename("/mnt/m/dir/b.txt", "/mnt/m/b.txt")
            .await
            .unwrap();
        // The overlay probes the client for a directory the guest made, and
        // finds nothing there, but the guest's listing succeeds
        storage.mkdir("/mnt/m/made").await.unwrap();
        assert!(storage.list("/mnt/m/made").await.unwrap().is_empty());
        assert_eq!(
            accesses(&mounts),
            [
                seen("b.txt", Missing, ""),
                seen("dir/new.txt", Missing, ""),
                seen("made", Missing, ""),
            ]
        );

        // The client's files still count when the guest reads them
        let files = vec![("a.txt", &b"abc"[..]), ("b.txt", b"bcd")];
        let (storage, mounts) = reporting(true, MountLimits::default(), files);
        storage.read("/mnt/m/a.txt").await.unwrap();
        storage.stat("/mnt/m/b.txt").await.unwrap();
        assert_eq!(
            accesses(&mounts),
            [seen("a.txt", Read, "a.txt"), seen("b.txt", Stated, "b.txt")]
        );
    }

    /// A stronger use keeps the first version seen (the client's answers
    /// changed mid-run if they differ), or takes one if there was none
    #[test]
    fn the_first_version_seen_is_kept() {
        use fs_access::Kind::{Listed, Read, Stated};
        let (_storage, mounts, _rx, _tx, _closed) = mount();
        let remote = &mounts.remote;
        remote.saw("/mnt/m", "f", Stated, Some("v1"));
        remote.saw("/mnt/m", "f", Read, Some("v2"));
        remote.saw("/mnt/m", "d", Listed, None);
        remote.saw("/mnt/m", "d", Stated, Some("d1"));
        assert_eq!(
            accesses(&mounts),
            [seen("d", Listed, "d1"), seen("f", Read, "v1")]
        );
    }

    /// Nothing is recorded for a mount that doesn't ask, and past the limit
    /// new paths aren't, though known ones still get stronger
    #[tokio::test]
    async fn the_access_report_is_opt_in_and_bounded() {
        let (storage, count) = serve(vec![("a.txt", b"abc")]);
        storage.read("/mnt/m/a.txt").await.unwrap();
        assert!(count.load(Ordering::Relaxed) > 0);
        assert!(lock(&storage.remote.accesses).paths.is_empty());

        let limits = MountLimits {
            max_access_entries: 1,
            ..MountLimits::default()
        };
        let files = vec![("a.txt", &b"abc"[..]), ("b.txt", b"bcd")];
        let (storage, mounts) = reporting(false, limits, files);
        storage.stat("/mnt/m/a.txt").await.unwrap();
        storage.stat("/mnt/m/b.txt").await.unwrap();
        storage.read("/mnt/m/a.txt").await.unwrap();
        let (accesses, truncated) = mounts.accesses();
        assert!(truncated);
        assert_eq!(accesses.len(), 1);
        assert_eq!(accesses[0].kind(), fs_access::Kind::Read);
    }

    static BIG: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
        (0..600_000u32)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect()
    });

    #[tokio::test]
    async fn reads_come_from_blocks_and_listings() {
        let (storage, count) = serve(vec![("a.txt", b"abc"), ("dir/big.bin", BIG.as_slice())]);
        let ops = || count.load(Ordering::Relaxed);

        // The root's listing brings a.txt's stat and contents
        let names: Vec<_> = storage
            .list("/mnt/m")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["a.txt"]);
        assert_eq!(storage.read("/mnt/m/a.txt").await.unwrap(), b"abc");
        assert!(!storage.exists("/mnt/m/missing").await.unwrap());
        assert_eq!(ops(), 1);

        // A read across blocks fetches each once, and the rest comes from them
        let at = BLOCK_SIZE - 10;
        let i = usize::try_from(at).unwrap();
        let data = storage
            .read_at("/mnt/m/dir/big.bin", at, 100)
            .await
            .unwrap();
        assert_eq!(data, &BIG[i..i + 100]);
        assert_eq!(ops(), 1 + 3, "a stat and two blocks");
        assert_eq!(storage.read("/mnt/m/dir/big.bin").await.unwrap(), *BIG);
        assert_eq!(ops(), 1 + 3 + 1, "and the third block");
        let past_end = storage.read_at("/mnt/m/dir/big.bin", 600_000, 10);
        assert_eq!(past_end.await.unwrap(), b"");

        assert!(matches!(
            storage.stat("/mnt/m/nope").await,
            Err(VfsError::NotFound(_))
        ));
        assert!(matches!(
            storage.read("/mnt/m/../x").await,
            Err(VfsError::InvalidPath(_))
        ));
        assert!(matches!(
            storage.write("/mnt/m/a.txt", b"x").await,
            Err(VfsError::PermissionDenied(_))
        ));
    }

    /// The guest polls an operation once and drops it, then runs it again:
    /// the rerun joins the first request rather than sending another
    #[tokio::test]
    async fn a_dropped_operation_is_joined_by_its_rerun() {
        let (storage, count) = serve(vec![("a.txt", b"hello")]);
        let mut first = storage.read("/mnt/m/a.txt");
        assert!(futures::poll!(first.as_mut()).is_pending());
        drop(first);
        assert_eq!(storage.read("/mnt/m/a.txt").await.unwrap(), b"hello");
        assert_eq!(count.load(Ordering::Relaxed), 2, "one stat, one read");
    }

    /// Once the client can't answer, waiting operations fail straight away,
    /// and so do new ones
    #[tokio::test]
    async fn operations_fail_once_the_client_is_gone() {
        let (storage, _mounts, mut rx, _tx, closed) = mount();
        let storage = Arc::new(storage);
        let waiting = Arc::clone(&storage);
        let stat = tokio::spawn(async move { waiting.stat("/mnt/m/a").await });
        rx.recv().await.unwrap();
        closed.cancel();
        assert!(matches!(stat.await.unwrap(), Err(VfsError::Io(_))));
        assert!(matches!(
            storage.stat("/mnt/m/b").await,
            Err(VfsError::Io(_))
        ));
    }

    /// Past the operation limit, new paths fail without a cache entry, so
    /// a guest probing paths can't grow the cache without bound
    #[tokio::test]
    async fn failures_past_the_limit_arent_cached() {
        let (storage, _count) = serve(vec![("a.txt", b"abc")]);
        storage
            .remote
            .ops
            .store(MountLimits::default().max_ops, Ordering::Relaxed);
        for i in 0..100 {
            assert!(matches!(
                storage.exists(&format!("/mnt/m/{i}")).await,
                Err(VfsError::Io(_))
            ));
            assert!(storage.list(&format!("/mnt/m/d{i}")).await.is_err());
        }
        let cache = lock(&storage.remote.cache);
        assert!(cache.stats.is_empty() && cache.lists.is_empty());
    }

    /// Stray answers are dropped without counting towards the transfer
    #[tokio::test]
    async fn stray_answers_dont_count() {
        let (_storage, mounts, _rx, _tx, _closed) = mount();
        mounts.reply(FsResponse {
            op_id: "nobody".into(),
            result: Some(fs_response::Result::Data(vec![0; 1000])),
        });
        assert_eq!(mounts.remote.received.load(Ordering::Relaxed), 0);
    }

    /// The mounts don't keep the response stream open: once the run's own
    /// senders are gone, their operations fail rather than send
    #[tokio::test]
    async fn the_mounts_dont_hold_the_stream_open() {
        let (storage, _mounts, mut rx, tx, _closed) = mount();
        drop(tx);
        assert!(rx.recv().await.is_none());
        assert!(matches!(
            storage.stat("/mnt/m/a").await,
            Err(VfsError::Io(_))
        ));
    }

    /// A client can't make the cache hold more than it asked for, nor answer
    /// with the wrong kind of result
    #[tokio::test]
    async fn bad_answers_fail() {
        let (storage, mounts, mut rx, _tx, _closed) = mount();
        let read = tokio::spawn(async move { storage.read("/mnt/m/f").await });
        let stat = fs_request(rx.recv().await.unwrap());
        mounts.reply(FsResponse {
            op_id: stat.op_id,
            result: Some(fs_response::Result::Stat(file(10))),
        });
        let block = fs_request(rx.recv().await.unwrap());
        mounts.reply(FsResponse {
            op_id: block.op_id,
            result: Some(fs_response::Result::Data(vec![0; 100])),
        });
        assert!(matches!(read.await.unwrap(), Err(VfsError::Io(_))));

        let (storage, mounts, mut rx, _tx, _closed) = mount();
        let list = tokio::spawn(async move { storage.list("/mnt/m").await });
        let req = fs_request(rx.recv().await.unwrap());
        mounts.reply(FsResponse {
            op_id: req.op_id,
            result: Some(fs_response::Result::Data(vec![])),
        });
        assert!(matches!(list.await.unwrap(), Err(VfsError::Io(_))));
    }

    /// A fetch left unfinished in the cache (its run timed out) holds the
    /// `Remote` holding the cache: closing the run's `Mounts` frees both
    #[tokio::test]
    async fn an_abandoned_fetch_doesnt_leak_the_run() {
        let (storage, mounts, _rx, _tx, _closed) = mount();
        let remote = Arc::downgrade(&mounts.remote);
        let mut stat = storage.stat("/mnt/m/a");
        assert!(futures::poll!(stat.as_mut()).is_pending());
        drop(stat);
        drop((storage, mounts));
        assert!(remote.upgrade().is_none());
    }

    fn entry(name: &str, meta: FsMetadata) -> FsEntry {
        FsEntry {
            name: name.into(),
            metadata: Some(meta),
            content: None,
            listing: None,
        }
    }

    fn dir(name: &str, listing: Option<Vec<FsEntry>>) -> FsEntry {
        let meta = FsMetadata {
            is_dir: true,
            ..FsMetadata::default()
        };
        FsEntry {
            listing: listing.map(|entries| FsListing { entries }),
            ..entry(name, meta)
        }
    }

    fn inline(name: &str, content: &[u8]) -> FsEntry {
        FsEntry {
            content: Some(content.to_vec()),
            ..entry(name, file(content.len()))
        }
    }

    /// A fake client answering with `answer`, recording the requests' paths
    fn serve_with(
        limits: MountLimits,
        answer: impl Fn(&FsRequest) -> fs_response::Result + Send + 'static,
    ) -> (RemoteStorage, Arc<Mutex<Vec<String>>>) {
        let (storage, mounts, mut rx, tx, _closed) = mount_with(limits);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        tokio::spawn(async move {
            let _tx = tx;
            while let Some(msg) = rx.recv().await {
                let req = fs_request(msg);
                lock(&seen).push(req.path.clone());
                mounts.reply(FsResponse {
                    result: Some(answer(&req)),
                    op_id: req.op_id,
                });
            }
        });
        (storage, asked)
    }

    /// The root's listing, nesting `a` (with `x` inline and `b` nested in
    /// it, `b` holding `y` without its contents) and leaving `c` out
    fn nested_root() -> FsListing {
        let b = dir("b", Some(vec![entry("y", file(3))]));
        let a = dir("a", Some(vec![inline("x", b"hi"), b]));
        FsListing {
            entries: vec![a, dir("c", None), inline("top", b"t")],
        }
    }

    fn names(entries: Vec<DirEntry>) -> Vec<String> {
        entries.into_iter().map(|e| e.name).collect()
    }

    /// The nested listings answer the code's later listings of their
    /// directories, and stats and reads of what's in them, without asking
    #[tokio::test]
    async fn nested_listings_answer_later_operations() {
        let (storage, asked) = serve_with(MountLimits::default(), |req| match req.op {
            Some(fs_request::Op::List(_)) if req.path.is_empty() => {
                fs_response::Result::Listing(nested_root())
            }
            Some(fs_request::Op::List(_)) => fs_response::Result::Listing(FsListing {
                entries: vec![inline("z", b"z")],
            }),
            _ => fs_response::Result::Data(b"why".to_vec()),
        });
        let asked = || lock(&asked).clone();
        assert_eq!(
            names(storage.list("/mnt/m").await.unwrap()),
            ["a", "c", "top"]
        );
        assert_eq!(names(storage.list("/mnt/m/a").await.unwrap()), ["b", "x"]);
        assert_eq!(names(storage.list("/mnt/m/a/b").await.unwrap()), ["y"]);
        assert!(storage.stat("/mnt/m/a/b").await.unwrap().is_dir);
        assert_eq!(storage.stat("/mnt/m/a/b/y").await.unwrap().size, 3);
        assert!(!storage.exists("/mnt/m/a/b/nope").await.unwrap());
        assert_eq!(storage.read("/mnt/m/a/x").await.unwrap(), b"hi");
        assert_eq!(asked(), [""], "one request for all of that");

        // What the client left out is asked for as before
        assert_eq!(storage.read("/mnt/m/a/b/y").await.unwrap(), b"why");
        assert_eq!(names(storage.list("/mnt/m/c").await.unwrap()), ["z"]);
        assert_eq!(asked(), ["", "a/b/y", "c"]);
    }

    /// The cache keeps the first listing it has of a directory: a nested
    /// one that comes later is ignored, with what's nested in it
    #[tokio::test]
    async fn a_listed_directory_keeps_its_first_listing() {
        let (storage, asked) = serve_with(MountLimits::default(), |req| {
            fs_response::Result::Listing(if req.path.is_empty() {
                nested_root()
            } else {
                FsListing {
                    entries: vec![inline("first", b"1")],
                }
            })
        });
        assert_eq!(names(storage.list("/mnt/m/a").await.unwrap()), ["first"]);
        storage.list("/mnt/m").await.unwrap();
        assert_eq!(names(storage.list("/mnt/m/a").await.unwrap()), ["first"]);
        assert!(!storage.exists("/mnt/m/a/x").await.unwrap());
        // a/b was nested in the ignored listing, so it's asked for
        assert_eq!(names(storage.list("/mnt/m/a/b").await.unwrap()), ["first"]);
        assert_eq!(*lock(&asked), ["a", "", "a/b"]);
    }

    /// A bad nested listing fails the whole answer, and the cache keeps
    /// none of it
    #[tokio::test]
    async fn bad_nested_listings_fail_the_answer() {
        let limits = MountLimits {
            max_dir_entries: 2,
            ..MountLimits::default()
        };
        let bad_size = FsEntry {
            content: Some(b"four".to_vec()),
            ..entry("f", file(3))
        };
        let on_a_file = FsEntry {
            listing: Some(FsListing::default()),
            ..entry("f", file(0))
        };
        let too_many = vec![inline("1", b""), inline("2", b""), inline("3", b"")];
        for (case, nested) in [
            ("a slash", vec![inline("x/y", b"")]),
            ("dot", vec![dir(".", Some(vec![]))]),
            ("dot dot", vec![inline("..", b"")]),
            ("empty", vec![inline("", b"")]),
            ("content", vec![bad_size]),
            ("a listing on a file", vec![on_a_file]),
            ("too many entries", too_many),
            (
                "twice",
                vec![dir("t", Some(vec![])), dir("t", Some(vec![]))],
            ),
        ] {
            let entries = vec![
                inline("ok", b"ok"),
                dir("d", Some(vec![dir("e", Some(nested))])),
            ];
            let listing = FsListing { entries };
            let (storage, _asked) = serve_with(limits, move |_| {
                fs_response::Result::Listing(listing.clone())
            });
            let err = storage.list("/mnt/m").await.unwrap_err();
            assert!(matches!(err, VfsError::Io(_)), "{case}: {err:?}");
            let cache = lock(&storage.remote.cache);
            assert_eq!(cache.lists.len(), 1, "{case}: only the failed listing");
            assert!(cache.blocks.is_empty() && cache.listed == 0, "{case}");
        }
    }

    /// What nested listings the clients send, and why the server refuses
    /// them, is counted; a top-level listing's failures aren't
    #[test]
    fn nested_listings_are_counted() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let limits = MountLimits::default();
            let mut cache = Cache::new(limits.max_cache_bytes);
            // a/b is listed already, so it's ignored
            cache
                .lists
                .insert("/mnt/m/a/b".into(), fetched(Arc::default()));
            let root = |nested| FsListing {
                entries: vec![dir("n", Some(nested))],
            };
            cache
                .take_listing(limits, "/mnt/m".into(), nested_root())
                .unwrap();
            for bad in [
                root(vec![inline("x/y", b"")]),
                root(vec![inline("", b"")]),
                FsListing {
                    entries: vec![FsEntry {
                        listing: Some(FsListing::default()),
                        ..entry("f", file(0))
                    }],
                },
                // Not a nested listing's: uncounted
                FsListing {
                    entries: vec![inline("..", b"")],
                },
            ] {
                assert!(cache.take_listing(limits, "/mnt/m".into(), bad).is_err());
            }
        });
        let text = handle.render();
        for line in [
            r#"eryx_mount_nested_listing_dirs_total{outcome="kept"} 1"#,
            r#"eryx_mount_nested_listing_dirs_total{outcome="ignored"} 1"#,
            "eryx_mount_nested_listing_entries_total 2",
            r#"eryx_mount_nested_listings_rejected_total{reason="bad_name"} 2"#,
            r#"eryx_mount_nested_listings_rejected_total{reason="not_a_directory"} 1"#,
        ] {
            assert!(text.lines().any(|l| l == line), "{line} in\n{text}");
        }
        assert_eq!(text.matches("rejected_total{").count(), 2, "{text}");
    }

    /// Nested listings count towards the listing bytes as if listed apart,
    /// with their paths
    #[tokio::test]
    async fn nested_listings_count_towards_the_listing_bytes() {
        // The root's `d` (1 + 64), and `/mnt/m/d`'s `f` with its path
        // (8 + 1 + 64 + NESTED_BYTES)
        let needed = 65 + 73 + NESTED_BYTES;
        for (max, ok) in [(needed, true), (needed - 1, false)] {
            let limits = MountLimits {
                max_listing_bytes: max,
                ..MountLimits::default()
            };
            let (storage, _asked) = serve_with(limits, |_| {
                fs_response::Result::Listing(FsListing {
                    entries: vec![dir("d", Some(vec![entry("f", file(1))]))],
                })
            });
            assert_eq!(storage.list("/mnt/m").await.is_ok(), ok, "{max}");
            let listed = lock(&storage.remote.cache).listed;
            assert_eq!(listed, if ok { needed } else { 0 });
        }
    }

    /// Nesting deeper than a protobuf decoder allows is checked without
    /// recursion, and each level is cached
    #[tokio::test]
    async fn deep_nesting_is_walked_without_recursion() {
        const DEPTH: usize = 500;
        let mut listing = None;
        for _ in 0..DEPTH {
            listing = Some(vec![dir("d", listing)]);
        }
        let entries = listing.unwrap();
        let (storage, asked) = serve_with(MountLimits::default(), move |_| {
            fs_response::Result::Listing(FsListing {
                entries: entries.clone(),
            })
        });
        storage.list("/mnt/m").await.unwrap();
        let deepest = format!("/mnt/m{}", "/d".repeat(DEPTH - 1));
        assert_eq!(names(storage.list(&deepest).await.unwrap()), ["d"]);
        assert_eq!(lock(&asked).len(), 1);
    }

    /// What the proto's comment promises: 40 levels of nested listings
    /// decode, and prost refuses too many
    #[test]
    fn forty_levels_of_nesting_decode() {
        use crate::proto::eryx::v1::{ClientMessage, client_message};
        let message = |depth: usize| {
            let mut listing = FsListing::default();
            for _ in 0..depth {
                listing = FsListing {
                    entries: vec![FsEntry {
                        listing: Some(listing),
                        ..dir("d", None)
                    }],
                };
            }
            ClientMessage {
                message: Some(client_message::Message::FsResponse(FsResponse {
                    op_id: String::new(),
                    result: Some(fs_response::Result::Listing(listing)),
                })),
            }
            .encode_to_vec()
        };
        assert!(ClientMessage::decode(message(40).as_slice()).is_ok());
        assert!(ClientMessage::decode(message(60).as_slice()).is_err());
    }

    #[test]
    fn times_past_systemtime_dont_panic() {
        let stat = Stat {
            is_dir: false,
            size: 0,
            modified: Some(1e19),
            version: None,
        };
        assert_eq!(metadata(&stat).modified, SystemTime::UNIX_EPOCH);
    }

    #[tokio::test]
    async fn the_cache_evicts_old_blocks() {
        const CACHE_BYTES: u64 = 4 * BLOCK_SIZE;
        let mut cache = Cache::new(CACHE_BYTES);
        let done = |b: &'static [u8]| fetched(Arc::new(b.to_vec()));
        for i in 0..(CACHE_BYTES / BLOCK_SIZE) {
            cache.reserve(BLOCK_SIZE).unwrap();
            cache.add_block(("/f".into(), i), BLOCK_SIZE, done(b"x"));
        }
        // An unfinished block stays; the oldest finished one goes
        let pending = futures::future::pending().boxed().shared();
        cache.blocks.insert(("/f".into(), 0), pending);
        cache.reserve(BLOCK_SIZE).unwrap();
        assert!(cache.blocks.contains_key(&("/f".into(), 0)));
        assert!(!cache.blocks.contains_key(&("/f".into(), 1)));
        assert!(cache.reserve(CACHE_BYTES + 1).is_err());
    }

    /// `defs`' mounts, served by a client with nothing in it
    fn empty_mounts(defs: &[Mount], limits: MountLimits) -> Arc<Mounts> {
        let (tx, mut rx) = mpsc::channel(16);
        let mounts =
            Arc::new(Mounts::new(defs, limits, tx.downgrade(), CancellationToken::new()).unwrap());
        let answers = Arc::clone(&mounts);
        tokio::spawn(async move {
            let _tx = tx;
            while let Some(msg) = rx.recv().await {
                answers.reply(FsResponse {
                    op_id: fs_request(msg).op_id,
                    result: Some(fs_response::Result::Error(FsError {
                        code: FsErrorCode::NotFound.into(),
                        message: String::new(),
                    })),
                });
            }
        });
        mounts
    }

    fn writable(path: &str, max_write_bytes: Option<u64>) -> Mount {
        Mount {
            path: path.into(),
            writable: true,
            max_write_bytes,
            ..Mount::default()
        }
    }

    /// The charge for a mount's directory is what its upper layer charges
    #[test]
    fn root_charge_is_what_the_upper_layer_charges() {
        for path in ["/mnt/a", "/workspace", "/mnt/x/yy/zzz"] {
            let charge = root_charge(path);
            assert!(
                InMemoryStorage::with_max_bytes(charge)
                    .mkdir_sync(path)
                    .is_ok()
            );
            assert!(
                InMemoryStorage::with_max_bytes(charge - 1)
                    .mkdir_sync(path)
                    .is_err()
            );
        }
    }

    /// Each mount has its own budget, and they all share the server's limit
    #[tokio::test]
    async fn mounts_have_their_own_budgets_within_the_servers() {
        let limits = MountLimits {
            max_write_bytes: 10_000,
            ..MountLimits::default()
        };
        let defs = [
            writable("/mnt/a", Some(1000)),
            writable("/mnt/b", None),
            writable("/mnt/c", Some(0)),
        ];
        let mounts = empty_mounts(&defs, limits);
        let overlay = |i: usize| Arc::clone(mounts.mounts[i].1.as_ref().unwrap());
        let quota = |r: VfsResult<()>| matches!(r, Err(VfsError::QuotaExceeded(_)));
        let (a, b, c) = (overlay(0), overlay(1), overlay(2));

        assert!(quota(a.write("/mnt/a/f", &[0; 1000]).await));
        a.write("/mnt/a/f", &[0; 800]).await.unwrap();
        assert!(quota(c.write("/mnt/c/f", b"").await));
        assert!(quota(c.mkdir("/mnt/c/d").await));
        // b has the server's limit, less what a holds; the mounts'
        // directories are free
        let cost = |len: u64| len + "/mnt/b/f".len() as u64 + ENTRY_OVERHEAD_BYTES;
        let a_holds = cost(800);
        let fits = |len: u64| cost(len) + a_holds <= 10_000;
        assert!(fits(9056) && !fits(9057));
        assert!(quota(b.write("/mnt/b/f", &[0; 9057]).await));
        b.write("/mnt/b/f", &[0; 9056]).await.unwrap();
        a.delete("/mnt/a/f").await.unwrap();
        b.write("/mnt/b/f", &[0; 9928]).await.unwrap();
        assert!(quota(b.write("/mnt/b/f", &[0; 9929]).await));

        // A server limit of 0 still mounts them all
        let limits = MountLimits {
            max_write_bytes: 0,
            ..MountLimits::default()
        };
        let defs: Vec<_> = (0..8)
            .map(|i| writable(&format!("/mnt/{i}"), None))
            .collect();
        let mounts = empty_mounts(&defs, limits);
        let overlay = mounts.mounts[7].1.as_ref().unwrap();
        assert!(quota(overlay.write("/mnt/7/f", b"").await));
    }

    /// A writable mount's changes are relative to it, and a big file comes
    /// in chunks
    #[tokio::test]
    async fn changes_are_relative_and_chunked() {
        let mounts = empty_mounts(&[writable("/mnt/m", None)], MountLimits::default());
        let overlay = mounts.mounts[0].1.as_ref().unwrap();
        let data: Vec<u8> = (0..CHUNK * 2 + 10).map(|i| (i % 251) as u8).collect();
        overlay.write("/mnt/m/f", &data).await.unwrap();
        overlay.write("/mnt/m/empty", b"").await.unwrap();
        let mut offsets = Vec::new();
        let mut joined = Vec::new();
        for c in mounts.changes().await.unwrap() {
            assert_eq!(c.mount, "/mnt/m");
            let Some(fs_change::Change::Write(w)) = c.change else {
                panic!("not a write: {c:?}");
            };
            offsets.push((c.path, w.offset));
            joined.extend(w.data);
        }
        let chunk = CHUNK as u64;
        let f = |offset| ("f".to_string(), offset);
        assert_eq!(offsets, [("empty".into(), 0), f(0), f(chunk), f(2 * chunk)]);
        assert_eq!(joined, data);
    }
}
