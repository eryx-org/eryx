//! The disk, inside the plugin: numbered chunks kept as objects the host
//! stores under the SHA-256 of their bytes, and the manifest that says which
//! object holds each chunk.
//!
//! This is what eryx-disk's `Disk` does on the host, moved in here, so the
//! host is left storing and fetching objects by key. The manifest is
//! eryx-disk's format byte for byte (its crate documentation, "Manifest
//! format"), so one garbage collector reads both:
//!
//! - The root object: `EDM1`, the most bytes a chunk may hold (u32 LE), the
//!   chunks in the disk (u32 LE), four zero bytes, then the key of each page
//!   in order, all zero for a page with no chunks.
//! - A page: the key of each of its 1,024 chunks in order, all zero for an
//!   index with no chunk. The last page holds only the indexes the disk has.

use std::collections::{BTreeMap, HashMap, HashSet};

use eryx_diskfs::{ChunkError, Chunks, Geometry};
use serde::Serialize;

/// An object's key: the SHA-256 of its bytes, which the host computes.
pub type Key = [u8; 32];

/// The objects a disk is kept in: the host's store. The plugin implements it
/// over its `objects` imports, tests in memory.
pub trait Objects {
    /// Store each object. Returns their keys, in order.
    ///
    /// # Errors
    ///
    /// Why the store refused or failed.
    fn put_many(&mut self, data: &[Vec<u8>]) -> Result<Vec<Key>, String>;

    /// The objects with these keys, in order.
    ///
    /// # Errors
    ///
    /// Why the store failed, or that it lacks one.
    fn get_many(&mut self, keys: &[Key]) -> Result<Vec<Vec<u8>>, String>;

    /// These objects will be asked for soon. A hint the store may ignore.
    fn prefetch(&mut self, keys: &[Key]);
}

const MAGIC: &[u8; 4] = b"EDM1";
const HEADER: usize = 16;
/// Chunk indexes one manifest page covers.
pub const PAGE: usize = 1024;
/// No chunk at an index, or no page: all zero.
const HOLE: Key = [0; 32];
/// Chunk indexes a run remembers as read first.
pub const HOT: usize = 4096;
/// Bytes of chunks fetched ahead of being asked for that are kept.
const AHEAD_BYTES: usize = 64 << 20;
/// Most chunks fetched on one miss.
const WINDOW_MAX: usize = 64;
/// Chunks fetched on a miss that doesn't carry on from the last one.
const WINDOW_MIN: usize = 4;
/// How far past a miss to look for chunks to fetch with it, in windows.
const SCAN: usize = 8;

/// How to open or create a disk.
#[derive(Debug, Clone)]
pub struct Options {
    /// Refuse writes. [`Disk::finish`] then returns no root.
    pub read_only: bool,
    /// Bytes of written chunks held in memory before the ones written
    /// longest ago are uploaded. A chunk written again while held costs no
    /// upload. Default 64 MiB.
    pub stage_bytes: usize,
    /// The largest disk to open or create. Its chunk map is held in memory,
    /// 32 bytes a chunk, so this bounds what a root can make the plugin
    /// allocate. Default 1,048,576 chunks of up to 4 MiB and a byte.
    pub max: Geometry,
    /// Chunk indexes to fetch as the disk opens: a previous run's
    /// [`Outcome::hot`].
    pub hot: Vec<u32>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            read_only: false,
            stage_bytes: 64 << 20,
            max: Geometry {
                chunk_max: (4 << 20) + 1,
                chunk_count: 1 << 20,
            },
            hot: Vec::new(),
        }
    }
}

/// What a run did to its disk, in counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Stats {
    /// Chunks the filesystem asked for.
    pub gets: u64,
    /// Chunks the filesystem wrote.
    pub puts: u64,
    /// Bytes in those writes.
    pub put_bytes: u64,
    /// Objects fetched from the host: chunks and the manifest's.
    pub fetched: u64,
    /// Bytes in those objects.
    pub fetched_bytes: u64,
    /// Objects sent to the host.
    pub stored: u64,
    /// Bytes in those objects.
    pub stored_bytes: u64,
    /// Calls to the host's `get-many` and `put-many`.
    pub rounds: u64,
}

/// What a run left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The root of the version the run made: `None` if nothing changed or
    /// the disk was read-only.
    pub root: Option<Key>,
    /// The root the run opened; `None` for a new disk.
    pub base: Option<Key>,
    /// The first chunk indexes the run read, in order: pass them as
    /// [`Options::hot`] next time.
    pub hot: Vec<u32>,
    /// What the run did.
    pub stats: Stats,
}

/// One page of the chunk map.
enum Page {
    /// No chunks, and no object.
    Empty,
    /// Stored under this key and not fetched yet.
    Stored(Key),
    /// In memory: each index's key, [`HOLE`] for none. `stored` is the key
    /// it was fetched under, until it changes.
    Loaded {
        keys: Box<[Key]>,
        stored: Option<Key>,
    },
}

/// Chunks held in memory by index, and the order they were put there in. An
/// index put again is as new as its last put: it has one place in the order.
#[derive(Default)]
struct Held {
    /// Each chunk, and when it was put.
    chunks: HashMap<u32, (Vec<u8>, u64)>,
    /// The indexes by when they were put, oldest first.
    order: BTreeMap<u64, u32>,
    clock: u64,
    bytes: usize,
}

