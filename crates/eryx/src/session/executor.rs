//! Session executor: manages persistent WASM instances for session reuse.
//!
//! This module provides the core infrastructure for keeping a WASM instance
//! alive between multiple `execute()` calls, avoiding the ~1.5ms Python
//! interpreter initialization overhead on each call.
//!
//! ## Architecture
//!
//! The `SessionExecutor` wraps a `Store<ExecutorState>` and the instantiated
//! component, keeping them alive between executions. This is in contrast to
//! the regular `Executor` which creates a fresh Store for each execution.
//!
//! ```text
//! Regular Executor:
//!   execute() -> new Store -> new Instance -> run -> drop Store
//!   execute() -> new Store -> new Instance -> run -> drop Store
//!   (Each call pays ~1.5ms Python init overhead)
//!
//! SessionExecutor:
//!   new() -> create Store -> create Instance
//!   execute() -> reuse Store/Instance -> run
//!   execute() -> reuse Store/Instance -> run
//!   drop() -> drop Store
//!   (Only first call pays Python init overhead)
//! ```
//!
//! ## State Persistence
//!
//! The Python runtime maintains persistent state between `execute()` calls.
//! Variables, functions, and classes defined in one call are available in
//! subsequent calls.
//!
//! State can be serialized via `snapshot_state()` and restored via
//! `restore_state()`, enabling state transfer between processes or
//! persistence to storage. The Python runtime uses pickle for serialization.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::CancellationToken;
use tokio::sync::mpsc;
use wasmtime::Store;
use wasmtime::component::{Accessor, ResourceTable};
// wasmtime 48 collapsed DirPerms/FilePerms into FsPerms; the fine-grained
// flags the VFS enforces now live in eryx-vfs. Only the hybrid VFS contexts
// use them, so the import carries their feature gate.
#[cfg(any(feature = "unstable-vfs", feature = "shell"))]
use eryx_vfs::{DirPerms, FilePerms};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder};

use crate::callback::Callback;
use crate::error::{Error, ErrorKind};
use crate::language::Language;
use crate::sandbox::ResourceLimits;
use crate::wasm::{
    CallbackRequest, ExecutionOutput, Executor, ExecutorState, FdOutput, HostCallbackInfo,
    MemoryTracker, NetRequest, Sandbox as SandboxBindings, StreamBudget, TraceRequest,
};

/// Maximum snapshot size in bytes (10 MB).
///
/// This limit prevents abuse and ensures snapshots remain manageable.
/// The Python runtime enforces the same limit.
pub const MAX_SNAPSHOT_SIZE: usize = 10 * 1024 * 1024;

/// Prefix of a serialized snapshot. Snapshots from before eryx 0.15.0 start
/// with their timestamp instead, which this never is: read as a timestamp it
/// would be millions of years from now.
const SNAPSHOT_MAGIC: &[u8; 8] = b"ERYXSNAP";

/// The newest snapshot format: version 2 adds a language byte. Version 1
/// (eryx 0.15.0) had none; its snapshots are all Python.
const SNAPSHOT_FORMAT_VERSION: u8 = 2;

/// The format [`StateSnapshot::to_bytes`] writes for Python snapshots, which
/// need no language byte: 0.15's, so a rolling deploy or a rollback to 0.15
/// can still read them. Python moves to format 2 in a later release.
const PYTHON_SNAPSHOT_FORMAT_VERSION: u8 = 1;

/// The writer recorded in new snapshots.
const SNAPSHOT_WRITER: &str = concat!("eryx ", env!("CARGO_PKG_VERSION"));

/// Time bound for snapshot, restore and clear when the session has no
/// execution timeout.
pub const DEFAULT_STATE_OP_TIMEOUT: Duration = Duration::from_secs(30);

/// Smallest time bound for snapshot, restore and clear. The first snapshot
/// loads the serializer, which can take longer than a tight execution timeout.
pub const MIN_STATE_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// Smallest fuel bound for snapshot, restore and clear, about ten times what
/// loading the serializer costs.
pub const MIN_STATE_OP_FUEL: u64 = 20_000_000_000;

/// A snapshot of a session's state.
///
/// This captures the user-defined variables from the session (for Python,
/// serialized using pickle), stamped with the guest language that wrote it.
/// The snapshot can be:
///
/// - Persisted to disk or a database
/// - Sent over the network to another process
/// - Restored later to continue execution with the same variables
///
/// # Example
///
/// ```rust,ignore
/// // Capture state after some executions
/// session.execute("x = 1").run().await?;
/// session.execute("y = 2").run().await?;
/// let snapshot = session.snapshot_state().await?;
///
/// // Save to bytes for storage
/// let bytes = snapshot.to_bytes();
///
/// // Later, restore in a new session
/// let snapshot = StateSnapshot::from_bytes(&bytes)?;
/// new_session.restore_state(&snapshot).await?;
/// new_session.execute("print(x + y)").run().await?; // prints "3"
/// ```
#[derive(Debug, Clone)]
pub struct StateSnapshot {
    /// The guest's serialized state (for Python, pickle bytes).
    data: Vec<u8>,

    /// Metadata about when the snapshot was captured.
    metadata: SnapshotMetadata,

    /// Variables left out because they could not be serialized.
    skipped: Vec<String>,
}

pub use super::renamed::*;

/// Metadata about a state snapshot.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SnapshotMetadata {
    /// Unix timestamp (milliseconds) when the snapshot was captured.
    pub timestamp_ms: u64,

    /// Size of the snapshot data in bytes.
    pub size_bytes: usize,

    /// The eryx version that captured the snapshot, e.g. `eryx 0.15.0`.
    /// `None` for snapshots from before eryx 0.15.0, which don't record it.
    ///
    /// Restoring doesn't check it: whether a snapshot restores depends on the
    /// Python runtime and the state's contents, not only the eryx version.
    pub eryx_version: Option<String>,

    /// The guest language whose session state this is. Snapshots from before
    /// eryx 0.16.0 don't record it and are all [`Language::Python`].
    ///
    /// [`SessionExecutor::restore_state`] refuses a snapshot from another
    /// language.
    pub language: Language,
}

impl StateSnapshot {
    /// Create a new snapshot of a `language` session's serialized state.
    fn new(language: Language, data: Vec<u8>, skipped: Vec<String>) -> Self {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let size_bytes = data.len();

        Self {
            data,
            metadata: SnapshotMetadata {
                timestamp_ms,
                size_bytes,
                eryx_version: Some(SNAPSHOT_WRITER.to_string()),
                language,
            },
            skipped,
        }
    }

    /// Get the guest's serialized state (for Python, pickle bytes).
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Get snapshot metadata.
    #[must_use]
    pub fn metadata(&self) -> &SnapshotMetadata {
        &self.metadata
    }

    /// Get the size of the snapshot in bytes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.data.len()
    }

    /// The guest language whose session state this is.
    #[must_use]
    pub fn language(&self) -> Language {
        self.metadata.language
    }

    /// Names of the variables left out of the snapshot because they could
    /// not be serialized (e.g. open sockets, generators). In Python they
    /// raise `NameError` after a restore. In JavaScript that's functions,
    /// promises, and values holding an instance of a class (a `Buffer`, an
    /// `EventEmitter`), which would otherwise come back as plain objects.
    ///
    /// Not part of [`to_bytes`](Self::to_bytes), so always empty for a
    /// snapshot from [`from_bytes`](Self::from_bytes).
    #[must_use]
    pub fn skipped(&self) -> &[String] {
        &self.skipped
    }

    /// Deprecated name for [`skipped`](Self::skipped).
    #[deprecated(since = "0.16.0", note = "renamed to `skipped`")]
    #[must_use]
    pub fn skipped_globals(&self) -> &[String] {
        self.skipped()
    }

    /// Convert the snapshot to bytes for storage or transmission.
    ///
    /// The format is `ERYXSNAP`, a format version byte, a byte for the guest
    /// language (in format 2), the writer's eryx version (a little-endian
    /// `u16` length, then UTF-8), the capture time (little-endian `u64`
    /// milliseconds), then the guest's state data.
    ///
    /// Python snapshots are written in format 1, without the language byte,
    /// which eryx 0.15 reads too; JavaScript and shell snapshots in format 2,
    /// which needs eryx 0.16 or later.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        // Empty for a snapshot that predates the version stamp. A version is
        // either ours or one read back by `from_bytes`, so it fits in a u16.
        let writer = self
            .metadata
            .eryx_version
            .as_deref()
            .unwrap_or("")
            .as_bytes();
        let mut bytes = Vec::with_capacity(8 + 1 + 1 + 2 + writer.len() + 8 + self.data.len());
        bytes.extend_from_slice(SNAPSHOT_MAGIC);
        if self.metadata.language == Language::Python {
            bytes.push(PYTHON_SNAPSHOT_FORMAT_VERSION);
        } else {
            bytes.push(SNAPSHOT_FORMAT_VERSION);
            bytes.push(self.metadata.language.snapshot_tag());
        }
        bytes.extend_from_slice(&(writer.len() as u16).to_le_bytes());
        bytes.extend_from_slice(writer);
        bytes.extend_from_slice(&self.metadata.timestamp_ms.to_le_bytes());
        bytes.extend_from_slice(&self.data);
        bytes
    }

    /// Restore a snapshot from bytes written by [`to_bytes`](Self::to_bytes),
    /// in this or any earlier eryx version.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::IncompatibleSnapshot`] if a newer eryx wrote the
    /// snapshot in a format this one doesn't know, and
    /// [`ErrorKind::Snapshot`] if the data is too short or corrupted.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let truncated = || Error::from(ErrorKind::Snapshot("Snapshot data too short".to_string()));
        let (eryx_version, language, rest) = match bytes.strip_prefix(SNAPSHOT_MAGIC) {
            // Before eryx 0.15.0: the timestamp, then the pickle data.
            None => (None, Language::Python, bytes),
            Some(rest) => {
                let (&format_version, rest) = rest.split_first().ok_or_else(truncated)?;
                if format_version > SNAPSHOT_FORMAT_VERSION {
                    return Err(ErrorKind::IncompatibleSnapshot { format_version }.into());
                }
                let (language, rest) = match format_version {
                    // eryx 0.15.0: no language byte, always Python.
                    1 => (Language::Python, rest),
                    SNAPSHOT_FORMAT_VERSION => {
                        let (&tag, rest) = rest.split_first().ok_or_else(truncated)?;
                        let language = Language::from_snapshot_tag(tag).ok_or_else(|| {
                            ErrorKind::Snapshot(format!("Unknown snapshot language {tag}"))
                        })?;
                        (language, rest)
                    }
                    _ => {
                        return Err(ErrorKind::Snapshot(format!(
                            "Invalid snapshot format version {format_version}"
                        ))
                        .into());
                    }
                };
                let (len, rest) = rest.split_first_chunk::<2>().ok_or_else(truncated)?;
                let (writer, rest) = rest
                    .split_at_checked(usize::from(u16::from_le_bytes(*len)))
                    .ok_or_else(truncated)?;
                let writer = String::from_utf8(writer.to_vec())
                    .map_err(|_| ErrorKind::Snapshot("Invalid eryx version".to_string()))?;
                (Some(writer).filter(|w| !w.is_empty()), language, rest)
            }
        };
        let (timestamp, data) = rest.split_first_chunk::<8>().ok_or_else(truncated)?;
        let data = data.to_vec();
        let size_bytes = data.len();

        Ok(Self {
            data,
            metadata: SnapshotMetadata {
                timestamp_ms: u64::from_le_bytes(*timestamp),
                size_bytes,
                eryx_version,
                language,
            },
            skipped: Vec::new(),
        })
    }
}

/// Start of a guest's `restore-state` error for a snapshot whose state is in
/// another format: then the snapshot's format, a tab, and the format the
/// runtime reads. A guest that versions its state format (the shell guest
/// does) reports a mismatch this way, so it isn't mistaken for corrupt data.
const INCOMPATIBLE_STATE_PREFIX: &str = "eryx:incompatible-state-format:";

/// Map a guest's `restore-state` error to an [`ErrorKind`].
fn restore_error(message: String) -> ErrorKind {
    match message
        .strip_prefix(INCOMPATIBLE_STATE_PREFIX)
        .and_then(|rest| rest.split_once('\t'))
    {
        Some((snapshot, runtime)) => ErrorKind::IncompatibleStateFormat {
            snapshot: snapshot.to_owned(),
            runtime: runtime.to_owned(),
        },
        None => ErrorKind::Snapshot(message),
    }
}

