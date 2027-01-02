//! The disk as the filesystem lays it out.
//!
//! Chunk 0 is the superblock. The database of names and inodes is a file laid
//! over the chunks that follow, growing upwards. File data is in *packs*, one
//! a chunk, taken from the top of the disk downwards. The two meet when the
//! disk is full.
//!
//! A pack fills its chunk. A chunk of the database's file holds much less,
//! [`META_SLOT`]: the database rewrites a few scattered pages for every
//! change, and each one costs storing the whole chunk it is in again.
//!
//! Every stored chunk starts with a byte naming its encoding. Whoever stores
//! the chunks never learns either: to it a chunk is some bytes of some
//! length.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use redb::{BackendError, StorageBackend};

use crate::device::{Chunks, Geometry};
use crate::error::{Errno, Result};

const MAGIC: &[u8; 4] = b"EDFS";
const VERSION: u32 = 1;
/// The chunk that holds the superblock.
const SUPERBLOCK: u32 = 0;
const SUPERBLOCK_LEN: usize = 24;
/// The database's page size: a slot holds a whole number of pages.
const PAGE: usize = 4096;
/// The smallest slot the filesystem works with.
const MIN_SLOT: usize = 4 * PAGE;
/// Most bytes of the database's file kept in one chunk.
const META_SLOT: usize = 16 * PAGE;
/// The fewest chunks a disk may have.
const MIN_CHUNKS: u32 = 16;

const RAW: u8 = 0;
const LZ4: u8 = 1;

/// One slot of the database's file, decoded.
struct MetaSlot {
    data: Vec<u8>,
    dirty: bool,
    used: u64,
}

/// The disk, with the part of the database's file held in memory.
pub(crate) struct Slots<D> {
    device: D,
    geometry: Geometry,
    /// Bytes of file data a chunk holds.
    slot_bytes: usize,
    /// Bytes of the database's file a chunk holds.
    meta_bytes: usize,
    formatted: bool,
    /// Length of the database's file.
    db_len: u64,
    superblock_dirty: bool,
    /// The lowest chunk a pack uses: the database's file stays below it.
    pack_floor: u32,
    meta: HashMap<u32, MetaSlot>,
    meta_capacity: usize,
    clock: u64,
    /// Slots of the database's file at or past this were never stored, so
    /// they hold zeros without asking.
    stored_slots: u32,
}

impl<D: Chunks> Slots<D> {
    /// Read the superblock of the disk on `device`, if it has one.
    pub(crate) fn open(device: D, meta_cache_bytes: usize) -> Result<Self> {
        let geometry = device.geometry();
        let slot_bytes = (geometry.chunk_max as usize).saturating_sub(1) / PAGE * PAGE;
        if slot_bytes < MIN_SLOT || geometry.chunk_count < MIN_CHUNKS {
            return Err(Errno::BadDisk);
        }
        let meta_bytes = slot_bytes.min(META_SLOT);
        let mut slots = Self {
            device,
            geometry,
            slot_bytes,
            meta_bytes,
            formatted: false,
            db_len: 0,
            superblock_dirty: false,
            pack_floor: geometry.chunk_count,
            meta: HashMap::new(),
            meta_capacity: (meta_cache_bytes / meta_bytes).max(4),
            clock: 0,
            stored_slots: 0,
        };
        let Some(stored) = slots.device.get(SUPERBLOCK)? else {
            return Ok(slots);
        };
        let block = decode(&stored, SUPERBLOCK_LEN).map_err(|_| Errno::BadDisk)?;
        if block.len() != SUPERBLOCK_LEN || &block[..4] != MAGIC {
            return Err(Errno::BadDisk);
        }
        let field = |at: usize| {
            u32::from_le_bytes([block[at], block[at + 1], block[at + 2], block[at + 3]])
        };
        let db_len = u64::from(field(16)) | u64::from(field(20)) << 32;
        // A disk written by a newer version, with another chunk size, or
        // cut short is not one this can mount.
        let meta_bytes = field(12) as usize;
        if field(4) != VERSION
            || field(8) as usize != slot_bytes
            || meta_bytes < PAGE
            || meta_bytes > slot_bytes
            || !meta_bytes.is_multiple_of(PAGE)
            || db_len > u64::from(geometry.chunk_count - 1) * meta_bytes as u64
        {
            return Err(Errno::BadDisk);
        }
        slots.formatted = true;
        slots.meta_bytes = meta_bytes;
        slots.meta_capacity = (meta_cache_bytes / meta_bytes).max(4);
        slots.db_len = db_len;
        slots.stored_slots = db_len.div_ceil(meta_bytes as u64) as u32;
        Ok(slots)
    }

