//! Hybrid VFS that serves each preopen from either VFS storage or the real filesystem.
//!
//! This module provides a filesystem implementation that combines:
//! - VFS storage for sandboxed preopens (e.g., `/eryx`)
//! - Real filesystem passthrough for system preopens (e.g., `/python-stdlib`)
//!
//! This allows Python to access its stdlib while still providing an isolated
//! writable filesystem area for user code.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use cap_primitives::fs as capfs;

use crate::fork_local::ForkLocal;
use crate::perms::{DirPerms, FilePerms};
use wasmtime::component::ResourceTable;

use crate::storage::VfsStorage;
use crate::wasi_impl::VfsDescriptor;

/// A capability-restricted directory handle.
///
/// Wraps a sandboxed directory file descriptor and enforces `file_map`
/// restrictions on every filesystem operation. The inner fd is private, so
/// there is no way to bypass the filter — access control is enforced by the
/// type system, not by convention.
///
/// When `file_map` is `None`, all child paths are allowed (normal directory
/// mount). When `file_map` is `Some`, only mapped guest filenames can be
/// accessed, and they are transparently translated to host filenames. Such a
/// handle exposes files only: the mapped names can't be opened as or turned
/// into directories, renamed, or followed if they are symlinks, so the rest
/// of the host directory stays out of reach.
#[derive(Clone)]
pub struct RestrictedDir {
    inner: Arc<std::fs::File>,
    file_map: Option<HashMap<String, String>>,
}

impl std::fmt::Debug for RestrictedDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestrictedDir")
            .field("restricted", &self.file_map.is_some())
            .finish_non_exhaustive()
    }
}

impl RestrictedDir {
    /// Create an unrestricted directory handle (all child paths allowed).
    pub fn new(dir: std::fs::File) -> Self {
        Self {
            inner: Arc::new(dir),
            file_map: None,
        }
    }

    /// Create a restricted directory handle with a guest-to-host filename map.
    ///
    /// Only filenames present as keys in the map will be accessible.
    /// Guest filenames are transparently translated to host filenames.
    pub fn with_file_map(dir: std::fs::File, file_map: HashMap<String, String>) -> Self {
        Self {
            inner: Arc::new(dir),
            file_map: Some(file_map),
        }
    }

