//! WASI filesystem bindings for hybrid VFS.
//!
//! This module generates bindings for the `wasi:filesystem` interfaces with
//! our hybrid descriptor type that can route to either VFS or real filesystem.
//!
//! ## When to use this vs `bindings`
//!
//! - Use **this module** (`hybrid_bindings`) when you need to mix VFS storage with
//!   real filesystem passthrough. Each preopen is one or the other, and
//!   descriptors opened beneath it stay on the same side:
//!   - VFS preopens (e.g., `/data`) are served from in-memory `VfsStorage`
//!   - Real preopens (e.g., `/python-stdlib`) pass through to the host filesystem
//!
//!   This is what `SessionExecutor` uses to allow Python stdlib access while
//!   keeping user data sandboxed in the VFS.
//!
//! - Use **`bindings`** when you want a pure in-memory VFS with no real filesystem
//!   access at all. Good for fully sandboxed environments.

// Re-export the HybridDescriptor from the hybrid module
pub use crate::hybrid::HybridDescriptor;

use crate::guest_fs::GuestFsListing;
use crate::hybrid_host::Op;

/// Error type for hybrid VFS filesystem operations.
#[derive(Debug)]
pub struct HybridFsError(pub crate::VfsError);

impl std::fmt::Display for HybridFsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for HybridFsError {}

impl From<crate::VfsError> for HybridFsError {
    fn from(err: crate::VfsError) -> Self {
        HybridFsError(err)
    }
}

impl From<wasmtime::component::ResourceTableError> for HybridFsError {
    fn from(err: wasmtime::component::ResourceTableError) -> Self {
        HybridFsError(crate::VfsError::Io(err.to_string()))
    }
}

impl From<std::io::Error> for HybridFsError {
    fn from(err: std::io::Error) -> Self {
        HybridFsError(crate::VfsError::HostIo(err))
    }
}

/// Iterator for hybrid directory entries: all of a directory's, or for a
/// filesystem guest's directory, the page of them it gave last.
pub struct HybridReaddirIterator {
    entries: std::vec::IntoIter<types::DirectoryEntry>,
    /// Where the next page comes from, until the guest's listing ends.
    more: Option<GuestFsListing>,
}

impl std::fmt::Debug for HybridReaddirIterator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridReaddirIterator")
            .field("remaining", &self.entries.len())
            .field("more", &self.more.is_some())
            .finish()
    }
}

impl HybridReaddirIterator {
    /// Create a new iterator from a list of directory entries.
    pub fn new(entries: Vec<types::DirectoryEntry>) -> Self {
        Self {
            entries: entries.into_iter(),
            more: None,
        }
    }

    /// An iterator over a filesystem guest's listing, which it takes a page
    /// at a time.
    pub(crate) fn paged(listing: GuestFsListing) -> Self {
        Self {
            entries: Vec::new().into_iter(),
            more: Some(listing),
        }
    }

    /// Get the next directory entry of those already here: once there are
    /// none, [`next_page`](Self::next_page) may have more.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<types::DirectoryEntry> {
        self.entries.next()
    }

    /// What reads the next page of a guest's listing, for [`turn`](Self::turn):
    /// none once the listing has ended.
    pub(crate) fn next_page(&self) -> Option<Op<(Vec<types::DirectoryEntry>, bool)>> {
        self.more.as_ref().map(GuestFsListing::page)
    }

    /// Take the page [`next_page`](Self::next_page) read, or the error it
    /// failed with, which ends the listing.
    pub(crate) fn turn(
        &mut self,
        page: HybridFsResult<(Vec<types::DirectoryEntry>, bool)>,
    ) -> HybridFsResult<()> {
        match page {
            Ok((entries, ended)) => {
                self.entries = entries.into_iter();
                if ended {
                    self.more = None;
                }
                Ok(())
            }
            Err(e) => {
                self.more = None;
                Err(e)
            }
        }
    }
}

impl HybridFsError {
    /// Convert to WASI error code.
    pub fn downcast(self) -> wasmtime::Result<types::ErrorCode> {
        Ok(vfs_error_to_error_code(&self.0))
    }
}

/// Convert VfsError to WASI ErrorCode.
pub fn vfs_error_to_error_code(err: &crate::VfsError) -> types::ErrorCode {
    match err {
        crate::VfsError::NotFound(_) => types::ErrorCode::NoEntry,
        crate::VfsError::AlreadyExists(_) => types::ErrorCode::Exist,
        crate::VfsError::NotDirectory(_) => types::ErrorCode::NotDirectory,
        crate::VfsError::NotFile(_) => types::ErrorCode::IsDirectory,
        crate::VfsError::DirectoryNotEmpty(_) => types::ErrorCode::NotEmpty,
        crate::VfsError::PermissionDenied(_) => types::ErrorCode::NotPermitted,
        crate::VfsError::AccessDenied(_) => types::ErrorCode::Access,
        crate::VfsError::NameTooLong(_) => types::ErrorCode::NameTooLong,
        crate::VfsError::TooManyOpenFiles(_) => types::ErrorCode::Quota,
        crate::VfsError::InvalidPath(_) => types::ErrorCode::Invalid,
        crate::VfsError::Io(_) => types::ErrorCode::Io,
        crate::VfsError::HostIo(err) => io_error_to_error_code(err),
        crate::VfsError::Storage(_) => types::ErrorCode::Io,
        crate::VfsError::InvalidSeek(_) => types::ErrorCode::Invalid,
        crate::VfsError::Busy(_) => types::ErrorCode::Busy,
        crate::VfsError::CrossDevice(_) => types::ErrorCode::CrossDevice,
        crate::VfsError::Unsupported(_) => types::ErrorCode::Unsupported,
        // ENOSPC: indistinguishable from a full disk from the guest's side.
        crate::VfsError::QuotaExceeded(_) => types::ErrorCode::InsufficientSpace,
        crate::VfsError::Guest(code) => *code,
    }
}

