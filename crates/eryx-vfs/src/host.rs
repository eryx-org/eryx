//! Host trait implementations for VFS.
//!
//! This module implements the WASI filesystem Host traits for our VFS.

use wasmtime::component::Resource;
use wasmtime_wasi_io::streams::{DynInputStream, DynOutputStream};

use crate::bindings::{DirPerms, FilePerms, VfsFsError, VfsFsResult, preopens, types};
use crate::storage::VfsStorage;
use crate::streams::{VfsInputStream, VfsOutputStream};
use crate::wasi_impl::{
    VfsDescriptor, VfsReaddirIterator, VfsState, datetime_to_systemtime, metadata_to_stat,
    vfs_error_to_error_code, vfs_identity, vfs_metadata_hash,
};

/// Convert a WASI timestamp update to the time to set, if any.
fn new_timestamp(ts: types::NewTimestamp) -> crate::VfsResult<Option<std::time::SystemTime>> {
    match ts {
        types::NewTimestamp::NoChange => Ok(None),
        types::NewTimestamp::Now => Ok(Some(std::time::SystemTime::now())),
        types::NewTimestamp::Timestamp(dt) => datetime_to_systemtime(dt).map(Some),
    }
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

// ============================================================================
// preopens::Host Implementation
// ============================================================================

impl<S: VfsStorage + Clone + 'static> preopens::Host for VfsState<'_, S> {
    fn get_directories(&mut self) -> wasmtime::Result<Vec<(Resource<VfsDescriptor>, String)>> {
        let mut result = Vec::new();
        for (path, dir_perms, file_perms) in &self.ctx.preopens {
            let descriptor = VfsDescriptor::dir(path.clone(), *dir_perms, *file_perms);
            let resource = self.table.push(descriptor)?;
            result.push((resource, path.clone()));
        }
        Ok(result)
    }
}

// ============================================================================
// types::Host Implementation
// ============================================================================

impl<S: VfsStorage + Clone + 'static> types::Host for VfsState<'_, S> {
    fn convert_error_code(&mut self, err: VfsFsError) -> wasmtime::Result<types::ErrorCode> {
        err.downcast()
    }

    fn filesystem_error_code(
        &mut self,
        err: Resource<wasmtime::Error>,
    ) -> wasmtime::Result<Option<types::ErrorCode>> {
        let err = self.table.get(&err)?;
        if let Some(vfs_err) = err.downcast_ref::<crate::VfsError>() {
            return Ok(Some(vfs_error_to_error_code(vfs_err)));
        }
        if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
            // Convert io::Error to ErrorCode
            let code = match io_err.kind() {
                std::io::ErrorKind::NotFound => types::ErrorCode::NoEntry,
                std::io::ErrorKind::PermissionDenied => types::ErrorCode::NotPermitted,
                std::io::ErrorKind::AlreadyExists => types::ErrorCode::Exist,
                std::io::ErrorKind::WouldBlock => types::ErrorCode::WouldBlock,
                std::io::ErrorKind::InvalidInput => types::ErrorCode::Invalid,
                std::io::ErrorKind::InvalidData => types::ErrorCode::Invalid,
                std::io::ErrorKind::Interrupted => types::ErrorCode::Interrupted,
                std::io::ErrorKind::NotADirectory => types::ErrorCode::NotDirectory,
                std::io::ErrorKind::IsADirectory => types::ErrorCode::IsDirectory,
                std::io::ErrorKind::DirectoryNotEmpty => types::ErrorCode::NotEmpty,
                std::io::ErrorKind::ReadOnlyFilesystem => types::ErrorCode::ReadOnly,
                std::io::ErrorKind::FileTooLarge => types::ErrorCode::FileTooLarge,
                std::io::ErrorKind::ResourceBusy => types::ErrorCode::Busy,
                _ => types::ErrorCode::Io,
            };
            return Ok(Some(code));
        }
        Ok(None)
    }
}

// ============================================================================
// types::HostDescriptor Implementation
// ============================================================================

impl<S: VfsStorage + Clone + 'static> types::HostDescriptor for VfsState<'_, S> {
    async fn advise(
        &mut self,
        _fd: Resource<VfsDescriptor>,
        _offset: types::Filesize,
        _len: types::Filesize,
        _advice: types::Advice,
    ) -> VfsFsResult<()> {
        // Advise is a hint - we can ignore it for VFS
        Ok(())
    }