    /// Refuse an operation that a file-only (mapped) handle doesn't allow.
    fn check_unrestricted(&self, guest_rel_path: &str) -> Result<(), std::io::Error> {
        if self.file_map.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("not allowed on a single-file mount: {guest_rel_path}"),
            ));
        }
        Ok(())
    }

    /// The host directory handle, for counting open host descriptors.
    /// The guest names a file-map-restricted directory exposes, or `None`
    /// for an ordinary directory mount.
    pub(crate) fn mapped_names(&self) -> Option<impl Iterator<Item = &str>> {
        self.file_map
            .as_ref()
            .map(|map| map.keys().map(String::as_str))
    }

    pub(crate) fn handle(&self) -> &Arc<std::fs::File> {
        &self.inner
    }

    /// Check whether a guest-relative path is allowed.
    fn check_allowed(&self, guest_rel_path: &str) -> Result<(), std::io::Error> {
        match &self.file_map {
            None => Ok(()),
            Some(map) => {
                let normalized = guest_rel_path.trim_prefix("./");
                map.contains_key(normalized).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("access denied: {guest_rel_path}"),
                    )
                })
            }
        }
    }

    /// Translate a guest-relative path to a host-relative path.
    fn translate<'a>(&'a self, guest_rel_path: &'a str) -> &'a str {
        match &self.file_map {
            None => guest_rel_path,
            Some(map) => {
                let normalized = guest_rel_path.trim_prefix("./");
                map.get(normalized)
                    .map(String::as_str)
                    .unwrap_or(guest_rel_path)
            }
        }
    }

    // ========================================================================
    // Filesystem operations — each checks + translates before delegating
    // ========================================================================

    /// Open a file within this directory.
    ///
    /// On a single-file mount the mapped name is opened without following a
    /// symlink, so replacing it with a link can't redirect the open.
    pub fn open_with(
        &self,
        guest_path: &str,
        opts: &capfs::OpenOptions,
    ) -> std::io::Result<std::fs::File> {
        self.check_allowed(guest_path)?;
        if self.file_map.is_some() {
            let mut opts = opts.clone();
            opts._cap_fs_ext_follow(capfs::FollowSymlinks::No);
            return capfs::open(&self.inner, self.translate(guest_path).as_ref(), &opts);
        }
        capfs::open(&self.inner, self.translate(guest_path).as_ref(), opts)
    }

    /// Open a subdirectory. Not allowed on a single-file mount.
    pub fn open_dir(&self, guest_path: &str) -> std::io::Result<RestrictedDir> {
        self.check_allowed(guest_path)?;
        self.check_unrestricted(guest_path)?;
        let sub = capfs::open_dir(&self.inner, self.translate(guest_path).as_ref())?;
        Ok(RestrictedDir {
            inner: Arc::new(sub),
            file_map: None,
        })
    }

    /// A handle on `dir`, a directory just opened at `guest_path` with
    /// [`open_with`](Self::open_with), as [`open_dir`](Self::open_dir)
    /// would give. Not allowed on a single-file mount.
    pub fn subdir_from(
        &self,
        guest_path: &str,
        dir: std::fs::File,
    ) -> std::io::Result<RestrictedDir> {
        self.check_unrestricted(guest_path)?;
        Ok(RestrictedDir::new(dir))
    }

    /// Create a subdirectory. Not allowed on a single-file mount.
    pub fn create_dir(&self, guest_path: &str) -> std::io::Result<()> {
        self.check_allowed(guest_path)?;
        self.check_unrestricted(guest_path)?;
        capfs::create_dir(
            &self.inner,
            self.translate(guest_path).as_ref(),
            &capfs::DirOptions::new(),
        )
    }

    /// Get metadata for a child path.
    pub fn metadata(&self, guest_path: &str) -> std::io::Result<capfs::Metadata> {
        self.check_allowed(guest_path)?;
        capfs::stat(
            &self.inner,
            self.translate(guest_path).as_ref(),
            capfs::FollowSymlinks::Yes,
        )
    }

    /// Set the access and/or modification time of a child path.
    pub fn set_times(
        &self,
        guest_path: &str,
        atime: Option<std::time::SystemTime>,
        mtime: Option<std::time::SystemTime>,
        follow: bool,
    ) -> std::io::Result<()> {
        self.check_allowed(guest_path)?;
        let spec = |t: std::time::SystemTime| {
            capfs::SystemTimeSpec::Absolute(cap_primitives::time::SystemTime::from_std(t))
        };
        let path = self.translate(guest_path).as_ref();
        if follow {
            capfs::set_times(&self.inner, path, atime.map(spec), mtime.map(spec))
        } else {
            capfs::set_times_nofollow(&self.inner, path, atime.map(spec), mtime.map(spec))
        }
    }

    /// Set the times of the directory itself (no child path, no filter).
    pub fn set_dir_times(&self, times: std::fs::FileTimes) -> std::io::Result<()> {
        self.inner.set_times(times)
    }

    /// Get metadata for the directory itself (no child path, no filter).
    pub fn dir_metadata(&self) -> std::io::Result<capfs::Metadata> {
        capfs::Metadata::from_file(&self.inner)
    }

    /// Read a symbolic link.
    pub fn read_link(&self, guest_path: &str) -> std::io::Result<std::path::PathBuf> {
        self.check_allowed(guest_path)?;
        capfs::read_link(&self.inner, self.translate(guest_path).as_ref())
    }

    /// Remove a subdirectory.
    pub fn remove_dir(&self, guest_path: &str) -> std::io::Result<()> {
        self.check_allowed(guest_path)?;
        capfs::remove_dir(&self.inner, self.translate(guest_path).as_ref())
    }

    /// Remove a file.
    pub fn remove_file(&self, guest_path: &str) -> std::io::Result<()> {
        self.check_allowed(guest_path)?;
        capfs::remove_file(&self.inner, self.translate(guest_path).as_ref())
    }

    /// Rename a file or directory. Both source and destination are checked,
    /// and neither may be a single-file mount.
    pub fn rename(
        &self,
        old_guest: &str,
        dest: &RestrictedDir,
        new_guest: &str,
    ) -> std::io::Result<()> {
        self.check_allowed(old_guest)?;
        dest.check_allowed(new_guest)?;
        self.check_unrestricted(old_guest)?;
        dest.check_unrestricted(new_guest)?;
        capfs::rename(
            &self.inner,
            self.translate(old_guest).as_ref(),
            &dest.inner,
            dest.translate(new_guest).as_ref(),
        )
    }

    /// List directory entries, filtered and translated through the file map.
    ///
    /// If restricted, only mapped files are returned with guest-visible names.
    /// If unrestricted, all entries are returned as-is.
    pub fn entries(&self) -> std::io::Result<Vec<capfs::DirEntry>> {
        match &self.file_map {
            None => capfs::read_dir(&self.inner, ".".as_ref())?.collect::<Result<Vec<_>, _>>(),
            Some(map) => {
                let reverse: HashMap<&str, &str> = map
                    .iter()
                    .map(|(guest, host)| (host.as_str(), guest.as_str()))
                    .collect();
                let mut result = Vec::new();
                for entry in capfs::read_dir(&self.inner, ".".as_ref())? {
                    let entry = entry?;
                    let host_name = entry.file_name().to_string_lossy().into_owned();
                    if reverse.contains_key(host_name.as_str()) {
                        result.push(entry);
                    }
                }
                Ok(result)
            }
        }
    }

    /// Get the guest-visible name for a directory entry.
    ///
    /// If restricted, translates the host filename back to the guest filename.
    /// If unrestricted, returns the entry's filename as-is.
    pub fn guest_name(&self, entry: &capfs::DirEntry) -> String {
        let host_name = entry.file_name().to_string_lossy().into_owned();
        match &self.file_map {
            None => host_name,
            Some(map) => {
                for (guest, host) in map {
                    if host == &host_name {
                        return guest.clone();
                    }
                }
                host_name
            }
        }
    }
}

/// A real filesystem directory handle.
///
/// This wraps a restricted directory handle with permissions and
/// configuration. The underlying directory fd is not directly accessible —
/// all filesystem operations go through the handle's access control.
#[derive(Clone)]
pub struct RealDir {
    /// The restricted directory handle (enforces file_map at type level).
    pub(crate) dir: RestrictedDir,
    /// Directory permissions.
    pub(crate) dir_perms: DirPerms,
    /// Default file permissions for files in this directory.
    pub(crate) file_perms: FilePerms,
    /// Largest size, in bytes, a guest may grow a file beneath this directory
    /// to, by writing or truncating. `None` (the default) leaves writes
    /// unmetered: a writable host directory can then fill the host disk.
    pub(crate) max_file_size: Option<u64>,
}

impl std::fmt::Debug for RealDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealDir")
            .field("dir", &self.dir)
            .field("dir_perms", &self.dir_perms)
            .field("file_perms", &self.file_perms)
            .field("max_file_size", &self.max_file_size)
            .finish_non_exhaustive()
    }
}

impl RealDir {
    /// Create a new RealDir from a directory file descriptor.
    pub fn new(dir: std::fs::File, dir_perms: DirPerms, file_perms: FilePerms) -> Self {
        Self {
            dir: RestrictedDir::new(dir),
            dir_perms,
            file_perms,
            max_file_size: None,
        }
    }

    /// Limit how large a guest may make any file beneath this directory.
    ///
    /// Writes or truncations past `bytes` fail with `EFBIG`. Short of this,
    /// guest writes to a writable host directory are not metered.
    #[must_use]
    pub fn with_max_file_size(mut self, bytes: u64) -> Self {
        self.max_file_size = Some(bytes);
        self
    }

    /// Open a directory from a path.
    pub fn open_ambient(
        path: impl AsRef<Path>,
        dir_perms: DirPerms,
        file_perms: FilePerms,
    ) -> std::io::Result<Self> {
        let dir = capfs::open_ambient_dir(path.as_ref(), ambient_authority::ambient_authority())?;
        Ok(Self::new(dir, dir_perms, file_perms))
    }
}