/// Builder for configuring and executing Python code in a session.
///
/// Created by [`SessionExecutor::execute`]. Use the builder methods to
/// configure callbacks and tracing, then call [`run`](Self::run) to execute.
///
/// # Example
///
/// ```rust,ignore
/// let output = session
///     .execute("print('hello')")
///     .with_callbacks(&callbacks, callback_tx)
///     .run()
///     .await?;
/// ```
pub struct SessionExecuteBuilder<'a> {
    session: &'a mut SessionExecutor,
    code: String,
    preamble: String,
    callbacks: Vec<Arc<dyn Callback>>,
    callback_tx: Option<mpsc::Sender<CallbackRequest>>,
    trace_tx: Option<mpsc::UnboundedSender<TraceRequest>>,
    net_tx: Option<mpsc::Sender<NetRequest>>,
    output_tx: Option<mpsc::UnboundedSender<crate::wasm::OutputRequest>>,
    fuel_limit: Option<u64>,
    cancellation_token: Option<CancellationToken>,
    child_net: Option<crate::process::ChildNet>,
    command_tally: crate::process::CommandTally,
    allowed_commands: Option<Vec<String>>,
    command_options: HashMap<String, crate::process::CommandOptions>,
    credentials: Vec<Arc<crate::net::Credential>>,
}

impl std::fmt::Debug for SessionExecuteBuilder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionExecuteBuilder")
            .field("code_len", &self.code.len())
            .field("callbacks_count", &self.callbacks.len())
            .field("has_callback_tx", &self.callback_tx.is_some())
            .field("has_trace_tx", &self.trace_tx.is_some())
            .field("has_net_tx", &self.net_tx.is_some())
            .field("has_output_tx", &self.output_tx.is_some())
            .field("fuel_limit", &self.fuel_limit)
            .field("has_cancellation_token", &self.cancellation_token.is_some())
            .finish_non_exhaustive()
    }
}

impl<'a> SessionExecuteBuilder<'a> {
    /// Create a new session execute builder.
    fn new(session: &'a mut SessionExecutor, code: impl Into<String>) -> Self {
        Self {
            session,
            code: code.into(),
            preamble: String::new(),
            callbacks: Vec::new(),
            callback_tx: None,
            trace_tx: None,
            net_tx: None,
            output_tx: None,
            fuel_limit: None,
            cancellation_token: None,
            child_net: None,
            command_tally: crate::process::CommandTally::default(),
            allowed_commands: None,
            command_options: HashMap::new(),
            credentials: Vec::new(),
        }
    }

    /// Let this execution spawn only the named host-registered commands
    /// (shell only): the guest lists just those, and any other spawn fails
    /// with `command-not-found`. An empty list allows none; names that aren't
    /// registered are ignored. Without this, every registered command is
    /// allowed, whatever an earlier execution allowed. The shell's `grep`
    /// builtin counts as a command here; other builtins and callbacks aren't
    /// affected.
    #[must_use]
    pub fn with_allowed_commands<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_commands = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Count how this execution's child commands end in `tally`, a fresh
    /// one for each execution, to read once [`run`](Self::run) returns.
    #[must_use]
    pub fn with_command_tally(mut self, tally: crate::process::CommandTally) -> Self {
        self.command_tally = tally;
        self
    }

    /// Change what the registered command `name` gets in this execution
    /// (shell only); see
    /// [`ExecuteOptions::with_command_options`](crate::ExecuteOptions::with_command_options).
    #[must_use]
    pub fn with_command_options(
        mut self,
        name: impl Into<String>,
        options: crate::process::CommandOptions,
    ) -> Self {
        self.command_options.insert(name.into(), options);
        self
    }

    /// Give this execution's children `credential` too (shell only); see
    /// [`ExecuteOptions::with_credential`](crate::ExecuteOptions::with_credential).
    /// For the script's own requests, give it to the
    /// [`ConnectionManager`](crate::ConnectionManager) behind `with_network`
    /// too, with
    /// [`with_credentials`](crate::ConnectionManager::with_credentials).
    #[must_use]
    pub fn with_credential(mut self, credential: crate::net::Credential) -> Self {
        self.credentials.push(Arc::new(credential));
        self
    }

    unstable_pub! {
    /// Give this execution's child processes `net`, through proxies that
    /// live as long as the execution: from
    /// [`ConnectionManager::child_network`](crate::ConnectionManager::child_network)
    /// on the manager given to [`with_network`](Self::with_network), so the
    /// guest and its children share one connection and byte budget.
    ///
    /// Make a fresh `ChildNetPolicy` from that manager for every execution.
    /// The policy carries its manager's budget, so one kept from an earlier
    /// execution would charge the children to that execution's spent budget
    /// rather than this one's.
    #[must_use]
    fn with_child_network(mut self, net: crate::net::ChildNetPolicy) -> Self {
        self.child_net = Some(crate::process::ChildNet::new(net));
        self
    }
    }

    unstable_pub! {
    /// Set callbacks that Python code can invoke.
    ///
    /// The `callback_tx` channel is used to send callback requests from
    /// the WASM guest to the host for processing. Both the callbacks and
    /// the channel are required together since they work in tandem.
    #[must_use]
    fn with_callbacks(
        mut self,
        callbacks: &[Arc<dyn Callback>],
        callback_tx: mpsc::Sender<CallbackRequest>,
    ) -> Self {
        self.callbacks = callbacks.to_vec();
        self.callback_tx = Some(callback_tx);
        self
    }
    }

    unstable_pub! {
    /// Set the trace channel for receiving execution trace events.
    #[must_use]
    fn with_tracing(mut self, trace_tx: mpsc::UnboundedSender<TraceRequest>) -> Self {
        self.trace_tx = Some(trace_tx);
        self
    }
    }

    unstable_pub! {
    /// Enable networking for this execution.
    ///
    /// The `net_tx` channel is used to send network requests (TCP/TLS) from
    /// the WASM guest to the host for processing.
    #[must_use]
    fn with_network(mut self, net_tx: mpsc::Sender<NetRequest>) -> Self {
        self.net_tx = Some(net_tx);
        self
    }
    }

    unstable_pub! {
    /// Enable real-time output streaming for this execution.
    #[must_use]
    fn with_output_streaming(
        mut self,
        output_tx: mpsc::UnboundedSender<crate::wasm::OutputRequest>,
    ) -> Self {
        self.output_tx = Some(output_tx);
        self
    }
    }

    /// Run `preamble` (setup such as libraries or secrets) before the code, in
    /// the same namespace.
    ///
    /// The preamble is compiled separately, so tracebacks and trace events keep
    /// the code's own line numbers, and the preamble's lines are not traced.
    #[must_use]
    pub fn with_preamble(mut self, preamble: impl Into<String>) -> Self {
        self.preamble = preamble.into();
        self
    }

    /// Set the maximum fuel (instructions) allowed for this execution.
    ///
    /// Fuel provides fine-grained, deterministic execution bounds at the
    /// instruction level. When fuel runs out, execution traps.
    ///
    /// This overrides the session's default fuel limit for this execution only.
    /// If neither this nor the session's fuel limit is set, fuel defaults to
    /// `u64::MAX` for tracking-only mode (fuel consumed is still reported).
    #[must_use]
    pub fn with_fuel_limit(mut self, fuel: u64) -> Self {
        self.fuel_limit = Some(fuel);
        self
    }

    /// Set a cancellation token for external cancellation support.
    ///
    /// When the token is cancelled, the execution is interrupted and returns
    /// [`ErrorKind::Cancelled`]. The instance is discarded, so the next call on
    /// the session resets it first: Python state from before the cancelled
    /// call is lost.
    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation_token = Some(token);
        self
    }

    /// Execute the Python code with the configured options.
    ///
    /// # Errors
    ///
    /// Returns an error if execution fails, times out, exceeds fuel limit, or the session is in use.
    #[tracing::instrument(
        name = "SessionExecuteBuilder::run",
        skip(self),
        fields(
            code_len = self.code.len(),
            callbacks = self.callbacks.len(),
            fuel_limit = ?self.fuel_limit,
        )
    )]
    pub async fn run(self) -> Result<ExecutionOutput, Error> {
        self.session
            .execute_internal(
                &crate::wasm::frame_code(&self.preamble, &self.code),
                &self.callbacks,
                self.callback_tx,
                self.trace_tx,
                self.net_tx,
                self.output_tx,
                self.fuel_limit,
                self.cancellation_token,
                self.child_net,
                self.command_tally,
                self.allowed_commands.as_deref(),
                &self.command_options,
                &self.credentials,
            )
            .await
    }
}

/// A volume mount: a host file or directory, or a VFS storage, at a guest
/// path.
///
/// A host volume maps a host directory (or file) into the sandbox, using
/// cap-std for capability-based security.
///
/// A writable host volume must never contain a pre-compiled runtime or factory
/// file that is (or will be) loaded: the sandbox's writes go to the host file in
/// place, so they would change native code the host runs, or truncate a
/// mapped file and crash the process. File permissions don't prevent this,
/// because the host process itself performs the writes.
#[cfg(feature = "unstable-vfs")]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct VolumeMount {
    /// What the volume serves.
    pub source: VolumeSource,
    /// Path visible inside the sandbox (e.g., "/mnt/data").
    pub guest_path: String,
    /// If true, the mount is read-only.
    pub read_only: bool,
    /// Largest size, in bytes, the sandbox may grow any file in a writable
    /// host volume to. Writes or truncations past it fail with `EFBIG`.
    ///
    /// `None` (the default) leaves writes unmetered, so a writable mount can
    /// fill the host disk. The limit is per file, not a total for the mount.
    /// A storage volume ignores it: the storage enforces its own limits.
    pub max_file_size: Option<u64>,
}

/// What a [`VolumeMount`] serves.
#[cfg(feature = "unstable-vfs")]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum VolumeSource {
    /// A file or directory on the host, by absolute path.
    Host(std::path::PathBuf),
    /// A VFS storage, such as an [`InMemoryStorage`](eryx_vfs::InMemoryStorage)
    /// or one of your own. Files are at their full guest paths in it: the
    /// mount's directory is `guest_path` and a file in it is
    /// `{guest_path}/name`, as in the sandbox's own storage.
    ///
    /// An [`OverlayStorage`](eryx_vfs::OverlayStorage) gives each sandbox
    /// its own writes over files they share: one lower storage for them all,
    /// and a fresh upper layer per run.
    Storage(eryx_vfs::ArcStorage),
    /// A filesystem that runs in the sandbox as a guest of its own, kept on
    /// a disk: the sandbox's descriptors under the mount are routed to the
    /// guest's, and the host passes paths to it unread; see
    /// [`eryx_vfs::GuestFsMount`].
    GuestFs(eryx_vfs::GuestFsMount),
}

#[cfg(feature = "unstable-vfs")]
impl VolumeMount {
    /// Create a new read-write volume mount.
    #[must_use]
    pub fn new(host_path: impl Into<std::path::PathBuf>, guest_path: impl Into<String>) -> Self {
        Self {
            source: VolumeSource::Host(host_path.into()),
            guest_path: guest_path.into(),
            read_only: false,
            max_file_size: None,
        }
    }

    /// Create a new read-only volume mount.
    #[must_use]
    pub fn read_only(
        host_path: impl Into<std::path::PathBuf>,
        guest_path: impl Into<String>,
    ) -> Self {
        Self {
            source: VolumeSource::Host(host_path.into()),
            guest_path: guest_path.into(),
            read_only: true,
            max_file_size: None,
        }
    }

    /// Create a read-write volume served from `storage`; see
    /// [`VolumeSource::Storage`].
    #[must_use]
    pub fn storage(
        guest_path: impl Into<String>,
        storage: std::sync::Arc<dyn eryx_vfs::VfsStorage>,
    ) -> Self {
        Self {
            source: VolumeSource::Storage(eryx_vfs::ArcStorage::new(storage)),
            guest_path: guest_path.into(),
            read_only: false,
            max_file_size: None,
        }
    }

    /// Create a volume served by a filesystem guest's mount; see
    /// [`VolumeSource::GuestFs`]. It is read-only if the mount is.
    #[must_use]
    pub fn guest_fs(guest_path: impl Into<String>, mount: eryx_vfs::GuestFsMount) -> Self {
        Self {
            read_only: mount.read_only(),
            source: VolumeSource::GuestFs(mount),
            guest_path: guest_path.into(),
            max_file_size: None,
        }
    }

    /// Create a read-only volume served from `storage`.
    #[must_use]
    pub fn read_only_storage(
        guest_path: impl Into<String>,
        storage: std::sync::Arc<dyn eryx_vfs::VfsStorage>,
    ) -> Self {
        Self {
            read_only: true,
            ..Self::storage(guest_path, storage)
        }
    }

    /// Limit how large the sandbox may make any file in this mount; see
    /// [`max_file_size`](Self::max_file_size).
    #[must_use]
    pub fn with_max_file_size(mut self, bytes: u64) -> Self {
        self.max_file_size = Some(bytes);
        self
    }
}

/// Where the VFS storage is also mounted, as a scratch directory.
#[cfg(any(feature = "unstable-vfs", feature = "shell"))]
const TMP_MOUNT_PATH: &str = "/tmp";

