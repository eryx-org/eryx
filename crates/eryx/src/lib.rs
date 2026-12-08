//! # Eryx
//!
//! A Python sandbox with async callbacks, powered by WebAssembly.
//!
//! ## Safety
//!
//! By default, this crate uses `#![forbid(unsafe_code)]` for maximum safety.
//! When the `embedded` or `preinit` features are enabled, this is relaxed to
//! `#![deny(unsafe_code)]` to allow unsafe wasmtime APIs needed for pre-compiled
//! component loading and CPU feature configuration (e.g., disabling AVX-512).
//!
//! Eryx executes Python code in a secure WebAssembly sandbox with:
//!
//! - **Async callback mechanism** - Callbacks are exposed as direct async functions (e.g., `await get_time()`)
//! - **Parallel execution** - Multiple callbacks can run concurrently via `asyncio.gather()`
//! - **Execution tracing** - Line-level progress reporting via `sys.settrace`
//! - **Introspection** - Python can discover available callbacks at runtime
//! - **Composable runtime libraries** - Pre-built APIs with Python wrappers and type stubs
//!
//! ## Quick Start
//!
//! ```rust,no_run
//! use eryx::Sandbox;
//!
//! # #[cfg(feature = "embedded")]
//! #[tokio::main]
//! async fn main() -> Result<(), eryx::Error> {
//!     // Use Sandbox::embedded() for zero-config setup (requires `embedded` feature)
//!     let sandbox = Sandbox::embedded().build()?;
//!
//!     let result = sandbox.execute("print('Hello from Python!')").await?;
//!
//!     println!("Output: {}", result.stdout_text());
//!     Ok(())
//! }
//! # #[cfg(not(feature = "embedded"))]
//! # fn main() {}
//! ```

// Safety lint configuration:
// - Default: forbid unsafe code entirely
// - With `embedded` feature: deny unsafe code, but allow it on specific items
//   that need wasmtime's unsafe deserialization APIs
// - With `preinit` feature: deny unsafe code, needed for cranelift CPU feature flags
//   during precompilation (e.g., disabling AVX-512 for portable builds)
// - With `env-pack` feature: deny unsafe code, to load the embedded bundler
#![cfg_attr(
    not(any(feature = "embedded", feature = "preinit", feature = "env-pack")),
    forbid(unsafe_code)
)]
#![cfg_attr(
    any(feature = "embedded", feature = "preinit", feature = "env-pack"),
    deny(unsafe_code)
)]
#![cfg_attr(docsrs, feature(doc_cfg))]