/// A real filesystem file handle.
pub struct RealFile {
    /// The underlying file.
    pub(crate) file: Arc<std::fs::File>,
    /// File permissions.
    pub(crate) perms: FilePerms,
    /// Whether the file is open for reading.
    pub(crate) readable: bool,
    /// Whether the file is open for writing.
    pub(crate) writable: bool,
    /// Largest size a guest may grow the file to; see
    /// [`RealDir::with_max_file_size`].
    pub(crate) max_size: Option<u64>,
}

impl RealFile {
    /// Fail if writing up to `end` would grow the file past its size limit.
    pub(crate) fn check_size(&self, end: u64) -> std::io::Result<()> {
        check_file_size(self.max_size, end)
    }
}

/// Fail with `EFBIG` if `end` is past `max_size`.
pub(crate) fn check_file_size(max_size: Option<u64>, end: u64) -> std::io::Result<()> {
    match max_size {
        Some(max) if end > max => Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("file would grow to {end} bytes, over the {max} byte limit"),
        )),
        _ => Ok(()),
    }
}

impl std::fmt::Debug for RealFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealFile")
            .field("perms", &self.perms)
            .field("readable", &self.readable)
            .field("writable", &self.writable)
            .field("max_size", &self.max_size)
            .finish_non_exhaustive()
    }
}

/// A descriptor that can be either VFS-managed or real filesystem.
pub enum HybridDescriptor {
    /// A descriptor for VFS-managed paths (e.g., /data/*)
    Vfs(VfsDescriptor),
    /// A real filesystem directory.
    RealDir {
        /// The directory handle.
        dir: RealDir,
        /// The guest path this descriptor was opened from.
        guest_path: String,
    },
    /// A real filesystem file.
    RealFile {
        /// The file handle.
        file: RealFile,
        /// The guest path this descriptor was opened from.
        guest_path: String,
    },
    /// A read-only directory that only exists because mounts sit beneath it:
    /// the root (see [`HybridVfsCtx::add_root`]), `/dev`, or a parent of a
    /// nested mount such as `/mnt` for `/mnt/data`.
    Synthetic {
        /// The directory's guest path.
        guest_path: String,
    },
    /// A device file under `/dev`.
    Device(Device),
    /// A file or directory on a guest filesystem's mount: the guest's own
    /// descriptor, to which every call goes.
    GuestFs(crate::guest_fs::GuestFsDescriptor),
}

/// The device files [`HybridVfsCtx::add_root`] serves under `/dev`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    /// `/dev/null`: reads are empty, writes are discarded.
    Null,
    /// `/dev/zero`: reads return zero bytes, writes are discarded.
    Zero,
    /// `/dev/urandom`: reads return random bytes, writes are discarded.
    Urandom,
}

impl Device {
    /// Every device, in listing order.
    pub(crate) const ALL: [Device; 3] = [Device::Null, Device::Zero, Device::Urandom];

    /// The device's name under `/dev`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Device::Null => "null",
            Device::Zero => "zero",
            Device::Urandom => "urandom",
        }
    }

    /// The device's guest path.
    pub(crate) fn path(self) -> &'static str {
        match self {
            Device::Null => "/dev/null",
            Device::Zero => "/dev/zero",
            Device::Urandom => "/dev/urandom",
        }
    }
}

impl std::fmt::Debug for HybridDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HybridDescriptor::Vfs(d) => f.debug_tuple("Vfs").field(d).finish(),
            HybridDescriptor::RealDir { guest_path, .. } => f
                .debug_struct("RealDir")
                .field("guest_path", guest_path)
                .finish_non_exhaustive(),
            HybridDescriptor::RealFile { guest_path, .. } => f
                .debug_struct("RealFile")
                .field("guest_path", guest_path)
                .finish_non_exhaustive(),
            HybridDescriptor::Synthetic { guest_path } => f
                .debug_struct("Synthetic")
                .field("guest_path", guest_path)
                .finish(),
            HybridDescriptor::Device(device) => f.debug_tuple("Device").field(device).finish(),
            HybridDescriptor::GuestFs(d) => f.debug_tuple("GuestFs").field(d).finish(),
        }
    }
}

impl HybridDescriptor {
    /// Get the path this descriptor refers to.
    #[cfg(not(unix))]
    pub(crate) fn path(&self) -> &str {
        match self {
            HybridDescriptor::Vfs(d) => &d.path,
            HybridDescriptor::RealDir { guest_path, .. } => guest_path,
            HybridDescriptor::RealFile { guest_path, .. } => guest_path,
            HybridDescriptor::Synthetic { guest_path } => guest_path,
            HybridDescriptor::Device(device) => device.path(),
            // A guest filesystem's descriptor has no path the host knows of.
            HybridDescriptor::GuestFs(_) => "",
        }
    }
}

/// What a path seen from the root is; see [`HybridVfsCtx::resolve_from_root`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RootEntry {
    /// At or inside the preopen at `index`, `rest` below it ("" for the mount
    /// itself).
    Mount {
        /// Index into the context's preopens.
        index: usize,
        /// The path below the mount, without a leading `/`.
        rest: String,
    },
    /// A read-only directory above mounts (or `/` or `/dev` itself).
    Directory,
    /// A device under `/dev`.
    Device(Device),
    /// Nothing is there.
    NotFound,
}

/// What an entry of a synthetic directory is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    /// A mount or a directory above mounts.
    Directory,
    /// A file a single-file volume mounts.
    File,
    /// A device under `/dev`.
    Device,
}

/// Where a preopen is mounted; see [`HybridVfsCtx::mount_points`].
struct MountPoint {
    /// Index into the context's preopens.
    index: usize,
    /// The mounted directory or file's normalized guest path.
    path: String,
    /// For a single-file volume, the file's name in the preopen's directory.
    file: Option<String>,
}

/// `path` below the directory `dir`, without a leading `/` ("" for `dir`
/// itself), if `path` is at or under it. Both must be normalized.
fn strip_dir_prefix<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir == "/" {
        return Some(path.trim_start_matches('/'));
    }
    let rest = path.strip_prefix(dir)?;
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix('/')
    }
}