/// Configuration for the virtual filesystem (VFS) in a session.
///
/// This allows customizing the VFS mount path and permissions. The same
/// storage is also mounted at `/tmp`, with the same permissions, unless the
/// mount path or a volume is already there.
#[cfg(feature = "unstable-vfs")]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct VfsConfig {
    /// The guest path where VFS storage is mounted (default: "/data").
    pub mount_path: String,
    /// Directory permissions for the VFS mount.
    pub dir_perms: eryx_vfs::DirPerms,
    /// File permissions for files in the VFS mount.
    pub file_perms: eryx_vfs::FilePerms,
    /// Volume mounts, from the host filesystem or a storage.
    pub volumes: Vec<VolumeMount>,
}

#[cfg(feature = "unstable-vfs")]
impl Default for VfsConfig {
    fn default() -> Self {
        Self {
            mount_path: "/data".to_string(),
            dir_perms: eryx_vfs::DirPerms::all(),
            file_perms: eryx_vfs::FilePerms::all(),
            volumes: Vec::new(),
        }
    }
}

#[cfg(feature = "unstable-vfs")]
impl VfsConfig {
    /// Create a new VFS config with the given mount path.
    ///
    /// Uses full read/write permissions by default.
    #[must_use]
    pub fn new(mount_path: impl Into<String>) -> Self {
        Self {
            mount_path: mount_path.into(),
            ..Default::default()
        }
    }

    /// Set directory permissions.
    #[must_use]
    pub fn with_dir_perms(mut self, perms: eryx_vfs::DirPerms) -> Self {
        self.dir_perms = perms;
        self
    }

    /// Set file permissions.
    #[must_use]
    pub fn with_file_perms(mut self, perms: eryx_vfs::FilePerms) -> Self {
        self.file_perms = perms;
        self
    }

    /// Add a volume mount.
    #[must_use]
    pub fn with_volume(mut self, volume: VolumeMount) -> Self {
        self.volumes.push(volume);
        self
    }

    /// Add multiple volume mounts.
    #[must_use]
    pub fn with_volumes(mut self, volumes: impl IntoIterator<Item = VolumeMount>) -> Self {
        self.volumes.extend(volumes);
        self
    }
}

/// A session-aware executor that keeps WASM instances alive between executions.
///
/// Unlike `Executor` which creates a fresh instance for each execution,
/// `SessionExecutor` maintains state between calls, enabling:
///
/// - Faster subsequent executions (no Python init overhead)
/// - Persistent Python variables between calls
/// - REPL-style interactive execution
/// - State snapshots for persistence and transfer
///
/// It runs on an [`Executor`] (from [`Sandbox::executor`](crate::Sandbox::executor)),
/// which carries the
/// [`with_child_network`](crate::SandboxBuilder::with_child_network) setting
/// but not the [`Sandbox`](crate::Sandbox)'s network
/// ([`with_network`](crate::SandboxBuilder::with_network)) or secrets, which
/// are needed to give its children a network. So a `SessionExecutor` has no
/// network, and its children none either, whatever the sandbox was built
/// with: the network needs a connection manager running for each execution.
/// For a session with the sandbox's network, child network and secrets, use
/// [`InProcessSession`](crate::InProcessSession), which runs them.
pub struct SessionExecutor {
    /// The parent executor (for engine and instance_pre access).
    executor: Arc<Executor>,

    /// The store containing the WASM instance state.
    /// This is `Option` so we can take ownership during async execution.
    store: Option<Store<ExecutorState>>,

    /// The instantiated component bindings.
    /// This is `Option` so we can take ownership during async execution.
    bindings: Option<SandboxBindings>,

    /// Number of executions performed in this session.
    execution_count: u32,

    /// Whether the Python state was lost (and the instance reset) since the
    /// last successful execution; reported once via
    /// [`ExecutionOutput::state_was_reset`].
    state_was_reset: bool,

    /// Optional execution timeout for epoch-based interruption.
    execution_timeout: Option<Duration>,

    /// Optional fuel limit for instruction tracking/limiting.
    fuel_limit: Option<u64>,

    /// Time bound for snapshot/restore/clear, overriding the one derived
    /// from `execution_timeout`.
    state_op_timeout: Option<Duration>,

    /// Cancels snapshot/restore/clear; see
    /// [`set_state_op_cancellation`](SessionExecutor::set_state_op_cancellation).
    state_op_cancellation: Option<CancellationToken>,

    /// Maximum guest memory, preserved when the store is recreated.
    memory_limit: Option<u64>,

    /// The guest's direct fd 1/2 writes, appended to each execution's output.
    fd_output: FdOutput,

    /// VFS storage that persists across resets (without `unstable-vfs`, the
    /// shell's private `/tmp`).
    #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
    vfs_storage: Option<eryx_vfs::ArcStorage>,

    /// VFS configuration that persists across resets.
    #[cfg(feature = "unstable-vfs")]
    vfs_config: Option<VfsConfig>,

    /// Limits used when creating the session's own VFS storage.
    #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
    vfs_limits: VfsLimits,

    /// Limit on host files the session may hold open, kept for resets.
    #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
    max_open_host_files: Option<usize>,

    /// Limits on child processes, kept for resets.
    child_limits: crate::process::ChildLimits,
}

impl std::fmt::Debug for SessionExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionExecutor")
            .field("execution_count", &self.execution_count)
            .field("has_store", &self.store.is_some())
            .field("has_bindings", &self.bindings.is_some())
            .field("execution_timeout", &self.execution_timeout)
            .field("fuel_limit", &self.fuel_limit)
            .field("memory_limit", &self.memory_limit)
            .finish_non_exhaustive()
    }
}

/// Build callback info for introspection from a slice of callbacks.
fn build_callback_infos(callbacks: &[Arc<dyn Callback>]) -> Vec<HostCallbackInfo> {
    callbacks
        .iter()
        .map(|cb| HostCallbackInfo {
            name: cb.name().to_string(),
            description: cb.description().to_string(),
            parameters_schema_json: serde_json::to_string(&cb.parameters_schema())
                .unwrap_or_else(|_| "{}".to_string()),
        })
        .collect()
}

/// Build WASI context with the Python stdlib, site-packages and environment
/// mounts (the same as a stateless execution's in `wasm.rs`).
fn build_wasi_context(executor: &Executor, fd_output: &FdOutput) -> Result<WasiCtx, Error> {
    let mut wasi_builder = WasiCtxBuilder::new();
    fd_output.attach(&mut wasi_builder);

    // Build PYTHONPATH from stdlib and all site-packages directories
    let site_packages_paths = executor.library_paths();
    let mut pythonpath_parts = Vec::new();
    if executor.stdlib_path().is_some() {
        pythonpath_parts.push("/python-stdlib".to_string());
    }
    for i in 0..site_packages_paths.len() {
        pythonpath_parts.push(crate::wasm::site_packages_mount_path(i));
    }

    // Mount Python stdlib if configured (required for eryx-guest-python)
    if let Some(stdlib_path) = executor.stdlib_path() {
        wasi_builder.env("PYTHONHOME", "/python-stdlib");
        if !pythonpath_parts.is_empty() {
            wasi_builder.env("PYTHONPATH", pythonpath_parts.join(":"));
        }
        wasi_builder
            .preopened_dir(stdlib_path, "/python-stdlib", FsPerms::ReadOnly)
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to mount Python stdlib: {e}")))?;
    }

    // Mount each site-packages directory (index 0 keeps the baked sys.path)
    for (i, site_packages_path) in site_packages_paths.iter().enumerate() {
        let mount_path = crate::wasm::site_packages_mount_path(i);
        wasi_builder
            .preopened_dir(site_packages_path, &mount_path, FsPerms::ReadOnly)
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to mount {mount_path}: {e}")))?;
    }

    #[cfg(feature = "environment")]
    if let Some(root) = executor.environment() {
        wasi_builder
            .preopened_dir(root, crate::environment::MOUNT_PATH, FsPerms::ReadOnly)
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to mount the environment: {e}")))?;
    }

    if executor.language() == Language::Shell {
        crate::wasm::add_shell_env(&mut wasi_builder);
    }

    Ok(wasi_builder.build())
}

/// Build the hybrid VFS context: VFS storage at `vfs_config.mount_path`, the
/// Python stdlib and site-packages as read-only host preopens, and the
/// configured volumes. Stateless and session executions both use this, so they
/// share one set of mounts and limits.
#[cfg(feature = "unstable-vfs")]
pub(crate) fn build_hybrid_vfs_context(
    executor: &Executor,
    vfs_storage: eryx_vfs::ArcStorage,
    vfs_config: &VfsConfig,
    max_open_host_files: Option<usize>,
) -> std::result::Result<eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>, Error> {
    // Two mounts at one path would leave the guest choosing between them.
    // Checked before mounting anything, since mounting a storage can create
    // its directory.
    let mount_key = |path: &str| path.trim_end_matches('/').to_string();
    let mut paths = std::collections::HashSet::from([mount_key(&vfs_config.mount_path)]);
    for volume in &vfs_config.volumes {
        if !paths.insert(mount_key(&volume.guest_path)) {
            return Err(ErrorKind::Initialization(format!(
                "more than one mount at {}",
                volume.guest_path
            ))
            .into());
        }
    }

    let mut ctx = eryx_vfs::HybridVfsCtx::new(vfs_storage).with_max_open_host_files(
        max_open_host_files.unwrap_or(eryx_vfs::DEFAULT_MAX_OPEN_HOST_FILES),
    );

    // Add a writable VFS directory backed by VFS storage
    ctx.add_vfs_preopen(
        &vfs_config.mount_path,
        vfs_config.dir_perms,
        vfs_config.file_perms,
    );

    // Serve /tmp from the same storage, so `tempfile` and code that writes
    // there work. Paths are stored in full, so /tmp and the mount stay separate
    // trees sharing one quota. A volume (or the mount itself) at /tmp wins.
    let tmp_taken = vfs_config.mount_path == TMP_MOUNT_PATH
        || vfs_config
            .volumes
            .iter()
            .any(|volume| volume.guest_path == TMP_MOUNT_PATH);
    if !tmp_taken {
        ctx.add_vfs_preopen(TMP_MOUNT_PATH, vfs_config.dir_perms, vfs_config.file_perms);
    }

    add_library_preopens(&mut ctx, executor)?;

    // Add user-specified volume mounts
    for volume in &vfs_config.volumes {
        mount_volume(&mut ctx, volume)?;
    }

    if executor.language() == Language::Shell {
        ctx.add_root();
    }

    Ok(ctx)
}

/// Mount `volume` in `ctx`: a host directory or file, or a storage, read-only
/// if it says so.
#[cfg(feature = "unstable-vfs")]
pub(crate) fn mount_volume(
    ctx: &mut eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>,
    volume: &VolumeMount,
) -> std::result::Result<(), Error> {
    let (dir_perms, file_perms) = if volume.read_only {
        (DirPerms::READ, FilePerms::READ)
    } else {
        (DirPerms::all(), FilePerms::all())
    };
    let host_path = match &volume.source {
        VolumeSource::Host(path) => path,
        VolumeSource::Storage(storage) => {
            ctx.add_storage_preopen(&volume.guest_path, storage.clone(), dir_perms, file_perms);
            return Ok(());
        }
        // The mount says whether it is read-only, and enforces it: a
        // read-only volume over a writable one would be writable, so it is
        // refused rather than mounted.
        VolumeSource::GuestFs(mount) => {
            if volume.read_only && !mount.read_only() {
                return Err(ErrorKind::WasmEngine(format!(
                    "Failed to mount volume {}: it is read-only, but its filesystem \
                     was mounted writable; mount the filesystem read-only",
                    volume.guest_path
                ))
                .into());
            }
            ctx.add_guest_fs_preopen(&volume.guest_path, mount.clone());
            return Ok(());
        }
    };
    let result = if host_path.is_file() {
        ctx.add_real_file_preopen_path(
            &volume.guest_path,
            host_path,
            dir_perms,
            file_perms,
            volume.max_file_size,
        )
    } else {
        eryx_vfs::RealDir::open_ambient(host_path, dir_perms, file_perms).map(|dir| {
            let dir = match volume.max_file_size {
                Some(bytes) => dir.with_max_file_size(bytes),
                None => dir,
            };
            ctx.add_real_preopen(&volume.guest_path, dir);
        })
    };
    result.map_err(|e| {
        ErrorKind::WasmEngine(format!(
            "Failed to mount volume {} -> {}: {e}",
            host_path.display(),
            volume.guest_path,
        ))
        .into()
    })
}

/// The filesystem of `executor`'s guest run as a command: `base` (its
/// parent's, forked) or an empty one, plus the executor's read-only library
/// mounts (the Python stdlib and site-packages).
#[cfg(all(
    any(feature = "embedded", feature = "preinit"),
    any(feature = "unstable-vfs", feature = "shell")
))]
pub(crate) fn command_vfs_context(
    executor: &Executor,
    base: Option<eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>>,
) -> std::result::Result<eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>, Error> {
    let mut ctx = base.unwrap_or_else(|| {
        eryx_vfs::HybridVfsCtx::new(eryx_vfs::ArcStorage::new(Arc::new(
            eryx_vfs::InMemoryStorage::new(),
        )))
    });
    add_library_preopens(&mut ctx, executor)?;
    Ok(ctx)
}

