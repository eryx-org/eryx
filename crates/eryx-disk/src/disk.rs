//! One run's view of a disk.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::StreamExt as _;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::cache::Cache;
use crate::device::{Device, DeviceError, Geometry};
use crate::manifest::Manifest;
use crate::objects::{Access, Hash, ObjectError, ObjectRef, ObjectStore, hash};

/// Chunk indexes a run remembers as read first, to fetch together next time.
const HOT: usize = 128;
/// Bytes of chunks fetched ahead that are kept in memory when there is no
/// cache to hold them.
const AHEAD_BYTES: usize = 64 << 20;
/// How far past a miss to look for chunks to fetch with it, in windows.
const AHEAD_SCAN: u32 = 8;
/// Chunk indexes that share a read-ahead window. A filesystem keeps
/// different things in different parts of its disk, and how one part is
/// read says little about another.
const ZONE: u32 = 1024;

/// Why a disk could not be opened or finished. Never carries a chunk's
/// contents.
#[derive(Debug, thiserror::Error)]
pub enum DiskError {
    /// An object named as a manifest's is not one.
    #[error("not a disk manifest")]
    BadManifest,
    /// The store returned bytes that don't hash to what was asked for.
    #[error("an object does not match its hash")]
    Mismatch,
    /// The version has more chunks, or larger ones, than
    /// [`DiskOptions::max_geometry`] allows, or can hold more bytes than
    /// [`DiskOptions::max_bytes`] does.
    #[error(
        "the disk is larger than allowed: {} chunks of up to {} bytes",
        .0.chunk_count,
        .0.chunk_max
    )]
    TooLarge(Geometry),
    /// The object store failed.
    #[error(transparent)]
    Object(#[from] ObjectError),
    /// A chunk the run wrote could not be stored, so the run has no version
    /// to land.
    #[error("a chunk could not be stored: {0}")]
    UploadFailed(String),
}

/// A version kept in a store of its own that a disk's versions are made
/// from, read-only: see [`DiskOptions::layers`].
#[derive(Clone)]
pub struct Layer {
    /// Where the layer's objects are.
    pub objects: Arc<dyn ObjectStore>,
    /// The layer's version.
    pub root: Hash,
    /// A local copy of the layer's objects, or none.
    pub cache: Option<Arc<Cache>>,
}

impl std::fmt::Debug for Layer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Layer")
            .field("root", &hex::encode(self.root))
            .field("cache", &self.cache.is_some())
            .finish_non_exhaustive()
    }
}

/// How to open a disk.
#[derive(Debug, Clone)]
pub struct DiskOptions {
    /// Refuse writes. Nothing is stored and `finish` returns no root.
    pub read_only: bool,
    /// A local copy of the disk's own objects, or none.
    pub cache: Option<Arc<Cache>>,
    /// Versions in other stores that the opened version is made from, such
    /// as one every tenant's disk starts as. An object a layer's version
    /// names is read from that layer's store (and its cache); every other
    /// object is the disk's own, and so is everything a run stores. A
    /// chunk a layer has is never stored again, so a version made from a
    /// layer holds only what changed.
    ///
    /// An object is read from the first layer whose version names it, so a
    /// layer made from another comes after it. Open a version with the
    /// layers it was made with: the objects it has from them are nowhere
    /// else. Used by [`Disk::open`] only.
    pub layers: Vec<Layer>,
    /// Bytes of written chunks kept in memory before the oldest are uploaded
    /// (write-back). A chunk written again while it is here costs no upload.
    /// Default 256 MiB.
    pub stage_bytes: usize,
    /// Uploads and fetches in flight at once. Default 32.
    pub parallel: usize,
    /// Most chunks fetched together on a miss. Default 32; 1 turns reading
    /// ahead off.
    pub readahead: u32,
    /// Chunk indexes to fetch together when the disk opens: a previous
    /// run's [`Outcome::hot`].
    pub hot: Vec<u32>,
    /// The largest version to open: one with more chunks than this has, or
    /// larger ones, is refused before more than its root is fetched. A
    /// version's list of chunks is held in memory, 32 bytes a chunk, so
    /// this bounds what opening one can cost. Default: no limit.
    pub max_geometry: Option<Geometry>,
    /// The most bytes a version may hold, `chunk_count` chunks of
    /// `chunk_max` bytes: one that can hold more is refused, like one
    /// larger than [`max_geometry`](Self::max_geometry), on its root's word.
    /// It holds for every version a disk opens, the disk's and each of its
    /// layers', so it bounds what opening them can cost together. Default:
    /// no limit.
    pub max_bytes: Option<u64>,
    /// Record what the host does, without hashes or contents; see [`Trace`].
    pub trace: bool,
}

impl Default for DiskOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            cache: None,
            layers: Vec::new(),
            stage_bytes: 256 << 20,
            parallel: 32,
            readahead: 32,
            hot: Vec::new(),
            max_geometry: None,
            max_bytes: None,
            trace: false,
        }
    }
}

/// What a run did to its disk, in counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Chunks the sandbox asked for.
    pub gets: u64,
    /// Of those, how many indexes held no chunk.
    pub holes: u64,
    /// Chunks the sandbox wrote.
    pub puts: u64,
    /// Bytes in those writes.
    pub put_bytes: u64,
    /// Chunk indexes the sandbox discarded.
    pub discards: u64,
    /// Times the sandbox declared its state consistent.
    pub flushes: u64,
    /// Objects fetched from the store.
    pub object_gets: u64,
    /// Bytes in those objects.
    pub object_get_bytes: u64,
    /// Objects sent to the store.
    pub object_puts: u64,
    /// Bytes in those objects.
    pub object_put_bytes: u64,
    /// Written chunks not sent because the store already had those bytes.
    pub object_puts_avoided: u64,
    /// Reads answered by the local cache.
    pub cache_hits: u64,
    /// Fetches from the store that failed or returned the wrong bytes.
    pub failed_gets: u64,
    /// Written chunks uploaded before a flush, to make room in memory.
    pub stage_evictions: u64,
    /// Distinct chunk indexes the sandbox read.
    pub chunks_read: u64,
    /// Chunk indexes that differ between the opened version and the last
    /// flushed state.
    pub chunks_dirty: u64,
    /// Manifest objects written for the new version.
    pub manifest_objects_written: u64,
    /// Chunks in the state the run leaves: the last flushed one, or the
    /// opened version.
    pub live_chunks: u64,
}

/// What the host did for a run, without hashes or contents.
///
/// Two runs that make the same calls with the same lengths leave the same
/// trace whatever their bytes hold, which is how to check that the host
/// doesn't look inside them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trace {
    /// The sandbox's calls and what they were answered with, in order:
    /// `get 3 -> a chunk`, `get 3 -> nothing`, `get 3 -> 40` (bytes, for a
    /// chunk not yet hashed), `put 7 1048577`, `discard 9 2`, `flush`, and
    /// last `finish: 2 chunks changed, 2 manifest objects`.
    pub calls: Vec<String>,
    /// Requests to the object store: `GET 1048577`, `PUT 1048577`. Sorted,
    /// since they run concurrently.
    pub requests: Vec<String>,
}

/// What a run left behind.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// The root of the version the run produced: `None` if nothing changed,
    /// the disk was read-only, or the sandbox never flushed.
    pub root: Option<Hash>,
    /// The root the run opened; `None` for a new disk.
    pub base: Option<Hash>,
    /// What the run did, in counts.
    pub stats: Stats,
    /// The first chunk indexes the run read, in order, at most 128: pass
    /// them as [`DiskOptions::hot`] next time.
    pub hot: Vec<u32>,
    /// What the store first refused or failed at, if it did: an upload, or
    /// else a fetch. The sandbox was only told that its call failed.
    pub failure: Option<String>,
    /// What the host did, if [`DiskOptions::trace`] was set.
    pub trace: Option<Trace>,
}

/// What a run asked of its stores, whichever store it was.
#[derive(Default)]
struct Counters {
    gets: AtomicU64,
    get_bytes: AtomicU64,
    puts: AtomicU64,
    put_bytes: AtomicU64,
    cache_hits: AtomicU64,
    failed_gets: AtomicU64,
    /// Why the first fetch that failed did.
    failed_get: Mutex<Option<String>>,
    requests: Option<Mutex<Vec<String>>>,
}

impl Counters {
    /// Count a fetch that failed, and keep why if it is the first.
    fn get_failed(&self, why: impl FnOnce() -> String) {
        self.failed_gets.fetch_add(1, Ordering::Relaxed);
        self.failed_get
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(why);
    }

    fn request(&self, line: impl FnOnce() -> String) {
        if let Some(requests) = &self.requests {
            requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(line());
        }
    }
}

/// An object store with the local cache in front of it.
struct Tier {
    objects: Arc<dyn ObjectStore>,
    cache: Option<Arc<Cache>>,
    counters: Arc<Counters>,
}

impl Tier {
    /// The object from the local cache, if it is there and intact.
    async fn cached(&self, hash: &Hash) -> Option<Bytes> {
        let data = self.cache.as_ref()?.get(hash).await?;
        self.counters.cache_hits.fetch_add(1, Ordering::Relaxed);
        Some(data)
    }