    async fn sync_data(&mut self, _fd: Resource<VfsDescriptor>) -> VfsFsResult<()> {
        // In-memory storage is always "synced"
        Ok(())
    }

    async fn get_flags(
        &mut self,
        fd: Resource<VfsDescriptor>,
    ) -> VfsFsResult<types::DescriptorFlags> {
        let descriptor = self.table.get(&fd)?;
        let mut flags = types::DescriptorFlags::empty();
        // A directory's flags are its own permissions, as in wasmtime:
        // libc's `access(W_OK)` checks MUTATE_DIRECTORY on the preopen
        if descriptor.is_dir {
            if descriptor.dir_perms.contains(DirPerms::READ) {
                flags |= types::DescriptorFlags::READ;
            }
            if descriptor.dir_perms.contains(DirPerms::MUTATE) {
                flags |= types::DescriptorFlags::MUTATE_DIRECTORY;
            }
            return Ok(flags);
        }
        if descriptor.file_perms.contains(FilePerms::READ) {
            flags |= types::DescriptorFlags::READ;
        }
        if descriptor.file_perms.contains(FilePerms::WRITE) {
            flags |= types::DescriptorFlags::WRITE;
        }
        Ok(flags)
    }

    async fn get_type(
        &mut self,
        fd: Resource<VfsDescriptor>,
    ) -> VfsFsResult<types::DescriptorType> {
        let descriptor = self.table.get(&fd)?;
        if descriptor.is_dir {
            Ok(types::DescriptorType::Directory)
        } else {
            Ok(types::DescriptorType::RegularFile)
        }
    }

    async fn set_size(
        &mut self,
        fd: Resource<VfsDescriptor>,
        size: types::Filesize,
    ) -> VfsFsResult<()> {
        let descriptor = self.table.get(&fd)?;
        if descriptor.is_dir {
            return Err(crate::VfsError::NotFile(descriptor.path.clone()).into());
        }
        if !descriptor.file_perms.contains(FilePerms::WRITE) {
            return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
        }
        let path = descriptor.path.clone();
        self.ctx.storage.set_size(&path, size).await?;
        Ok(())
    }

    async fn set_times(
        &mut self,
        fd: Resource<VfsDescriptor>,
        atim: types::NewTimestamp,
        mtim: types::NewTimestamp,
    ) -> VfsFsResult<()> {
        let atime = new_timestamp(atim)?;
        let mtime = new_timestamp(mtim)?;
        let descriptor = self.table.get(&fd)?;
        let allowed = if descriptor.is_dir {
            descriptor.dir_perms.contains(DirPerms::MUTATE)
        } else {
            descriptor.mount_file_perms.contains(FilePerms::WRITE)
        };
        if !allowed {
            return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
        }
        let path = descriptor.path.clone();
        self.ctx.storage.set_times(&path, atime, mtime).await?;
        Ok(())
    }

    async fn read(
        &mut self,
        fd: Resource<VfsDescriptor>,
        len: types::Filesize,
        offset: types::Filesize,
    ) -> VfsFsResult<(Vec<u8>, bool)> {
        let descriptor = self.table.get(&fd)?;
        if descriptor.is_dir {
            return Err(crate::VfsError::NotFile(descriptor.path.clone()).into());
        }
        if !descriptor.file_perms.contains(FilePerms::READ) {
            return Err(crate::VfsError::PermissionDenied("read".to_string()).into());
        }
        let path = descriptor.path.clone();
        // Cap the guest-chosen length, as the other read paths do, so a
        // storage backend never sizes a buffer from it.
        let len = len.min(crate::streams::MAX_READ_CHUNK as u64);
        let data = self.ctx.storage.read_at(&path, offset, len).await?;
        let eof = data.len() < len as usize;
        Ok((data, eof))
    }