/// Normalize an absolute guest path: no `.`, `..` or empty components, a
/// leading `/` and no trailing one. `..` can't climb above `/`.
pub(crate) fn normalize_guest_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// `rel` resolved against the directory `dir`, normalized.
pub(crate) fn join_guest_path(dir: &str, rel: &str) -> String {
    normalize_guest_path(&format!("{dir}/{rel}"))
}

/// Configuration for a preopen directory.
#[derive(Clone)]
pub enum HybridPreopen {
    /// A VFS-managed preopen (virtual storage).
    Vfs {
        /// Guest-visible path (e.g., "/data")
        guest_path: String,
        /// Directory permissions
        dir_perms: DirPerms,
        /// File permissions for files in this directory
        file_perms: FilePerms,
        /// Which of the context's storages backs it (0 is the default)
        storage: usize,
    },
    /// A real filesystem preopen.
    Real {
        /// Guest-visible path (e.g., "/python-stdlib")
        guest_path: String,
        /// The directory handle.
        dir: RealDir,
    },
    /// The read-only root, `/`: see [`HybridVfsCtx::add_root`].
    Root,
    /// A guest filesystem's mount: see [`HybridVfsCtx::add_guest_fs_preopen`].
    GuestFs {
        /// Guest-visible path (e.g., "/workspace")
        guest_path: String,
        /// The mount, whose root this is.
        mount: crate::guest_fs::GuestFsMount,
    },
}

impl std::fmt::Debug for HybridPreopen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HybridPreopen::Vfs {
                guest_path,
                dir_perms,
                file_perms,
                storage,
            } => f
                .debug_struct("Vfs")
                .field("guest_path", guest_path)
                .field("dir_perms", dir_perms)
                .field("file_perms", file_perms)
                .field("storage", storage)
                .finish(),
            HybridPreopen::Real { guest_path, dir } => f
                .debug_struct("Real")
                .field("guest_path", guest_path)
                .field("dir", dir)
                .finish(),
            HybridPreopen::Root => f.write_str("Root"),
            HybridPreopen::GuestFs { guest_path, mount } => f
                .debug_struct("GuestFs")
                .field("guest_path", guest_path)
                .field("mount", mount)
                .finish(),
        }
    }
}

/// Context for hybrid VFS operations.
///
/// This combines VFS storage with real filesystem passthrough. Each preopen
/// is either VFS-backed or a real directory, and every descriptor opened
/// beneath it stays on the same side.
pub struct HybridVfsCtx<S: VfsStorage + Clone> {
    /// The VFS storage backends for virtual paths, by id: the default one
    /// (0), then one per [`add_storage_preopen`](Self::add_storage_preopen).
    /// Ids are unique among a context and its [`fork`](Self::fork)s (see
    /// `next_storage`), since `open_files`, which they share, is keyed by
    /// them: sibling children mounting different storages at one path must
    /// not share each other's open-file marks.
    pub(crate) storages: HashMap<usize, S>,
    /// The next storage id, shared with forks.
    next_storage: Arc<AtomicUsize>,
    /// Preopened directories (both VFS and real).
    pub(crate) preopens: Vec<HybridPreopen>,
    /// Host files and directories the guest has opened. A handle stays open
    /// while any descriptor or stream holds it, so dead entries are pruned
    /// when the count is checked.
    open_host_files: Vec<Weak<std::fs::File>>,
    /// Limit on `open_host_files`.
    max_open_host_files: usize,
    /// Budget shared with every other context in the process.
    process_budget: &'static HostFileBudget,
    /// VFS files open through descriptors, shared with [`fork`](Self::fork)ed
    /// contexts so a child's unlinks and creates see the parent's open files.
    pub(crate) open_files: Arc<Mutex<crate::wasi_impl::OpenFiles>>,
    /// How many of `open_files`' descriptor counts are this context's, so
    /// dropping it with files still open (a child that exits without
    /// closing them, or is killed) gives them back.
    held_files: HashMap<(usize, String), usize>,
}

/// Default limit on host files and directories one guest can hold open at
/// once beneath real-directory preopens.
///
/// Every open is a host file descriptor, and the process's descriptor limit is
/// shared with everything else running in it.
pub const DEFAULT_MAX_OPEN_HOST_FILES: usize = 256;

/// Host files and directories open across every [`HybridVfsCtx`] in the
/// process, so many concurrent guests can't exhaust the process's descriptor
/// limit between them.
static PROCESS_HOST_FILES: HostFileBudget = HostFileBudget::new(UNSET);

/// `max` value meaning "derive the default on first use".
const UNSET: usize = usize::MAX;

/// Set how many host files and directories all guests in this process may
/// hold open at once, summed over every [`HybridVfsCtx`]. Opens past the limit
/// fail with the same quota error as the per-context
/// [`with_max_open_host_files`](HybridVfsCtx::with_max_open_host_files) limit.
///
/// The default is half the process's soft `RLIMIT_NOFILE`, read once, the
/// first time a guest opens a host file, and never below
/// [`DEFAULT_MAX_OPEN_HOST_FILES`] (so a low limit such as macOS's usual 256
/// doesn't undercut one sandbox's own limit). On non-Unix platforms, or with
/// no limit set, it is 4096. Raise `RLIMIT_NOFILE` before the first open for a
/// larger default. Passing `usize::MAX` restores the default.
pub fn set_process_max_open_host_files(max: usize) {
    PROCESS_HOST_FILES.max.store(max, Ordering::Relaxed);
}

/// The current process-wide limit; see [`set_process_max_open_host_files`].
pub fn process_max_open_host_files() -> usize {
    PROCESS_HOST_FILES.max()
}

/// Fallback process-wide limit when no descriptor limit can be read.
const FALLBACK_PROCESS_MAX_OPEN_HOST_FILES: usize = 4096;

fn default_process_max_open_host_files() -> usize {
    #[cfg(unix)]
    if let Some(soft) = rustix::process::getrlimit(rustix::process::Resource::Nofile).current {
        return usize::try_from(soft / 2)
            .unwrap_or(usize::MAX)
            .max(DEFAULT_MAX_OPEN_HOST_FILES);
    }
    FALLBACK_PROCESS_MAX_OPEN_HOST_FILES
}