impl Held {
    fn get(&self, index: u32) -> Option<&Vec<u8>> {
        self.chunks.get(&index).map(|(data, _)| data)
    }

    fn contains(&self, index: u32) -> bool {
        self.chunks.contains_key(&index)
    }

    fn insert(&mut self, index: u32, data: Vec<u8>) {
        self.remove(index);
        self.clock += 1;
        self.bytes += data.len();
        self.order.insert(self.clock, index);
        self.chunks.insert(index, (data, self.clock));
    }

    fn remove(&mut self, index: u32) -> Option<Vec<u8>> {
        let (data, put) = self.chunks.remove(&index)?;
        self.order.remove(&put);
        self.bytes -= data.len();
        Some(data)
    }

    /// Take away the chunk that was put longest ago.
    fn pop_oldest(&mut self) -> Option<(u32, Vec<u8>)> {
        let (_, index) = self.order.pop_first()?;
        let (data, _) = self.chunks.remove(&index)?;
        self.bytes -= data.len();
        Some((index, data))
    }

    /// Take away every chunk, in index order.
    fn drain(&mut self) -> Vec<(u32, Vec<u8>)> {
        self.order.clear();
        self.bytes = 0;
        let mut out: Vec<(u32, Vec<u8>)> = self
            .chunks
            .drain()
            .map(|(index, (data, _))| (index, data))
            .collect();
        out.sort_unstable_by_key(|(index, _)| *index);
        out
    }
}

/// A disk: the version a run opened, plus what it wrote.
///
/// Written chunks are held in memory and uploaded when too many are, or at
/// a flush; [`finish`](Self::finish) stores the manifest of the result. A
/// disk that is dropped instead leaves no version: what it uploaded is named
/// by nothing.
pub struct Disk<O> {
    objects: O,
    geometry: Geometry,
    read_only: bool,
    base: Option<Key>,
    pages: Vec<Page>,
    stage: Held,
    stage_bytes: usize,
    ahead: Held,
    /// Chunks that fit in [`AHEAD_BYTES`] at the most a chunk may hold: what
    /// one fetch may bring.
    fit: usize,
    window: usize,
    /// Where the last miss stopped looking: a miss here carries on from it.
    next: Option<u32>,
    /// The indexes read, a bit each.
    read: Vec<u64>,
    hot: Vec<u32>,
    /// The first upload that failed. Never cleared: a run that lost a chunk
    /// has no version to leave.
    failed: Option<String>,
    stats: Stats,
}

impl<O: Objects> Disk<O> {
    /// A new, empty disk. Nothing is fetched or stored until it is used.
    ///
    /// # Errors
    ///
    /// If `geometry` is larger than `options.max`, or a chunk may hold no
    /// bytes.
    pub fn create(objects: O, geometry: Geometry, options: Options) -> Result<Self, String> {
        within(geometry, options.max)?;
        let pages = (geometry.chunk_count as usize).div_ceil(PAGE);
        let pages = std::iter::repeat_with(|| Page::Empty).take(pages).collect();
        Ok(Self::new(objects, geometry, None, pages, &options))
    }

    /// The version whose root is `root`. Fetches the root, then the chunks
    /// of `options.hot`; pages are fetched as they are first needed.
    ///
    /// # Errors
    ///
    /// If the root can't be fetched, is not a manifest's, or is for a disk
    /// larger than `options.max`.
    pub fn open(mut objects: O, root: Key, options: Options) -> Result<Self, String> {
        let data = objects
            .get_many(&[root])?
            .into_iter()
            .next()
            .ok_or("the store returned no root")?;
        let (geometry, pages) = parse_root(&data, options.max)?;
        let mut disk = Self::new(objects, geometry, Some(root), pages, &options);
        disk.stats.rounds += 1;
        disk.stats.fetched += 1;
        disk.stats.fetched_bytes += data.len() as u64;
        disk.warm(&options.hot);
        Ok(disk)
    }

    fn new(
        objects: O,
        geometry: Geometry,
        base: Option<Key>,
        pages: Vec<Page>,
        options: &Options,
    ) -> Self {
        Self {
            objects,
            geometry,
            read_only: options.read_only,
            base,
            pages,
            stage: Held::default(),
            stage_bytes: options.stage_bytes,
            ahead: Held::default(),
            fit: (AHEAD_BYTES / geometry.chunk_max as usize).max(1),
            window: WINDOW_MIN,
            next: None,
            read: vec![0; (geometry.chunk_count as usize).div_ceil(64)],
            hot: Vec::new(),
            failed: None,
            stats: Stats::default(),
        }
    }

    /// Upload what is held, and store the manifest if anything changed
    /// since the disk was opened, or it is new.
    ///
    /// This lands the state as it is now, not as of the last flush: the
    /// plugin calls it once the filesystem has unmounted, which flushes last.
    ///
    /// # Errors
    ///
    /// If any chunk the run wrote could not be stored: then no manifest is.
    /// Or the store's error storing the manifest.
    pub fn finish(mut self) -> Result<Outcome, String> {
        if let Err(e) = self.flush() {
            let why = self.failed.take().unwrap_or_else(|| format!("{e:?}"));
            return Err(format!("a chunk could not be stored: {why}"));
        }
        let changed = self.base.is_none()
            || self
                .pages
                .iter()
                .any(|page| matches!(page, Page::Loaded { stored: None, .. }));
        let mut root = None;
        if !self.read_only && changed {
            let stored = self.store_manifest()?;
            // Changes that undid themselves leave the version that was opened.
            root = (Some(stored) != self.base).then_some(stored);
        }
        Ok(Outcome {
            root,
            base: self.base,
            hot: self.hot,
            stats: self.stats,
        })
    }