    async fn write(
        &mut self,
        fd: Resource<VfsDescriptor>,
        buf: Vec<u8>,
        offset: types::Filesize,
    ) -> VfsFsResult<types::Filesize> {
        let descriptor = self.table.get(&fd)?;
        if descriptor.is_dir {
            return Err(crate::VfsError::NotFile(descriptor.path.clone()).into());
        }
        if !descriptor.file_perms.contains(FilePerms::WRITE) {
            return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
        }
        let path = descriptor.path.clone();
        let len = buf.len() as u64;
        self.ctx.storage.write_at(&path, offset, &buf).await?;
        Ok(len)
    }

    async fn read_directory(
        &mut self,
        fd: Resource<VfsDescriptor>,
    ) -> VfsFsResult<Resource<VfsReaddirIterator>> {
        let descriptor = self.table.get(&fd)?;
        if !descriptor.is_dir {
            return Err(crate::VfsError::NotDirectory(descriptor.path.clone()).into());
        }
        if !descriptor.dir_perms.contains(DirPerms::READ) {
            return Err(crate::VfsError::PermissionDenied("read".to_string()).into());
        }
        let path = descriptor.path.clone();
        let entries = self.ctx.storage.list(&path).await?;
        let iterator = VfsReaddirIterator::new(entries);
        let resource = self.table.push(iterator)?;
        Ok(resource)
    }

    async fn sync(&mut self, _fd: Resource<VfsDescriptor>) -> VfsFsResult<()> {
        // In-memory storage is always "synced"
        Ok(())
    }

    async fn create_directory_at(
        &mut self,
        fd: Resource<VfsDescriptor>,
        path: String,
    ) -> VfsFsResult<()> {
        let descriptor = self.table.get(&fd)?;
        if !descriptor.is_dir {
            return Err(crate::VfsError::NotDirectory(descriptor.path.clone()).into());
        }
        if !descriptor.dir_perms.contains(DirPerms::MUTATE) {
            return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
        }
        let full_path = descriptor.resolve_path(&path)?;
        self.ctx.storage.mkdir(&full_path).await?;
        Ok(())
    }

    async fn stat(&mut self, fd: Resource<VfsDescriptor>) -> VfsFsResult<types::DescriptorStat> {
        let descriptor = self.table.get(&fd)?;
        let meta = self.ctx.storage.stat(&descriptor.path).await?;
        Ok(metadata_to_stat(&meta))
    }

    async fn stat_at(
        &mut self,
        fd: Resource<VfsDescriptor>,
        _path_flags: types::PathFlags,
        path: String,
    ) -> VfsFsResult<types::DescriptorStat> {
        let descriptor = self.table.get(&fd)?;
        if !descriptor.is_dir {
            return Err(crate::VfsError::NotDirectory(descriptor.path.clone()).into());
        }
        let full_path = descriptor.resolve_path(&path)?;
        let meta = self.ctx.storage.stat(&full_path).await?;
        Ok(metadata_to_stat(&meta))
    }

    async fn set_times_at(
        &mut self,
        fd: Resource<VfsDescriptor>,
        _path_flags: types::PathFlags,
        path: String,
        atim: types::NewTimestamp,
        mtim: types::NewTimestamp,
    ) -> VfsFsResult<()> {
        let atime = new_timestamp(atim)?;
        let mtime = new_timestamp(mtim)?;
        let descriptor = self.table.get(&fd)?;
        if !descriptor.is_dir {
            return Err(crate::VfsError::NotDirectory(descriptor.path.clone()).into());
        }
        if !descriptor.dir_perms.contains(DirPerms::MUTATE) {
            return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
        }
        let full_path = descriptor.resolve_path(&path)?;
        self.ctx.storage.set_times(&full_path, atime, mtime).await?;
        Ok(())
    }

    async fn link_at(
        &mut self,
        _fd: Resource<VfsDescriptor>,
        _old_path_flags: types::PathFlags,
        _old_path: String,
        _new_descriptor: Resource<VfsDescriptor>,
        _new_path: String,
    ) -> VfsFsResult<()> {
        // Hard links not supported in VFS
        Err(crate::VfsError::PermissionDenied("hard links not supported".to_string()).into())
    }