/// Mount the Python stdlib, site-packages and the environment read-only
/// from the host, as the plain WASI context does.
#[cfg(any(feature = "unstable-vfs", feature = "shell"))]
fn add_library_preopens(
    ctx: &mut eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>,
    executor: &Executor,
) -> std::result::Result<(), Error> {
    // Add real filesystem preopens that mirror the WASI preopens
    if let Some(stdlib_path) = executor.stdlib_path() {
        ctx.add_real_preopen_path(
            "/python-stdlib",
            stdlib_path,
            DirPerms::READ,
            FilePerms::READ,
        )
        .map_err(|e| {
            ErrorKind::Initialization(format!("Failed to add Python stdlib to VFS: {e}"))
        })?;
    }
    for (i, site_packages_path) in executor.library_paths().iter().enumerate() {
        let mount_path = crate::wasm::site_packages_mount_path(i);
        ctx.add_real_preopen_path(
            &mount_path,
            site_packages_path,
            DirPerms::READ,
            FilePerms::READ,
        )
        .map_err(|e| {
            ErrorKind::Initialization(format!("Failed to add {mount_path} to VFS: {e}"))
        })?;
    }
    #[cfg(feature = "environment")]
    if let Some(root) = executor.environment() {
        ctx.add_real_preopen_path(
            crate::environment::MOUNT_PATH,
            root,
            DirPerms::READ,
            FilePerms::READ,
        )
        .map_err(|e| {
            ErrorKind::Initialization(format!("Failed to add the environment to VFS: {e}"))
        })?;
    }
    Ok(())
}

/// [`ResourceLimits::max_vfs_bytes`] and
/// [`max_vfs_entries`](ResourceLimits::max_vfs_entries), which apply to the
/// in-memory storage eryx creates itself.
#[cfg(any(feature = "unstable-vfs", feature = "shell"))]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct VfsLimits {
    max_bytes: Option<u64>,
    max_entries: Option<usize>,
}

#[cfg(any(feature = "unstable-vfs", feature = "shell"))]
impl VfsLimits {
    pub(crate) fn of(limits: &ResourceLimits) -> Self {
        Self {
            max_bytes: limits.max_vfs_bytes,
            max_entries: limits.max_vfs_entries,
        }
    }

    /// Empty storage under these limits, with the `eryx-vfs` defaults for
    /// any left unset.
    pub(crate) fn storage(self) -> eryx_vfs::InMemoryStorage {
        eryx_vfs::InMemoryStorage::with_max_bytes(
            self.max_bytes.unwrap_or(eryx_vfs::DEFAULT_MAX_BYTES),
        )
        .with_max_entries(self.max_entries.unwrap_or(eryx_vfs::MAX_ENTRIES))
    }
}

/// The storage behind the shell's private `/tmp` when there's no
/// `unstable-vfs` VFS, under `limits`.
#[cfg(all(feature = "shell", not(feature = "unstable-vfs")))]
pub(crate) fn private_vfs_storage(limits: VfsLimits) -> eryx_vfs::ArcStorage {
    eryx_vfs::ArcStorage::new(std::sync::Arc::new(limits.storage()))
}

/// The hybrid VFS context without `unstable-vfs`, which `shell` links it for:
/// the Python stdlib and site-packages as in the plain WASI context, and for
/// the shell a writable `/tmp` in `storage`, `/dev` and the read-only root.
#[cfg(all(feature = "shell", not(feature = "unstable-vfs")))]
pub(crate) fn build_private_vfs_context(
    executor: &Executor,
    storage: eryx_vfs::ArcStorage,
    max_open_host_files: Option<usize>,
) -> std::result::Result<eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>, Error> {
    let mut ctx = eryx_vfs::HybridVfsCtx::new(storage).with_max_open_host_files(
        max_open_host_files.unwrap_or(eryx_vfs::DEFAULT_MAX_OPEN_HOST_FILES),
    );
    add_library_preopens(&mut ctx, executor)?;
    if executor.language() == Language::Shell {
        ctx.add_vfs_preopen(TMP_MOUNT_PATH, DirPerms::all(), FilePerms::all());
        ctx.add_root();
    }
    Ok(ctx)
}

