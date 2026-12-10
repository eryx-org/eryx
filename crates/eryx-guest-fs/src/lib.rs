//! The filesystem guest: [`eryx_diskfs`] exported as plain `wasi:filesystem`,
//! kept on the disk it is given as `eryx:disk/device`.
//!
//! It imports that disk (numbered chunks of bytes) and the wall clock, and
//! nothing else: no WASI filesystem of its own, no host directory. The host
//! routes the sandbox's descriptors to this guest's and passes paths on
//! unread, so everything that knows what a path, an inode or a chunk means
//! is in here, inside the sandbox. What the disk's chunks are stored as, and
//! its versions, are the host's: this guest names chunks by number.
//!
//! Changes become one consistent state on the disk at `unmount`: the
//! descriptors' `sync` and `sync-data` succeed without doing anything.

#![deny(unsafe_code)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use eryx_diskfs::{Attr, ChunkError, Chunks, Errno, Fs, Geometry, Ino, Kind, Options, ROOT};

mod bindings {
    // The generated glue moves bytes in and out of linear memory.
    #![allow(unsafe_code, missing_docs, clippy::all)]

    wit_bindgen::generate!({
        world: "eryx:disk-fs-guest/guest",
        path: ["../eryx-vfs/wit-guest-fs", "../eryx-vfs/wit-disk", "wit"],
        // The interfaces are other packages' than the world's.
        generate_all,
    });
}

use bindings::eryx::disk::device;
use bindings::exports::eryx::guest_fs::mount;
use bindings::exports::wasi::filesystem::types::{
    self as fst, Advice, DescriptorBorrow, DescriptorFlags, DescriptorStat, DescriptorType,
    DirectoryEntry, ErrorCode, Filesize, MetadataHashValue, NewTimestamp, OpenFlags, PathFlags,
};
use bindings::wasi::clocks::wall_clock::{self, Datetime};
use bindings::wasi::io::streams::{InputStream, OutputStream};

/// Most bytes one `read` returns.
const READ_MAX: u64 = 1 << 20;
/// Directory entries fetched at once.
const LIST_PAGE: usize = 256;

/// The disk this guest was given.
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
/// Whether `mount` was called: an instance mounts once, so that a
/// descriptor from one mount can never reach into another.
static STARTED: AtomicBool = AtomicBool::new(false);
/// Whether the mount is read-only, for the error a change gets.
static READ_ONLY: AtomicBool = AtomicBool::new(false);

/// Run `f` on the mounted filesystem.
fn with<T>(f: impl FnOnce(&mut Fs<Device>) -> Result<T, Errno>) -> Result<T, ErrorCode> {
    // A panic aborts the instance, so the lock is never left poisoned.
    let mut mounted = MOUNTED.lock().unwrap_or_else(|e| e.into_inner());
    let fs = mounted.as_mut().ok_or(ErrorCode::BadDescriptor)?;
    f(fs).map_err(errno)
}

/// Run `f` on the mounted filesystem, for the host: its errors in words.
fn with_mounted<T>(f: impl FnOnce(&mut Fs<Device>) -> Result<T, Errno>) -> Result<T, String> {
    let mut mounted = MOUNTED.lock().unwrap_or_else(|e| e.into_inner());
    let fs = mounted.as_mut().ok_or("the filesystem is not mounted")?;
    f(fs).map_err(|e| e.to_string())
}

fn errno(e: Errno) -> ErrorCode {
    match e {
        Errno::NotFound => ErrorCode::NoEntry,
        Errno::Exists => ErrorCode::Exist,
        Errno::NotDirectory => ErrorCode::NotDirectory,
        Errno::IsDirectory => ErrorCode::IsDirectory,
        Errno::NotEmpty => ErrorCode::NotEmpty,
        Errno::Invalid => ErrorCode::Invalid,
        Errno::NotPermitted => ErrorCode::NotPermitted,
        Errno::NameTooLong => ErrorCode::NameTooLong,
        Errno::Loop => ErrorCode::Loop,
        Errno::NoSpace => ErrorCode::InsufficientSpace,
        Errno::TooBig => ErrorCode::FileTooLarge,
        Errno::ReadOnly => ErrorCode::ReadOnly,
        Errno::Io | Errno::NotFormatted | Errno::BadDisk => ErrorCode::Io,
    }
}