    async fn open_at(
        &mut self,
        fd: Resource<VfsDescriptor>,
        _path_flags: types::PathFlags,
        path: String,
        oflags: types::OpenFlags,
        flags: types::DescriptorFlags,
    ) -> VfsFsResult<Resource<VfsDescriptor>> {
        let descriptor = self.table.get(&fd)?;
        if !descriptor.is_dir {
            return Err(crate::VfsError::NotDirectory(descriptor.path.clone()).into());
        }

        let full_path = descriptor.resolve_path(&path)?;

        // Check if we're opening a directory
        let is_directory = oflags.contains(types::OpenFlags::DIRECTORY);

        // The requested file access must be within what the preopen grants.
        let file_perms = requested_file_perms(flags);
        if !is_directory && !descriptor.file_perms.contains(file_perms) {
            return Err(crate::VfsError::AccessDenied(full_path).into());
        }

        if is_directory {
            // Opening a directory
            if !self.ctx.storage.exists(&full_path).await? {
                return Err(crate::VfsError::NotFound(full_path).into());
            }
            let meta = self.ctx.storage.stat(&full_path).await?;
            if !meta.is_dir {
                return Err(crate::VfsError::NotDirectory(full_path).into());
            }
            let new_descriptor = descriptor.child_dir(full_path);
            let resource = self.table.push(new_descriptor)?;
            Ok(resource)
        } else {
            // Opening a file
            let create = oflags.contains(types::OpenFlags::CREATE);
            let exclusive = oflags.contains(types::OpenFlags::EXCLUSIVE);
            let truncate = oflags.contains(types::OpenFlags::TRUNCATE);

            // Creating checks and creates in one storage step, so concurrent
            // `CREATE|EXCLUSIVE` opens (lockfiles) can't both succeed.
            let unlinked = self.ctx.open_files.is_unlinked(0, &full_path);
            let created = if create && descriptor.dir_perms.contains(DirPerms::MUTATE) {
                if unlinked {
                    // A new file takes the unlinked name, replacing the old
                    // contents that open descriptors still use.
                    self.ctx.open_files.set_linked(0, &full_path, true);
                    self.ctx.storage.write(&full_path, &[]).await?;
                    true
                } else {
                    self.ctx.storage.create_file(&full_path, exclusive).await?
                }
            } else {
                let exists = !unlinked && self.ctx.storage.exists(&full_path).await?;
                if exclusive && exists {
                    return Err(crate::VfsError::AlreadyExists(full_path).into());
                }
                if !exists {
                    if !create {
                        return Err(crate::VfsError::NotFound(full_path).into());
                    }
                    // Creating files needs mutate permission.
                    return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                }
                false
            };

            if !created {
                let meta = self.ctx.storage.stat(&full_path).await?;
                if meta.is_dir {
                    // As on POSIX, a directory opens without O_DIRECTORY
                    // unless the open would change it.
                    if !create && !truncate && !file_perms.contains(FilePerms::WRITE) {
                        let resource = self.table.push(descriptor.child_dir(full_path))?;
                        return Ok(resource);
                    }
                    return Err(crate::VfsError::NotFile(full_path).into());
                }
                if truncate {
                    if !descriptor.dir_perms.contains(DirPerms::MUTATE) {
                        return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
                    }
                    if !descriptor.file_perms.contains(FilePerms::WRITE) {
                        return Err(crate::VfsError::AccessDenied(full_path).into());
                    }
                    self.ctx.storage.write(&full_path, &[]).await?;
                }
            }

            let mut new_descriptor = VfsDescriptor::file(full_path.clone(), file_perms);
            new_descriptor.mount_file_perms = descriptor.mount_file_perms;
            let resource = self.table.push(new_descriptor)?;
            self.ctx.open_files.open(0, &full_path);
            Ok(resource)
        }
    }

    async fn drop(&mut self, fd: Resource<VfsDescriptor>) -> wasmtime::Result<()> {
        let desc = self.table.delete(fd)?;
        if !desc.is_dir && self.ctx.open_files.close(0, &desc.path) {
            // Nothing is left to report a failure to.
            let _ = self.ctx.storage.delete(&desc.path).await;
        }
        Ok(())
    }