    /// Whether the local cache believes it holds the object.
    fn holds(&self, hash: &Hash) -> bool {
        self.cache.as_ref().is_some_and(|c| c.contains(hash))
    }

    /// The object from the store, checked against its hash before anything
    /// uses it, and kept in the cache.
    async fn fetch(&self, wanted: &Hash) -> Result<Bytes, DiskError> {
        let data = self.fetch_unchecked(wanted).await?;
        if hash(&data) != *wanted {
            self.counters.get_failed(|| DiskError::Mismatch.to_string());
            return Err(DiskError::Mismatch);
        }
        if let Some(cache) = &self.cache {
            cache.insert(wanted, &data).await;
        }
        Ok(data)
    }

    /// What the store returns for `wanted`, which may not be it.
    async fn fetch_unchecked(&self, wanted: &Hash) -> Result<Bytes, ObjectError> {
        let data = match self.objects.get(wanted).await {
            Ok(data) => data,
            Err(e) => {
                self.counters.get_failed(|| e.to_string());
                return Err(e);
            }
        };
        self.counters.gets.fetch_add(1, Ordering::Relaxed);
        self.counters
            .get_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.counters.request(|| format!("GET {}", data.len()));
        Ok(data)
    }
}

/// One store as the manifest code sees it: reads come from the cache when
/// they can. As with any store, the caller checks what it gets.
#[async_trait::async_trait]
impl ObjectStore for Tier {
    async fn get(&self, wanted: &Hash) -> Result<Bytes, ObjectError> {
        if let Some(data) = self.cached(wanted).await {
            return Ok(data);
        }
        let data = self.fetch_unchecked(wanted).await?;
        if let (Some(cache), true) = (&self.cache, hash(&data) == *wanted) {
            cache.insert(wanted, &data).await;
        }
        Ok(data)
    }

    async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError> {
        self.objects.put(hash, data.clone()).await?;
        self.counters.puts.fetch_add(1, Ordering::Relaxed);
        self.counters
            .put_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.counters.request(|| format!("PUT {}", data.len()));
        if let Some(cache) = &self.cache {
            cache.insert(hash, &data).await;
        }
        Ok(())
    }

    async fn prepare(&self, access: Access, objects: &[ObjectRef]) -> Result<(), ObjectError> {
        // What the cache holds won't be fetched, so nothing is asked for it.
        let fetched: Vec<ObjectRef> = match (&self.cache, access) {
            (Some(cache), Access::Get) => objects
                .iter()
                .filter(|object| !cache.contains(&object.hash))
                .copied()
                .collect(),
            _ => objects.to_vec(),
        };
        if fetched.is_empty() {
            return Ok(());
        }
        self.objects.prepare(access, &fetched).await
    }
}

/// Chunks held in memory by index, and the order they were put there in. An
/// index put again, or taken away and put anew, is as new as its last put:
/// it has one place in the order.
#[derive(Default)]
struct Held {
    /// Each chunk, and when it was put.
    chunks: HashMap<u32, (Bytes, u64)>,
    /// The indexes by when they were put, oldest first.
    order: BTreeMap<u64, u32>,
    clock: u64,
    bytes: usize,
}

impl Held {
    fn get(&self, index: u32) -> Option<&Bytes> {
        self.chunks.get(&index).map(|(data, _)| data)
    }

    fn contains(&self, index: u32) -> bool {
        self.chunks.contains_key(&index)
    }

    fn insert(&mut self, index: u32, data: Bytes) {
        self.remove(index);
        self.clock += 1;
        self.bytes += data.len();
        self.order.insert(self.clock, index);
        self.chunks.insert(index, (data, self.clock));
    }

    fn remove(&mut self, index: u32) -> Option<Bytes> {
        let (data, put) = self.chunks.remove(&index)?;
        self.order.remove(&put);
        self.bytes -= data.len();
        Some(data)
    }

    /// Take away the chunk that was put longest ago.
    fn pop_oldest(&mut self) -> Option<(u32, Bytes)> {
        let (_, index) = self.order.pop_first()?;
        let (data, _) = self.chunks.remove(&index)?;
        self.bytes -= data.len();
        Some((index, data))
    }

    /// Take away every chunk, in index order.
    fn drain(&mut self) -> Vec<(u32, Bytes)> {
        self.order.clear();
        self.bytes = 0;
        let mut out: Vec<(u32, Bytes)> = self
            .chunks
            .drain()
            .map(|(index, (data, _))| (index, data))
            .collect();
        out.sort_unstable_by_key(|(index, _)| *index);
        out
    }
}

/// What a disk opened with `options` takes of a version: see
/// [`DiskOptions::max_geometry`] and [`DiskOptions::max_bytes`].
fn limit(options: &DiskOptions) -> crate::manifest::Limit {
    crate::manifest::Limit {
        geometry: options.max_geometry,
        bytes: options.max_bytes,
    }
}

/// The disk's own store and its layers': an object a layer's version
/// names is read from that layer, and everything else from the disk's own
/// store, which is where everything is written.
struct Store {
    own: Tier,
    /// Each layer, with every object its version names.
    layers: Vec<(Tier, HashSet<Hash>)>,
    counters: Arc<Counters>,
}

impl Store {
    /// The disk's own store, and no layers.
    fn new(objects: Arc<dyn ObjectStore>, options: &DiskOptions) -> Self {
        let counters = Arc::new(Counters {
            requests: options.trace.then(Mutex::default),
            ..Counters::default()
        });
        Self {
            own: Tier {
                objects,
                cache: options.cache.clone(),
                counters: Arc::clone(&counters),
            },
            layers: Vec::new(),
            counters,
        }
    }

    /// The disk's own store and its layers, each layer's version read to
    /// learn what it names.
    async fn open(objects: Arc<dyn ObjectStore>, options: &DiskOptions) -> Result<Self, DiskError> {
        let mut store = Self::new(objects, options);
        for layer in &options.layers {
            let tier = Tier {
                objects: Arc::clone(&layer.objects),
                cache: layer.cache.clone(),
                counters: Arc::clone(&store.counters),
            };
            let version = Manifest::load_within(&tier, &layer.root, limit(options)).await?;
            let names = version.objects().collect();
            store.layers.push((tier, names));
        }
        Ok(store)
    }

    /// Where the object is: the first layer whose version names it, or the
    /// disk's own store.
    fn tier(&self, hash: &Hash) -> &Tier {
        self.layers
            .iter()
            .find(|(_, names)| names.contains(hash))
            .map_or(&self.own, |(tier, _)| tier)
    }

    /// Whether a layer has the object.
    fn in_layers(&self, hash: &Hash) -> bool {
        self.layers.iter().any(|(_, names)| names.contains(hash))
    }
}

/// The disk's stores as the manifest code sees them: each object is read
/// where it is, and written to the disk's own store.
#[async_trait::async_trait]
impl ObjectStore for Store {
    async fn get(&self, wanted: &Hash) -> Result<Bytes, ObjectError> {
        self.tier(wanted).get(wanted).await
    }

    async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError> {
        self.own.put(hash, data).await
    }

    async fn prepare(&self, access: Access, objects: &[ObjectRef]) -> Result<(), ObjectError> {
        if access == Access::Put || self.layers.is_empty() {
            return self.own.prepare(access, objects).await;
        }
        // Each store is asked about its own objects.
        let mut own = Vec::new();
        let mut layered = vec![Vec::new(); self.layers.len()];
        for object in objects {
            match self
                .layers
                .iter()
                .position(|(_, names)| names.contains(&object.hash))
            {
                Some(i) => layered[i].push(*object),
                None => own.push(*object),
            }
        }
        if !own.is_empty() {
            self.own.prepare(access, &own).await?;
        }
        for ((tier, _), objects) in self.layers.iter().zip(&layered) {
            if !objects.is_empty() {
                tier.prepare(access, objects).await?;
            }
        }
        Ok(())
    }
}

/// The newest bytes of chunks the run wrote and the host has not hashed or
/// sent yet: a write-back cache. A chunk written again before it is sent
/// costs no upload. Past `limit` bytes the chunks written longest ago go to
/// the store, so it can always be emptied by uploading.
#[derive(Default)]
struct Stage {
    held: Held,
    limit: usize,
}

impl Stage {
    /// The chunks written longest ago, if the stage is over its limit:
    /// enough of them to leave an eighth of it free, so they go to the
    /// store as one batch.
    fn overflow(&mut self) -> Vec<(u32, Bytes)> {
        let mut out = Vec::new();
        if self.held.bytes <= self.limit {
            return out;
        }
        let target = self.limit - self.limit / 8;
        while self.held.bytes > target {
            let Some(oldest) = self.held.pop_oldest() else {
                break;
            };
            out.push(oldest);
        }
        out
    }
}

/// What uploads share with the disk.
#[derive(Default)]
struct UploadState {
    /// Chunks on their way to the store. A chunk leaves once it is stored,
    /// so the host holds a bounded number of them.
    in_flight: Mutex<HashMap<Hash, Bytes>>,
    /// The first upload that failed. Never cleared: a run that lost a chunk
    /// has no version to land.
    failed: Mutex<Option<String>>,
}

impl UploadState {
    fn fail(&self, message: String) {
        self.failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(message);
    }