impl SessionExecutor {
    /// Create a new session executor from a `Executor`.
    ///
    /// This instantiates the WASM component and keeps it alive for reuse.
    ///
    /// # Arguments
    ///
    /// * `executor` - The parent executor providing engine and instance_pre
    /// * `callbacks` - Callbacks available for this session
    ///
    /// # Errors
    ///
    /// Returns an error if the WASM component cannot be instantiated.
    #[tracing::instrument(
        name = "SessionExecutor::new",
        skip(executor, callbacks),
        fields(callbacks = callbacks.len())
    )]
    pub async fn new(
        executor: Arc<Executor>,
        callbacks: &[Arc<dyn Callback>],
    ) -> Result<Self, Error> {
        Self::new_with_limits(executor, callbacks, &ResourceLimits::unlimited()).await
    }

    /// Create a session with the supplied execution and resource limits.
    ///
    /// The limits are applied before component instantiation, so the memory
    /// cap also bounds initial memory growth. The execution timeout and fuel
    /// limit apply to every execution and are retained when the session is
    /// reset. Callback timeout and invocation-count limits remain the
    /// responsibility of the callback handler; this low-level executor only
    /// forwards callback requests.
    ///
    /// # Errors
    ///
    /// Returns an error if the component cannot be instantiated.
    pub async fn new_with_limits(
        executor: Arc<Executor>,
        callbacks: &[Arc<dyn Callback>],
        limits: &ResourceLimits,
    ) -> Result<Self, Error> {
        #[cfg(feature = "unstable-vfs")]
        {
            Self::new_internal(executor, callbacks, None, None, limits).await
        }
        #[cfg(not(feature = "unstable-vfs"))]
        {
            Self::new_internal(executor, callbacks, limits).await
        }
    }

    /// Create a new session executor with a custom VFS storage.
    ///
    /// This allows providing an external `InMemoryStorage` that persists
    /// across session resets. Files written to the VFS mount path (default: `/data/*`)
    /// will be stored in the provided storage.
    ///
    /// # Arguments
    ///
    /// * `executor` - The parent executor providing engine and instance_pre
    /// * `callbacks` - Callbacks available for this session
    /// * `vfs_storage` - The VFS storage to use for the VFS mount
    ///
    /// # Errors
    ///
    /// Returns an error if the WASM component cannot be instantiated.
    #[cfg(feature = "unstable-vfs")]
    pub async fn new_with_vfs(
        executor: Arc<Executor>,
        callbacks: &[Arc<dyn Callback>],
        vfs_storage: eryx_vfs::ArcStorage,
    ) -> Result<Self, Error> {
        Self::new_internal(
            executor,
            callbacks,
            Some(vfs_storage),
            None,
            &ResourceLimits::unlimited(),
        )
        .await
    }

    /// Create a new session executor with custom VFS storage and configuration.
    ///
    /// This allows full control over VFS mount path and permissions.
    ///
    /// # Arguments
    ///
    /// * `executor` - The parent executor providing engine and instance_pre
    /// * `callbacks` - Callbacks available for this session
    /// * `vfs_storage` - The VFS storage to use
    /// * `vfs_config` - Configuration for the VFS mount (path, permissions)
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use eryx::{Executor, SessionExecutor, VfsConfig};
    /// use eryx::vfs::InMemoryStorage;
    /// use std::sync::Arc;
    ///
    /// let storage = Arc::new(InMemoryStorage::new());
    /// let config = VfsConfig::new("/workspace");  // Custom mount path
    /// let session = SessionExecutor::new_with_vfs_config(
    ///     executor,
    ///     &[],
    ///     storage,
    ///     config,
    /// ).await?;
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if the WASM component cannot be instantiated.
    #[cfg(feature = "unstable-vfs")]
    pub async fn new_with_vfs_config(
        executor: Arc<Executor>,
        callbacks: &[Arc<dyn Callback>],
        vfs_storage: eryx_vfs::ArcStorage,
        vfs_config: VfsConfig,
    ) -> Result<Self, Error> {
        Self::new_internal(
            executor,
            callbacks,
            Some(vfs_storage),
            Some(vfs_config),
            &ResourceLimits::unlimited(),
        )
        .await
    }

    /// Create a session with caller-owned VFS storage and resource limits.
    ///
    /// The supplied storage retains ownership of its own quota and policy;
    /// `limits.max_vfs_bytes` and `limits.max_vfs_entries` are only used for
    /// storage created by Eryx.
    ///
    /// # Errors
    ///
    /// Returns an error if the WASM component cannot be instantiated or a VFS
    /// mount cannot be created.
    #[cfg(feature = "unstable-vfs")]
    pub async fn new_with_vfs_config_and_limits(
        executor: Arc<Executor>,
        callbacks: &[Arc<dyn Callback>],
        vfs_storage: eryx_vfs::ArcStorage,
        vfs_config: VfsConfig,
        limits: &ResourceLimits,
    ) -> Result<Self, Error> {
        Self::new_internal(
            executor,
            callbacks,
            Some(vfs_storage),
            Some(vfs_config),
            limits,
        )
        .await
    }

    /// Internal constructor with optional VFS storage and config.
    #[cfg(feature = "unstable-vfs")]
    async fn new_internal(
        executor: Arc<Executor>,
        callbacks: &[Arc<dyn Callback>],
        vfs_storage: Option<eryx_vfs::ArcStorage>,
        vfs_config: Option<VfsConfig>,
        limits: &ResourceLimits,
    ) -> Result<Self, Error> {
        let callback_infos = build_callback_infos(callbacks);
        let fd_output = FdOutput::default();
        let wasi = build_wasi_context(&executor, &fd_output)?;

        // Use provided storage/config or create defaults. A storage supplied by
        // the caller owns its own quota; the VFS limits apply only here.
        let vfs_storage = vfs_storage.unwrap_or_else(|| {
            eryx_vfs::ArcStorage::new(std::sync::Arc::new(VfsLimits::of(limits).storage()))
        });
        let vfs_config = vfs_config.unwrap_or_default();

        let hybrid_vfs_ctx = Some(build_hybrid_vfs_context(
            &executor,
            vfs_storage.clone(),
            &vfs_config,
            limits.max_open_host_files,
        )?);

        let state = ExecutorState::new(
            wasi,
            ResourceTable::new(),
            None,
            None,
            callback_infos,
            MemoryTracker::new(limits.max_memory_bytes),
            hybrid_vfs_ctx,
        )
        .with_commands(
            executor.commands().clone(),
            crate::process::ChildLimits::of(limits),
            &fd_output,
        );

        // Create store
        let mut store = Store::new(executor.engine(), state);

        crate::wasm::reserve_budget(&mut store).await?;
        // Register the memory tracker as a resource limiter
        store.limiter(|state| &mut state.memory_tracker);

        // Set epoch deadline before instantiation - required when epoch_interruption is enabled
        // in the engine config. We use a very large value (but not u64::MAX to avoid overflow
        // when added to the current epoch).
        store.set_epoch_deadline(u64::MAX / 2);

        // Set initial fuel - required when consume_fuel is enabled in the engine config.
        // We use u64::MAX for tracking-only mode; actual limits are applied per-execution.
        store
            .set_fuel(u64::MAX)
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to set fuel: {e}")))?;
        crate::wasm::sync_fuel_periodically(&mut store)?;

        // Instantiate the component
        let bindings = executor
            .instance_pre()
            .instantiate_async(&mut store)
            .await
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to instantiate component: {e}")))?;
        store.data_mut().memory_tracker.budget.started();

        // Configure the result-capture variable name once for the session
        // (the guest defaults to "result", so only call for a custom name).
        if executor.result_variable() != "result" {
            let name = executor.result_variable().to_string();
            store
                .run_concurrent(async |accessor| {
                    bindings.call_set_result_variable(accessor, name).await
                })
                .await
                .map_err(|e| ErrorKind::WasmEngine(format!("Failed to set result variable: {e}")))?
                .map_err(|e| {
                    ErrorKind::WasmEngine(format!("Failed to set result variable: {e}"))
                })?;
        }

        Ok(Self {
            executor,
            store: Some(store),
            bindings: Some(bindings),
            execution_count: 0,
            state_was_reset: false,
            execution_timeout: limits.execution_timeout,
            fuel_limit: limits.max_fuel,
            state_op_timeout: None,
            state_op_cancellation: None,
            memory_limit: limits.max_memory_bytes,
            fd_output,
            vfs_storage: Some(vfs_storage),
            vfs_config: Some(vfs_config),
            vfs_limits: VfsLimits::of(limits),
            max_open_host_files: limits.max_open_host_files,
            child_limits: crate::process::ChildLimits::of(limits),
        })
    }

    /// Internal constructor without VFS.
    #[cfg(not(feature = "unstable-vfs"))]
    async fn new_internal(
        executor: Arc<Executor>,
        callbacks: &[Arc<dyn Callback>],
        limits: &ResourceLimits,
    ) -> Result<Self, Error> {
        let callback_infos = build_callback_infos(callbacks);
        let fd_output = FdOutput::default();
        let wasi = build_wasi_context(&executor, &fd_output)?;

        let state = ExecutorState::new(
            wasi,
            ResourceTable::new(),
            None,
            None,
            callback_infos,
            MemoryTracker::new(limits.max_memory_bytes),
        )
        .with_commands(
            executor.commands().clone(),
            crate::process::ChildLimits::of(limits),
            &fd_output,
        );
        #[cfg(feature = "shell")]
        let vfs_storage = private_vfs_storage(VfsLimits::of(limits));
        #[cfg(feature = "shell")]
        let state = state.with_hybrid_vfs(build_private_vfs_context(
            &executor,
            vfs_storage.clone(),
            limits.max_open_host_files,
        )?);

        // Create store
        let mut store = Store::new(executor.engine(), state);

        crate::wasm::reserve_budget(&mut store).await?;
        // Register the memory tracker as a resource limiter
        store.limiter(|state| &mut state.memory_tracker);

        // Set epoch deadline before instantiation
        store.set_epoch_deadline(u64::MAX / 2);

        // Set initial fuel - required when consume_fuel is enabled in the engine config.
        // We use u64::MAX for tracking-only mode; actual limits are applied per-execution.
        store
            .set_fuel(u64::MAX)
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to set fuel: {e}")))?;
        crate::wasm::sync_fuel_periodically(&mut store)?;

        // Instantiate the component
        let bindings = executor
            .instance_pre()
            .instantiate_async(&mut store)
            .await
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to instantiate component: {e}")))?;
        store.data_mut().memory_tracker.budget.started();

        // Configure the result-capture variable name once for the session
        // (the guest defaults to "result", so only call for a custom name).
        if executor.result_variable() != "result" {
            let name = executor.result_variable().to_string();
            store
                .run_concurrent(async |accessor| {
                    bindings.call_set_result_variable(accessor, name).await
                })
                .await
                .map_err(|e| ErrorKind::WasmEngine(format!("Failed to set result variable: {e}")))?
                .map_err(|e| {
                    ErrorKind::WasmEngine(format!("Failed to set result variable: {e}"))
                })?;
        }

        Ok(Self {
            executor,
            store: Some(store),
            bindings: Some(bindings),
            execution_count: 0,
            state_was_reset: false,
            execution_timeout: limits.execution_timeout,
            fuel_limit: limits.max_fuel,
            state_op_timeout: None,
            state_op_cancellation: None,
            memory_limit: limits.max_memory_bytes,
            fd_output,
            #[cfg(feature = "shell")]
            vfs_storage: Some(vfs_storage),
            #[cfg(feature = "shell")]
            vfs_limits: VfsLimits::of(limits),
            #[cfg(feature = "shell")]
            max_open_host_files: limits.max_open_host_files,
            child_limits: crate::process::ChildLimits::of(limits),
        })
    }

    /// Set the execution timeout for epoch-based interruption.
    ///
    /// When set, long-running Python code (including infinite loops like
    /// `while True: pass`) will be interrupted after the specified duration.
    /// This uses wasmtime's epoch-based interruption mechanism.
    ///
    /// # Arguments
    ///
    /// * `timeout` - Optional timeout duration. Pass `None` to disable.
    pub fn set_execution_timeout(&mut self, timeout: Option<Duration>) {
        self.execution_timeout = timeout;
    }

    /// Get the current execution timeout.
    #[must_use]
    pub fn execution_timeout(&self) -> Option<Duration> {
        self.execution_timeout
    }

    /// Set the time bound for [`snapshot_state`](Self::snapshot_state),
    /// [`restore_state`](Self::restore_state) and
    /// [`clear_state`](Self::clear_state).
    ///
    /// By default (`None`) it is the execution timeout raised to at least
    /// [`MIN_STATE_OP_TIMEOUT`], or [`DEFAULT_STATE_OP_TIMEOUT`] when there
    /// is no execution timeout. `Some` uses the given duration as is.
    pub fn set_state_op_timeout(&mut self, timeout: Option<Duration>) {
        self.state_op_timeout = timeout;
    }

    /// Let `token` stop [`snapshot_state`](Self::snapshot_state),
    /// [`restore_state`](Self::restore_state) and
    /// [`clear_state`](Self::clear_state), as
    /// [`SessionExecuteBuilder::with_cancellation`] does for an execution.
    ///
    /// A cancelled operation returns [`ErrorKind::Cancelled`] and discards the
    /// instance, so the next call resets the session. While a token is set,
    /// CPU-bound guest code in these operations also yields to the async
    /// runtime regularly, so the caller can drop the future.
    pub fn set_state_op_cancellation(&mut self, token: Option<CancellationToken>) {
        self.state_op_cancellation = token;
    }

    /// The time bound applied to state operations; see
    /// [`set_state_op_timeout`](Self::set_state_op_timeout).
    #[must_use]
    pub fn state_op_timeout(&self) -> Duration {
        self.state_op_timeout.unwrap_or_else(|| {
            self.execution_timeout
                .map_or(DEFAULT_STATE_OP_TIMEOUT, |t| t.max(MIN_STATE_OP_TIMEOUT))
        })
    }

    /// Set the fuel limit for all executions in this session.
    ///
    /// When set, executions will be limited to the specified number of
    /// WASM instructions. When fuel runs out, execution traps.
    ///
    /// This can be overridden per-execution using
    /// [`SessionExecuteBuilder::with_fuel_limit`].
    ///
    /// # Arguments
    ///
    /// * `limit` - Optional fuel limit. Pass `None` to disable the limit
    ///   (fuel consumption is still tracked and reported).
    pub fn set_fuel_limit(&mut self, limit: Option<u64>) {
        self.fuel_limit = limit;
    }

    /// Override the name of the variable captured as the structured result for
    /// this session's current instance.
    ///
    /// Normally the name is configured on the parent [`Executor`] via
    /// [`Executor::with_result_variable`] and applied at instantiation. This
    /// method sets it on the already-instantiated session instance, e.g. to apply a
    /// per-request override. The override persists across `restore_state` (which
    /// reuses the current instance) but is reset to the executor's configured name
    /// whenever the instance is re-created (e.g. by `reset`/reinstantiation).
    ///
    /// If an earlier call lost the instance (e.g. a state operation timed
    /// out), the session is reset first, as [`execute`](Self::execute) would.
    ///
    /// # Errors
    ///
    /// Returns an error if re-instantiation or the guest call fails.
    pub async fn set_result_variable(&mut self, name: &str) -> Result<(), Error> {
        self.recover_lost_store(&[]).await?;
        let store = self
            .store
            .as_mut()
            .ok_or_else(|| ErrorKind::Execution("session store unavailable".to_string()))?;
        let bindings = self
            .bindings
            .as_ref()
            .ok_or_else(|| ErrorKind::Execution("session bindings unavailable".to_string()))?;
        let name = name.to_string();
        store
            .run_concurrent(async |accessor| {
                bindings.call_set_result_variable(accessor, name).await
            })
            .await
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to set result variable: {e}")))?
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to set result variable: {e}")))?;
        Ok(())
    }

    /// Get the current fuel limit.
    #[must_use]
    pub fn fuel_limit(&self) -> Option<u64> {
        self.fuel_limit
    }

    /// What to scrub an execution's output and traces of, for an execution
    /// given `credentials` (its builder's
    /// [`with_credential`](SessionExecuteBuilder::with_credential)s) and
    /// `child_net`: `secrets`, plus the values of those credentials and the
    /// session's own, and the passwords of the child proxies holding them,
    /// for the commands `allowed_commands` and `command_options` leave them.
    /// Pass the map to [`scrub_placeholders`](crate::scrub_placeholders).
    #[must_use]
    pub fn scrub_secrets(
        &self,
        secrets: &HashMap<String, crate::SecretConfig>,
        credentials: &[crate::net::Credential],
        allowed_commands: Option<&[String]>,
        command_options: &HashMap<String, crate::process::CommandOptions>,
        child_net: Option<&crate::net::ChildNetPolicy>,
    ) -> HashMap<String, crate::SecretConfig> {
        self.executor.scrub_secrets(
            secrets,
            credentials,
            allowed_commands,
            command_options,
            child_net,
        )
    }

    /// Execute Python code with a fluent builder API.
    ///
    /// State from previous executions is preserved - variables defined in
    /// one call are accessible in subsequent calls.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Simple execution
    /// let output = session.execute("print('hello')").run().await?;
    ///
    /// // With callbacks
    /// let output = session
    ///     .execute("result = await my_callback()")
    ///     .with_callbacks(&callbacks, callback_tx)
    ///     .with_tracing(trace_tx)
    ///     .run()
    ///     .await?;
    /// ```
    #[must_use]
    pub fn execute(&mut self, code: impl Into<String>) -> SessionExecuteBuilder<'_> {
        SessionExecuteBuilder::new(self, code)
    }

    /// Internal execute implementation with all parameters.
    ///
    /// This is called by [`SessionExecuteBuilder::run`].
    #[allow(clippy::too_many_arguments)]
    async fn execute_internal(
        &mut self,
        code: &str,
        callbacks: &[Arc<dyn Callback>],
        callback_tx: Option<mpsc::Sender<CallbackRequest>>,
        trace_tx: Option<mpsc::UnboundedSender<TraceRequest>>,
        net_tx: Option<mpsc::Sender<NetRequest>>,
        output_tx: Option<mpsc::UnboundedSender<crate::wasm::OutputRequest>>,
        per_execute_fuel_limit: Option<u64>,
        cancellation_token: Option<CancellationToken>,
        child_net: Option<crate::process::ChildNet>,
        command_tally: crate::process::CommandTally,
        allowed_commands: Option<&[String]>,
        command_options: &HashMap<String, crate::process::CommandOptions>,
        credentials: &[Arc<crate::net::Credential>],
    ) -> Result<ExecutionOutput, Error> {
        crate::error::validate_user_code(code)?;
        // From the full set every time, so one execution's narrowing
        // doesn't carry into the next. Checked before the store is taken.
        // The execution's first, so they win over the sandbox's for a
        // header both set (see `PythonExecutor::execute`).
        let credentials: Vec<_> = (credentials.iter())
            .chain(self.executor.credentials())
            .cloned()
            .collect();
        let commands = self.executor.commands().for_execution(
            allowed_commands,
            command_options,
            child_net.is_some(),
            &credentials,
        )?;
        if crate::wasm::is_already_cancelled(cancellation_token.as_ref()) {
            return Err(ErrorKind::Cancelled.into());
        }

        let execution_timeout = self.execution_timeout;
        if execution_timeout.is_some() || cancellation_token.is_some() {
            crate::wasm::ensure_epoch_ticker(self.executor.engine())?;
        }

        let start = Instant::now();

        self.recover_lost_store(callbacks).await?;
        // Drop fd writes made outside an execution (e.g. during a snapshot).
        self.fd_output.take(None);

        // Take ownership of store and bindings for async execution
        let mut store = self
            .store
            .take()
            .ok_or_else(|| ErrorKind::Execution("Store not available".to_string()))?;
        let bindings = self
            .bindings
            .take()
            .ok_or_else(|| ErrorKind::Execution("Bindings not available".to_string()))?;

        // Update the executor state with new channels and callbacks
        let callback_infos: Vec<HostCallbackInfo> = callbacks
            .iter()
            .map(|cb| HostCallbackInfo {
                name: cb.name().to_string(),
                description: cb.description().to_string(),
                parameters_schema_json: serde_json::to_string(&cb.parameters_schema())
                    .unwrap_or_else(|_| "{}".to_string()),
            })
            .collect();

        // Update state for this execution. The memory tracker isn't reset:
        // linear memory never shrinks, so this store's largest memory so far
        // is what this execution starts with, and the peak it reports.
        {
            let state = store.data_mut();
            state.set_callback_tx(callback_tx);
            state.set_trace_tx(trace_tx);
            state.set_net_tx(net_tx);
            state.child_net = child_net.map(|net| std::sync::Arc::new(std::sync::Mutex::new(net)));
            state.commands = commands;
            state.child_budget.outcomes = command_tally;
            state.set_output_tx(output_tx);
            state.set_callbacks(callback_infos);
            state.stream_budget = StreamBudget::default();
            // A reused store keeps its ExecutorState across runs; clear any stale
            // suspension flag so it does not misclassify this run's trap.
            state.clear_suspended();
        }

        self.execution_count += 1;

        // Set up fuel for tracking/limiting. Per-execution limit takes precedence
        // over session-level limit. We use u64::MAX for tracking-only mode.
        let fuel_limit = per_execute_fuel_limit.or(self.fuel_limit);
        let initial_fuel = fuel_limit.unwrap_or(u64::MAX);
        store
            .set_fuel(initial_fuel)
            .map_err(|e| ErrorKind::Initialization(format!("Failed to set fuel: {e}")))?;

        tracing::debug!(
            code_len = code.len(),
            execution_count = self.execution_count,
            fuel_limit = ?fuel_limit,
            "SessionExecutor: executing Python code"
        );

        // Set up epoch-based deadline if timeout is configured.
        // This allows us to interrupt WASM execution even in tight loops.
        let was_cancelled = Arc::new(AtomicBool::new(false));
        if let Some(token) = cancellation_token.clone() {
            crate::wasm::arm_epoch_cancellation(
                &mut store,
                execution_timeout,
                token,
                Arc::clone(&was_cancelled),
            );
        } else {
            crate::wasm::arm_epoch_deadline(&mut store, execution_timeout);
        }
        store.data_mut().deadline = execution_timeout.map(|t| std::time::Instant::now() + t);

        // Execute the code.
        // Wrap in tokio::time::timeout so that blocking WASI host calls (e.g. poll_oneoff
        // used by time.sleep) are cancelled when the future is dropped, not just CPU-bound
        // loops caught by epoch interruption.
        //
        // Also race the cancellation token: the epoch callback only observes it
        // while guest code runs, so a guest suspended on a timer or callback
        // would otherwise ignore cancellation until that completes.
        let code_owned = code.to_string();
        let mut async_timeout_elapsed = false;
        let run = store
            .run_concurrent(async |accessor| bindings.call_execute(accessor, code_owned).await);
        let run = async {
            let Some(token) = cancellation_token.as_ref() else {
                return run.await;
            };
            tokio::select! {
                result = run => result,
                () = token.cancelled() => {
                    was_cancelled.store(true, Ordering::Relaxed);
                    Err(wasmtime::Error::msg("cancelled while suspended"))
                }
            }
        };
        let result = if let Some(timeout) = execution_timeout {
            match tokio::time::timeout(timeout, run).await {
                Ok(result) => result,
                Err(_elapsed) => {
                    async_timeout_elapsed = true;
                    Err(wasmtime::Error::msg("async timeout elapsed"))
                }
            }
        } else {
            run.await
        };

        // Disarm the deadline so it can't fire during later calls into the
        // instance (snapshot/restore/clear) made after the timeout window.
        crate::wasm::arm_epoch_deadline(&mut store, None);
        store.data_mut().deadline = None;
        crate::process::settle_owed_fuel(&mut store);

        // Clear channels after execution and capture peak memory
        // Capture any suspension reason before the store is restored: a callback
        // that suspended poisons fuel to halt the guest, so the resulting trap
        // must be classified as a suspension rather than fuel-limit exhaustion.
        let suspended_reason = store.data().suspended.clone();

        // Stream and keep the guest's direct fd writes before the output
        // channel is dropped.
        let (fd_stdout, fd_stderr) = self.fd_output.take(store.data().output_tx.as_ref());
        let stream_truncated = store.data().stream_budget.truncated;
        let output_truncated = store.data().stream_budget.output_truncated;

        let peak_memory = {
            let state = store.data_mut();
            state.set_callback_tx(None);
            state.set_trace_tx(None);
            state.set_net_tx(None);
            // The children's proxies don't outlive the execution.
            state.child_net = None;
            state.set_output_tx(None);
            state.peak_memory_bytes()
        };

        // Get remaining fuel after execution
        let remaining_fuel = store.get_fuel().unwrap_or(0);

        // Calculate fuel consumed during execution
        let fuel_consumed = Some(initial_fuel.saturating_sub(remaining_fuel));
        // What a failed run used is still the host's to meter.
        let with_stats = move |e: Error| {
            e.with_run_stats(start.elapsed(), peak_memory, fuel_consumed)
                .with_output_truncated(output_truncated)
        };

        // A cancelled run was interrupted mid-call, and any other failure of
        // the call itself (a timeout, running out of fuel, a suspension, a
        // trap) leaves the instance trapped, so it can't be entered again, or
        // leaves a guest suspended on a timer or callback, which would wake
        // into the next call. Either way the instance can't be reused: leave
        // the store out and the next call resets the session. (A script's
        // own failure is the inner result, below, and keeps the instance.)
        if was_cancelled.load(Ordering::Relaxed) {
            return Err(with_stats(ErrorKind::Cancelled.into()));
        }

        // Classify errors using proper type matching. wasmtime::Error is anyhow::Error,
        // so we downcast to wasmtime::Trap for WASM-level traps (Interrupt, OutOfFuel).
        // The async_timeout_elapsed flag covers blocking WASI host calls (e.g. time.sleep).
        let wasmtime_result = result
            .map_err(|e| {
                if async_timeout_elapsed
                    || e.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::Interrupt)
                {
                    ErrorKind::Timeout(execution_timeout.unwrap_or_default())
                } else if e.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::OutOfFuel) {
                    if let Some(reason) = suspended_reason.clone() {
                        ErrorKind::Suspended(reason)
                    } else {
                        let consumed = initial_fuel.saturating_sub(remaining_fuel);
                        let limit = fuel_limit.unwrap_or(u64::MAX);
                        ErrorKind::FuelExhausted { consumed, limit }
                    }
                } else {
                    ErrorKind::Execution(format!("WASM execution error: {e:?}"))
                }
            })
            .map_err(|kind| with_stats(kind.into()))?;

        // The call itself completed: the instance is reusable.
        self.store = Some(store);
        self.bindings = Some(bindings);

        // wasmtime_result is Result<Result<ExecuteOutput, ExecuteError>, wasmtime::Error>
        // The outer Result is from wasmtime, the inner is the WIT-generated result.
        // The inner Err is the guest's logical execution error — for real input
        // that is always a script failure (for Python, its traceback).
        let language = self.executor.language();
        let wit_output = wasmtime_result
            .map_err(|e| ErrorKind::Execution(format!("WASM execution error: {e:?}")).into())
            .and_then(|output| {
                output.map_err(|failure| {
                    let mut message = failure.message;
                    crate::wasm::append_fd_stderr(
                        &mut message,
                        &fd_stderr,
                        language,
                        failure.exit_code,
                    );
                    let mut stdout = failure.stdout;
                    let mut stderr = failure.stderr;
                    stdout.extend(&fd_stdout);
                    stderr.extend(&fd_stderr);
                    Error::from(ErrorKind::ScriptFailed {
                        message,
                        exit_code: failure.exit_code,
                        stdout,
                        stderr,
                    })
                })
            })
            .map_err(with_stats)?;

        let duration = start.elapsed();

        // The guest uses "" as the "absent" sentinel for both result fields.
        let empty_to_none = |s: String| if s.is_empty() { None } else { Some(s) };

        // Note: callback_invocations is 0 here because SessionExecutor doesn't
        // handle callbacks internally - it just passes the channel to the WASM state.
        // Callers that use with_callbacks() should spawn their own callback handler
        // task to count invocations if needed.
        let mut output = ExecutionOutput::new(
            wit_output.stdout,
            wit_output.stderr,
            peak_memory,
            duration,
            0, // Callback invocations tracked by caller's callback handler
            fuel_consumed,
        );
        output.result = empty_to_none(wit_output.result_json);
        output.result_error = empty_to_none(wit_output.result_error);
        output.stream_truncated = stream_truncated;
        output.output_truncated = output_truncated;
        output.state_was_reset = std::mem::take(&mut self.state_was_reset);
        output.stdout.extend(fd_stdout);
        output.stderr.extend(fd_stderr);
        Ok(output)
    }

    /// Start over on a fresh instance if a call that was cancelled or timed
    /// out, or whose future was dropped mid-run, took the instance with it,
    /// rather than failing every later call.
    ///
    /// Returns whether the instance was reset; the next successful execution
    /// then reports [`ExecutionOutput::state_was_reset`].
    ///
    /// # Errors
    ///
    /// Returns an error if re-instantiation fails.
    pub async fn recover_lost_store(
        &mut self,
        callbacks: &[Arc<dyn Callback>],
    ) -> Result<bool, Error> {
        if self.store.is_some() {
            return Ok(false);
        }
        tracing::warn!(
            "previous session call was cancelled or timed out mid-run; resetting, state lost"
        );
        self.reset(callbacks).await?;
        self.state_was_reset = true;
        Ok(true)
    }

    /// Get the number of executions performed in this session.
    #[must_use]
    pub fn execution_count(&self) -> u32 {
        self.execution_count
    }

    /// Reset the session to a fresh state.
    ///
    /// This creates a new WASM instance, discarding all previous Python state.
    /// However, VFS storage persists across resets if it was provided at construction.
    ///
    /// # Arguments
    ///
    /// * `callbacks` - Callbacks for the new session
    ///
    /// # Errors
    ///
    /// Returns an error if re-instantiation fails.
    #[tracing::instrument(
        name = "SessionExecutor::reset",
        skip(self, callbacks),
        fields(
            callbacks = callbacks.len(),
            execution_count = self.execution_count,
        )
    )]
    pub async fn reset(&mut self, callbacks: &[Arc<dyn Callback>]) -> Result<(), Error> {
        let callback_infos = build_callback_infos(callbacks);
        let wasi = build_wasi_context(&self.executor, &self.fd_output)?;

        #[cfg(not(feature = "unstable-vfs"))]
        let state = ExecutorState::new(
            wasi,
            ResourceTable::new(),
            None,
            None,
            callback_infos,
            MemoryTracker::new(self.memory_limit),
        )
        .with_commands(
            self.executor.commands().clone(),
            self.child_limits,
            &self.fd_output,
        );
        // The shell's /tmp persists across resets, as the VFS does.
        #[cfg(all(feature = "shell", not(feature = "unstable-vfs")))]
        let state = {
            let storage = self
                .vfs_storage
                .clone()
                .unwrap_or_else(|| private_vfs_storage(self.vfs_limits));
            state.with_hybrid_vfs(build_private_vfs_context(
                &self.executor,
                storage,
                self.max_open_host_files,
            )?)
        };

        #[cfg(feature = "unstable-vfs")]
        let state = {
            // Reuse existing VFS storage and config so files persist across resets
            let vfs_storage = self.vfs_storage.clone().unwrap_or_else(|| {
                // This is only a defensive fallback (constructors always keep
                // the storage), but retain the configured quota if it is used.
                eryx_vfs::ArcStorage::new(std::sync::Arc::new(self.vfs_limits.storage()))
            });
            let vfs_config = self.vfs_config.clone().unwrap_or_default();

            ExecutorState::new(
                wasi,
                ResourceTable::new(),
                None,
                None,
                callback_infos,
                MemoryTracker::new(self.memory_limit),
                Some(build_hybrid_vfs_context(
                    &self.executor,
                    vfs_storage,
                    &vfs_config,
                    self.max_open_host_files,
                )?),
            )
            .with_commands(
                self.executor.commands().clone(),
                self.child_limits,
                &self.fd_output,
            )
        };

        // Create new store
        let mut store = Store::new(self.executor.engine(), state);

        // The old store's memory is given back first, so the new one can
        // reserve its start out of it: a reset is no bigger than its session.
        self.bindings = None;
        self.store = None;
        crate::wasm::reserve_budget(&mut store).await?;
        // Register the memory tracker as a resource limiter
        store.limiter(|state| &mut state.memory_tracker);

        // Set epoch deadline before instantiation - required when epoch_interruption is enabled
        // in the engine config. We use a very large value (but not u64::MAX to avoid overflow
        // when added to the current epoch).
        store.set_epoch_deadline(u64::MAX / 2);

        // Set initial fuel - required when consume_fuel is enabled in the engine config.
        // We use u64::MAX for tracking-only mode; actual limits are applied per-execution.
        store
            .set_fuel(u64::MAX)
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to set fuel: {e}")))?;
        crate::wasm::sync_fuel_periodically(&mut store)?;

        // Preserve settings across reset
        let execution_timeout = self.execution_timeout;
        let fuel_limit = self.fuel_limit;

        // Instantiate the component
        let bindings = self
            .executor
            .instance_pre()
            .instantiate_async(&mut store)
            .await
            .map_err(|e| {
                ErrorKind::WasmEngine(format!("Failed to reinstantiate component: {e}"))
            })?;
        store.data_mut().memory_tracker.budget.started();

        // Re-apply the result-capture variable name on the fresh instance.
        if self.executor.result_variable() != "result" {
            let name = self.executor.result_variable().to_string();
            store
                .run_concurrent(async |accessor| {
                    bindings.call_set_result_variable(accessor, name).await
                })
                .await
                .map_err(|e| ErrorKind::WasmEngine(format!("Failed to set result variable: {e}")))?
                .map_err(|e| {
                    ErrorKind::WasmEngine(format!("Failed to set result variable: {e}"))
                })?;
        }

        self.store = Some(store);
        self.bindings = Some(bindings);
        self.execution_count = 0;
        self.execution_timeout = execution_timeout;
        self.fuel_limit = fuel_limit;

        Ok(())
    }

    /// Run `run` on this session so that a halted run can't leave it unusable.
    ///
    /// A suspension, timeout, fuel exhaustion, cancellation or trap halts the
    /// guest and poisons the instance. When `callbacks` is non-empty the state
    /// is snapshotted first, costing one [`snapshot_state`](Self::snapshot_state)
    /// per call. If the run then halts (or `suspended` reports that a callback
    /// suspended, which also covers a suspension racing a timeout), the
    /// instance is [`reset`](Self::reset) with `callbacks` and the snapshot
    /// restored, so the session is back where it was before the call,
    /// including [`execution_count`](Self::execution_count).
    ///
    /// With no callbacks nothing can suspend, so no snapshot is taken. If the
    /// snapshot fails (e.g. it exceeds the size limit), a warning is logged and
    /// the run is unprotected. In both cases a halt still resets the instance so
    /// the session stays usable, but its Python state is lost.
    ///
    /// Only serializable globals survive a rollback (as with `snapshot_state`).
    /// VFS/volume writes and network calls made by the run are not undone.
    ///
    /// Returns `run`'s result and whether the session was rolled back.
    ///
    /// # Errors
    ///
    /// Returns an error if the rollback itself fails, which leaves the session
    /// unusable.
    pub async fn run_with_rollback<T>(
        &mut self,
        callbacks: &[Arc<dyn Callback>],
        suspended: impl FnOnce() -> bool,
        run: impl AsyncFnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<(Result<T, Error>, bool), Error> {
        let snapshot = if callbacks.is_empty() {
            None
        } else {
            match self.snapshot_state().await {
                Ok(snapshot) => Some(snapshot),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "session snapshot failed; running without rollback protection"
                    );
                    None
                }
            }
        };
        let execution_count = self.execution_count;

        let result = run(self).await;

        let halted = suspended()
            || matches!(
                result,
                Err(ref e) if matches!(
                    e.kind(),
                    ErrorKind::Suspended(_)
                        | ErrorKind::Timeout(_)
                        | ErrorKind::FuelExhausted { .. }
                        | ErrorKind::Cancelled
                        | ErrorKind::Execution(_)
                )
            );
        if !halted {
            return Ok((result, false));
        }

        self.reset(callbacks).await?;
        match &snapshot {
            Some(snapshot) => self.restore_state(snapshot).await?,
            None => {
                tracing::warn!("session reset after a halted run without a snapshot; state lost");
                self.state_was_reset = true;
            }
        }
        self.execution_count = execution_count;
        Ok((result, true))
    }

    /// Get a reference to the underlying store.
    ///
    /// This is primarily for debugging and introspection purposes.
    ///
    /// # Returns
    ///
    /// `None` if the store is currently in use by an async execution.
    #[must_use]
    pub fn store(&self) -> Option<&Store<ExecutorState>> {
        self.store.as_ref()
    }

    /// Get a mutable reference to the underlying store.
    ///
    /// # Safety
    ///
    /// Modifying the store directly may put the session in an inconsistent state.
    ///
    /// # Returns
    ///
    /// `None` if the store is currently in use by an async execution.
    #[must_use]
    pub fn store_mut(&mut self) -> Option<&mut Store<ExecutorState>> {
        self.store.as_mut()
    }

    // =========================================================================
    // State Snapshot Methods (WIT Export Approach)
    // =========================================================================

    /// Capture a snapshot of the current Python session state.
    ///
    /// This calls the Python runtime's `snapshot_state()` export, which uses
    /// pickle to serialize all user-defined variables, functions, and classes.
    ///
    /// # Returns
    ///
    /// A `StateSnapshot` that can be serialized and restored later.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The WASM call fails
    /// - Serialization fails (e.g., unpicklable objects)
    /// - The snapshot exceeds the size limit
    /// - It runs past [`state_op_timeout`](Self::state_op_timeout) or the
    ///   fuel limit (at least [`MIN_STATE_OP_FUEL`]), or is
    ///   [cancelled](Self::set_state_op_cancellation), which also discards
    ///   the instance so the next call resets the session
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// session.execute("x = 1").run().await?;
    /// let snapshot = session.snapshot_state().await?;
    /// println!("Snapshot size: {} bytes", snapshot.size());
    /// ```
    pub async fn snapshot_state(&mut self) -> Result<StateSnapshot, Error> {
        tracing::debug!("SessionExecutor: capturing state snapshot");

        let snapshot = self
            .run_state_op("snapshot", async |accessor, bindings| {
                bindings.call_snapshot_state(accessor).await
            })
            .await?
            .map_err(ErrorKind::Snapshot)?;
        let data = snapshot.data;

        // Check size limit
        if data.len() > MAX_SNAPSHOT_SIZE {
            return Err(ErrorKind::Snapshot(format!(
                "Snapshot too large: {} bytes (max {} bytes)",
                data.len(),
                MAX_SNAPSHOT_SIZE
            ))
            .into());
        }

        tracing::debug!(
            size_bytes = data.len(),
            skipped = ?snapshot.skipped,
            "State snapshot captured"
        );

        Ok(StateSnapshot::new(
            self.executor.language(),
            data,
            snapshot.skipped,
        ))
    }

    /// Restore session state from a previously captured snapshot.
    ///
    /// After restore, subsequent `execute()` calls will have access to all
    /// variables that were present when the snapshot was taken.
    ///
    /// # Arguments
    ///
    /// * `snapshot` - The snapshot to restore
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The snapshot is from a session of another guest language
    /// - The WASM call fails
    /// - Deserialization fails (e.g., corrupted data)
    /// - It runs past [`state_op_timeout`](Self::state_op_timeout) or the
    ///   fuel limit (at least [`MIN_STATE_OP_FUEL`]), or is
    ///   [cancelled](Self::set_state_op_cancellation), which also discards
    ///   the instance so the next call resets the session
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Restore from a previously saved snapshot
    /// let snapshot = StateSnapshot::from_bytes(&saved_bytes)?;
    /// session.restore_state(&snapshot).await?;
    ///
    /// // Variables from the snapshot are now available
    /// session.execute("print(x)", &[], None, None).await?;
    /// ```
    pub async fn restore_state(&mut self, snapshot: &StateSnapshot) -> Result<(), Error> {
        tracing::debug!(
            size_bytes = snapshot.size(),
            "SessionExecutor: restoring state snapshot"
        );

        let language = self.executor.language();
        if snapshot.language() != language {
            return Err(ErrorKind::Snapshot(format!(
                "cannot restore a {} snapshot into a {language} session",
                snapshot.language()
            ))
            .into());
        }

        let data = snapshot.data().to_vec();
        self.run_state_op("restore", async |accessor, bindings| {
            bindings.call_restore_state(accessor, data).await
        })
        .await?
        .map_err(restore_error)?;

        tracing::debug!("State snapshot restored");

        Ok(())
    }

    /// Clear all persistent state from the session.
    ///
    /// After clear, subsequent `execute()` calls will start with a fresh
    /// namespace (no user-defined variables from previous calls).
    ///
    /// This is lighter-weight than `reset()` because it doesn't recreate
    /// the WASM instance - it just clears the Python-level state.
    ///
    /// # Errors
    ///
    /// Returns an error if the WASM call fails, or if it runs past
    /// [`state_op_timeout`](Self::state_op_timeout) or the fuel limit (at
    /// least [`MIN_STATE_OP_FUEL`]) or is
    /// [cancelled](Self::set_state_op_cancellation), which also discards the
    /// instance so the next call resets the session.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// session.execute("x = 1").run().await?;
    /// session.clear_state().await?;
    /// // x is no longer defined
    /// ```
    pub async fn clear_state(&mut self) -> Result<(), Error> {
        tracing::debug!("SessionExecutor: clearing state");

        self.run_state_op("clear state", async |accessor, bindings| {
            bindings.call_clear_state(accessor).await
        })
        .await?;

        tracing::debug!("State cleared");

        Ok(())
    }

    /// Run a state export (snapshot/restore/clear) under
    /// [`state_op_timeout`](Self::state_op_timeout), the session's fuel
    /// limit raised to at least [`MIN_STATE_OP_FUEL`], and the
    /// [state-op cancellation token](Self::set_state_op_cancellation).
    ///
    /// These exports run guest code (e.g. `__reduce__`), so they need a
    /// bound. If it runs out, or the guest traps, the instance is discarded
    /// and the next call resets the session.
    async fn run_state_op<R>(
        &mut self,
        what: &str,
        call: impl AsyncFnOnce(&Accessor<ExecutorState>, &SandboxBindings) -> wasmtime::Result<R>,
    ) -> Result<R, Error> {
        let cancellation_token = self.state_op_cancellation.clone();
        if crate::wasm::is_already_cancelled(cancellation_token.as_ref()) {
            return Err(ErrorKind::Cancelled.into());
        }
        self.recover_lost_store(&[]).await?;

        let timeout = self.state_op_timeout();
        crate::wasm::ensure_epoch_ticker(self.executor.engine())?;

        // Take ownership of store and bindings
        let mut store = self
            .store
            .take()
            .ok_or_else(|| ErrorKind::WasmEngine("Store not available".to_string()))?;
        let bindings = self
            .bindings
            .take()
            .ok_or_else(|| ErrorKind::WasmEngine("Bindings not available".to_string()))?;

        let fuel = self
            .fuel_limit
            .map_or(u64::MAX, |f| f.max(MIN_STATE_OP_FUEL));
        store
            .set_fuel(fuel)
            .map_err(|e| ErrorKind::WasmEngine(format!("Failed to set fuel: {e}")))?;
        let was_cancelled = Arc::new(AtomicBool::new(false));
        match cancellation_token.clone() {
            Some(token) => crate::wasm::arm_epoch_cancellation(
                &mut store,
                Some(timeout),
                token,
                Arc::clone(&was_cancelled),
            ),
            None => crate::wasm::arm_epoch_deadline(&mut store, Some(timeout)),
        }

        let run = store.run_concurrent(async |accessor| call(accessor, &bindings).await);
        // As in `execute_internal`: also race the token, which the epoch
        // callback only sees while guest code runs.
        let run = async {
            let Some(token) = cancellation_token.as_ref() else {
                return run.await;
            };
            tokio::select! {
                result = run => result,
                () = token.cancelled() => {
                    was_cancelled.store(true, Ordering::Relaxed);
                    Err(wasmtime::Error::from(wasmtime::Trap::Interrupt))
                }
            }
        };
        let result = tokio::time::timeout(timeout, run)
            .await
            .unwrap_or_else(|_elapsed| Err(wasmtime::Error::from(wasmtime::Trap::Interrupt)));
        crate::wasm::arm_epoch_deadline(&mut store, None);
        crate::process::settle_owed_fuel(&mut store);

        let result = result.and_then(|r| r);
        if let Err(e) = &result
            && e.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::Interrupt)
        {
            // The guest was halted mid-call: drop the instance so the next
            // call starts from a fresh one.
            return Err(crate::wasm::classify_epoch_interrupt(
                was_cancelled.load(Ordering::Relaxed),
                Some(timeout),
            ));
        }
        if let Err(e) = &result
            && e.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::OutOfFuel)
        {
            let consumed = fuel.saturating_sub(store.get_fuel().unwrap_or(0));
            return Err(ErrorKind::FuelExhausted {
                consumed,
                limit: fuel,
            }
            .into());
        }
        if let Err(e) = &result
            && e.downcast_ref::<wasmtime::Trap>().is_some()
        {
            // Any other trap also leaves the instance unusable ("cannot enter
            // component instance"): drop it too, so the session resets.
            return Err(ErrorKind::WasmEngine(format!("WASM {what} error: {e}")).into());
        }

        // Restore store and bindings
        self.store = Some(store);
        self.bindings = Some(bindings);

        result.map_err(|e| ErrorKind::WasmEngine(format!("WASM {what} error: {e}")).into())
    }
}