    /// Store the pages that changed, then the root, and return its key. The
    /// root goes last: nothing names a version before all of it is stored.
    fn store_manifest(&mut self) -> Result<Key, String> {
        let mut keys = Vec::with_capacity(self.pages.len());
        let mut changed = Vec::new();
        for (i, page) in self.pages.iter().enumerate() {
            keys.push(match page {
                Page::Empty => HOLE,
                Page::Stored(key)
                | Page::Loaded {
                    stored: Some(key), ..
                } => *key,
                Page::Loaded {
                    keys: chunks,
                    stored: None,
                } => {
                    if chunks.iter().any(|key| *key != HOLE) {
                        changed.push((i, chunks.concat()));
                    }
                    HOLE
                }
            });
        }
        let (at, data): (Vec<usize>, Vec<Vec<u8>>) = changed.into_iter().unzip();
        for (i, key) in at.into_iter().zip(self.store(&data)?) {
            keys[i] = key;
        }
        let root = encode_root(self.geometry, &keys);
        self.store(&[root])?
            .pop()
            .ok_or_else(|| "the store returned no key".to_string())
    }

    /// Fetch the chunks a previous run read first, in one round once their
    /// pages are here. A guess: a failure here fails nothing.
    fn warm(&mut self, hot: &[u32]) {
        let count = self.geometry.chunk_count;
        let mut seen = HashSet::new();
        let hot: Vec<u32> = hot
            .iter()
            .copied()
            .filter(|index| *index < count && seen.insert(*index))
            .take(HOT)
            .collect();
        let pages: Vec<usize> = hot.iter().map(|index| *index as usize / PAGE).collect();
        if self.load(&pages).is_err() {
            return;
        }
        // ponytail: no more than fit in the read-ahead buffer at the most a
        // chunk may hold, since sizes aren't known before fetching. Record
        // sizes in the hot list if warming needs to reach further.
        let wanted: Vec<(u32, Key)> = hot
            .iter()
            .filter_map(|index| Some((*index, self.loaded_key(*index)??)))
            .take(self.fit)
            .collect();
        let keys: Vec<Key> = wanted.iter().map(|(_, key)| *key).collect();
        if let Ok(got) = self.fetch(&keys) {
            for ((index, _), data) in wanted.iter().zip(got) {
                self.keep_ahead(*index, data);
            }
        }
    }

