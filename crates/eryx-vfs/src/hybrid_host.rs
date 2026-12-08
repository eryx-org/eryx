//! Host trait implementations for hybrid VFS.
//!
//! This module implements the WASI filesystem Host traits for HybridVfsState,
//! routing operations to either VFS storage or real filesystem based on
//! the descriptor type.

use std::sync::Arc;

use cap_primitives::fs as capfs;
use wasmtime::component::Resource;
use wasmtime_wasi_io::streams::{DynInputStream, DynOutputStream};

use crate::file_io::{read_at, reopen_for_append, write_at};
use crate::hybrid::{
    EntryKind, HybridDescriptor, HybridVfsCtx, HybridVfsState, RealDir, RealFile, RootEntry,
    join_guest_path,
};
use crate::hybrid_bindings::HybridReaddirIterator;
use crate::hybrid_bindings::{DirPerms, FilePerms, HybridFsError, HybridFsResult, preopens, types};
use crate::storage::VfsStorage;
use crate::streams::{
    DeviceInputStream, DiscardOutputStream, MAX_READ_CHUNK, RealFileInputStream,
    RealFileOutputStream, VfsInputStream, VfsOutputStream, device_read,
};
use crate::wasi_impl::VfsDescriptor;

// ============================================================================
// preopens::Host Implementation
// ============================================================================

impl<S: VfsStorage + Clone + 'static> preopens::Host for HybridVfsState<'_, S> {
    fn get_directories(&mut self) -> wasmtime::Result<Vec<(Resource<HybridDescriptor>, String)>> {
        tracing::debug!(
            "hybrid VFS get_directories called, {} preopens configured",
            self.ctx.preopens.len()
        );
        let mut result = Vec::new();
        for (index, preopen) in self.ctx.preopens.iter().enumerate() {
            if !self.ctx.exposes_preopen(index) {
                continue;
            }
            let (descriptor, path) = HybridVfsCtx::<S>::preopen_descriptor(preopen);
            let resource = self.table.push(descriptor)?;
            tracing::debug!(
                "hybrid VFS preopen: {:?} at path {:?}",
                resource.rep(),
                path
            );
            result.push((resource, path));
        }
        tracing::debug!("hybrid VFS returning {} preopens", result.len());
        Ok(result)
    }
}

// ============================================================================
// types::Host Implementation
// ============================================================================

impl<S: VfsStorage + Clone + 'static> types::Host for HybridVfsState<'_, S> {
    fn convert_error_code(&mut self, err: HybridFsError) -> wasmtime::Result<types::ErrorCode> {
        err.downcast()
    }

    fn filesystem_error_code(
        &mut self,
        err: Resource<wasmtime::Error>,
    ) -> wasmtime::Result<Option<types::ErrorCode>> {
        Ok(stream_error_code(self.table.get(&err)?))
    }
}

/// The error code behind a failed stream operation, if it has one.
pub(crate) fn stream_error_code(err: &wasmtime::Error) -> Option<types::ErrorCode> {
    if let Some(vfs_err) = err.downcast_ref::<crate::VfsError>() {
        return Some(crate::hybrid_bindings::vfs_error_to_error_code(vfs_err));
    }
    err.downcast_ref::<std::io::Error>()
        .map(crate::hybrid_bindings::io_error_to_error_code)
}

/// The file permissions an `open-at` call asks for.
fn requested_file_perms(flags: types::DescriptorFlags) -> FilePerms {
    let mut perms = FilePerms::empty();
    if flags.contains(types::DescriptorFlags::READ) {
        perms |= FilePerms::READ;
    }
    if flags.contains(types::DescriptorFlags::WRITE) {
        perms |= FilePerms::WRITE;
    }
    perms
}

/// The descriptor flags a directory with `perms` reports.
fn dir_flags(perms: DirPerms) -> types::DescriptorFlags {
    let mut flags = types::DescriptorFlags::empty();
    if perms.contains(DirPerms::READ) {
        flags |= types::DescriptorFlags::READ;
    }
    if perms.contains(DirPerms::MUTATE) {
        flags |= types::DescriptorFlags::MUTATE_DIRECTORY;
    }
    flags
}

/// Convert VFS metadata to hybrid WASI DescriptorStat.
fn vfs_metadata_to_stat(meta: &crate::storage::Metadata) -> types::DescriptorStat {
    let dtype = if meta.is_dir {
        types::DescriptorType::Directory
    } else {
        types::DescriptorType::RegularFile
    };

    let time = |t| Some(crate::wasi_impl::systemtime_to_datetime(t));

    types::DescriptorStat {
        type_: dtype,
        link_count: 1,
        size: meta.size,
        data_access_timestamp: time(meta.accessed),
        data_modification_timestamp: time(meta.modified),
        status_change_timestamp: None,
    }
}

/// Convert a WASI timestamp update to the time to set, if any.
fn new_timestamp(ts: types::NewTimestamp) -> crate::VfsResult<Option<std::time::SystemTime>> {
    match ts {
        types::NewTimestamp::NoChange => Ok(None),
        types::NewTimestamp::Now => Ok(Some(std::time::SystemTime::now())),
        types::NewTimestamp::Timestamp(dt) => {
            crate::wasi_impl::datetime_to_systemtime(dt).map(Some)
        }
    }
}

/// `std::fs::FileTimes` for an optional access/modification time pair.
fn file_times(
    atime: Option<std::time::SystemTime>,
    mtime: Option<std::time::SystemTime>,
) -> std::fs::FileTimes {
    let mut times = std::fs::FileTimes::new();
    if let Some(t) = atime {
        times = times.set_accessed(t);
    }
    if let Some(t) = mtime {
        times = times.set_modified(t);
    }
    times
}

/// Metadata hash for a real file or directory, which wasi-libc reports as
/// its inode number: the host's device and inode, like wasmtime-wasi, so it
/// survives writes and renames (#974).
fn real_metadata_hash(guest_path: &str, meta: &capfs::Metadata) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    #[cfg(unix)]
    {
        let _ = guest_path;
        capfs::MetadataExt::dev(meta).hash(&mut hasher);
        capfs::MetadataExt::ino(meta).hash(&mut hasher);
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        guest_path.hash(&mut hasher);
    }
    hasher.finish()
}

/// Metadata used to decide whether two real descriptors are the same object.
#[cfg(unix)]
fn real_metadata(descriptor: &HybridDescriptor) -> Option<capfs::Metadata> {
    match descriptor {
        HybridDescriptor::RealDir { dir, .. } => dir.dir.dir_metadata().ok(),
        HybridDescriptor::RealFile { file, .. } => capfs::Metadata::from_file(&file.file).ok(),
        HybridDescriptor::Vfs(_)
        | HybridDescriptor::Synthetic { .. }
        | HybridDescriptor::Device(_)
        | HybridDescriptor::GuestFs(_) => None,
    }
}

/// Convert cap-primitives metadata to hybrid WASI DescriptorStat.
fn cap_metadata_to_stat(meta: &capfs::Metadata) -> types::DescriptorStat {
    let file_type = meta.file_type();
    let dtype = if file_type.is_dir() {
        types::DescriptorType::Directory
    } else if file_type.is_symlink() {
        types::DescriptorType::SymbolicLink
    } else if file_type.is_file() {
        types::DescriptorType::RegularFile
    } else {
        types::DescriptorType::Unknown
    };

    fn to_datetime(t: cap_primitives::time::SystemTime) -> types::Datetime {
        let d = t
            .into_std()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        types::Datetime {
            seconds: d.as_secs(),
            nanoseconds: d.subsec_nanos(),
        }
    }

    let atime = meta.accessed().ok().map(to_datetime);
    let mtime = meta.modified().ok().map(to_datetime);
    let ctime = meta.created().ok().map(to_datetime);

    #[cfg(unix)]
    let link_count = capfs::MetadataExt::nlink(meta);
    #[cfg(not(unix))]
    let link_count = 1;

    types::DescriptorStat {
        type_: dtype,
        link_count,
        size: meta.len(),
        data_access_timestamp: atime,
        data_modification_timestamp: mtime,
        status_change_timestamp: ctime,
    }
}

// ============================================================================
// types::HostDescriptor Implementation
// ============================================================================

// Every operation lives in an inherent method on `HybridVfsState`, shared with
// the WASI 0.3 bindings in `hybrid_p3`. Those run with only brief, synchronous
// access to the store, so an operation that has to await storage is split:
// `*_op` does every descriptor, permission and mount check up front and
// returns an `Op` that owns what it needs (a storage handle and a path) and
// borrows nothing. Operations that never wait are plain `*_now` methods.
//
// On p3, calls on one store can interleave across an op's await, so an op
// must not rely on anything checked in prepare that another call could
// change meanwhile:
// - The storage quota and entry limit are charged inside `VfsStorage`, under
//   its lock, by the mutation itself, so concurrent writes can't both pass.
// - Host files (real preopens) are opened, checked against both open-file
//   limits and tracked in the same synchronous prepare step, never across an
//   await; size caps on them are checked synchronously at each write.
// - An op touches only its cloned storage handle and path. Closing the
//   descriptor meanwhile drops nothing it needs and revives nothing; the only
//   table write afterwards is `open_at` inserting a new, self-contained
//   descriptor.
// - Unlinking a file that is still open only marks it in `open_files`, and
//   the last close deletes it (see `OpenFiles`). That bookkeeping happens in
//   prepare, or right after `open_at` pushes its descriptor; the one op that
//   touches it, removing a directory, only locks it briefly between awaits.
//   An open still in flight isn't counted yet, so an unlink racing it
//   deletes the file at once.

/// The storage part of an operation, after its checks have passed.
pub(crate) type Op<T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = HybridFsResult<T>> + Send>>;

fn op<T>(fut: impl std::future::Future<Output = HybridFsResult<T>> + Send + 'static) -> Op<T> {
    Box::pin(fut)
}

fn done<T: Send + 'static>(value: T) -> Op<T> {
    Box::pin(std::future::ready(Ok(value)))
}

impl<S: VfsStorage + Clone + 'static> types::HostDescriptor for HybridVfsState<'_, S> {
    async fn advise(
        &mut self,
        _fd: Resource<HybridDescriptor>,
        _offset: types::Filesize,
        _len: types::Filesize,
        _advice: types::Advice,
    ) -> HybridFsResult<()> {
        // Advise is a hint - we can ignore it
        Ok(())
    }

    async fn sync_data(&mut self, fd: Resource<HybridDescriptor>) -> HybridFsResult<()> {
        self.sync_data_now(&fd)
    }

    async fn get_flags(
        &mut self,
        fd: Resource<HybridDescriptor>,
    ) -> HybridFsResult<types::DescriptorFlags> {
        self.get_flags_now(&fd)
    }

    async fn get_type(
        &mut self,
        fd: Resource<HybridDescriptor>,
    ) -> HybridFsResult<types::DescriptorType> {
        self.get_type_now(&fd)
    }

    async fn set_size(
        &mut self,
        fd: Resource<HybridDescriptor>,
        size: types::Filesize,
    ) -> HybridFsResult<()> {
        self.set_size_op(&fd, size)?.await
    }

    async fn set_times(
        &mut self,
        fd: Resource<HybridDescriptor>,
        atim: types::NewTimestamp,
        mtim: types::NewTimestamp,
    ) -> HybridFsResult<()> {
        self.set_times_op(&fd, atim, mtim)?.await
    }

    async fn read(
        &mut self,
        fd: Resource<HybridDescriptor>,
        len: types::Filesize,
        offset: types::Filesize,
    ) -> HybridFsResult<(Vec<u8>, bool)> {
        self.read_op(&fd, len, offset)?.await
    }

    async fn write(
        &mut self,
        fd: Resource<HybridDescriptor>,
        buf: Vec<u8>,
        offset: types::Filesize,
    ) -> HybridFsResult<types::Filesize> {
        self.write_op(&fd, buf, offset)?.await
    }

    async fn read_directory(
        &mut self,
        fd: Resource<HybridDescriptor>,
    ) -> HybridFsResult<Resource<HybridReaddirIterator>> {
        let entries = self.directory_entries(&fd)?.await?;
        Ok(self.table.push(entries)?)
    }

    async fn sync(&mut self, fd: Resource<HybridDescriptor>) -> HybridFsResult<()> {
        self.sync_now(&fd)
    }