    async fn readlink_at(
        &mut self,
        fd: Resource<VfsDescriptor>,
        path: String,
    ) -> VfsFsResult<String> {
        // Storage has no symlinks, so this fails as reading a link at any
        // other kind of entry does: `Invalid` (`EINVAL`) for a path that
        // exists, which is how `realpath` learns a component isn't a link,
        // and `NoEntry` for one that doesn't.
        let descriptor = self.table.get(&fd)?;
        if !descriptor.is_dir {
            return Err(crate::VfsError::NotDirectory(descriptor.path.clone()).into());
        }
        let full_path = descriptor.resolve_path(&path)?;
        self.ctx.storage.stat(&full_path).await?;
        Err(crate::VfsError::InvalidPath(full_path).into())
    }

    async fn remove_directory_at(
        &mut self,
        fd: Resource<VfsDescriptor>,
        path: String,
    ) -> VfsFsResult<()> {
        let descriptor = self.table.get(&fd)?;
        if !descriptor.is_dir {
            return Err(crate::VfsError::NotDirectory(descriptor.path.clone()).into());
        }
        if !descriptor.dir_perms.contains(DirPerms::MUTATE) {
            return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
        }
        let full_path = descriptor.resolve_path(&path)?;
        let unlinked = self.ctx.open_files.unlinked_under(0, &full_path);
        let open_files = &mut self.ctx.open_files;
        crate::wasi_impl::remove_dir(&self.ctx.storage, &full_path, unlinked, |path| {
            open_files.set_linked(0, path, true);
        })
        .await?;
        Ok(())
    }

    async fn rename_at(
        &mut self,
        fd: Resource<VfsDescriptor>,
        old_path: String,
        new_fd: Resource<VfsDescriptor>,
        new_path: String,
    ) -> VfsFsResult<()> {
        let old_descriptor = self.table.get(&fd)?;
        let new_descriptor = self.table.get(&new_fd)?;

        if !old_descriptor.is_dir || !new_descriptor.is_dir {
            return Err(crate::VfsError::NotDirectory("descriptor".to_string()).into());
        }
        if !old_descriptor.dir_perms.contains(DirPerms::MUTATE)
            || !new_descriptor.dir_perms.contains(DirPerms::MUTATE)
        {
            return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
        }

        let old_full_path = old_descriptor.resolve_path(&old_path)?;
        let new_full_path = new_descriptor.resolve_path(&new_path)?;
        if self.ctx.open_files.is_unlinked(0, &old_full_path) {
            return Err(crate::VfsError::NotFound(old_full_path).into());
        }
        if !self
            .ctx
            .open_files
            .unlinked_under(0, &old_full_path)
            .is_empty()
        {
            return Err(crate::VfsError::Busy(old_full_path).into());
        }
        self.ctx
            .storage
            .rename(&old_full_path, &new_full_path)
            .await?;
        self.ctx.open_files.set_linked(0, &new_full_path, true);
        Ok(())
    }

    async fn symlink_at(
        &mut self,
        _fd: Resource<VfsDescriptor>,
        _src_path: String,
        _dest_path: String,
    ) -> VfsFsResult<()> {
        // Symlinks not supported in VFS
        Err(crate::VfsError::PermissionDenied("symlinks not supported".to_string()).into())
    }

    async fn unlink_file_at(
        &mut self,
        fd: Resource<VfsDescriptor>,
        path: String,
    ) -> VfsFsResult<()> {
        let descriptor = self.table.get(&fd)?;
        if !descriptor.is_dir {
            return Err(crate::VfsError::NotDirectory(descriptor.path.clone()).into());
        }
        if !descriptor.dir_perms.contains(DirPerms::MUTATE) {
            return Err(crate::VfsError::PermissionDenied("mutate".to_string()).into());
        }
        let full_path = descriptor.resolve_path(&path)?;
        if self.ctx.open_files.is_unlinked(0, &full_path) {
            return Err(crate::VfsError::NotFound(full_path).into());
        }
        if !self.ctx.open_files.is_open(0, &full_path) {
            self.ctx.storage.delete(&full_path).await?;
            return Ok(());
        }
        // Keep the contents for the open descriptors; the last to close
        // deletes them.
        if self.ctx.storage.stat(&full_path).await?.is_dir {
            return Err(crate::VfsError::NotFile(full_path).into());
        }
        self.ctx.open_files.set_linked(0, &full_path, false);
        Ok(())
    }