    /// Start an empty filesystem: a superblock and no database yet.
    pub(crate) fn format(&mut self) {
        self.formatted = true;
        self.db_len = 0;
        self.superblock_dirty = true;
    }

    pub(crate) fn formatted(&self) -> bool {
        self.formatted
    }

    pub(crate) fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// Bytes of file data one chunk holds.
    pub(crate) fn slot_bytes(&self) -> usize {
        self.slot_bytes
    }

    /// Chunks the database's file covers, the superblock included.
    pub(crate) fn meta_chunks(&self) -> u32 {
        1 + self.db_len.div_ceil(self.meta_bytes as u64) as u32
    }

    /// Packs use chunks from `floor` up: the database's file may not reach
    /// them.
    pub(crate) fn set_pack_floor(&mut self, floor: u32) {
        self.pack_floor = floor;
    }

    /// The lowest chunk a pack uses.
    pub(crate) fn pack_floor(&self) -> u32 {
        self.pack_floor
    }

    /// Bytes of the database's file one chunk holds.
    #[cfg(test)]
    fn meta_bytes(&self) -> usize {
        self.meta_bytes
    }

    pub(crate) fn into_device(self) -> D {
        self.device
    }

    /// The slot of the database's file at `index`, read from the disk
    /// unless it is in memory or `overwrite`: then the caller replaces all of
    /// it.
    fn meta_slot(&mut self, index: u32, overwrite: bool) -> Result<&mut MetaSlot> {
        self.clock += 1;
        if !self.meta.contains_key(&index) {
            let data = if overwrite || index >= self.stored_slots {
                vec![0; self.meta_bytes]
            } else {
                match self.device.get(SUPERBLOCK + 1 + index)? {
                    Some(stored) => {
                        let data = decode(&stored, self.meta_bytes)?;
                        if data.len() != self.meta_bytes {
                            return Err(Errno::Io);
                        }
                        data
                    }
                    None => vec![0; self.meta_bytes],
                }
            };
            self.evict(index)?;
            self.meta.insert(
                index,
                MetaSlot {
                    data,
                    dirty: false,
                    used: 0,
                },
            );
        }
        let clock = self.clock;
        let slot = self.meta.get_mut(&index).ok_or(Errno::Io)?;
        slot.used = clock;
        Ok(slot)
    }

    /// Make room for one more slot: the least recently used goes, written
    /// back first if it changed.
    fn evict(&mut self, keep: u32) -> Result<()> {
        while self.meta.len() >= self.meta_capacity {
            let Some(oldest) = self
                .meta
                .iter()
                .filter(|(index, _)| **index != keep)
                .min_by_key(|(_, slot)| slot.used)
                .map(|(index, _)| *index)
            else {
                return Ok(());
            };
            if let Some(slot) = self.meta.remove(&oldest)
                && slot.dirty
            {
                self.store_meta(oldest, &slot.data)?;
            }
        }
        Ok(())
    }