    async fn create_directory_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        path: String,
    ) -> HybridFsResult<()> {
        self.create_directory_at_op(&fd, path)?.await
    }

    async fn stat(
        &mut self,
        fd: Resource<HybridDescriptor>,
    ) -> HybridFsResult<types::DescriptorStat> {
        self.stat_op(&fd)?.await
    }

    async fn stat_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        path_flags: types::PathFlags,
        path: String,
    ) -> HybridFsResult<types::DescriptorStat> {
        self.stat_at_op(&fd, path_flags, path)?.await
    }

    async fn set_times_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        path_flags: types::PathFlags,
        path: String,
        atim: types::NewTimestamp,
        mtim: types::NewTimestamp,
    ) -> HybridFsResult<()> {
        self.set_times_at_op(&fd, path_flags, path, atim, mtim)?
            .await
    }

    async fn link_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        old_path_flags: types::PathFlags,
        old_path: String,
        new_descriptor: Resource<HybridDescriptor>,
        new_path: String,
    ) -> HybridFsResult<()> {
        self.link_at_op(&fd, old_path_flags, old_path, &new_descriptor, new_path)?
            .await
    }

    async fn open_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        path_flags: types::PathFlags,
        path: String,
        oflags: types::OpenFlags,
        flags: types::DescriptorFlags,
    ) -> HybridFsResult<Resource<HybridDescriptor>> {
        let opened = self
            .open_at_op(&fd, path_flags, path, oflags, flags)?
            .await?;
        self.push_opened(opened)
    }

    async fn drop(&mut self, fd: Resource<HybridDescriptor>) -> wasmtime::Result<()> {
        if let Some(delete) = self.close_op(fd)? {
            let _ = delete.await;
        }
        Ok(())
    }

    async fn readlink_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        path: String,
    ) -> HybridFsResult<String> {
        self.readlink_at_op(&fd, path)?.await
    }

    async fn remove_directory_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        path: String,
    ) -> HybridFsResult<()> {
        self.remove_directory_at_op(&fd, path)?.await
    }

    async fn rename_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        old_path: String,
        new_fd: Resource<HybridDescriptor>,
        new_path: String,
    ) -> HybridFsResult<()> {
        self.rename_at_op(&fd, old_path, &new_fd, new_path)?.await
    }

    async fn symlink_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        src_path: String,
        dest_path: String,
    ) -> HybridFsResult<()> {
        self.symlink_at_op(&fd, src_path, dest_path)?.await
    }

    async fn unlink_file_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        path: String,
    ) -> HybridFsResult<()> {
        self.unlink_file_at_op(&fd, path)?.await
    }

    fn read_via_stream(
        &mut self,
        fd: Resource<HybridDescriptor>,
        offset: types::Filesize,
    ) -> HybridFsResult<Resource<DynInputStream>> {
        let stream = self.input_stream(&fd, offset)?;
        Ok(self.table.push(stream)?)
    }

    fn write_via_stream(
        &mut self,
        fd: Resource<HybridDescriptor>,
        offset: types::Filesize,
    ) -> HybridFsResult<Resource<DynOutputStream>> {
        let stream = self.output_stream(&fd, Some(offset))?;
        Ok(self.table.push(stream)?)
    }

    fn append_via_stream(
        &mut self,
        fd: Resource<HybridDescriptor>,
    ) -> HybridFsResult<Resource<DynOutputStream>> {
        let stream = self.output_stream(&fd, None)?;
        Ok(self.table.push(stream)?)
    }

    async fn is_same_object(
        &mut self,
        a: Resource<HybridDescriptor>,
        b: Resource<HybridDescriptor>,
    ) -> wasmtime::Result<bool> {
        if let Some(same) = self.guest_fs_same_object(&a, &b)? {
            // A guest that can't answer hasn't shown them to be the same.
            return Ok(same.await.unwrap_or(false));
        }
        self.is_same_object_now(&a, &b)
    }

    async fn metadata_hash(
        &mut self,
        fd: Resource<HybridDescriptor>,
    ) -> HybridFsResult<types::MetadataHashValue> {
        self.metadata_hash_op(&fd)?.await
    }

    async fn metadata_hash_at(
        &mut self,
        fd: Resource<HybridDescriptor>,
        path_flags: types::PathFlags,
        path: String,
    ) -> HybridFsResult<types::MetadataHashValue> {
        self.metadata_hash_at_op(&fd, path_flags, path)?.await
    }
}

/// Hard links are not supported in the hybrid VFS.
pub(crate) fn link_at_now() -> HybridFsResult<()> {
    Err(crate::VfsError::PermissionDenied("hard links not supported".to_string()).into())
}

/// The error for changing anything in the read-only root.
fn read_only(path: &str) -> HybridFsError {
    crate::VfsError::PermissionDenied(format!("{path}: read-only")).into()
}

/// The time synthetic directories and devices report: when the process
/// first stated one, so it is real and stable rather than the epoch.
static SYNTHETIC_TIME: std::sync::LazyLock<std::time::SystemTime> =
    std::sync::LazyLock::new(std::time::SystemTime::now);

/// The stat of a synthetic (read-only) directory.
fn synthetic_dir_stat() -> types::DescriptorStat {
    let time = Some(crate::wasi_impl::systemtime_to_datetime(*SYNTHETIC_TIME));
    types::DescriptorStat {
        type_: types::DescriptorType::Directory,
        link_count: 1,
        size: 0,
        data_access_timestamp: time,
        data_modification_timestamp: time,
        status_change_timestamp: None,
    }
}

/// The stat of a device under `/dev`.
fn device_stat() -> types::DescriptorStat {
    types::DescriptorStat {
        type_: types::DescriptorType::CharacterDevice,
        ..synthetic_dir_stat()
    }
}

/// A metadata hash for a synthetic directory or device, from its path.
fn synthetic_hash(path: &str) -> types::MetadataHashValue {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ("eryx-synthetic", path).hash(&mut hasher);
    types::MetadataHashValue {
        lower: hasher.finish(),
        upper: 0,
    }
}

impl<S: VfsStorage + Clone + 'static> HybridVfsState<'_, S> {
    /// Run `f` on a descriptor for the mount at `index`, held in the table
    /// only for the call: the root hands paths under a mount to it.
    fn with_mount<T>(
        &mut self,
        index: usize,
        f: impl FnOnce(&mut Self, &Resource<HybridDescriptor>) -> HybridFsResult<T>,
    ) -> HybridFsResult<T> {
        let (descriptor, _) = HybridVfsCtx::<S>::preopen_descriptor(&self.ctx.preopens[index]);
        let fd = self.table.push(descriptor)?;
        let result = f(self, &fd);
        self.table.delete(fd)?;
        result
    }

    /// Change `path` under the synthetic directory `dir` with `f`: only
    /// allowed inside a mount, which `f` is then run on. A missing path is
    /// `NotFound`, unless the change `creates` it.
    fn root_mutation<T>(
        &mut self,
        dir: &str,
        path: &str,
        creates: bool,
        f: impl FnOnce(&mut Self, &Resource<HybridDescriptor>, String) -> HybridFsResult<T>,
    ) -> HybridFsResult<T> {
        let target = join_guest_path(dir, path);
        match self.ctx.resolve_from_root(&target) {
            RootEntry::Mount { index, rest } if !rest.is_empty() => {
                self.with_mount(index, |s, fd| f(s, fd, rest))
            }
            RootEntry::NotFound if !creates => Err(crate::VfsError::NotFound(target).into()),
            _ => Err(read_only(&target)),
        }
    }