/// A limit on host handles shared by several contexts.
pub(crate) struct HostFileBudget {
    /// Per process, so a forked child neither counts the parent's handles nor
    /// waits on a lock a parent thread held at the fork.
    open: ForkLocal<Mutex<Vec<Weak<std::fs::File>>>>,
    max: AtomicUsize,
}

impl HostFileBudget {
    pub(crate) const fn new(max: usize) -> Self {
        Self {
            open: ForkLocal::new(|| Mutex::new(Vec::new())),
            max: AtomicUsize::new(max),
        }
    }

    fn max(&self) -> usize {
        match self.max.load(Ordering::Relaxed) {
            UNSET => {
                let max = default_process_max_open_host_files();
                // A concurrent explicit set wins over the derived default.
                let _ = self
                    .max
                    .compare_exchange(UNSET, max, Ordering::Relaxed, Ordering::Relaxed);
                self.max.load(Ordering::Relaxed)
            }
            max => max,
        }
    }

    /// Count `file` against the budget, or fail if it is used up.
    fn admit(&self, file: &Arc<std::fs::File>) -> crate::VfsResult<()> {
        let max = self.max();
        // The list holds no invariant a panic could break, so a poisoned lock
        // is still usable.
        let mut open = self.open.get().lock().unwrap_or_else(|e| e.into_inner());
        open.retain(|f| f.strong_count() > 0);
        if open.len() >= max {
            return Err(crate::VfsError::TooManyOpenFiles(format!(
                "process-wide limit of {max} open host files reached"
            )));
        }
        open.push(Arc::downgrade(file));
        Ok(())
    }
}

impl<S: VfsStorage + Clone> Drop for HybridVfsCtx<S> {
    fn drop(&mut self) {
        // The guest never closed these, and drop can't await a deletion: an
        // unlinked file's last count going here leaves it in storage under
        // its name again, an ordinary file the guest can remove.
        let mut open_files = lock(&self.open_files);
        for ((storage, path), held) in self.held_files.drain() {
            for _ in 0..held {
                open_files.close(storage, &path);
            }
        }
    }
}

impl<S: VfsStorage + Clone> std::fmt::Debug for HybridVfsCtx<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridVfsCtx")
            .field("preopens", &self.preopens.len())
            .finish_non_exhaustive()
    }
}

impl<S: VfsStorage + Clone> HybridVfsCtx<S> {
    /// Create a new hybrid VFS context with the given storage.
    ///
    /// By default, no paths are configured. Use `add_vfs_preopen` and
    /// `add_real_preopen` to configure paths.
    pub fn new(storage: S) -> Self {
        Self {
            storages: HashMap::from([(0, storage)]),
            next_storage: Arc::new(AtomicUsize::new(1)),
            preopens: Vec::new(),
            open_host_files: Vec::new(),
            max_open_host_files: DEFAULT_MAX_OPEN_HOST_FILES,
            process_budget: &PROCESS_HOST_FILES,
            open_files: Default::default(),
            held_files: HashMap::new(),
        }
    }

    /// A context for a child process: the same storages and preopens, so the
    /// child sees the parent's files and nothing else, but its own count of
    /// open host files (under the same limit and process-wide budget).
    #[must_use]
    pub fn fork(&self) -> Self {
        Self {
            storages: self.storages.clone(),
            next_storage: Arc::clone(&self.next_storage),
            preopens: self.preopens.clone(),
            open_host_files: Vec::new(),
            max_open_host_files: self.max_open_host_files,
            process_budget: self.process_budget,
            open_files: self.open_files.clone(),
            held_files: HashMap::new(),
        }
    }

    /// Set how many host files and directories the guest may hold open at
    /// once (default [`DEFAULT_MAX_OPEN_HOST_FILES`]). Opens past the limit
    /// fail until the guest closes some.
    #[must_use]
    pub fn with_max_open_host_files(mut self, max: usize) -> Self {
        self.max_open_host_files = max;
        self
    }

    /// Fail if the guest already holds the maximum number of host handles.
    pub(crate) fn check_open_host_files(&mut self) -> crate::VfsResult<()> {
        self.open_host_files.retain(|f| f.strong_count() > 0);
        if self.open_host_files.len() >= self.max_open_host_files {
            return Err(crate::VfsError::TooManyOpenFiles(format!(
                "limit of {} open host files reached",
                self.max_open_host_files
            )));
        }
        Ok(())
    }

    /// Count a newly opened host handle against this context's limit and the
    /// process-wide one. On error the caller drops `file`, closing it.
    pub(crate) fn track_open_host_file(
        &mut self,
        file: &Arc<std::fs::File>,
    ) -> crate::VfsResult<()> {
        self.process_budget.admit(file)?;
        self.open_host_files.push(Arc::downgrade(file));
        Ok(())
    }

    /// Share `budget` instead of the process-wide one, so tests can use a
    /// small limit without affecting each other.
    #[cfg(test)]
    pub(crate) fn with_process_budget(mut self, budget: &'static HostFileBudget) -> Self {
        self.process_budget = budget;
        self
    }