    fn read_via_stream(
        &mut self,
        fd: Resource<VfsDescriptor>,
        offset: types::Filesize,
    ) -> VfsFsResult<Resource<DynInputStream>> {
        let descriptor = self.table.get(&fd)?;
        if descriptor.is_dir {
            return Err(crate::VfsError::NotFile(descriptor.path.clone()).into());
        }
        if !descriptor.file_perms.contains(FilePerms::READ) {
            return Err(crate::VfsError::PermissionDenied("read".to_string()).into());
        }
        let path = descriptor.path.clone();
        let storage = self.ctx.storage.clone();
        let stream = VfsInputStream::new(storage, path, offset);
        let stream: DynInputStream = Box::new(stream);
        let resource = self.table.push(stream)?;
        Ok(resource)
    }

    fn write_via_stream(
        &mut self,
        fd: Resource<VfsDescriptor>,
        offset: types::Filesize,
    ) -> VfsFsResult<Resource<DynOutputStream>> {
        let descriptor = self.table.get(&fd)?;
        if descriptor.is_dir {
            return Err(crate::VfsError::NotFile(descriptor.path.clone()).into());
        }
        if !descriptor.file_perms.contains(FilePerms::WRITE) {
            return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
        }
        let path = descriptor.path.clone();
        let storage = self.ctx.storage.clone();
        let stream = VfsOutputStream::write_at(storage, path, offset);
        let stream: DynOutputStream = Box::new(stream);
        let resource = self.table.push(stream)?;
        Ok(resource)
    }

    fn append_via_stream(
        &mut self,
        fd: Resource<VfsDescriptor>,
    ) -> VfsFsResult<Resource<DynOutputStream>> {
        let descriptor = self.table.get(&fd)?;
        if descriptor.is_dir {
            return Err(crate::VfsError::NotFile(descriptor.path.clone()).into());
        }
        if !descriptor.file_perms.contains(FilePerms::WRITE) {
            return Err(crate::VfsError::PermissionDenied("write".to_string()).into());
        }
        let path = descriptor.path.clone();
        let storage = self.ctx.storage.clone();
        let stream = VfsOutputStream::append(storage, path);
        let stream: DynOutputStream = Box::new(stream);
        let resource = self.table.push(stream)?;
        Ok(resource)
    }

    async fn is_same_object(
        &mut self,
        a: Resource<VfsDescriptor>,
        b: Resource<VfsDescriptor>,
    ) -> wasmtime::Result<bool> {
        let desc_a = self.table.get(&a)?;
        let desc_b = self.table.get(&b)?;
        Ok(vfs_identity(&desc_a.path) == vfs_identity(&desc_b.path))
    }

    async fn metadata_hash(
        &mut self,
        fd: Resource<VfsDescriptor>,
    ) -> VfsFsResult<types::MetadataHashValue> {
        let descriptor = self.table.get(&fd)?;
        let meta = self.ctx.storage.identity(&descriptor.path).await?;
        let hash = vfs_metadata_hash(&descriptor.path, &meta);
        Ok(types::MetadataHashValue {
            lower: hash,
            upper: 0,
        })
    }

    async fn metadata_hash_at(
        &mut self,
        fd: Resource<VfsDescriptor>,
        _path_flags: types::PathFlags,
        path: String,
    ) -> VfsFsResult<types::MetadataHashValue> {
        let descriptor = self.table.get(&fd)?;
        let full_path = descriptor.resolve_path(&path)?;
        let meta = self.ctx.storage.identity(&full_path).await?;
        let hash = vfs_metadata_hash(&full_path, &meta);
        Ok(types::MetadataHashValue {
            lower: hash,
            upper: 0,
        })
    }
}

// ============================================================================
// types::HostDirectoryEntryStream Implementation
// ============================================================================

impl<S: VfsStorage + Clone + 'static> types::HostDirectoryEntryStream for VfsState<'_, S> {
    async fn read_directory_entry(
        &mut self,
        stream: Resource<VfsReaddirIterator>,
    ) -> VfsFsResult<Option<types::DirectoryEntry>> {
        let iterator = self.table.get_mut(&stream)?;
        Ok(iterator.next())
    }