    /// Fetch objects in one round.
    fn fetch(&mut self, keys: &[Key]) -> Result<Vec<Vec<u8>>, String> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        self.stats.rounds += 1;
        let got = self.objects.get_many(keys)?;
        if got.len() != keys.len() {
            return Err(format!(
                "the store returned {} objects for {} keys",
                got.len(),
                keys.len()
            ));
        }
        self.stats.fetched += got.len() as u64;
        self.stats.fetched_bytes += got.iter().map(|data| data.len() as u64).sum::<u64>();
        Ok(got)
    }

    /// Store objects in one round.
    fn store(&mut self, data: &[Vec<u8>]) -> Result<Vec<Key>, String> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        self.stats.rounds += 1;
        let keys = self.objects.put_many(data)?;
        if keys.len() != data.len() {
            return Err(format!(
                "the store returned {} keys for {} objects",
                keys.len(),
                data.len()
            ));
        }
        self.stats.stored += data.len() as u64;
        self.stats.stored_bytes += data.iter().map(|d| d.len() as u64).sum::<u64>();
        Ok(keys)
    }

    /// Fetch whichever of these pages aren't in memory, in one round.
    fn load(&mut self, pages: &[usize]) -> Result<(), String> {
        let mut wanted: Vec<(usize, Key)> = pages
            .iter()
            .filter_map(|i| match self.pages.get(*i) {
                Some(Page::Stored(key)) => Some((*i, *key)),
                _ => None,
            })
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        let keys: Vec<Key> = wanted.iter().map(|(_, key)| *key).collect();
        let got = self.fetch(&keys)?;
        for ((i, key), data) in wanted.into_iter().zip(got) {
            let (keys, rest) = data.as_chunks::<32>();
            if keys.len() != self.page_len(i) || !rest.is_empty() {
                return Err("not a disk manifest page".to_string());
            }
            self.pages[i] = Page::Loaded {
                keys: keys.into(),
                stored: Some(key),
            };
        }
        Ok(())
    }

    /// How many indexes page `i` covers: 1,024, or what is left for the last.
    fn page_len(&self, i: usize) -> usize {
        (self.geometry.chunk_count as usize - i * PAGE).min(PAGE)
    }

    /// The key of the chunk at `index` if its page is in memory: `Some(None)`
    /// for a hole, `None` for a page not fetched yet.
    fn loaded_key(&self, index: u32) -> Option<Option<Key>> {
        let index = index as usize;
        match &self.pages[index / PAGE] {
            Page::Empty => Some(None),
            Page::Stored(_) => None,
            Page::Loaded { keys, .. } => Some(Some(keys[index % PAGE]).filter(|k| *k != HOLE)),
        }
    }

    /// The key of the chunk at `index`, fetching its page if need be.
    fn key(&mut self, index: u32) -> Result<Option<Key>, ChunkError> {
        self.load(&[index as usize / PAGE])
            .map_err(|_| ChunkError::Failed)?;
        Ok(self.loaded_key(index).flatten())
    }

    /// Set or clear the chunk at `index`, fetching its page if need be.
    fn set(&mut self, index: u32, key: Option<Key>) -> Result<(), String> {
        let (i, at) = (index as usize / PAGE, index as usize % PAGE);
        self.load(&[i])?;
        let new = key.unwrap_or(HOLE);
        let len = self.page_len(i);
        let page = &mut self.pages[i];
        if matches!(page, Page::Empty) {
            if new == HOLE {
                return Ok(());
            }
            *page = Page::Loaded {
                keys: vec![HOLE; len].into(),
                stored: None,
            };
        }
        if let Page::Loaded { keys, stored } = page
            && keys[at] != new
        {
            keys[at] = new;
            *stored = None;
        }
        Ok(())
    }

    /// Upload chunks in one round and point their indexes at them. A failure
    /// is kept: the chunks are gone from memory, so no version may follow.
    fn upload(&mut self, chunks: Vec<(u32, Vec<u8>)>) -> Result<(), ChunkError> {
        if self.failed.is_some() {
            return Err(ChunkError::Failed);
        }
        self.try_upload(chunks).map_err(|e| {
            self.failed = Some(e);
            ChunkError::Failed
        })
    }

    fn try_upload(&mut self, chunks: Vec<(u32, Vec<u8>)>) -> Result<(), String> {
        let pages: Vec<usize> = chunks.iter().map(|(i, _)| *i as usize / PAGE).collect();
        self.load(&pages)?;
        let (indexes, data): (Vec<u32>, Vec<Vec<u8>>) = chunks.into_iter().unzip();
        let keys = self.store(&data)?;
        for (index, key) in indexes.into_iter().zip(keys) {
            self.set(index, Some(key))?;
        }
        Ok(())
    }

    /// Keep a chunk fetched ahead, dropping the ones fetched longest ago.
    fn keep_ahead(&mut self, index: u32, data: Vec<u8>) {
        self.ahead.insert(index, data);
        while self.ahead.bytes > AHEAD_BYTES && self.ahead.pop_oldest().is_some() {}
    }

    /// Up to `want` chunks after `from` worth fetching: stored, not read
    /// yet, not at hand. Returns them and where it stopped looking. It stops
    /// at a page not fetched yet: a guess isn't worth a round.
    fn ahead_of(&self, from: u32, want: usize) -> (Vec<(u32, Key)>, u32) {
        let mut out = Vec::new();
        let end = (from as usize)
            .saturating_add(want.saturating_mul(SCAN))
            .min(self.geometry.chunk_count as usize) as u32;
        let mut at = from;
        while out.len() < want && at < end {
            let Some(key) = self.loaded_key(at) else {
                break;
            };
            if let Some(key) = key
                && !self.was_read(at)
                && !self.stage.contains(at)
                && !self.ahead.contains(at)
            {
                out.push((at, key));
            }
            at += 1;
        }
        (out, at)
    }

    /// Fetch the chunk at `index`, which is stored under `key`, with the
    /// ones after it. Misses that carry on from the last widen the window.
    fn miss(&mut self, index: u32, key: Key) -> Result<Vec<u8>, ChunkError> {
        let cap = self.fit.min(WINDOW_MAX);
        self.window = if self.next == Some(index) {
            (self.window * 2).min(cap)
        } else {
            WINDOW_MIN.min(cap)
        };
        let (more, end) = self.ahead_of(index + 1, self.window - 1);
        let mut batch = vec![(index, key)];
        batch.extend(more);
        let keys: Vec<Key> = batch.iter().map(|(_, key)| *key).collect();
        let mut got = self
            .fetch(&keys)
            .map_err(|_| ChunkError::Failed)?
            .into_iter();
        let first = got.next().ok_or(ChunkError::Failed)?;
        for ((index, _), data) in batch[1..].iter().zip(got) {
            self.keep_ahead(*index, data);
        }
        self.next = Some(end);
        // The window after this one, for the host to start on.
        let (soon, _) = self.ahead_of(end, (self.window * 2).min(cap));
        if !soon.is_empty() {
            let keys: Vec<Key> = soon.iter().map(|(_, key)| *key).collect();
            self.objects.prefetch(&keys);
        }
        Ok(first)
    }

    fn was_read(&self, index: u32) -> bool {
        self.read[index as usize / 64] & (1 << (index % 64)) != 0
    }

    /// Note a read, and remember it if it is among the first.
    fn note_read(&mut self, index: u32) {
        if !self.was_read(index) {
            self.read[index as usize / 64] |= 1 << (index % 64);
            if self.hot.len() < HOT {
                self.hot.push(index);
            }
        }
    }

    /// The end of `first..first + count`, if it is in the disk.
    fn range(&self, first: u32, count: u32) -> Result<u32, ChunkError> {
        match first.checked_add(count) {
            Some(end) if end <= self.geometry.chunk_count => Ok(end),
            _ => Err(ChunkError::OutOfRange),
        }
    }
}