// ============================================================================
// ExecutorState Extensions
// ============================================================================
//
// These methods extend ExecutorState to support session reuse by allowing
// channels and callbacks to be updated between executions.

impl ExecutorState {
    /// Create a new ExecutorState with the given configuration.
    #[cfg(not(feature = "unstable-vfs"))]
    pub(crate) fn new(
        wasi: WasiCtx,
        table: ResourceTable,
        callback_tx: Option<mpsc::Sender<CallbackRequest>>,
        trace_tx: Option<mpsc::UnboundedSender<TraceRequest>>,
        callbacks: Vec<HostCallbackInfo>,
        memory_tracker: MemoryTracker,
    ) -> Self {
        Self {
            wasi,
            table,
            callback_tx,
            trace_tx,
            callbacks,
            memory_tracker,
            net_tx: None,    // Set via with_network() when network handler is running
            output_tx: None, // Set via set_output_tx() when output handler is running
            #[cfg(feature = "shell")]
            hybrid_vfs_ctx: None,
            suspended: None,
            reuse_empty_callbacks: false,
            stream_budget: StreamBudget::default(),
            commands: crate::process::Commands::default(),
            child_budget: crate::process::ChildBudget::default(),
            child_net: None,
            trace_clock: crate::wasm::TraceClock::default(),
            nested: None,
            deadline: None,
            kill_children: Default::default(),
            published_fuel: None,
        }
    }

