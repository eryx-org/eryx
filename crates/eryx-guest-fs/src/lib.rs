//! The filesystem guest: [`eryx_volfs`] behind the `eryx:guest-fs/filesystem`
//! interface, kept on the volume it is given as `eryx:volume/device`.
//!
//! It imports that volume (numbered chunks of bytes) and a clock, and
//! nothing else: no WASI, no host directory. Everything that knows what a
//! path or a chunk means is in here, inside the sandbox.

#![deny(unsafe_code)]

use std::sync::Mutex;

use eryx_volfs::{ChunkError, Chunks, Errno, Fs, Geometry, Ino, Kind, Options};

mod bindings {
    // The generated glue moves bytes in and out of linear memory.
    #![allow(unsafe_code, missing_docs, clippy::all)]

    wit_bindgen::generate!({
        world: "eryx:volume-fs-guest/guest",
        path: ["../eryx-vfs/wit-guest-fs", "../eryx-vfs/wit-volume", "wit"],
        // The interfaces are other packages' than the world's.
        generate_all,
    });
}

use bindings::eryx::guest_fs::clock;
use bindings::eryx::volume::device;
use bindings::exports::eryx::guest_fs::filesystem as wit;

/// The volume this guest was given.
struct Device;

fn chunk_error(e: device::Error) -> ChunkError {
    match e {
        device::Error::OutOfRange => ChunkError::OutOfRange,
        device::Error::TooLarge => ChunkError::TooLarge,
        device::Error::ReadOnly => ChunkError::ReadOnly,
        device::Error::NoSpace => ChunkError::NoSpace,
        device::Error::Failed => ChunkError::Failed,
    }
}

impl Chunks for Device {
    fn geometry(&self) -> Geometry {
        let geometry = device::get_geometry();
        Geometry {
            chunk_max: geometry.chunk_max,
            chunk_count: geometry.chunk_count,
        }
    }

    fn get(&mut self, index: u32) -> Result<Option<Vec<u8>>, ChunkError> {
        device::get(index).map_err(chunk_error)
    }

    fn put(&mut self, index: u32, data: &[u8]) -> Result<(), ChunkError> {
        device::put(index, data).map_err(chunk_error)
    }

    fn discard(&mut self, first: u32, count: u32) -> Result<(), ChunkError> {
        device::discard(first, count).map_err(chunk_error)
    }

    fn flush(&mut self) -> Result<(), ChunkError> {
        device::flush().map_err(chunk_error)
    }
}

/// The mounted filesystem. One per instance.
static MOUNTED: Mutex<Option<Fs<Device>>> = Mutex::new(None);

/// Run `f` on the mounted filesystem.
fn with<T>(f: impl FnOnce(&mut Fs<Device>) -> Result<T, Errno>) -> Result<T, wit::Errno> {
    // A panic aborts the instance, so the lock is never left poisoned.
    let mut mounted = MOUNTED.lock().unwrap_or_else(|e| e.into_inner());
    let fs = mounted.as_mut().ok_or(wit::Errno::NotMounted)?;
    f(fs).map_err(errno)
}

fn errno(e: Errno) -> wit::Errno {
    match e {
        Errno::NotFound => wit::Errno::NotFound,
        Errno::Exists => wit::Errno::Exists,
        Errno::NotDirectory => wit::Errno::NotDirectory,
        Errno::IsDirectory => wit::Errno::IsDirectory,
        Errno::NotEmpty => wit::Errno::NotEmpty,
        Errno::Invalid => wit::Errno::Invalid,
        Errno::NotPermitted => wit::Errno::NotPermitted,
        Errno::NameTooLong => wit::Errno::NameTooLong,
        Errno::Loop => wit::Errno::Loop,
        Errno::NoSpace => wit::Errno::NoSpace,
        Errno::TooBig => wit::Errno::TooBig,
        Errno::ReadOnly => wit::Errno::ReadOnly,
        Errno::Io => wit::Errno::Io,
        Errno::NotFormatted => wit::Errno::NotFormatted,
        Errno::BadVolume => wit::Errno::UnknownFormat,
    }
}

fn attr(a: eryx_volfs::Attr) -> wit::Attr {
    wit::Attr {
        node: a.ino,
        kind: match a.kind {
            Kind::File => wit::Kind::File,
            Kind::Directory => wit::Kind::Directory,
            Kind::Symlink => wit::Kind::Symlink,
        },
        mode: a.mode,
        links: a.links,
        size: a.size,
        accessed: a.accessed,
        modified: a.modified,
        changed: a.changed,
        created: a.created,
    }
}

/// Bytes the volume holds as text for the host. A name that isn't UTF-8
/// can't have come through this interface; one that got there another way is
/// shown with its bad bytes replaced.
fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

struct Guest;

impl wit::Guest for Guest {
    fn mount(read_only: bool, format: bool) -> Result<(), wit::Errno> {
        let mut mounted = MOUNTED.lock().unwrap_or_else(|e| e.into_inner());
        if mounted.is_some() {
            return Err(wit::Errno::NotMounted);
        }
        let options = Options {
            read_only,
            format,
            ..Options::default()
        };
        *mounted = Some(Fs::mount(Device, options, clock::now).map_err(errno)?);
        Ok(())
    }