/// Define a method that is `pub` with the `unstable-internals` feature and
/// `pub(crate)` without it, for builder methods that take the plumbing types.
macro_rules! unstable_pub {
    ($(#[$meta:meta])* fn $name:ident $($rest:tt)*) => {
        $(#[$meta])*
        #[cfg(feature = "unstable-internals")]
        pub fn $name $($rest)*
        $(#[$meta])*
        #[cfg(not(feature = "unstable-internals"))]
        pub(crate) fn $name $($rest)*
    };
}

pub mod budget;
#[cfg(feature = "preinit")]
pub mod bundle;
pub mod cache;
mod callback;
#[cfg(feature = "unstable-internals")]
pub mod callback_handler;
#[cfg(not(feature = "unstable-internals"))]
mod callback_handler;
mod cancel;
mod command_callback;
#[cfg(feature = "embedded")]
pub mod embedded;
#[cfg(feature = "embedded-stdlib")]
pub mod embedded_stdlib;
#[cfg(feature = "environment")]
pub mod environment;
mod error;
mod fork_local;
pub mod language;
mod library;
pub mod net;
pub mod package;
pub mod pool;
mod process;
pub mod replay;
mod reserved;
mod sandbox;
mod schema;
pub mod secrets;
pub mod session;
mod trace;
mod warm;
mod wasm;

/// Pre-initialization support for capturing Python memory state.
///
/// Pre-initialization runs Python's init + imports during build time and
/// captures the memory state into the component. This provides ~25x speedup
/// by avoiding the ~450ms startup cost on each sandbox creation.
///
/// Works with or without native extensions - can pre-import stdlib modules only.
#[cfg(feature = "preinit")]
pub mod preinit {
    pub use eryx_runtime::linker::NativeExtension;
    pub use eryx_runtime::preinit::{
        CallbackDeclaration, PreInitOptions, pre_initialize, pre_initialize_javascript,
        pre_initialize_with_options,
    };

    /// The declaration the guest sees for `callback`, for
    /// [`PreInitOptions::callbacks`].
    ///
    /// Sandboxes created from a snapshot that baked this declaration and that
    /// register a callback with the same name, description and schema skip the
    /// per-instance callback setup.
    #[must_use]
    pub fn callback_declaration(callback: &dyn crate::Callback) -> CallbackDeclaration {
        CallbackDeclaration {
            name: callback.name().to_string(),
            description: callback.description().to_string(),
            parameters_schema_json: serde_json::to_string(&callback.parameters_schema())
                .unwrap_or_else(|_| "{}".to_string()),
        }
    }
}

pub use budget::{AlreadyInstalled, MemoryBudget};
pub use callback::{
    Callback, CallbackError, DynamicCallback, DynamicCallbackBuilder, NamespacedCallback,
    POSITIONAL_ARGS_KEY, PrefixCallback, PrefixHandler, TypedCallback, empty_schema,
};
pub use command_callback::{
    COMMAND_SCHEMA_KEY, CommandCallback, CommandHandler, CommandInput, CommandOutput,
    MAX_COMMAND_OUTPUT_BYTES, MAX_COMMAND_STDIN_BYTES, command_schema,
};
pub use error::{Error, ErrorKind};
pub use language::Language;
pub use library::RuntimeLibrary;
pub use net::{
    ChildNetwork, ChildProxy, ConnectionManager, Credential, DEFAULT_BLOCKED_NETWORKS, EgressProxy,
    HttpRule, IpNet, NetConfig, NetTraffic, Resolver, TcpError, TlsError, register_net_metrics,
};
pub use package::{ExtractedPackage, PackageFormat};
pub use pool::{PoolConfig, PoolError, PoolStats, PooledSandbox, SandboxPool};
pub use process::{
    Command, CommandImport, CommandInfo, CommandOptions, CommandOutcome, CommandOutcomeKind,
    CommandTally, ImportSupport, register_command_metrics,
};
pub use replay::{
    CallbackJournal, CallbackJournalEntry, CallbackOutcome, ReplayCallback, ReplayState,
    SuspendedCallback,
};
#[cfg(any(feature = "embedded", feature = "preinit"))]
pub use sandbox::PrecompiledArtifact;
pub use sandbox::{
    ExecuteOptions, ExecuteResult, ExecuteStats, ExecutionHandle, ReplayOutcome, ResourceLimits,
    Sandbox, SandboxBuilder, state,
};
pub use secrets::{
    FileScrubPolicy, OutputScrubPolicy, SecretConfig, scrub_placeholders, scrub_placeholders_bytes,
};
pub use session::{InProcessSession, Session, SessionExecutor, SnapshotMetadata, StateSnapshot};
#[cfg(feature = "unstable-vfs")]
pub use session::{VfsConfig, VolumeMount, VolumeSource};
pub use trace::{OutputHandler, TraceEvent, TraceEventKind, TraceHandler};

// Re-export precompilation utilities and internal types
#[cfg(feature = "unstable-internals")]
#[doc(hidden)]
pub use sandbox::{globals_preamble, language_preamble, working_dir_preamble};
#[cfg(feature = "unstable-internals")]
pub use wasm::{CallbackHostResult, CallbackRequest, NetRequest, OutputRequest, TraceRequest};
pub use wasm::{
    CpuFeatureLevel, ExecutionOutput, Executor, InstanceAllocator, STREAM_BYTES_LIMIT,
    SharedEngineConfig, configure_shared_engine,
};

/// Deprecated name for [`Executor`].
#[deprecated(
    since = "0.16.0",
    note = "renamed to `Executor` now that eryx runs more than one guest language"
)]
pub type PythonExecutor = Executor;

pub use session::renamed::*;

// Re-export schema types at top level for convenience
pub use schema::{JsonSchema, Schema};

pub use cancel::CancellationToken;

// Re-export the callback proc macro when the macros feature is enabled
#[cfg(feature = "macros")]
pub use eryx_macros::callback;

/// Virtual filesystem support for sandboxed file operations.
///
/// When the `unstable-vfs` feature is enabled, sandboxes can use an in-memory filesystem
/// that persists across executions. This is useful for:
///
/// - Allowing Python code to read/write files without host filesystem access
/// - Persisting files across multiple executions
/// - Testing file operations in isolation
///
/// Virtual filesystem types for sandboxed file I/O.
///
/// VFS is available on `SessionExecutor` for persistent file storage across
/// multiple executions within a session.
///
/// # Stability
///
/// This module, and everything else behind the `unstable-vfs` feature (the
/// volume and VFS-config APIs on the builders and [`SessionExecutor`]), is
/// **not covered by eryx's semver guarantees**. It re-exports types from
/// `eryx-vfs`, some of which wrap `wasmtime-wasi` types, and those change with
/// every wasmtime major release. Items here may change in any minor or patch
/// release. The `unstable-` prefix also keeps the feature out of
/// cargo-semver-checks' default feature set.
///
/// # Example
///
/// ```rust,ignore
/// use eryx::vfs::InMemoryStorage;
/// use std::sync::Arc;
///
/// let storage = Arc::new(InMemoryStorage::new());
/// let session = SessionExecutor::new_with_vfs(executor, &[], storage).await?;
///
/// session.execute("open('/data/test.txt', 'w').write('hello')").run().await?;
/// session.execute("print(open('/data/test.txt').read())").run().await?;  // prints "hello"
/// ```
#[cfg(feature = "unstable-vfs")]
pub mod vfs {
    pub use eryx_vfs::{
        ArcStorage, DEFAULT_MAX_BYTES, DEFAULT_MAX_OPEN_HOST_FILES, DirEntry, DirPerms,
        ENTRY_OVERHEAD_BYTES, FilePerms, GuestFs, GuestFsMount, GuestFsOptions, GuestFsUsage,
        InMemoryStorage, MAX_ENTRIES, Metadata, OverlayChange, OverlayStorage, ScrubbingStorage,
        SharedLimit, VfsCtx, VfsError, VfsFileScrubPolicy, VfsResult, VfsSecretConfig, VfsState,
        VfsStorage, VfsView, process_max_open_host_files, set_process_max_open_host_files,
    };
}
