//! The storage interface a sandbox gets: [`Device`], whose trait is
//! eryx-vfs's (the router that serves it to the guest), and a device in memory.

use bytes::Bytes;

pub use eryx_vfs::disk::{Device, DeviceError, Geometry};

/// `first..first + count` as indexes, if they are all in the disk.
pub(crate) fn range(
    geometry: &Geometry,
    first: u32,
    count: u32,
) -> Result<std::ops::Range<u32>, DeviceError> {
    match first.checked_add(count) {
        Some(end) if end <= geometry.chunk_count => Ok(first..end),
        _ => Err(DeviceError::OutOfRange),
    }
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
        for index in range(&self.geometry, first, count)? {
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