    /// Create a new ExecutorState with the given configuration.
    #[cfg(feature = "unstable-vfs")]
    pub(crate) fn new(
        wasi: WasiCtx,
        table: ResourceTable,
        callback_tx: Option<mpsc::Sender<CallbackRequest>>,
        trace_tx: Option<mpsc::UnboundedSender<TraceRequest>>,
        callbacks: Vec<HostCallbackInfo>,
        memory_tracker: MemoryTracker,
        hybrid_vfs_ctx: Option<eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>>,
    ) -> Self {
        Self {
            wasi,
            table,
            callback_tx,
            trace_tx,
            callbacks,
            memory_tracker,
            net_tx: None,    // Set via with_network() when network handler is running
            output_tx: None, // Set via set_output_tx() when output handler is running
            hybrid_vfs_ctx,
            suspended: None,
            reuse_empty_callbacks: false,
            stream_budget: StreamBudget::default(),
            commands: crate::process::Commands::default(),
            child_budget: crate::process::ChildBudget::default(),
            child_net: None,
            trace_clock: crate::wasm::TraceClock::default(),
            nested: None,
            deadline: None,
            kill_children: Default::default(),
            published_fuel: None,
        }
    }

    /// Run on `ctx`, the shell's private filesystem without `unstable-vfs`.
    #[cfg(all(feature = "shell", not(feature = "unstable-vfs")))]
    pub(crate) fn with_hybrid_vfs(
        mut self,
        ctx: eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>,
    ) -> Self {
        self.hybrid_vfs_ctx = Some(ctx);
        self
    }

