//! What a filesystem guest is kept on: a disk's device, the host's side of
//! the guest's `eryx:disk/device` import (`wit-disk`).
//!
//! The trait is here, with the router that serves it to the guest, so that
//! eryx-vfs needs no particular disk. `eryx-disk` implements it.

use bytes::Bytes;

/// Most bytes one chunk may hold, and how many chunks the disk has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Most bytes one chunk may hold.
    pub chunk_max: u32,
    /// Chunks in the disk: indexes run from 0 to one less.
    pub chunk_count: u32,
}

/// Why a device refused a call. Carries nothing of what was stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeviceError {
    /// The index is not in the disk.
    #[error("chunk index out of range")]
    OutOfRange,
    /// More bytes than a chunk may hold.
    #[error("chunk too large")]
    TooLarge,
    /// The device was attached read-only.
    #[error("the disk is read-only")]
    ReadOnly,
    /// The disk may not hold more.
    #[error("no space left in the disk")]
    NoSpace,
    /// The storage behind the device failed.
    #[error("the disk's storage failed")]
    Failed,
}

/// A numbered array of opaque chunks: what a filesystem in the sandbox stores
/// its data in.
///
/// Everything a sandbox can influence here is an index, a count or bytes.
/// Implementations check the first two against the [`Geometry`] and never
/// look inside the third.
#[async_trait::async_trait]
pub trait Device: Send {
    /// Most bytes a chunk may hold, and how many chunks there are.
    fn geometry(&self) -> Geometry;

    /// The chunk at `index`; `None` if it was never written or was discarded.
    async fn get(&mut self, index: u32) -> Result<Option<Bytes>, DeviceError>;

    /// Replace the chunk at `index`. Storing no bytes discards the chunk.
    async fn put(&mut self, index: u32, data: Bytes) -> Result<(), DeviceError>;

    /// The sandbox uses nothing in chunks `first..first + count` any more.
    async fn discard(&mut self, first: u32, count: u32) -> Result<(), DeviceError>;

    /// The chunks written so far are a consistent state.
    async fn flush(&mut self) -> Result<(), DeviceError>;
}
