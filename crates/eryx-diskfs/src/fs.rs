//! The filesystem.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Bound;

use redb::{
    Builder, Database, ReadOnlyDatabase, ReadOnlyTable, ReadTransaction, ReadableDatabase,
    ReadableTable, ReadableTableMetadata, Table, WriteTransaction,
};

use crate::device::Chunks;
use crate::error::{Errno, Result};
use crate::schema::{
    Attr, DIRENTS, EXTENTS, Entry, FREE, INODES, Ino, Inode, Kind, META, NEXT_INO, PACK_FLOOR,
    PACKS, PATH_MAX, ROOT, TAIL, Tail, check_name,
};
use crate::slots::{MetaFile, Shared, Slots};

/// Symbolic links followed while resolving one path before giving up.
const MAX_LINKS: u32 = 40;
/// Memory the database keeps of its own pages, on top of the chunks the
/// filesystem holds decoded.
const DATABASE_CACHE: usize = 16 << 20;
/// Chunks kept free between the database's file and the packs, beyond the
/// room the file needs to double.
const RESERVE: u32 = 2;
/// Chunks taken at once for new packs, to be filled in rising order.
const PACK_RUN: u32 = 32;
/// A run carries on in the pack the last one left only if it is at most this
/// fraction full: appending to a pack means storing all of it again, and a
/// fuller one is better left as it is.
const RESUME: usize = 4;

/// How to mount a disk.
#[derive(Debug, Clone)]
pub struct Options {
    /// Refuse every change. Nothing is written to the disk.
    pub read_only: bool,
    /// Start an empty filesystem if the disk holds none.
    pub format: bool,
    /// Memory for the decoded chunks of names and inodes. Default 64 MiB.
    pub meta_cache_bytes: usize,
    /// Memory for the decoded chunks of file data. Default 32 MiB.
    pub pack_cache_bytes: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            read_only: false,
            format: false,
            meta_cache_bytes: 64 << 20,
            pack_cache_bytes: 32 << 20,
        }
    }
}

/// How full a disk is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Bytes of the filesystem's data one chunk holds.
    pub chunk_bytes: u64,
    /// Chunks in the disk.
    pub chunks: u64,
    /// Chunks the superblock and the database's file cover.
    pub meta_chunks: u64,
    /// Chunks that hold file data.
    pub pack_chunks: u64,
    /// Chunks file data can still be given.
    pub free_chunks: u64,
    /// Files, directories and links.
    pub inodes: u64,
    /// Bytes of file data that files refer to.
    pub live_bytes: u64,
    /// Bytes in packs that nothing refers to any more.
    pub dead_bytes: u64,
}

/// Any database failure. What failed is the disk or the database's own
/// state, and neither has anything to tell a program beyond that.
pub(crate) fn io<E>(_: E) -> Errno {
    Errno::Io
}

type InodeKey = u64;
type DirentKey = (u64, &'static [u8]);
type ExtentKey = (u64, u64);
type ExtentValue = (u32, u32, u32);

/// The three tables every operation reads, from either kind of transaction.
struct Tables<I, D, E> {
    inodes: I,
    dirents: D,
    extents: E,
}

type ReadTables = Tables<
    ReadOnlyTable<InodeKey, &'static [u8]>,
    ReadOnlyTable<DirentKey, (u64, u8)>,
    ReadOnlyTable<ExtentKey, ExtentValue>,
>;
type WriteTables<'t> = Tables<
    Table<'t, InodeKey, &'static [u8]>,
    Table<'t, DirentKey, (u64, u8)>,
    Table<'t, ExtentKey, ExtentValue>,
>;

fn read_tables(txn: &ReadTransaction) -> Result<ReadTables> {
    Ok(Tables {
        inodes: txn.open_table(INODES).map_err(io)?,
        dirents: txn.open_table(DIRENTS).map_err(io)?,
        extents: txn.open_table(EXTENTS).map_err(io)?,
    })
}

fn write_tables(txn: &WriteTransaction) -> Result<WriteTables<'_>> {
    Ok(Tables {
        inodes: txn.open_table(INODES).map_err(io)?,
        dirents: txn.open_table(DIRENTS).map_err(io)?,
        extents: txn.open_table(EXTENTS).map_err(io)?,
    })
}

/// Part of a file's bytes: where in the file, and where in which pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Extent {
    offset: u64,
    chunk: u32,
    start: u32,
    len: u32,
}

impl Extent {
    fn end(&self) -> u64 {
        self.offset + u64::from(self.len)
    }
}

/// Where a path leads.
struct Walk {
    /// The directory the last name is in.
    parent: Ino,
    /// The last name. Empty if the path names the directory it started from
    /// or one reached with `.` or `..`, which have no name to create or
    /// remove by.
    name: Vec<u8>,
    /// What is there, if anything.
    node: Option<(Ino, Kind)>,
    /// Nothing is there, and the path ended in a slash: it names a
    /// directory, so only one may be made there.
    dir_only: bool,
}

impl Walk {
    fn found(&self) -> Result<(Ino, Kind)> {
        self.node.ok_or(Errno::NotFound)
    }

    /// The place for something that is not a directory to be made, which a
    /// path ending in a slash is not: `otherwise` if it is one.
    fn for_file(self, otherwise: Errno) -> Result<Self> {
        match self.dir_only {
            true => Err(otherwise),
            false => Ok(self),
        }
    }
}

/// A file to write to: one that is there, or the place to make one.
enum Place {
    Found(Ino),
    Missing(Walk),
}