    fn failure(&self) -> Option<String> {
        self.failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn in_flight(&self, hash: &Hash) -> Option<Bytes> {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(hash)
            .cloned()
    }
}

/// Uploads run in the background, a bounded number at once.
struct Uploads {
    state: Arc<UploadState>,
    permits: Arc<Semaphore>,
    tasks: JoinSet<()>,
    /// Hashes sent or on their way in this run.
    sent: HashSet<Hash>,
}

impl Uploads {
    fn new(parallel: usize) -> Self {
        Self {
            state: Arc::default(),
            permits: Arc::new(Semaphore::new(parallel.max(1))),
            tasks: JoinSet::new(),
            sent: HashSet::new(),
        }
    }

    /// Send a chunk, unless these bytes already went. Waits while as many
    /// uploads as allowed are running, so what the stage lets go of doesn't
    /// pile up in memory.
    async fn send(&mut self, store: &Arc<Store>, hash: Hash, data: Bytes) {
        if !self.sent.insert(hash) {
            return;
        }
        self.state
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hash, data.clone());
        // The semaphore is never closed.
        let Ok(permit) = self.permits.clone().acquire_owned().await else {
            return;
        };
        while self.tasks.try_join_next().is_some() {}
        let (store, state) = (store.clone(), self.state.clone());
        self.tasks.spawn(async move {
            if let Err(e) = store.put(&hash, data).await {
                state.fail(e.to_string());
            }
            state
                .in_flight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&hash);
            drop(permit);
        });
    }

    /// Wait for everything sent to land.
    async fn wait(&mut self) -> Result<(), String> {
        while let Some(joined) = self.tasks.join_next().await {
            if joined.is_err() {
                self.state.fail("an upload did not finish".to_string());
            }
        }
        match self.state.failure() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// Chunks fetched ahead of the sandbox asking for them, when there is no
/// local cache to hold them: the ones fetched last, up to [`AHEAD_BYTES`].
#[derive(Default)]
struct Ahead {
    held: Held,
}

impl Ahead {
    fn insert(&mut self, index: u32, data: Bytes) {
        self.held.insert(index, data);
        while self.held.bytes > AHEAD_BYTES {
            if self.held.pop_oldest().is_none() {
                break;
            }
        }
    }
}

/// Fetch several chunks at once, each from the store it is in, and hand
/// each to `each` as it arrives: at most `parallel` are held here at once,
/// however many are wanted.
async fn fetch_each(
    store: &Store,
    parallel: usize,
    wanted: &[(u32, Hash)],
    mut each: impl FnMut(u32, Hash, Result<Bytes, DiskError>),
) {
    if wanted.is_empty() {
        return;
    }
    let objects: Vec<ObjectRef> = wanted.iter().map(|(_, h)| ObjectRef::to_get(*h)).collect();
    if let Err(e) = store.prepare(Access::Get, &objects).await {
        let message = e.to_string();
        for (index, h) in wanted {
            each(*index, *h, Err(ObjectError::Failed(message.clone()).into()));
        }
        return;
    }
    let mut fetched = futures::stream::iter(wanted.iter().copied())
        .map(|(index, h)| async move { (index, h, store.tier(&h).fetch(&h).await) })
        .buffer_unordered(parallel);
    while let Some((index, h, result)) = fetched.next().await {
        each(index, h, result);
    }
}

/// One run's view of a disk: the version it opened plus what it wrote.
///
/// What the run writes is staged in memory and uploaded under its hash,
/// where no version names it yet. [`flush`](Device::flush) marks a
/// consistent state, and [`finish`](Self::finish) stores a manifest for the
/// last one. A run that is dropped instead leaves no version behind.
pub struct Disk {
    store: Arc<Store>,
    geometry: Geometry,
    read_only: bool,
    base_root: Option<Hash>,
    /// The version the run opened.
    base: Manifest,
    /// Every hash the opened version names: bytes the store already has.
    /// Built on the first upload.
    base_hashes: Option<HashSet<Hash>>,
    /// The object of each chunk that is stored or on its way.
    current: Manifest,
    stage: Stage,
    /// The state as of the sandbox's last flush: what `finish` lands.
    flushed: Option<Manifest>,
    uploads: Uploads,
    ahead: Ahead,
    parallel: usize,
    readahead: u32,
    /// How many chunks the last miss in each zone fetched.
    windows: HashMap<u32, u32>,
    read: HashSet<u32>,
    hot: Vec<u32>,
    stats: Stats,
    calls: Option<Vec<String>>,
}

impl std::fmt::Debug for Disk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Disk")
            .field("geometry", &self.geometry)
            .field("read_only", &self.read_only)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl Disk {
    /// A new, empty disk. Nothing is fetched or stored until it is used.
    #[must_use]
    pub fn create(objects: Arc<dyn ObjectStore>, geometry: Geometry, options: DiskOptions) -> Self {
        let store = Store::new(objects, &options);
        Self::new(store, None, Manifest::empty(geometry), &options)
    }

    /// The version whose manifest root is `root`, in `objects` or one of
    /// [`DiskOptions::layers`].
    ///
    /// # Errors
    ///
    /// If a manifest, the version's or a layer's, can't be fetched or is
    /// not one.
    pub async fn open(
        objects: Arc<dyn ObjectStore>,
        root: Hash,
        options: DiskOptions,
    ) -> Result<Self, DiskError> {
        let store = Store::open(objects, &options).await?;
        let base = Manifest::load_within(&store, &root, limit(&options)).await?;
        let mut disk = Self::new(store, Some(root), base, &options);
        disk.warm(&options.hot).await;
        Ok(disk)
    }

    fn new(store: Store, base_root: Option<Hash>, base: Manifest, options: &DiskOptions) -> Self {
        Self {
            store: Arc::new(store),
            geometry: base.geometry(),
            read_only: options.read_only,
            base_root,
            current: base.clone(),
            base,
            base_hashes: None,
            stage: Stage {
                limit: options.stage_bytes,
                ..Stage::default()
            },
            flushed: None,
            uploads: Uploads::new(options.parallel),
            ahead: Ahead::default(),
            parallel: options.parallel.max(1),
            readahead: options.readahead.max(1),
            windows: HashMap::new(),
            read: HashSet::new(),
            hot: Vec::new(),
            stats: Stats::default(),
            calls: options.trace.then(Vec::new),
        }
    }

    /// The root the run opened; `None` for a new disk.
    #[must_use]
    pub fn base(&self) -> Option<Hash> {
        self.base_root
    }

    /// Wait for uploads, and store a manifest for the last flushed state if
    /// it differs from what was opened, or the disk is new.
    ///
    /// The returned root names the run's version. Making it the disk's
    /// current one, and noticing that another run got there first, is the
    /// caller's business.
    ///
    /// # Errors
    ///
    /// [`DiskError::UploadFailed`] if any chunk the run wrote could not be
    /// stored: then no manifest is written. Or the store's error from
    /// writing the manifest.
    pub async fn finish(mut self) -> Result<Outcome, DiskError> {
        self.uploads.wait().await.map_err(DiskError::UploadFailed)?;
        let mut root = None;
        if let (false, Some(flushed)) = (self.read_only, &self.flushed) {
            self.stats.chunks_dirty = flushed.differences(&self.base) as u64;
            if self.base_root.is_none() || !flushed.same_chunks(&self.base) {
                let (stored, sent) = flushed.store_counted(&*self.store).await?;
                self.stats.manifest_objects_written = sent;
                root = Some(stored);
            }
        }
        let (dirty, manifest) = (self.stats.chunks_dirty, self.stats.manifest_objects_written);
        self.call(|| format!("finish: {dirty} chunks changed, {manifest} manifest objects"));
        Ok(self.outcome(root))
    }

    /// Leave the disk as it was opened: nothing more is stored and no
    /// version is made, whatever the run flushed. Returns what the run did.
    ///
    /// For a run whose changes are not wanted, or could not all be written.
    #[must_use]
    pub fn abandon(mut self) -> Outcome {
        self.uploads.tasks.abort_all();
        self.call(|| "abandon".to_string());
        self.outcome(None)
    }

    /// What the run did, with `root` as the version it leaves.
    fn outcome(mut self, root: Option<Hash>) -> Outcome {
        let left = match root {
            Some(_) => self.flushed.as_ref().unwrap_or(&self.base),
            None => &self.base,
        };
        self.stats.live_chunks = left.chunks().count() as u64;
        self.stats.chunks_read = self.read.len() as u64;
        let counters = &self.store.counters;
        self.stats.object_gets = counters.gets.load(Ordering::Relaxed);
        self.stats.object_get_bytes = counters.get_bytes.load(Ordering::Relaxed);
        self.stats.object_puts = counters.puts.load(Ordering::Relaxed);
        self.stats.object_put_bytes = counters.put_bytes.load(Ordering::Relaxed);
        self.stats.cache_hits = counters.cache_hits.load(Ordering::Relaxed);
        self.stats.failed_gets = counters.failed_gets.load(Ordering::Relaxed);
        let trace = self.calls.take().map(|calls| {
            let mut requests = self
                .store
                .counters
                .requests
                .as_ref()
                .map(|r| std::mem::take(&mut *r.lock().unwrap_or_else(|e| e.into_inner())))
                .unwrap_or_default();
            requests.sort();
            Trace { calls, requests }
        });
        let failed_get = self
            .store
            .counters
            .failed_get
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Outcome {
            root,
            base: self.base_root,
            stats: self.stats,
            hot: std::mem::take(&mut self.hot),
            failure: self.uploads.state.failure().or(failed_get),
            trace,
        }
    }

    fn call(&mut self, line: impl FnOnce() -> String) {
        if let Some(calls) = &mut self.calls {
            calls.push(line());
        }
    }

    /// Fetch the chunks a previous run read first, together. A guess: a
    /// failure here fails nothing. Each chunk goes to its cache, or to
    /// `ahead`, as it arrives, so however long the list, what the host
    /// holds of it is what `ahead` does and the fetches on their way.
    async fn warm(&mut self, hot: &[u32]) {
        let mut seen = HashSet::new();
        let wanted: Vec<(u32, Hash)> = hot
            .iter()
            .filter(|index| seen.insert(**index))
            .filter_map(|index| Some((*index, self.base.chunk(*index)?)))
            .filter(|(_, h)| !self.store.tier(h).holds(h))
            .collect();
        let (store, ahead) = (&self.store, &mut self.ahead);
        fetch_each(store, self.parallel, &wanted, |index, h, result| {
            if let (Ok(data), None) = (result, &store.tier(&h).cache) {
                ahead.insert(index, data);
            }
        })
        .await;
    }

    /// Hash chunks the stage let go of and send the ones the store lacks.
    async fn upload(&mut self, chunks: Vec<(u32, Bytes)>) {
        if chunks.is_empty() {
            return;
        }
        let base = &self.base;
        let known = self
            .base_hashes
            .get_or_insert_with(|| base.chunks().map(|(_, h)| h).collect());
        let mut send = Vec::new();
        for (index, data) in chunks {
            let h = hash(&data);
            self.current.set(index, Some(h));
            if known.contains(&h) || self.store.in_layers(&h) {
                self.stats.object_puts_avoided += 1;
            } else if !self.uploads.sent.contains(&h) && !send.iter().any(|(s, _)| *s == h) {
                send.push((h, data));
            } else {
                self.stats.object_puts_avoided += 1;
            }
        }
        if send.is_empty() {
            return;
        }
        let objects: Vec<ObjectRef> = send
            .iter()
            .map(|(h, data)| ObjectRef::to_put(*h, data))
            .collect();
        if let Err(e) = self.store.prepare(Access::Put, &objects).await {
            self.uploads.state.fail(e.to_string());
            return;
        }
        for (h, data) in send {
            self.uploads.send(&self.store, h, data).await;
        }
    }
}

#[async_trait::async_trait]
impl Device for Disk {
    fn geometry(&self) -> Geometry {
        self.geometry
    }

    async fn get(&mut self, index: u32) -> Result<Option<Bytes>, DeviceError> {
        if index >= self.geometry.chunk_count {
            return Err(DeviceError::OutOfRange);
        }
        self.stats.gets += 1;
        if self.read.insert(index) && self.hot.len() < HOT {
            self.hot.push(index);
        }
        if let Some(data) = self.stage.held.get(index).cloned() {
            self.call(|| format!("get {index} -> {}", data.len()));
            return Ok(Some(data));
        }
        let Some(wanted) = self.current.chunk(index) else {
            self.stats.holes += 1;
            self.call(|| format!("get {index} -> nothing"));
            return Ok(None);
        };
        self.call(|| format!("get {index} -> a chunk"));
        if let Some(data) = self.uploads.state.in_flight(&wanted) {
            return Ok(Some(data));
        }
        if let Some(data) = self.ahead.held.remove(index) {
            return Ok(Some(data));
        }
        if let Some(data) = self.store.tier(&wanted).cached(&wanted).await {
            return Ok(Some(data));
        }

        // A miss: fetch this chunk and the next ones the disk has
        // together. Requests in parallel take no longer than one, so each
        // miss widens the window, for this part of the disk. Indexes only:
        // the host has no idea what the chunks hold.
        let window = self.windows.entry(index / ZONE).or_insert(1);
        *window = (*window * 2).clamp(1, self.readahead);
        let window = *window;
        let mut batch = vec![(index, wanted)];
        let end = index
            .saturating_add(window.saturating_mul(AHEAD_SCAN))
            .min(self.geometry.chunk_count - 1);
        for next in index + 1..=end {
            if batch.len() >= window as usize {
                break;
            }
            // Only chunks that are in the store, that the sandbox has not
            // had yet, and that are not already at hand.
            let Some(h) = self.current.chunk(next) else {
                continue;
            };
            if self.read.contains(&next)
                || self.stage.held.contains(next)
                || self.ahead.held.contains(next)
                || self.uploads.state.in_flight(&h).is_some()
                || self.store.tier(&h).holds(&h)
            {
                continue;
            }
            batch.push((next, h));
        }
        let mut out = Err(DeviceError::Failed);
        let (store, ahead) = (&self.store, &mut self.ahead);
        fetch_each(store, self.parallel, &batch, |fetched, h, result| {
            if fetched == index {
                out = result.map(Some).map_err(|_| DeviceError::Failed);
            } else if let (Ok(data), None) = (result, &store.tier(&h).cache) {
                // What was fetched ahead is a guess: a failure there is not
                // this call's.
                ahead.insert(fetched, data);
            }
        })
        .await;
        out
    }

    async fn put(&mut self, index: u32, data: Bytes) -> Result<(), DeviceError> {
        if self.read_only {
            return Err(DeviceError::ReadOnly);
        }
        if index >= self.geometry.chunk_count {
            return Err(DeviceError::OutOfRange);
        }
        if data.len() > self.geometry.chunk_max as usize {
            return Err(DeviceError::TooLarge);
        }
        if data.is_empty() {
            return self.discard(index, 1).await;
        }
        if self.uploads.state.failure().is_some() {
            return Err(DeviceError::Failed);
        }
        self.stats.puts += 1;
        self.stats.put_bytes += data.len() as u64;
        self.call(|| format!("put {index} {}", data.len()));
        self.ahead.held.remove(index);
        self.stage.held.insert(index, data);
        let evicted = self.stage.overflow();
        self.stats.stage_evictions += evicted.len() as u64;
        self.upload(evicted).await;
        Ok(())
    }

    async fn discard(&mut self, first: u32, count: u32) -> Result<(), DeviceError> {
        if self.read_only {
            return Err(DeviceError::ReadOnly);
        }
        let range = crate::device::range(&self.geometry, first, count)?;
        self.stats.discards += u64::from(count);
        self.call(|| format!("discard {first} {count}"));
        for index in range {
            self.stage.held.remove(index);
            self.ahead.held.remove(index);
            self.current.set(index, None);
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), DeviceError> {
        self.stats.flushes += 1;
        self.call(|| "flush".to_string());
        if self.read_only {
            return Ok(());
        }
        let staged = self.stage.held.drain();
        self.upload(staged).await;
        self.uploads.wait().await.map_err(|_| DeviceError::Failed)?;
        self.flushed = Some(self.current.clone());
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::*;
    use crate::objects::MemoryObjects;

    const GEOMETRY: Geometry = Geometry {
        chunk_max: 64,
        chunk_count: 3000,
    };

    fn chunk(seed: u32, len: usize) -> Bytes {
        // Bytes that depend on the seed and nothing else.
        let mut state = u64::from(seed).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect::<Vec<u8>>()
            .into()
    }

    fn options() -> DiskOptions {
        DiskOptions::default()
    }

    /// A new disk holding `chunks`, and its root.
    async fn stored(objects: &Arc<MemoryObjects>, chunks: &[(u32, Bytes)]) -> Hash {
        let mut disk = Disk::create(objects.clone(), GEOMETRY, options());
        for (index, data) in chunks {
            disk.put(*index, data.clone()).await.unwrap();
        }
        disk.flush().await.unwrap();
        disk.finish().await.unwrap().root.unwrap()
    }

    #[tokio::test]
    async fn a_run_lands_a_version_another_can_open() {
        let objects = Arc::new(MemoryObjects::new());
        let mut disk = Disk::create(objects.clone(), GEOMETRY, options());
        assert_eq!(disk.geometry(), GEOMETRY);
        assert_eq!(disk.get(5).await.unwrap(), None);

        disk.put(5, chunk(5, 40)).await.unwrap();
        disk.put(6, chunk(6, 64)).await.unwrap();
        disk.put(2999, chunk(7, 1)).await.unwrap();
        // What was written reads back before it is stored anywhere.
        assert_eq!(disk.get(5).await.unwrap().unwrap(), chunk(5, 40));
        assert_eq!(objects.puts(), 0);
        disk.discard(6, 1).await.unwrap();
        assert_eq!(disk.get(6).await.unwrap(), None);
        disk.flush().await.unwrap();
        // And after, from the chunks on their way or stored.
        assert_eq!(disk.get(5).await.unwrap().unwrap(), chunk(5, 40));

        let outcome = disk.finish().await.unwrap();
        let root = outcome
            .root
            .expect("a new disk that was flushed has a version");
        assert_eq!(outcome.base, None);
        assert_eq!(outcome.stats.puts, 3);
        assert_eq!(outcome.stats.discards, 1);
        assert_eq!(outcome.stats.chunks_dirty, 2);
        assert_eq!(outcome.stats.live_chunks, 2);
        // Two chunks, two manifest pages and the root.
        assert_eq!(outcome.stats.object_puts, 5);
        assert_eq!(outcome.stats.manifest_objects_written, 3);
        assert_eq!(objects.len(), 5);

        let mut reopened = Disk::open(objects.clone(), root, options()).await.unwrap();
        assert_eq!(reopened.geometry(), GEOMETRY);
        assert_eq!(reopened.base(), Some(root));
        assert_eq!(reopened.get(5).await.unwrap().unwrap(), chunk(5, 40));
        assert_eq!(reopened.get(6).await.unwrap(), None);
        assert_eq!(reopened.get(2999).await.unwrap().unwrap(), chunk(7, 1));
        let outcome = reopened.finish().await.unwrap();
        assert_eq!(outcome.root, None, "a run that only reads lands nothing");
        assert_eq!(outcome.base, Some(root));
        assert_eq!(outcome.stats.chunks_read, 3);
        assert_eq!(outcome.stats.holes, 1);
    }

    #[tokio::test]
    async fn nothing_changed_means_no_new_version() {
        let objects = Arc::new(MemoryObjects::new());
        let root = stored(&objects, &[(1, chunk(1, 10))]).await;
        let before = objects.len();

        // Flushed without a write.
        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        disk.flush().await.unwrap();
        assert_eq!(disk.finish().await.unwrap().root, None);

        // The same bytes written back.
        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        disk.put(1, chunk(1, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let outcome = disk.finish().await.unwrap();
        assert_eq!(outcome.root, None);
        assert_eq!(outcome.stats.object_puts, 0);
        assert_eq!(outcome.stats.object_puts_avoided, 1);

        // Written and taken back.
        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        disk.put(2, chunk(2, 10)).await.unwrap();
        disk.discard(2, 1).await.unwrap();
        disk.flush().await.unwrap();
        assert_eq!(disk.finish().await.unwrap().root, None);
        assert_eq!(objects.len(), before);
    }

    #[tokio::test]
    async fn writes_that_were_never_flushed_are_not_landed() {
        let objects = Arc::new(MemoryObjects::new());
        let root = stored(&objects, &[(1, chunk(1, 10))]).await;

        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        disk.put(1, chunk(9, 10)).await.unwrap();
        assert_eq!(disk.finish().await.unwrap().root, None);

        // Only what was flushed lands, not what came after.
        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        disk.put(2, chunk(2, 10)).await.unwrap();
        disk.flush().await.unwrap();
        disk.put(3, chunk(3, 10)).await.unwrap();
        let next = disk.finish().await.unwrap().root.unwrap();
        let mut reopened = Disk::open(objects.clone(), next, options()).await.unwrap();
        assert_eq!(reopened.get(2).await.unwrap().unwrap(), chunk(2, 10));
        assert_eq!(reopened.get(3).await.unwrap(), None);
    }

    /// A version larger than the caller takes is refused on its root's
    /// word, before any of the rest is fetched.
    #[tokio::test]
    async fn a_version_larger_than_allowed_is_not_opened() {
        let objects = Arc::new(MemoryObjects::new());
        let root = stored(&objects, &[(1, chunk(1, 10)), (2999, chunk(2, 10))]).await;
        let within = |chunk_max, chunk_count| DiskOptions {
            max_geometry: Some(Geometry {
                chunk_max,
                chunk_count,
            }),
            ..options()
        };
        let gets = objects.gets();
        for limit in [within(64, 2999), within(63, 3000)] {
            let opened = Disk::open(objects.clone(), root, limit).await;
            assert!(
                matches!(opened, Err(DiskError::TooLarge(geometry)) if geometry == GEOMETRY),
                "{opened:?}"
            );
        }
        // Only the root was read, each time.
        assert_eq!(objects.gets() - gets, 2);
        let mut disk = Disk::open(objects.clone(), root, within(64, 3000))
            .await
            .unwrap();
        assert_eq!(disk.get(2999).await.unwrap().unwrap(), chunk(2, 10));
    }

    /// The byte limit holds for every version a disk opens, its layers'
    /// as well as its own: each is refused on its root's word, before any
    /// page of it is fetched.
    #[tokio::test]
    async fn a_version_or_layer_that_can_hold_more_bytes_than_allowed_is_not_opened() {
        // GEOMETRY can hold 3000 chunks of 64 bytes: 192,000 bytes.
        let base = Arc::new(MemoryObjects::new());
        let large = stored(&base, &[(1, chunk(1, 10)), (2999, chunk(2, 10))]).await;
        let own = Arc::new(MemoryObjects::new());
        let small = Geometry {
            chunk_max: 64,
            chunk_count: 10,
        };
        let mut disk = Disk::create(own.clone(), small, options());
        disk.put(1, chunk(3, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let root = disk.finish().await.unwrap().root.unwrap();

        let bytes = |options: DiskOptions, max_bytes| DiskOptions {
            max_bytes: Some(max_bytes),
            ..options
        };
        let too_large = |opened: Result<Disk, DiskError>| matches!(opened, Err(DiskError::TooLarge(geometry)) if geometry == GEOMETRY);

        // The disk's own version.
        let gets = base.gets();
        assert!(too_large(
            Disk::open(base.clone(), large, bytes(options(), 191_999)).await
        ));
        assert_eq!(base.gets() - gets, 1);

        // A layer: the disk's own version is small, but what it is made
        // from is not.
        let gets = base.gets();
        let layer = || layered(&base, large, None);
        assert!(too_large(
            Disk::open(own.clone(), root, bytes(layer(), 191_999)).await
        ));
        assert_eq!(base.gets() - gets, 1, "only the layer's root was read");

        // At the limit, both open.
        Disk::open(base.clone(), large, bytes(options(), 192_000))
            .await
            .unwrap();
        Disk::open(own.clone(), root, bytes(layer(), 192_000))
            .await
            .unwrap();
    }

    /// A run whose changes are not wanted: its chunks may be in the store,
    /// but no manifest names them.
    #[tokio::test]
    async fn an_abandoned_run_leaves_no_version() {
        let objects = Arc::new(MemoryObjects::new());
        let root = stored(&objects, &[(1, chunk(1, 10)), (2, chunk(2, 10))]).await;
        let before = objects.len();

        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        disk.get(1).await.unwrap().unwrap();
        disk.put(5, chunk(5, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let outcome = disk.abandon();
        assert_eq!((outcome.root, outcome.base), (None, Some(root)));
        // What it did is still told, and what it read first.
        assert_eq!((outcome.stats.puts, outcome.stats.flushes), (1, 1));
        assert_eq!(outcome.stats.live_chunks, 2);
        assert_eq!(outcome.hot, [1]);
        // The flushed chunk was stored; no manifest was.
        assert_eq!(objects.len(), before + 1);

        // A new disk that is abandoned is no disk at all.
        let mut disk = Disk::create(objects.clone(), GEOMETRY, options());
        disk.put(0, chunk(0, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let outcome = disk.abandon();
        assert_eq!((outcome.root, outcome.base), (None, None));
        assert_eq!(outcome.stats.live_chunks, 0);
    }

    #[tokio::test]
    async fn a_read_only_disk_refuses_writes_and_lands_nothing() {
        let objects = Arc::new(MemoryObjects::new());
        let root = stored(&objects, &[(1, chunk(1, 10))]).await;
        let puts = objects.puts();

        let mut disk = Disk::open(
            objects.clone(),
            root,
            DiskOptions {
                read_only: true,
                ..options()
            },
        )
        .await
        .unwrap();
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        assert_eq!(disk.put(1, chunk(2, 10)).await, Err(DeviceError::ReadOnly));
        assert_eq!(disk.put(1, Bytes::new()).await, Err(DeviceError::ReadOnly));
        assert_eq!(disk.discard(1, 1).await, Err(DeviceError::ReadOnly));
        disk.flush().await.unwrap();
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        assert_eq!(disk.finish().await.unwrap().root, None);
        assert_eq!(objects.puts(), puts);
    }

    #[tokio::test]
    async fn indexes_and_lengths_are_checked() {
        let objects = Arc::new(MemoryObjects::new());
        let mut disk = Disk::create(objects.clone(), GEOMETRY, options());
        assert_eq!(disk.get(3000).await, Err(DeviceError::OutOfRange));
        assert_eq!(disk.get(u32::MAX).await, Err(DeviceError::OutOfRange));
        assert_eq!(
            disk.put(3000, chunk(1, 1)).await,
            Err(DeviceError::OutOfRange)
        );
        assert_eq!(disk.put(0, chunk(1, 65)).await, Err(DeviceError::TooLarge));
        assert_eq!(disk.discard(2999, 2).await, Err(DeviceError::OutOfRange));
        assert_eq!(
            disk.discard(1, u32::MAX).await,
            Err(DeviceError::OutOfRange)
        );
        disk.discard(2999, 1).await.unwrap();
        disk.discard(0, 3000).await.unwrap();
        disk.put(0, chunk(1, 64)).await.unwrap();

        // Storing no bytes discards.
        disk.put(0, Bytes::new()).await.unwrap();
        assert_eq!(disk.get(0).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_full_stage_uploads_its_oldest_chunks_early() {
        let objects = Arc::new(MemoryObjects::new());
        let mut disk = Disk::create(
            objects.clone(),
            GEOMETRY,
            DiskOptions {
                stage_bytes: 160,
                ..options()
            },
        );
        disk.put(0, chunk(0, 64)).await.unwrap();
        disk.put(1, chunk(1, 64)).await.unwrap();
        // Rewritten while staged: the first version is never sent.
        disk.put(1, chunk(10, 64)).await.unwrap();
        assert_eq!(objects.puts(), 0);

        // The third chunk takes the stage over its limit: the oldest go.
        disk.put(2, chunk(2, 64)).await.unwrap();
        disk.uploads.wait().await.unwrap();
        assert_eq!(objects.puts(), 1);
        assert!(objects.contains(&hash(&chunk(0, 64))));
        // A chunk that left the stage still reads back.
        assert_eq!(disk.get(0).await.unwrap().unwrap(), chunk(0, 64));

        disk.flush().await.unwrap();
        let outcome = disk.finish().await.unwrap();
        assert_eq!(outcome.stats.stage_evictions, 1);
        assert!(!objects.contains(&hash(&chunk(1, 64))));
        assert!(objects.contains(&hash(&chunk(10, 64))));
        // Three chunks, one page, the root.
        assert_eq!(outcome.stats.object_puts, 5);
    }

    /// What the stage lets go of first is what was written longest ago: a
    /// chunk written again, or discarded and written anew, is as new as its
    /// last write.
    #[test]
    fn the_stage_lets_go_of_what_was_written_longest_ago() {
        let mut stage = Stage {
            limit: 160,
            ..Stage::default()
        };
        let indexes = |chunks: Vec<(u32, Bytes)>| -> Vec<u32> {
            chunks.into_iter().map(|(index, _)| index).collect()
        };
        stage.held.insert(1, chunk(1, 50));
        stage.held.insert(2, chunk(2, 50));
        stage.held.insert(3, chunk(3, 50));
        assert!(stage.overflow().is_empty());
        // Written again, the first chunk is the newest but one: the two
        // after it go, down to an eighth under the limit.
        stage.held.insert(1, chunk(11, 50));
        stage.held.insert(4, chunk(4, 50));
        assert_eq!(indexes(stage.overflow()), [2, 3]);
        assert_eq!(stage.held.bytes, 100);

        // Discarded and written anew, a chunk has one place, its last:
        // the one written before that goes first.
        stage.held.remove(1);
        stage.held.insert(1, chunk(111, 50));
        stage.held.insert(5, chunk(5, 50));
        assert!(stage.overflow().is_empty());
        stage.held.insert(6, chunk(6, 50));
        assert_eq!(indexes(stage.overflow()), [4, 1]);
        assert_eq!(stage.held.get(5), Some(&chunk(5, 50)));
        assert_eq!(
            (
                stage.held.bytes,
                stage.held.order.len(),
                stage.held.chunks.len()
            ),
            (100, 2, 2)
        );
        assert_eq!(indexes(stage.held.drain()), [5, 6]);
        assert_eq!((stage.held.bytes, stage.held.order.len()), (0, 0));
    }

    #[tokio::test]
    async fn bytes_the_store_already_has_are_not_sent_again() {
        let objects = Arc::new(MemoryObjects::new());
        let root = stored(&objects, &[(1, chunk(1, 10)), (2, chunk(2, 10))]).await;
        let puts = objects.puts();

        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        // Bytes the opened version names, at another index; and new bytes at
        // two indexes.
        disk.put(7, chunk(1, 10)).await.unwrap();
        disk.put(8, chunk(3, 10)).await.unwrap();
        disk.put(9, chunk(3, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let outcome = disk.finish().await.unwrap();
        assert_eq!(outcome.stats.object_puts_avoided, 2);
        // One chunk, one page, the root.
        assert_eq!(objects.puts() - puts, 3);

        let mut reopened = Disk::open(objects.clone(), outcome.root.unwrap(), options())
            .await
            .unwrap();
        assert_eq!(reopened.get(7).await.unwrap().unwrap(), chunk(1, 10));
        assert_eq!(reopened.get(9).await.unwrap().unwrap(), chunk(3, 10));
    }

    /// Options with `root`, kept in `objects`, as the one layer.
    fn layered(objects: &Arc<MemoryObjects>, root: Hash, cache: Option<Arc<Cache>>) -> DiskOptions {
        DiskOptions {
            layers: vec![Layer {
                objects: objects.clone(),
                root,
                cache,
            }],
            ..options()
        }
    }

    #[tokio::test]
    async fn a_version_can_be_made_from_one_in_another_store() {
        // A version that disks start as, kept in a store of its own.
        let base = Arc::new(MemoryObjects::new());
        let chunks = [(1, chunk(1, 10)), (2, chunk(2, 10)), (1030, chunk(3, 10))];
        let root = stored(&base, &chunks).await;
        let (objects, puts) = (base.len(), base.puts());

        // A disk opened from it, with a store of its own for what it
        // changes.
        let own = Arc::new(MemoryObjects::new());
        let mut disk = Disk::open(own.clone(), root, layered(&base, root, None))
            .await
            .unwrap();
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        disk.put(2, chunk(4, 10)).await.unwrap();
        // Bytes the layer has, at another index, aren't stored again.
        disk.put(5, chunk(3, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let outcome = disk.finish().await.unwrap();
        let fork = outcome.root.unwrap();
        assert_eq!(outcome.stats.object_puts_avoided, 1);
        // Nothing was read from the disk's store, or written to the
        // layer's. The disk's holds the chunk that changed, the page it is
        // on and the root; the page for index 1030 is still the layer's.
        assert_eq!(own.gets(), 0);
        assert_eq!((base.len(), base.puts()), (objects, puts));
        assert_eq!(own.len(), 3);
        assert!(own.contains(&fork) && own.contains(&hash(&chunk(4, 10))));

        // The new version reads from both stores.
        let mut reopened = Disk::open(own.clone(), fork, layered(&base, root, None))
            .await
            .unwrap();
        for (index, data) in [
            (1, chunk(1, 10)),
            (2, chunk(4, 10)),
            (5, chunk(3, 10)),
            (1030, chunk(3, 10)),
        ] {
            assert_eq!(reopened.get(index).await.unwrap().unwrap(), data);
        }
        // And only with the layer: what it has is nowhere else.
        assert!(matches!(
            Disk::open(own.clone(), fork, options()).await,
            Err(DiskError::Object(ObjectError::NotFound))
        ));
        // The layer's version is as it was.
        let mut unchanged = Disk::open(base.clone(), root, options()).await.unwrap();
        assert_eq!(unchanged.get(2).await.unwrap().unwrap(), chunk(2, 10));
    }

    #[tokio::test]
    async fn a_layer_made_from_another_comes_after_it() {
        // One version, a second made from it in another store, and a disk
        // made from the second.
        let first = Arc::new(MemoryObjects::new());
        let root_one = stored(&first, &[(1, chunk(1, 10))]).await;
        let second = Arc::new(MemoryObjects::new());
        let mut disk = Disk::open(second.clone(), root_one, layered(&first, root_one, None))
            .await
            .unwrap();
        disk.put(2, chunk(2, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let root_two = disk.finish().await.unwrap().root.unwrap();

        let layer = |objects: &Arc<MemoryObjects>, root| Layer {
            objects: objects.clone(),
            root,
            cache: None,
        };
        let own = Arc::new(MemoryObjects::new());
        let in_order = DiskOptions {
            layers: vec![layer(&first, root_one), layer(&second, root_two)],
            ..options()
        };
        let mut disk = Disk::open(own.clone(), root_two, in_order).await.unwrap();
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        assert_eq!(disk.get(2).await.unwrap().unwrap(), chunk(2, 10));
        assert_eq!(own.gets(), 0);

        // The other way round, the second layer's version names the first
        // one's chunk too, and it is looked for there.
        let reversed = DiskOptions {
            layers: vec![layer(&second, root_two), layer(&first, root_one)],
            ..options()
        };
        let mut disk = Disk::open(own.clone(), root_two, reversed).await.unwrap();
        assert_eq!(disk.get(1).await, Err(DeviceError::Failed));
    }

    #[tokio::test]
    async fn a_layer_has_a_cache_of_its_own() {
        let base = Arc::new(MemoryObjects::new());
        let root = stored(&base, &[(1, chunk(1, 10))]).await;
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path(), 1 << 20).unwrap();
        let shared = Arc::new(cache.scope(b"the layer"));
        let tenant = Arc::new(cache.scope(b"tenant-1"));
        let with_caches = || DiskOptions {
            cache: Some(tenant.clone()),
            readahead: 1,
            ..layered(&base, root, Some(shared.clone()))
        };

        let own = Arc::new(MemoryObjects::new());
        let mut disk = Disk::open(own.clone(), root, with_caches()).await.unwrap();
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        disk.put(2, chunk(2, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let fork = disk.finish().await.unwrap().root.unwrap();
        // What came from the layer is in the layer's cache, and what the run
        // stored is in the disk's.
        let (read, written) = (hash(&chunk(1, 10)), hash(&chunk(2, 10)));
        assert!(shared.contains(&read) && !tenant.contains(&read));
        assert!(tenant.contains(&written) && !shared.contains(&written));

        // The next run asks neither store for anything.
        let gets = (base.gets(), own.gets());
        let mut disk = Disk::open(own.clone(), fork, with_caches()).await.unwrap();
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        assert_eq!(disk.get(2).await.unwrap().unwrap(), chunk(2, 10));
        assert_eq!((base.gets(), own.gets()), gets);
    }

    #[tokio::test]
    async fn the_cache_answers_reads_and_is_not_trusted() {
        let objects = Arc::new(MemoryObjects::new());
        let root = stored(&objects, &[(1, chunk(1, 10))]).await;
        let dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(Cache::new(dir.path(), 1 << 20).unwrap());
        let with_cache = || DiskOptions {
            cache: Some(cache.clone()),
            readahead: 1,
            ..options()
        };

        // The first run fetches the manifest and the chunk, and keeps them.
        let mut disk = Disk::open(objects.clone(), root, with_cache())
            .await
            .unwrap();
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        let first = disk.finish().await.unwrap().stats;
        assert_eq!((first.object_gets, first.cache_hits), (3, 0));

        // The second asks the store for nothing, not even to get ready:
        // with signed URLs that would be a round trip for nothing.
        let (gets, prepares) = (objects.gets(), objects.prepares());
        let mut disk = Disk::open(objects.clone(), root, with_cache())
            .await
            .unwrap();
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        let second = disk.finish().await.unwrap().stats;
        assert_eq!((second.object_gets, second.cache_hits), (0, 3));
        assert_eq!((objects.gets(), objects.prepares()), (gets, prepares));

        // A cache file that was altered is not served: the store is asked.
        let path = dir.path().join(hex::encode(hash(&chunk(1, 10))));
        std::fs::write(&path, b"not the chunk").unwrap();
        let mut disk = Disk::open(objects.clone(), root, with_cache())
            .await
            .unwrap();
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        assert_eq!(disk.finish().await.unwrap().stats.object_gets, 1);
        assert_eq!(std::fs::read(&path).unwrap(), &chunk(1, 10)[..]);

        // What a run writes is in the cache once it is stored.
        let mut disk = Disk::open(objects.clone(), root, with_cache())
            .await
            .unwrap();
        disk.put(2, chunk(2, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let next = disk.finish().await.unwrap().root.unwrap();
        let gets = objects.gets();
        let mut disk = Disk::open(objects.clone(), next, with_cache())
            .await
            .unwrap();
        assert_eq!(disk.get(2).await.unwrap().unwrap(), chunk(2, 10));
        assert_eq!(objects.gets(), gets);
    }

    #[tokio::test]
    async fn a_miss_fetches_the_chunks_that_follow_too() {
        let objects = Arc::new(MemoryObjects::new());
        // Chunks at 10..40 with a hole at 20.
        let chunks: Vec<(u32, Bytes)> = (10..40)
            .filter(|i| *i != 20)
            .map(|i| (i, chunk(i, 10)))
            .collect();
        let root = stored(&objects, &chunks).await;

        let mut disk = Disk::open(
            objects.clone(),
            root,
            DiskOptions {
                readahead: 8,
                ..options()
            },
        )
        .await
        .unwrap();
        let (gets, prepares) = (objects.gets(), objects.prepares());

        // The window doubles with every miss: 2, 4, 8, 8.
        let mut rounds = Vec::new();
        for index in 10..40 {
            let before = objects.gets();
            let got = disk.get(index).await.unwrap();
            assert_eq!(got, (index != 20).then(|| chunk(index, 10)));
            if objects.gets() > before {
                rounds.push(objects.gets() - before);
            }
        }
        assert_eq!(rounds, [2, 4, 8, 8, 7]);
        assert_eq!(objects.gets() - gets, 29);
        // One announcement for each batch.
        assert_eq!(objects.prepares() - prepares, 5);

        // With reading ahead off, each chunk is its own request.
        let mut disk = Disk::open(
            objects.clone(),
            root,
            DiskOptions {
                readahead: 1,
                ..options()
            },
        )
        .await
        .unwrap();
        let gets = objects.gets();
        disk.get(10).await.unwrap();
        disk.get(11).await.unwrap();
        assert_eq!(objects.gets() - gets, 2);
    }

    #[tokio::test]
    async fn reading_ahead_fetches_nothing_twice_and_keeps_to_its_part_of_the_disk() {
        let objects = Arc::new(MemoryObjects::new());
        // Two parts of the disk, far apart.
        let chunks: Vec<(u32, Bytes)> = (0..40)
            .chain(2000..2040)
            .map(|i| (i, chunk(i, 10)))
            .collect();
        let root = stored(&objects, &chunks).await;
        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        let gets = objects.gets();

        // Read backwards, every miss finds what follows already read.
        for index in (0..40).rev() {
            disk.get(index).await.unwrap().unwrap();
        }
        assert_eq!(objects.gets() - gets, 40);

        // The window that grew there is not the one used here: the first
        // miss in another part of the disk brings one chunk along, not 31.
        let gets = objects.gets();
        disk.get(2000).await.unwrap().unwrap();
        assert_eq!(objects.gets() - gets, 2);
    }

    #[tokio::test]
    async fn chunks_fetched_ahead_are_dropped_when_written_over() {
        let objects = Arc::new(MemoryObjects::new());
        let root = stored(&objects, &[(1, chunk(1, 10)), (2, chunk(2, 10))]).await;
        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        // Fetches chunk 2 along with chunk 1.
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        disk.put(2, chunk(9, 10)).await.unwrap();
        disk.flush().await.unwrap();
        assert_eq!(disk.get(2).await.unwrap().unwrap(), chunk(9, 10));
        disk.discard(2, 1).await.unwrap();
        assert_eq!(disk.get(2).await.unwrap(), None);
    }

    #[tokio::test]
    async fn the_hot_list_is_fetched_as_the_disk_opens() {
        let objects = Arc::new(MemoryObjects::new());
        let chunks: Vec<(u32, Bytes)> = (0..200).map(|i| (i * 7, chunk(i, 10))).collect();
        let root = stored(&objects, &chunks).await;
        let no_readahead = || DiskOptions {
            readahead: 1,
            ..options()
        };

        // A run reads scattered chunks, one request after another.
        let mut disk = Disk::open(objects.clone(), root, no_readahead())
            .await
            .unwrap();
        let order: Vec<u32> = (0..200).rev().map(|i| i * 7).collect();
        for index in &order {
            disk.get(*index).await.unwrap().unwrap();
        }
        disk.get(order[0]).await.unwrap().unwrap();
        disk.get(5).await.unwrap();
        let outcome = disk.finish().await.unwrap();
        // The first 128 distinct indexes it read, in order.
        assert_eq!(outcome.hot, order[..128]);

        // The next run is handed the list: one batch as it opens, and then
        // nothing to fetch for those chunks.
        let (gets, prepares) = (objects.gets(), objects.prepares());
        let mut hot = outcome.hot.clone();
        // Indexes with no chunk, out of the disk or repeated are skipped.
        hot.extend([5, 3001, order[0]]);
        let mut disk = Disk::open(
            objects.clone(),
            root,
            DiskOptions {
                hot,
                ..no_readahead()
            },
        )
        .await
        .unwrap();
        // The manifest (its root and two pages), then the hot chunks.
        assert_eq!(objects.gets() - gets, 3 + 128);
        assert_eq!(objects.prepares() - prepares, 2);
        let gets = objects.gets();
        for index in &order[..128] {
            disk.get(*index).await.unwrap().unwrap();
        }
        assert_eq!(objects.gets(), gets);
    }

    /// A store whose objects count themselves while anything holds them.
    #[derive(Default)]
    struct Lending {
        inner: MemoryObjects,
        held: Arc<AtomicUsize>,
        most: AtomicUsize,
    }

    /// An object a [`Lending`] store handed out: one fewer is held once the
    /// last of it goes.
    struct Lent {
        data: Bytes,
        held: Arc<AtomicUsize>,
    }

    impl AsRef<[u8]> for Lent {
        fn as_ref(&self) -> &[u8] {
            &self.data
        }
    }

    impl Drop for Lent {
        fn drop(&mut self) {
            self.held.fetch_sub(1, Ordering::Relaxed);
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for Lending {
        async fn get(&self, hash: &Hash) -> Result<Bytes, ObjectError> {
            let data = self.inner.get(hash).await?;
            let held = self.held.fetch_add(1, Ordering::Relaxed) + 1;
            self.most.fetch_max(held, Ordering::Relaxed);
            Ok(Bytes::from_owner(Lent {
                data,
                held: self.held.clone(),
            }))
        }

        async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError> {
            self.inner.put(hash, data).await
        }
    }

    /// A disk opened with a long hot list holds little of it at once: each
    /// chunk goes to the cache, or to what is fetched ahead, as it arrives.
    #[tokio::test]
    async fn opening_a_disk_holds_little_of_its_hot_list_at_once() {
        const PARALLEL: usize = 4;
        /// `chunks` chunks of `len` bytes, all of them hot: windows on one
        /// buffer, so the test itself holds little.
        async fn hot_disk(chunks: u32, len: usize) -> (Arc<Lending>, Hash, Vec<u32>) {
            let geometry = Geometry {
                chunk_max: len as u32,
                chunk_count: chunks,
            };
            let buffer = chunk(7, len + chunks as usize);
            let objects = Arc::new(Lending::default());
            let mut disk = Disk::create(objects.clone(), geometry, options());
            for index in 0..chunks {
                let at = index as usize;
                disk.put(index, buffer.slice(at..at + len)).await.unwrap();
            }
            disk.flush().await.unwrap();
            let root = disk.finish().await.unwrap().root.unwrap();
            (objects, root, (0..chunks).collect())
        }
        async fn open(
            objects: &Arc<Lending>,
            root: Hash,
            hot: Vec<u32>,
            cache: Option<Arc<Cache>>,
        ) -> (Disk, usize) {
            objects.most.store(0, Ordering::Relaxed);
            let options = DiskOptions {
                hot,
                cache,
                parallel: PARALLEL,
                ..options()
            };
            let disk = Disk::open(objects.clone(), root, options).await.unwrap();
            (disk, objects.most.load(Ordering::Relaxed))
        }

        // With a cache, a chunk is let go of once it is there.
        let (objects, root, hot) = hot_disk(512, 64).await;
        let dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(Cache::new(dir.path(), 1 << 20).unwrap());
        let (disk, most) = open(&objects, root, hot, Some(cache)).await;
        assert!(most <= PARALLEL, "{most} chunks held at once");
        assert_eq!(objects.held.load(Ordering::Relaxed), 0);
        drop(disk);

        // Without one, it waits for the sandbox with those fetched ahead,
        // which hold 64 MiB: half of these.
        let (objects, root, hot) = hot_disk(64, 2 << 20).await;
        let (disk, most) = open(&objects, root, hot, None).await;
        let ahead = AHEAD_BYTES / (2 << 20);
        assert!(most <= ahead + PARALLEL, "{most} chunks held at once");
        assert_eq!(objects.held.load(Ordering::Relaxed), ahead);
        drop(disk);
        assert_eq!(objects.held.load(Ordering::Relaxed), 0);
    }

    /// A store that can be told to fail puts or to hand out wrong bytes.
    #[derive(Default)]
    struct Faulty {
        inner: MemoryObjects,
        fail_puts: AtomicBool,
        fail_one_put: AtomicBool,
        fail_gets: AtomicBool,
        lie: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ObjectStore for Faulty {
        async fn get(&self, hash: &Hash) -> Result<Bytes, ObjectError> {
            if self.fail_gets.load(Ordering::Relaxed) {
                return Err(ObjectError::Failed("GET: HTTP 503".to_string()));
            }
            if self.lie.load(Ordering::Relaxed) {
                return Ok(Bytes::from_static(b"other bytes"));
            }
            self.inner.get(hash).await
        }

        async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError> {
            if self.fail_puts.load(Ordering::Relaxed)
                || self.fail_one_put.swap(false, Ordering::Relaxed)
            {
                return Err(ObjectError::Failed("PUT: HTTP 500".to_string()));
            }
            self.inner.put(hash, data).await
        }
    }

    #[tokio::test]
    async fn a_failed_upload_fails_the_run_for_good() {
        let objects = Arc::new(Faulty::default());
        let mut disk = Disk::create(objects.clone(), GEOMETRY, options());
        disk.put(1, chunk(1, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let landed = objects.inner.len();

        // One put fails, and only one.
        objects.fail_one_put.store(true, Ordering::Relaxed);
        disk.put(2, chunk(2, 10)).await.unwrap();
        assert_eq!(disk.flush().await, Err(DeviceError::Failed));
        // The store works again, and the run stays failed: a second flush
        // must not land a manifest that names the chunk that was lost.
        assert_eq!(disk.flush().await, Err(DeviceError::Failed));
        assert_eq!(disk.put(3, chunk(3, 10)).await, Err(DeviceError::Failed));
        assert_eq!(disk.flush().await, Err(DeviceError::Failed));
        // What the run wrote before still reads back.
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));

        let result = disk.finish().await;
        assert!(
            matches!(&result, Err(DiskError::UploadFailed(message)) if message.contains("HTTP 500")),
            "{result:?}"
        );
        // No manifest was written: only the first flush's chunk is there.
        assert_eq!(objects.inner.len(), landed);
        assert!(!objects.inner.contains(&hash(&chunk(2, 10))));

        // A run given up on says what went wrong with the store, which the
        // sandbox was never told.
        objects.fail_one_put.store(true, Ordering::Relaxed);
        let mut disk = Disk::create(objects.clone(), GEOMETRY, options());
        disk.put(4, chunk(4, 10)).await.unwrap();
        assert_eq!(disk.flush().await, Err(DeviceError::Failed));
        let failure = disk.abandon().failure.unwrap();
        assert!(failure.contains("HTTP 500"), "{failure}");
    }

    #[tokio::test]
    async fn a_failed_manifest_write_is_an_error_not_a_version() {
        let objects = Arc::new(Faulty::default());
        let mut disk = Disk::create(objects.clone(), GEOMETRY, options());
        disk.put(1, chunk(1, 10)).await.unwrap();
        disk.flush().await.unwrap();
        objects.fail_puts.store(true, Ordering::Relaxed);
        assert!(matches!(
            disk.finish().await,
            Err(DiskError::Object(ObjectError::Failed(_)))
        ));
    }

    #[tokio::test]
    async fn wrong_bytes_from_the_store_are_never_served() {
        let objects = Arc::new(Faulty::default());
        let mut disk = Disk::create(objects.clone(), GEOMETRY, options());
        disk.put(1, chunk(1, 10)).await.unwrap();
        disk.put(2, chunk(2, 10)).await.unwrap();
        disk.flush().await.unwrap();
        let root = disk.finish().await.unwrap().root.unwrap();

        let mut disk = Disk::open(objects.clone(), root, options()).await.unwrap();
        objects.lie.store(true, Ordering::Relaxed);
        assert_eq!(disk.get(1).await, Err(DeviceError::Failed));
        objects.lie.store(false, Ordering::Relaxed);
        objects.fail_gets.store(true, Ordering::Relaxed);
        assert_eq!(disk.get(1).await, Err(DeviceError::Failed));
        // The store recovers and so does the read.
        objects.fail_gets.store(false, Ordering::Relaxed);
        assert_eq!(disk.get(1).await.unwrap().unwrap(), chunk(1, 10));
        let outcome = disk.finish().await.unwrap();
        assert_eq!(outcome.stats.failed_gets, 4);
        // The first failure is kept, in words.
        assert_eq!(
            outcome.failure.as_deref(),
            Some("an object does not match its hash")
        );

        // A manifest that doesn't match its hash doesn't open.
        objects.lie.store(true, Ordering::Relaxed);
        assert!(matches!(
            Disk::open(objects.clone(), root, options()).await,
            Err(DiskError::Mismatch)
        ));
    }

    /// The same calls with the same lengths, whatever the bytes hold, make
    /// the host do the same things.
    #[tokio::test]
    async fn the_host_does_the_same_whatever_the_payload_holds() {
        async fn run(seed: u32) -> (Trace, Vec<Hash>) {
            let objects = Arc::new(MemoryObjects::new());
            let dir = tempfile::tempdir().unwrap();
            let traced = || DiskOptions {
                trace: true,
                stage_bytes: 300,
                readahead: 4,
                cache: Some(Arc::new(Cache::new(dir.path(), 1 << 20).unwrap())),
                ..options()
            };
            let mut disk = Disk::create(objects.clone(), GEOMETRY, traced());
            for index in 0..40u32 {
                let len = 1 + (index as usize * 13) % 64;
                disk.put(index * 3, chunk(seed ^ index, len)).await.unwrap();
            }
            disk.get(3).await.unwrap();
            disk.discard(6, 4).await.unwrap();
            disk.put(9, chunk(seed ^ 1000, 64)).await.unwrap();
            disk.flush().await.unwrap();
            disk.get(0).await.unwrap();
            disk.get(1).await.unwrap();
            let first = disk.finish().await.unwrap();
            let mut trace = first.trace.unwrap();

            // A second run on a worker that has none of it.
            let fresh = tempfile::tempdir().unwrap();
            let mut disk = Disk::open(
                objects.clone(),
                first.root.unwrap(),
                DiskOptions {
                    cache: Some(Arc::new(Cache::new(fresh.path(), 1 << 20).unwrap())),
                    hot: first.hot,
                    ..traced()
                },
            )
            .await
            .unwrap();
            for index in (0..120u32).rev() {
                disk.get(index).await.unwrap();
            }
            disk.put(2, chunk(seed ^ 2000, 7)).await.unwrap();
            disk.put(2, Bytes::new()).await.unwrap();
            disk.put(4, chunk(seed ^ 3000, 9)).await.unwrap();
            disk.flush().await.unwrap();
            let second = disk.finish().await.unwrap().trace.unwrap();
            trace.calls.extend(second.calls);
            trace.requests.extend(second.requests);
            (trace, objects.hashes())
        }

        let (a, objects_a) = run(1).await;
        let (b, objects_b) = run(2).await;
        assert!(a.calls.len() > 150 && a.requests.len() > 80, "{a:?}");
        assert_eq!(a, b);
        // And not because the two runs stored the same things.
        assert!(objects_a.iter().all(|h| !objects_b.contains(h)));
    }
}