impl<O: Objects> Chunks for Disk<O> {
    fn geometry(&self) -> Geometry {
        self.geometry
    }

    fn get(&mut self, index: u32) -> Result<Option<Vec<u8>>, ChunkError> {
        self.range(index, 1)?;
        // What was lost would be read from the version before it.
        if self.failed.is_some() {
            return Err(ChunkError::Failed);
        }
        self.stats.gets += 1;
        self.note_read(index);
        if let Some(data) = self.stage.get(index) {
            return Ok(Some(data.clone()));
        }
        if let Some(data) = self.ahead.remove(index) {
            return Ok(Some(data));
        }
        match self.key(index)? {
            Some(key) => self.miss(index, key).map(Some),
            None => Ok(None),
        }
    }

    fn put(&mut self, index: u32, data: &[u8]) -> Result<(), ChunkError> {
        if self.read_only {
            return Err(ChunkError::ReadOnly);
        }
        self.range(index, 1)?;
        if data.len() > self.geometry.chunk_max as usize {
            return Err(ChunkError::TooLarge);
        }
        if data.is_empty() {
            return self.discard(index, 1);
        }
        if self.failed.is_some() {
            return Err(ChunkError::Failed);
        }
        self.stats.puts += 1;
        self.stats.put_bytes += data.len() as u64;
        self.ahead.remove(index);
        self.stage.insert(index, data.to_vec());
        if self.stage.bytes > self.stage_bytes {
            // Down to seven eighths, so they go as one batch rather than one
            // chunk a put.
            let target = self.stage_bytes - self.stage_bytes / 8;
            let mut out = Vec::new();
            while self.stage.bytes > target {
                let Some(oldest) = self.stage.pop_oldest() else {
                    break;
                };
                out.push(oldest);
            }
            self.upload(out)?;
        }
        Ok(())
    }

