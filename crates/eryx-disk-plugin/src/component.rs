//! The component's imports and exports: [`crate::disk`] over the host's
//! objects, and `wasi:filesystem` over eryx-diskfs on it.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use eryx_diskfs::{Attr, Errno, Fs, Ino, Kind, ROOT};

use crate::config::{self, Config};
use crate::disk::{self, Disk, Key, Objects};

mod bindings {
    wit_bindgen::generate!({
        world: "eryx:fs-plugin/fs-plugin",
        path: "../eryx-vfs/wit-fs-plugin",
        // The interfaces are other packages' than the world's.
        generate_all,
    });
}

use bindings::eryx::fs_plugin::objects;
use bindings::exports::eryx::fs_plugin::plugin;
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

/// The host's object store.
struct WitObjects;

/// A key from the host, which must be one.
fn key(bytes: Vec<u8>) -> Result<Key, String> {
    Key::try_from(bytes.as_slice())
        .map_err(|_| format!("the host returned a key of {} bytes", bytes.len()))
}

fn wire(keys: &[Key]) -> Vec<Vec<u8>> {
    keys.iter().map(|key| key.to_vec()).collect()
}

impl Objects for WitObjects {
    fn put_many(&mut self, data: &[Vec<u8>]) -> Result<Vec<Key>, String> {
        objects::put_many(data)?.into_iter().map(key).collect()
    }

    fn get_many(&mut self, keys: &[Key]) -> Result<Vec<Vec<u8>>, String> {
        objects::get_many(&wire(keys))
    }

    fn prefetch(&mut self, keys: &[Key]) {
        objects::prefetch(&wire(keys));
    }
}

/// The mounted filesystem. One per instance.
static MOUNTED: Mutex<Option<Fs<Disk<WitObjects>>>> = Mutex::new(None);
/// Whether `mount` was called: an instance mounts once, so that a
/// descriptor from one mount can never reach into another.
static STARTED: AtomicBool = AtomicBool::new(false);
/// Whether the mount is read-only, for the error a change gets.
static READ_ONLY: AtomicBool = AtomicBool::new(false);

/// Run `f` on the mounted filesystem.
fn with<T>(f: impl FnOnce(&mut Fs<Disk<WitObjects>>) -> Result<T, Errno>) -> Result<T, ErrorCode> {
    // A panic aborts the instance, so the lock is never left poisoned.
    let mut mounted = MOUNTED.lock().unwrap_or_else(|e| e.into_inner());
    let fs = mounted.as_mut().ok_or(ErrorCode::BadDescriptor)?;
    f(fs).map_err(errno)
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

struct Plugin;

impl fst::Guest for Plugin {
    type Descriptor = Desc;
    type DirectoryEntryStream = DirStream;

    fn filesystem_error_code(_err: &bindings::wasi::io::error::Error) -> Option<ErrorCode> {
        // The plugin makes no streams, so no stream error is its.
        None
    }
}

impl plugin::Guest for Plugin {
    fn mount(config: Vec<u8>, read_only: bool) -> Result<fst::Descriptor, String> {
        if STARTED.swap(true, Ordering::SeqCst) {
            return Err("the plugin was mounted already".to_string());
        }
        let config = Config::parse(&config)?;
        let options = disk::Options {
            read_only,
            ..config.options
        };
        let disk = match config.root {
            Some(root) => Disk::open(WitObjects, root, options)?,
            None => Disk::create(WitObjects, config.geometry, options)?,
        };
        let options = eryx_diskfs::Options {
            read_only,
            format: config.root.is_none(),
            ..eryx_diskfs::Options::default()
        };
        let fs = Fs::mount(disk, options, now_ns)
            .map_err(|e| format!("the disk could not be mounted: {e}"))?;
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

    fn commit() -> Result<Vec<u8>, String> {
        let fs = MOUNTED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or("the plugin is not mounted")?;
        let disk = fs
            .unmount()
            .map_err(|e| format!("the filesystem could not be stored: {e}"))?;
        config::outcome_json(&disk.finish()?)
    }

    fn append(file: DescriptorBorrow<'_>, data: Vec<u8>) -> Result<u64, ErrorCode> {
        let file = file.get::<Desc>();
        file.file(DescriptorFlags::WRITE)?;
        with(|fs| fs.append(file.ino, b"", &data, false))
    }
}

bindings::export!(Plugin with_types_in bindings);