impl<I, D, E> Tables<I, D, E>
where
    I: ReadableTable<InodeKey, &'static [u8]>,
    D: ReadableTable<DirentKey, (u64, u8)>,
    E: ReadableTable<ExtentKey, ExtentValue>,
{
    fn inode(&self, ino: Ino) -> Result<Inode> {
        let stored = self.inodes.get(ino).map_err(io)?.ok_or(Errno::NotFound)?;
        Inode::decode(stored.value())
    }

    fn child(&self, dir: Ino, name: &[u8]) -> Result<Option<(Ino, Kind)>> {
        match self.dirents.get((dir, name)).map_err(io)? {
            Some(entry) => {
                let (ino, kind) = entry.value();
                Ok(Some((ino, Kind::from_code(kind)?)))
            }
            None => Ok(None),
        }
    }

    fn is_empty(&self, dir: Ino) -> Result<bool> {
        let mut entries = self
            .dirents
            .range((dir, &[][..])..(dir + 1, &[][..]))
            .map_err(io)?;
        Ok(entries.next().is_none())
    }

    /// Follow `path` from the directory `base`. `.` and `..` are applied and
    /// symbolic links followed, the last one only with `follow`. The last
    /// name may be missing; anything before it may not.
    ///
    /// A link's target that starts with `/` is taken from the disk's root:
    /// a disk is its own namespace, wherever it is mounted.
    fn walk(&self, base: Ino, path: &[u8], follow: bool) -> Result<Walk> {
        if path.len() > PATH_MAX {
            return Err(Errno::NameTooLong);
        }
        if path.contains(&0) {
            return Err(Errno::Invalid);
        }
        let mut dir = if path.first() == Some(&b'/') {
            ROOT
        } else {
            base
        };
        // A path that ends in a slash names a directory.
        let mut must_be_dir = path.last() == Some(&b'/');
        let mut todo: VecDeque<Vec<u8>> = components(path).collect();
        let mut links = 0;
        if !todo.is_empty() && self.inode(dir)?.kind != Kind::Directory {
            return Err(Errno::NotDirectory);
        }
        while let Some(name) = todo.pop_front() {
            let last = todo.is_empty();
            if name == b"." {
                continue;
            }
            if name == b".." {
                dir = self.inode(dir)?.parent()?;
                continue;
            }
            if name.len() > crate::schema::NAME_MAX {
                return Err(Errno::NameTooLong);
            }
            let Some((ino, kind)) = self.child(dir, &name)? else {
                return if last {
                    Ok(Walk {
                        parent: dir,
                        name,
                        node: None,
                        dir_only: must_be_dir,
                    })
                } else {
                    Err(Errno::NotFound)
                };
            };
            match kind {
                Kind::Symlink if !last || follow || must_be_dir => {
                    links += 1;
                    if links > MAX_LINKS {
                        return Err(Errno::Loop);
                    }
                    let Tail::Target(target) = self.inode(ino)?.tail else {
                        return Err(Errno::Io);
                    };
                    if target.first() == Some(&b'/') {
                        dir = ROOT;
                    }
                    must_be_dir |= last && target.last() == Some(&b'/');
                    // The link's target takes the place of its name.
                    for (at, part) in components(&target).enumerate() {
                        todo.insert(at, part);
                    }
                }
                Kind::Directory if !last => dir = ino,
                _ if !last || (must_be_dir && kind != Kind::Directory) => {
                    return Err(Errno::NotDirectory);
                }
                _ => {
                    return Ok(Walk {
                        parent: dir,
                        name,
                        node: Some((ino, kind)),
                        dir_only: false,
                    });
                }
            }
        }
        // The path came to rest on a directory without naming it.
        let kind = self.inode(dir)?.kind;
        if must_be_dir && kind != Kind::Directory {
            return Err(Errno::NotDirectory);
        }
        Ok(Walk {
            parent: dir,
            name: Vec::new(),
            node: Some((dir, kind)),
            dir_only: false,
        })
    }

    /// The file at `path`, or where to make it if `create` and nothing is
    /// there.
    fn file_to_write(&self, base: Ino, path: &[u8], create: bool) -> Result<Place> {
        let walk = self.walk(base, path, true)?;
        match walk.node {
            Some((ino, Kind::File)) => Ok(Place::Found(ino)),
            Some((_, Kind::Directory)) => Err(Errno::IsDirectory),
            Some((_, Kind::Symlink)) => Err(Errno::Invalid),
            None if create => {
                check_name(&walk.name)?;
                Ok(Place::Missing(walk.for_file(Errno::IsDirectory)?))
            }
            None => Err(Errno::NotFound),
        }
    }

    /// Where `path` leads, if nothing is there and something can be made.
    fn vacant(&self, base: Ino, path: &[u8]) -> Result<Walk> {
        let walk = self.walk(base, path, false)?;
        if walk.node.is_some() {
            return Err(Errno::Exists);
        }
        check_name(&walk.name)?;
        Ok(walk)
    }

    /// The extents of `ino` that hold anything in `start..end`, in order.
    fn extents_in(&self, ino: Ino, start: u64, end: u64) -> Result<Vec<Extent>> {
        let mut out = Vec::new();
        if start >= end {
            return Ok(out);
        }
        let extent = |key: ExtentKey, value: ExtentValue| Extent {
            offset: key.1,
            chunk: value.0,
            start: value.1,
            len: value.2,
        };
        // The one that begins at or before `start` may reach into the range.
        if let Some(entry) = self
            .extents
            .range((ino, 0)..=(ino, start))
            .map_err(io)?
            .next_back()
        {
            let (key, value) = entry.map_err(io)?;
            let first = extent(key.value(), value.value());
            if first.end() > start {
                out.push(first);
            }
        }
        let after = (Bound::Excluded((ino, start)), Bound::Excluded((ino, end)));
        for entry in self.extents.range(after).map_err(io)? {
            let (key, value) = entry.map_err(io)?;
            out.push(extent(key.value(), value.value()));
        }
        Ok(out)
    }

    /// Up to `limit` entries of `dir` in name order, starting after the name
    /// `after`.
    fn list(&self, dir: Ino, after: Option<&[u8]>, limit: usize) -> Result<Vec<Entry>> {
        let from = match after {
            Some(name) => Bound::Excluded((dir, name)),
            None => Bound::Included((dir, &[][..])),
        };
        let mut out = Vec::new();
        let range = (from, Bound::Excluded((dir + 1, &[][..])));
        for entry in self.dirents.range(range).map_err(io)? {
            if out.len() >= limit {
                break;
            }
            let (key, value) = entry.map_err(io)?;
            let (ino, _) = value.value();
            out.push(Entry {
                name: key.value().1.to_vec(),
                attr: self.inode(ino)?.attr(ino),
            });
        }
        Ok(out)
    }
}

/// The names in a path: what is between its slashes.
fn components(path: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    path.split(|b| *b == b'/')
        .filter(|part| !part.is_empty())
        .map(<[u8]>::to_vec)
}

/// The pack being filled.
struct Current {
    chunk: u32,
    data: Vec<u8>,
    /// Whether it holds bytes the disk doesn't have yet.
    unsaved: bool,
}

/// The extent the last write ended with, so that a write which carries on
/// where it stopped lengthens it without a lookup.
#[derive(Clone, Copy)]
struct Last {
    ino: Ino,
    extent: Extent,
}

/// File data: the pack being filled, and packs read from the disk.
pub(crate) struct Packs {
    pub(crate) slot_bytes: usize,
    current: Option<Current>,
    /// Whether the pack an earlier run left partly filled was looked for.
    resumed: bool,
    last: Option<Last>,
    cache: HashMap<u32, (Vec<u8>, u64)>,
    cache_bytes: usize,
    cache_limit: usize,
    clock: u64,
}

impl Packs {
    fn new(slot_bytes: usize, cache_limit: usize) -> Self {
        Self {
            slot_bytes,
            current: None,
            resumed: false,
            last: None,
            cache: HashMap::new(),
            cache_bytes: 0,
            cache_limit,
            clock: 0,
        }
    }

    fn forget(&mut self, chunk: u32) {
        if let Some((data, _)) = self.cache.remove(&chunk) {
            self.cache_bytes -= data.len();
        }
        if self.last.is_some_and(|last| last.extent.chunk == chunk) {
            self.last = None;
        }
    }

    fn keep(&mut self, chunk: u32, data: Vec<u8>) {
        self.forget(chunk);
        self.clock += 1;
        self.cache_bytes += data.len();
        self.cache.insert(chunk, (data, self.clock));
        while self.cache_bytes > self.cache_limit && self.cache.len() > 1 {
            let Some(oldest) = self
                .cache
                .iter()
                .filter(|(index, _)| **index != chunk)
                .min_by_key(|(_, (_, used))| *used)
                .map(|(index, _)| *index)
            else {
                break;
            };
            if let Some((data, _)) = self.cache.remove(&oldest) {
                self.cache_bytes -= data.len();
            }
        }
    }

    /// `len` bytes at `start` of the pack in `chunk`.
    pub(crate) fn bytes<D: Chunks>(
        &mut self,
        shared: &Shared<D>,
        chunk: u32,
        start: u32,
        len: u32,
    ) -> Result<&[u8]> {
        let range = start as usize..start as usize + len as usize;
        if self.current.as_ref().is_some_and(|c| c.chunk == chunk) {
            let data = self
                .current
                .as_ref()
                .map(|c| &c.data[..])
                .unwrap_or_default();
            // An extent never reaches past what its pack holds.
            return data.get(range).ok_or(Errno::Io);
        }
        if !self.cache.contains_key(&chunk) {
            let data = shared.lock().read_pack(chunk)?;
            self.keep(chunk, data);
        }
        self.clock += 1;
        let clock = self.clock;
        let (data, used) = self.cache.get_mut(&chunk).ok_or(Errno::Io)?;
        *used = clock;
        data.get(range).ok_or(Errno::Io)
    }
}

/// The open database: only read until something changes, so that a run
/// which only reads writes nothing.
pub(crate) enum Db {
    Closed,
    Reading {
        txn: ReadTransaction,
        /// Held so that the database stays open for the transaction.
        _db: ReadOnlyDatabase,
    },
    Writing {
        // Boxed: it is several times the size of the rest.
        txn: Box<WriteTransaction>,
        db: Database,
    },
}

/// A filesystem mounted from a disk.
///
/// Paths are bytes, relative to a directory given by inode ([`ROOT`] for the
/// disk's), with `.`, `..` and symbolic links resolved here. Nothing is
/// stored on the disk as a version until [`sync`](Self::sync).
pub struct Fs<D: Chunks + Send + 'static> {
    pub(crate) shared: Shared<D>,
    pub(crate) db: Db,
    pub(crate) packs: Packs,
    clock: Box<dyn FnMut() -> u64 + Send>,
    read_only: bool,
    /// A change failed part-way, so what is mounted may not be consistent:
    /// nothing more is done with it, and nothing of it is synced.
    failed: bool,
    /// Files open somewhere, by how many times: one whose last name goes
    /// is kept until it is [released](Self::release), as on any POSIX
    /// filesystem.
    open: BTreeMap<Ino, u32>,
}