    fn discard(&mut self, first: u32, count: u32) -> Result<(), ChunkError> {
        if self.read_only {
            return Err(ChunkError::ReadOnly);
        }
        let end = self.range(first, count)?;
        if count == 0 {
            return Ok(());
        }
        let pages: Vec<usize> = (first as usize / PAGE..=(end as usize - 1) / PAGE).collect();
        self.load(&pages).map_err(|_| ChunkError::Failed)?;
        for index in first..end {
            self.stage.remove(index);
            self.ahead.remove(index);
            self.set(index, None).map_err(|_| ChunkError::Failed)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ChunkError> {
        if self.read_only {
            return Ok(());
        }
        let staged = self.stage.drain();
        self.upload(staged)
    }
}

/// Refuse a geometry larger than `max`, or one whose chunks hold nothing.
fn within(geometry: Geometry, max: Geometry) -> Result<(), String> {
    if geometry.chunk_max == 0 {
        return Err("a disk's chunks must hold at least a byte".to_string());
    }
    if geometry.chunk_max > max.chunk_max || geometry.chunk_count > max.chunk_count {
        return Err(format!(
            "the disk is larger than allowed: {} chunks of up to {} bytes",
            geometry.chunk_count, geometry.chunk_max
        ));
    }
    Ok(())
}

/// The geometry and pages a root object names. Its length is checked
/// against its chunk count before anything is sized by the count, so a
/// wrong count costs no more than the root's own length.
fn parse_root(data: &[u8], max: Geometry) -> Result<(Geometry, Vec<Page>), String> {
    let bad = || "not a disk manifest".to_string();
    if data.len() < HEADER || &data[..4] != MAGIC || data[12..16] != [0; 4] {
        return Err(bad());
    }
    let word = |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
    let geometry = Geometry {
        chunk_max: word(4),
        chunk_count: word(8),
    };
    if geometry.chunk_max == 0 {
        return Err(bad());
    }
    within(geometry, max)?;
    let (keys, rest) = data[HEADER..].as_chunks::<32>();
    if keys.len() != (geometry.chunk_count as usize).div_ceil(PAGE) || !rest.is_empty() {
        return Err(bad());
    }
    let pages = keys
        .iter()
        .map(|key| match *key {
            HOLE => Page::Empty,
            key => Page::Stored(key),
        })
        .collect();
    Ok((geometry, pages))
}

/// The root object for these page keys.
fn encode_root(geometry: Geometry, pages: &[Key]) -> Vec<u8> {
    let mut root = Vec::with_capacity(HEADER + 32 * pages.len());
    root.extend_from_slice(MAGIC);
    root.extend_from_slice(&geometry.chunk_max.to_le_bytes());
    root.extend_from_slice(&geometry.chunk_count.to_le_bytes());
    root.extend_from_slice(&[0; 4]);
    for key in pages {
        root.extend_from_slice(key);
    }
    root
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use sha2::{Digest, Sha256};

    use super::*;

    const GEOMETRY: Geometry = Geometry {
        chunk_max: 64,
        chunk_count: 3 * PAGE as u32 + 5,
    };

    fn sha(data: &[u8]) -> Key {
        Sha256::digest(data).into()
    }

    /// An object store in memory, recording each call by how many objects
    /// it carried: `get 3`, `put 2`, `prefetch 4`.
    #[derive(Default)]
    struct Store {
        objects: HashMap<Key, Vec<u8>>,
        calls: Vec<String>,
        refuse_puts: bool,
    }

    #[derive(Clone, Default)]
    struct Mem(Arc<Mutex<Store>>);

    impl Mem {
        fn store(&self) -> std::sync::MutexGuard<'_, Store> {
            self.0.lock().unwrap()
        }

        /// The calls since the last time this was asked.
        fn calls(&self) -> Vec<String> {
            std::mem::take(&mut self.store().calls)
        }

        fn has(&self, data: &[u8]) -> bool {
            self.store().objects.contains_key(&sha(data))
        }

        fn object(&self, key: &Key) -> Vec<u8> {
            self.store().objects[key].clone()
        }

        fn put(&self, data: Vec<u8>) -> Key {
            let key = sha(&data);
            self.store().objects.insert(key, data);
            key
        }
    }

    impl Objects for Mem {
        fn put_many(&mut self, data: &[Vec<u8>]) -> Result<Vec<Key>, String> {
            let mut store = self.store();
            store.calls.push(format!("put {}", data.len()));
            if store.refuse_puts {
                return Err("refused".to_string());
            }
            Ok(data
                .iter()
                .map(|data| {
                    let key = sha(data);
                    store.objects.insert(key, data.clone());
                    key
                })
                .collect())
        }

        fn get_many(&mut self, keys: &[Key]) -> Result<Vec<Vec<u8>>, String> {
            let mut store = self.store();
            store.calls.push(format!("get {}", keys.len()));
            keys.iter()
                .map(|key| store.objects.get(key).cloned().ok_or("missing".to_string()))
                .collect()
        }

        fn prefetch(&mut self, keys: &[Key]) {
            self.store().calls.push(format!("prefetch {}", keys.len()));
        }
    }

    fn chunk(n: u32) -> Vec<u8> {
        format!("chunk {n}").into_bytes()
    }

    fn new_disk(mem: &Mem) -> Disk<Mem> {
        Disk::create(mem.clone(), GEOMETRY, Options::default()).unwrap()
    }

    fn open(mem: &Mem, root: Key) -> Disk<Mem> {
        Disk::open(mem.clone(), root, Options::default()).unwrap()
    }

    /// A disk holding `chunk(i)` at each of `indexes`, and its root.
    fn written(mem: &Mem, indexes: &[u32]) -> Key {
        let mut disk = new_disk(mem);
        for i in indexes {
            disk.put(*i, &chunk(*i)).unwrap();
        }
        let root = disk.finish().unwrap().root.unwrap();
        mem.calls();
        root
    }

    #[test]
    fn round_trips_and_an_unchanged_mount_leaves_no_root() {
        let mem = Mem::default();
        let indexes = [0, 5, PAGE as u32 + 1, 3 * PAGE as u32 + 4];
        let mut disk = new_disk(&mem);
        for i in indexes {
            disk.put(i, &chunk(i)).unwrap();
        }
        disk.flush().unwrap();
        let outcome = disk.finish().unwrap();
        assert_eq!(outcome.base, None);
        let root = outcome.root.unwrap();

        let mut disk = open(&mem, root);
        for i in indexes {
            assert_eq!(disk.get(i).unwrap(), Some(chunk(i)));
        }
        assert_eq!(disk.get(6).unwrap(), None);
        assert_eq!(disk.get(2 * PAGE as u32).unwrap(), None, "an empty page");
        assert_eq!(disk.get(GEOMETRY.chunk_count), Err(ChunkError::OutOfRange));
        // The same bytes written again change nothing either.
        disk.put(5, &chunk(5)).unwrap();
        let outcome = disk.finish().unwrap();
        assert_eq!((outcome.root, outcome.base), (None, Some(root)));
        assert_eq!(outcome.stats.gets, 6);
    }

    #[test]
    fn the_manifest_is_eryx_disks_format() {
        // eryx-disk's own format test, with chunks whose hashes are the ones
        // it sets: the same manifest, byte for byte.
        let geometry = Geometry {
            chunk_max: 4096,
            chunk_count: 2 * PAGE as u32 + 5,
        };
        let h = |n: u32| sha(&n.to_le_bytes());
        let mem = Mem::default();
        let mut disk = Disk::create(mem.clone(), geometry, Options::default()).unwrap();
        for index in [0, 7, PAGE as u32 - 1, 2 * PAGE as u32, 2 * PAGE as u32 + 4] {
            disk.put(index, &index.to_le_bytes()).unwrap();
        }
        disk.discard(7, 1).unwrap();
        let root = disk.finish().unwrap().root.unwrap();
        // Four chunks, two pages and the root: the empty page is no object.
        assert_eq!(mem.store().objects.len(), 7);
        assert!(
            !mem.has(&7u32.to_le_bytes()),
            "a discarded chunk is never sent"
        );

        let bytes = mem.object(&root);
        assert_eq!(&bytes[..4], b"EDM1");
        assert_eq!(&bytes[4..8], &4096u32.to_le_bytes());
        assert_eq!(&bytes[8..12], &(2 * PAGE as u32 + 5).to_le_bytes());
        assert_eq!(&bytes[12..16], &[0; 4]);
        assert_eq!(bytes.len(), 16 + 3 * 32);
        assert_eq!(&bytes[16 + 32..16 + 64], &HOLE);
        let first = mem.object(&bytes[16..48].try_into().unwrap());
        assert_eq!(first.len(), PAGE * 32);
        assert_eq!(&first[..32], &h(0));
        assert_eq!(&first[7 * 32..8 * 32], &HOLE);
        assert_eq!(&first[(PAGE - 1) * 32..], &h(PAGE as u32 - 1));
        let last = mem.object(&bytes[16 + 64..].try_into().unwrap());
        assert_eq!(last.len(), 5 * 32);
        assert_eq!(&last[..32], &h(2 * PAGE as u32));
        assert_eq!(&last[32..64], &HOLE);
        assert_eq!(&last[4 * 32..], &h(2 * PAGE as u32 + 4));
    }

    #[test]
    fn pages_are_fetched_when_first_needed() {
        let mem = Mem::default();
        let root = written(&mem, &[1, 2 * PAGE as u32 + 1, 2 * PAGE as u32 + 500]);
        let mut disk = open(&mem, root);
        assert_eq!(mem.calls(), ["get 1"], "the root alone");
        assert_eq!(disk.get(2 * PAGE as u32 + 1).unwrap(), Some(chunk(2049)));
        assert_eq!(mem.calls(), ["get 1", "get 1"], "its page, then the chunk");
        assert_eq!(disk.get(2 * PAGE as u32 + 500).unwrap(), Some(chunk(2548)));
        assert_eq!(mem.calls(), ["get 1"], "the page is here already");
        // A page no chunk is on is never fetched.
        assert_eq!(disk.get(PAGE as u32).unwrap(), None);
        assert!(mem.calls().is_empty());
    }

    #[test]
    fn discards_leave_holes() {
        let mem = Mem::default();
        let root = written(&mem, &[0, 3]);
        let mut disk = open(&mem, root);
        disk.discard(0, 1).unwrap();
        disk.put(4, &chunk(4)).unwrap();
        disk.discard(3, 2).unwrap();
        // An empty write is a discard too.
        disk.put(9, &chunk(9)).unwrap();
        disk.put(9, b"").unwrap();
        assert_eq!(disk.get(4).unwrap(), None);
        let root = disk.finish().unwrap().root.unwrap();
        assert!(!mem.has(&chunk(4)) && !mem.has(&chunk(9)));
        // Every chunk of the page is gone, so the page is too.
        let bytes = mem.object(&root);
        assert_eq!(&bytes[16..48], &HOLE);
        let mut disk = open(&mem, root);
        for i in [0, 3, 4, 9] {
            assert_eq!(disk.get(i).unwrap(), None);
        }
        assert_eq!(
            disk.discard(GEOMETRY.chunk_count, 1),
            Err(ChunkError::OutOfRange)
        );
    }

    #[test]
    fn overflow_uploads_what_was_written_longest_ago() {
        let mem = Mem::default();
        let options = Options {
            stage_bytes: 4 * 64,
            ..Options::default()
        };
        let mut disk = Disk::create(mem.clone(), GEOMETRY, options).unwrap();
        let data = |n: u8| vec![n; 64];
        for i in 0..4 {
            disk.put(u32::from(i), &data(i)).unwrap();
        }
        // Rewritten, so now the newest.
        disk.put(0, &data(10)).unwrap();
        assert!(mem.calls().is_empty(), "at the limit, not over it");
        disk.put(4, &data(4)).unwrap();
        // Down to seven eighths of the limit: the two oldest, in one batch.
        assert_eq!(mem.calls(), ["put 2"]);
        assert!(mem.has(&data(1)) && mem.has(&data(2)));
        assert!(!mem.has(&data(0)) && !mem.has(&data(10)) && !mem.has(&data(3)));
        // Uploaded chunks are read back from the store.
        assert_eq!(disk.get(1).unwrap(), Some(data(1)));
    }

    #[test]
    fn a_chunk_rewritten_before_a_flush_is_uploaded_once() {
        let mem = Mem::default();
        let mut disk = new_disk(&mem);
        for n in 0..10 {
            disk.put(5, &chunk(n)).unwrap();
        }
        disk.flush().unwrap();
        assert_eq!(mem.calls(), ["put 1"]);
        assert!(mem.has(&chunk(9)) && !mem.has(&chunk(8)));
        let outcome = disk.finish().unwrap();
        assert_eq!((outcome.stats.puts, outcome.stats.stored), (10, 3));
    }

    #[test]
    fn a_failed_upload_fails_everything_after() {
        let mem = Mem::default();
        let root = written(&mem, &[1]);
        let mut disk = open(&mem, root);
        mem.store().refuse_puts = true;
        disk.put(2, &chunk(2)).unwrap();
        assert_eq!(disk.flush(), Err(ChunkError::Failed));
        mem.store().refuse_puts = false;
        assert_eq!(disk.flush(), Err(ChunkError::Failed));
        assert_eq!(disk.put(3, &chunk(3)), Err(ChunkError::Failed));
        assert_eq!(disk.get(1), Err(ChunkError::Failed));
        let e = disk.finish().unwrap_err();
        assert!(e.contains("refused"), "{e}");
    }

    #[test]
    fn refuses_roots_that_are_not_manifests_or_too_large() {
        let mem = Mem::default();
        let good = mem.object(&written(&mem, &[0, PAGE as u32]));
        let refused = |bytes: Vec<u8>, max: Geometry| {
            let key = mem.put(bytes);
            let options = Options {
                max,
                ..Options::default()
            };
            Disk::open(mem.clone(), key, options).err().unwrap()
        };
        let max = Options::default().max;
        let edit = |at: std::ops::Range<usize>, with: &[u8]| {
            let mut bytes = good.clone();
            bytes[at].copy_from_slice(with);
            bytes
        };
        for bad in [
            b"EDM".to_vec(),
            edit(3..4, b"2"),
            edit(12..13, &[1]),
            edit(4..8, &[0; 4]),
            edit(8..12, &(PAGE as u32).to_le_bytes()),
            good[..good.len() - 1].to_vec(),
            [good.clone(), vec![0; 32]].concat(),
        ] {
            assert!(refused(bad, max).contains("manifest"));
        }
        // A count that would size four million pages, with a root of five:
        // refused by its length, before anything is allocated for it.
        let huge = edit(8..12, &u32::MAX.to_le_bytes());
        let all = Geometry {
            chunk_max: u32::MAX,
            chunk_count: u32::MAX,
        };
        assert!(refused(huge.clone(), all).contains("manifest"));
        assert!(refused(huge, max).contains("larger than allowed"));
        let small = Geometry {
            chunk_max: 64,
            chunk_count: PAGE as u32,
        };
        assert!(refused(good.clone(), small).contains("larger than allowed"));
        let options = Options {
            max: small,
            ..Options::default()
        };
        assert!(Disk::create(mem.clone(), GEOMETRY, options).is_err());

        // A page of the wrong length fails the read that needs it.
        let short = mem.put(vec![1; 32]);
        let mut disk = open(&mem, mem.put(edit(16..48, &short)));
        assert_eq!(disk.get(0), Err(ChunkError::Failed));
    }

    #[test]
    fn misses_read_ahead_and_widen_as_they_carry_on() {
        let mem = Mem::default();
        let root = written(&mem, &(0..100).collect::<Vec<_>>());
        let mut disk = open(&mem, root);
        mem.calls();
        assert_eq!(disk.get(0).unwrap(), Some(chunk(0)));
        // The page, then four chunks; the next eight are asked for early.
        assert_eq!(mem.calls(), ["get 1", "get 4", "prefetch 8"]);
        for i in 1..4 {
            assert_eq!(disk.get(i).unwrap(), Some(chunk(i)));
        }
        assert!(mem.calls().is_empty());
        assert_eq!(disk.get(4).unwrap(), Some(chunk(4)));
        assert_eq!(mem.calls(), ["get 8", "prefetch 16"]);
        // A jump starts again from the smallest window.
        assert_eq!(disk.get(50).unwrap(), Some(chunk(50)));
        assert_eq!(mem.calls(), ["get 4", "prefetch 8"]);
        assert_eq!(disk.get(51).unwrap(), Some(chunk(51)));
        assert!(mem.calls().is_empty());
    }

    #[test]
    fn the_hot_list_is_fetched_as_the_disk_opens() {
        let mem = Mem::default();
        let root = written(&mem, &[3, 7, 2 * PAGE as u32]);
        let mut disk = open(&mem, root);
        for i in [7, 3, 7, 500, 2 * PAGE as u32] {
            disk.get(i).unwrap();
        }
        let hot = disk.finish().unwrap().hot;
        assert_eq!(hot, [7, 3, 500, 2 * PAGE as u32]);

        mem.calls();
        let options = Options {
            hot,
            ..Options::default()
        };
        let mut disk = Disk::open(mem.clone(), root, options).unwrap();
        // The root, both pages at once, then the three chunks at once.
        assert_eq!(mem.calls(), ["get 1", "get 2", "get 3"]);
        for i in [7, 3, 500, 2 * PAGE as u32] {
            disk.get(i).unwrap();
        }
        assert!(mem.calls().is_empty());
    }

    #[test]
    fn a_read_only_disk_refuses_writes() {
        let mem = Mem::default();
        let root = written(&mem, &[1]);
        let options = Options {
            read_only: true,
            ..Options::default()
        };
        let mut disk = Disk::open(mem.clone(), root, options).unwrap();
        assert_eq!(disk.put(1, &chunk(2)), Err(ChunkError::ReadOnly));
        assert_eq!(disk.discard(1, 1), Err(ChunkError::ReadOnly));
        disk.flush().unwrap();
        assert_eq!(disk.finish().unwrap().root, None);
    }

    #[test]
    fn holds_a_filesystem() {
        use eryx_diskfs::{Fs, Options as FsOptions, ROOT};

        let geometry = Geometry {
            chunk_max: (64 << 10) + 1,
            chunk_count: 256,
        };
        let mem = Mem::default();
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let disk = Disk::create(mem.clone(), geometry, Options::default()).unwrap();
        let format = FsOptions {
            format: true,
            ..FsOptions::default()
        };
        let mut fs = Fs::mount(disk, format, || 1).unwrap();
        fs.mkdir(ROOT, b"dir", 0o755).unwrap();
        fs.write(ROOT, b"dir/file", 0, &data, true).unwrap();
        let root = fs.unmount().unwrap().finish().unwrap().root.unwrap();

        let disk = open(&mem, root);
        let mut fs = Fs::mount(disk, FsOptions::default(), || 2).unwrap();
        assert_eq!(fs.read(ROOT, b"dir/file", 0, 1 << 20).unwrap(), data);
        let outcome = fs.unmount().unwrap().finish().unwrap();
        assert_eq!(outcome.root, None, "reading changes nothing");
        assert!(!outcome.hot.is_empty());
    }
}