    /// Store a slot of the database's file. One holding only zeros is not
    /// stored at all.
    fn store_meta(&mut self, index: u32, data: &[u8]) -> Result<()> {
        let chunk = SUPERBLOCK + 1 + index;
        if data.iter().all(|b| *b == 0) {
            if index < self.stored_slots {
                self.device.discard(chunk, 1)?;
            }
        } else {
            self.device.put(chunk, &encode(data))?;
            self.stored_slots = self.stored_slots.max(index + 1);
        }
        Ok(())
    }

    fn file_read(&mut self, offset: u64, out: &mut [u8]) -> Result<()> {
        if offset
            .checked_add(out.len() as u64)
            .is_none_or(|end| end > self.db_len)
        {
            return Err(Errno::Io);
        }
        let size = self.meta_bytes as u64;
        let (mut offset, mut done) = (offset, 0);
        while done < out.len() {
            let within = (offset % size) as usize;
            let n = (self.meta_bytes - within).min(out.len() - done);
            let slot = self.meta_slot((offset / size) as u32, false)?;
            out[done..done + n].copy_from_slice(&slot.data[within..within + n]);
            done += n;
            offset += n as u64;
        }
        Ok(())
    }

    fn file_write(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > self.db_len)
        {
            return Err(Errno::Io);
        }
        let size = self.meta_bytes as u64;
        let (mut offset, mut done) = (offset, 0);
        while done < data.len() {
            let within = (offset % size) as usize;
            let n = (self.meta_bytes - within).min(data.len() - done);
            let slot = self.meta_slot((offset / size) as u32, n == self.meta_bytes)?;
            slot.data[within..within + n].copy_from_slice(&data[done..done + n]);
            slot.dirty = true;
            done += n;
            offset += n as u64;
        }
        Ok(())
    }

    fn file_set_len(&mut self, len: u64) -> Result<()> {
        let size = self.meta_bytes as u64;
        let slots = u32::try_from(len.div_ceil(size)).map_err(|_| Errno::NoSpace)?;
        if slots
            .checked_add(1)
            .is_none_or(|chunks| chunks > self.pack_floor)
        {
            return Err(Errno::NoSpace);
        }
        if len < self.db_len {
            // What is past the new end is gone, and reads as zeros if the
            // file grows again.
            self.meta.retain(|index, _| *index < slots);
            if self.stored_slots > slots {
                self.device
                    .discard(SUPERBLOCK + 1 + slots, self.stored_slots - slots)?;
                self.stored_slots = slots;
            }
            let within = (len % size) as usize;
            if within != 0 {
                let slot = self.meta_slot(slots - 1, false)?;
                if slot.data[within..].iter().any(|b| *b != 0) {
                    slot.data[within..].fill(0);
                    slot.dirty = true;
                }
            }
        }
        if len != self.db_len {
            self.db_len = len;
            self.superblock_dirty = true;
        }
        Ok(())
    }

    /// Write what changed of the database's file, and the superblock, to the
    /// disk.
    pub(crate) fn store_changes(&mut self) -> Result<()> {
        let mut dirty: Vec<u32> = self
            .meta
            .iter()
            .filter(|(_, slot)| slot.dirty)
            .map(|(index, _)| *index)
            .collect();
        dirty.sort_unstable();
        for index in dirty {
            let Some(slot) = self.meta.get_mut(&index) else {
                continue;
            };
            slot.dirty = false;
            let data = std::mem::take(&mut slot.data);
            let stored = self.store_meta(index, &data);
            if let Some(slot) = self.meta.get_mut(&index) {
                slot.data = data;
            }
            stored?;
        }
        if self.superblock_dirty {
            let mut block = Vec::with_capacity(SUPERBLOCK_LEN);
            block.extend_from_slice(MAGIC);
            block.extend_from_slice(&VERSION.to_le_bytes());
            block.extend_from_slice(&(self.slot_bytes as u32).to_le_bytes());
            block.extend_from_slice(&(self.meta_bytes as u32).to_le_bytes());
            block.extend_from_slice(&self.db_len.to_le_bytes());
            let mut stored = vec![RAW];
            stored.extend_from_slice(&block);
            self.device.put(SUPERBLOCK, &stored)?;
            self.superblock_dirty = false;
        }
        Ok(())
    }

    /// Tell the disk that what was written is a consistent state.
    pub(crate) fn flush(&mut self) -> Result<()> {
        Ok(self.device.flush()?)
    }

    /// The pack in chunk `chunk`.
    pub(crate) fn read_pack(&mut self, chunk: u32) -> Result<Vec<u8>> {
        // A pack something refers to is always there.
        let stored = self.device.get(chunk)?.ok_or(Errno::Io)?;
        decode(&stored, self.slot_bytes)
    }

    pub(crate) fn write_pack(&mut self, chunk: u32, data: &[u8]) -> Result<()> {
        Ok(self.device.put(chunk, &encode(data))?)
    }

    pub(crate) fn discard_pack(&mut self, chunk: u32) -> Result<()> {
        Ok(self.device.discard(chunk, 1)?)
    }
}