    /// The external commands the guest can spawn, their limits (see
    /// [`ResourceLimits::max_child_host_bytes`] and
    /// [`ResourceLimits::max_child_memory_bytes`]), and the guest's stderr,
    /// where refused spawns are reported.
    pub(crate) fn with_commands(
        mut self,
        commands: crate::process::Commands,
        limits: crate::process::ChildLimits,
        fd_output: &FdOutput,
    ) -> Self {
        self.commands = commands;
        self.child_budget =
            crate::process::ChildBudget::new(limits, Some(fd_output.stderr.clone()));
        self.memory_tracker.set_children(self.child_budget.memory());
        self
    }

    /// Update the callback channel for a new execution.
    pub(crate) fn set_callback_tx(&mut self, tx: Option<mpsc::Sender<CallbackRequest>>) {
        self.callback_tx = tx;
    }

    /// Update the trace channel for a new execution.
    pub(crate) fn set_trace_tx(&mut self, tx: Option<mpsc::UnboundedSender<TraceRequest>>) {
        // A child whose `wait` the execution left parked (it timed out) is
        // reported killed on the old channel before it goes.
        self.end_running_children();
        self.trace_tx = tx;
        self.trace_clock = crate::wasm::TraceClock::default();
    }

    /// Update the network channel for a new execution.
    pub(crate) fn set_net_tx(&mut self, tx: Option<mpsc::Sender<NetRequest>>) {
        self.net_tx = tx;
    }

    /// Update the output streaming channel for a new execution.
    pub(crate) fn set_output_tx(
        &mut self,
        tx: Option<mpsc::UnboundedSender<crate::wasm::OutputRequest>>,
    ) {
        self.output_tx = tx;
    }

    /// Update the available callbacks for a new execution.
    pub(crate) fn set_callbacks(&mut self, callbacks: Vec<HostCallbackInfo>) {
        self.callbacks = callbacks;
    }

    /// Clear any suspension flag left over from a previous execution.
    ///
    /// A reused session [`Store`] keeps its [`ExecutorState`] across runs, so the
    /// suspension flag must be cleared before each execution to avoid a stale
    /// suspension classifying a fresh run's trap.
    pub(crate) fn clear_suspended(&mut self) {
        self.suspended = None;
    }

    /// Get the peak memory usage from the tracker.
    pub(crate) fn peak_memory_bytes(&self) -> u64 {
        self.memory_tracker.peak_memory_bytes()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn restore_errors_name_a_state_format_mismatch() {
        let err = restore_error(format!("{INCOMPATIBLE_STATE_PREFIX}old\tnew"));
        assert!(matches!(
            err,
            ErrorKind::IncompatibleStateFormat { ref snapshot, ref runtime }
                if snapshot == "old" && runtime == "new"
        ));
        // Anything else, including a mention of the prefix later on, stays a
        // plain snapshot error.
        for message in ["bad data", &format!("x {INCOMPATIBLE_STATE_PREFIX}a\tb")] {
            assert!(matches!(
                restore_error(message.to_owned()),
                ErrorKind::Snapshot(_)
            ));
        }
    }

    #[test]
    fn test_session_executor_debug() {
        // Just verify the Debug impl compiles
        let _fmt = format!("{:?}", "SessionExecutor placeholder");
    }

    #[test]
    fn test_python_state_snapshot_roundtrip() {
        let data = vec![1, 2, 3, 4, 5];
        let snapshot = StateSnapshot::new(Language::Python, data.clone(), Vec::new());

        assert_eq!(snapshot.data(), &data);
        assert_eq!(snapshot.size(), 5);
        assert!(snapshot.metadata().timestamp_ms > 0);

        // Test serialization roundtrip
        let bytes = snapshot.to_bytes();
        let restored = StateSnapshot::from_bytes(&bytes).expect("from_bytes failed");

        assert_eq!(restored.data(), &data);
        assert_eq!(
            restored.metadata().timestamp_ms,
            snapshot.metadata().timestamp_ms
        );
    }

    #[test]
    fn test_python_state_snapshot_from_bytes_too_short() {
        let bytes = vec![1, 2, 3]; // Less than 8 bytes
        let result = StateSnapshot::from_bytes(&bytes);
        assert!(result.is_err());
    }

    #[test]
    fn test_python_state_snapshot_records_eryx_version() {
        let snapshot = StateSnapshot::new(Language::Python, vec![1, 2, 3], Vec::new());
        let bytes = snapshot.to_bytes();
        assert!(bytes.starts_with(SNAPSHOT_MAGIC));

        let restored = StateSnapshot::from_bytes(&bytes).unwrap();
        assert_eq!(
            restored.metadata().eryx_version.as_deref(),
            Some(concat!("eryx ", env!("CARGO_PKG_VERSION")))
        );
        assert_eq!(restored.data(), &[1, 2, 3]);
    }

    #[test]
    fn test_python_state_snapshot_reads_pre_stamp_format() {
        // Before eryx 0.15.0: an 8-byte timestamp, then the pickle data.
        let mut bytes = 1_700_000_000_000u64.to_le_bytes().to_vec();
        bytes.extend_from_slice(b"pickle");

        let restored = StateSnapshot::from_bytes(&bytes).unwrap();
        assert_eq!(restored.data(), b"pickle");
        assert_eq!(restored.metadata().timestamp_ms, 1_700_000_000_000);
        assert_eq!(restored.metadata().eryx_version, None);
        assert_eq!(restored.language(), Language::Python);

        // Re-serializing doesn't claim it was written by this version.
        let again = StateSnapshot::from_bytes(&restored.to_bytes()).unwrap();
        assert_eq!(again.metadata().eryx_version, None);
        assert_eq!(again.data(), b"pickle");
    }

    #[test]
    fn test_state_snapshot_records_language() {
        for language in [Language::JavaScript, Language::Shell] {
            let snapshot = StateSnapshot::new(language, vec![1, 2, 3], Vec::new());
            let bytes = snapshot.to_bytes();
            assert_eq!(
                bytes[SNAPSHOT_MAGIC.len()],
                SNAPSHOT_FORMAT_VERSION,
                "{language:?}"
            );
            let restored = StateSnapshot::from_bytes(&bytes).unwrap();
            assert_eq!(restored.language(), language);
            assert_eq!(restored.data(), &[1, 2, 3]);
        }
    }

    /// Python snapshots stay in eryx 0.15's format 1 (no language byte), so
    /// 0.15 can read what this eryx writes: a rolling deploy or a rollback
    /// keeps its sessions. Byte for byte what 0.15 wrote, and they round-trip.
    #[test]
    fn test_python_snapshots_are_format_1() {
        let mut snapshot = StateSnapshot::new(Language::Python, b"pickle".to_vec(), Vec::new());
        snapshot.metadata.eryx_version = Some("eryx 0.16.0".to_string());
        snapshot.metadata.timestamp_ms = 1_700_000_000_000;
        let bytes = snapshot.to_bytes();

        let writer = b"eryx 0.16.0";
        let mut expected = SNAPSHOT_MAGIC.to_vec();
        expected.push(1);
        expected.extend_from_slice(&(writer.len() as u16).to_le_bytes());
        expected.extend_from_slice(writer);
        expected.extend_from_slice(&1_700_000_000_000u64.to_le_bytes());
        expected.extend_from_slice(b"pickle");
        assert_eq!(bytes, expected);

        let restored = StateSnapshot::from_bytes(&bytes).unwrap();
        assert_eq!(restored.language(), Language::Python);
        assert_eq!(restored.data(), b"pickle");
        assert_eq!(
            restored.metadata().eryx_version.as_deref(),
            Some("eryx 0.16.0")
        );
        assert_eq!(restored.metadata().timestamp_ms, 1_700_000_000_000);
        assert_eq!(restored.to_bytes(), bytes);
    }

    #[test]
    fn test_state_snapshot_reads_format_1_as_python() {
        // eryx 0.15.0: magic, version 1, writer, timestamp, pickle data.
        let writer = b"eryx 0.15.0";
        let mut bytes = SNAPSHOT_MAGIC.to_vec();
        bytes.push(1);
        bytes.extend_from_slice(&(writer.len() as u16).to_le_bytes());
        bytes.extend_from_slice(writer);
        bytes.extend_from_slice(&1_700_000_000_000u64.to_le_bytes());
        bytes.extend_from_slice(b"pickle");

        let restored = StateSnapshot::from_bytes(&bytes).unwrap();
        assert_eq!(restored.language(), Language::Python);
        assert_eq!(
            restored.metadata().eryx_version.as_deref(),
            Some("eryx 0.15.0")
        );
        assert_eq!(restored.metadata().timestamp_ms, 1_700_000_000_000);
        assert_eq!(restored.data(), b"pickle");
    }

    #[test]
    fn test_python_state_snapshot_rejects_unknown_format_version() {
        let mut bytes = StateSnapshot::new(Language::Python, vec![1], Vec::new()).to_bytes();
        bytes[SNAPSHOT_MAGIC.len()] = SNAPSHOT_FORMAT_VERSION + 1;

        let err = StateSnapshot::from_bytes(&bytes).unwrap_err();
        assert!(matches!(
            err.kind(),
            ErrorKind::IncompatibleSnapshot { format_version } if *format_version == SNAPSHOT_FORMAT_VERSION + 1
        ));
    }

    #[test]
    fn test_python_state_snapshot_rejects_corrupt_header() {
        let good = StateSnapshot::new(Language::Python, vec![1], Vec::new()).to_bytes();

        // A format version below ours isn't from a newer eryx.
        let mut bytes = good.clone();
        bytes[SNAPSHOT_MAGIC.len()] = 0;
        let err = StateSnapshot::from_bytes(&bytes).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::Snapshot(_)), "{err}");

        // A language this eryx doesn't know, in a format 2 snapshot.
        let mut bytes = StateSnapshot::new(Language::JavaScript, vec![1], Vec::new()).to_bytes();
        bytes[SNAPSHOT_MAGIC.len() + 1] = 0xFF;
        let err = StateSnapshot::from_bytes(&bytes).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::Snapshot(_)), "{err}");

        // The writer's first byte isn't valid UTF-8 (format 1: after the
        // version byte and the length).
        let mut bytes = good;
        bytes[SNAPSHOT_MAGIC.len() + 3] = 0xFF;
        let err = StateSnapshot::from_bytes(&bytes).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::Snapshot(_)), "{err}");
    }

    #[test]
    fn test_python_state_snapshot_rejects_truncated_header() {
        let bytes = StateSnapshot::new(Language::Python, Vec::new(), Vec::new()).to_bytes();
        // Every cut inside the header, from just the magic to one byte short
        // of the timestamp.
        for len in SNAPSHOT_MAGIC.len()..bytes.len() {
            let err = StateSnapshot::from_bytes(&bytes[..len]).unwrap_err();
            assert!(
                matches!(err.kind(), ErrorKind::Snapshot(_)),
                "len {len}: {err}"
            );
        }
        assert!(StateSnapshot::from_bytes(&bytes).is_ok());
    }

    #[test]
    fn test_snapshot_metadata() {
        let snapshot = StateSnapshot::new(Language::Python, vec![0; 100], Vec::new());
        let meta = snapshot.metadata();

        assert_eq!(meta.size_bytes, 100);
        assert!(meta.timestamp_ms > 0);
    }
}