/// What a change through a descriptor without the right to it gets.
fn denied() -> ErrorCode {
    if READ_ONLY.load(Ordering::Relaxed) {
        ErrorCode::ReadOnly
    } else {
        ErrorCode::NotPermitted
    }
}

fn now_ns() -> u64 {
    let t = wall_clock::now();
    t.seconds
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(t.nanoseconds))
}

fn datetime(ns: u64) -> Datetime {
    Datetime {
        seconds: ns / 1_000_000_000,
        nanoseconds: (ns % 1_000_000_000) as u32,
    }
}

fn time(t: NewTimestamp) -> Option<u64> {
    match t {
        NewTimestamp::NoChange => None,
        NewTimestamp::Now => Some(now_ns()),
        NewTimestamp::Timestamp(d) => Some(
            d.seconds
                .saturating_mul(1_000_000_000)
                .saturating_add(u64::from(d.nanoseconds)),
        ),
    }
}

fn dtype(kind: Kind) -> DescriptorType {
    match kind {
        Kind::File => DescriptorType::RegularFile,
        Kind::Directory => DescriptorType::Directory,
        Kind::Symlink => DescriptorType::SymbolicLink,
    }
}

fn stat_of(a: &Attr) -> DescriptorStat {
    DescriptorStat {
        type_: dtype(a.kind),
        link_count: u64::from(a.links),
        size: a.size,
        data_access_timestamp: Some(datetime(a.accessed)),
        data_modification_timestamp: Some(datetime(a.modified)),
        status_change_timestamp: Some(datetime(a.changed)),
    }
}

/// With the inode number, the time it was made tells a file from one that
/// later took its number.
fn hash_of(a: &Attr) -> MetadataHashValue {
    MetadataHashValue {
        lower: a.ino,
        upper: a.created,
    }
}

fn follow(flags: PathFlags) -> bool {
    flags.contains(PathFlags::SYMLINK_FOLLOW)
}

/// Bytes the disk holds as text. A name that isn't UTF-8 can't have come in
/// through `wasi:filesystem`; one that got there another way is shown with
/// its bad bytes replaced.
fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// An open file or directory: an inode, never a path.
struct Desc {
    ino: Ino,
    kind: Kind,
    flags: DescriptorFlags,
}

impl Drop for Desc {
    fn drop(&mut self) {
        if self.kind == Kind::File {
            // Once unmounted, there is nothing left to release.
            let _ = with(|fs| fs.release(self.ino));
        }
    }
}

impl Desc {
    fn dir(&self) -> Result<(), ErrorCode> {
        match self.kind {
            Kind::Directory => Ok(()),
            _ => Err(ErrorCode::NotDirectory),
        }
    }

    /// A directory whose entries this descriptor may change.
    fn mutable_dir(&self) -> Result<(), ErrorCode> {
        self.dir()?;
        if self.flags.contains(DescriptorFlags::MUTATE_DIRECTORY) {
            Ok(())
        } else {
            Err(denied())
        }
    }

    /// A file this descriptor has `flag` for.
    fn file(&self, flag: DescriptorFlags) -> Result<(), ErrorCode> {
        match self.kind {
            Kind::File if self.flags.contains(flag) => Ok(()),
            Kind::File => Err(ErrorCode::BadDescriptor),
            Kind::Directory => Err(ErrorCode::IsDirectory),
            Kind::Symlink => Err(ErrorCode::BadDescriptor),
        }
    }

    /// May change what this descriptor is: its contents or its times.
    fn changeable(&self) -> Result<(), ErrorCode> {
        match self.kind {
            Kind::Directory => self.mutable_dir(),
            _ => self.file(DescriptorFlags::WRITE),
        }
    }
}

/// A directory's entries, fetched a page at a time as they are read.
struct DirStream {
    ino: Ino,
    listing: RefCell<Listing>,
}

