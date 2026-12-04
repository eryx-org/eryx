//! What the filesystem is stored in.

/// Most bytes one chunk may hold, and how many chunks the volume has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Most bytes one chunk may hold.
    pub chunk_max: u32,
    /// Chunks in the volume: indexes run from 0 to one less.
    pub chunk_count: u32,
}

/// Why the volume refused a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkError {
    /// The index is not in the volume.
    OutOfRange,
    /// More bytes than a chunk may hold.
    TooLarge,
    /// The volume was attached read-only.
    ReadOnly,
    /// The volume may not hold more.
    NoSpace,
    /// The storage behind the volume failed.
    Failed,
}

/// A volume: a numbered array of chunks, each some bytes of at most
/// [`Geometry::chunk_max`]. This is everything the filesystem asks of the
/// world outside the sandbox, apart from the time.
///
/// What is in a chunk is this crate's business alone: whoever stores the
/// chunks sees bytes of some length.
pub trait Chunks {
    /// Most bytes a chunk may hold, and how many chunks there are.
    fn geometry(&self) -> Geometry;

    /// The chunk at `index`; `None` if it was never written or was
    /// discarded.
    ///
    /// # Errors
    ///
    /// If the index is out of range or the storage failed.
    fn get(&mut self, index: u32) -> Result<Option<Vec<u8>>, ChunkError>;

    /// Replace the chunk at `index`.
    ///
    /// # Errors
    ///
    /// If the index is out of range, the chunk is too large, the volume is
    /// read-only or full, or the storage failed.
    fn put(&mut self, index: u32, data: &[u8]) -> Result<(), ChunkError>;

    /// Nothing in chunks `first..first + count` is used any more.
    ///
    /// # Errors
    ///
    /// If the range is not in the volume, the volume is read-only, or the
    /// storage failed.
    fn discard(&mut self, first: u32, count: u32) -> Result<(), ChunkError>;

    /// The chunks written so far are a consistent state: one that may become
    /// the volume's next version.
    ///
    /// # Errors
    ///
    /// If what was written could not be stored.
    fn flush(&mut self) -> Result<(), ChunkError>;
}

/// What a [`MemoryChunks`] was asked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChunkStats {
    /// Chunks read.
    pub gets: u64,
    /// Chunks written.
    pub puts: u64,
    /// Bytes in those writes.
    pub put_bytes: u64,
    /// Chunk indexes discarded.
    pub discards: u64,
    /// Flushes.
    pub flushes: u64,
}

/// A volume in memory, for tests and tools.
///
/// Like a real volume it keeps two states: what was written, and what was
/// there at the last flush. [`at_last_flush`](Self::at_last_flush) is the
/// volume a run that stopped without warning would leave.
#[derive(Debug, Clone)]
pub struct MemoryChunks {
    geometry: Geometry,
    chunks: Vec<Option<Vec<u8>>>,
    flushed: Vec<Option<Vec<u8>>>,
    read_only: bool,
    stats: ChunkStats,
    /// Indexes read and written since the counts were last reset.
    read: std::collections::BTreeSet<u32>,
    written: std::collections::BTreeSet<u32>,
}

impl MemoryChunks {
    /// An empty volume.
    #[must_use]
    pub fn new(geometry: Geometry) -> Self {
        let chunks = vec![None; geometry.chunk_count as usize];
        Self {
            geometry,
            flushed: chunks.clone(),
            chunks,
            read_only: false,
            stats: ChunkStats::default(),
            read: Default::default(),
            written: Default::default(),
        }
    }

    /// Refuse writes from now on.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// The volume as of the last flush: what is left if the run ends here
    /// without one.
    #[must_use]
    pub fn at_last_flush(&self) -> Self {
        let mut volume = Self::new(self.geometry);
        volume.chunks = self.flushed.clone();
        volume.flushed = self.flushed.clone();
        volume
    }

    /// Whether anything was written since the last flush.
    #[must_use]
    pub fn changed_since_flush(&self) -> bool {
        self.chunks != self.flushed
    }

    /// How many chunks hold something.
    #[must_use]
    pub fn live_chunks(&self) -> usize {
        self.chunks.iter().flatten().count()
    }

    /// Bytes held, as stored.
    #[must_use]
    pub fn stored_bytes(&self) -> u64 {
        self.chunks.iter().flatten().map(|c| c.len() as u64).sum()
    }

    /// The chunks as stored, for comparing two volumes.
    #[must_use]
    pub fn chunks(&self) -> &[Option<Vec<u8>>] {
        &self.chunks
    }

    /// What the volume was asked since it was made or the counts were reset.
    #[must_use]
    pub fn stats(&self) -> ChunkStats {
        self.stats
    }

    /// How many distinct chunks were read and written since the counts were
    /// reset.
    #[must_use]
    pub fn touched(&self) -> (usize, usize) {
        (self.read.len(), self.written.len())
    }

    /// Start counting again.
    pub fn reset_stats(&mut self) {
        self.stats = ChunkStats::default();
        self.read.clear();
        self.written.clear();
    }

    fn check(&self, first: u32, count: u32) -> Result<std::ops::Range<usize>, ChunkError> {
        match first.checked_add(count) {
            Some(end) if end <= self.geometry.chunk_count => Ok(first as usize..end as usize),
            _ => Err(ChunkError::OutOfRange),
        }
    }
}

impl Chunks for MemoryChunks {
    fn geometry(&self) -> Geometry {
        self.geometry
    }

    fn get(&mut self, index: u32) -> Result<Option<Vec<u8>>, ChunkError> {
        let at = self.check(index, 1)?.start;
        self.stats.gets += 1;
        self.read.insert(index);
        Ok(self.chunks[at].clone())
    }

    fn put(&mut self, index: u32, data: &[u8]) -> Result<(), ChunkError> {
        if self.read_only {
            return Err(ChunkError::ReadOnly);
        }
        let at = self.check(index, 1)?.start;
        if data.len() > self.geometry.chunk_max as usize {
            return Err(ChunkError::TooLarge);
        }
        self.stats.puts += 1;
        self.stats.put_bytes += data.len() as u64;
        self.written.insert(index);
        self.chunks[at] = (!data.is_empty()).then(|| data.to_vec());
        Ok(())
    }

    fn discard(&mut self, first: u32, count: u32) -> Result<(), ChunkError> {
        if self.read_only {
            return Err(ChunkError::ReadOnly);
        }
        let range = self.check(first, count)?;
        self.stats.discards += u64::from(count);
        for chunk in &mut self.chunks[range] {
            *chunk = None;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ChunkError> {
        self.stats.flushes += 1;
        if !self.read_only {
            self.flushed = self.chunks.clone();
        }
        Ok(())
    }
}