impl<D: Chunks + Send + 'static> std::fmt::Debug for Fs<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fs")
            .field("read_only", &self.read_only)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

/// Run `$body` with `$tables` bound to the tables of whichever transaction
/// is open. The body is compiled once for each kind.
macro_rules! reading {
    ($self:ident, |$tables:ident| $body:expr) => {{
        $self.ensure_open()?;
        let result = match &$self.db {
            Db::Reading { txn, .. } => read_tables(txn).and_then(|$tables| $body),
            Db::Writing { txn, .. } => write_tables(txn).and_then(|$tables| $body),
            Db::Closed => Err(Errno::Io),
        };
        $self.after_read(result)
    }};
}

impl<D: Chunks + Send + 'static> Fs<D> {
    /// Mount the filesystem on `device`. `clock` is asked for the time, in
    /// nanoseconds since the Unix epoch, for every change.
    ///
    /// # Errors
    ///
    /// [`Errno::NotFormatted`] if the disk is empty and `options.format`
    /// is not set (or the mount is read-only), [`Errno::BadDisk`] if it
    /// holds something else, [`Errno::Io`] if it can't be read.
    pub fn mount(
        device: D,
        options: Options,
        clock: impl FnMut() -> u64 + Send + 'static,
    ) -> Result<Self> {
        let slots = Slots::open(device, options.meta_cache_bytes)?;
        let (formatted, slot_bytes) = (slots.formatted(), slots.slot_bytes());
        let mut fs = Self {
            shared: Shared::new(slots),
            db: Db::Closed,
            packs: Packs::new(slot_bytes, options.pack_cache_bytes),
            clock: Box::new(clock),
            read_only: options.read_only,
            failed: false,
            open: BTreeMap::new(),
        };
        if !formatted {
            if options.read_only || !options.format {
                return Err(Errno::NotFormatted);
            }
            fs.format()?;
        }
        fs.open_reading()?;
        Ok(fs)
    }

    fn builder() -> Builder {
        let mut builder = Builder::new();
        builder.set_cache_size(DATABASE_CACHE);
        builder
    }

    /// Write an empty filesystem: the root directory and nothing else.
    fn format(&mut self) -> Result<()> {
        let now = (self.clock)();
        let chunks = {
            let mut slots = self.shared.lock();
            slots.format();
            slots.geometry().chunk_count
        };
        let db = Self::builder()
            .create_with_backend(MetaFile(self.shared.clone()))
            .map_err(io)?;
        let txn = db.begin_write().map_err(io)?;
        {
            let mut tables = write_tables(&txn)?;
            let mut root = Inode::new(Kind::Directory, 0o755, now);
            root.links = 2;
            root.tail = Tail::Parent(ROOT);
            tables
                .inodes
                .insert(ROOT, root.encode().as_slice())
                .map_err(io)?;
            txn.open_table(PACKS).map_err(io)?;
            txn.open_table(FREE).map_err(io)?;
            let mut meta = txn.open_table(META).map_err(io)?;
            meta.insert(NEXT_INO, ROOT + 1).map_err(io)?;
            meta.insert(PACK_FLOOR, u64::from(chunks)).map_err(io)?;
            meta.insert(TAIL, 0).map_err(io)?;
        }
        txn.commit().map_err(io)?;
        drop(db);
        let mut slots = self.shared.lock();
        slots.store_changes()?;
        slots.flush()
    }

    /// Open the database without the right to change it.
    fn open_reading(&mut self) -> Result<()> {
        let db = Self::builder()
            .open_read_only_with_backend(MetaFile(self.shared.clone()))
            .map_err(|e| match e {
                // The disk could not be read, as opposed to holding
                // something that is not a database.
                redb::DatabaseError::Storage(redb::StorageError::Backend(_)) => Errno::Io,
                _ => Errno::BadDisk,
            })?;
        let txn = db.begin_read().map_err(io)?;
        let floor = {
            let meta = txn.open_table(META).map_err(|_| Errno::BadDisk)?;
            meta.get(PACK_FLOOR)
                .map_err(io)?
                .ok_or(Errno::BadDisk)?
                .value()
        };
        let floor = u32::try_from(floor).map_err(|_| Errno::BadDisk)?;
        self.shared.lock().set_pack_floor(floor);
        self.db = Db::Reading { txn, _db: db };
        Ok(())
    }

    /// Open the database again if a failed read closed it.
    pub(crate) fn ensure_open(&mut self) -> Result<()> {
        if self.failed {
            return Err(Errno::Io);
        }
        if matches!(self.db, Db::Closed) {
            self.open_reading()?;
        }
        Ok(())
    }

    /// A read that fails on the disk may have left the database refusing
    /// everything: close it, so the next operation starts afresh. One that
    /// fails while changes are pending leaves nothing to trust.
    pub(crate) fn after_read<T>(&mut self, result: Result<T>) -> Result<T> {
        if matches!(result, Err(Errno::Io)) {
            match self.db {
                Db::Writing { .. } => self.failed = true,
                _ => self.db = Db::Closed,
            }
        }
        result
    }

    /// Make a change that was already found to be one: everything that can
    /// refuse it was checked while only reading, so that a change which
    /// turns out to be none leaves the disk as it was. `names` says it
    /// adds names or inodes, which needs room for the database to grow.
    fn change<T>(
        &mut self,
        names: bool,
        f: impl FnOnce(&mut Change<'_, D>) -> Result<T>,
    ) -> Result<T> {
        self.ensure_open()?;
        if names && !self.room_to_grow(0) {
            return Err(Errno::NoSpace);
        }
        if let Db::Reading { .. } = self.db {
            // The first change of the run: open the database for writing.
            self.db = Db::Closed;
            let opened = Self::builder()
                .create_with_backend(MetaFile(self.shared.clone()))
                .map_err(io)
                .and_then(|db| Ok((Box::new(db.begin_write().map_err(io)?), db)));
            match opened {
                Ok((txn, db)) => self.db = Db::Writing { txn, db },
                Err(e) => {
                    self.failed = true;
                    return Err(e);
                }
            }
        }
        let now = (self.clock)();
        let Db::Writing { txn, .. } = &self.db else {
            return Err(Errno::Io);
        };
        let result = Change::open(txn, &mut self.packs, &self.shared, &self.open, now)
            .and_then(|mut c| f(&mut c));
        if matches!(result, Err(Errno::Io)) {
            // Part of the change may have been made.
            self.failed = true;
        }
        result
    }

    /// Refuse a change to a filesystem mounted read-only.
    fn writable(&self) -> Result<()> {
        if self.read_only {
            return Err(Errno::ReadOnly);
        }
        Ok(())
    }

    /// Whether the database's file could double with `taken` more chunks
    /// given to packs.
    fn room_to_grow(&self, taken: u32) -> bool {
        room_to_grow(&self.shared, taken)
    }

    /// What is at `path`.
    ///
    /// # Errors
    ///
    /// [`Errno::NotFound`] and the other reasons a path can't be followed.
    pub fn stat(&mut self, base: Ino, path: &[u8], follow: bool) -> Result<Attr> {
        reading!(self, |t| {
            let (ino, _) = t.walk(base, path, follow)?.found()?;
            Ok(t.inode(ino)?.attr(ino))
        })
    }

    /// Up to `len` bytes of the file at `path`, from `offset`. Fewer at the
    /// end of the file, none past it.
    ///
    /// # Errors
    ///
    /// [`Errno::IsDirectory`] or [`Errno::Invalid`] if it is not a file.
    pub fn read(&mut self, base: Ino, path: &[u8], offset: u64, len: usize) -> Result<Vec<u8>> {
        let (size, extents) = reading!(self, |t| {
            let (ino, kind) = t.walk(base, path, true)?.found()?;
            match kind {
                Kind::File => {}
                Kind::Directory => return Err(Errno::IsDirectory),
                Kind::Symlink => return Err(Errno::Invalid),
            }
            let size = t.inode(ino)?.size;
            let end = offset.saturating_add(len as u64).min(size);
            Ok((size, t.extents_in(ino, offset, end)?))
        })?;
        let end = offset.saturating_add(len as u64).min(size);
        if offset >= end {
            return Ok(Vec::new());
        }
        // Where no extent is, the file holds zeros.
        let mut out = vec![0; (end - offset) as usize];
        for extent in extents {
            let from = extent.offset.max(offset);
            let to = extent.end().min(end);
            let skip = (from - extent.offset) as u32;
            let bytes = self.packs.bytes(
                &self.shared,
                extent.chunk,
                extent.start + skip,
                (to - from) as u32,
            );
            let bytes = match bytes {
                Ok(bytes) => bytes,
                Err(e) => return self.after_read(Err(e)),
            };
            out[(from - offset) as usize..(to - offset) as usize].copy_from_slice(bytes);
        }
        Ok(out)
    }

    /// Write `data` to the file at `path`, at `offset`, making the file if
    /// `create`: all of it or none. Returns how many bytes that was.
    ///
    /// Bytes written over what the file holds need room of their own: the
    /// old ones stay where they are until the new ones are all in place.
    ///
    /// # Errors
    ///
    /// [`Errno::NoSpace`] if the disk has no room for all of `data`. Then
    /// the file is left as it was, or not made.
    pub fn write(
        &mut self,
        base: Ino,
        path: &[u8],
        offset: u64,
        data: &[u8],
        create: bool,
    ) -> Result<usize> {
        self.writable()?;
        offset.checked_add(data.len() as u64).ok_or(Errno::TooBig)?;
        let file = reading!(self, |t| t.file_to_write(base, path, create))?;
        if data.is_empty() && matches!(file, Place::Found(_)) {
            return Ok(0);
        }
        self.change(matches!(file, Place::Missing(_)), |c| {
            if !c.fits(data.len())? {
                return Err(Errno::NoSpace);
            }
            let ino = c.file(file)?;
            c.write(ino, Some(offset), data)?;
            Ok(data.len())
        })
    }

    /// Write `data` at the end of the file at `path`, making the file if
    /// `create`. Returns the file's new size.
    ///
    /// # Errors
    ///
    /// [`Errno::NoSpace`] if the disk is full. Then the file is left as it
    /// was.
    pub fn append(&mut self, base: Ino, path: &[u8], data: &[u8], create: bool) -> Result<u64> {
        self.writable()?;
        let file = reading!(self, |t| {
            let file = t.file_to_write(base, path, create)?;
            let size = match &file {
                Place::Found(ino) => t.inode(*ino)?.size,
                Place::Missing(_) => 0,
            };
            size.checked_add(data.len() as u64).ok_or(Errno::TooBig)?;
            Ok((file, size))
        })?;
        let (file, before) = file;
        if data.is_empty() && matches!(file, Place::Found(_)) {
            return Ok(before);
        }
        self.change(matches!(file, Place::Missing(_)), |c| {
            // All of an append or none of it: a caller that sees an error
            // and tries again must not write the start twice.
            if !c.fits(data.len())? {
                return Err(Errno::NoSpace);
            }
            let ino = c.file(file)?;
            c.write(ino, None, data)
        })
    }

    /// Empty the file at `path`, making it if it isn't there, once `room`
    /// more bytes of file data are known to fit: the first step of writing
    /// a file's contents anew, all of them or none. The room is looked for
    /// while what the file holds is still there, so a disk too full for
    /// the new contents keeps the old.
    ///
    /// # Errors
    ///
    /// [`Errno::NoSpace`] if `room` bytes don't fit. Then nothing changed.
    pub fn replace(&mut self, base: Ino, path: &[u8], room: u64) -> Result<()> {
        self.writable()?;
        let room = usize::try_from(room).map_err(|_| Errno::NoSpace)?;
        let file = reading!(self, |t| t.file_to_write(base, path, true))?;
        self.change(matches!(file, Place::Missing(_)), |c| {
            if !c.fits(room)? {
                return Err(Errno::NoSpace);
            }
            let ino = c.file(file)?;
            c.truncate(ino, 0)
        })
    }

    /// Make an empty file at `path` unless something is there. Returns what
    /// is there now, and whether it was made. With `truncate`, a file that
    /// was there is emptied.
    ///
    /// # Errors
    ///
    /// [`Errno::Exists`] if `exclusive` and something is there,
    /// [`Errno::IsDirectory`] if a directory is.
    pub fn create(
        &mut self,
        base: Ino,
        path: &[u8],
        mode: u32,
        exclusive: bool,
        truncate: bool,
    ) -> Result<(Attr, bool)> {
        self.writable()?;
        let found = reading!(self, |t| {
            // With `exclusive` a link at the path counts as something there.
            let walk = t.walk(base, path, !exclusive)?;
            match walk.node {
                Some(_) if exclusive => Err(Errno::Exists),
                Some((_, Kind::Directory)) => Err(Errno::IsDirectory),
                Some((_, Kind::Symlink)) => Err(Errno::Invalid),
                Some((ino, Kind::File)) => Ok((Place::Found(ino), Some(t.inode(ino)?.attr(ino)))),
                None => {
                    check_name(&walk.name)?;
                    Ok((Place::Missing(walk.for_file(Errno::IsDirectory)?), None))
                }
            }
        })?;
        match found {
            // There, and nothing to empty: nothing changes.
            (Place::Found(_), Some(attr)) if !truncate || attr.size == 0 => Ok((attr, false)),
            (file, _) => {
                let made = matches!(file, Place::Missing(_));
                self.change(made, |c| {
                    let ino = match file {
                        Place::Found(ino) => {
                            c.truncate(ino, 0)?;
                            ino
                        }
                        Place::Missing(walk) => c.make(&walk, Kind::File, mode, Tail::None)?,
                    };
                    Ok((c.t.inode(ino)?.attr(ino), made))
                })
            }
        }
    }

    /// Cut the file at `path` to `size` bytes, or lengthen it with zeros.
    ///
    /// # Errors
    ///
    /// [`Errno::IsDirectory`] or [`Errno::Invalid`] if it is not a file.
    pub fn set_size(&mut self, base: Ino, path: &[u8], size: u64) -> Result<()> {
        self.writable()?;
        let (ino, current) = reading!(self, |t| match t.file_to_write(base, path, false)? {
            Place::Found(ino) => Ok((ino, t.inode(ino)?.size)),
            Place::Missing(_) => Err(Errno::NotFound),
        })?;
        if size == current {
            return Ok(());
        }
        self.change(false, |c| c.truncate(ino, size))
    }

    /// Set the access and modification times of what is at `path`; `None`
    /// leaves one as it is.
    ///
    /// # Errors
    ///
    /// The reasons a path can't be followed.
    pub fn set_times(
        &mut self,
        base: Ino,
        path: &[u8],
        follow: bool,
        accessed: Option<u64>,
        modified: Option<u64>,
    ) -> Result<()> {
        self.writable()?;
        let ino = reading!(self, |t| Ok(t.walk(base, path, follow)?.found()?.0))?;
        if accessed.is_none() && modified.is_none() {
            return Ok(());
        }
        self.change(false, |c| {
            let mut inode = c.t.inode(ino)?;
            inode.accessed = accessed.unwrap_or(inode.accessed);
            inode.modified = modified.unwrap_or(inode.modified);
            inode.changed = c.now;
            c.put(ino, &inode)
        })
    }

    /// Set the permission bits of what is at `path`.
    ///
    /// # Errors
    ///
    /// The reasons a path can't be followed.
    pub fn set_mode(&mut self, base: Ino, path: &[u8], mode: u32) -> Result<()> {
        self.writable()?;
        let (ino, current) = reading!(self, |t| {
            let (ino, _) = t.walk(base, path, true)?.found()?;
            Ok((ino, t.inode(ino)?.mode))
        })?;
        if mode & 0o7777 == current {
            return Ok(());
        }
        self.change(false, |c| {
            let mut inode = c.t.inode(ino)?;
            inode.mode = mode & 0o7777;
            inode.changed = c.now;
            c.put(ino, &inode)
        })
    }

    /// Make a directory at `path`.
    ///
    /// # Errors
    ///
    /// [`Errno::Exists`] if something is there.
    pub fn mkdir(&mut self, base: Ino, path: &[u8], mode: u32) -> Result<Attr> {
        self.writable()?;
        let walk = reading!(self, |t| t.vacant(base, path))?;
        self.change(true, |c| {
            let ino = c.make(&walk, Kind::Directory, mode, Tail::Parent(walk.parent))?;
            Ok(c.t.inode(ino)?.attr(ino))
        })
    }

    /// Make a symbolic link at `path` that points at `target`.
    ///
    /// # Errors
    ///
    /// [`Errno::Exists`] if something is there, [`Errno::Invalid`] or
    /// [`Errno::NameTooLong`] for a target that can't be one.
    pub fn symlink(&mut self, target: &[u8], base: Ino, path: &[u8]) -> Result<Attr> {
        self.writable()?;
        if target.is_empty() || target.contains(&0) {
            return Err(Errno::Invalid);
        }
        if target.len() > PATH_MAX {
            return Err(Errno::NameTooLong);
        }
        let walk = reading!(self, |t| t
            .vacant(base, path)?
            .for_file(Errno::NotDirectory))?;
        self.change(true, |c| {
            let ino = c.make(&walk, Kind::Symlink, 0o777, Tail::Target(target.to_vec()))?;
            Ok(c.t.inode(ino)?.attr(ino))
        })
    }

    /// Where the symbolic link at `path` points.
    ///
    /// # Errors
    ///
    /// [`Errno::Invalid`] if it is not a link.
    pub fn read_link(&mut self, base: Ino, path: &[u8]) -> Result<Vec<u8>> {
        reading!(self, |t| {
            let (ino, _) = t.walk(base, path, false)?.found()?;
            match t.inode(ino)?.tail {
                Tail::Target(target) => Ok(target),
                _ => Err(Errno::Invalid),
            }
        })
    }

    /// Give the file at `path` a second name, `to_path`.
    ///
    /// # Errors
    ///
    /// [`Errno::NotPermitted`] for a directory, [`Errno::Exists`] if
    /// something is at the new name.
    pub fn link(
        &mut self,
        base: Ino,
        path: &[u8],
        follow: bool,
        to_base: Ino,
        to_path: &[u8],
    ) -> Result<()> {
        self.writable()?;
        let (ino, kind, to) = reading!(self, |t| {
            let (ino, kind) = t.walk(base, path, follow)?.found()?;
            if kind == Kind::Directory {
                return Err(Errno::NotPermitted);
            }
            if t.inode(ino)?.links == u32::MAX {
                return Err(Errno::Invalid);
            }
            let to = t.vacant(to_base, to_path)?.for_file(Errno::NotDirectory)?;
            Ok((ino, kind, to))
        })?;
        self.change(true, |c| {
            c.add_entry(to.parent, &to.name, ino, kind)?;
            let mut inode = c.t.inode(ino)?;
            inode.links += 1;
            inode.changed = c.now;
            c.put(ino, &inode)?;
            c.touch(to.parent)
        })
    }

    /// Remove the name at `path`, and the file or link with it if that was
    /// its last name.
    ///
    /// # Errors
    ///
    /// [`Errno::IsDirectory`] for a directory.
    pub fn remove_file(&mut self, base: Ino, path: &[u8]) -> Result<()> {
        self.writable()?;
        let (walk, ino) = reading!(self, |t| {
            let walk = t.walk(base, path, false)?;
            let (ino, kind) = walk.found()?;
            if kind == Kind::Directory {
                return Err(Errno::IsDirectory);
            }
            Ok((walk, ino))
        })?;
        self.change(false, |c| {
            c.remove_entry(walk.parent, &walk.name)?;
            c.unlink(ino)?;
            c.touch(walk.parent)
        })
    }

    /// The file `ino` is open: if its last name goes, it is kept, with no
    /// name, until it is [released](Self::release) as often as this.
    pub fn hold(&mut self, ino: Ino) {
        *self.open.entry(ino).or_insert(0) += 1;
    }

    /// The file `ino` is open once less. A file with no name goes with the
    /// last of them, and so do the ones still open at
    /// [`unmount`](Self::unmount).
    ///
    /// # Errors
    ///
    /// [`Errno::Io`] if its space could not be given back.
    pub fn release(&mut self, ino: Ino) -> Result<()> {
        let Some(count) = self.open.get_mut(&ino) else {
            return Ok(());
        };
        *count -= 1;
        if *count > 0 {
            return Ok(());
        }
        self.open.remove(&ino);
        self.free_if_nameless(ino)
    }

    fn free_if_nameless(&mut self, ino: Ino) -> Result<()> {
        if self.read_only || self.failed {
            return Ok(());
        }
        let nameless = reading!(self, |t| match t.inode(ino) {
            Ok(inode) => Ok(inode.links == 0),
            Err(Errno::NotFound) => Ok(false),
            Err(e) => Err(e),
        })?;
        if nameless {
            self.change(false, |c| c.free(ino))?;
        }
        Ok(())
    }

    /// Remove the empty directory at `path`.
    ///
    /// # Errors
    ///
    /// [`Errno::NotDirectory`], [`Errno::NotEmpty`], and [`Errno::Invalid`]
    /// for the root or a path that ends in `.` or `..`.
    pub fn remove_dir(&mut self, base: Ino, path: &[u8]) -> Result<()> {
        self.writable()?;
        let (walk, ino) = reading!(self, |t| {
            let walk = t.walk(base, path, false)?;
            let (ino, kind) = walk.found()?;
            if kind != Kind::Directory {
                return Err(Errno::NotDirectory);
            }
            if walk.name.is_empty() {
                return Err(Errno::Invalid);
            }
            if !t.is_empty(ino)? {
                return Err(Errno::NotEmpty);
            }
            Ok((walk, ino))
        })?;
        self.change(false, |c| {
            c.remove_entry(walk.parent, &walk.name)?;
            c.t.inodes.remove(ino).map_err(io)?;
            c.relink(walk.parent, -1)
        })
    }

    /// Move what is at `from_path` to `to_path`, replacing a file there, or
    /// an empty directory if a directory is moved.
    ///
    /// # Errors
    ///
    /// [`Errno::IsDirectory`] or [`Errno::NotDirectory`] if one is a
    /// directory and the other not, [`Errno::NotEmpty`] if a directory would
    /// replace one with entries, [`Errno::Invalid`] if a directory would
    /// move into itself.
    pub fn rename(
        &mut self,
        from_base: Ino,
        from_path: &[u8],
        to_base: Ino,
        to_path: &[u8],
    ) -> Result<()> {
        self.writable()?;
        let planned = reading!(self, |t| {
            let from = t.walk(from_base, from_path, false)?;
            let (ino, kind) = from.found()?;
            let to = t.walk(to_base, to_path, false)?;
            if from.name.is_empty() || to.name.is_empty() {
                return Err(Errno::Invalid);
            }
            check_name(&to.name)?;
            // A new name that ends in a slash is a directory's.
            let to = match kind {
                Kind::Directory => to,
                _ => to.for_file(Errno::NotDirectory)?,
            };
            if to.node.map(|(target, _)| target) == Some(ino) {
                // Two names of the same file: nothing to do.
                return Ok(None);
            }
            if kind == Kind::Directory {
                // A directory may not end up inside itself.
                let mut above = to.parent;
                loop {
                    if above == ino {
                        return Err(Errno::Invalid);
                    }
                    if above == ROOT {
                        break;
                    }
                    above = t.inode(above)?.parent()?;
                }
            }
            match (kind, to.node) {
                (Kind::Directory, Some((target, Kind::Directory))) => {
                    if !t.is_empty(target)? {
                        return Err(Errno::NotEmpty);
                    }
                }
                (Kind::Directory, Some(_)) => return Err(Errno::NotDirectory),
                (_, Some((_, Kind::Directory))) => return Err(Errno::IsDirectory),
                _ => {}
            }
            Ok(Some((from, to, ino, kind)))
        })?;
        let Some((from, to, ino, kind)) = planned else {
            return Ok(());
        };
        self.change(true, |c| {
            match to.node {
                None => {}
                Some((target, Kind::Directory)) => {
                    c.remove_entry(to.parent, &to.name)?;
                    c.t.inodes.remove(target).map_err(io)?;
                    c.relink(to.parent, -1)?;
                }
                Some((target, _)) => {
                    c.remove_entry(to.parent, &to.name)?;
                    c.unlink(target)?;
                }
            }
            c.remove_entry(from.parent, &from.name)?;
            c.add_entry(to.parent, &to.name, ino, kind)?;
            let mut inode = c.t.inode(ino)?;
            inode.changed = c.now;
            if kind == Kind::Directory && from.parent != to.parent {
                inode.tail = Tail::Parent(to.parent);
                c.put(ino, &inode)?;
                c.relink(from.parent, -1)?;
                c.relink(to.parent, 1)
            } else {
                c.put(ino, &inode)?;
                c.touch(from.parent)?;
                c.touch(to.parent)
            }
        })
    }

    /// Up to `limit` entries of the directory at `path`, in name order,
    /// starting after the name `after`. Fewer than `limit` means the end.
    ///
    /// # Errors
    ///
    /// [`Errno::NotDirectory`] if it is not one.
    pub fn list(
        &mut self,
        base: Ino,
        path: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<Entry>> {
        reading!(self, |t| {
            let (ino, kind) = t.walk(base, path, true)?.found()?;
            if kind != Kind::Directory {
                return Err(Errno::NotDirectory);
            }
            t.list(ino, after, limit)
        })
    }

    /// Store everything on the disk and tell it the state is consistent.
    /// Until this, a run's changes are in no version of the disk.
    ///
    /// # Errors
    ///
    /// [`Errno::Io`] if the disk could not store it. Then nothing was
    /// marked consistent, and the filesystem refuses everything else.
    pub fn sync(&mut self) -> Result<()> {
        if self.failed {
            return Err(Errno::Io);
        }
        if !matches!(self.db, Db::Writing { .. }) {
            return Ok(());
        }
        let result = self.store();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn store(&mut self) -> Result<()> {
        let Db::Writing { txn, db } = std::mem::replace(&mut self.db, Db::Closed) else {
            return Err(Errno::Io);
        };
        // The pack being filled goes to the disk as far as it got, and its
        // chunk is remembered so that the next run carries on in it.
        let tail = match &mut self.packs.current {
            Some(current) => {
                if current.unsaved {
                    self.shared
                        .lock()
                        .write_pack(current.chunk, &current.data)?;
                    current.unsaved = false;
                }
                u64::from(current.chunk) + 1
            }
            None => 0,
        };
        {
            let mut meta = txn.open_table(META).map_err(io)?;
            let recorded = meta.get(TAIL).map_err(io)?.map(|value| value.value());
            if recorded != Some(tail) {
                meta.insert(TAIL, tail).map_err(io)?;
            }
        }
        txn.commit().map_err(io)?;
        // Closed before its file is stored: an open database marks its file
        // as needing repair.
        drop(db);
        {
            let mut slots = self.shared.lock();
            slots.store_changes()?;
            slots.flush()?;
        }
        self.open_reading()
    }

    /// How full the disk is.
    ///
    /// # Errors
    ///
    /// [`Errno::Io`] if the disk can't be read.
    pub fn usage(&mut self) -> Result<Usage> {
        self.ensure_open()?;
        let counts = match &self.db {
            Db::Reading { txn, .. } => read_tables(txn).and_then(|t| {
                let packs = txn.open_table(PACKS).map_err(io)?;
                Ok((t.inodes.len().map_err(io)?, pack_totals(&packs)?))
            }),
            Db::Writing { txn, .. } => write_tables(txn).and_then(|t| {
                let packs = txn.open_table(PACKS).map_err(io)?;
                Ok((t.inodes.len().map_err(io)?, pack_totals(&packs)?))
            }),
            Db::Closed => Err(Errno::Io),
        };
        let (inodes, (pack_chunks, used, live)) = self.after_read(counts)?;
        let slots = self.shared.lock();
        let (chunks, meta, floor) = (
            u64::from(slots.geometry().chunk_count),
            u64::from(slots.meta_chunks()),
            u64::from(slots.pack_floor()),
        );
        // Chunks that were freed above the lowest pack, and what is left
        // below it once the database has room to double.
        let freed = (chunks - floor).saturating_sub(pack_chunks);
        let below = (floor - meta).saturating_sub((meta - 1).max(1) + u64::from(RESERVE));
        Ok(Usage {
            chunk_bytes: self.packs.slot_bytes as u64,
            chunks,
            meta_chunks: meta,
            pack_chunks,
            free_chunks: freed + below,
            inodes,
            live_bytes: live,
            dead_bytes: used - live,
        })
    }

    /// Sync, and give the disk back.
    ///
    /// # Errors
    ///
    /// What [`sync`](Self::sync) returns.
    pub fn unmount(mut self) -> Result<D> {
        // Nothing can read a file that was open when its last name went
        // any more.
        for ino in std::mem::take(&mut self.open).into_keys() {
            self.free_if_nameless(ino)?;
        }
        self.sync()?;
        self.db = Db::Closed;
        let slots = self.shared.into_slots().ok_or(Errno::Io)?;
        Ok(slots.into_device())
    }

    /// Give the disk back as it is, without storing anything: what a run
    /// that stopped without a sync leaves.
    #[must_use]
    pub fn abandon(mut self) -> Option<D> {
        self.db = Db::Closed;
        Some(self.shared.into_slots()?.into_device())
    }
}

/// Whether the database's file could double in size, with `taken` more
/// chunks given to packs.
fn room_to_grow<D: Chunks>(shared: &Shared<D>, taken: u32) -> bool {
    let slots = shared.lock();
    let file = u64::from(slots.meta_chunks() - 1).max(1);
    let gap = u64::from(slots.pack_floor().saturating_sub(slots.meta_chunks()));
    gap >= file + u64::from(RESERVE) + u64::from(taken)
}

/// How many packs there are, and the bytes written to and still used in
/// them.
fn pack_totals(packs: &impl ReadableTable<u32, (u32, u32)>) -> Result<(u64, u64, u64)> {
    let mut totals = (0, 0, 0);
    for entry in packs.iter().map_err(io)? {
        let (used, live) = entry.map_err(io)?.1.value();
        totals.0 += 1;
        totals.1 += u64::from(used);
        totals.2 += u64::from(live);
    }
    Ok(totals)
}

/// One change to the filesystem, with every table open to write.
struct Change<'a, D: Chunks> {
    t: WriteTables<'a>,
    pack_rows: Table<'a, u32, (u32, u32)>,
    free: Table<'a, u32, ()>,
    meta: Table<'a, &'static str, u64>,
    packs: &'a mut Packs,
    shared: &'a Shared<D>,
    /// See [`Fs::hold`].
    open: &'a BTreeMap<Ino, u32>,
    now: u64,
}

impl<'a, D: Chunks> Change<'a, D> {
    fn open(
        txn: &'a WriteTransaction,
        packs: &'a mut Packs,
        shared: &'a Shared<D>,
        open: &'a BTreeMap<Ino, u32>,
        now: u64,
    ) -> Result<Self> {
        Ok(Self {
            t: write_tables(txn)?,
            pack_rows: txn.open_table(PACKS).map_err(io)?,
            free: txn.open_table(FREE).map_err(io)?,
            meta: txn.open_table(META).map_err(io)?,
            packs,
            shared,
            open,
            now,
        })
    }

    fn put(&mut self, ino: Ino, inode: &Inode) -> Result<()> {
        self.t
            .inodes
            .insert(ino, inode.encode().as_slice())
            .map_err(io)?;
        Ok(())
    }

    fn counter(&self, name: &str) -> Result<u64> {
        Ok(self.meta.get(name).map_err(io)?.ok_or(Errno::Io)?.value())
    }

    fn set_counter(&mut self, name: &str, value: u64) -> Result<()> {
        self.meta.insert(name, value).map_err(io)?;
        Ok(())
    }

    /// Note that an entry of `dir` was added, removed or renamed.
    fn touch(&mut self, dir: Ino) -> Result<()> {
        self.relink(dir, 0)
    }

    /// [`touch`](Self::touch), and count `by` more subdirectories in `dir`.
    fn relink(&mut self, dir: Ino, by: i32) -> Result<()> {
        let mut inode = self.t.inode(dir)?;
        inode.links = inode.links.checked_add_signed(by).ok_or(Errno::Io)?;
        inode.modified = self.now;
        inode.changed = self.now;
        self.put(dir, &inode)
    }

    fn add_entry(&mut self, dir: Ino, name: &[u8], ino: Ino, kind: Kind) -> Result<()> {
        self.t
            .dirents
            .insert((dir, name), (ino, kind.code()))
            .map_err(io)?;
        Ok(())
    }

    fn remove_entry(&mut self, dir: Ino, name: &[u8]) -> Result<()> {
        self.t
            .dirents
            .remove((dir, name))
            .map_err(io)?
            .ok_or(Errno::Io)?;
        Ok(())
    }

    /// Make a new inode where `walk` found nothing.
    fn make(&mut self, walk: &Walk, kind: Kind, mode: u32, tail: Tail) -> Result<Ino> {
        let ino = self.counter(NEXT_INO)?;
        self.set_counter(NEXT_INO, ino + 1)?;
        let mut inode = Inode::new(kind, mode, self.now);
        if let Tail::Target(target) = &tail {
            inode.size = target.len() as u64;
        }
        if kind == Kind::Directory {
            inode.links = 2;
        }
        inode.tail = tail;
        self.put(ino, &inode)?;
        self.add_entry(walk.parent, &walk.name, ino, kind)?;
        self.relink(walk.parent, i32::from(kind == Kind::Directory))?;
        Ok(ino)
    }

    /// The file to write to, made now if it wasn't there.
    fn file(&mut self, place: Place) -> Result<Ino> {
        match place {
            Place::Found(ino) => Ok(ino),
            Place::Missing(walk) => self.make(&walk, Kind::File, 0o644, Tail::None),
        }
    }

    /// One name of `ino` is gone: the inode goes with its last, unless the
    /// file is open ([`Fs::hold`]).
    fn unlink(&mut self, ino: Ino) -> Result<()> {
        let mut inode = self.t.inode(ino)?;
        inode.links = inode.links.saturating_sub(1);
        if inode.links > 0 || self.open.contains_key(&ino) {
            inode.changed = self.now;
            return self.put(ino, &inode);
        }
        self.free(ino)
    }

    /// Give back `ino` and what it holds.
    fn free(&mut self, ino: Ino) -> Result<()> {
        if self.t.inode(ino)?.kind == Kind::File {
            self.punch(ino, 0, u64::MAX)?;
        }
        self.t.inodes.remove(ino).map_err(io)?;
        Ok(())
    }

    fn truncate(&mut self, ino: Ino, size: u64) -> Result<()> {
        let mut inode = self.t.inode(ino)?;
        if size < inode.size {
            self.punch(ino, size, u64::MAX)?;
        }
        inode.size = size;
        inode.modified = self.now;
        inode.changed = self.now;
        self.put(ino, &inode)
    }

    /// Forget what the file holds in `start..end`: it reads as zeros until
    /// written again.
    fn punch(&mut self, ino: Ino, start: u64, end: u64) -> Result<()> {
        if self.packs.last.is_some_and(|last| last.ino == ino) {
            self.packs.last = None;
        }
        let mut dead: BTreeMap<u32, u32> = BTreeMap::new();
        for extent in self.t.extents_in(ino, start, end)? {
            self.t
                .extents
                .remove((ino, extent.offset))
                .map_err(io)?
                .ok_or(Errno::Io)?;
            let (from, to) = (extent.offset.max(start), extent.end().min(end));
            if extent.offset < start {
                // What is before the range stays.
                let keep = (start - extent.offset) as u32;
                self.t
                    .extents
                    .insert((ino, extent.offset), (extent.chunk, extent.start, keep))
                    .map_err(io)?;
            }
            if extent.end() > end {
                // And what is after it.
                let skip = (end - extent.offset) as u32;
                self.t
                    .extents
                    .insert(
                        (ino, end),
                        (extent.chunk, extent.start + skip, extent.len - skip),
                    )
                    .map_err(io)?;
            }
            *dead.entry(extent.chunk).or_default() += (to - from) as u32;
        }
        for (chunk, bytes) in dead {
            self.unuse(chunk, bytes)?;
        }
        Ok(())
    }

    /// `bytes` of the pack in `chunk` are no longer part of any file. A pack
    /// nothing refers to is given back to the disk.
    fn unuse(&mut self, chunk: u32, bytes: u32) -> Result<()> {
        let (used, live) = self
            .pack_rows
            .get(chunk)
            .map_err(io)?
            .ok_or(Errno::Io)?
            .value();
        let live = live.checked_sub(bytes).ok_or(Errno::Io)?;
        if live > 0 {
            self.pack_rows.insert(chunk, (used, live)).map_err(io)?;
            return Ok(());
        }
        self.pack_rows.remove(chunk).map_err(io)?;
        self.packs.forget(chunk);
        if self
            .packs
            .current
            .as_ref()
            .is_some_and(|c| c.chunk == chunk)
        {
            self.packs.current = None;
        }
        if self.counter(TAIL)? == u64::from(chunk) + 1 {
            self.set_counter(TAIL, 0)?;
        }
        self.shared.lock().discard_pack(chunk)?;
        // The lowest pack gives its chunk back to the space between packs
        // and the database, and so do free chunks next to it.
        let mut floor = self.counter(PACK_FLOOR)?;
        if u64::from(chunk) != floor {
            self.free.insert(chunk, ()).map_err(io)?;
            return Ok(());
        }
        floor += 1;
        while let Ok(next) = u32::try_from(floor)
            && self.free.remove(next).map_err(io)?.is_some()
        {
            floor += 1;
        }
        self.set_counter(PACK_FLOOR, floor)?;
        self.shared.lock().set_pack_floor(floor as u32);
        Ok(())
    }

    /// Whether `len` more bytes of file data fit in the disk as it is.
    fn fits(&self, len: usize) -> Result<bool> {
        let size = self.packs.slot_bytes;
        // What is left of the pack being filled, or of the one the last run
        // left that this one would carry on in.
        let room = match &self.packs.current {
            Some(current) => size - current.data.len(),
            None if self.packs.resumed => 0,
            None => match self.counter(TAIL)?.checked_sub(1) {
                Some(chunk) => {
                    let chunk = u32::try_from(chunk).map_err(io)?;
                    let used = self.pack_rows.get(chunk).map_err(io)?;
                    let used = used.map_or(size, |row| row.value().0 as usize);
                    if used <= size / RESUME {
                        size - used
                    } else {
                        0
                    }
                }
                None => 0,
            },
        };
        if len <= room {
            return Ok(true);
        }
        let chunks = (len - room).div_ceil(size) as u64;
        let freed = self.free.len().map_err(io)?;
        Ok(chunks <= freed
            || room_to_grow(
                self.shared,
                (chunks - freed).min(u64::from(u32::MAX)) as u32,
            ))
    }

    /// A chunk for a new pack: the lowest that is free, or one of a run
    /// taken from below the lowest pack.
    ///
    /// Packs written one after another get rising chunk indexes, so that
    /// whoever stores the chunks can fetch what follows a chunk along with
    /// it and be right, knowing nothing but indexes.
    fn new_pack(&mut self) -> Result<u32> {
        let freed = self
            .free
            .pop_first()
            .map_err(io)?
            .map(|(chunk, _)| chunk.value());
        let chunk = match freed {
            Some(chunk) => chunk,
            None => {
                let mut run = PACK_RUN;
                while !room_to_grow(self.shared, run) {
                    run /= 2;
                    if run == 0 {
                        return Err(Errno::NoSpace);
                    }
                }
                let floor = u32::try_from(self.counter(PACK_FLOOR)?).map_err(io)?;
                let chunk = floor.checked_sub(run).ok_or(Errno::Io)?;
                for free in chunk + 1..floor {
                    self.free.insert(free, ()).map_err(io)?;
                }
                self.set_counter(PACK_FLOOR, u64::from(chunk))?;
                self.shared.lock().set_pack_floor(chunk);
                chunk
            }
        };
        self.pack_rows.insert(chunk, (0, 0)).map_err(io)?;
        Ok(chunk)
    }

    /// The pack to append to, with room for at least one byte.
    fn open_pack(&mut self) -> Result<&mut Current> {
        let size = self.packs.slot_bytes;
        if self
            .packs
            .current
            .as_ref()
            .is_some_and(|c| c.data.len() >= size)
        {
            // Full: it goes to the disk and stays at hand for reading.
            if let Some(full) = self.packs.current.take() {
                self.shared.lock().write_pack(full.chunk, &full.data)?;
                self.packs.keep(full.chunk, full.data);
            }
        }
        if self.packs.current.is_none() && !self.packs.resumed {
            // Carry on in the pack the last run left partly filled.
            self.packs.resumed = true;
            let tail = self.counter(TAIL)?;
            if let Some(chunk) = tail.checked_sub(1).and_then(|c| u32::try_from(c).ok()) {
                let row = self
                    .pack_rows
                    .get(chunk)
                    .map_err(io)?
                    .map(|row| row.value());
                if let Some((used, _)) = row
                    && (used as usize) <= size / RESUME
                {
                    let data = self.shared.lock().read_pack(chunk)?;
                    if data.len() != used as usize {
                        return Err(Errno::Io);
                    }
                    self.packs.forget(chunk);
                    self.packs.current = Some(Current {
                        chunk,
                        data,
                        unsaved: false,
                    });
                }
            }
        }
        if self.packs.current.is_none() {
            let chunk = self.new_pack()?;
            self.packs.current = Some(Current {
                chunk,
                data: Vec::new(),
                unsaved: false,
            });
        }
        self.packs.current.as_mut().ok_or(Errno::Io)
    }

    /// Bytes that were put in packs for a write that could not be finished
    /// are given back: nothing refers to them.
    fn unplace(&mut self, placed: &[(u32, u32, u32)]) -> Result<()> {
        for &(chunk, start, len) in placed.iter().rev() {
            let current = self.packs.current.as_mut().filter(|current| {
                current.chunk == chunk && current.data.len() == (start + len) as usize
            });
            let Some(current) = current else {
                // In a pack that was filled and stored since: they stay in
                // it, unused, and the pack goes if it holds nothing else.
                self.unuse(chunk, len)?;
                continue;
            };
            // Still the end of the pack being filled: its room is there
            // again.
            current.data.truncate(start as usize);
            let (used, live) = self
                .pack_rows
                .get(chunk)
                .map_err(io)?
                .ok_or(Errno::Io)?
                .value();
            let row = (
                used.checked_sub(len).ok_or(Errno::Io)?,
                live.checked_sub(len).ok_or(Errno::Io)?,
            );
            self.pack_rows.insert(chunk, row).map_err(io)?;
        }
        Ok(())
    }

    /// Write all of `data` to the file `ino` at `offset`, or at its end.
    /// Returns the file's size.
    ///
    /// What the file had where the bytes go is replaced once they are all
    /// in place. If the disk fills up before that ([`Errno::NoSpace`]),
    /// the file is as it was.
    fn write(&mut self, ino: Ino, offset: Option<u64>, data: &[u8]) -> Result<u64> {
        let mut inode = self.t.inode(ino)?;
        let offset = offset.unwrap_or(inode.size);
        let end = offset.checked_add(data.len() as u64).ok_or(Errno::TooBig)?;
        if data.is_empty() {
            return Ok(inode.size);
        }

        // The bytes go into packs first: (chunk, start, length) of each run
        // of them, in the file's order. Nothing refers to them yet.
        let mut placed: Vec<(u32, u32, u32)> = Vec::new();
        let mut written = 0;
        let size = self.packs.slot_bytes;
        while written < data.len() {
            let pack = match self.open_pack() {
                Ok(pack) => pack,
                Err(Errno::NoSpace) => {
                    // Callers look for room first, but the database may
                    // have grown into it since.
                    self.unplace(&placed)?;
                    return Err(Errno::NoSpace);
                }
                Err(e) => return Err(e),
            };
            let (chunk, start) = (pack.chunk, pack.data.len() as u32);
            let n = (size - pack.data.len()).min(data.len() - written);
            pack.data.extend_from_slice(&data[written..written + n]);
            pack.unsaved = true;
            let (used, live) = self
                .pack_rows
                .get(chunk)
                .map_err(io)?
                .ok_or(Errno::Io)?
                .value();
            self.pack_rows
                .insert(chunk, (used + n as u32, live + n as u32))
                .map_err(io)?;
            match placed.last_mut() {
                Some((last, from, len)) if *last == chunk && *from + *len == start => {
                    *len += n as u32;
                }
                _ => placed.push((chunk, start, n as u32)),
            }
            written += n;
        }

        // Then they take the place of what the file had there. The packs
        // that held it count the new bytes already, so none of them is
        // given up for being empty while it holds them.
        if offset < inode.size {
            self.punch(ino, offset, end)?;
        }
        let mut at = offset;
        for (chunk, start, len) in placed {
            let extent = match self.packs.last {
                // Carrying on where the last write stopped, in the file and
                // in the pack: one longer extent, not two.
                Some(Last { ino: last, extent })
                    if last == ino
                        && extent.end() == at
                        && extent.chunk == chunk
                        && extent.start + extent.len == start =>
                {
                    Extent {
                        len: extent.len + len,
                        ..extent
                    }
                }
                _ => Extent {
                    offset: at,
                    chunk,
                    start,
                    len,
                },
            };
            self.t
                .extents
                .insert(
                    (ino, extent.offset),
                    (extent.chunk, extent.start, extent.len),
                )
                .map_err(io)?;
            self.packs.last = Some(Last { ino, extent });
            at += u64::from(len);
        }
        inode.size = inode.size.max(end);
        inode.modified = self.now;
        inode.changed = self.now;
        self.put(ino, &inode)?;
        Ok(inode.size)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::device::{Geometry, MemoryChunks};

    /// Callers look for room before they write, but the room can go while
    /// the write is under way. A write that runs out part-way gives back
    /// what it had put in packs: the file is as it was, and so is the room.
    #[test]
    fn a_write_that_runs_out_part_way_gives_back_what_it_placed() {
        const CHUNK: usize = 16 * 1024;
        let geometry = Geometry {
            chunk_max: CHUNK as u32 + 1,
            chunk_count: 32,
        };
        let options = Options {
            format: true,
            ..Options::default()
        };
        let mut fs = Fs::mount(MemoryChunks::new(geometry), options, || 1).unwrap();
        // A chunk and a bit, so that the pack being filled holds some of it.
        let old = vec![7u8; CHUNK + 3000];
        fs.write(ROOT, b"old", 0, &old, true).unwrap();
        let before = fs.usage().unwrap();

        // Over the file's middle and far past its end, and far more than
        // there is room for, without having looked.
        let too_much = vec![9u8; 1 << 20];
        let result = fs.change(false, |c| {
            let (ino, _) = c.t.walk(ROOT, b"old", true)?.found()?;
            c.write(ino, Some(100), &too_much)
        });
        assert_eq!(result, Err(Errno::NoSpace));

        assert_eq!(fs.read(ROOT, b"old", 0, 1 << 20).unwrap(), old);
        let after = fs.usage().unwrap();
        assert_eq!(
            (after.free_chunks, after.live_bytes, after.pack_chunks),
            (before.free_chunks, before.live_bytes, before.pack_chunks)
        );
        // The pack that was being filled was stored full of them on the
        // way: those stay in it, unused.
        assert_eq!(after.dead_bytes, (CHUNK - 3000) as u64);
        assert_eq!(fs.check(true).unwrap(), Vec::<String>::new());

        // The room that is left takes a write that fits, and the disk it
        // is all stored on holds the same.
        let fits = vec![5u8; 5 * CHUNK];
        assert_eq!(fs.write(ROOT, b"old", 100, &fits, false), Ok(fits.len()));
        let mut expected = old.clone();
        expected.resize(100 + fits.len(), 0);
        expected[100..].copy_from_slice(&fits);
        let device = fs.unmount().unwrap();
        let mut fs = Fs::mount(device, Options::default(), || 2).unwrap();
        assert_eq!(fs.read(ROOT, b"old", 0, 1 << 20).unwrap(), expected);
        assert_eq!(fs.check(true).unwrap(), Vec::<String>::new());
    }
}
