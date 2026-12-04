//! Virtual Filesystem for Eryx Sandbox
//!
//! Provides a custom `wasi:filesystem` implementation backed by a key-value
//! store, allowing sandboxed Python code to read and write files that persist
//! across sandbox executions.
//!
//! ## Architecture
//!
//! The VFS consists of:
//! - [`VfsStorage`] - A trait for pluggable storage backends
//! - [`InMemoryStorage`] - An in-memory implementation for testing
//! - [`OverlayStorage`] - A copy-on-write overlay of a read-only storage
//! - `GuestFsStorage` (feature `guest-fs`) - files served by a filesystem
//!   that runs in the sandbox, as a guest of its own. With the `disk`
//!   feature it can be kept on a disk of opaque chunks
//! - WASI host implementations that bridge storage to the component model
//!
//! ## Usage
//!
//! ```rust,ignore
//! use eryx_vfs::{InMemoryStorage, VfsCtx, VfsState, VfsView, add_vfs_to_linker};
//! use std::sync::Arc;
//!
//! // Create storage
//! let storage = Arc::new(InMemoryStorage::new());
//!
//! // Create VFS context
//! let mut vfs_ctx = VfsCtx::new(storage);
//!
//! // Add WASI to linker first, then override filesystem with VFS
//! wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
//! add_vfs_to_linker(&mut linker)?;
//! ```

#![deny(unsafe_code)]

mod bindings;
#[cfg(feature = "disk")]
mod disk;
mod error;
mod file_io;
mod fork_local;
mod fs_plugin;
mod guest_common;
#[cfg(feature = "guest-fs")]
mod guest_fs;
mod host;
mod hybrid;
mod hybrid_bindings;
mod hybrid_host;
mod hybrid_p3;
mod linker;
mod overlay;
mod perms;
pub mod scrubbing;
mod storage;
mod streams;
mod wasi_impl;

pub use error::{VfsError, VfsResult};
pub use fs_plugin::{FsPlugin, PluginCommit, PluginMount, PluginMountOptions, PluginObjects};
#[cfg(feature = "guest-fs")]
pub use guest_fs::{
    GuestFs, GuestFsBacking, GuestFsOptions, GuestFsState, GuestFsStorage, GuestFsUsage, Unmounted,
};
pub use hybrid::{
    DEFAULT_MAX_OPEN_HOST_FILES, HybridVfsCtx, HybridVfsState, RealDir,
    process_max_open_host_files, set_process_max_open_host_files,
};
pub use linker::{
    HybridVfsView, VfsView, add_hybrid_vfs_to_linker, add_hybrid_vfs_to_linker_p3,
    add_vfs_to_linker,
};
pub use overlay::{OverlayChange, OverlayStorage};
pub use scrubbing::{
    FileScrubPolicy as VfsFileScrubPolicy, ScrubbingStorage, SecretConfig as VfsSecretConfig,
};
pub use storage::{
    ArcStorage, DEFAULT_MAX_BYTES, DirEntry, ENTRY_OVERHEAD_BYTES, InMemorySnapshot,
    InMemoryStorage, MAX_ENTRIES, Metadata, SharedLimit, VfsStorage,
};
pub use wasi_impl::{VfsCtx, VfsState};

// Permission types. Vendored rather than re-exported from wasmtime-wasi, which
// collapsed them into a coarse `FsPerms` in wasmtime 48 — see `perms`.
pub use perms::{DirPerms, FilePerms};