#[derive(Default)]
struct Listing {
    /// The last name fetched: the next page starts after it.
    after: Option<Vec<u8>>,
    ready: VecDeque<DirectoryEntry>,
    done: bool,
}

impl fst::GuestDirectoryEntryStream for DirStream {
    fn read_directory_entry(&self) -> Result<Option<DirectoryEntry>, ErrorCode> {
        let mut listing = self.listing.borrow_mut();
        if listing.ready.is_empty() && !listing.done {
            let page = with(|fs| fs.list(self.ino, b"", listing.after.as_deref(), LIST_PAGE))?;
            listing.done = page.len() < LIST_PAGE;
            listing.after = page.last().map(|entry| entry.name.clone());
            listing
                .ready
                .extend(page.into_iter().map(|entry| DirectoryEntry {
                    type_: dtype(entry.attr.kind),
                    name: text(entry.name),
                }));
        }
        Ok(listing.ready.pop_front())
    }
}

impl fst::GuestDescriptor for Desc {
    // The host makes streams over `read`, `write` and the plugin's `append`.
    fn read_via_stream(&self, _offset: Filesize) -> Result<InputStream, ErrorCode> {
        Err(ErrorCode::Unsupported)
    }

    fn write_via_stream(&self, _offset: Filesize) -> Result<OutputStream, ErrorCode> {
        Err(ErrorCode::Unsupported)
    }

    fn append_via_stream(&self) -> Result<OutputStream, ErrorCode> {
        Err(ErrorCode::Unsupported)
    }

    fn advise(
        &self,
        _offset: Filesize,
        _length: Filesize,
        _advice: Advice,
    ) -> Result<(), ErrorCode> {
        Ok(())
    }

    fn sync_data(&self) -> Result<(), ErrorCode> {
        Ok(())
    }

    fn get_flags(&self) -> Result<DescriptorFlags, ErrorCode> {
        Ok(self.flags)
    }

    fn get_type(&self) -> Result<DescriptorType, ErrorCode> {
        Ok(dtype(self.kind))
    }

    fn set_size(&self, size: Filesize) -> Result<(), ErrorCode> {
        self.file(DescriptorFlags::WRITE)?;
        with(|fs| fs.set_size(self.ino, b"", size))
    }

    fn set_times(&self, accessed: NewTimestamp, modified: NewTimestamp) -> Result<(), ErrorCode> {
        self.changeable()?;
        with(|fs| fs.set_times(self.ino, b"", false, time(accessed), time(modified)))
    }

    fn read(&self, length: Filesize, offset: Filesize) -> Result<(Vec<u8>, bool), ErrorCode> {
        self.file(DescriptorFlags::READ)?;
        let len = length.min(READ_MAX) as usize;
        let data = with(|fs| fs.read(self.ino, b"", offset, len))?;
        let end = data.len() < len;
        Ok((data, end))
    }

    fn write(&self, buffer: Vec<u8>, offset: Filesize) -> Result<Filesize, ErrorCode> {
        self.file(DescriptorFlags::WRITE)?;
        with(|fs| fs.write(self.ino, b"", offset, &buffer, false)).map(|n| n as u64)
    }

    fn read_directory(&self) -> Result<fst::DirectoryEntryStream, ErrorCode> {
        self.dir()?;
        Ok(fst::DirectoryEntryStream::new(DirStream {
            ino: self.ino,
            listing: RefCell::default(),
        }))
    }

    fn sync(&self) -> Result<(), ErrorCode> {
        Ok(())
    }

    fn create_directory_at(&self, path: String) -> Result<(), ErrorCode> {
        self.mutable_dir()?;
        with(|fs| fs.mkdir(self.ino, path.as_bytes(), 0o755)).map(drop)
    }

    fn stat(&self) -> Result<DescriptorStat, ErrorCode> {
        with(|fs| fs.stat(self.ino, b"", false)).map(|a| stat_of(&a))
    }

