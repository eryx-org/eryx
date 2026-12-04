//! The storage interface a sandbox gets.

use bytes::Bytes;

/// Most bytes one chunk may hold, and how many chunks the volume has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Most bytes one chunk may hold.
    pub chunk_max: u32,
    /// Chunks in the volume: indexes run from 0 to one less.
    pub chunk_count: u32,
}

impl Geometry {
    /// `first..first + count` as indexes, if they are all in the volume.
    pub(crate) fn range(
        &self,
        first: u32,
        count: u32,
    ) -> Result<std::ops::Range<u32>, DeviceError> {
        match first.checked_add(count) {
            Some(end) if end <= self.chunk_count => Ok(first..end),
            _ => Err(DeviceError::OutOfRange),
        }
    }
}

/// Why a device refused a call. Carries nothing of what was stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeviceError {
    /// The index is not in the volume.
    #[error("chunk index out of range")]
    OutOfRange,
    /// More bytes than a chunk may hold.
    #[error("chunk too large")]
    TooLarge,
    /// The device was attached read-only.
    #[error("the volume is read-only")]
    ReadOnly,
    /// The volume may not hold more.
    #[error("no space left in the volume")]
    NoSpace,
    /// The storage behind the device failed.
    #[error("the volume's storage failed")]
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

/// A device kept in memory, for tests and scratch space. Never stored
/// anywhere.
#[derive(Debug)]
pub struct MemoryDevice {
    geometry: Geometry,
    chunks: Vec<Option<Bytes>>,
    read_only: bool,
}

impl MemoryDevice {
    /// An empty device.
    #[must_use]
    pub fn new(geometry: Geometry) -> Self {
        Self {
            geometry,
            chunks: vec![None; geometry.chunk_count as usize],
            read_only: false,
        }
    }

    /// Refuse `put` and `discard` from now on.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// How many chunks hold something.
    #[must_use]
    pub fn live_chunks(&self) -> usize {
        self.chunks.iter().flatten().count()
    }
}

#[async_trait::async_trait]
impl Device for MemoryDevice {
    fn geometry(&self) -> Geometry {
        self.geometry
    }

    async fn get(&mut self, index: u32) -> Result<Option<Bytes>, DeviceError> {
        self.chunks
            .get(index as usize)
            .cloned()
            .ok_or(DeviceError::OutOfRange)
    }

    async fn put(&mut self, index: u32, data: Bytes) -> Result<(), DeviceError> {
        if self.read_only {
            return Err(DeviceError::ReadOnly);
        }
        if data.len() > self.geometry.chunk_max as usize {
            return Err(DeviceError::TooLarge);
        }
        let slot = self
            .chunks
            .get_mut(index as usize)
            .ok_or(DeviceError::OutOfRange)?;
        *slot = (!data.is_empty()).then_some(data);
        Ok(())
    }

    async fn discard(&mut self, first: u32, count: u32) -> Result<(), DeviceError> {
        if self.read_only {
            return Err(DeviceError::ReadOnly);
        }
        for index in self.geometry.range(first, count)? {
            self.chunks[index as usize] = None;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_device_holds_chunks_within_its_geometry() {
        let mut device = MemoryDevice::new(Geometry {
            chunk_max: 4,
            chunk_count: 3,
        });
        assert_eq!(device.get(2).await.unwrap(), None);
        device.put(2, Bytes::from_static(b"abcd")).await.unwrap();
        assert_eq!(device.get(2).await.unwrap().unwrap(), &b"abcd"[..]);

        assert_eq!(device.get(3).await, Err(DeviceError::OutOfRange));
        assert_eq!(
            device.put(3, Bytes::from_static(b"a")).await,
            Err(DeviceError::OutOfRange)
        );
        assert_eq!(
            device.put(0, Bytes::from_static(b"abcde")).await,
            Err(DeviceError::TooLarge)
        );
        assert_eq!(device.discard(2, 2).await, Err(DeviceError::OutOfRange));
        assert_eq!(
            device.discard(u32::MAX, 2).await,
            Err(DeviceError::OutOfRange)
        );

        // No bytes is no chunk.
        device.put(2, Bytes::new()).await.unwrap();
        assert_eq!(device.get(2).await.unwrap(), None);

        device.put(1, Bytes::from_static(b"x")).await.unwrap();
        device.discard(0, 3).await.unwrap();
        assert_eq!(device.live_chunks(), 0);

        device.set_read_only(true);
        assert_eq!(
            device.put(0, Bytes::from_static(b"a")).await,
            Err(DeviceError::ReadOnly)
        );
        assert_eq!(device.discard(0, 1).await, Err(DeviceError::ReadOnly));
        device.flush().await.unwrap();
    }
}
