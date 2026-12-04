//! The filesystem a sandbox keeps on a volume.
//!
//! A volume is a numbered array of opaque chunks ([`Chunks`]). This crate is
//! everything that knows what the chunks mean: paths, directories, inodes,
//! links, the layout on the volume and the encoding of each chunk. It is
//! meant to run inside the sandbox, so that nothing outside ever interprets
//! bytes a sandbox wrote.
//!
//! # Layout
//!
//! - Chunk 0 is the superblock.
//! - Names and inodes are in a [redb](https://www.redb.org) database whose
//!   file is laid over the chunks that follow. It holds no file data, so a
//!   listing or a `stat` of a whole tree reads a few chunks.
//! - File data is in *packs*: chunks filled from the top of the volume down,
//!   each holding the bytes of as many files as fit, in the order they were
//!   written. A file is a list of extents into packs.
//!
//! The volume commits a run's writes as one version or not at all, so there
//! is no journal and no ordering of writes to get right: [`Fs::sync`] writes
//! everything and then tells the volume the state is consistent.
#![forbid(unsafe_code)]

mod check;
mod device;
mod error;
mod fs;
mod schema;
mod slots;

pub use device::{ChunkError, ChunkStats, Chunks, Geometry, MemoryChunks};
pub use error::{Errno, Result};
pub use fs::{Fs, Options, Usage};
pub use schema::{Attr, Entry, Ino, Kind, NAME_MAX, PATH_MAX, ROOT};