    fn stat_at(&self, path_flags: PathFlags, path: String) -> Result<DescriptorStat, ErrorCode> {
        self.dir()?;
        with(|fs| fs.stat(self.ino, path.as_bytes(), follow(path_flags))).map(|a| stat_of(&a))
    }

    fn set_times_at(
        &self,
        path_flags: PathFlags,
        path: String,
        accessed: NewTimestamp,
        modified: NewTimestamp,
    ) -> Result<(), ErrorCode> {
        self.mutable_dir()?;
        let (accessed, modified) = (time(accessed), time(modified));
        with(|fs| {
            fs.set_times(
                self.ino,
                path.as_bytes(),
                follow(path_flags),
                accessed,
                modified,
            )
        })
    }

    fn link_at(
        &self,
        old_path_flags: PathFlags,
        old_path: String,
        new_descriptor: DescriptorBorrow<'_>,
        new_path: String,
    ) -> Result<(), ErrorCode> {
        self.mutable_dir()?;
        let to = new_descriptor.get::<Desc>();
        to.mutable_dir()?;
        with(|fs| {
            let old = old_path.as_bytes();
            fs.link(
                self.ino,
                old,
                follow(old_path_flags),
                to.ino,
                new_path.as_bytes(),
            )
        })
    }

    fn open_at(
        &self,
        path_flags: PathFlags,
        path: String,
        open_flags: OpenFlags,
        flags: DescriptorFlags,
    ) -> Result<fst::Descriptor, ErrorCode> {
        self.dir()?;
        // A descriptor gives out no more than it has.
        if open_flags.intersects(OpenFlags::CREATE | OpenFlags::TRUNCATE)
            || flags.intersects(DescriptorFlags::WRITE | DescriptorFlags::MUTATE_DIRECTORY)
        {
            self.mutable_dir()?;
        }
        let path = path.as_bytes();
        let attr = with(|fs| {
            if open_flags.contains(OpenFlags::CREATE) {
                let exclusive = open_flags.contains(OpenFlags::EXCLUSIVE);
                fs.create(self.ino, path, 0o644, exclusive, false)
                    .map(|(attr, _)| attr)
            } else {
                fs.stat(self.ino, path, follow(path_flags))
            }
        })?;
        match attr.kind {
            Kind::Symlink => return Err(ErrorCode::Loop),
            Kind::File if open_flags.contains(OpenFlags::DIRECTORY) => {
                return Err(ErrorCode::NotDirectory);
            }
            Kind::Directory
                if flags.contains(DescriptorFlags::WRITE)
                    || open_flags.contains(OpenFlags::TRUNCATE) =>
            {
                return Err(ErrorCode::IsDirectory);
            }
            Kind::File if open_flags.contains(OpenFlags::TRUNCATE) => {
                with(|fs| fs.set_size(attr.ino, b"", 0))?;
            }
            _ => {}
        }
        // A directory may have its entries changed through it if its parent
        // may, as POSIX has it: `unlinkat` works on a directory opened
        // read-only.
        let flags = match attr.kind {
            Kind::Directory => flags | (self.flags & DescriptorFlags::MUTATE_DIRECTORY),
            _ => flags,
        };
        // An open file outlives its names, until the descriptor is dropped.
        if attr.kind == Kind::File {
            with(|fs| {
                fs.hold(attr.ino);
                Ok(())
            })?;
        }
        Ok(fst::Descriptor::new(Desc {
            ino: attr.ino,
            kind: attr.kind,
            flags,
        }))
    }

    fn readlink_at(&self, path: String) -> Result<String, ErrorCode> {
        self.dir()?;
        with(|fs| fs.read_link(self.ino, path.as_bytes())).map(text)
    }

    fn remove_directory_at(&self, path: String) -> Result<(), ErrorCode> {
        self.mutable_dir()?;
        with(|fs| fs.remove_dir(self.ino, path.as_bytes()))
    }

    fn rename_at(
        &self,
        old_path: String,
        new_descriptor: DescriptorBorrow<'_>,
        new_path: String,
    ) -> Result<(), ErrorCode> {
        self.mutable_dir()?;
        let to = new_descriptor.get::<Desc>();
        to.mutable_dir()?;
        with(|fs| fs.rename(self.ino, old_path.as_bytes(), to.ino, new_path.as_bytes()))
    }