    pub(crate) fn sync_data_now(&mut self, fd: &Resource<HybridDescriptor>) -> HybridFsResult<()> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(_) => Ok(()),
            HybridDescriptor::Vfs(_) => {
                // In-memory storage is always "synced"
                Ok(())
            }
            HybridDescriptor::RealDir { .. } => {
                // Directories don't have sync_data, just return success
                Ok(())
            }
            HybridDescriptor::RealFile { file, .. } => {
                file.file.sync_data().map_err(HybridFsError::from)?;
                Ok(())
            }
            HybridDescriptor::Synthetic { .. } | HybridDescriptor::Device(_) => Ok(()),
        }
    }

    pub(crate) fn get_flags_now(
        &mut self,
        fd: &Resource<HybridDescriptor>,
    ) -> HybridFsResult<types::DescriptorFlags> {
        let descriptor = self.table.get(fd)?;
        let mut flags = types::DescriptorFlags::empty();

        match descriptor {
            HybridDescriptor::GuestFs(d) => flags |= d.flags(),
            // A directory's flags are its own permissions, as in wasmtime:
            // libc's `access(W_OK)` checks MUTATE_DIRECTORY on the preopen
            HybridDescriptor::Vfs(vfs_desc) if vfs_desc.is_dir => {
                flags |= dir_flags(vfs_desc.dir_perms);
            }
            HybridDescriptor::Vfs(vfs_desc) => {
                if vfs_desc.file_perms.contains(FilePerms::READ) {
                    flags |= types::DescriptorFlags::READ;
                }
                if vfs_desc.file_perms.contains(FilePerms::WRITE) {
                    flags |= types::DescriptorFlags::WRITE;
                }
            }
            HybridDescriptor::RealDir { dir, .. } => flags |= dir_flags(dir.dir_perms),
            HybridDescriptor::RealFile { file, .. } => {
                if file.readable {
                    flags |= types::DescriptorFlags::READ;
                }
                if file.writable {
                    flags |= types::DescriptorFlags::WRITE;
                }
            }
            HybridDescriptor::Synthetic { .. } => flags |= types::DescriptorFlags::READ,
            HybridDescriptor::Device(_) => {
                flags |= types::DescriptorFlags::READ | types::DescriptorFlags::WRITE;
            }
        }

        Ok(flags)
    }

    pub(crate) fn get_type_now(
        &mut self,
        fd: &Resource<HybridDescriptor>,
    ) -> HybridFsResult<types::DescriptorType> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => Ok(d.kind()),
            HybridDescriptor::Vfs(vfs_desc) => {
                if vfs_desc.is_dir {
                    Ok(types::DescriptorType::Directory)
                } else {
                    Ok(types::DescriptorType::RegularFile)
                }
            }
            HybridDescriptor::RealDir { .. } | HybridDescriptor::Synthetic { .. } => {
                Ok(types::DescriptorType::Directory)
            }
            HybridDescriptor::RealFile { .. } => Ok(types::DescriptorType::RegularFile),
            HybridDescriptor::Device(_) => Ok(types::DescriptorType::CharacterDevice),
        }
    }

    pub(crate) fn set_size_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        size: types::Filesize,
    ) -> HybridFsResult<Op<()>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.set_size(size),
            HybridDescriptor::Vfs(vfs_desc) => {
                if vfs_desc.is_dir {
                    return Err(crate::VfsError::NotFile(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.file_perms.contains(FilePerms::WRITE) {
                    return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
                }
                let path = vfs_desc.path.clone();
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    storage.set_size(&path, size).await?;
                    Ok(())
                }))
            }
            HybridDescriptor::RealDir { guest_path, .. } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            HybridDescriptor::RealFile { file, .. } => {
                if !file.writable {
                    return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
                }
                file.check_size(size)?;
                file.file.set_len(size)?;
                Ok(done(()))
            }
            HybridDescriptor::Synthetic { guest_path } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            // Truncating a device (`> /dev/null`) is a no-op.
            HybridDescriptor::Device(_) => Ok(done(())),
        }
    }

    pub(crate) fn set_times_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        atim: types::NewTimestamp,
        mtim: types::NewTimestamp,
    ) -> HybridFsResult<Op<()>> {
        let atime = new_timestamp(atim)?;
        let mtime = new_timestamp(mtim)?;
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.set_times(atim, mtim),
            HybridDescriptor::Vfs(vfs_desc) => {
                let allowed = if vfs_desc.is_dir {
                    vfs_desc.dir_perms.contains(DirPerms::MUTATE)
                } else {
                    vfs_desc.mount_file_perms.contains(FilePerms::WRITE)
                };
                if !allowed {
                    return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
                }
                let path = vfs_desc.path.clone();
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    storage.set_times(&path, atime, mtime).await?;
                    Ok(())
                }))
            }
            HybridDescriptor::RealDir { dir, .. } => {
                if !dir.dir_perms.contains(DirPerms::MUTATE) {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                dir.dir.set_dir_times(file_times(atime, mtime))?;
                Ok(done(()))
            }
            HybridDescriptor::RealFile { file, .. } => {
                // Like futimens, this needs the mount to allow writing, not
                // a descriptor opened for writing.
                if !file.perms.contains(FilePerms::WRITE) {
                    return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
                }
                file.file.set_times(file_times(atime, mtime))?;
                Ok(done(()))
            }
            HybridDescriptor::Synthetic { guest_path } => Err(read_only(guest_path)),
            HybridDescriptor::Device(_) => Ok(done(())),
        }
    }

    pub(crate) fn read_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        len: types::Filesize,
        offset: types::Filesize,
    ) -> HybridFsResult<Op<(Vec<u8>, bool)>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => Ok(d.read(len, offset)),
            HybridDescriptor::Vfs(vfs_desc) => {
                if vfs_desc.is_dir {
                    return Err(crate::VfsError::NotFile(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.file_perms.contains(FilePerms::READ) {
                    return Err(crate::VfsError::PermissionDenied("read".to_string()).into());
                }
                let path = vfs_desc.path.clone();
                let storage = self.ctx.storage_for(vfs_desc).clone();
                // Reads may be short; never size a buffer by the guest's ask.
                let len = len.min(MAX_READ_CHUNK as u64);
                Ok(op(async move {
                    let data = storage.read_at(&path, offset, len).await?;
                    let eof = (data.len() as u64) < len;
                    Ok((data, eof))
                }))
            }
            HybridDescriptor::RealDir { guest_path, .. } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            HybridDescriptor::RealFile { file, .. } => {
                if !file.readable {
                    return Err(crate::VfsError::PermissionDenied("read".to_string()).into());
                }
                let file_arc = Arc::clone(&file.file);

                // `len` is the guest's ask; reads may be short, so cap the
                // host buffer as the read stream does.
                let len = len.min(MAX_READ_CHUNK as u64) as usize;
                let mut buf = vec![0u8; len];
                let bytes_read = read_at(&file_arc, &mut buf, offset)?;
                buf.truncate(bytes_read);
                let eof = bytes_read < len;
                Ok(done((buf, eof)))
            }
            HybridDescriptor::Synthetic { guest_path } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            HybridDescriptor::Device(device) => {
                let len = usize::try_from(len).unwrap_or(usize::MAX);
                Ok(done(device_read(*device, len)))
            }
        }
    }

    pub(crate) fn write_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        buf: Vec<u8>,
        offset: types::Filesize,
    ) -> HybridFsResult<Op<types::Filesize>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.write(buf, offset),
            HybridDescriptor::Vfs(vfs_desc) => {
                if vfs_desc.is_dir {
                    return Err(crate::VfsError::NotFile(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.file_perms.contains(FilePerms::WRITE) {
                    return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
                }
                let path = vfs_desc.path.clone();
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    let len = buf.len() as u64;
                    storage.write_at(&path, offset, &buf).await?;
                    Ok(len)
                }))
            }
            HybridDescriptor::RealDir { guest_path, .. } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            HybridDescriptor::RealFile { file, .. } => {
                if !file.writable {
                    return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
                }
                file.check_size(offset.saturating_add(buf.len() as u64))?;
                let file_arc = Arc::clone(&file.file);

                Ok(done(write_at(&file_arc, &buf, offset)? as u64))
            }
            HybridDescriptor::Synthetic { guest_path } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            HybridDescriptor::Device(_) => Ok(done(buf.len() as u64)),
        }
    }

    pub(crate) fn sync_now(&mut self, fd: &Resource<HybridDescriptor>) -> HybridFsResult<()> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(_) => Ok(()),
            HybridDescriptor::Vfs(_) => Ok(()),
            HybridDescriptor::RealDir { .. } => {
                // Directories don't have sync, just return success
                Ok(())
            }
            HybridDescriptor::RealFile { file, .. } => {
                file.file.sync_all().map_err(HybridFsError::from)?;
                Ok(())
            }
            HybridDescriptor::Synthetic { .. } | HybridDescriptor::Device(_) => Ok(()),
        }
    }

    pub(crate) fn create_directory_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        path: String,
    ) -> HybridFsResult<Op<()>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.create_directory_at(path),
            HybridDescriptor::Vfs(vfs_desc) => {
                if !vfs_desc.is_dir {
                    return Err(crate::VfsError::NotDirectory(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.dir_perms.contains(DirPerms::MUTATE) {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                let full_path = vfs_desc.resolve_path(&path)?;
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    storage.mkdir(&full_path).await?;
                    Ok(())
                }))
            }
            HybridDescriptor::RealDir { dir, .. } => {
                if !dir.dir_perms.contains(DirPerms::MUTATE) {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                dir.dir.create_dir(&path)?;
                Ok(done(()))
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                let dir = guest_path.clone();
                self.root_mutation(&dir, &path, true, |s, fd, rest| {
                    s.create_directory_at_op(fd, rest)
                })
            }
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }

    pub(crate) fn stat_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
    ) -> HybridFsResult<Op<types::DescriptorStat>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => Ok(d.stat()),
            HybridDescriptor::Vfs(vfs_desc) => {
                let path = vfs_desc.path.clone();
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    let meta = storage.stat(&path).await?;
                    Ok(vfs_metadata_to_stat(&meta))
                }))
            }
            HybridDescriptor::RealDir { dir, .. } => {
                let meta = dir.dir.dir_metadata()?;
                Ok(done(cap_metadata_to_stat(&meta)))
            }
            HybridDescriptor::RealFile { file, .. } => {
                let meta = capfs::Metadata::from_file(&file.file)?;
                Ok(done(cap_metadata_to_stat(&meta)))
            }
            HybridDescriptor::Synthetic { .. } => Ok(done(synthetic_dir_stat())),
            HybridDescriptor::Device(_) => Ok(done(device_stat())),
        }
    }

    pub(crate) fn stat_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        path_flags: types::PathFlags,
        path: String,
    ) -> HybridFsResult<Op<types::DescriptorStat>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.stat_at(path_flags, path),
            HybridDescriptor::Vfs(vfs_desc) => {
                if !vfs_desc.is_dir {
                    return Err(crate::VfsError::NotDirectory(vfs_desc.path.clone()).into());
                }
                let full_path = vfs_desc.resolve_path(&path)?;
                // Resolving drops a trailing `/`, which names a directory.
                let must_be_dir = path.ends_with('/');
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    let meta = storage.stat(&full_path).await?;
                    if must_be_dir && !meta.is_dir {
                        return Err(crate::VfsError::NotDirectory(full_path).into());
                    }
                    Ok(vfs_metadata_to_stat(&meta))
                }))
            }
            HybridDescriptor::RealDir { dir, .. } => {
                let meta = dir.dir.metadata(&path)?;
                Ok(done(cap_metadata_to_stat(&meta)))
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                let target = join_guest_path(guest_path, &path);
                match self.ctx.resolve_from_root(&target) {
                    RootEntry::Mount { index, rest } if rest.is_empty() => {
                        self.with_mount(index, |s, fd| s.stat_op(fd))
                    }
                    RootEntry::Mount { index, rest } => {
                        let rest = keep_trailing_slash(&path, rest);
                        self.with_mount(index, |s, fd| s.stat_at_op(fd, path_flags, rest))
                    }
                    RootEntry::Directory => Ok(done(synthetic_dir_stat())),
                    RootEntry::Device(_) => Ok(done(device_stat())),
                    RootEntry::NotFound => Err(crate::VfsError::NotFound(target).into()),
                }
            }
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }

    pub(crate) fn set_times_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        path_flags: types::PathFlags,
        path: String,
        atim: types::NewTimestamp,
        mtim: types::NewTimestamp,
    ) -> HybridFsResult<Op<()>> {
        let atime = new_timestamp(atim)?;
        let mtime = new_timestamp(mtim)?;
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.set_times_at(path_flags, path, atim, mtim),
            HybridDescriptor::Vfs(vfs_desc) => {
                if !vfs_desc.is_dir {
                    return Err(crate::VfsError::NotDirectory(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.dir_perms.contains(DirPerms::MUTATE) {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                let full_path = vfs_desc.resolve_path(&path)?;
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    storage.set_times(&full_path, atime, mtime).await?;
                    Ok(())
                }))
            }
            HybridDescriptor::RealDir { dir, .. } => {
                if !dir.dir_perms.contains(DirPerms::MUTATE) {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                let follow = path_flags.contains(types::PathFlags::SYMLINK_FOLLOW);
                dir.dir.set_times(&path, atime, mtime, follow)?;
                Ok(done(()))
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                // Touching a device succeeds and changes nothing, as on an
                // open device.
                if let RootEntry::Device(_) = self
                    .ctx
                    .resolve_from_root(&join_guest_path(guest_path, &path))
                {
                    return Ok(done(()));
                }
                let dir = guest_path.clone();
                self.root_mutation(&dir, &path, false, |s, fd, rest| {
                    s.set_times_at_op(fd, path_flags, rest, atim, mtim)
                })
            }
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }

    /// Open `path` under `fd`. The returned op resolves to the new
    /// descriptor, which the caller adds to the resource table.
    pub(crate) fn open_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        path_flags: types::PathFlags,
        path: String,
        oflags: types::OpenFlags,
        flags: types::DescriptorFlags,
    ) -> HybridFsResult<Op<HybridDescriptor>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.open_at(path_flags, path, oflags, flags),
            HybridDescriptor::Vfs(vfs_desc) => {
                if !vfs_desc.is_dir {
                    return Err(crate::VfsError::NotDirectory(vfs_desc.path.clone()).into());
                }

                let full_path = vfs_desc.resolve_path(&path)?;
                let is_directory = oflags.contains(types::OpenFlags::DIRECTORY);
                // Resolving drops a trailing `/`, which names a directory.
                let must_be_dir = path.ends_with('/');

                // The requested file access must be within what the preopen
                // grants.
                let file_perms = requested_file_perms(flags);
                if !is_directory && !vfs_desc.file_perms.contains(file_perms) {
                    return Err(crate::VfsError::AccessDenied(full_path).into());
                }

                let storage = self.ctx.storage_for(vfs_desc).clone();
                let unlinked = self
                    .ctx
                    .open_files()
                    .is_unlinked(vfs_desc.storage, &full_path);
                let replace = unlinked
                    && !is_directory
                    && !must_be_dir
                    && oflags.contains(types::OpenFlags::CREATE)
                    && vfs_desc.dir_perms.contains(DirPerms::MUTATE);
                if replace {
                    // A new file takes the unlinked name, so closing the old
                    // descriptors must not delete it.
                    self.ctx
                        .open_files()
                        .set_linked(vfs_desc.storage, &full_path, true);
                }
                let vfs_desc = vfs_desc.clone();
                Ok(op(async move {
                    if is_directory {
                        if !storage.exists(&full_path).await? {
                            return Err(crate::VfsError::NotFound(full_path).into());
                        }
                        let meta = storage.stat(&full_path).await?;
                        if !meta.is_dir {
                            return Err(crate::VfsError::NotDirectory(full_path).into());
                        }
                        let new_vfs_desc = vfs_desc.child_dir(full_path);
                        Ok(HybridDescriptor::Vfs(new_vfs_desc))
                    } else {
                        let create = oflags.contains(types::OpenFlags::CREATE);
                        let exclusive = oflags.contains(types::OpenFlags::EXCLUSIVE);
                        let truncate = oflags.contains(types::OpenFlags::TRUNCATE);
                        // As on Linux, creating there is EISDIR, whatever is
                        // there, and a file there is ENOTDIR. A directory goes
                        // on to the checks below, which refuse opening it to
                        // change it.
                        if must_be_dir {
                            if create {
                                return Err(crate::VfsError::NotFile(full_path).into());
                            }
                            let meta = storage.stat(&full_path).await?;
                            if !meta.is_dir {
                                return Err(crate::VfsError::NotDirectory(full_path).into());
                            }
                        }

                        // Creating checks and creates in one storage step, so
                        // concurrent `CREATE|EXCLUSIVE` opens (lockfiles) can't
                        // both succeed.
                        let created = if replace {
                            // Replace the old contents, which open
                            // descriptors still use.
                            storage.write(&full_path, &[]).await?;
                            true
                        } else if create && vfs_desc.dir_perms.contains(DirPerms::MUTATE) {
                            storage.create_file(&full_path, exclusive).await?
                        } else {
                            let exists = !unlinked && storage.exists(&full_path).await?;
                            if exclusive && exists {
                                return Err(crate::VfsError::AlreadyExists(full_path).into());
                            }
                            if !exists {
                                if !create {
                                    return Err(crate::VfsError::NotFound(full_path).into());
                                }
                                return Err(crate::VfsError::PermissionDenied(
                                    "mutate".to_string(),
                                )
                                .into());
                            }
                            false
                        };

                        if !created {
                            let meta = storage.stat(&full_path).await?;
                            if meta.is_dir {
                                // As on POSIX, a directory opens without
                                // O_DIRECTORY unless the open would change it.
                                if !create && !truncate && !file_perms.contains(FilePerms::WRITE) {
                                    return Ok(HybridDescriptor::Vfs(
                                        vfs_desc.child_dir(full_path),
                                    ));
                                }
                                return Err(crate::VfsError::NotFile(full_path).into());
                            }
                            if truncate {
                                if !vfs_desc.dir_perms.contains(DirPerms::MUTATE) {
                                    return Err(crate::VfsError::PermissionDenied(
                                        "mutate".to_string(),
                                    )
                                    .into());
                                }
                                if !vfs_desc.file_perms.contains(FilePerms::WRITE) {
                                    return Err(crate::VfsError::AccessDenied(full_path).into());
                                }
                                storage.write(&full_path, &[]).await?;
                            }
                        }

                        let mut new_vfs_desc = VfsDescriptor::file(full_path, file_perms);
                        new_vfs_desc.storage = vfs_desc.storage;
                        new_vfs_desc.mount_file_perms = vfs_desc.mount_file_perms;
                        Ok(HybridDescriptor::Vfs(new_vfs_desc))
                    }
                }))
            }
            HybridDescriptor::RealDir { dir, guest_path } => {
                let is_directory = oflags.contains(types::OpenFlags::DIRECTORY);
                let create = oflags.contains(types::OpenFlags::CREATE);
                let exclusive = oflags.contains(types::OpenFlags::EXCLUSIVE);
                let truncate = oflags.contains(types::OpenFlags::TRUNCATE);

                let full_guest_path = format!("{}/{}", guest_path.trim_end_matches('/'), path);

                let not_found = |e: std::io::Error| {
                    if e.kind() == std::io::ErrorKind::NotFound
                        || e.kind() == std::io::ErrorKind::PermissionDenied
                    {
                        crate::VfsError::NotFound(full_guest_path.clone())
                    } else {
                        crate::VfsError::from(e)
                    }
                };
                let restricted_sub = if is_directory {
                    self.ctx.check_open_host_files()?;
                    // RestrictedDir::open_dir checks + translates
                    dir.dir.open_dir(&path).map_err(not_found)?
                } else {
                    // Opening a file
                    let readable = flags.contains(types::DescriptorFlags::READ);
                    let writable = flags.contains(types::DescriptorFlags::WRITE);

                    // Enforce permission checks from the preopen configuration
                    if !dir.file_perms.contains(requested_file_perms(flags))
                        || (truncate && !dir.file_perms.contains(FilePerms::WRITE))
                    {
                        return Err(crate::VfsError::AccessDenied(full_guest_path).into());
                    }
                    if create && !dir.dir_perms.contains(DirPerms::MUTATE) {
                        return Err(crate::VfsError::PermissionDenied(format!(
                            "create access denied for {}",
                            full_guest_path
                        ))
                        .into());
                    }

                    self.ctx.check_open_host_files()?;
                    let mut open_opts = capfs::OpenOptions::new();
                    open_opts.read(readable);
                    open_opts.write(writable);
                    open_opts.create(create);
                    open_opts.truncate(truncate);
                    if exclusive {
                        open_opts.create_new(true);
                    }

                    // RestrictedDir::open_with checks + translates
                    let file = dir.dir.open_with(&path, &open_opts).map_err(|e| {
                        if e.kind() == std::io::ErrorKind::AlreadyExists {
                            crate::VfsError::AlreadyExists(full_guest_path.clone())
                        } else {
                            not_found(e)
                        }
                    })?;

                    if !file.metadata().is_ok_and(|m| m.is_dir()) {
                        let file = Arc::new(file);
                        let perms = dir.file_perms;
                        let max_size = dir.max_file_size;
                        self.ctx.track_open_host_file(&file)?;
                        let new_real_file = RealFile {
                            file,
                            perms,
                            readable,
                            writable,
                            max_size,
                        };
                        return Ok(done(HybridDescriptor::RealFile {
                            file: new_real_file,
                            guest_path: full_guest_path,
                        }));
                    }
                    // As on POSIX, a directory opens without O_DIRECTORY
                    // unless the open would change it, which the host
                    // refuses, so only a read-only open gets here. The
                    // handle just opened becomes the directory's, so what's
                    // returned is what was checked.
                    dir.dir
                        .subdir_from(&path, file)
                        .map_err(|_| crate::VfsError::NotFile(full_guest_path.clone()))?
                };
                self.ctx.track_open_host_file(restricted_sub.handle())?;
                let new_real_dir = RealDir {
                    dir: restricted_sub,
                    dir_perms: dir.dir_perms,
                    file_perms: dir.file_perms,
                    max_file_size: dir.max_file_size,
                };
                Ok(done(HybridDescriptor::RealDir {
                    dir: new_real_dir,
                    guest_path: full_guest_path,
                }))
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                let target = join_guest_path(guest_path, &path);
                let exclusive = oflags.contains(types::OpenFlags::EXCLUSIVE);
                let changes = flags.contains(types::DescriptorFlags::WRITE)
                    || oflags.contains(types::OpenFlags::CREATE)
                    || oflags.contains(types::OpenFlags::TRUNCATE);
                match self.ctx.resolve_from_root(&target) {
                    RootEntry::Mount { index, rest } if rest.is_empty() => {
                        if exclusive {
                            return Err(crate::VfsError::AlreadyExists(target).into());
                        }
                        let (descriptor, _) =
                            HybridVfsCtx::<S>::preopen_descriptor(&self.ctx.preopens[index]);
                        Ok(done(descriptor))
                    }
                    RootEntry::Mount { index, rest } => {
                        let rest = keep_trailing_slash(&path, rest);
                        self.with_mount(index, |s, fd| {
                            s.open_at_op(fd, path_flags, rest, oflags, flags)
                        })
                    }
                    RootEntry::Directory if exclusive => {
                        Err(crate::VfsError::AlreadyExists(target).into())
                    }
                    RootEntry::Directory if changes => Err(read_only(&target)),
                    RootEntry::Directory => {
                        Ok(done(HybridDescriptor::Synthetic { guest_path: target }))
                    }
                    RootEntry::Device(_) if exclusive => {
                        Err(crate::VfsError::AlreadyExists(target).into())
                    }
                    RootEntry::Device(_)
                        if oflags.contains(types::OpenFlags::DIRECTORY) || path.ends_with('/') =>
                    {
                        Err(crate::VfsError::NotDirectory(target).into())
                    }
                    RootEntry::Device(device) => Ok(done(HybridDescriptor::Device(device))),
                    RootEntry::NotFound if oflags.contains(types::OpenFlags::CREATE) => {
                        Err(read_only(&target))
                    }
                    RootEntry::NotFound => Err(crate::VfsError::NotFound(target).into()),
                }
            }
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }

    /// Storage has no symlinks, so reading one there fails as it does for
    /// any other kind of entry: `Invalid` (`EINVAL`) for a path that exists,
    /// which is how `realpath` (`std::fs::canonicalize`) learns a component
    /// isn't a link, and `NoEntry` for one that doesn't.
    pub(crate) fn readlink_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        path: String,
    ) -> HybridFsResult<Op<String>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.readlink_at(path),
            HybridDescriptor::Vfs(vfs_desc) => {
                if !vfs_desc.is_dir {
                    return Err(crate::VfsError::NotDirectory(vfs_desc.path.clone()).into());
                }
                let full_path = vfs_desc.resolve_path(&path)?;
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    storage.stat(&full_path).await?;
                    Err(crate::VfsError::InvalidPath(full_path).into())
                }))
            }
            HybridDescriptor::RealDir { dir, .. } => {
                let target = dir.dir.read_link(&path)?;
                Ok(done(target.to_string_lossy().into_owned()))
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                let target = join_guest_path(guest_path, &path);
                match self.ctx.resolve_from_root(&target) {
                    RootEntry::Mount { index, rest } if !rest.is_empty() => {
                        self.with_mount(index, |s, fd| s.readlink_at_op(fd, rest))
                    }
                    RootEntry::NotFound => Err(crate::VfsError::NotFound(target).into()),
                    // Nothing in the root is a symlink.
                    _ => Err(crate::VfsError::InvalidPath(target).into()),
                }
            }
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }

    pub(crate) fn remove_directory_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        path: String,
    ) -> HybridFsResult<Op<()>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.remove_directory_at(path),
            HybridDescriptor::Vfs(vfs_desc) => {
                if !vfs_desc.is_dir {
                    return Err(crate::VfsError::NotDirectory(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.dir_perms.contains(DirPerms::MUTATE) {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                let full_path = vfs_desc.resolve_path(&path)?;
                let index = vfs_desc.storage;
                let unlinked = self.ctx.open_files().unlinked_under(index, &full_path);
                let storage = self.ctx.storage_for(vfs_desc).clone();
                let open_files = self.ctx.open_files.clone();
                Ok(op(async move {
                    crate::wasi_impl::remove_dir(&storage, &full_path, unlinked, |path| {
                        crate::hybrid::lock(&open_files).set_linked(index, path, true);
                    })
                    .await?;
                    Ok(())
                }))
            }
            HybridDescriptor::RealDir { dir, .. } => {
                if !dir.dir_perms.contains(DirPerms::MUTATE) {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                dir.dir.remove_dir(&path)?;
                Ok(done(()))
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                let dir = guest_path.clone();
                self.root_mutation(&dir, &path, false, |s, fd, rest| {
                    s.remove_directory_at_op(fd, rest)
                })
            }
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }

    /// Push a descriptor `open_at_op` opened, counting it if it's a VFS file.
    pub(crate) fn push_opened(
        &mut self,
        opened: HybridDescriptor,
    ) -> HybridFsResult<Resource<HybridDescriptor>> {
        let file = match &opened {
            HybridDescriptor::Vfs(desc) if !desc.is_dir => Some((desc.storage, desc.path.clone())),
            _ => None,
        };
        let resource = self.table.push(opened)?;
        if let Some((storage, path)) = file {
            self.ctx.count_open(storage, &path);
        }
        Ok(resource)
    }

    /// Close a descriptor. Returns the deletion to await if it was the last
    /// one on a file unlinked while open.
    pub(crate) fn close_op(
        &mut self,
        fd: Resource<HybridDescriptor>,
    ) -> wasmtime::Result<Option<Op<()>>> {
        let desc = match self.table.delete(fd)? {
            HybridDescriptor::Vfs(desc) => desc,
            HybridDescriptor::GuestFs(desc) => return Ok(desc.close()),
            _ => return Ok(None),
        };
        if desc.is_dir || !self.ctx.count_close(desc.storage, &desc.path) {
            return Ok(None);
        }
        let storage = self.ctx.storage_for(&desc).clone();
        // Nothing is left to report a failure to.
        Ok(Some(op(async move {
            let _ = storage.delete(&desc.path).await;
            Ok(())
        })))
    }

    pub(crate) fn rename_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        old_path: String,
        new_fd: &Resource<HybridDescriptor>,
        new_path: String,
    ) -> HybridFsResult<Op<()>> {
        let old_descriptor = self.table.get(fd)?;
        let new_descriptor = self.table.get(new_fd)?;

        // Both descriptors must be the same type (both VFS or both real)
        match (old_descriptor, new_descriptor) {
            (HybridDescriptor::Vfs(old_vfs), HybridDescriptor::Vfs(new_vfs)) => {
                if !old_vfs.is_dir || !new_vfs.is_dir {
                    return Err(crate::VfsError::NotDirectory("descriptor".to_string()).into());
                }
                if !old_vfs.dir_perms.contains(DirPerms::MUTATE)
                    || !new_vfs.dir_perms.contains(DirPerms::MUTATE)
                {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                if old_vfs.storage != new_vfs.storage {
                    return Err(crate::VfsError::CrossDevice(
                        "rename between storages".to_string(),
                    )
                    .into());
                }
                let old_full = old_vfs.resolve_path(&old_path)?;
                let new_full = new_vfs.resolve_path(&new_path)?;
                if self
                    .ctx
                    .open_files()
                    .is_unlinked(old_vfs.storage, &old_full)
                {
                    return Err(crate::VfsError::NotFound(old_full).into());
                }
                if !self
                    .ctx
                    .open_files()
                    .unlinked_under(old_vfs.storage, &old_full)
                    .is_empty()
                {
                    return Err(crate::VfsError::Busy(old_full).into());
                }
                let storage = self.ctx.storage_for(old_vfs).clone();
                // The renamed file takes the new name, so closing descriptors
                // left open on an unlinked file there must not delete it.
                self.ctx
                    .open_files()
                    .set_linked(new_vfs.storage, &new_full, true);
                Ok(op(async move {
                    storage.rename(&old_full, &new_full).await?;
                    Ok(())
                }))
            }
            (
                HybridDescriptor::RealDir { dir: old_dir, .. },
                HybridDescriptor::RealDir { dir: new_dir, .. },
            ) => {
                if !old_dir.dir_perms.contains(DirPerms::MUTATE)
                    || !new_dir.dir_perms.contains(DirPerms::MUTATE)
                {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                // RestrictedDir::rename checks + translates both sides
                old_dir.dir.rename(&old_path, &new_dir.dir, &new_path)?;
                Ok(done(()))
            }
            (HybridDescriptor::GuestFs(old), HybridDescriptor::GuestFs(new)) => {
                old.rename_at(old_path, new, new_path)
            }
            // Nothing above the mounts can be renamed or replaced.
            (HybridDescriptor::Synthetic { guest_path }, _)
            | (_, HybridDescriptor::Synthetic { guest_path }) => Err(read_only(guest_path)),
            _ => {
                // Cross-filesystem rename not supported
                Err(crate::VfsError::CrossDevice("rename between filesystems".to_string()).into())
            }
        }
    }

    pub(crate) fn link_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        old_flags: types::PathFlags,
        old_path: String,
        new_fd: &Resource<HybridDescriptor>,
        new_path: String,
    ) -> HybridFsResult<Op<()>> {
        match (self.table.get(fd)?, self.table.get(new_fd)?) {
            (HybridDescriptor::GuestFs(old), HybridDescriptor::GuestFs(new)) => {
                old.link_at(old_flags, old_path, new, new_path)
            }
            // A link from one filesystem to another is `EXDEV`, which a
            // program that can copy instead (pnpm) takes as its cue to.
            (HybridDescriptor::GuestFs(_), _) | (_, HybridDescriptor::GuestFs(_)) => {
                Err(crate::VfsError::CrossDevice("link between filesystems".to_string()).into())
            }
            (HybridDescriptor::Vfs(old), HybridDescriptor::Vfs(new))
                if old.storage != new.storage =>
            {
                Err(crate::VfsError::CrossDevice("link between storages".to_string()).into())
            }
            _ => {
                link_at_now()?;
                Ok(done(()))
            }
        }
    }

    /// Whether `a` and `b` are the same object, if both are a guest
    /// filesystem's: the guest is asked. `None` for any other two.
    pub(crate) fn guest_fs_same_object(
        &mut self,
        a: &Resource<HybridDescriptor>,
        b: &Resource<HybridDescriptor>,
    ) -> wasmtime::Result<Option<Op<bool>>> {
        Ok(match (self.table.get(a)?, self.table.get(b)?) {
            (HybridDescriptor::GuestFs(a), HybridDescriptor::GuestFs(b)) => {
                Some(a.is_same_object(b))
            }
            _ => None,
        })
    }

    pub(crate) fn symlink_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        old_path: String,
        new_path: String,
    ) -> HybridFsResult<Op<()>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.symlink_at(old_path, new_path),
            HybridDescriptor::Vfs(_) => {
                Err(crate::VfsError::PermissionDenied("symlinks not supported".to_string()).into())
            }
            // Links written into a host directory would outlive the sandbox,
            // and host tools reading it later follow them, so the guest
            // can't create any (as on VFS preopens).
            HybridDescriptor::RealDir { .. } => {
                Err(crate::VfsError::PermissionDenied("symlinks not supported".to_string()).into())
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => Err(read_only(guest_path)),
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }

    pub(crate) fn unlink_file_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        path: String,
    ) -> HybridFsResult<Op<()>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.unlink_file_at(path),
            HybridDescriptor::Vfs(vfs_desc) => {
                if !vfs_desc.is_dir {
                    return Err(crate::VfsError::NotDirectory(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.dir_perms.contains(DirPerms::MUTATE) {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                let full_path = vfs_desc.resolve_path(&path)?;
                let mut open_files = self.ctx.open_files();
                if open_files.is_unlinked(vfs_desc.storage, &full_path) {
                    return Err(crate::VfsError::NotFound(full_path).into());
                }
                if open_files.is_open(vfs_desc.storage, &full_path) {
                    // Keep the contents for the open descriptors; the last to
                    // close deletes them.
                    open_files.set_linked(vfs_desc.storage, &full_path, false);
                    return Ok(done(()));
                }
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    storage.delete(&full_path).await?;
                    Ok(())
                }))
            }
            HybridDescriptor::RealDir { dir, .. } => {
                if !dir.dir_perms.contains(DirPerms::MUTATE) {
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                dir.dir.remove_file(&path)?;
                Ok(done(()))
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                let dir = guest_path.clone();
                self.root_mutation(&dir, &path, false, |s, fd, rest| {
                    s.unlink_file_at_op(fd, rest)
                })
            }
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }

    pub(crate) fn is_same_object_now(
        &mut self,
        a: &Resource<HybridDescriptor>,
        b: &Resource<HybridDescriptor>,
    ) -> wasmtime::Result<bool> {
        let desc_a = self.table.get(a)?;
        let desc_b = self.table.get(b)?;
        match (desc_a, desc_b) {
            (HybridDescriptor::Vfs(a), HybridDescriptor::Vfs(b)) => Ok(a.storage == b.storage
                && crate::wasi_impl::vfs_identity(&a.path)
                    == crate::wasi_impl::vfs_identity(&b.path)),
            (HybridDescriptor::Vfs(_), _) | (_, HybridDescriptor::Vfs(_)) => Ok(false),
            (
                HybridDescriptor::Synthetic { guest_path: a },
                HybridDescriptor::Synthetic { guest_path: b },
            ) => Ok(a == b),
            (HybridDescriptor::Device(a), HybridDescriptor::Device(b)) => Ok(a == b),
            #[cfg(unix)]
            _ => Ok(match (real_metadata(desc_a), real_metadata(desc_b)) {
                (Some(a), Some(b)) => {
                    use capfs::MetadataExt;
                    (a.dev(), a.ino()) == (b.dev(), b.ino())
                }
                _ => false,
            }),
            #[cfg(not(unix))]
            _ => Ok(desc_a.path() == desc_b.path()),
        }
    }

    pub(crate) fn metadata_hash_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
    ) -> HybridFsResult<Op<types::MetadataHashValue>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => Ok(d.metadata_hash()),
            HybridDescriptor::Vfs(vfs_desc) => {
                let path = vfs_desc.path.clone();
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    let meta = storage.identity(&path).await?;
                    let hash = crate::wasi_impl::vfs_metadata_hash(&path, &meta);
                    Ok(types::MetadataHashValue {
                        lower: hash,
                        upper: 0,
                    })
                }))
            }
            HybridDescriptor::RealDir { dir, guest_path } => {
                let meta = dir.dir.dir_metadata()?;
                let hash = real_metadata_hash(guest_path, &meta);
                Ok(done(types::MetadataHashValue {
                    lower: hash,
                    upper: 0,
                }))
            }
            HybridDescriptor::RealFile { file, guest_path } => {
                let meta = capfs::Metadata::from_file(&file.file)?;
                let hash = real_metadata_hash(guest_path, &meta);
                Ok(done(types::MetadataHashValue {
                    lower: hash,
                    upper: 0,
                }))
            }
            HybridDescriptor::Synthetic { guest_path } => Ok(done(synthetic_hash(guest_path))),
            HybridDescriptor::Device(device) => Ok(done(synthetic_hash(device.path()))),
        }
    }

    pub(crate) fn metadata_hash_at_op(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        path_flags: types::PathFlags,
        path: String,
    ) -> HybridFsResult<Op<types::MetadataHashValue>> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => d.metadata_hash_at(path_flags, path),
            HybridDescriptor::Vfs(vfs_desc) => {
                let full_path = vfs_desc.resolve_path(&path)?;
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(op(async move {
                    let meta = storage.identity(&full_path).await?;
                    let hash = crate::wasi_impl::vfs_metadata_hash(&full_path, &meta);
                    Ok(types::MetadataHashValue {
                        lower: hash,
                        upper: 0,
                    })
                }))
            }
            HybridDescriptor::RealDir { dir, guest_path } => {
                let meta = dir.dir.metadata(&path)?;
                let full_path = format!("{}/{}", guest_path, path);
                let hash = real_metadata_hash(&full_path, &meta);
                Ok(done(types::MetadataHashValue {
                    lower: hash,
                    upper: 0,
                }))
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                let target = join_guest_path(guest_path, &path);
                match self.ctx.resolve_from_root(&target) {
                    RootEntry::Mount { index, rest } if rest.is_empty() => {
                        self.with_mount(index, |s, fd| s.metadata_hash_op(fd))
                    }
                    RootEntry::Mount { index, rest } => {
                        self.with_mount(index, |s, fd| s.metadata_hash_at_op(fd, path_flags, rest))
                    }
                    RootEntry::Directory | RootEntry::Device(_) => {
                        Ok(done(synthetic_hash(&target)))
                    }
                    RootEntry::NotFound => Err(crate::VfsError::NotFound(target).into()),
                }
            }
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }
}

