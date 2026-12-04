//! A volume as what a filesystem guest keeps its files in: `eryx:volume/device`
//! for any [`Device`].

use std::marker::PhantomData;

use bytes::Bytes;
use eryx_volume::{Device, DeviceError};
use wasmtime::component::{HasData, Linker};

use crate::guest_fs::{GuestFsBacking, GuestFsState};

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit-volume",
        world: "on-volume",
        imports: { default: async },
    });
}

use bindings::eryx::volume::device;

/// A guest on a device is offered that device, and nothing else.
impl<D: Device + 'static> GuestFsBacking for D {
    fn add_to_linker(linker: &mut Linker<GuestFsState<Self>>) -> wasmtime::Result<()> {
        device::add_to_linker::<_, Attached<D>>(linker, |state| Host(state.backing()))
    }
}

/// The device a guest's calls go to.
struct Host<'a, D>(&'a mut D);

/// Says that a guest's calls are served by a [`Host`].
struct Attached<D>(PhantomData<D>);

impl<D: 'static> HasData for Attached<D> {
    type Data<'a> = Host<'a, D>;
}

fn error(e: DeviceError) -> device::Error {
    match e {
        DeviceError::OutOfRange => device::Error::OutOfRange,
        DeviceError::TooLarge => device::Error::TooLarge,
        DeviceError::ReadOnly => device::Error::ReadOnly,
        DeviceError::NoSpace => device::Error::NoSpace,
        DeviceError::Failed => device::Error::Failed,
    }
}

// Everything the guest passes here is a number, which the device checks
// against its geometry, or bytes, which go to the device as they are.
impl<D: Device> device::Host for Host<'_, D> {
    async fn get_geometry(&mut self) -> device::Geometry {
        let geometry = self.0.geometry();
        device::Geometry {
            chunk_max: geometry.chunk_max,
            chunk_count: geometry.chunk_count,
        }
    }

    async fn get(&mut self, index: u32) -> Result<Option<Vec<u8>>, device::Error> {
        let chunk = self.0.get(index).await;
        chunk
            .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
            .map_err(error)
    }

    async fn put(&mut self, index: u32, data: Vec<u8>) -> Result<(), device::Error> {
        self.0.put(index, Bytes::from(data)).await.map_err(error)
    }

    async fn discard(&mut self, first: u32, count: u32) -> Result<(), device::Error> {
        self.0.discard(first, count).await.map_err(error)
    }

    async fn flush(&mut self) -> Result<(), device::Error> {
        self.0.flush().await.map_err(error)
    }
}