    fn symlink_at(&self, old_path: String, new_path: String) -> Result<(), ErrorCode> {
        self.mutable_dir()?;
        with(|fs| fs.symlink(old_path.as_bytes(), self.ino, new_path.as_bytes())).map(drop)
    }

    fn unlink_file_at(&self, path: String) -> Result<(), ErrorCode> {
        self.mutable_dir()?;
        with(|fs| fs.remove_file(self.ino, path.as_bytes()))
    }

    fn is_same_object(&self, other: DescriptorBorrow<'_>) -> bool {
        other.get::<Desc>().ino == self.ino
    }

    fn metadata_hash(&self) -> Result<MetadataHashValue, ErrorCode> {
        with(|fs| fs.stat(self.ino, b"", false)).map(|a| hash_of(&a))
    }

    fn metadata_hash_at(
        &self,
        path_flags: PathFlags,
        path: String,
    ) -> Result<MetadataHashValue, ErrorCode> {
        self.dir()?;
        with(|fs| fs.stat(self.ino, path.as_bytes(), follow(path_flags))).map(|a| hash_of(&a))
    }
}

struct Guest;

impl fst::Guest for Guest {
    type Descriptor = Desc;
    type DirectoryEntryStream = DirStream;

    fn filesystem_error_code(_err: &bindings::wasi::io::error::Error) -> Option<ErrorCode> {
        // The guest makes no streams, so no stream error is its.
        None
    }
}

impl mount::Guest for Guest {
    fn mount(
        read_only: bool,
        format: bool,
        pack_cache_bytes: u64,
    ) -> Result<fst::Descriptor, String> {
        if STARTED.swap(true, Ordering::SeqCst) {
            return Err("the filesystem was mounted already".to_string());
        }
        let options = Options {
            read_only,
            format,
            // A wasm32 guest can't hold more than its address space anyway.
            pack_cache_bytes: usize::try_from(pack_cache_bytes).unwrap_or(usize::MAX),
            ..Options::default()
        };
        let fs = Fs::mount(Device, options, now_ns).map_err(|e| e.to_string())?;
        READ_ONLY.store(read_only, Ordering::Relaxed);
        *MOUNTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(fs);
        let mut flags = DescriptorFlags::READ;
        if !read_only {
            flags |= DescriptorFlags::MUTATE_DIRECTORY;
        }
        Ok(fst::Descriptor::new(Desc {
            ino: ROOT,
            kind: Kind::Directory,
            flags,
        }))
    }

    fn unmount() -> Result<(), String> {
        let fs = MOUNTED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or("the filesystem is not mounted")?;
        fs.unmount().map(drop).map_err(|e| e.to_string())
    }

    fn append(file: DescriptorBorrow<'_>, data: Vec<u8>) -> Result<u64, ErrorCode> {
        let file = file.get::<Desc>();
        file.file(DescriptorFlags::WRITE)?;
        with(|fs| fs.append(file.ino, b"", &data, false))
    }

    fn get_usage() -> Result<mount::Usage, String> {
        // The interface counts in bytes; this filesystem, in chunks.
        with_mounted(Fs::usage).map(|u| mount::Usage {
            total_bytes: u.chunks.saturating_mul(u.chunk_bytes),
            free_bytes: u.free_chunks.saturating_mul(u.chunk_bytes),
            meta_bytes: u.meta_chunks.saturating_mul(u.chunk_bytes),
            used_bytes: u.live_bytes,
            dead_bytes: u.dead_bytes,
            nodes: u.inodes,
        })
    }

    fn check(data: bool) -> Result<Vec<String>, String> {
        with_mounted(|fs| fs.check(data))
    }
}

mod exported {
    // The export glue is the other place bytes cross linear memory.
    #![allow(unsafe_code)]

    use super::{Guest, bindings};

    bindings::export!(Guest with_types_in bindings);
}