    /// The VFS files open through descriptors.
    pub(crate) fn open_files(&self) -> std::sync::MutexGuard<'_, crate::wasi_impl::OpenFiles> {
        lock(&self.open_files)
    }

    /// Note a descriptor of this context opening VFS file `path`.
    pub(crate) fn count_open(&mut self, storage: usize, path: &str) {
        self.open_files().open(storage, path);
        *self
            .held_files
            .entry((storage, path.to_string()))
            .or_default() += 1;
    }

    /// Note a descriptor of this context on `path` closing. Returns whether
    /// the caller must now delete the file (see `OpenFiles::close`).
    pub(crate) fn count_close(&mut self, storage: usize, path: &str) -> bool {
        let key = (storage, path.to_string());
        if let Some(held) = self.held_files.get_mut(&key) {
            *held -= 1;
            if *held == 0 {
                self.held_files.remove(&key);
            }
        }
        self.open_files().close(storage, path)
    }

    /// The storage backing a VFS descriptor.
    pub(crate) fn storage_for(&self, desc: &crate::wasi_impl::VfsDescriptor) -> &S {
        &self.storages[&desc.storage]
    }

    /// Add a VFS-managed preopen directory, backed by the context's storage.
    ///
    /// Descriptors opened under this preopen are handled by VFS storage.
    /// The directory will be created in storage if it doesn't exist.
    pub fn add_vfs_preopen(
        &mut self,
        guest_path: impl Into<String>,
        dir_perms: DirPerms,
        file_perms: FilePerms,
    ) {
        self.add_preopen_on(0, guest_path.into(), dir_perms, file_perms);
    }

    /// Add a preopen directory backed by its own `storage`, instead of the
    /// context's.
    ///
    /// The guest sees `guest_path` and everything beneath it in `storage`,
    /// under their full guest paths (as with the context's storage), so one
    /// storage can back several preopens. Renames between it and another
    /// storage fail with `EXDEV`, like renames between filesystems.
    ///
    /// `guest_path` is created in a writable `storage` if it's missing (with
    /// [`mkdir_sync`](VfsStorage::mkdir_sync), so only where the storage can:
    /// an [`OverlayStorage`](crate::OverlayStorage) has only its root, which
    /// it made itself); a read-only one (`dir_perms` without `MUTATE`) is
    /// left untouched, so it should already contain it.
    pub fn add_storage_preopen(
        &mut self,
        guest_path: impl Into<String>,
        storage: S,
        dir_perms: DirPerms,
        file_perms: FilePerms,
    ) {
        let id = self.next_storage.fetch_add(1, Ordering::Relaxed);
        self.storages.insert(id, storage);
        self.add_preopen_on(id, guest_path.into(), dir_perms, file_perms);
    }

    fn add_preopen_on(
        &mut self,
        storage: usize,
        guest_path: String,
        dir_perms: DirPerms,
        file_perms: FilePerms,
    ) {
        // Ensure the directory exists in storage, unless the guest can't
        // change it: then neither should we.
        // We use the sync method since this is called during setup before
        // the async runtime might be fully available.
        if dir_perms.contains(DirPerms::MUTATE)
            && let Err(e) = self.storages[&storage].mkdir_sync(&guest_path)
        {
            tracing::warn!(
                "Failed to create VFS preopen directory {}: {}",
                guest_path,
                e
            );
        }

        self.preopens.push(HybridPreopen::Vfs {
            guest_path,
            dir_perms,
            file_perms,
            storage,
        });
    }

    /// Serve `/` as a read-only directory holding the other preopens, with
    /// `/dev/null`, `/dev/zero` and `/dev/urandom` beneath it.
    ///
    /// Tools that walk up to `/` (`mkdir -p`, `realpath`, git's repository
    /// discovery) need it to be statable. A path under a mount still goes to
    /// that mount; anything else under `/` doesn't exist, and nothing can be
    /// created, written, renamed or removed there. A mount at `/dev` replaces
    /// the devices. Does nothing if a directory is already mounted at `/`.
    pub fn add_root(&mut self) {
        // A single-file volume at the top level (`/config.json`) mounts a
        // restricted view of its host directory at `/`; the root serves that
        // file instead, so it doesn't count.
        let has_root = self.preopens.iter().any(|p| match p {
            HybridPreopen::Root => true,
            HybridPreopen::Vfs { guest_path, .. } | HybridPreopen::GuestFs { guest_path, .. } => {
                normalize_guest_path(guest_path) == "/"
            }
            HybridPreopen::Real { guest_path, dir } => {
                dir.dir.mapped_names().is_none() && normalize_guest_path(guest_path) == "/"
            }
        });
        if !has_root {
            self.preopens.push(HybridPreopen::Root);
        }
    }

    /// What the absolute guest path `path` (already normalized) is, as seen
    /// from the root: inside a mount, a directory above mounts, a device, or
    /// nothing.
    pub(crate) fn resolve_from_root(&self, path: &str) -> RootEntry {
        // The longest mount at or above `path` wins, as in the guest's libc.
        let mount = self
            .mount_points()
            .filter_map(|point| {
                let below = strip_dir_prefix(path, &point.path)?;
                // A mounted file is served by its preopen, its host directory.
                let rest = match &point.file {
                    Some(name) if below.is_empty() => name.clone(),
                    Some(_) => return None,
                    None => below.to_owned(),
                };
                Some((point.index, point.path.len(), rest))
            })
            .max_by_key(|(_, len, _)| *len);
        if let Some((index, _, rest)) = mount {
            return RootEntry::Mount { index, rest };
        }
        if let Some(device) = Device::ALL.into_iter().find(|d| d.path() == path) {
            return RootEntry::Device(device);
        }
        if path == "/" || path == "/dev" || !self.synthetic_children(path).is_empty() {
            return RootEntry::Directory;
        }
        RootEntry::NotFound
    }

    /// The entries of the synthetic directory `path`: the next component of
    /// each mount beneath it, and under `/dev`, the devices.
    pub(crate) fn synthetic_children(&self, path: &str) -> Vec<(String, EntryKind)> {
        let mut names: Vec<(String, EntryKind)> = Vec::new();
        let mut push = |name: &str, kind: EntryKind| {
            if !names.iter().any(|(n, _)| n == name) {
                names.push((name.to_owned(), kind));
            }
        };
        for point in self.mount_points() {
            if let Some(rest) = strip_dir_prefix(&point.path, path) {
                let mut components = rest.split('/').filter(|c| !c.is_empty());
                if let Some(name) = components.next() {
                    let leaf = components.next().is_none();
                    let kind = if leaf && point.file.is_some() {
                        EntryKind::File
                    } else {
                        EntryKind::Directory
                    };
                    push(name, kind);
                }
            }
        }
        if path == "/" {
            push("dev", EntryKind::Directory);
        }
        if path == "/dev" {
            for device in Device::ALL {
                push(device.name(), EntryKind::Device);
            }
        }
        names
    }

    /// Where each preopen is mounted, as the root sees it: a directory, or
    /// for a single-file volume each file it exposes.
    fn mount_points(&self) -> impl Iterator<Item = MountPoint> + '_ {
        self.preopens
            .iter()
            .enumerate()
            .flat_map(|(index, preopen)| {
                let (guest_path, names): (_, Option<Vec<String>>) = match preopen {
                    HybridPreopen::Vfs { guest_path, .. }
                    | HybridPreopen::GuestFs { guest_path, .. } => (guest_path, None),
                    HybridPreopen::Real { guest_path, dir } => (
                        guest_path,
                        dir.dir
                            .mapped_names()
                            .map(|names| names.map(str::to_owned).collect()),
                    ),
                    HybridPreopen::Root => return Vec::new(),
                };
                let dir = normalize_guest_path(guest_path);
                match names {
                    None => vec![MountPoint {
                        index,
                        path: dir,
                        file: None,
                    }],
                    Some(names) => names
                        .into_iter()
                        .map(|name| MountPoint {
                            index,
                            path: join_guest_path(&dir, &name),
                            file: Some(name),
                        })
                        .collect(),
                }
            })
    }

    /// Whether the guest is handed the preopen at `index`. With the root, a
    /// single-file volume's view of its host directory at `/` isn't: the
    /// root serves its file, and two preopens at `/` would leave the guest
    /// choosing between them.
    pub(crate) fn exposes_preopen(&self, index: usize) -> bool {
        match &self.preopens[index] {
            HybridPreopen::Real { guest_path, dir } => {
                !(dir.dir.mapped_names().is_some()
                    && normalize_guest_path(guest_path) == "/"
                    && self
                        .preopens
                        .iter()
                        .any(|p| matches!(p, HybridPreopen::Root)))
            }
            _ => true,
        }
    }

    /// The descriptor a preopen is opened as.
    pub(crate) fn preopen_descriptor(preopen: &HybridPreopen) -> (HybridDescriptor, String) {
        match preopen {
            HybridPreopen::Vfs {
                guest_path,
                dir_perms,
                file_perms,
                storage,
            } => {
                let mut vfs_desc = VfsDescriptor::dir(guest_path.clone(), *dir_perms, *file_perms);
                vfs_desc.storage = *storage;
                (HybridDescriptor::Vfs(vfs_desc), guest_path.clone())
            }
            HybridPreopen::Real { guest_path, dir } => (
                HybridDescriptor::RealDir {
                    dir: dir.clone(),
                    guest_path: guest_path.clone(),
                },
                guest_path.clone(),
            ),
            HybridPreopen::Root => (
                HybridDescriptor::Synthetic {
                    guest_path: "/".to_owned(),
                },
                "/".to_owned(),
            ),
            HybridPreopen::GuestFs { guest_path, mount } => (
                HybridDescriptor::GuestFs(mount.root_descriptor(&normalize_guest_path(guest_path))),
                guest_path.clone(),
            ),
        }
    }

    /// Remove whatever is mounted at `guest_path` (a directory, a
    /// single-file volume's file, or single-file volumes in it), so a mount added there next replaces it
    /// instead of sitting beside it, which would leave the guest choosing
    /// between them. Mounts above or below `guest_path` stay, as does the
    /// root.
    pub fn unmount(&mut self, guest_path: &str) {
        let path = normalize_guest_path(guest_path);
        // A single-file volume's preopen is its directory, so one in
        // `guest_path` goes too: two preopens there would collide.
        let mut gone: Vec<usize> = self
            .mount_points()
            .filter(|point| point.path == path)
            .map(|point| point.index)
            .collect();
        gone.extend(self.preopens.iter().enumerate().filter_map(|(i, p)| {
            let at = match p {
                HybridPreopen::Vfs { guest_path, .. }
                | HybridPreopen::Real { guest_path, .. }
                | HybridPreopen::GuestFs { guest_path, .. } => guest_path,
                HybridPreopen::Root => return None,
            };
            (normalize_guest_path(at) == path).then_some(i)
        }));
        let mut index = 0;
        self.preopens.retain(|_| {
            index += 1;
            !gone.contains(&(index - 1))
        });
    }

    /// Mount a guest filesystem at `guest_path`. Every descriptor under it
    /// is the guest's, and every call on one goes to the guest with its
    /// path as the sandbox gave it. A read-only mount refuses writes here
    /// too.
    pub fn add_guest_fs_preopen(
        &mut self,
        guest_path: impl Into<String>,
        mount: crate::guest_fs::GuestFsMount,
    ) {
        self.preopens.push(HybridPreopen::GuestFs {
            guest_path: guest_path.into(),
            mount,
        });
    }

    /// Add a real filesystem preopen directory.
    ///
    /// Paths under `guest_path` will be passed through to the real filesystem.
    pub fn add_real_preopen(&mut self, guest_path: impl Into<String>, dir: RealDir) {
        self.preopens.push(HybridPreopen::Real {
            guest_path: guest_path.into(),
            dir,
        });
    }

    /// Add a real filesystem preopen from a host path.
    ///
    /// Opens the directory at `host_path` and maps it to `guest_path`.
    pub fn add_real_preopen_path(
        &mut self,
        guest_path: impl Into<String>,
        host_path: impl AsRef<Path>,
        dir_perms: DirPerms,
        file_perms: FilePerms,
    ) -> std::io::Result<()> {
        let dir = RealDir::open_ambient(host_path, dir_perms, file_perms)?;
        self.add_real_preopen(guest_path, dir);
        Ok(())
    }

    /// Add a real filesystem preopen for a single host file.
    ///
    /// This mounts the file's parent directory at the guest file's parent path,
    /// restricted so only the specified filename is accessible.
    ///
    /// For example, mounting host `/home/ben/fetch.py` at guest `/mnt/fetch.py`
    /// opens `/home/ben/` at `/mnt/` but only allows access to `fetch.py`.
    /// The guest can read, write, replace or remove that file (as the
    /// permissions allow) but can't list, open or create anything else in the
    /// host directory. A `host_path` that is a symlink is resolved here, once.
    /// `max_file_size` works as in [`RealDir::with_max_file_size`].
    pub fn add_real_file_preopen_path(
        &mut self,
        guest_path: impl Into<String>,
        host_path: impl AsRef<Path>,
        dir_perms: DirPerms,
        file_perms: FilePerms,
        max_file_size: Option<u64>,
    ) -> std::io::Result<()> {
        // Resolve symlinks now: the mapped name is later opened without
        // following one.
        let host_path = &std::fs::canonicalize(host_path.as_ref())?;
        let guest_path = guest_path.into();

        let host_parent = host_path.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("file has no parent directory: {}", host_path.display()),
            )
        })?;

        let file_name = host_path
            .file_name()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("file has no name: {}", host_path.display()),
                )
            })?
            .to_string_lossy()
            .into_owned();

        let guest_parent = guest_path
            .rsplit_once('/')
            .map(|(parent, _)| {
                if parent.is_empty() {
                    "/".to_string()
                } else {
                    parent.to_string()
                }
            })
            .unwrap_or_else(|| "/".to_string());

        let guest_file_name = guest_path
            .rsplit_once('/')
            .map(|(_, name)| name.to_string())
            .unwrap_or_else(|| guest_path.clone());

        let raw_dir = capfs::open_ambient_dir(host_parent, ambient_authority::ambient_authority())?;
        let restricted =
            RestrictedDir::with_file_map(raw_dir, HashMap::from([(guest_file_name, file_name)]));
        let dir = RealDir {
            dir: restricted,
            dir_perms,
            file_perms,
            max_file_size,
        };
        self.add_real_preopen(guest_parent, dir);
        Ok(())
    }
}