    fn stat(base: Ino, path: String, follow: bool) -> Result<wit::Attr, wit::Errno> {
        with(|fs| fs.stat(base, path.as_bytes(), follow)).map(attr)
    }

    fn read(base: Ino, path: String, offset: u64, len: u32) -> Result<Vec<u8>, wit::Errno> {
        with(|fs| fs.read(base, path.as_bytes(), offset, len as usize))
    }

    fn write(
        base: Ino,
        path: String,
        offset: u64,
        data: Vec<u8>,
        create: bool,
    ) -> Result<u32, wit::Errno> {
        with(|fs| fs.write(base, path.as_bytes(), offset, &data, create)).map(|n| n as u32)
    }

    fn append(base: Ino, path: String, data: Vec<u8>, create: bool) -> Result<u64, wit::Errno> {
        with(|fs| fs.append(base, path.as_bytes(), &data, create))
    }

    fn create(
        base: Ino,
        path: String,
        mode: u32,
        exclusive: bool,
        truncate: bool,
    ) -> Result<(wit::Attr, bool), wit::Errno> {
        with(|fs| fs.create(base, path.as_bytes(), mode, exclusive, truncate))
            .map(|(a, made)| (attr(a), made))
    }

    fn replace(base: Ino, path: String, room: u64) -> Result<(), wit::Errno> {
        with(|fs| fs.replace(base, path.as_bytes(), room))
    }

    fn set_size(base: Ino, path: String, size: u64) -> Result<(), wit::Errno> {
        with(|fs| fs.set_size(base, path.as_bytes(), size))
    }

    fn set_times(
        base: Ino,
        path: String,
        follow: bool,
        accessed: Option<u64>,
        modified: Option<u64>,
    ) -> Result<(), wit::Errno> {
        with(|fs| fs.set_times(base, path.as_bytes(), follow, accessed, modified))
    }

    fn set_mode(base: Ino, path: String, mode: u32) -> Result<(), wit::Errno> {
        with(|fs| fs.set_mode(base, path.as_bytes(), mode))
    }

    fn make_directory(base: Ino, path: String, mode: u32) -> Result<wit::Attr, wit::Errno> {
        with(|fs| fs.mkdir(base, path.as_bytes(), mode)).map(attr)
    }

    fn make_symlink(target: String, base: Ino, path: String) -> Result<wit::Attr, wit::Errno> {
        with(|fs| fs.symlink(target.as_bytes(), base, path.as_bytes())).map(attr)
    }

    fn read_symlink(base: Ino, path: String) -> Result<String, wit::Errno> {
        with(|fs| fs.read_link(base, path.as_bytes())).map(text)
    }

    fn link(
        base: Ino,
        path: String,
        follow: bool,
        to_base: Ino,
        to_path: String,
    ) -> Result<(), wit::Errno> {
        with(|fs| fs.link(base, path.as_bytes(), follow, to_base, to_path.as_bytes()))
    }

    fn remove_file(base: Ino, path: String) -> Result<(), wit::Errno> {
        with(|fs| fs.remove_file(base, path.as_bytes()))
    }

    fn remove_directory(base: Ino, path: String) -> Result<(), wit::Errno> {
        with(|fs| fs.remove_dir(base, path.as_bytes()))
    }

    fn rename(base: Ino, path: String, to_base: Ino, to_path: String) -> Result<(), wit::Errno> {
        with(|fs| fs.rename(base, path.as_bytes(), to_base, to_path.as_bytes()))
    }

    fn entries(
        base: Ino,
        path: String,
        after: Option<String>,
        limit: u32,
    ) -> Result<Vec<wit::Entry>, wit::Errno> {
        let after = after.as_ref().map(String::as_bytes);
        with(|fs| fs.list(base, path.as_bytes(), after, limit as usize)).map(|entries| {
            entries
                .into_iter()
                .map(|e| wit::Entry {
                    name: text(e.name),
                    attr: attr(e.attr),
                })
                .collect()
        })
    }

    fn sync() -> Result<(), wit::Errno> {
        with(Fs::sync)
    }

    fn get_usage() -> Result<wit::Usage, wit::Errno> {
        // The interface counts in bytes; this filesystem, in chunks.
        with(Fs::usage).map(|u| wit::Usage {
            total_bytes: u.chunks.saturating_mul(u.chunk_bytes),
            free_bytes: u.free_chunks.saturating_mul(u.chunk_bytes),
            meta_bytes: u.meta_chunks.saturating_mul(u.chunk_bytes),
            used_bytes: u.live_bytes,
            dead_bytes: u.dead_bytes,
            nodes: u.inodes,
        })
    }

    fn check(data: bool) -> Result<Vec<String>, wit::Errno> {
        with(|fs| fs.check(data))
    }
}

mod exported {
    // The export glue is the other place bytes cross linear memory.
    #![allow(unsafe_code)]

    use super::{Guest, bindings};

    bindings::export!(Guest with_types_in bindings);
}