// ============================================================================
// Shared by the p2 and p3 bindings
// ============================================================================

/// A pending directory listing, from [`HybridVfsState::directory_entries`].
pub(crate) type DirectoryListing = std::pin::Pin<
    Box<dyn std::future::Future<Output = HybridFsResult<HybridReaddirIterator>> + Send>,
>;

impl<S: VfsStorage + Clone + 'static> HybridVfsState<'_, S> {
    /// List the directory `fd`, after its permission checks.
    ///
    /// The checks run now; the returned future does the listing and borrows
    /// nothing, so the p3 bindings can drive it from a stream producer. A
    /// filesystem guest's directory isn't listed whole: its entries are
    /// taken a page at a time as they are read.
    pub(crate) fn directory_entries(
        &self,
        fd: &Resource<HybridDescriptor>,
    ) -> HybridFsResult<DirectoryListing> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => {
                let listing = d.read_directory();
                Ok(Box::pin(async move {
                    listing.await.map(HybridReaddirIterator::paged)
                }))
            }
            HybridDescriptor::Vfs(vfs_desc) => {
                if !vfs_desc.is_dir {
                    return Err(crate::VfsError::NotDirectory(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.dir_perms.contains(DirPerms::READ) {
                    return Err(crate::VfsError::PermissionDenied("read".to_string()).into());
                }
                let path = vfs_desc.path.clone();
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(Box::pin(async move {
                    let vfs_entries = storage.list(&path).await?;
                    Ok(HybridReaddirIterator::new(
                        vfs_entries
                            .into_iter()
                            .map(|e| types::DirectoryEntry {
                                name: e.name,
                                type_: if e.metadata.is_dir {
                                    types::DescriptorType::Directory
                                } else {
                                    types::DescriptorType::RegularFile
                                },
                            })
                            .collect(),
                    ))
                }))
            }
            HybridDescriptor::RealDir { dir, .. } => {
                if !dir.dir_perms.contains(DirPerms::READ) {
                    return Err(crate::VfsError::PermissionDenied("read".to_string()).into());
                }

                // RestrictedDir::entries() handles filtering + RestrictedDir::guest_name()
                // handles the reverse translation — no manual file_map logic needed.
                let raw_entries = dir.dir.entries()?;

                let mut entries = Vec::new();
                for entry in raw_entries {
                    let name = dir.dir.guest_name(&entry);
                    let file_type = entry.file_type()?;
                    let type_ = if file_type.is_dir() {
                        types::DescriptorType::Directory
                    } else if file_type.is_symlink() {
                        types::DescriptorType::SymbolicLink
                    } else if file_type.is_file() {
                        types::DescriptorType::RegularFile
                    } else {
                        types::DescriptorType::Unknown
                    };
                    entries.push(types::DirectoryEntry { name, type_ });
                }

                Ok(Box::pin(std::future::ready(Ok(
                    HybridReaddirIterator::new(entries),
                ))))
            }
            HybridDescriptor::RealFile { guest_path, .. } => {
                Err(crate::VfsError::NotDirectory(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                let entries = self
                    .ctx
                    .synthetic_children(guest_path)
                    .into_iter()
                    .map(|(name, kind)| types::DirectoryEntry {
                        name,
                        type_: match kind {
                            EntryKind::Directory => types::DescriptorType::Directory,
                            EntryKind::File => types::DescriptorType::RegularFile,
                            EntryKind::Device => types::DescriptorType::CharacterDevice,
                        },
                    })
                    .collect();
                Ok(Box::pin(std::future::ready(Ok(
                    HybridReaddirIterator::new(entries),
                ))))
            }
            HybridDescriptor::Device(device) => {
                Err(crate::VfsError::NotDirectory(device.path().to_owned()).into())
            }
        }
    }

    /// A read stream over the file `fd` from `offset`, after its permission
    /// checks.
    pub(crate) fn input_stream(
        &self,
        fd: &Resource<HybridDescriptor>,
        offset: types::Filesize,
    ) -> HybridFsResult<DynInputStream> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => Ok(Box::new(d.input_stream(offset)?)),
            HybridDescriptor::Vfs(vfs_desc) => {
                if vfs_desc.is_dir {
                    return Err(crate::VfsError::NotFile(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.file_perms.contains(FilePerms::READ) {
                    return Err(crate::VfsError::PermissionDenied("read".to_string()).into());
                }
                let path = vfs_desc.path.clone();
                let storage = self.ctx.storage_for(vfs_desc).clone();
                let stream = VfsInputStream::new(storage, path, offset);
                Ok(Box::new(stream))
            }
            HybridDescriptor::RealDir { guest_path, .. } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            HybridDescriptor::Device(device) => Ok(Box::new(DeviceInputStream(*device))),
            HybridDescriptor::RealFile { file, .. } => {
                if !file.readable {
                    return Err(crate::VfsError::PermissionDenied("read".to_string()).into());
                }
                let file_arc = Arc::clone(&file.file);
                let stream = RealFileInputStream::new(file_arc, offset);
                Ok(Box::new(stream))
            }
        }
    }

    /// A write stream over the file `fd`, at `offset` or appending when it is
    /// `None`, after its permission checks.
    pub(crate) fn output_stream(
        &mut self,
        fd: &Resource<HybridDescriptor>,
        offset: Option<types::Filesize>,
    ) -> HybridFsResult<DynOutputStream> {
        let descriptor = self.table.get(fd)?;
        match descriptor {
            HybridDescriptor::GuestFs(d) => Ok(Box::new(d.output_stream(offset)?)),
            HybridDescriptor::Vfs(vfs_desc) => {
                if vfs_desc.is_dir {
                    return Err(crate::VfsError::NotFile(vfs_desc.path.clone()).into());
                }
                if !vfs_desc.file_perms.contains(FilePerms::WRITE) {
                    return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
                }
                let path = vfs_desc.path.clone();
                let storage = self.ctx.storage_for(vfs_desc).clone();
                Ok(Box::new(match offset {
                    Some(offset) => VfsOutputStream::write_at(storage, path, offset),
                    None => VfsOutputStream::append(storage, path),
                }))
            }
            HybridDescriptor::RealDir { guest_path, .. } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            HybridDescriptor::Synthetic { guest_path } => {
                Err(crate::VfsError::NotFile(guest_path.clone()).into())
            }
            HybridDescriptor::Device(_) => Ok(Box::new(DiscardOutputStream)),
            HybridDescriptor::RealFile { file, .. } => {
                if !file.writable {
                    return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
                }
                let max_size = file.max_size;
                match offset {
                    Some(offset) => Ok(Box::new(RealFileOutputStream::write_at(
                        Arc::clone(&file.file),
                        offset,
                        max_size,
                    ))),
                    None => {
                        // A handle of its own, opened for appending, so the
                        // OS appends atomically even with other writers on
                        // the host file. It counts as an open host file.
                        self.ctx.check_open_host_files()?;
                        let appender = Arc::new(reopen_for_append(&file.file)?);
                        self.ctx.track_open_host_file(&appender)?;
                        Ok(Box::new(RealFileOutputStream::append(appender, max_size)))
                    }
                }
            }
        }
    }
}

// ============================================================================
// types::HostDirectoryEntryStream Implementation
// ============================================================================

impl<S: VfsStorage + Clone + 'static> types::HostDirectoryEntryStream for HybridVfsState<'_, S> {
    async fn read_directory_entry(
        &mut self,
        stream: Resource<HybridReaddirIterator>,
    ) -> HybridFsResult<Option<types::DirectoryEntry>> {
        loop {
            let iterator = self.table.get_mut(&stream)?;
            if let Some(entry) = iterator.next() {
                return Ok(Some(entry));
            }
            let Some(page) = iterator.next_page() else {
                return Ok(None);
            };
            let page = page.await;
            self.table.get_mut(&stream)?.turn(page)?;
        }
    }

    fn drop(&mut self, stream: Resource<HybridReaddirIterator>) -> wasmtime::Result<()> {
        self.table.delete(stream)?;
        Ok(())
    }
}

/// `rest`, the part of `path` inside a mount, with `path`'s trailing `/`,
/// which resolving from the root drops and which names a directory.
fn keep_trailing_slash(path: &str, rest: String) -> String {
    if path.ends_with('/') {
        format!("{rest}/")
    } else {
        rest
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::hybrid::HybridVfsCtx;
    use crate::storage::{ArcStorage, InMemoryStorage};
    use types::HostDescriptor;
    use wasmtime::component::ResourceTable;

    fn borrow(fd: &Resource<HybridDescriptor>) -> Resource<HybridDescriptor> {
        Resource::new_borrow(fd.rep())
    }

    fn vfs_err(err: HybridFsError) -> crate::VfsError {
        err.0
    }

    /// Every entry of a listing that has them all at hand.
    fn listed(mut listing: HybridReaddirIterator) -> Vec<types::DirectoryEntry> {
        std::iter::from_fn(|| listing.next()).collect()
    }

    /// Open the preopen at `index`, as the guest's libc does at startup.
    fn preopen(
        state: &mut HybridVfsState<'_, ArcStorage>,
        index: usize,
    ) -> Resource<HybridDescriptor> {
        let mut dirs = preopens::Host::get_directories(state).unwrap();
        dirs.swap_remove(index).0
    }

    async fn open(
        state: &mut HybridVfsState<'_, ArcStorage>,
        dir: &Resource<HybridDescriptor>,
        path: &str,
        oflags: types::OpenFlags,
        flags: types::DescriptorFlags,
    ) -> HybridFsResult<Resource<HybridDescriptor>> {
        state
            .open_at(
                borrow(dir),
                types::PathFlags::empty(),
                path.to_string(),
                oflags,
                flags,
            )
            .await
    }

    fn storage() -> ArcStorage {
        ArcStorage::new(Arc::new(InMemoryStorage::new()))
    }

    /// A context with `/tmp` and `/mnt/data` mounts and the root, which is the
    /// last preopen.
    fn rooted_ctx() -> HybridVfsCtx<ArcStorage> {
        let mut ctx = HybridVfsCtx::new(storage());
        ctx.add_vfs_preopen("/tmp", DirPerms::all(), FilePerms::all());
        ctx.add_vfs_preopen("/mnt/data", DirPerms::all(), FilePerms::all());
        ctx.add_root();
        ctx
    }

    fn is_err<T>(result: HybridFsResult<T>, pred: impl Fn(&crate::VfsError) -> bool) -> bool {
        result.map(drop).map_err(vfs_err).is_err_and(|e| pred(&e))
    }

    /// `realpath` reads every component as a link and takes `EINVAL` to mean
    /// it isn't one, so storage (which has no links) must answer that for
    /// what exists, from a mount or through the root.
    #[tokio::test]
    async fn reading_a_link_in_storage_says_whether_the_path_exists() {
        let mut ctx = rooted_ctx();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let tmp = preopen(&mut state, 0);
        let root = preopen(&mut state, 2);
        state
            .create_directory_at(borrow(&tmp), "dir".to_string())
            .await
            .unwrap();

        for (dir, path) in [(&tmp, "dir"), (&root, "tmp/dir"), (&root, "tmp")] {
            let link = state.readlink_at(borrow(dir), path.to_string()).await;
            assert!(
                is_err(link, |e| matches!(e, crate::VfsError::InvalidPath(_))),
                "{path}"
            );
        }
        for (dir, path) in [(&tmp, "missing"), (&root, "tmp/missing")] {
            let link = state.readlink_at(borrow(dir), path.to_string()).await;
            assert!(
                is_err(link, |e| matches!(e, crate::VfsError::NotFound(_))),
                "{path}"
            );
        }
    }

    /// A trailing `/` names a directory, from a mount or through the root:
    /// a file there is ENOTDIR (what keeps a shell's `*/` to directories),
    /// creating there is EISDIR, and a directory still can't be opened to
    /// write.
    #[tokio::test]
    async fn a_trailing_slash_names_a_directory() {
        let mut ctx = rooted_ctx();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let tmp = preopen(&mut state, 0);
        let root = preopen(&mut state, 2);
        state.ctx.storages[&0].write("/tmp/f", b"hi").await.unwrap();
        state
            .create_directory_at(borrow(&tmp), "d".to_string())
            .await
            .unwrap();
        let not_dir = |e: &crate::VfsError| matches!(e, crate::VfsError::NotDirectory(_));
        let is_dir = |e: &crate::VfsError| matches!(e, crate::VfsError::NotFile(_));
        let read = types::DescriptorFlags::READ;
        let write = types::DescriptorFlags::WRITE;
        let none = types::OpenFlags::empty();
        let create = types::OpenFlags::CREATE;

        for (dir, prefix) in [(&tmp, ""), (&root, "tmp/")] {
            let stat = |p: &str| format!("{prefix}{p}");
            let f = state
                .stat_at(borrow(dir), types::PathFlags::empty(), stat("f/"))
                .await;
            assert!(is_err(f, not_dir), "{prefix}");
            let d = state
                .stat_at(borrow(dir), types::PathFlags::empty(), stat("d/"))
                .await
                .unwrap();
            assert_eq!(d.type_, types::DescriptorType::Directory);

            let f = open(&mut state, dir, &stat("f/"), none, read).await;
            assert!(is_err(f, not_dir), "{prefix}");
            open(&mut state, dir, &stat("d/"), none, read)
                .await
                .unwrap();
            let d = open(&mut state, dir, &stat("d/"), none, write).await;
            assert!(is_err(d, is_dir), "{prefix}");
            let new = open(&mut state, dir, &stat("new/"), create, write).await;
            assert!(is_err(new, is_dir), "{prefix}");
            let d = open(&mut state, dir, &stat("d/"), create, read).await;
            assert!(is_err(d, is_dir), "{prefix}");
        }
        assert!(!state.ctx.storages[&0].exists("/tmp/new").await.unwrap());
    }

    #[tokio::test]
    async fn the_root_lists_and_stats_the_mounts() {
        let mut ctx = rooted_ctx();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let dirs = preopens::Host::get_directories(&mut state).unwrap();
        assert_eq!(dirs.last().unwrap().1, "/");
        let root = preopen(&mut state, 2);

        let stat = state.stat(borrow(&root)).await.unwrap();
        assert_eq!(stat.type_, types::DescriptorType::Directory);
        let listing = listed(state.directory_entries(&root).unwrap().await.unwrap());
        let names: Vec<_> = listing.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["tmp", "mnt", "dev"]);

        for (path, type_) in [
            ("tmp", types::DescriptorType::Directory),
            ("mnt", types::DescriptorType::Directory),
            ("mnt/data", types::DescriptorType::Directory),
            ("dev", types::DescriptorType::Directory),
            ("dev/null", types::DescriptorType::CharacterDevice),
            ("./dev/../tmp", types::DescriptorType::Directory),
        ] {
            let stat = state
                .stat_at(borrow(&root), types::PathFlags::empty(), path.to_string())
                .await
                .unwrap();
            assert_eq!(stat.type_, type_, "{path}");
        }

        // A file under a mount is reached through the root too.
        state.ctx.storages[&0].write("/tmp/f", b"hi").await.unwrap();
        let f = open(
            &mut state,
            &root,
            "tmp/f",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await
        .unwrap();
        assert_eq!(state.read(f, 10, 0).await.unwrap().0, b"hi");
    }

    #[tokio::test]
    async fn the_root_is_read_only_outside_the_mounts() {
        let mut ctx = rooted_ctx();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let root = preopen(&mut state, 2);
        let denied = |e: &crate::VfsError| matches!(e, crate::VfsError::PermissionDenied(_));
        let missing = |e: &crate::VfsError| matches!(e, crate::VfsError::NotFound(_));

        // Creating or writing anything above the mounts fails.
        let create = open(
            &mut state,
            &root,
            "new.txt",
            types::OpenFlags::CREATE,
            types::DescriptorFlags::WRITE,
        )
        .await;
        assert!(is_err(create, denied));
        let write_dir = open(
            &mut state,
            &root,
            "mnt",
            types::OpenFlags::DIRECTORY,
            types::DescriptorFlags::WRITE,
        )
        .await;
        assert!(is_err(write_dir, denied));
        let mkdir = state.create_directory_at(borrow(&root), "etc".into()).await;
        assert!(is_err(mkdir, denied));
        let mkdir = state.create_directory_at(borrow(&root), "mnt".into()).await;
        assert!(is_err(mkdir, denied));
        let rmdir = state.remove_directory_at(borrow(&root), "tmp".into()).await;
        assert!(is_err(rmdir, denied));
        let unlink = state.unlink_file_at(borrow(&root), "dev/null".into()).await;
        assert!(is_err(unlink, denied));
        let unlink = state
            .unlink_file_at(borrow(&root), "etc/passwd".into())
            .await;
        assert!(is_err(unlink, missing));
        let rename = state
            .rename_at(borrow(&root), "tmp".into(), borrow(&root), "tmp2".into())
            .await;
        assert!(is_err(rename, denied));
        let symlink = state
            .symlink_at(borrow(&root), "tmp".into(), "link".into())
            .await;
        assert!(is_err(symlink, denied));

        // Paths outside every mount don't exist.
        let passwd = open(
            &mut state,
            &root,
            "etc/passwd",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await;
        assert!(is_err(passwd, missing));
        let stat = state
            .stat_at(borrow(&root), types::PathFlags::empty(), "etc".into())
            .await;
        assert!(is_err(stat, missing));

        // Inside a mount, the root hands changes to it.
        state
            .create_directory_at(borrow(&root), "tmp/sub".into())
            .await
            .unwrap();
        assert!(state.ctx.storages[&0].exists("/tmp/sub").await.unwrap());
    }

    #[tokio::test]
    async fn dev_devices_read_and_discard() {
        let mut ctx = rooted_ctx();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let root = preopen(&mut state, 2);
        let rw = types::DescriptorFlags::READ | types::DescriptorFlags::WRITE;
        for (path, expect) in [("dev/null", None), ("dev/zero", Some(0u8))] {
            let fd = open(&mut state, &root, path, types::OpenFlags::TRUNCATE, rw)
                .await
                .unwrap();
            let stat = state.stat(borrow(&fd)).await.unwrap();
            assert_eq!(stat.type_, types::DescriptorType::CharacterDevice);
            assert_eq!(
                state.write(borrow(&fd), b"gone".to_vec(), 0).await.unwrap(),
                4
            );
            let (bytes, eof) = state.read(borrow(&fd), 8, 0).await.unwrap();
            match expect {
                None => assert!(bytes.is_empty() && eof, "{path}"),
                Some(b) => assert_eq!(bytes, [b; 8], "{path}"),
            }
        }

        // A huge read is capped, like every other read path.
        let urandom = open(
            &mut state,
            &root,
            "dev/urandom",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await
        .unwrap();
        let (bytes, eof) = state.read(borrow(&urandom), u64::MAX, 0).await.unwrap();
        assert_eq!(bytes.len(), MAX_READ_CHUNK);
        assert!(!eof);
        assert!(bytes.iter().any(|&b| b != 0));
        let mut stream = state.input_stream(&urandom, 0).unwrap();
        assert_eq!(stream.read(usize::MAX).unwrap().len(), MAX_READ_CHUNK);

        // A device can't be created exclusively or opened as a directory.
        let excl = open(
            &mut state,
            &root,
            "dev/null",
            types::OpenFlags::CREATE | types::OpenFlags::EXCLUSIVE,
            rw,
        )
        .await;
        assert!(is_err(excl, |e| matches!(
            e,
            crate::VfsError::AlreadyExists(_)
        )));
    }

    /// A single-file volume at the top level mounts a restricted view of its
    /// host directory at `/`; the root still comes up and serves the file.
    #[tokio::test]
    async fn the_root_serves_a_top_level_file_volume() {
        let temp = tempfile::tempdir().unwrap();
        let host_file = temp.path().join("settings.json");
        std::fs::write(&host_file, b"{}").unwrap();
        std::fs::write(temp.path().join("secret"), b"no").unwrap();
        let mut ctx = HybridVfsCtx::new(storage());
        ctx.add_vfs_preopen("/tmp", DirPerms::all(), FilePerms::all());
        ctx.add_real_file_preopen_path(
            "/cfg.json",
            &host_file,
            DirPerms::READ,
            FilePerms::READ,
            None,
        )
        .unwrap();
        ctx.add_root();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);

        // The guest gets one preopen at `/`: the root.
        let dirs = preopens::Host::get_directories(&mut state).unwrap();
        let paths: Vec<_> = dirs.iter().map(|(_, p)| p.as_str()).collect();
        assert_eq!(paths, ["/tmp", "/"]);
        let root = preopen(&mut state, 1);

        let listing = listed(state.directory_entries(&root).unwrap().await.unwrap());
        let entries: Vec<_> = listing.iter().map(|e| (e.name.as_str(), e.type_)).collect();
        assert_eq!(
            entries,
            [
                ("tmp", types::DescriptorType::Directory),
                ("cfg.json", types::DescriptorType::RegularFile),
                ("dev", types::DescriptorType::Directory),
            ]
        );
        let cfg = open(
            &mut state,
            &root,
            "cfg.json",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await
        .unwrap();
        assert_eq!(state.read(cfg, 10, 0).await.unwrap().0, b"{}");
        open(
            &mut state,
            &root,
            "dev/null",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await
        .unwrap();
        // The rest of the host directory stays hidden.
        let secret = open(
            &mut state,
            &root,
            "secret",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await;
        assert!(is_err(secret, |e| matches!(
            e,
            crate::VfsError::NotFound(_)
        )));
    }

    /// `touch /dev/null` succeeds and changes nothing, as on an open device;
    /// a device isn't a directory.
    #[tokio::test]
    async fn devices_can_be_touched_but_not_entered() {
        let mut ctx = rooted_ctx();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let root = preopen(&mut state, 2);
        let now = types::NewTimestamp::Now;
        state
            .set_times_at(
                borrow(&root),
                types::PathFlags::empty(),
                "dev/null".into(),
                now,
                now,
            )
            .await
            .unwrap();
        let entered = open(
            &mut state,
            &root,
            "dev/null/",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await;
        assert!(is_err(entered, |e| matches!(
            e,
            crate::VfsError::NotDirectory(_)
        )));
    }

    #[tokio::test]
    async fn a_mount_at_dev_or_root_wins() {
        let mut ctx = HybridVfsCtx::new(storage());
        ctx.add_vfs_preopen("/dev", DirPerms::all(), FilePerms::all());
        ctx.add_root();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let root = preopen(&mut state, 1);
        let null = open(
            &mut state,
            &root,
            "dev/null",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await;
        assert!(is_err(null, |e| matches!(e, crate::VfsError::NotFound(_))));

        let mut ctx = HybridVfsCtx::new(storage());
        ctx.add_vfs_preopen("/", DirPerms::all(), FilePerms::all());
        ctx.add_root();
        assert_eq!(ctx.preopens.len(), 1);
    }

    #[tokio::test]
    async fn read_only_file_perms_refuse_write_opens() {
        let mut ctx = HybridVfsCtx::new(storage());
        ctx.add_vfs_preopen("/data", DirPerms::all(), FilePerms::READ);
        ctx.storages[&0].write("/data/f", b"x").await.unwrap();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let data = preopen(&mut state, 0);

        let write = types::DescriptorFlags::WRITE;
        for oflags in [types::OpenFlags::empty(), types::OpenFlags::CREATE] {
            for path in ["f", "new"] {
                let err = open(&mut state, &data, path, oflags, write).await;
                assert!(
                    matches!(
                        err.map(drop).map_err(vfs_err),
                        Err(crate::VfsError::AccessDenied(_))
                    ),
                    "{path} {oflags:?}"
                );
            }
        }
        let err = open(
            &mut state,
            &data,
            "f",
            types::OpenFlags::TRUNCATE,
            types::DescriptorFlags::READ,
        )
        .await;
        assert!(matches!(
            err.map(drop).map_err(vfs_err),
            Err(crate::VfsError::AccessDenied(_))
        ));
        assert_eq!(state.ctx.storages[&0].read("/data/f").await.unwrap(), b"x");

        // File permissions don't apply to opening subdirectories.
        state.ctx.storages[&0].mkdir("/data/sub").await.unwrap();
        open(
            &mut state,
            &data,
            "sub",
            types::OpenFlags::DIRECTORY,
            types::DescriptorFlags::READ | types::DescriptorFlags::WRITE,
        )
        .await
        .unwrap();

        open(
            &mut state,
            &data,
            "f",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn vfs_paths_stay_inside_their_preopen() {
        let mut ctx = HybridVfsCtx::new(storage());
        ctx.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());
        ctx.storages[&0].write("/outside", b"secret").await.unwrap();
        ctx.storages[&0].mkdir("/data/sub").await.unwrap();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let data = preopen(&mut state, 0);
        let read = types::DescriptorFlags::READ;
        let none = types::OpenFlags::empty();

        for path in ["../outside", "sub/../../outside", "/outside", "/data/sub"] {
            let err = open(&mut state, &data, path, none, read).await;
            assert!(
                matches!(
                    err.map(drop).map_err(vfs_err),
                    Err(crate::VfsError::PermissionDenied(_))
                ),
                "{path}"
            );
        }
        let sub = open(&mut state, &data, "sub", types::OpenFlags::DIRECTORY, read)
            .await
            .unwrap();
        assert!(
            open(&mut state, &sub, "../../outside", none, read)
                .await
                .is_err()
        );
        // Climbing back up to the preopen itself is fine.
        open(&mut state, &sub, "..", types::OpenFlags::DIRECTORY, read)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn storage_preopens_use_their_own_storage() {
        let mut ctx = HybridVfsCtx::new(storage());
        ctx.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());
        let mounted = storage();
        mounted.mkdir_sync("/mnt/repo/src").unwrap();
        mounted.write("/mnt/repo/src/a.py", b"a").await.unwrap();
        ctx.add_storage_preopen(
            "/mnt/repo",
            mounted.clone(),
            DirPerms::all(),
            FilePerms::all(),
        );
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let data = preopen(&mut state, 0);
        let repo = preopen(&mut state, 1);
        let read = types::DescriptorFlags::READ;
        let write = types::DescriptorFlags::WRITE;

        // Descriptors opened beneath the mount, however deep, use its storage.
        let src = open(&mut state, &repo, "src", types::OpenFlags::DIRECTORY, read)
            .await
            .unwrap();
        let a = open(&mut state, &src, "a.py", types::OpenFlags::empty(), read)
            .await
            .unwrap();
        let (bytes, _) = state.read(borrow(&a), 10, 0).await.unwrap();
        assert_eq!(bytes, b"a");
        open(&mut state, &src, "b.py", types::OpenFlags::CREATE, write)
            .await
            .unwrap();
        assert!(mounted.exists("/mnt/repo/src/b.py").await.unwrap());
        assert!(
            !state.ctx.storages[&0]
                .exists("/mnt/repo/src/b.py")
                .await
                .unwrap()
        );
        open(&mut state, &data, "c", types::OpenFlags::CREATE, write)
            .await
            .unwrap();
        assert!(state.ctx.storages[&0].exists("/data/c").await.unwrap());
        assert!(!mounted.exists("/data/c").await.unwrap());

        // Renames stay within a storage.
        let err = state
            .rename_at(borrow(&src), "b.py".into(), borrow(&data), "b.py".into())
            .await;
        assert!(matches!(
            err.map_err(vfs_err),
            Err(crate::VfsError::CrossDevice(_))
        ));
        state
            .rename_at(borrow(&src), "b.py".into(), borrow(&repo), "b.py".into())
            .await
            .unwrap();
        assert!(mounted.exists("/mnt/repo/b.py").await.unwrap());
        assert!(
            !state
                .is_same_object(borrow(&data), borrow(&repo))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn read_only_storage_preopens_refuse_writes() {
        let mut ctx = HybridVfsCtx::new(storage());
        let mounted = storage();
        mounted.mkdir_sync("/mnt").unwrap();
        mounted.write("/mnt/f", b"x").await.unwrap();
        ctx.add_storage_preopen("/mnt", mounted.clone(), DirPerms::READ, FilePerms::READ);
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);

        for (path, oflags) in [
            ("f", types::OpenFlags::empty()),
            ("new", types::OpenFlags::CREATE),
        ] {
            let err = open(
                &mut state,
                &mnt,
                path,
                oflags,
                types::DescriptorFlags::WRITE,
            )
            .await;
            assert!(err.is_err(), "{path}");
        }
        assert!(
            state
                .unlink_file_at(borrow(&mnt), "f".into())
                .await
                .is_err()
        );
        assert_eq!(mounted.read("/mnt/f").await.unwrap(), b"x");
        assert!(!mounted.exists("/mnt/new").await.unwrap());

        // Mounting doesn't create a read-only storage's directory either.
        let empty = storage();
        state
            .ctx
            .add_storage_preopen("/ro", empty.clone(), DirPerms::READ, FilePerms::READ);
        assert!(!empty.exists("/ro").await.unwrap());
    }

    fn real_ctx(
        dir: &std::path::Path,
        real: impl FnOnce(RealDir) -> RealDir,
    ) -> HybridVfsCtx<ArcStorage> {
        let mut ctx = HybridVfsCtx::new(storage());
        let real_dir = RealDir::open_ambient(dir, DirPerms::all(), FilePerms::all()).unwrap();
        ctx.add_real_preopen("/mnt", real(real_dir));
        ctx
    }

    #[tokio::test]
    async fn descriptor_read_caps_its_buffer() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("big"), vec![1u8; MAX_READ_CHUNK + 10]).unwrap();
        let mut ctx = real_ctx(temp.path(), |d| d);
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);
        let file = open(
            &mut state,
            &mnt,
            "big",
            types::OpenFlags::empty(),
            types::DescriptorFlags::READ,
        )
        .await
        .unwrap();

        // u64::MAX used to be the size of the host buffer.
        let (data, eof) = state.read(borrow(&file), u64::MAX, 0).await.unwrap();
        assert_eq!((data.len(), eof), (MAX_READ_CHUNK, false));
        let (data, eof) = state
            .read(borrow(&file), u64::MAX, MAX_READ_CHUNK as u64)
            .await
            .unwrap();
        assert_eq!((data.len(), eof), (10, true));
    }

    /// wasi-libc reports the metadata hash as `st_ino`, so writing a file
    /// must leave it alone, and so must renaming a host file (#974).
    #[tokio::test]
    async fn metadata_hash_survives_writes() {
        let temp = tempfile::tempdir().unwrap();
        let mut vfs = HybridVfsCtx::new(storage());
        vfs.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());
        for (mut ctx, host) in [(vfs, false), (real_ctx(temp.path(), |d| d), true)] {
            let mut table = ResourceTable::new();
            let mut state = HybridVfsState::new(&mut ctx, &mut table);
            let dir = preopen(&mut state, 0);
            let rw = types::DescriptorFlags::READ | types::DescriptorFlags::WRITE;
            let file = open(&mut state, &dir, "f", types::OpenFlags::CREATE, rw)
                .await
                .unwrap();
            let hash = |s: types::MetadataHashValue| (s.lower, s.upper);
            let before = hash(state.metadata_hash(borrow(&file)).await.unwrap());

            state.write(borrow(&file), b"x".to_vec(), 0).await.unwrap();
            state.write(borrow(&file), b"yz".to_vec(), 1).await.unwrap();
            assert_eq!(
                hash(state.metadata_hash(borrow(&file)).await.unwrap()),
                before,
                "host: {host}"
            );
            let flags = types::PathFlags::empty();
            assert_eq!(
                hash(
                    state
                        .metadata_hash_at(borrow(&dir), flags, "f".into())
                        .await
                        .unwrap()
                ),
                before,
                "host: {host}"
            );
            if host {
                state
                    .rename_at(borrow(&dir), "f".into(), borrow(&dir), "g".into())
                    .await
                    .unwrap();
                assert_eq!(
                    hash(
                        state
                            .metadata_hash_at(borrow(&dir), flags, "g".into())
                            .await
                            .unwrap()
                    ),
                    before
                );
            }
        }
    }

    #[tokio::test]
    async fn open_host_files_are_limited() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("f"), b"x").unwrap();
        std::fs::create_dir(temp.path().join("d")).unwrap();
        let mut ctx = real_ctx(temp.path(), |d| d).with_max_open_host_files(2);
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);
        let read = types::DescriptorFlags::READ;
        let none = types::OpenFlags::empty();

        let first = open(&mut state, &mnt, "f", none, read).await.unwrap();
        let dir = open(&mut state, &mnt, "d", types::OpenFlags::DIRECTORY, read)
            .await
            .unwrap();
        let err = open(&mut state, &mnt, "f", none, read).await;
        assert!(matches!(
            err.map(drop).map_err(vfs_err),
            Err(crate::VfsError::TooManyOpenFiles(_))
        ));

        // A stream keeps the host file open after its descriptor is closed.
        let stream = state.read_via_stream(borrow(&first), 0).unwrap();
        HostDescriptor::drop(&mut state, first).await.unwrap();
        assert!(open(&mut state, &mnt, "f", none, read).await.is_err());
        state.table.delete(stream).unwrap();
        open(&mut state, &mnt, "f", none, read).await.unwrap();
        HostDescriptor::drop(&mut state, dir).await.unwrap();
    }

    /// An append stream on a host file holds its own append-mode handle,
    /// which counts against the open-file limit like any other.
    #[tokio::test]
    async fn host_append_streams_count_as_open_files() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("f"), b"").unwrap();
        let mut ctx = real_ctx(temp.path(), |d| d).with_max_open_host_files(2);
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);
        let write = types::DescriptorFlags::WRITE;
        let file = open(&mut state, &mnt, "f", types::OpenFlags::empty(), write)
            .await
            .unwrap();

        let stream = state.append_via_stream(borrow(&file)).unwrap();
        assert!(matches!(
            state.append_via_stream(borrow(&file)).map_err(vfs_err),
            Err(crate::VfsError::TooManyOpenFiles(_))
        ));
        let mut out = state.table.delete(stream).unwrap();
        out.blocking_write_and_flush(bytes::Bytes::from_static(b"ab"))
            .await
            .unwrap();
        drop(out);
        let stream = state.append_via_stream(borrow(&file)).unwrap();
        let mut out = state.table.delete(stream).unwrap();
        out.blocking_write_and_flush(bytes::Bytes::from_static(b"cd"))
            .await
            .unwrap();
        assert_eq!(std::fs::read(temp.path().join("f")).unwrap(), b"abcd");
    }

    #[tokio::test]
    async fn open_host_files_are_limited_across_contexts() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("f"), b"x").unwrap();
        let budget = Box::leak(Box::new(crate::hybrid::HostFileBudget::new(2)));
        let read = types::DescriptorFlags::READ;
        let none = types::OpenFlags::empty();

        let mut a = real_ctx(temp.path(), |d| d).with_process_budget(budget);
        let mut a_table = ResourceTable::new();
        let mut a = HybridVfsState::new(&mut a, &mut a_table);
        let a_mnt = preopen(&mut a, 0);
        let mut b = real_ctx(temp.path(), |d| d).with_process_budget(budget);
        let mut b_table = ResourceTable::new();
        let mut b = HybridVfsState::new(&mut b, &mut b_table);
        let b_mnt = preopen(&mut b, 0);

        let first = open(&mut a, &a_mnt, "f", none, read).await.unwrap();
        open(&mut b, &b_mnt, "f", none, read).await.unwrap();
        // Each context is far below its own limit, but together they hold the
        // whole shared budget.
        let err = open(&mut b, &b_mnt, "f", none, read).await;
        assert!(matches!(
            err.map(drop).map_err(vfs_err),
            Err(crate::VfsError::TooManyOpenFiles(_))
        ));
        HostDescriptor::drop(&mut a, first).await.unwrap();
        open(&mut b, &b_mnt, "f", none, read).await.unwrap();
    }

    #[tokio::test]
    async fn file_mount_honours_max_file_size() {
        let temp = tempfile::tempdir().unwrap();
        let host = temp.path().join("f");
        std::fs::write(&host, b"").unwrap();
        let mut ctx = HybridVfsCtx::new(storage());
        ctx.add_real_file_preopen_path("/mnt/f", &host, DirPerms::all(), FilePerms::all(), Some(4))
            .unwrap();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);
        let file = open(
            &mut state,
            &mnt,
            "f",
            types::OpenFlags::empty(),
            types::DescriptorFlags::WRITE,
        )
        .await
        .unwrap();

        assert_eq!(
            state
                .write(borrow(&file), b"1234".to_vec(), 0)
                .await
                .unwrap(),
            4
        );
        assert!(state.write(borrow(&file), b"5".to_vec(), 4).await.is_err());
    }