/// A view into the hybrid VFS state for WASI trait implementations.
pub struct HybridVfsState<'a, S: VfsStorage + Clone> {
    /// The hybrid VFS context.
    pub ctx: &'a mut HybridVfsCtx<S>,
    /// The resource table for managing descriptors.
    pub table: &'a mut ResourceTable,
}

impl<S: VfsStorage + Clone> std::fmt::Debug for HybridVfsState<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridVfsState")
            .field("ctx", &self.ctx)
            .finish_non_exhaustive()
    }
}

impl<'a, S: VfsStorage + Clone> HybridVfsState<'a, S> {
    /// Create a new hybrid VFS state.
    pub fn new(ctx: &'a mut HybridVfsCtx<S>, table: &'a mut ResourceTable) -> Self {
        Self { ctx, table }
    }
}

/// Lock a context's open files. Every holder only updates counts and marks,
/// so a panic mid-update can't leave them worse than a lost mark.
pub(crate) fn lock(
    open_files: &Mutex<crate::wasi_impl::OpenFiles>,
) -> std::sync::MutexGuard<'_, crate::wasi_impl::OpenFiles> {
    open_files
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_fork_shares_files_and_mounts_but_not_open_host_files() {
        let storage = crate::ArcStorage::new(std::sync::Arc::new(crate::InMemoryStorage::new()));
        let mut parent = HybridVfsCtx::new(storage).with_max_open_host_files(3);
        parent.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());
        let file = std::sync::Arc::new(tempfile::tempfile().unwrap());
        parent.track_open_host_file(&file).unwrap();

        let child = parent.fork();
        assert_eq!(child.preopens.len(), 1);
        assert_eq!(child.max_open_host_files, 3);
        assert!(child.open_host_files.is_empty());
        // Same storage: the child's writes are the parent's files.
        child.storages[&0].write("/data/f", b"x").await.unwrap();
        assert_eq!(parent.storages[&0].read("/data/f").await.unwrap(), b"x");
    }

    #[test]
    fn unmount_removes_only_the_mount_at_the_path() {
        let storage = crate::ArcStorage::new(std::sync::Arc::new(crate::InMemoryStorage::new()));
        let mut ctx = HybridVfsCtx::new(storage);
        ctx.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());
        ctx.add_vfs_preopen("/data/go/", DirPerms::all(), FilePerms::all());
        ctx.add_vfs_preopen("/data/go/sub", DirPerms::all(), FilePerms::all());
        ctx.add_root();

        ctx.unmount("/data/./go");
        let paths: Vec<String> = ctx.mount_points().map(|point| point.path).collect();
        assert_eq!(paths, ["/data", "/data/go/sub"]);
        assert_eq!(ctx.preopens.len(), 3, "the root stays");

        // A single-file volume in the directory goes with it.
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("f"), b"f").unwrap();
        ctx.add_real_file_preopen_path(
            "/data/go/f",
            temp.path().join("f"),
            DirPerms::READ,
            FilePerms::READ,
            None,
        )
        .unwrap();
        ctx.unmount("/data/go");
        assert_eq!(ctx.preopens.len(), 3);
    }

    /// Forks adding storages give them different ids, since they share the
    /// open-file marks keyed by them.
    #[test]
    fn sibling_forks_storages_get_their_own_ids() {
        let storage = || crate::ArcStorage::new(std::sync::Arc::new(crate::InMemoryStorage::new()));
        let parent = HybridVfsCtx::new(storage());
        let (mut a, mut b) = (parent.fork(), parent.fork());
        a.add_storage_preopen("/cache", storage(), DirPerms::all(), FilePerms::all());
        b.add_storage_preopen("/cache", storage(), DirPerms::all(), FilePerms::all());
        let id = |ctx: &HybridVfsCtx<_>| match ctx.preopens.last() {
            Some(HybridPreopen::Vfs { storage, .. }) => *storage,
            _ => unreachable!(),
        };
        assert_ne!(id(&a), id(&b));
        assert_ne!(id(&a), 0);
    }

    #[test]
    fn single_file_mount_exposes_only_the_file() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("mapped"), b"mapped").unwrap();
        std::fs::write(temp.path().join("sibling"), b"sibling").unwrap();
        let handle =
            capfs::open_ambient_dir(temp.path(), ambient_authority::ambient_authority()).unwrap();
        let dir =
            RestrictedDir::with_file_map(handle, HashMap::from([("f".into(), "mapped".into())]));
        let denied = |r: std::io::Result<()>| {
            assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        };

        denied(dir.open_dir("f").map(drop));
        denied(dir.create_dir("f"));
        denied(dir.rename("f", &dir, "f"));
        denied(
            dir.open_with("sibling", &capfs::OpenOptions::new())
                .map(drop),
        );

        // A symlink planted at the mapped name is not followed.
        std::fs::remove_file(temp.path().join("mapped")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("sibling", temp.path().join("mapped")).unwrap();
            let mut opts = capfs::OpenOptions::new();
            opts.read(true);
            assert!(dir.open_with("f", &opts).is_err());
        }
    }
}