/// A chunk as stored: a byte naming the encoding, then LZ4 if that is
/// smaller, or the bytes as they are.
fn encode(data: &[u8]) -> Vec<u8> {
    let compressed = lz4_flex::block::compress(data);
    let mut out = Vec::with_capacity(5 + compressed.len().min(data.len()));
    if compressed.len() + 4 < data.len() {
        out.push(LZ4);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&compressed);
    } else {
        out.push(RAW);
        out.extend_from_slice(data);
    }
    out
}

/// What a stored chunk holds, which is at most `limit` bytes.
fn decode(stored: &[u8], limit: usize) -> Result<Vec<u8>> {
    match stored.split_first() {
        Some((&RAW, data)) if data.len() <= limit => Ok(data.to_vec()),
        Some((&LZ4, rest)) if rest.len() >= 4 => {
            let len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            if len > limit {
                return Err(Errno::Io);
            }
            let data = lz4_flex::block::decompress(&rest[4..], len).map_err(|_| Errno::Io)?;
            if data.len() != len {
                return Err(Errno::Io);
            }
            Ok(data)
        }
        _ => Err(Errno::Io),
    }
}

/// The disk, shared between the filesystem and the database, which reads
/// and writes its file through [`MetaFile`].
pub(crate) struct Shared<D>(Arc<Mutex<Slots<D>>>);

impl<D> Clone for Shared<D> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<D: Chunks> Shared<D> {
    pub(crate) fn new(slots: Slots<D>) -> Self {
        Self(Arc::new(Mutex::new(slots)))
    }

    /// The disk. Never held across a call into the database, which takes
    /// it itself.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Slots<D>> {
        // Every update leaves the slots consistent before it can fail.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The disk itself, once nothing else holds it.
    pub(crate) fn into_slots(self) -> Option<Slots<D>> {
        let mutex = Arc::try_unwrap(self.0).ok()?;
        Some(mutex.into_inner().unwrap_or_else(|e| e.into_inner()))
    }
}

/// The database's file: the bytes of the chunks after the superblock.
pub(crate) struct MetaFile<D>(pub(crate) Shared<D>);

impl<D> std::fmt::Debug for MetaFile<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MetaFile")
    }
}

fn backend(e: Errno) -> BackendError {
    BackendError::Other(Box::new(e))
}

