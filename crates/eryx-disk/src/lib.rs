//! Disks: what a sandbox's filesystem stores its data in.
//!
//! A filesystem that runs inside the sandbox keeps its data in a *disk*, a
//! numbered array of chunks. This crate is the host's side of one, and holds
//! to one rule: bytes a sandbox can influence are payload. They are copied,
//! measured, hashed and stored, and never decoded, used as a name or branched
//! on. There are no paths, file names, directory listings or file metadata
//! here, because the host never has any.
//!
//! - [`Device`] is the whole storage interface a sandbox gets: `get`, `put`,
//!   `discard` and `flush` on chunk indexes.
//! - [`Disk`] is a device whose chunks are kept in an [`ObjectStore`] under
//!   the SHA-256 of their bytes. It stages writes, uploads them in the
//!   background, reads ahead, and remembers what a run read first.
//! - A version of a disk is a [`Manifest`]: for each index, the hash of its
//!   chunk or nothing. [`Disk::finish`] returns the root of the version a
//!   run produced. Which root is current is the caller's to record, and to
//!   compare and swap.
//! - A [`Layer`] is a version in a store of its own that a disk is made
//!   from: what that version names is read from there, and only what a run
//!   changes is stored in the disk's own store.
//! - [`Cache`] is a local, bounded copy of objects that can be deleted at any
//!   time.
//! - [`StorePlugin`] reaches a store through a WebAssembly component that
//!   exports `eryx:object-store/objects` (`wit/object-store.wit`), such as
//!   those for S3, Cloud Storage and Azure Blob Storage in
//!   `crates/eryx-store-plugins`. It only moves bytes: which objects, and
//!   whether what came back is what was asked for, are decided here.
//!   [`DirObjects`] keeps them in a directory.
//!
//! # Manifest format
//!
//! Other programs read manifests to find what a version needs (garbage
//! collection), so the format is fixed. All integers are little-endian.
//!
//! The root object:
//!
//! | Bytes | What |
//! | --- | --- |
//! | 4 | `EDM1` |
//! | 4 | most bytes a chunk may hold |
//! | 4 | chunks in the disk |
//! | 4 | zero |
//! | 32 each | the hash of each page, in order; all zero for a page with no chunks |
//!
//! A page covers 1,024 chunk indexes. A page object is the 32-byte hash of
//! each of its chunks in order, all zero for an index with no chunk. The last
//! page holds only the indexes the disk has.
//!
//! Every object, the root included, is stored under the SHA-256 of its bytes.

#![forbid(unsafe_code)]

mod cache;
mod device;
mod disk;
mod manifest;
mod objects;
#[cfg(feature = "plugin")]
mod plugin;

pub use cache::Cache;
pub use device::{Device, DeviceError, Geometry, MemoryDevice};
pub use disk::{Disk, DiskError, DiskOptions, Layer, Outcome, Stats, Trace};
pub use manifest::Manifest;
pub use objects::{Access, DirObjects, Hash, MemoryObjects, ObjectError, ObjectRef, ObjectStore};
#[cfg(feature = "plugin")]
pub use plugin::{PluginObjects, PluginPolicy, StorePlugin};
