//! Why a filesystem operation failed.

use crate::device::ChunkError;

/// Why a filesystem operation failed: the POSIX reasons, and two for a volume
/// that can't be mounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Errno {
    /// Nothing is at the path (`ENOENT`).
    NotFound,
    /// Something is already at the path (`EEXIST`).
    Exists,
    /// A directory was needed and something else was found (`ENOTDIR`).
    NotDirectory,
    /// Something other than a directory was needed (`EISDIR`).
    IsDirectory,
    /// The directory is not empty (`ENOTEMPTY`).
    NotEmpty,
    /// The request makes no sense: an empty or malformed name, a directory
    /// moved into itself, a link read from something that isn't one
    /// (`EINVAL`).
    Invalid,
    /// The operation is not allowed on this kind of file, such as a hard link
    /// to a directory (`EPERM`).
    NotPermitted,
    /// A name or path is too long (`ENAMETOOLONG`).
    NameTooLong,
    /// Too many symbolic links were followed (`ELOOP`).
    Loop,
    /// The volume is full (`ENOSPC`).
    NoSpace,
    /// The file would be larger than the filesystem can address (`EFBIG`).
    TooBig,
    /// The filesystem is mounted read-only (`EROFS`).
    ReadOnly,
    /// The volume's storage failed, or an earlier failure left the mounted
    /// filesystem unusable (`EIO`).
    Io,
    /// The volume holds no filesystem.
    NotFormatted,
    /// The volume holds something that is not this filesystem, or a newer
    /// version of it.
    BadVolume,
}

impl std::fmt::Display for Errno {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Errno::NotFound => "no such file or directory",
            Errno::Exists => "file exists",
            Errno::NotDirectory => "not a directory",
            Errno::IsDirectory => "is a directory",
            Errno::NotEmpty => "directory not empty",
            Errno::Invalid => "invalid argument",
            Errno::NotPermitted => "operation not permitted",
            Errno::NameTooLong => "name too long",
            Errno::Loop => "too many levels of symbolic links",
            Errno::NoSpace => "no space left in the volume",
            Errno::TooBig => "file too large",
            Errno::ReadOnly => "read-only filesystem",
            Errno::Io => "input/output error",
            Errno::NotFormatted => "the volume holds no filesystem",
            Errno::BadVolume => "the volume does not hold this filesystem",
        })
    }
}

impl std::error::Error for Errno {}

impl From<ChunkError> for Errno {
    fn from(e: ChunkError) -> Self {
        match e {
            ChunkError::ReadOnly => Errno::ReadOnly,
            ChunkError::NoSpace => Errno::NoSpace,
            ChunkError::OutOfRange | ChunkError::TooLarge | ChunkError::Failed => Errno::Io,
        }
    }
}

/// The result of a filesystem operation.
pub type Result<T> = std::result::Result<T, Errno>;