    fn drop(&mut self, stream: Resource<VfsReaddirIterator>) -> wasmtime::Result<()> {
        self.table.delete(stream)?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::wasi_impl::VfsCtx;
    use crate::{ArcStorage, InMemoryStorage, VfsError};
    use std::sync::Arc;
    use types::HostDescriptor;
    use wasmtime::component::ResourceTable;

    #[tokio::test]
    async fn read_caps_its_length() {
        let storage = Arc::new(InMemoryStorage::new());
        storage.mkdir("/data").await.unwrap();
        let size = crate::streams::MAX_READ_CHUNK + 10;
        storage.write("/data/big", &vec![1u8; size]).await.unwrap();
        let mut ctx = VfsCtx::new_empty(ArcStorage::new(storage));
        ctx.preopen("/data", DirPerms::all(), FilePerms::all());
        let mut table = ResourceTable::new();
        let mut state = VfsState {
            ctx: &mut ctx,
            table: &mut table,
        };
        let dirs = preopens::Host::get_directories(&mut state).unwrap();
        let file = state
            .open_at(
                Resource::new_borrow(dirs[0].0.rep()),
                types::PathFlags::empty(),
                "big".to_string(),
                types::OpenFlags::empty(),
                types::DescriptorFlags::READ,
            )
            .await
            .unwrap();

        let (data, eof) = state
            .read(Resource::new_borrow(file.rep()), u64::MAX, 0)
            .await
            .unwrap();
        assert_eq!((data.len(), eof), (crate::streams::MAX_READ_CHUNK, false));
    }

    #[tokio::test]
    async fn open_at_enforces_preopen_perms_and_root() {
        let storage = Arc::new(InMemoryStorage::new());
        storage.mkdir("/data").await.unwrap();
        storage.write("/data/f", b"x").await.unwrap();
        storage.write("/outside", b"secret").await.unwrap();
        let mut ctx = VfsCtx::new_empty(ArcStorage::new(storage));
        ctx.preopen("/data", DirPerms::all(), FilePerms::READ);
        let mut table = ResourceTable::new();
        let mut state = VfsState {
            ctx: &mut ctx,
            table: &mut table,
        };
        let dirs = preopens::Host::get_directories(&mut state).unwrap();
        let data = dirs[0].0.rep();
        let mut open = async |path: &str, flags| {
            state
                .open_at(
                    Resource::new_borrow(data),
                    types::PathFlags::empty(),
                    path.to_string(),
                    types::OpenFlags::empty(),
                    flags,
                )
                .await
                .map(drop)
                .map_err(|e| e.0)
        };

        let write = types::DescriptorFlags::WRITE;
        let read = types::DescriptorFlags::READ;
        assert!(matches!(
            open("f", write).await,
            Err(VfsError::AccessDenied(_))
        ));
        assert!(matches!(
            open("../outside", read).await,
            Err(VfsError::PermissionDenied(_))
        ));
        assert!(matches!(
            open("/outside", read).await,
            Err(VfsError::PermissionDenied(_))
        ));
        open("f", read).await.unwrap();
    }

    #[tokio::test]
    async fn unlinked_files_stay_readable_until_closed() {
        let storage = Arc::new(InMemoryStorage::new());
        storage.mkdir("/data").await.unwrap();
        storage.write("/data/f", b"hi").await.unwrap();
        let mut ctx = VfsCtx::new_empty(ArcStorage::new(storage.clone()));
        ctx.preopen("/data", DirPerms::all(), FilePerms::all());
        let mut table = ResourceTable::new();
        let mut state = VfsState {
            ctx: &mut ctx,
            table: &mut table,
        };
        let dirs = preopens::Host::get_directories(&mut state).unwrap();
        let data = || Resource::new_borrow(dirs[0].0.rep());
        let file = state
            .open_at(
                data(),
                types::PathFlags::empty(),
                "f".to_string(),
                types::OpenFlags::empty(),
                types::DescriptorFlags::READ,
            )
            .await
            .unwrap();

        state.unlink_file_at(data(), "f".to_string()).await.unwrap();
        let (bytes, _) = state
            .read(Resource::new_borrow(file.rep()), 10, 0)
            .await
            .unwrap();
        assert_eq!(bytes, b"hi");
        HostDescriptor::drop(&mut state, file).await.unwrap();
        assert!(!storage.exists("/data/f").await.unwrap());
    }
}