    #[tokio::test]
    async fn max_file_size_limits_growth() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = real_ctx(temp.path(), |d| d.with_max_file_size(8));
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);
        let file = open(
            &mut state,
            &mnt,
            "f",
            types::OpenFlags::CREATE,
            types::DescriptorFlags::WRITE,
        )
        .await
        .unwrap();

        let too_large = |r: HybridFsResult<()>| match r.map_err(vfs_err) {
            Err(crate::VfsError::HostIo(e)) => e.kind() == std::io::ErrorKind::FileTooLarge,
            _ => false,
        };
        assert_eq!(
            state
                .write(borrow(&file), b"12345678".to_vec(), 0)
                .await
                .unwrap(),
            8
        );
        assert!(too_large(
            state.write(borrow(&file), b"9".to_vec(), 8).await.map(drop)
        ));
        assert!(too_large(
            state
                .write(borrow(&file), b"9".to_vec(), u64::MAX)
                .await
                .map(drop)
        ));
        assert!(too_large(state.set_size(borrow(&file), 1 << 40).await));
        state.set_size(borrow(&file), 2).await.unwrap();
        assert_eq!(std::fs::read(temp.path().join("f")).unwrap(), b"12");
    }

    /// As on POSIX, a host directory opened without `DIRECTORY` (Go's
    /// `os.Open` before `Readdirnames`) is a directory when the open can't
    /// change it: it lists and stats as one. An open that would change it
    /// still fails, and the open stays confined to the mount.
    #[tokio::test]
    async fn a_host_directory_opens_without_the_directory_flag() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("mount");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a"), "a").unwrap();
        std::fs::create_dir_all(temp.path().join("outside")).unwrap();
        let mut ctx = real_ctx(&root, |d| d);
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);
        let read = types::DescriptorFlags::READ;

        let sub = open(&mut state, &mnt, "sub", types::OpenFlags::empty(), read)
            .await
            .unwrap();
        assert_eq!(
            state.get_type_now(&sub).unwrap(),
            types::DescriptorType::Directory
        );
        let entries = listed(state.directory_entries(&sub).unwrap().await.unwrap());
        let names: Vec<_> = entries.into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["a"]);
        let file = open(&mut state, &sub, "a", types::OpenFlags::empty(), read)
            .await
            .unwrap();
        assert_eq!(
            state.get_type_now(&file).unwrap(),
            types::DescriptorType::RegularFile
        );

        let write = read | types::DescriptorFlags::WRITE;
        assert!(
            open(&mut state, &mnt, "sub", types::OpenFlags::empty(), write)
                .await
                .is_err()
        );
        assert!(
            open(&mut state, &mnt, "sub", types::OpenFlags::TRUNCATE, read)
                .await
                .is_err()
        );
        assert!(
            open(&mut state, &mnt, "sub", types::OpenFlags::CREATE, read)
                .await
                .is_err()
        );
        assert!(
            open(
                &mut state,
                &mnt,
                "../outside",
                types::OpenFlags::empty(),
                read
            )
            .await
            .is_err()
        );
        assert!(
            open(&mut state, &mnt, "/", types::OpenFlags::empty(), read)
                .await
                .is_err()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../outside", root.join("escape")).unwrap();
            assert!(
                open(&mut state, &mnt, "escape", types::OpenFlags::empty(), read)
                    .await
                    .is_err()
            );
        }

        // A single-file mount exposes no directory, even one now at its
        // file's name.
        let host = temp.path().join("f");
        std::fs::write(&host, "f").unwrap();
        let mut ctx = HybridVfsCtx::new(storage());
        ctx.add_real_file_preopen_path("/mnt/f", &host, DirPerms::all(), FilePerms::all(), None)
            .unwrap();
        std::fs::remove_file(&host).unwrap();
        std::fs::create_dir(&host).unwrap();
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);
        let err = open(&mut state, &mnt, "f", types::OpenFlags::empty(), read).await;
        assert!(is_err(err, |e| matches!(e, crate::VfsError::NotFile(_))));
    }

    /// Host symlinks in a host directory are followed when they're relative
    /// and stay inside it, as a package manager's links into its own store
    /// do; an absolute one (even to a file inside) or one that climbs out is
    /// refused, so a link can't reach past the mount.
    #[cfg(unix)]
    #[tokio::test]
    async fn host_symlinks_resolve_only_inside_the_directory() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("mount");
        std::fs::create_dir_all(root.join("store/pkg")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::create_dir_all(temp.path().join("outside")).unwrap();
        std::fs::write(root.join("store/pkg/index.js"), "inside").unwrap();
        std::fs::write(temp.path().join("outside/index.js"), "outside").unwrap();
        symlink("../store/pkg", root.join("node_modules/relative")).unwrap();
        symlink(root.join("store/pkg"), root.join("node_modules/absolute")).unwrap();
        symlink("../../outside", root.join("node_modules/escape")).unwrap();

        let mut ctx = real_ctx(&root, |d| d);
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);
        for (link, want) in [
            ("relative", Some(&b"inside"[..])),
            ("absolute", None),
            ("escape", None),
        ] {
            let path = format!("node_modules/{link}/index.js");
            let opened = state
                .open_at(
                    borrow(&mnt),
                    types::PathFlags::SYMLINK_FOLLOW,
                    path.clone(),
                    types::OpenFlags::empty(),
                    types::DescriptorFlags::READ,
                )
                .await;
            let stat = state
                .stat_at(
                    borrow(&mnt),
                    types::PathFlags::SYMLINK_FOLLOW,
                    format!("node_modules/{link}"),
                )
                .await;
            match want {
                Some(want) => {
                    let file = opened.unwrap();
                    let (data, _) = state.read(borrow(&file), 64, 0).await.unwrap();
                    assert_eq!(data, want, "{path}");
                    assert_eq!(stat.unwrap().type_, types::DescriptorType::Directory);
                }
                None => {
                    assert!(opened.is_err(), "{path} opened");
                    assert!(stat.is_err(), "{link} stat");
                }
            }
        }
    }

    #[tokio::test]
    async fn guest_symlinks_are_refused_on_host_directories() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = real_ctx(temp.path(), |d| d);
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let mnt = preopen(&mut state, 0);
        for target in ["/etc/passwd", "../x", "x"] {
            let err = state
                .symlink_at(borrow(&mnt), target.to_string(), "link".to_string())
                .await;
            assert!(err.is_err(), "{target}");
        }
        assert!(!temp.path().join("link").exists());
    }

    #[tokio::test]
    async fn unlinked_files_stay_readable_until_closed() {
        let rw = types::DescriptorFlags::READ | types::DescriptorFlags::WRITE;
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::with_max_bytes(1024)));
        let mut ctx = HybridVfsCtx::new(storage.clone());
        ctx.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let data = preopen(&mut state, 0);
        let create = types::OpenFlags::CREATE;

        let file = open(&mut state, &data, "a", create, rw).await.unwrap();
        let second = open(&mut state, &data, "a", create, rw).await.unwrap();
        state
            .write(borrow(&file), vec![b'x'; 600], 0)
            .await
            .unwrap();
        state
            .unlink_file_at(borrow(&data), "a".into())
            .await
            .unwrap();

        // The descriptors still read and write the contents...
        state.write(borrow(&file), b"yz".to_vec(), 0).await.unwrap();
        let (bytes, _) = state.read(borrow(&second), 3, 0).await.unwrap();
        assert_eq!(bytes, b"yzx");
        // ...but the name is gone.
        let gone =
            |r: HybridFsResult<()>| matches!(r.map_err(vfs_err), Err(crate::VfsError::NotFound(_)));
        assert!(gone(
            open(&mut state, &data, "a", types::OpenFlags::empty(), rw)
                .await
                .map(drop)
        ));
        assert!(gone(state.unlink_file_at(borrow(&data), "a".into()).await));
        // The unlinked bytes still count towards the quota until the last close.
        assert!(storage.write("/data/b", &[0; 600]).await.is_err());
        HostDescriptor::drop(&mut state, file).await.unwrap();
        assert!(storage.write("/data/b", &[0; 600]).await.is_err());
        HostDescriptor::drop(&mut state, second).await.unwrap();
        assert!(!storage.exists("/data/a").await.unwrap());
        storage.write("/data/b", &[0; 600]).await.unwrap();

        // A file created in an unlinked file's place outlives the old descriptor.
        let old = open(&mut state, &data, "b", create, rw).await.unwrap();
        state
            .unlink_file_at(borrow(&data), "b".into())
            .await
            .unwrap();
        let new = open(
            &mut state,
            &data,
            "b",
            create | types::OpenFlags::EXCLUSIVE,
            rw,
        )
        .await
        .unwrap();
        HostDescriptor::drop(&mut state, old).await.unwrap();
        HostDescriptor::drop(&mut state, new).await.unwrap();
        assert!(storage.read("/data/b").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn directories_holding_unlinked_files() {
        let rw = types::DescriptorFlags::READ | types::DescriptorFlags::WRITE;
        let storage = storage();
        let mut ctx = HybridVfsCtx::new(storage.clone());
        ctx.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());
        let mut table = ResourceTable::new();
        let mut state = HybridVfsState::new(&mut ctx, &mut table);
        let data = preopen(&mut state, 0);
        let create = types::OpenFlags::CREATE;
        storage.mkdir("/data/d").await.unwrap();
        storage.mkdir("/data/f").await.unwrap();
        storage.write("/data/f/x", b"other").await.unwrap();

        // A directory holding only an unlinked open file can be renamed only
        // after it's gone, and removed at once.
        let file = open(&mut state, &data, "d/x", create, rw).await.unwrap();
        state
            .unlink_file_at(borrow(&data), "d/x".into())
            .await
            .unwrap();
        let busy = state
            .rename_at(borrow(&data), "d".into(), borrow(&data), "e".into())
            .await;
        assert!(matches!(
            busy.map_err(vfs_err),
            Err(crate::VfsError::Busy(_))
        ));
        state
            .remove_directory_at(borrow(&data), "d".into())
            .await
            .unwrap();
        assert!(!storage.exists("/data/d").await.unwrap());

        // A new file at the old path isn't the unlinked one: it opens, and
        // closing the old descriptor leaves it alone.
        state
            .rename_at(borrow(&data), "f".into(), borrow(&data), "d".into())
            .await
            .unwrap();
        let new = open(&mut state, &data, "d/x", types::OpenFlags::empty(), rw)
            .await
            .unwrap();
        HostDescriptor::drop(&mut state, file).await.unwrap();
        HostDescriptor::drop(&mut state, new).await.unwrap();
        assert_eq!(storage.read("/data/d/x").await.unwrap(), b"other");
    }

    #[tokio::test]
    async fn forked_contexts_share_unlinked_files() {
        let rw = types::DescriptorFlags::READ | types::DescriptorFlags::WRITE;
        let create = types::OpenFlags::CREATE;
        let storage = storage();
        let mut parent = HybridVfsCtx::new(storage.clone());
        parent.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());
        let mut child = parent.fork();
        let mut p_table = ResourceTable::new();
        let mut p = HybridVfsState::new(&mut parent, &mut p_table);
        let p_data = preopen(&mut p, 0);
        let mut c_table = ResourceTable::new();
        let mut c = HybridVfsState::new(&mut child, &mut c_table);
        let c_data = preopen(&mut c, 0);

        let old = open(&mut p, &p_data, "x", create, rw).await.unwrap();
        p.unlink_file_at(borrow(&p_data), "x".into()).await.unwrap();
        // The child sees the name gone, and a file it creates there survives
        // the parent's close.
        let new = open(
            &mut c,
            &c_data,
            "x",
            create | types::OpenFlags::EXCLUSIVE,
            rw,
        )
        .await
        .unwrap();
        c.write(borrow(&new), b"child".to_vec(), 0).await.unwrap();
        HostDescriptor::drop(&mut c, new).await.unwrap();
        HostDescriptor::drop(&mut p, old).await.unwrap();
        assert_eq!(storage.read("/data/x").await.unwrap(), b"child");
    }

    #[tokio::test]
    async fn a_child_that_exits_with_files_open_gives_back_its_counts() {
        let storage = storage();
        storage.mkdir("/data").await.unwrap();
        storage.write("/data/f", b"x").await.unwrap();
        storage.write("/data/g", b"y").await.unwrap();
        let mut parent = HybridVfsCtx::new(storage.clone());
        parent.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());

        // The child opens both files, unlinks g, and exits without closing
        // either (its store, and so its context, is dropped).
        {
            let mut child = parent.fork();
            let mut table = ResourceTable::new();
            let mut c = HybridVfsState::new(&mut child, &mut table);
            let data = preopen(&mut c, 0);
            let read = types::DescriptorFlags::READ;
            for name in ["f", "g"] {
                open(&mut c, &data, name, types::OpenFlags::empty(), read)
                    .await
                    .unwrap();
            }
            c.unlink_file_at(borrow(&data), "g".into()).await.unwrap();
        }

        // The parent's unlink deletes f at once, and g is an ordinary file
        // again, so it can be removed too.
        let mut table = ResourceTable::new();
        let mut p = HybridVfsState::new(&mut parent, &mut table);
        let data = preopen(&mut p, 0);
        for name in ["f", "g"] {
            p.unlink_file_at(borrow(&data), name.into()).await.unwrap();
            assert!(
                !storage.exists(&format!("/data/{name}")).await.unwrap(),
                "{name}"
            );
        }
    }
}