impl<D: Chunks + Send + 'static> StorageBackend for MetaFile<D> {
    fn len(&self) -> std::result::Result<u64, BackendError> {
        Ok(self.0.lock().db_len)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> std::result::Result<(), BackendError> {
        self.0.lock().file_read(offset, out).map_err(backend)
    }

    fn set_len(&self, len: u64) -> std::result::Result<(), BackendError> {
        self.0.lock().file_set_len(len).map_err(backend)
    }

    fn sync_data(&self) -> std::result::Result<(), BackendError> {
        // Nothing reaches the disk as a version before the filesystem's own
        // sync, which writes everything and then flushes.
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> std::result::Result<(), BackendError> {
        self.0.lock().file_write(offset, data).map_err(backend)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::device::MemoryChunks;

    const GEOMETRY: Geometry = Geometry {
        chunk_max: 4 * PAGE as u32 + 1,
        chunk_count: 64,
    };

    #[test]
    fn chunks_round_trip_through_their_encoding() {
        let zeros = vec![0u8; 5000];
        let stored = encode(&zeros);
        assert_eq!(stored[0], LZ4);
        assert!(stored.len() < 100);
        assert_eq!(decode(&stored, 5000).unwrap(), zeros);

        // Bytes that don't compress are stored as they are.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let noise: Vec<u8> = (0..5000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let stored = encode(&noise);
        assert_eq!((stored[0], stored.len()), (RAW, 5001));
        assert_eq!(decode(&stored, 5000).unwrap(), noise);

        // Nothing longer than the caller allows, and nothing malformed.
        assert_eq!(decode(&stored, 4999), Err(Errno::Io));
        assert_eq!(decode(&encode(&zeros), 4999), Err(Errno::Io));
        assert_eq!(decode(&[], 10), Err(Errno::Io));
        assert_eq!(decode(&[7, 1, 2], 10), Err(Errno::Io));
        assert_eq!(decode(&[LZ4, 1, 0], 10), Err(Errno::Io));
        let mut cut = encode(&zeros);
        cut.truncate(cut.len() - 1);
        assert_eq!(decode(&cut, 5000), Err(Errno::Io));
    }

    /// Disks outlive eryx versions: a chunk lz4_flex 0.14 compressed.
    #[test]
    fn a_chunk_an_older_lz4_flex_wrote_still_reads() {
        let mut stored = vec![LZ4, 136, 0, 0, 0, 255, 2];
        stored.extend_from_slice(b"eryx disk chunk, ");
        stored.extend_from_slice(&[17, 0, 94, 96]);
        stored.extend_from_slice(b"hunk, ");
        assert_eq!(
            decode(&stored, 136).unwrap(),
            b"eryx disk chunk, ".repeat(8)
        );
    }

    #[test]
    fn the_file_reads_back_what_was_written_across_slots_and_evictions() {
        let mut slots = Slots::open(MemoryChunks::new(GEOMETRY), 0).unwrap();
        assert!(!slots.formatted());
        slots.format();
        let size = slots.meta_bytes() as u64;
        slots.file_set_len(10 * size).unwrap();

        // More slots than the cache holds (4), written across boundaries.
        let data: Vec<u8> = (0..(9 * size) as u32).map(|i| (i % 251) as u8).collect();
        slots.file_write(size / 2, &data).unwrap();
        let mut back = vec![0u8; data.len()];
        slots.file_read(size / 2, &mut back).unwrap();
        assert_eq!(back, data);
        let mut head = vec![1u8; (size / 2) as usize];
        slots.file_read(0, &mut head).unwrap();
        assert!(head.iter().all(|b| *b == 0));

        // Past the end is refused.
        assert_eq!(slots.file_read(10 * size - 1, &mut [0; 2]), Err(Errno::Io));
        assert_eq!(slots.file_write(10 * size, &[1]), Err(Errno::Io));

        // Stored, a second mount finds the same bytes.
        slots.store_changes().unwrap();
        slots.flush().unwrap();
        let device = slots.into_device();
        let mut slots = Slots::open(device, 0).unwrap();
        assert!(slots.formatted());
        assert_eq!(slots.meta_chunks(), 11);
        let mut back = vec![0u8; data.len()];
        slots.file_read(size / 2, &mut back).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn shrinking_the_file_gives_its_chunks_back() {
        let mut slots = Slots::open(MemoryChunks::new(GEOMETRY), 1 << 20).unwrap();
        slots.format();
        let size = slots.meta_bytes() as u64;
        slots.file_set_len(6 * size).unwrap();
        slots
            .file_write(0, &vec![7u8; (6 * size) as usize])
            .unwrap();
        slots.store_changes().unwrap();
        assert_eq!(slots.device.live_chunks(), 7);

        slots.file_set_len(2 * size + 100).unwrap();
        slots.store_changes().unwrap();
        assert_eq!(slots.device.live_chunks(), 4);

        // Grown again, what was cut off reads as zeros.
        slots.file_set_len(6 * size).unwrap();
        let mut back = vec![1u8; (4 * size) as usize - 100];
        slots.file_read(2 * size + 100, &mut back).unwrap();
        assert!(back.iter().all(|b| *b == 0));
        let mut kept = vec![0u8; 100];
        slots.file_read(2 * size, &mut kept).unwrap();
        assert!(kept.iter().all(|b| *b == 7));

        // A slot of zeros is not stored at all.
        slots.file_write(0, &vec![0u8; size as usize]).unwrap();
        slots.store_changes().unwrap();
        assert_eq!(slots.device.live_chunks(), 3);
    }

    #[test]
    fn the_file_cannot_grow_into_the_packs() {
        let mut slots = Slots::open(MemoryChunks::new(GEOMETRY), 1 << 20).unwrap();
        slots.format();
        let size = slots.meta_bytes() as u64;
        slots.set_pack_floor(10);
        slots.file_set_len(9 * size).unwrap();
        assert_eq!(slots.file_set_len(9 * size + 1), Err(Errno::NoSpace));
        assert_eq!(slots.file_set_len(u64::MAX), Err(Errno::NoSpace));
    }

    #[test]
    fn a_disk_that_is_not_this_filesystem_is_refused() {
        let tiny = Geometry {
            chunk_max: 4096,
            chunk_count: 64,
        };
        assert!(matches!(
            Slots::open(MemoryChunks::new(tiny), 0),
            Err(Errno::BadDisk)
        ));
        let few = Geometry {
            chunk_count: 8,
            ..GEOMETRY
        };
        assert!(matches!(
            Slots::open(MemoryChunks::new(few), 0),
            Err(Errno::BadDisk)
        ));

        let mut slots = Slots::open(MemoryChunks::new(GEOMETRY), 0).unwrap();
        slots.format();
        slots.store_changes().unwrap();
        let good = slots.into_device();
        let stored = good.chunks()[0].clone().unwrap();

        let reopen = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut device = good.clone();
            let mut stored = stored.clone();
            change(&mut stored);
            device.put(0, &stored).unwrap();
            Slots::open(device, 0).map(|_| ())
        };
        assert_eq!(reopen(&|_| {}), Ok(()));
        assert_eq!(reopen(&|s| s[1] = b'X'), Err(Errno::BadDisk));
        // A newer version, another slot size, a slot of the database's file
        // that is no whole number of pages, a file longer than the disk.
        assert_eq!(reopen(&|s| s[5] = 2), Err(Errno::BadDisk));
        assert_eq!(reopen(&|s| s[9] = 9), Err(Errno::BadDisk));
        assert_eq!(reopen(&|s| s[13] = 1), Err(Errno::BadDisk));
        assert_eq!(reopen(&|s| s[14] = 0x80), Err(Errno::BadDisk));
        assert_eq!(reopen(&|s| s[24] = 0xff), Err(Errno::BadDisk));
        assert_eq!(reopen(&|s| s.truncate(10)), Err(Errno::BadDisk));

        // The same disk attached with another chunk size.
        let mut other = MemoryChunks::new(Geometry {
            chunk_max: 8 * PAGE as u32 + 1,
            chunk_count: 64,
        });
        other.put(0, &stored).unwrap();
        assert!(matches!(Slots::open(other, 0), Err(Errno::BadDisk)));
    }
}