/// Convert std::io::Error to WASI ErrorCode.
pub(crate) fn io_error_to_error_code(err: &std::io::Error) -> types::ErrorCode {
    match err.kind() {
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
        std::io::ErrorKind::StorageFull => types::ErrorCode::InsufficientSpace,
        std::io::ErrorKind::Unsupported => types::ErrorCode::Unsupported,
        _ => types::ErrorCode::Io,
    }
}

mod generated {
    pub use super::{HybridDescriptor, HybridFsError, HybridReaddirIterator};

    wasmtime::component::bindgen!({
        path: "wit",
        world: "virtual-filesystem",
        trappable_error_type: {
            "wasi:filesystem/types.error-code" => HybridFsError,
        },
        with: {
            // Map to our hybrid descriptor type
            "wasi:filesystem/types.descriptor": HybridDescriptor,
            "wasi:filesystem/types.directory-entry-stream": HybridReaddirIterator,
            // Use wasmtime-wasi-io for stream types
            "wasi:io/poll": wasmtime_wasi_io::bindings::wasi::io::poll,
            "wasi:io/streams": wasmtime_wasi_io::bindings::wasi::io::streams,
            "wasi:io/error": wasmtime_wasi_io::bindings::wasi::io::error,
            // Use wasmtime-wasi for clocks
            "wasi:clocks/wall-clock": wasmtime_wasi::p2::bindings::clocks::wall_clock,
        },
        imports: {
            // Async so closing the last descriptor on an unlinked file can
            // delete it.
            "wasi:filesystem/types.[drop]descriptor": async | trappable,
            "wasi:filesystem/types.[method]descriptor.advise": async | trappable,
            "wasi:filesystem/types.[method]descriptor.create-directory-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.get-flags": async | trappable,
            "wasi:filesystem/types.[method]descriptor.get-type": async | trappable,
            "wasi:filesystem/types.[method]descriptor.is-same-object": async | trappable,
            "wasi:filesystem/types.[method]descriptor.link-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.metadata-hash": async | trappable,
            "wasi:filesystem/types.[method]descriptor.metadata-hash-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.open-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.read": async | trappable,
            "wasi:filesystem/types.[method]descriptor.read-directory": async | trappable,
            "wasi:filesystem/types.[method]descriptor.readlink-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.remove-directory-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.rename-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.set-size": async | trappable,
            "wasi:filesystem/types.[method]descriptor.set-times": async | trappable,
            "wasi:filesystem/types.[method]descriptor.set-times-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.stat": async | trappable,
            "wasi:filesystem/types.[method]descriptor.stat-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.symlink-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.sync": async | trappable,
            "wasi:filesystem/types.[method]descriptor.sync-data": async | trappable,
            "wasi:filesystem/types.[method]descriptor.unlink-file-at": async | trappable,
            "wasi:filesystem/types.[method]descriptor.write": async | trappable,
            "wasi:filesystem/types.[method]directory-entry-stream.read-directory-entry": async | trappable,
            default: trappable,
        },
        require_store_data_send: true,
    });
}

pub use generated::wasi::filesystem::{preopens, types};

/// Result type for hybrid VFS filesystem operations.
pub type HybridFsResult<T> = Result<T, HybridFsError>;

// Re-export wasmtime-wasi types that we need
pub use crate::perms::{DirPerms, FilePerms};

use wasmtime::component::HasData;

use crate::hybrid::HybridVfsState;
use crate::storage::VfsStorage;

/// Marker type for implementing filesystem Host traits via HybridVfsState.
pub struct HybridFilesystem<S: VfsStorage + Clone + 'static>(std::marker::PhantomData<S>);

impl<S: VfsStorage + Clone + 'static> HasData for HybridFilesystem<S> {
    type Data<'a> = HybridVfsState<'a, S>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_io_errors_keep_their_error_code() {
        use std::io::{Error, ErrorKind};
        for (kind, code) in [
            (ErrorKind::NotFound, types::ErrorCode::NoEntry),
            (ErrorKind::AlreadyExists, types::ErrorCode::Exist),
            (ErrorKind::DirectoryNotEmpty, types::ErrorCode::NotEmpty),
            (ErrorKind::ReadOnlyFilesystem, types::ErrorCode::ReadOnly),
            (ErrorKind::StorageFull, types::ErrorCode::InsufficientSpace),
        ] {
            let err = HybridFsError::from(Error::from(kind));
            assert_eq!(err.downcast().ok(), Some(code), "{kind:?}");
        }
    }
}
