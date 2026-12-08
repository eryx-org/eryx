//! Sandboxed Python execution environment.

use std::{
    collections::HashMap,
    marker::PhantomData,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::CancellationToken;
use tokio::sync::{mpsc, oneshot};

use crate::replay::{CallbackJournal, ReplayState, SuspendedCallback, wrap_callbacks};

#[cfg(feature = "native-extensions")]
use crate::cache::ComponentCache;

/// Marker types for compile-time builder state tracking.
///
/// These types are used with [`SandboxBuilder`] to ensure at compile time
/// that all required configuration is provided before building a sandbox.
pub mod state {
    /// Marker indicating a required component has not been configured.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct Needs;

    /// Marker indicating a required component has been configured.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct Has;
}

/// Try to automatically find the Python stdlib directory.
///
/// This function searches multiple locations in order:
/// 1. `ERYX_STDLIB` environment variable, then the older `ERYX_PYTHON_STDLIB`
/// 2. `./python-stdlib` (relative to current directory)
/// 3. `<exe_dir>/python-stdlib` (relative to executable)
/// 4. `<exe_dir>/../python-stdlib` (sibling of executable directory)
///
/// Returns `Some(path)` if a valid stdlib directory is found, `None` otherwise.
/// A valid stdlib directory must exist and contain an `encodings` subdirectory
/// (required for Python initialization).
fn find_stdlib() -> Option<PathBuf> {
    // Helper to validate a stdlib directory
    fn is_valid_stdlib(path: &std::path::Path) -> bool {
        path.is_dir() && path.join("encodings").is_dir()
    }

    // 1. Environment variable
    for var in ["ERYX_STDLIB", "ERYX_PYTHON_STDLIB"] {
        let Ok(path) = std::env::var(var) else {
            continue;
        };
        let path = PathBuf::from(path);
        if is_valid_stdlib(&path) {
            tracing::debug!(path = %path.display(), var, "Found Python stdlib via environment");
            return Some(path);
        }
        tracing::warn!(
            path = %path.display(),
            var,
            "stdlib environment variable is set but path is not a valid stdlib directory"
        );
    }

    // 2. Current directory
    let cwd_stdlib = PathBuf::from("python-stdlib");
    if is_valid_stdlib(&cwd_stdlib)
        && let Ok(abs_path) = cwd_stdlib.canonicalize()
    {
        tracing::debug!(path = %abs_path.display(), "Found Python stdlib in current directory");
        return Some(abs_path);
    }

    // 3. Relative to executable
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        // Try <exe_dir>/python-stdlib
        let exe_stdlib = exe_dir.join("python-stdlib");
        if is_valid_stdlib(&exe_stdlib) {
            tracing::debug!(path = %exe_stdlib.display(), "Found Python stdlib relative to executable");
            return Some(exe_stdlib);
        }

        // 4. Try <exe_dir>/../python-stdlib (common for installed binaries)
        let parent_stdlib = exe_dir.join("..").join("python-stdlib");
        if is_valid_stdlib(&parent_stdlib)
            && let Ok(abs_path) = parent_stdlib.canonicalize()
        {
            tracing::debug!(path = %abs_path.display(), "Found Python stdlib in parent of executable");
            return Some(abs_path);
        }
    }

    None
}
/// The Python stdlib to use when none was set explicitly: the embedded one.
#[cfg(feature = "embedded")]
fn default_python_stdlib() -> Result<PathBuf, Error> {
    Ok(crate::embedded::EmbeddedResources::get()?
        .stdlib_path
        .clone())
}

/// The Python stdlib to use when none was set explicitly: one found on disk.
#[cfg(not(feature = "embedded"))]
fn default_python_stdlib() -> Result<PathBuf, Error> {
    find_stdlib().ok_or_else(|| {
        ErrorKind::MissingStdlib {
            language: Language::Python,
        }
        .into()
    })
}

use crate::callback::Callback;
use crate::callback_handler::{
    run_callback_handler, run_net_handler, run_output_collector, run_trace_collector,
};
use crate::error::{Error, ErrorKind};
use crate::language::{GuestLanguage, JavaScript, Language, Python, Shell};
use crate::library::RuntimeLibrary;
use crate::net::{ConnectionManager, NetConfig};
use crate::process::Command;
use crate::trace::{OutputHandler, TraceEvent, TraceHandler};
use crate::wasm::{
    CallbackRequest, ExecutionOutput, Executor, NetRequest, OutputRequest, TraceRequest,
};

/// A sandboxed Python execution environment.
pub struct Sandbox {
    /// The Python WASM executor (wrapped in Arc for sharing with sessions).
    executor: Arc<Executor>,
    /// Registered callbacks that Python code can invoke (wrapped in Arc to avoid cloning the map on each execute).
    callbacks: Arc<HashMap<String, Arc<dyn Callback>>>,
    /// The namespace [`set_callbacks`](Self::set_callbacks) puts callbacks
    /// under, from [`SandboxBuilder::with_callback_namespace`].
    callback_namespace: Option<String>,
    /// Python preamble code injected before user code: the secrets'
    /// environment variables, then `library_preamble`.
    preamble: String,
    /// The libraries' preamble code.
    library_preamble: String,
    /// Combined type stubs from all libraries.
    type_stubs: String,
    /// Handler for execution trace events.
    trace_handler: Option<Arc<dyn TraceHandler>>,
    /// Whether trace events are collected in [`ExecuteResult::trace`].
    collect_trace: bool,
    /// Handler for streaming stdout output.
    output_handler: Option<Arc<dyn OutputHandler>>,
    /// Resource limits for execution.
    resource_limits: ResourceLimits,
    /// Network configuration for TLS connections.
    net_config: Option<NetConfig>,
    /// Secrets configuration (name -> SecretConfig).
    secrets: HashMap<String, crate::secrets::SecretConfig>,
    /// Environment variables from [`SandboxBuilder::with_env`].
    env: std::collections::BTreeMap<String, String>,
    /// Stdout scrubbing policy.
    scrub_stdout: crate::secrets::OutputScrubPolicy,
    /// Stderr scrubbing policy.
    scrub_stderr: crate::secrets::OutputScrubPolicy,
    /// Whether to scrub secret placeholders from the structured `result` (and
    /// `result_error`) channel. Defaults to `false`: unlike stdout/stderr, the
    /// result is a programmatic side channel, so scrubbing is opt-in.
    scrub_result: bool,
    /// File scrubbing policy for VFS integration.
    scrub_files: crate::secrets::FileScrubPolicy,
    /// Volume mounts: the built ones, then any added for this request.
    #[cfg(feature = "unstable-vfs")]
    volumes: Vec<crate::session::VolumeMount>,
    /// Per-request VFS storage override (set via pool's `with_vfs_storage`).
    /// When set, this replaces the default scrubbing storage in `execute()`.
    #[cfg(feature = "unstable-vfs")]
    vfs_storage: Option<std::sync::Arc<dyn eryx_vfs::VfsStorage>>,
    /// The per-request settings as built, restored by
    /// [`clear_per_request_state`](Self::clear_per_request_state).
    built: Arc<PerRequestSettings>,
}

/// The settings a [`PooledSandbox`](crate::PooledSandbox) may override per request.
struct PerRequestSettings {
    callbacks: Arc<HashMap<String, Arc<dyn Callback>>>,
    trace_handler: Option<Arc<dyn TraceHandler>>,
    output_handler: Option<Arc<dyn OutputHandler>>,
    resource_limits: ResourceLimits,
    net_config: Option<NetConfig>,
    secrets: HashMap<String, crate::secrets::SecretConfig>,
    preamble: String,
    #[cfg(feature = "unstable-vfs")]
    volumes: Vec<crate::session::VolumeMount>,
}

impl std::fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("Sandbox");
        debug
            .field(
                "callbacks",
                &format!("[{} callbacks]", self.callbacks.len()),
            )
            .field("preamble_len", &self.preamble.len())
            .field("type_stubs_len", &self.type_stubs.len())
            .field("has_trace_handler", &self.trace_handler.is_some())
            .field("collect_trace", &self.collect_trace)
            .field("has_output_handler", &self.output_handler.is_some())
            .field("resource_limits", &self.resource_limits)
            .field("has_net_config", &self.net_config.is_some());
        debug.finish_non_exhaustive()
    }
}

impl Sandbox {
    /// Create a sandbox builder.
    ///
    /// You must configure a runtime source before building.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let sandbox = Sandbox::builder()
    ///     .with_wasm_file("runtime-python.wasm")
    ///     .with_python_stdlib("/path/to/stdlib")
    ///     .build()?;
    /// ```
    ///
    /// Or use [`Sandbox::embedded()`] for zero-config setup when the `embedded`
    /// feature is enabled.
    #[must_use]
    pub fn builder() -> SandboxBuilder<Python, state::Needs> {
        SandboxBuilder::new()
    }

    /// Create a sandbox builder with embedded runtime and stdlib.
    ///
    /// This is the simplest way to create a sandbox - no configuration required.
    /// Only available when the `embedded` feature is enabled.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let sandbox = Sandbox::embedded()
    ///     .with_callback(MyCallback)
    ///     .build()?;
    /// ```
    #[cfg(feature = "embedded")]
    #[must_use]
    pub fn embedded() -> SandboxBuilder<Python, state::Has> {
        SandboxBuilder::new_embedded()
    }

    /// Execute Python code in the sandbox.
    ///
    /// If an `OutputHandler` was configured, stdout is streamed to it during execution.
    /// If a `TraceHandler` was configured, trace events are emitted during execution.
    ///
    /// Returns the final result including complete stdout and collected trace events.
    ///
    /// # Errors
    ///
    /// Returns an error if the Python code fails to execute or a resource limit is exceeded.
    pub async fn execute(&self, code: &str) -> Result<ExecuteResult, Error> {
        self.execute_with(code, &ExecuteOptions::default()).await
    }

    /// Execute code with per-call [`ExecuteOptions`]: narrowed shell
    /// commands, or a token that cancels it. [`execute`](Self::execute) is
    /// this with the defaults.
    ///
    /// # Errors
    ///
    /// As for [`execute`](Self::execute), and
    /// [`ErrorKind::Cancelled`] if the options' token is cancelled.
    pub async fn execute_with(
        &self,
        code: &str,
        options: &ExecuteOptions,
    ) -> Result<ExecuteResult, Error> {
        self.run_inner(code, None, options).await
    }

    /// Execute Python code with callback-result replay and journaling.
    ///
    /// This behaves like [`execute`](Self::execute) but additionally records a
    /// [`CallbackJournal`] of every callback invocation, and — if `journal` is
    /// `Some` — replays matching callbacks from it instead of invoking them
    /// live. See the [`replay`](crate::replay) module for the full model.
    ///
    /// The returned [`ReplayOutcome`] always carries the freshly-recorded
    /// journal, even when execution fails, so a later resubmission can replay
    /// everything that completed.
    ///
    /// Each call uses fresh replay state, so one sandbox can record, replay and
    /// resume different journals without being rebuilt.
    ///
    /// # Security
    ///
    /// Replayed journal entries are returned to Python verbatim — the callback
    /// is not re-executed. A crafted journal can therefore inject arbitrary
    /// values into the script. **Only replay journals produced by a trusted
    /// source** (e.g. a previous run of the same sandbox, or a journal verified
    /// via HMAC signature). See the [`replay`](crate::replay) module docs for
    /// details.
    ///
    /// Use [`execute_journaled`](Self::execute_journaled) when you need
    /// [`ExecuteOptions`].
    pub async fn execute_with_journal(
        &self,
        code: &str,
        journal: Option<CallbackJournal>,
    ) -> ReplayOutcome {
        self.execute_journaled(code, journal, &ExecuteOptions::default())
            .await
    }

    /// [`execute_with_journal`](Self::execute_with_journal) with per-call
    /// [`ExecuteOptions`]: use this one when you need options. The same
    /// security note applies: only replay journals from a trusted source.
    pub async fn execute_journaled(
        &self,
        code: &str,
        journal: Option<CallbackJournal>,
        options: &ExecuteOptions,
    ) -> ReplayOutcome {
        let state = ReplayState::shared(code, journal);
        let result = self
            .run_inner(code, Some(Arc::clone(&state)), options)
            .await;
        ReplayOutcome::from_state(&state, code, result)
    }

    /// Shared execution body for [`execute`](Self::execute),
    /// [`execute_with_journal`](Self::execute_with_journal) and
    /// [`execute_cancellable`](Self::execute_cancellable).
    ///
    /// When `replay_state` is `Some`, every registered callback is wrapped with
    /// a [`ReplayCallback`](crate::replay::ReplayCallback) sharing that state.
    #[tracing::instrument(
        skip(self, code, replay_state, options),
        fields(
            code_len = code.len(),
            callbacks = self.callbacks.len(),
            has_trace_handler = self.trace_handler.is_some(),
            replay = replay_state.is_some(),
            timeout = ?self.resource_limits.execution_timeout,
            fuel_limit = ?self.resource_limits.max_fuel,
        )
    )]
    async fn run_inner(
        &self,
        code: &str,
        replay_state: Option<Arc<Mutex<ReplayState>>>,
        options: &ExecuteOptions,
    ) -> Result<ExecuteResult, Error> {
        let start = Instant::now();

        // Create channel for callback requests
        let (callback_tx, callback_rx) = mpsc::channel::<CallbackRequest>(32);

        // Select callbacks: wrap each with a replay wrapper when journaling/replay
        // is enabled, otherwise use the registered callbacks directly.
        let active_callbacks: Arc<HashMap<String, Arc<dyn Callback>>> = match &replay_state {
            Some(state) => Arc::new(wrap_callbacks(&self.callbacks, state)),
            None => Arc::clone(&self.callbacks),
        };

        // Collect callbacks as a Vec for the executor
        let callbacks: Vec<Arc<dyn Callback>> = active_callbacks.values().cloned().collect();

        // Spawn task to handle callback requests concurrently (Arc clone is cheap)
        let callbacks_arc = Arc::clone(&active_callbacks);
        let resource_limits = self.resource_limits.clone();
        let secrets_arc = Arc::new(self.secrets.clone());
        let callback_secrets = Arc::clone(&secrets_arc);
        let callback_handler = tokio::spawn(async move {
            run_callback_handler(
                callback_rx,
                callbacks_arc,
                resource_limits,
                callback_secrets,
            )
            .await
        });

        // Spawn network handler if networking is enabled (first, so the
        // output can be scrubbed of the child proxies' passwords)
        let (net_tx, net_handler, child_net) = if let Some(ref config) = self.net_config {
            let (tx, rx) = mpsc::channel::<NetRequest>(32);
            // The execution's credentials first, so they win over the
            // sandbox's for a header both set.
            let credentials = (options.credentials.iter().cloned())
                .chain(self.executor.credentials().iter().map(|c| (**c).clone()));
            let manager = ConnectionManager::new(config.clone(), self.secrets.clone())
                .and_then(|manager| manager.with_credentials(credentials))
                .map_err(ErrorKind::Initialization)?;
            // Children draw on the guest's budget.
            let child_net = manager
                .child_network(self.executor.child_network().clone())
                .map_err(ErrorKind::Initialization)?;
            let handler = tokio::spawn(async move { run_net_handler(rx, manager).await });
            (Some(tx), Some(handler), child_net)
        } else {
            (None, None, None)
        };

        let scrub_secrets = self.scrub_secrets(
            &options.credentials,
            options.allowed_commands.as_deref(),
            &options.command_options,
            child_net.as_ref(),
        );
        let child_net = child_net.map(crate::process::ChildNet::new);
        // Create the trace channel and collector only when tracing is enabled.
        let tracing_enabled = self.tracing_enabled();
        let (trace_tx, trace_collector) = if tracing_enabled {
            let (trace_tx, trace_rx) = mpsc::unbounded_channel::<TraceRequest>();
            let trace_handler = self.trace_handler.clone();
            let collect_trace = self.collect_trace;
            let trace_secrets = scrub_secrets.clone();
            let trace_collector = tokio::spawn(async move {
                run_trace_collector(trace_rx, trace_handler, collect_trace, trace_secrets).await
            });
            (Some(trace_tx), Some(trace_collector))
        } else {
            (None, None)
        };

        // Spawn output collector for real-time streaming if handler is configured
        let (output_tx, output_handler_task) = if self.output_handler.is_some() {
            let (tx, rx) = mpsc::unbounded_channel::<OutputRequest>();
            let handler = self.output_handler.clone();
            let output_secrets = scrub_secrets.clone();
            let scrub_stdout = matches!(self.scrub_stdout, crate::secrets::OutputScrubPolicy::All);
            let scrub_stderr = matches!(self.scrub_stderr, crate::secrets::OutputScrubPolicy::All);
            let task = tokio::spawn(async move {
                run_output_collector(rx, handler, output_secrets, scrub_stdout, scrub_stderr).await
            });
            (Some(tx), Some(task))
        } else {
            (None, None)
        };

        // Execute the Python code using the builder API. A configured handler
        // always enables tracing, even if result collection was disabled.
        let command_tally = crate::process::CommandTally::default();
        let mut execute_builder = self
            .executor
            .execute(code)
            .with_preamble(self.preamble.as_str())
            .with_callbacks(&callbacks, callback_tx)
            .with_command_tally(command_tally.clone());
        if let Some(token) = &options.cancellation {
            execute_builder = execute_builder.with_cancellation(token.clone());
        }
        for (name, command_options) in &options.command_options {
            execute_builder = execute_builder.with_command_options(name, command_options.clone());
        }
        for credential in &options.credentials {
            execute_builder = execute_builder.with_credential(credential.clone());
        }
        if let Some(names) = &options.allowed_commands {
            execute_builder = execute_builder.with_allowed_commands(names.iter().cloned());
        }
        if let Some(trace_tx) = trace_tx {
            execute_builder = execute_builder.with_tracing(trace_tx);
        }

        // Add output streaming if handler is configured
        if let Some(tx) = output_tx {
            execute_builder = execute_builder.with_output_streaming(tx);
        }

        // Add network channel if networking is enabled
        if let Some(tx) = net_tx {
            execute_builder = execute_builder.with_network(tx);
        }
        if let Some(net) = child_net {
            execute_builder = execute_builder.with_child_network(net);
        }

        // Add VFS storage — use per-request override if set, otherwise create
        // a scrubbing storage from the sandbox's secrets configuration.
        #[cfg(feature = "unstable-vfs")]
        {
            let vfs_storage = if let Some(ref storage) = self.vfs_storage {
                eryx_vfs::ArcStorage::new(Arc::clone(storage))
            } else {
                let vfs_secrets = self
                    .secrets
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            eryx_vfs::VfsSecretConfig {
                                placeholder: v.placeholder.clone(),
                            },
                        )
                    })
                    .collect();
                let vfs_policy = match &self.scrub_files {
                    crate::secrets::FileScrubPolicy::All => eryx_vfs::VfsFileScrubPolicy::All,
                    crate::secrets::FileScrubPolicy::None => eryx_vfs::VfsFileScrubPolicy::None,
                    crate::secrets::FileScrubPolicy::Except(paths) => {
                        eryx_vfs::VfsFileScrubPolicy::Except(paths.clone())
                    }
                    crate::secrets::FileScrubPolicy::Only(paths) => {
                        eryx_vfs::VfsFileScrubPolicy::Only(paths.clone())
                    }
                };
                let scrubbing_storage = eryx_vfs::ScrubbingStorage::new(
                    crate::session::executor::VfsLimits::of(&self.resource_limits).storage(),
                    vfs_secrets,
                    vfs_policy,
                );
                eryx_vfs::ArcStorage::new(std::sync::Arc::new(scrubbing_storage))
            };
            execute_builder = execute_builder.with_vfs_storage(vfs_storage);
        }

        // Add volume mounts if configured
        #[cfg(feature = "unstable-vfs")]
        if !self.volumes.is_empty() {
            execute_builder = execute_builder.with_volumes(self.volumes.clone());
        }
        #[cfg(feature = "unstable-vfs")]
        {
            execute_builder =
                execute_builder.with_max_open_host_files(self.resource_limits.max_open_host_files);
        }
        // Without `unstable-vfs`, the quota still bounds the shell's /tmp.
        #[cfg(all(feature = "shell", not(feature = "unstable-vfs")))]
        {
            execute_builder = execute_builder.with_vfs_limits(
                crate::session::executor::VfsLimits::of(&self.resource_limits),
            );
        }
        execute_builder = execute_builder
            .with_max_child_host_bytes(self.resource_limits.max_child_host_bytes)
            .with_max_child_memory_bytes(self.resource_limits.max_child_memory_bytes)
            .with_max_child_spawn_wait(self.resource_limits.max_child_spawn_wait);

        // Add memory limit if configured
        if let Some(limit) = self.resource_limits.max_memory_bytes {
            execute_builder = execute_builder.with_memory_limit(limit);
        }

        // Add timeout if configured
        if let Some(timeout) = self.resource_limits.execution_timeout {
            execute_builder = execute_builder.with_timeout(timeout);
        }

        // Add fuel limit if configured
        if let Some(fuel) = self.resource_limits.max_fuel {
            execute_builder = execute_builder.with_fuel_limit(fuel);
        }

        let execution_result = execute_builder.run().await;

        // Wait for the handler tasks to complete
        // The callback channel is closed when execute_future completes (callback_tx dropped)
        let callback_invocations = callback_handler.await;
        let trace_events = match trace_collector {
            Some(trace_collector) => trace_collector.await,
            None => Ok(Vec::new()),
        };

        // Network handler completes when its channel is dropped (execute_builder dropped)
        let net_result = match net_handler {
            Some(handler) => handler.await,
            None => Ok(crate::net::NetTraffic::default()),
        };

        // Output handler completes when its channel is dropped (execute_builder dropped)
        let output_result = match output_handler_task {
            Some(handler) => handler.await,
            None => Ok(()),
        };

        // A handler task only fails by panicking (e.g. in a user callback or
        // handler), which loses callback results, trace events or output.
        let callback_invocations =
            callback_invocations.map_err(|e| handler_task_failed("callback handler", &e))?;
        let trace_events = trace_events.map_err(|e| handler_task_failed("trace collector", &e))?;
        let traffic = net_result.map_err(|e| handler_task_failed("network handler", &e))?;
        output_result.map_err(|e| handler_task_failed("output handler", &e))?;

        let duration = start.elapsed();

        match execution_result {
            Ok(output) => {
                let output = self.scrub_output(output, &scrub_secrets);
                tracing::info!(
                    duration_ms = duration.as_millis() as u64,
                    callback_invocations,
                    peak_memory_bytes = output.peak_memory_bytes,
                    fuel_consumed = ?output.fuel_consumed,
                    "Sandbox execution completed"
                );

                Ok(ExecuteResult {
                    stdout: output.stdout,
                    stderr: output.stderr,
                    trace: trace_events,
                    result: output.result,
                    result_error: output.result_error,
                    state_was_reset: false,
                    stream_truncated: output.stream_truncated,
                    stats: ExecuteStats {
                        duration,
                        callback_invocations,
                        peak_memory_bytes: Some(output.peak_memory_bytes),
                        fuel_consumed: output.fuel_consumed,
                        network_bytes_sent: traffic.sent,
                        network_bytes_received: traffic.received,
                        command_outcomes: command_tally.outcomes(),
                    },
                })
            }
            Err(error) => {
                // The executor can't see the callbacks or the whole run's duration.
                let error = match error.stats().cloned() {
                    Some(stats) => error.with_stats(ExecuteStats {
                        duration,
                        callback_invocations,
                        network_bytes_sent: traffic.sent,
                        network_bytes_received: traffic.received,
                        command_outcomes: command_tally.outcomes(),
                        ..stats
                    }),
                    None => error,
                };
                Err(self.scrub_error(error, &scrub_secrets))
            }
        }
    }

    /// Get combined type stubs for all loaded libraries.
    /// Useful for including in LLM context windows.
    #[must_use]
    pub fn type_stubs(&self) -> &str {
        &self.type_stubs
    }

    /// Get a reference to the registered callbacks.
    #[must_use]
    pub fn callbacks(&self) -> &HashMap<String, Arc<dyn Callback>> {
        &self.callbacks
    }

    /// Get the callbacks as an Arc for efficient sharing.
    ///
    /// This is more efficient than `callbacks().clone()` when you need to
    /// move callbacks into a spawned task, as it only clones the Arc pointer.
    #[must_use]
    pub(crate) fn callbacks_arc(&self) -> Arc<HashMap<String, Arc<dyn Callback>>> {
        Arc::clone(&self.callbacks)
    }

    /// Get the Python preamble code.
    #[must_use]
    pub fn preamble(&self) -> &str {
        &self.preamble
    }

    /// Get a reference to the trace handler.
    #[must_use]
    pub fn trace_handler(&self) -> &Option<Arc<dyn TraceHandler>> {
        &self.trace_handler
    }

    /// Whether execution tracing is required for result collection or a handler.
    #[must_use]
    pub(crate) fn tracing_enabled(&self) -> bool {
        self.collect_trace || self.trace_handler.is_some()
    }

    /// Whether trace events should be retained in [`ExecuteResult::trace`].
    #[must_use]
    pub(crate) const fn trace_collection_enabled(&self) -> bool {
        self.collect_trace
    }

    /// Get a reference to the output handler.
    #[must_use]
    pub fn output_handler(&self) -> &Option<Arc<dyn OutputHandler>> {
        &self.output_handler
    }

    /// Get a reference to the resource limits.
    #[must_use]
    pub fn resource_limits(&self) -> &ResourceLimits {
        &self.resource_limits
    }

    /// Get a reference to the secrets configuration.
    #[must_use]
    pub(crate) fn secrets(&self) -> &HashMap<String, crate::secrets::SecretConfig> {
        &self.secrets
    }

    /// The network policy, if networking is enabled.
    #[must_use]
    pub(crate) fn net_config(&self) -> Option<&NetConfig> {
        self.net_config.as_ref()
    }

    /// Whether stdout should be scrubbed of secret placeholders.
    #[must_use]
    pub(crate) fn scrub_stdout(&self) -> bool {
        matches!(self.scrub_stdout, crate::secrets::OutputScrubPolicy::All)
    }

    /// Whether stderr should be scrubbed of secret placeholders.
    #[must_use]
    pub(crate) fn scrub_stderr(&self) -> bool {
        matches!(self.scrub_stderr, crate::secrets::OutputScrubPolicy::All)
    }

    /// What an execution's output and traces are scrubbed of: the secrets'
    /// placeholders, the values of the credentials its children get (the
    /// sandbox's and `extra`, the execution's own), in case one gets there
    /// some way the proxy's response masking misses, and the passwords of
    /// the proxies holding them (from `child_net`, the execution's): just
    /// those of the commands the execution (`allowed`, `command_options`)
    /// may give a credential to.
    pub(crate) fn scrub_secrets(
        &self,
        extra: &[crate::net::Credential],
        allowed: Option<&[String]>,
        command_options: &HashMap<String, crate::process::CommandOptions>,
        child_net: Option<&crate::net::ChildNetPolicy>,
    ) -> HashMap<String, crate::secrets::SecretConfig> {
        self.executor
            .scrub_secrets(&self.secrets, extra, allowed, command_options, child_net)
    }

    /// Scrub `secrets` (from [`Self::scrub_secrets`]) from an execution's
    /// output per the configured policies.
    pub(crate) fn scrub_output(
        &self,
        mut output: ExecutionOutput,
        secrets: &HashMap<String, crate::secrets::SecretConfig>,
    ) -> ExecutionOutput {
        use crate::secrets::{scrub_placeholders, scrub_placeholders_bytes};
        if self.scrub_stdout() {
            output.stdout = scrub_placeholders_bytes(&output.stdout, secrets);
        }
        if self.scrub_stderr() {
            output.stderr = scrub_placeholders_bytes(&output.stderr, secrets);
        }
        // The structured result is an output channel too, but scrubbing is
        // opt-in (it's a programmatic side channel). When enabled, scrub both
        // the result and its error message.
        if self.scrub_result {
            output.result = output.result.map(|r| scrub_placeholders(&r, secrets));
            output.result_error = output.result_error.map(|e| scrub_placeholders(&e, secrets));
        }
        output
    }

    /// Scrub secret placeholders from a script failure's message (for Python,
    /// the traceback the guest would otherwise print to stderr), and from the
    /// output captured with it.
    pub(crate) fn scrub_error(
        &self,
        mut error: Error,
        secrets: &HashMap<String, crate::secrets::SecretConfig>,
    ) -> Error {
        if let ErrorKind::ScriptFailed {
            message,
            stdout,
            stderr,
            ..
        } = error.kind_mut()
        {
            use crate::secrets::{scrub_placeholders, scrub_placeholders_bytes};
            if self.scrub_stderr() {
                *message = scrub_placeholders(message, secrets);
                *stderr = scrub_placeholders_bytes(stderr, secrets);
            }
            if self.scrub_stdout() {
                *stdout = scrub_placeholders_bytes(stdout, secrets);
            }
        }
        error
    }

    /// Get a reference to the Python executor.
    ///
    /// This allows creating a `SessionExecutor` from a pooled sandbox,
    /// enabling state persistence between executions.
    ///
    /// The executor carries the child-network setting but not the sandbox's
    /// network ([`with_network`](SandboxBuilder::with_network)) or secrets,
    /// which are needed to give its children a network. A `SessionExecutor`
    /// made from it has no network, and its children none; use
    /// [`InProcessSession`](crate::InProcessSession) for a session that does.
    #[must_use]
    pub fn executor(&self) -> Arc<Executor> {
        self.executor.clone()
    }

    /// Set the registered callbacks (replacing any existing ones).
    ///
    /// Used by the pool to configure per-request callbacks on a reused sandbox.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::Initialization`] naming the callback if two share a
    /// name, or if one collides with a name the guest uses itself (a
    /// JavaScript global, a Python builtin, a shell builtin or command);
    /// the existing callbacks are left unchanged. A sandbox built with
    /// [`with_callback_namespace`](SandboxBuilder::with_callback_namespace)
    /// puts these under the namespace too.
    pub fn set_callbacks(&mut self, callbacks: Vec<Box<dyn Callback>>) -> Result<(), Error> {
        let mut map = HashMap::new();
        let mut duplicate = None;
        for callback in callbacks {
            let callback: Arc<dyn Callback> = Arc::from(callback);
            let callback = match &self.callback_namespace {
                Some(ns) => Arc::new(crate::callback::NamespacedCallback::new(ns, callback)?),
                None => callback,
            };
            insert_callback(&mut map, &mut duplicate, callback);
        }
        check_duplicate_callback(duplicate)?;
        crate::reserved::check(
            self.executor.language(),
            map.keys().map(String::as_str),
            commands_not_replaced(&map, self.executor.commands().registered_names()),
        )?;
        self.callbacks = Arc::new(map);
        Ok(())
    }

    /// Set the trace handler for execution events.
    ///
    /// Used by the pool to configure per-request tracing on a reused sandbox.
    pub(crate) fn set_trace_handler(&mut self, handler: impl TraceHandler + 'static) {
        self.trace_handler = Some(Arc::new(handler));
    }

    /// Set the output handler for streaming stdout/stderr.
    ///
    /// Used by the pool to configure per-request output streaming on a reused sandbox.
    pub fn set_output_handler(&mut self, handler: impl OutputHandler + 'static) {
        self.output_handler = Some(Arc::new(handler));
    }

    /// Set resource limits for execution.
    ///
    /// Used by the pool to configure per-request limits on a reused sandbox.
    pub fn set_resource_limits(&mut self, limits: ResourceLimits) {
        self.resource_limits = limits;
    }

    /// Set the network configuration and secrets, replacing those the
    /// sandbox was built with.
    ///
    /// Used by the pool to configure per-request networking on a reused
    /// sandbox. The secrets' placeholders are set in `os.environ` (or, in
    /// JavaScript, `process.env`) from the next execution, as with
    /// [`SandboxBuilder::with_secret`].
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::Initialization`] if `config` is invalid, a secret
    /// has no host it could be sent to, placeholders overlap, or a secret has
    /// the name of one of the sandbox's
    /// [environment variables](SandboxBuilder::with_env), as
    /// [`SandboxBuilder::build`] does; the sandbox is left unchanged.
    pub fn set_network(
        &mut self,
        config: NetConfig,
        secrets: HashMap<String, crate::secrets::SecretConfig>,
    ) -> Result<(), Error> {
        config.validate().map_err(ErrorKind::Initialization)?;
        config
            .check_secret_hosts(&secrets)
            .map_err(ErrorKind::Initialization)?;
        crate::secrets::check_placeholders(&secrets).map_err(ErrorKind::Initialization)?;
        self.preamble = language_preamble(
            self.executor.language(),
            &secrets,
            &self.env,
            &self.library_preamble,
        )?;
        self.net_config = Some(config);
        self.secrets = secrets;
        Ok(())
    }

    /// Set VFS storage for this request.
    ///
    /// When set, this replaces the default scrubbing storage created in
    /// `execute()`, and an [`InProcessSession`](crate::session::InProcessSession)
    /// created from the sandbox uses it instead of its own, so the caller can
    /// restore and snapshot the files. The caller's storage keeps its own size
    /// limit. A pool clears it when the sandbox goes back; on a pooled sandbox
    /// use `PooledSandbox::with_vfs_storage`.
    #[cfg(feature = "unstable-vfs")]
    pub fn set_vfs_storage(&mut self, storage: std::sync::Arc<dyn eryx_vfs::VfsStorage>) {
        self.vfs_storage = Some(storage);
    }

    /// Mount a volume for this request, alongside the ones the sandbox was
    /// built with, in executions and in an
    /// [`InProcessSession`](crate::session::InProcessSession) created from the
    /// sandbox. A pool removes it when the sandbox goes back; on a pooled
    /// sandbox use `PooledSandbox::with_volume`.
    ///
    /// Executions fail with [`ErrorKind::Initialization`] if two mounts share
    /// a guest path.
    #[cfg(feature = "unstable-vfs")]
    pub fn add_volume(&mut self, volume: crate::session::VolumeMount) {
        self.volumes.push(volume);
    }

    /// The sandbox's volumes, including any added for this request.
    #[cfg(feature = "unstable-vfs")]
    pub(crate) fn volumes(&self) -> &[crate::session::VolumeMount] {
        &self.volumes
    }

    /// The VFS storage set for this request, if any.
    #[cfg(feature = "unstable-vfs")]
    pub(crate) fn vfs_storage(&self) -> Option<&std::sync::Arc<dyn eryx_vfs::VfsStorage>> {
        self.vfs_storage.as_ref()
    }

    /// Clear per-request state so the sandbox can be returned to the pool.
    ///
    /// Restores the callbacks, handlers and resource limits the sandbox was
    /// built with, while preserving the executor and other long-lived state.
    pub(crate) fn clear_per_request_state(&mut self) {
        self.callbacks = Arc::clone(&self.built.callbacks);
        self.trace_handler.clone_from(&self.built.trace_handler);
        self.output_handler.clone_from(&self.built.output_handler);
        self.resource_limits.clone_from(&self.built.resource_limits);
        self.net_config.clone_from(&self.built.net_config);
        self.secrets.clone_from(&self.built.secrets);
        self.preamble.clone_from(&self.built.preamble);
        #[cfg(feature = "unstable-vfs")]
        {
            self.vfs_storage = None;
            self.volumes.clone_from(&self.built.volumes);
        }
    }

    /// Execute Python code with cancellation support.
    ///
    /// Returns an [`ExecutionHandle`] that can be used to cancel the execution
    /// or wait for its completion. The execution runs on a spawned task, so
    /// this must be called from within a Tokio runtime. Dropping the handle
    /// before the execution finishes cancels it.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let handle = sandbox.execute_cancellable("while True: pass");
    ///
    /// // Cancel after 5 seconds from another task
    /// let cancel_token = handle.cancellation_token();
    /// tokio::spawn(async move {
    ///     tokio::time::sleep(Duration::from_secs(5)).await;
    ///     cancel_token.cancel();
    /// });
    ///
    /// // Wait for result
    /// match handle.wait().await.map_err(Error::into_kind) {
    ///     Ok(result) => println!("Completed: {}", result.stdout_text()),
    ///     Err(ErrorKind::Cancelled) => println!("Cancelled"),
    ///     Err(e) => println!("Error: {e}"),
    /// }
    /// ```
    #[tracing::instrument(
        skip(self, code),
        fields(code_len = code.len())
    )]
    pub fn execute_cancellable(&self, code: &str) -> ExecutionHandle {
        let cancel_token = CancellationToken::new();
        let (result_tx, result_rx) = oneshot::channel();

        let finished = Arc::new(AtomicBool::new(false));

        let sandbox = self.clone();
        let code = code.to_string();
        let token = cancel_token.clone();
        let task_finished = Arc::clone(&finished);

        tokio::spawn(async move {
            let options = ExecuteOptions::new().with_cancellation(token);
            let result = sandbox.execute_with(&code, &options).await;
            task_finished.store(true, Ordering::Release);
            // Send result back (ignore error if receiver dropped)
            let _ = result_tx.send(result);
        });

        ExecutionHandle {
            cancel_token,
            finished,
            result: result_rx,
        }
    }
}

/// A copy sharing the compiled runtime, callbacks and handlers, so a clone is
/// cheap, and an execution can run on a spawned task. Executions of a sandbox
/// and of its clones are independent, as executions of one sandbox are.
///
/// A clone of a [`SandboxPool`](crate::pool::SandboxPool) lease doesn't
/// belong to the pool: it keeps that lease's callbacks, secrets and network
/// config after the lease goes back, and isn't reset or reused with it.
impl Clone for Sandbox {
    fn clone(&self) -> Self {
        Self {
            executor: Arc::clone(&self.executor),
            callbacks: Arc::clone(&self.callbacks),
            callback_namespace: self.callback_namespace.clone(),
            preamble: self.preamble.clone(),
            library_preamble: self.library_preamble.clone(),
            type_stubs: self.type_stubs.clone(),
            trace_handler: self.trace_handler.clone(),
            collect_trace: self.collect_trace,
            output_handler: self.output_handler.clone(),
            resource_limits: self.resource_limits.clone(),
            net_config: self.net_config.clone(),
            secrets: self.secrets.clone(),
            env: self.env.clone(),
            scrub_stdout: self.scrub_stdout.clone(),
            scrub_stderr: self.scrub_stderr.clone(),
            scrub_result: self.scrub_result,
            scrub_files: self.scrub_files.clone(),
            #[cfg(feature = "unstable-vfs")]
            volumes: self.volumes.clone(),
            #[cfg(feature = "unstable-vfs")]
            vfs_storage: self.vfs_storage.clone(),
            built: Arc::clone(&self.built),
        }
    }
}

unstable_pub! {
/// The code the guest runs before each execution, setting each secret's
/// placeholder and each of `env`'s variables: `full_preamble` for Python,
/// `process.env` (as [`crate::secrets::javascript_preamble`] does) for
/// JavaScript, and for the shell an `export` of each, which its child
/// commands inherit (the child proxy substitutes the placeholders). Library
/// preambles are Python.
///
/// # Errors
///
/// A library preamble for another language, a secret name the shell can't
/// export, or an `env` [`check_env`] refuses.
#[doc(hidden)]
fn language_preamble(
    language: Language,
    secrets: &HashMap<String, crate::secrets::SecretConfig>,
    env: &std::collections::BTreeMap<String, String>,
    library_preamble: &str,
) -> Result<String, Error> {
    let unsupported = |message: String| Err(ErrorKind::Initialization(message).into());
    check_env(env, secrets)?;
    // No name is both a secret and in `env`, as `check_env` made sure.
    let mut vars: std::collections::BTreeMap<&str, &str> = env
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    vars.extend(
        secrets
            .iter()
            .map(|(name, secret)| (name.as_str(), secret.placeholder())),
    );
    match language {
        Language::Python => Ok(full_preamble(&vars, library_preamble)),
        _ if !library_preamble.is_empty() => unsupported(format!(
            "library preambles are only supported for Python, not {language}"
        )),
        Language::JavaScript => Ok(crate::secrets::process_env_preamble(&vars)),
        Language::Shell => shell_preamble(secrets, &vars),
    }
}
}

/// The code that starts `language`'s guest in `dir`: its working directory
/// and `PWD`, to run before the rest of the preamble. For Python,
/// `os.chdir`; for the shell, `cd`, which its child commands inherit, and
/// which ends the run if it fails (the shell guest fails a run whose
/// preamble exits). Whether `dir` exists is only known in the guest, where
/// mounts are served, so a missing directory fails the run, not this.
///
/// # Errors
///
/// `dir` isn't absolute, has an empty, `.` or `..` component or a NUL byte,
/// or `language` is JavaScript, whose code has no working directory to set.
#[cfg(feature = "unstable-internals")]
#[doc(hidden)]
pub fn working_dir_preamble(language: Language, dir: &str) -> Result<String, Error> {
    let invalid = |message: String| Err(ErrorKind::Initialization(message).into());
    let Some(rest) = dir.strip_prefix('/') else {
        return invalid(format!("working_dir {dir:?} must be an absolute path"));
    };
    if dir.contains('\0')
        || (!rest.is_empty() && rest.split('/').any(|c| matches!(c, "" | "." | "..")))
    {
        return invalid(format!(
            "working_dir {dir:?} must be a normal absolute path: no empty, `.` or `..` \
             components, no trailing slash and no NUL byte"
        ));
    }
    match language {
        Language::Python => {
            let dir = python_str_literal(dir);
            // `__import__`, not `import os`: the preamble runs in the code's
            // globals, and shouldn't leave an `os` there.
            Ok(format!(
                "__import__('os').chdir({dir})\n__import__('os').environ['PWD'] = {dir}\n"
            ))
        }
        Language::Shell => {
            let dir = dir.replace('\'', "'\\''");
            Ok(format!("cd -- '{dir}' || exit 1\n"))
        }
        Language::JavaScript => invalid(
            "working_dir is only supported for Python and the shell, not JavaScript".to_owned(),
        ),
    }
}

/// Check the environment variables given with secrets `secrets`: each name
/// matches `[A-Za-z_][A-Za-z0-9_]*`, so every guest can set it (the shell
/// can't export other names), and isn't one the sandbox sets itself, which
/// the guest relies on, one the shell manages ([`SHELL_MANAGED_ENV`] and
/// `BASH*`), which it couldn't set, or a secret's, whose placeholder it
/// would replace;
/// and no value has a NUL byte, which no guest's environment can hold.
/// The same names are refused for every language, so a request's
/// environment means the same whichever runs it.
fn check_env(
    env: &std::collections::BTreeMap<String, String>,
    secrets: &HashMap<String, crate::secrets::SecretConfig>,
) -> Result<(), Error> {
    let invalid = |message: String| Err(ErrorKind::Initialization(message).into());
    for (name, value) in env {
        if !is_identifier(name) {
            return invalid(format!(
                "invalid environment variable name {name:?}: must match [A-Za-z_][A-Za-z0-9_]*"
            ));
        }
        if crate::wasm::SHELL_ENV.iter().any(|(set, _)| set == name) {
            return invalid(format!(
                "environment variable {name} is set by the sandbox itself, so it can't be given"
            ));
        }
        if name.starts_with("BASH") || SHELL_MANAGED_ENV.contains(&name.as_str()) {
            return invalid(format!(
                "environment variable {name} is managed by the shell, so it can't be given"
            ));
        }
        if secrets.contains_key(name) {
            return invalid(format!(
                "environment variable {name} collides with the secret {name}; \
                 give one of them another name"
            ));
        }
        if value.contains('\0') {
            return invalid(format!(
                "the value of environment variable {name} contains a NUL byte"
            ));
        }
    }
    Ok(())
}

/// Variables the shell (brush) manages itself, besides its `BASH*` ones:
/// readonly or computed on each read, so an `export` of them fails or is
/// ignored, and the preamble's status isn't checked. [`check_env`] refuses
/// them, and the `BASH` prefix (`BASHOPTS`, `BASH_ENV`, `BASH_FUNC_*`...).
const SHELL_MANAGED_ENV: &[&str] = &[
    "DIRSTACK",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "EUID",
    "FUNCNAME",
    "GROUPS",
    "HISTCMD",
    "LINENO",
    "PIPESTATUS",
    "PPID",
    "RANDOM",
    "SECONDS",
    "SHELLOPTS",
    "SRANDOM",
    "UID",
];

/// Whether `name` matches `[A-Za-z_][A-Za-z0-9_]*`.
fn is_identifier(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The code that makes each top-level key of `globals`, a JSON object, a
/// global in `language`'s guest, to run after the language's preamble.
/// Empty `globals` means none. The JSON goes to the guest's own parser as
/// given, so numbers too big for `serde_json` keep their exact value.
/// In JavaScript each key is assigned by name, so it replaces a `let` of
/// the same name from restored state.
///
/// # Errors
///
/// `globals` isn't a JSON object, the guest is the shell, or a key isn't an
/// identifier, is a keyword, is a name the guest uses itself (a Python
/// dunder, or one [`crate::reserved`] lists) or is the name one of `callbacks` is
/// installed under, which the global would replace.
#[cfg(feature = "unstable-internals")]
#[doc(hidden)]
pub fn globals_preamble<'a>(
    language: Language,
    globals: &str,
    callbacks: impl IntoIterator<Item = &'a str>,
) -> Result<String, Error> {
    let invalid = |message: String| Err(ErrorKind::Initialization(message).into());
    if globals.is_empty() {
        return Ok(String::new());
    }
    // Only the keys are read: values are skipped unparsed, so a number
    // serde_json couldn't represent still reaches the guest's parser.
    let object: std::collections::BTreeMap<String, serde::de::IgnoredAny> =
        match serde_json::from_str(globals) {
            Ok(object) => object,
            Err(e) => return invalid(format!("globals must be a JSON object: {e}")),
        };
    if language == Language::Shell {
        return invalid("globals are only supported for Python and JavaScript, not shell".into());
    }
    let callbacks: Vec<&str> = callbacks
        .into_iter()
        .map(|name| crate::reserved::installed_as(language, name))
        .collect();
    for name in object.keys() {
        if !is_identifier(name) {
            return invalid(format!(
                "invalid global name {name:?}: must match [A-Za-z_][A-Za-z0-9_]*"
            ));
        }
        let keywords = match language {
            Language::JavaScript => JAVASCRIPT_KEYWORDS,
            _ => PYTHON_KEYWORDS,
        };
        if keywords.contains(&name.as_str()) {
            return invalid(format!(
                "global '{name}' is a {language} keyword, which code can't refer to by name; \
                 give it another name"
            ));
        }
        if let Some(what) = crate::reserved::guest_name(language, name) {
            return invalid(format!(
                "global '{name}' collides with {what} '{name}'; give it another name"
            ));
        }
        if language == Language::Python && name.starts_with("__") && name.ends_with("__") {
            return invalid(format!(
                "global '{name}' is a dunder name, which Python keeps for itself; give it another name"
            ));
        }
        if callbacks.contains(&name.as_str()) {
            return invalid(format!(
                "global '{name}' collides with the callback '{name}', which it would replace; \
                 give one of them another name"
            ));
        }
    }
    let literal = python_str_literal(globals);
    Ok(match language {
        // Assigned by name rather than set on `globalThis`, so a `let` that
        // restored state declared takes the new value instead of hiding it;
        // a restored `const` makes the execution fail. In a `Function` body,
        // which is sloppy even though the preamble isn't, so an undeclared
        // name becomes a global. `$` can't be in a key, so `$eryx` can't
        // clash with one.
        Language::JavaScript => {
            let body: String = object
                .keys()
                .map(|name| format!("{name} = $eryx.{name};"))
                .collect();
            let body = python_str_literal(&body);
            format!("new Function('$eryx', {body})(JSON.parse({literal}));\n")
        }
        _ => format!("globals().update(__import__('json').loads({literal}))\n"),
    })
}

/// Reserved words, which can't be a JavaScript variable's name.
#[cfg(feature = "unstable-internals")]
const JAVASCRIPT_KEYWORDS: &[&str] = &[
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

/// Python's keywords (`keyword.kwlist`), which can't be a variable's name.
#[cfg(feature = "unstable-internals")]
const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// `export NAME='value'` for each of `vars` (the secrets' placeholders and
/// the environment variables), in name order, with any `'` in the value
/// escaped: inside single quotes nothing else is special, newlines included.
/// A secret name that isn't a shell variable name is refused.
fn shell_preamble(
    secrets: &HashMap<String, crate::secrets::SecretConfig>,
    vars: &std::collections::BTreeMap<&str, &str>,
) -> Result<String, Error> {
    if let Some(name) = secrets.keys().find(|name| !is_identifier(name)) {
        return Err(ErrorKind::Initialization(format!(
            "secret {name:?} can't be exported to the shell: not a shell variable name"
        ))
        .into());
    }
    let mut preamble = String::new();
    for (name, value) in vars {
        let value = value.replace('\'', "'\\''");
        preamble.push_str(&format!("export {name}='{value}'\n"));
    }
    Ok(preamble)
}

/// The preamble setting each of `vars` (the secrets' placeholders and the
/// environment variables) in `os.environ`, followed by `library_preamble`.
///
/// The preinitialized runtime snapshots `os.environ`, so WASI env vars set per
/// execution would not show up. JSON string literals are valid Python string
/// literals, unlike Rust's `{:?}` escapes (`\u{1b}`).
fn full_preamble(vars: &std::collections::BTreeMap<&str, &str>, library_preamble: &str) -> String {
    let mut preamble = String::new();
    if !vars.is_empty() {
        preamble.push_str("import os\n");
    }
    for (name, value) in vars {
        preamble.push_str(&format!(
            "os.environ[{}] = {}\n",
            python_str_literal(name),
            python_str_literal(value)
        ));
    }
    preamble.push_str(library_preamble);
    preamble
}

/// Check an environment given to `with_environment` is for `language` and
/// still the one that was loaded.
#[cfg(feature = "environment")]
fn check_environment(
    pinned: &PinnedEnvironment,
    language: Language,
) -> Result<crate::environment::Environment, Error> {
    let error = |message: String| Error::from(ErrorKind::Initialization(message));
    let environment = crate::environment::Environment::load_expecting(&pinned.root, &pinned.hash)
        .map_err(|e| error(format!("environment {}: {e}", pinned.root.display())))?;
    if environment.language() != language {
        return Err(error(format!(
            "{} is a {} environment, so a {language} sandbox can't use it",
            pinned.root.display(),
            pinned.language
        )));
    }
    Ok(environment)
}

/// Register `callback` under its name, recording the first name registered
/// twice in `duplicate` (the earlier registration is kept).
fn insert_callback(
    callbacks: &mut HashMap<String, Arc<dyn Callback>>,
    duplicate: &mut Option<String>,
    callback: Arc<dyn Callback>,
) {
    let name = callback.name();
    if callbacks.contains_key(name) {
        duplicate.get_or_insert_with(|| name.to_string());
    } else {
        callbacks.insert(name.to_string(), callback);
    }
}

/// The registered commands a callback may not share a name with: all but
/// those a command callback replaces.
fn commands_not_replaced<'a>(
    callbacks: &'a HashMap<String, Arc<dyn Callback>>,
    commands: impl Iterator<Item = &'a str>,
) -> impl Iterator<Item = &'a str> {
    commands.filter(|name| {
        !callbacks
            .get(*name)
            .is_some_and(|cb| crate::command_callback::is_command(cb.as_ref()))
    })
}

/// Fail if [`insert_callback`] saw a name registered twice.
fn check_duplicate_callback(duplicate: Option<String>) -> Result<(), Error> {
    match duplicate {
        Some(name) => Err(ErrorKind::Initialization(format!(
            "callback '{name}' is registered more than once"
        ))
        .into()),
        None => Ok(()),
    }
}

/// Quote `value` as a Python string literal.
fn python_str_literal(value: &str) -> String {
    // Serializing a `str` cannot fail.
    serde_json::to_string(value).unwrap_or_default()
}

/// Log and convert the failure of a task spawned to serve an execution.
pub(crate) fn handler_task_failed(task: &str, error: &tokio::task::JoinError) -> Error {
    tracing::error!(task, %error, "execution handler task failed");
    ErrorKind::Execution(format!("{task} task failed: {error}")).into()
}

/// Options for one execution of a [`Sandbox`], for
/// [`execute_with`](Sandbox::execute_with) and
/// [`execute_journaled`](Sandbox::execute_journaled).
///
/// # Stability
///
/// Options added later default to today's behaviour.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ExecuteOptions {
    allowed_commands: Option<Vec<String>>,
    command_options: HashMap<String, crate::process::CommandOptions>,
    credentials: Vec<crate::net::Credential>,
    cancellation: Option<CancellationToken>,
}

impl ExecuteOptions {
    /// The defaults: every registered command, and no cancellation.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Let this execution spawn only the named commands: the guest lists
    /// just those, and any other spawn fails with `command-not-found`. Only
    /// the shell spawns commands; for other guests it changes nothing (no
    /// error). An empty list allows none; names that aren't
    /// registered are ignored. The shell's `grep` builtin and nested
    /// `sh`/`bash` count as commands here; other builtins and callbacks
    /// aren't affected. Sessions
    /// take the same option on [`SessionExecutor::execute`](crate::SessionExecutor::execute)'s builder.
    #[must_use]
    pub fn with_allowed_commands<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_commands = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Change what the registered command `name` gets in this execution
    /// (shell only): a narrower child network, or no tunnels or spawning.
    /// Options can only take away from what the command and the sandbox
    /// give. Setting them again for the same name replaces them. The
    /// execution fails to start if `name` isn't a registered command, or if
    /// the options give it network when the sandbox gives children none.
    /// Sessions take the same option on
    /// [`SessionExecutor::execute`](crate::SessionExecutor::execute)'s builder.
    #[must_use]
    pub fn with_command_options(
        mut self,
        name: impl Into<String>,
        options: crate::process::CommandOptions,
    ) -> Self {
        self.command_options.insert(name.into(), options);
        self
    }

    /// Give this execution's child processes `credential` (shell only), as
    /// well as the sandbox's own
    /// ([`SandboxBuilder::with_credential`](crate::SandboxBuilder::with_credential)):
    /// the child proxy adds it to their requests to its hosts, and the
    /// sandbox never sees the secret. With
    /// [`Credential::for_script`](crate::Credential::for_script), the
    /// script's own requests get it too, in any language. Hosted services
    /// can give each request its own token this way. The execution fails to
    /// start if the credential is invalid, names a command that isn't
    /// registered, has no network or opens blind tunnels, or if it's for
    /// children and the sandbox gives them no network. Sessions take the
    /// same option on
    /// [`SessionExecutor::execute`](crate::SessionExecutor::execute)'s
    /// builder, whose script gets those for it from
    /// [`ConnectionManager::with_credentials`](crate::ConnectionManager::with_credentials).
    ///
    /// Where it and one of the sandbox's both apply to a request and set a
    /// header in common, this one wins: the request carries its headers, not
    /// the sandbox's. Between an execution's own, the one given first wins.
    #[must_use]
    pub fn with_credential(mut self, credential: crate::net::Credential) -> Self {
        self.credentials.push(credential);
        self
    }

    /// Interrupt the execution when `token` is cancelled; it then fails with
    /// [`ErrorKind::Cancelled`].
    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }
}

/// Handle to a cancellable execution.
///
/// Created by [`Sandbox::execute_cancellable`]. Use this handle to cancel
/// the execution or wait for its completion.
///
/// To cancel from another task, share the token returned by
/// [`cancellation_token`](Self::cancellation_token). Dropping the handle
/// before the execution finishes cancels it.
#[derive(Debug)]
pub struct ExecutionHandle {
    /// Token used to signal cancellation.
    cancel_token: CancellationToken,
    /// Set by the execution task once it has produced a result.
    finished: Arc<AtomicBool>,
    /// Receiver for the execution result.
    result: oneshot::Receiver<Result<ExecuteResult, Error>>,
}

impl ExecutionHandle {
    /// Cancel the execution.
    ///
    /// This signals the WASM runtime to interrupt execution. The cancellation
    /// is asynchronous - the execution may not stop immediately, especially
    /// if it's currently in a host callback.
    ///
    /// Calling cancel multiple times has no additional effect.
    pub fn cancel(&self) {
        self.cancel_token.cancel();
    }

    /// Check if the execution is still running.
    ///
    /// Returns `false` if the execution has completed (successfully or with error)
    /// or if it has been cancelled.
    #[must_use]
    pub fn is_running(&self) -> bool {
        !self.finished.load(Ordering::Acquire) && !self.cancel_token.is_cancelled()
    }

    /// Get a clone of the cancellation token.
    ///
    /// This is useful for integrating with other cancellation-aware code.
    #[must_use]
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancel_token.clone()
    }

    /// Wait for the execution to complete.
    ///
    /// Returns the execution result or an error. If the execution was cancelled,
    /// returns [`ErrorKind::Cancelled`].
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The execution was cancelled ([`ErrorKind::Cancelled`])
    /// - The Python code raised an exception
    /// - A resource limit was exceeded
    /// - The execution timed out
    pub async fn wait(mut self) -> Result<ExecuteResult, Error> {
        match (&mut self.result).await {
            Ok(result) => result,
            Err(_) => {
                // Channel closed without sending - execution was likely cancelled
                // or the task panicked
                if self.cancel_token.is_cancelled() {
                    Err(ErrorKind::Cancelled.into())
                } else {
                    Err(ErrorKind::Execution("execution task failed".to_string()).into())
                }
            }
        }
    }
}

impl Drop for ExecutionHandle {
    fn drop(&mut self) {
        // Nobody can observe the result any more, so stop the guest rather
        // than letting it run to its timeout in the background.
        if !self.finished.load(Ordering::Acquire) {
            self.cancel_token.cancel();
        }
    }
}

/// A shared pre-compiled component with an optional content-derived cache key.
///
/// The component is either held as bytes in memory or memory-mapped from a
/// file (see [`Self::from_file`]). This type keeps the component and cache key
/// together so callers cannot associate a cache entry with a different
/// component.
#[cfg(any(feature = "embedded", feature = "preinit"))]
#[derive(Clone)]
pub struct PrecompiledArtifact {
    component: ArtifactComponent,
    cache_key: Option<crate::cache::CacheKey>,
}

#[cfg(any(feature = "embedded", feature = "preinit"))]
#[derive(Clone)]
enum ArtifactComponent {
    Bytes(Arc<Vec<u8>>),
    Mapped(Arc<MappedComponent>),
}

/// A component memory-mapped from the first `len` bytes of `file`.
#[cfg(any(feature = "embedded", feature = "preinit"))]
struct MappedComponent {
    component: crate::wasm::DeserializedComponent,
    /// The mapped file, kept so [`PrecompiledArtifact::write_to`] reads it
    /// even if its path is later replaced.
    file: Mutex<std::fs::File>,
    len: u64,
    /// What [`Executor::stamp_language`] stamped it with, read once when
    /// mapped.
    stamp: Option<crate::wasm::LanguageStamp>,
}

#[cfg(any(feature = "embedded", feature = "preinit"))]
impl PrecompiledArtifact {
    /// Create an uncached pre-compiled artifact.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self {
            component: ArtifactComponent::Bytes(Arc::new(bytes)),
            cache_key: None,
        }
    }

    /// Create a cached pre-compiled artifact using a content-derived key.
    ///
    /// The component bytes are hashed once during construction. Equivalent
    /// artifacts then share the process-global [`crate::cache::InstancePreCache`].
    #[cfg(feature = "embedded")]
    #[must_use]
    pub fn new_cached(bytes: Vec<u8>) -> Self {
        let cache_key = crate::cache::CacheKey::from_precompiled(&bytes);
        Self {
            component: ArtifactComponent::Bytes(Arc::new(bytes)),
            cache_key: Some(cache_key),
        }
    }

    /// Create an uncached artifact by memory-mapping a pre-compiled component
    /// from an open file, without reading it into memory.
    ///
    /// The component occupies the first `len` bytes of the file; anything
    /// after it is ignored. The file is mapped once, here, through the open
    /// handle (via `/dev/fd`), so the mapped component is exactly the file the
    /// caller opened and checked, however its path changes afterwards. Its code
    /// pages are file-backed and shared with other processes mapping the same
    /// file.
    ///
    /// Where the handle cannot be mapped (Windows, which also refuses to
    /// replace a mapped file, or a Unix system without `/dev/fd`), the
    /// component is read into memory instead.
    ///
    /// # Safety
    ///
    /// The file must hold trusted output of [`Executor::precompile`],
    /// and must not be modified in place while the artifact is alive.
    /// Replacing its path by renaming a new file over it is safe.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, is shorter than `len`, or
    /// does not hold a component compatible with the current engine.
    #[allow(unsafe_code)]
    pub unsafe fn from_file(file: std::fs::File, len: u64) -> Result<Self, Error> {
        // SAFETY: The caller guarantees the file is trusted and unmodified.
        unsafe { Self::from_file_inner(file, len, None) }
    }

    /// Like [`Self::from_file`], but also computes a content-derived cache key
    /// (streaming the component through the hash), so equivalent artifacts
    /// share the process-global [`crate::cache::InstancePreCache`].
    ///
    /// The key matches [`Self::new_cached`] for the same component bytes.
    ///
    /// # Safety
    ///
    /// Same as [`Self::from_file`].
    ///
    /// # Errors
    ///
    /// Same as [`Self::from_file`].
    #[cfg(feature = "embedded")]
    #[allow(unsafe_code)]
    pub unsafe fn from_file_cached(file: std::fs::File, len: u64) -> Result<Self, Error> {
        use std::io::{Read as _, Seek as _};

        let key = (&file)
            .seek(std::io::SeekFrom::Start(0))
            .and_then(|_| crate::cache::CacheKey::from_precompiled_reader((&file).take(len)))
            .map_err(component_read_error)?;
        // SAFETY: The caller guarantees the file is trusted and unmodified.
        unsafe { Self::from_file_inner(file, len, Some(key)) }
    }

    /// Like [`Self::from_file_cached`], but takes the component's content hash
    /// instead of computing it, so loading does not read the whole file.
    ///
    /// `hash` must be what [`Self::content_hash`] returned for this exact
    /// component, typically stored alongside it when it was saved.
    ///
    /// # Safety
    ///
    /// Same as [`Self::from_file`], and `hash` must be correct: a wrong hash
    /// makes this artifact share the process-global
    /// [`crate::cache::InstancePreCache`] entry of a different component.
    ///
    /// # Errors
    ///
    /// Same as [`Self::from_file`].
    #[cfg(feature = "embedded")]
    #[allow(unsafe_code)]
    pub unsafe fn from_file_with_hash(
        file: std::fs::File,
        len: u64,
        hash: [u8; 32],
    ) -> Result<Self, Error> {
        let key = crate::cache::CacheKey::from_precompiled_hash(hash);
        // SAFETY: The caller guarantees the file and hash are trusted.
        unsafe { Self::from_file_inner(file, len, Some(key)) }
    }

    /// The component's content hash, for [`Self::from_file_with_hash`].
    ///
    /// Free for artifacts built with a cache key; otherwise the component is
    /// hashed (streaming, for a file-backed artifact).
    ///
    /// # Errors
    ///
    /// Returns an error if reading a file-backed component fails.
    #[cfg(any(feature = "embedded", feature = "preinit"))]
    pub fn content_hash(&self) -> std::io::Result<[u8; 32]> {
        if let Some(key) = &self.cache_key {
            return Ok(key.precompiled_hash());
        }
        let key = match &self.component {
            ArtifactComponent::Bytes(bytes) => crate::cache::CacheKey::from_precompiled(bytes),
            ArtifactComponent::Mapped(mapped) => {
                use std::io::{Read as _, Seek as _};

                let mut file = mapped
                    .file
                    .lock()
                    .map_err(|_| std::io::Error::other("artifact file lock poisoned"))?;
                file.seek(std::io::SeekFrom::Start(0))?;
                crate::cache::CacheKey::from_precompiled_reader((&mut *file).take(mapped.len))?
            }
        };
        Ok(key.precompiled_hash())
    }

    #[allow(unsafe_code)]
    unsafe fn from_file_inner(
        file: std::fs::File,
        len: u64,
        cache_key: Option<crate::cache::CacheKey>,
    ) -> Result<Self, Error> {
        use std::io::{Read as _, Seek as _};

        let file_len = file.metadata().map_err(component_read_error)?.len();
        if file_len < len {
            return Err(ErrorKind::Initialization(format!(
                "pre-compiled component file is {file_len} bytes, expected at least {len}"
            ))
            .into());
        }

        #[cfg(unix)]
        if std::path::Path::new("/dev/fd").is_dir() {
            use std::os::fd::AsRawFd as _;

            // Opening `/dev/fd/N` reopens the file `file` refers to, not
            // whatever its path now points at.
            let fd_path = format!("/dev/fd/{}", file.as_raw_fd());
            // SAFETY: The caller guarantees the file is trusted and unmodified.
            let component = unsafe { Executor::deserialize_component_file(fd_path.as_ref())? };
            let mut file = file;
            let stamp = crate::wasm::file_language_stamp(&mut file, len);
            return Ok(Self {
                component: ArtifactComponent::Mapped(Arc::new(MappedComponent {
                    component,
                    file: Mutex::new(file),
                    len,
                    stamp,
                })),
                cache_key,
            });
        }

        let mut bytes = Vec::new();
        (&file)
            .seek(std::io::SeekFrom::Start(0))
            .and_then(|_| (&file).take(len).read_to_end(&mut bytes))
            .map_err(component_read_error)?;
        Ok(Self {
            component: ArtifactComponent::Bytes(Arc::new(bytes)),
            cache_key,
        })
    }

    /// What [`Executor::stamp_language`] stamped the component with, if
    /// anything.
    fn language_stamp(&self) -> Option<crate::wasm::LanguageStamp> {
        match &self.component {
            ArtifactComponent::Bytes(bytes) => crate::wasm::language_stamp(bytes),
            ArtifactComponent::Mapped(mapped) => mapped.stamp,
        }
    }

    /// Write the pre-compiled component bytes to `writer`.
    ///
    /// For a file-backed artifact this streams from the mapped file without
    /// buffering the whole component.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the backing file or writing fails.
    pub fn write_to(&self, writer: &mut impl std::io::Write) -> std::io::Result<()> {
        use std::io::{Read as _, Seek as _};

        match &self.component {
            ArtifactComponent::Bytes(bytes) => writer.write_all(bytes),
            ArtifactComponent::Mapped(mapped) => {
                let mut file = mapped
                    .file
                    .lock()
                    .map_err(|_| std::io::Error::other("artifact file lock poisoned"))?;
                file.seek(std::io::SeekFrom::Start(0))?;
                let copied = std::io::copy(&mut (&mut *file).take(mapped.len), writer)?;
                if copied != mapped.len {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "pre-compiled component file was truncated",
                    ));
                }
                Ok(())
            }
        }
    }

    /// Return the size of the pre-compiled component in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.component {
            ArtifactComponent::Bytes(bytes) => bytes.len(),
            ArtifactComponent::Mapped(mapped) => usize::try_from(mapped.len).unwrap_or(usize::MAX),
        }
    }

    /// Return whether the pre-compiled component is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Build a [`Executor`] from this artifact, consulting the
    /// process-global [`crate::cache::InstancePreCache`] when it carries a
    /// cache key.
    ///
    /// On a cache hit this skips deserializing the component bytes. Artifacts
    /// without a cache key use the uncached loading path. File-backed
    /// artifacts never deserialize again: they reuse the component mapped in
    /// [`Self::from_file`].
    ///
    /// # Safety
    ///
    /// Pre-compiled bytes cannot be fully validated by Wasmtime. Only construct
    /// executors from artifacts created by [`Executor::precompile`] from
    /// trusted components.
    #[allow(unsafe_code)]
    pub unsafe fn to_executor(&self) -> std::result::Result<Executor, Error> {
        if let Some(stamp) = self.language_stamp() {
            stamp.check_guest()?;
        }
        let bytes = match &self.component {
            ArtifactComponent::Bytes(bytes) => bytes,
            ArtifactComponent::Mapped(mapped) => {
                return Executor::from_deserialized_component(
                    &mapped.component,
                    self.cache_key.clone(),
                );
            }
        };

        #[cfg(feature = "embedded")]
        if let Some(key) = &self.cache_key {
            // SAFETY: The caller guarantees that the artifact bytes are trusted.
            #[allow(unsafe_code)]
            return unsafe { Executor::from_precompiled_with_key(bytes, key.clone()) };
        }

        // SAFETY: The caller guarantees that the artifact bytes are trusted.
        #[allow(unsafe_code)]
        unsafe {
            Executor::from_precompiled(bytes)
        }
    }
}

#[cfg(any(feature = "embedded", feature = "preinit"))]
fn component_read_error(e: std::io::Error) -> Error {
    ErrorKind::Initialization(format!("failed to read pre-compiled component file: {e}")).into()
}

#[cfg(any(feature = "embedded", feature = "preinit"))]
impl std::fmt::Debug for PrecompiledArtifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrecompiledArtifact")
            .field("size_bytes", &self.len())
            .field(
                "mapped",
                &matches!(self.component, ArtifactComponent::Mapped(_)),
            )
            .field("cached", &self.cache_key.is_some())
            .finish()
    }
}

/// Source of the WASM component for the sandbox.
#[derive(Debug, Clone, Default)]
enum WasmSource {
    /// No source specified yet.
    #[default]
    None,
    /// WASM component bytes (will be compiled at load time).
    Bytes(Vec<u8>),
    /// Path to a WASM component file (will be compiled at load time).
    File(std::path::PathBuf),
    /// Pre-compiled component bytes (skip compilation, unsafe).
    #[cfg(any(feature = "embedded", feature = "preinit"))]
    PrecompiledBytes(Vec<u8>),
    /// Shared pre-compiled component artifact (skip compilation, unsafe).
    ///
    /// Unlike [`WasmSource::PrecompiledBytes`], the bytes are not copied when
    /// the sandbox is created, making repeated creation from a long-lived
    /// artifact cheap.
    #[cfg(any(feature = "embedded", feature = "preinit"))]
    PrecompiledArtifact(PrecompiledArtifact),
    /// Path to a pre-compiled component file (skip compilation, unsafe).
    ///
    /// Shared between clones of the builder, so the file is mapped once and
    /// every sandbox built from it (e.g. by a pool) reuses that component.
    #[cfg(any(feature = "embedded", feature = "preinit"))]
    PrecompiledFile(Arc<PrecompiledFileSource>),
    /// Use the embedded pre-compiled runtime (safe, fast).
    #[cfg(feature = "embedded")]
    EmbeddedRuntime,
}

/// A pre-compiled component file, mapped on first use.
///
/// The mapping is kept for the life of the builder and its clones, so changes
/// to the file on disk take effect only for builders created afterwards (in
/// practice, after a restart).
#[cfg(any(feature = "embedded", feature = "preinit"))]
struct PrecompiledFileSource {
    path: std::path::PathBuf,
    artifact: crate::wasm::RetryableOnce<PrecompiledArtifact>,
}

#[cfg(any(feature = "embedded", feature = "preinit"))]
impl PrecompiledFileSource {
    /// Map the file on first use and build an executor from it.
    ///
    /// # Safety
    ///
    /// The file must hold trusted output of [`Executor::precompile`] and
    /// must not be modified in place while the mapping is alive.
    #[allow(unsafe_code)]
    unsafe fn to_executor(&self) -> std::result::Result<Executor, Error> {
        let artifact = self.artifact.get_or_try_init(|| {
            let file = std::fs::File::open(&self.path).map_err(|e| {
                ErrorKind::Initialization(format!(
                    "failed to open pre-compiled component {}: {e}",
                    self.path.display()
                ))
            })?;
            let len = file.metadata().map_err(component_read_error)?.len();
            // No cache key: hashing the whole file would cost more than the
            // mapping it could save, and the artifact already shares its
            // linked component with every clone of this builder.
            // SAFETY: The caller guarantees the file is trusted and unmodified.
            unsafe { PrecompiledArtifact::from_file(file, len) }
        })?;
        // SAFETY: The caller guarantees the file is trusted.
        unsafe { artifact.to_executor() }
    }

    /// What the file was stamped with, once it has been mapped.
    fn language_stamp(&self) -> Option<crate::wasm::LanguageStamp> {
        self.artifact.get()?.language_stamp()
    }
}

#[cfg(any(feature = "embedded", feature = "preinit"))]
impl std::fmt::Debug for PrecompiledFileSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrecompiledFileSource")
            .field("path", &self.path)
            .field("artifact", &self.artifact.get())
            .finish()
    }
}

/// Builder for constructing a [`Sandbox`].
///
/// Type parameters track configuration state at compile time:
/// - `Lang`: The guest language, one of the marker types
///   [`eryx::language::{Python, JavaScript, Shell}`](crate::language)
///   ([`Python`] by default; switch with
///   [`javascript()`](SandboxBuilder::javascript) or [`shell()`](SandboxBuilder::shell)).
///   Language-specific options, such as the Python stdlib, are only available
///   for their language.
/// - `Runtime`: Whether WASM runtime is configured ([`state::Needs`] or [`state::Has`])
///
/// The [`build()`](SandboxBuilder::build) method is only available once the runtime is
/// [`state::Has`]. It checks that a Python sandbox has a stdlib and that other
/// languages have a runtime, and returns a [`Sandbox`] for any language.
///
/// # Examples
///
/// ```rust,ignore
/// // With embedded feature - simplest path
/// let sandbox = Sandbox::embedded()
///     .with_callback(MyCallback)
///     .build()?;
///
/// // Without embedded - specify the runtime, and the stdlib unless it can be found
/// let sandbox = Sandbox::builder()
///     .with_wasm_file("runtime-python.wasm")
///     .with_python_stdlib("/path/to/stdlib")
///     .build()?;
/// ```
pub struct SandboxBuilder<Lang: GuestLanguage = Python, Runtime = state::Needs> {
    wasm_source: WasmSource,
    callbacks: HashMap<String, Arc<dyn Callback>>,
    /// First callback name registered twice; `build()` fails if set.
    duplicate_callback: Option<String>,
    /// The namespace callbacks are installed under (#964), if any.
    callback_namespace: Option<String>,
    preamble: String,
    type_stubs: String,
    trace_handler: Option<Arc<dyn TraceHandler>>,
    collect_trace: bool,
    output_handler: Option<Arc<dyn OutputHandler>>,
    resource_limits: ResourceLimits,
    /// Name of the user variable captured as the structured result. Default `result`.
    result_variable: String,
    /// External commands (shell only).
    commands: crate::process::Commands,
    /// How the commands' children reach the network (shell only).
    child_network: crate::net::ChildNetwork,
    /// Credentials every execution's children get (shell only).
    credentials: Vec<Arc<crate::net::Credential>>,
    /// Whether the network policy is set per request (a pool's sandboxes),
    /// so a child network needn't have one at build time.
    network_per_request: bool,
    /// Whether the embedded shell also gets the embedded coreutils.
    embedded_commands: bool,
    /// Path to the guest's standard library (for Python, the CPython stdlib).
    stdlib_path: Option<std::path::PathBuf>,
    /// Path to a guest library directory (for Python, site-packages).
    library_path: Option<std::path::PathBuf>,
    /// Native Python extensions to link into the component.
    #[cfg(feature = "native-extensions")]
    native_extensions: Vec<eryx_runtime::linker::NativeExtension>,
    /// Component cache for faster sandbox creation with native extensions.
    #[cfg(feature = "native-extensions")]
    cache: Option<Arc<dyn ComponentCache>>,
    /// Filesystem cache directory for mmap-based loading (faster than bytes).
    #[cfg(feature = "native-extensions")]
    filesystem_cache: Option<crate::cache::FilesystemCache>,
    /// Extracted packages (kept alive for sandbox lifetime).
    packages: Vec<crate::package::ExtractedPackage>,
    /// Network configuration for TLS connections.
    net_config: Option<crate::net::NetConfig>,
    /// Secrets configuration (name -> SecretConfig).
    secrets: HashMap<String, crate::secrets::SecretConfig>,
    /// Environment variables from [`SandboxBuilder::with_env`].
    env: std::collections::BTreeMap<String, String>,
    /// Stdout scrubbing policy.
    scrub_stdout: crate::secrets::OutputScrubPolicy,
    /// Stderr scrubbing policy.
    scrub_stderr: crate::secrets::OutputScrubPolicy,
    /// Whether to scrub secret placeholders from the structured `result` (and
    /// `result_error`) channel. Defaults to `false`: unlike stdout/stderr, the
    /// result is a programmatic side channel, so scrubbing is opt-in.
    scrub_result: bool,
    /// File scrubbing policy for VFS integration.
    scrub_files: crate::secrets::FileScrubPolicy,
    /// Host filesystem volume mounts.
    #[cfg(feature = "unstable-vfs")]
    volumes: Vec<crate::session::VolumeMount>,
    /// The environment to mount, with the hash and language it was loaded
    /// with; checked again at `build()`.
    #[cfg(feature = "environment")]
    environment: Option<PinnedEnvironment>,
    /// Phantom data for the Lang and Runtime type parameters.
    _state: PhantomData<(Lang, Runtime)>,
}

/// An environment as [`SandboxBuilder::with_environment`] took it.
#[cfg(feature = "environment")]
#[derive(Debug, Clone)]
struct PinnedEnvironment {
    root: std::path::PathBuf,
    hash: String,
    language: crate::environment::Language,
}

impl Default for SandboxBuilder<Python, state::Needs> {
    fn default() -> Self {
        Self::new()
    }
}

impl<L: GuestLanguage, R> std::fmt::Debug for SandboxBuilder<L, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxBuilder")
            .field(
                "callbacks",
                &format!("[{} callbacks]", self.callbacks.len()),
            )
            .field("preamble_len", &self.preamble.len())
            .field("type_stubs_len", &self.type_stubs.len())
            .field("has_trace_handler", &self.trace_handler.is_some())
            .field("collect_trace", &self.collect_trace)
            .field("has_output_handler", &self.output_handler.is_some())
            .field("resource_limits", &self.resource_limits)
            .field("wasm_source", &self.wasm_source)
            .finish()
    }
}

impl SandboxBuilder<Python, state::Needs> {
    /// Create a new sandbox builder with default settings.
    ///
    /// You must configure a runtime source before building.
    /// Use [`Sandbox::embedded()`] for zero-config setup when the `embedded` feature is enabled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            wasm_source: WasmSource::None,
            callbacks: HashMap::new(),
            callback_namespace: None,
            duplicate_callback: None,
            preamble: String::new(),
            type_stubs: String::new(),
            trace_handler: None,
            collect_trace: false,
            output_handler: None,
            resource_limits: ResourceLimits::default(),
            result_variable: "result".to_string(),
            commands: crate::process::Commands::default(),
            child_network: crate::net::ChildNetwork::None,
            credentials: Vec::new(),
            network_per_request: false,
            embedded_commands: true,
            stdlib_path: None,
            library_path: None,
            #[cfg(feature = "native-extensions")]
            native_extensions: Vec::new(),
            #[cfg(feature = "native-extensions")]
            cache: None,
            #[cfg(feature = "native-extensions")]
            filesystem_cache: None,
            packages: Vec::new(),
            net_config: None,
            secrets: HashMap::new(),
            env: std::collections::BTreeMap::new(),
            scrub_stdout: crate::secrets::OutputScrubPolicy::default(),
            scrub_stderr: crate::secrets::OutputScrubPolicy::default(),
            scrub_result: false,
            scrub_files: crate::secrets::FileScrubPolicy::default(),
            #[cfg(feature = "unstable-vfs")]
            volumes: Vec::new(),
            #[cfg(feature = "environment")]
            environment: None,
            _state: PhantomData,
        }
    }
}

/// Create a builder pre-configured with embedded runtime and stdlib.
#[cfg(feature = "embedded")]
impl SandboxBuilder<Python, state::Needs> {
    fn new_embedded() -> SandboxBuilder<Python, state::Has> {
        SandboxBuilder {
            wasm_source: WasmSource::EmbeddedRuntime,
            callbacks: HashMap::new(),
            callback_namespace: None,
            duplicate_callback: None,
            preamble: String::new(),
            type_stubs: String::new(),
            trace_handler: None,
            collect_trace: false,
            output_handler: None,
            resource_limits: ResourceLimits::default(),
            result_variable: "result".to_string(),
            commands: crate::process::Commands::default(),
            child_network: crate::net::ChildNetwork::None,
            credentials: Vec::new(),
            network_per_request: false,
            embedded_commands: true,
            stdlib_path: None, // Will use embedded stdlib
            library_path: None,
            #[cfg(feature = "native-extensions")]
            native_extensions: Vec::new(),
            #[cfg(feature = "native-extensions")]
            cache: None,
            #[cfg(feature = "native-extensions")]
            filesystem_cache: None,
            packages: Vec::new(),
            net_config: None,
            secrets: HashMap::new(),
            env: std::collections::BTreeMap::new(),
            scrub_stdout: crate::secrets::OutputScrubPolicy::default(),
            scrub_stderr: crate::secrets::OutputScrubPolicy::default(),
            scrub_result: false,
            scrub_files: crate::secrets::FileScrubPolicy::default(),
            #[cfg(feature = "unstable-vfs")]
            volumes: Vec::new(),
            #[cfg(feature = "environment")]
            environment: None,
            _state: PhantomData,
        }
    }
}

// Helper for state transitions
impl<L: GuestLanguage, R> SandboxBuilder<L, R> {
    /// Internal: transition to new state while preserving all fields.
    fn transition<L2: GuestLanguage, R2>(self) -> SandboxBuilder<L2, R2> {
        SandboxBuilder {
            wasm_source: self.wasm_source,
            callbacks: self.callbacks,
            duplicate_callback: self.duplicate_callback,
            callback_namespace: self.callback_namespace,
            preamble: self.preamble,
            type_stubs: self.type_stubs,
            trace_handler: self.trace_handler,
            collect_trace: self.collect_trace,
            output_handler: self.output_handler,
            resource_limits: self.resource_limits,
            result_variable: self.result_variable,
            commands: self.commands,
            child_network: self.child_network,
            credentials: self.credentials,
            network_per_request: self.network_per_request,
            embedded_commands: self.embedded_commands,
            stdlib_path: self.stdlib_path,
            library_path: self.library_path,
            #[cfg(feature = "native-extensions")]
            native_extensions: self.native_extensions,
            #[cfg(feature = "native-extensions")]
            cache: self.cache,
            #[cfg(feature = "native-extensions")]
            filesystem_cache: self.filesystem_cache,
            packages: self.packages,
            net_config: self.net_config,
            secrets: self.secrets,
            env: self.env,
            scrub_stdout: self.scrub_stdout,
            scrub_stderr: self.scrub_stderr,
            scrub_result: self.scrub_result,
            scrub_files: self.scrub_files,
            #[cfg(feature = "unstable-vfs")]
            volumes: self.volumes,
            #[cfg(feature = "environment")]
            environment: self.environment,
            _state: PhantomData,
        }
    }
}

// The embedded runtime
impl<L: GuestLanguage> SandboxBuilder<L, state::Needs> {
    /// Explicitly use the embedded pre-compiled runtime.
    ///
    /// **Note:** You usually don't need to call this. When the `embedded`
    /// feature is enabled, the embedded runtime is used automatically for
    /// sandboxes without native extensions. This method exists for explicit
    /// control in advanced use cases.
    ///
    /// # Automatic Runtime Selection
    ///
    /// The runtime is selected automatically based on your configuration:
    ///
    /// - **No native extensions** → Embedded runtime (fast, ~2ms)
    /// - **Has native extensions** → Late-linking (required for .so files)
    ///
    /// ```rust,ignore
    /// // These are equivalent when embedded feature is enabled:
    /// let sandbox = Sandbox::builder().build()?;
    /// let sandbox = Sandbox::builder().with_embedded_runtime().build()?;
    ///
    /// // With native extensions, late-linking happens automatically:
    /// let sandbox = Sandbox::builder()
    ///     .with_package("/path/to/numpy-wasi.tar.gz")?  // Has .so files
    ///     .build()?;  // Uses late-linking, not embedded runtime
    /// ```
    /// Explicitly use the embedded pre-compiled runtime of the builder's
    /// language (and, for Python, the embedded stdlib). Python's runtime is
    /// always embedded; JavaScript's and the shell's with the `javascript` and
    /// `shell` features, or [`build()`](SandboxBuilder::build) fails with
    /// [`ErrorKind::MissingRuntime`].
    ///
    /// This transitions the builder to a fully-configured state, ready to build.
    ///
    /// **Note:** Consider using [`Sandbox::embedded()`] instead for cleaner code.
    #[cfg(feature = "embedded")]
    #[must_use]
    pub fn with_embedded_runtime(mut self) -> SandboxBuilder<L, state::Has> {
        self.wasm_source = WasmSource::EmbeddedRuntime;
        self.transition()
    }
}

// Runtime transitions (Needs -> Has)
impl<L: GuestLanguage> SandboxBuilder<L, state::Needs> {
    /// Set the WASM component from bytes.
    ///
    /// Use this to embed the WASM component in your binary.
    /// Configure the Python stdlib with [`with_python_stdlib()`](SandboxBuilder::with_python_stdlib)
    /// unless the embedded or auto-detected one will do.
    #[must_use]
    pub fn with_wasm_bytes(mut self, bytes: impl Into<Vec<u8>>) -> SandboxBuilder<L, state::Has> {
        self.wasm_source = WasmSource::Bytes(bytes.into());
        self.transition()
    }

    /// Set the WASM component from a file path.
    ///
    /// Configure the Python stdlib with [`with_python_stdlib()`](SandboxBuilder::with_python_stdlib)
    /// unless the embedded or auto-detected one will do.
    #[must_use]
    pub fn with_wasm_file(
        mut self,
        path: impl Into<std::path::PathBuf>,
    ) -> SandboxBuilder<L, state::Has> {
        self.wasm_source = WasmSource::File(path.into());
        self.transition()
    }

    /// Set the WASM component from pre-compiled bytes.
    ///
    /// Pre-compiled components load much faster because they skip compilation
    /// (~50x faster sandbox creation). Create pre-compiled bytes using
    /// `Executor::precompile()`.
    ///
    /// # Safety
    ///
    /// This function is unsafe because wasmtime cannot fully validate
    /// pre-compiled components for safety. Loading untrusted pre-compiled
    /// bytes can lead to **arbitrary code execution**.
    ///
    /// Only call this with pre-compiled bytes that:
    /// - Were created by `Executor::precompile()` or `precompile_file()`
    /// - Come from a trusted source you control
    /// - Were compiled with a compatible wasmtime version and configuration
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Pre-compile once (safe operation)
    /// let precompiled = Executor::precompile_file("runtime-python.wasm")?;
    ///
    /// // Load from pre-compiled (unsafe - you must trust the bytes)
    /// let sandbox = unsafe {
    ///     Sandbox::builder()
    ///         .with_precompiled_bytes(precompiled)
    ///         .with_python_stdlib("/path/to/stdlib")
    ///         .build()?
    /// };
    /// ```
    #[cfg(any(feature = "embedded", feature = "preinit"))]
    #[must_use]
    #[allow(unsafe_code)]
    pub unsafe fn with_precompiled_bytes(
        mut self,
        bytes: impl Into<Vec<u8>>,
    ) -> SandboxBuilder<L, state::Has> {
        self.wasm_source = WasmSource::PrecompiledBytes(bytes.into());
        self.transition()
    }

    /// Set the WASM component from a shared [`PrecompiledArtifact`].
    ///
    /// Pre-compiled components load much faster because they skip compilation
    /// (~50x faster sandbox creation). Create pre-compiled files using
    /// `Executor::precompile_file()`.
    ///
    /// Unlike [`Self::with_precompiled_bytes`], the artifact is cheaply cloned,
    /// so repeated sandbox creation does not copy its component bytes. When the
    /// `embedded` feature is enabled, use `PrecompiledArtifact::new_cached` to
    /// enable content-safe caching.
    ///
    /// # Safety
    ///
    /// This function is unsafe because wasmtime cannot fully validate
    /// pre-compiled components for safety. Loading untrusted pre-compiled
    /// bytes can lead to **arbitrary code execution**.
    ///
    /// Only call this with pre-compiled bytes that:
    /// - Were created by `Executor::precompile()` or `precompile_file()`
    /// - Come from a trusted source you control
    /// - Were compiled with a compatible wasmtime version and configuration
    #[cfg(any(feature = "embedded", feature = "preinit"))]
    #[must_use]
    #[allow(unsafe_code)]
    pub unsafe fn with_precompiled_artifact(
        mut self,
        artifact: PrecompiledArtifact,
    ) -> SandboxBuilder<L, state::Has> {
        self.wasm_source = WasmSource::PrecompiledArtifact(artifact);
        self.transition()
    }

    /// Set the WASM component from a pre-compiled file path.
    ///
    /// Pre-compiled components load much faster because they skip compilation
    /// (~50x faster sandbox creation). Create pre-compiled files using
    /// `Executor::precompile_file()`.
    ///
    /// The file is memory-mapped by the first `build()`, and that mapping is
    /// shared by every later `build()` of this builder and its clones (such as
    /// the sandboxes a [`crate::SandboxPool`] creates). Replacing the file on
    /// disk therefore only takes effect for new builders, e.g. after a restart.
    ///
    /// # Safety
    ///
    /// This function is unsafe because wasmtime cannot fully validate
    /// pre-compiled components for safety. Loading untrusted pre-compiled
    /// files can lead to **arbitrary code execution**. The file must not be
    /// modified in place while sandboxes built from it are alive; replacing
    /// it by renaming a new file over it is safe.
    ///
    /// Only call this with pre-compiled files that:
    /// - Were created by `Executor::precompile()` or `precompile_file()`
    /// - Come from a trusted source you control
    /// - Were compiled with a compatible wasmtime version and configuration
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Pre-compile once and save to disk
    /// let precompiled = Executor::precompile_file("runtime-python.wasm")?;
    /// std::fs::write("runtime-python.cwasm", &precompiled)?;
    ///
    /// // Load from pre-compiled file (unsafe - you must trust the file)
    /// let sandbox = unsafe {
    ///     Sandbox::builder()
    ///         .with_precompiled_file("runtime-python.cwasm")
    ///         .with_python_stdlib("/path/to/stdlib")
    ///         .build()?
    /// };
    /// ```
    #[cfg(any(feature = "embedded", feature = "preinit"))]
    #[must_use]
    #[allow(unsafe_code)]
    pub unsafe fn with_precompiled_file(
        mut self,
        path: impl Into<std::path::PathBuf>,
    ) -> SandboxBuilder<L, state::Has> {
        self.wasm_source = WasmSource::PrecompiledFile(Arc::new(PrecompiledFileSource {
            path: path.into(),
            artifact: crate::wasm::RetryableOnce::new(),
        }));
        self.transition()
    }
}

// Python-only options
impl<R> SandboxBuilder<Python, R> {
    /// Set the path to the Python standard library directory.
    ///
    /// The directory should contain the extracted CPython stdlib (e.g., from
    /// componentize-py's python-lib.tar.zst); it is mounted at
    /// `/python-stdlib` inside the WASM sandbox. Without it, the embedded
    /// stdlib is used if the `embedded` feature is enabled, and otherwise one
    /// is searched for as by
    /// [`with_auto_stdlib()`](SandboxBuilder::with_auto_stdlib).
    #[must_use]
    pub fn with_python_stdlib(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.stdlib_path = Some(path.into());
        self
    }

    /// Auto-detect the Python stdlib from common locations.
    ///
    /// Searches in order:
    /// 1. `ERYX_STDLIB` environment variable (or the older `ERYX_PYTHON_STDLIB`)
    /// 2. `./python-stdlib` (relative to current directory)
    /// 3. `<exe_dir>/python-stdlib` (relative to executable)
    /// 4. `<exe_dir>/../python-stdlib` (sibling of executable directory)
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::MissingStdlib`] if no valid stdlib directory is found.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let sandbox = Sandbox::builder()
    ///     .with_wasm_file("runtime-python.wasm")
    ///     .with_auto_stdlib()?  // Explicit fallible auto-detection
    ///     .build()?;
    /// ```
    pub fn with_auto_stdlib(self) -> Result<Self, Error> {
        let path = find_stdlib().ok_or(ErrorKind::MissingStdlib {
            language: Language::Python,
        })?;
        Ok(self.with_python_stdlib(path))
    }

    /// Use the embedded Python standard library.
    ///
    /// Extracts the stdlib bundled in the binary to a cached temp directory
    /// and configures the builder to use it. This is useful when loading a
    /// custom pre-compiled runtime via [`with_precompiled_file()`](SandboxBuilder::with_precompiled_file)
    /// but still wanting the convenience of the embedded stdlib.
    ///
    /// Requires the `embedded-stdlib` feature (also enabled by `embedded`).
    /// With `embedded`, [`build()`](SandboxBuilder::build) already uses the
    /// embedded stdlib when none is set, so this call is only needed with
    /// `embedded-stdlib` alone.
    ///
    /// # Errors
    ///
    /// Returns an error if stdlib extraction fails.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let sandbox = unsafe {
    ///     Sandbox::builder()
    ///         .with_precompiled_file("custom-runtime.cwasm")
    ///         .with_embedded_stdlib()?
    ///         .build()?
    /// };
    /// ```
    #[cfg(feature = "embedded-stdlib")]
    pub fn with_embedded_stdlib(self) -> Result<Self, Error> {
        let stdlib = crate::embedded_stdlib::EmbeddedStdlib::get()?;
        Ok(self.with_python_stdlib(stdlib.path()))
    }
    /// Add a native Python extension (.so file) to be linked into the component.
    ///
    /// Native extensions allow Python packages with compiled code (like numpy)
    /// to work in the sandbox. The extension is linked into the WASM component
    /// at sandbox creation time using late-linking.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the .so file (e.g., "numpy/core/_multiarray_umath.cpython-314-wasm32-wasi.so")
    /// * `bytes` - The raw WASM bytes of the compiled extension
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Load numpy native extension
    /// let numpy_core = std::fs::read("numpy/core/_multiarray_umath.cpython-314-wasm32-wasi.so")?;
    ///
    /// let sandbox = Sandbox::builder()
    ///     .with_native_extension("numpy/core/_multiarray_umath.cpython-314-wasm32-wasi.so", numpy_core)
    ///     .with_site_packages("path/to/site-packages")  // For Python files
    ///     .build()?;
    ///
    /// // Now numpy can be imported!
    /// let result = sandbox.execute("import numpy as np; print(np.array([1,2,3]).sum())").await?;
    /// ```
    ///
    /// # Note
    ///
    /// When native extensions are added, the sandbox creation is slower because
    /// the component needs to be re-linked. Consider caching the linked component
    /// for repeated use with the same extensions.
    #[cfg(feature = "native-extensions")]
    #[must_use]
    pub fn with_native_extension(
        mut self,
        name: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) -> Self {
        self.native_extensions
            .push(eryx_runtime::linker::NativeExtension::new(
                name,
                bytes.into(),
            ));
        self
    }

    /// Set a component cache for faster sandbox creation with native extensions.
    ///
    /// When native extensions are used, the sandbox must link them into the base
    /// component and then JIT compile the result. This can take 500-1000ms.
    ///
    /// With caching enabled, the linked and pre-compiled component is stored and
    /// reused on subsequent calls, reducing creation time to ~10ms.
    ///
    /// # Safety
    ///
    /// Bytes returned by the cache are deserialized as pre-compiled native code
    /// without validation, exactly like
    /// [`with_precompiled_bytes`](SandboxBuilder::with_precompiled_bytes). The
    /// caller must ensure every entry the cache returns was produced by eryx
    /// for that key and can't have been modified by anyone else.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use eryx::{Sandbox, cache::InMemoryCache};
    ///
    /// let cache = InMemoryCache::new();
    ///
    /// // First call: ~1000ms (link + compile + cache)
    /// // SAFETY: the in-memory cache only holds what eryx put into it.
    /// let sandbox1 = unsafe {
    ///     Sandbox::builder()
    ///         .with_native_extension("numpy/core/*.so", bytes)
    ///         .with_cache(Arc::new(cache.clone()))
    /// }
    /// .build()?;
    ///
    /// // Second call: ~10ms (cache hit)
    /// let sandbox2 = unsafe {
    ///     Sandbox::builder()
    ///         .with_native_extension("numpy/core/*.so", bytes)
    ///         .with_cache(Arc::new(cache))
    /// }
    /// .build()?;
    /// ```
    #[cfg(feature = "native-extensions")]
    #[must_use]
    #[expect(unsafe_code, reason = "cache entries are deserialized as native code")]
    pub unsafe fn with_cache(mut self, cache: Arc<dyn ComponentCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Set a custom filesystem cache directory for late-linked components.
    ///
    /// **Note:** You usually don't need to call this. A default cache in the
    /// per-user eryx cache directory (`components/` under `$XDG_CACHE_HOME/eryx`,
    /// `~/.cache/eryx` or `$TMPDIR/eryx-<uid>`) is used automatically when
    /// native extensions are present. Use this method only if you need a
    /// specific cache location.
    ///
    /// The cache stores pre-compiled WASM components to avoid expensive
    /// re-linking on subsequent sandbox creations with the same extensions.
    /// The directory is checked as described in [`FilesystemCache::new`].
    ///
    /// # Safety
    ///
    /// Cached files are loaded as pre-compiled native code without validation.
    /// The caller must ensure nobody but this user can modify the directory or
    /// its contents (see [`with_cache`](SandboxBuilder::with_cache)).
    ///
    /// # Errors
    ///
    /// Returns an error if the cache directory cannot be created, or is owned
    /// by another user or writable by other users.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Usually not needed - default cache is automatic
    /// let sandbox = Sandbox::builder()
    ///     .with_package("/path/to/numpy.tar.gz")?
    ///     .build()?;  // Uses the per-user cache directory automatically
    ///
    /// // Only if you need a specific location:
    /// // SAFETY: the directory is private to this service's user.
    /// let sandbox = unsafe {
    ///     Sandbox::builder()
    ///         .with_package("/path/to/numpy.tar.gz")?
    ///         .with_cache_dir("/var/cache/my-app/eryx")?
    /// }
    /// .build()?;
    /// ```
    ///
    /// [`FilesystemCache::new`]: crate::cache::FilesystemCache::new
    #[cfg(feature = "native-extensions")]
    #[expect(unsafe_code, reason = "cache entries are deserialized as native code")]
    pub unsafe fn with_cache_dir(
        mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<Self, Error> {
        let cache = crate::cache::FilesystemCache::new(path).map_err(|e| {
            ErrorKind::Initialization(format!("failed to create cache directory: {e}"))
        })?;
        // Store filesystem cache for mmap-based loading (3x faster than bytes)
        self.filesystem_cache = Some(cache.clone());
        self.cache = Some(Arc::new(cache));
        Ok(self)
    }

    /// Set the path to additional Python packages directory.
    ///
    /// The directory will be mounted at `/site-packages` inside the WASM sandbox
    /// and added to Python's import path.
    #[must_use]
    pub fn with_site_packages(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.library_path = Some(path.into());
        self
    }

    /// Add a Python package from a wheel (.whl) or tar.gz archive.
    ///
    /// The package format is auto-detected from the file extension:
    /// - `.whl` - Standard Python wheel (zip archive)
    /// - `.tar.gz`, `.tgz` - Tarball (used by wasi-wheels)
    /// - Directory - Used directly without extraction
    ///
    /// # Pure Python packages
    ///
    /// For pure-Python packages (no `.so` files), you can use `with_embedded_runtime()`:
    ///
    /// ```rust,ignore
    /// let sandbox = Sandbox::builder()
    ///     .with_embedded_runtime()
    ///     .with_package("/path/to/requests-2.31.0-py3-none-any.whl")?
    ///     .build()?;
    /// ```
    ///
    /// # Packages with native extensions
    ///
    /// For packages containing native extensions (like numpy), the extensions are
    /// automatically registered for late-linking. A cache is set up automatically
    /// in the per-user eryx cache directory for fast subsequent sandbox creations:
    ///
    /// ```rust,ignore
    /// let sandbox = Sandbox::builder()
    ///     .with_package("/path/to/numpy-wasi.tar.gz")?
    ///     .build()?;  // Caching is automatic!
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The package format cannot be detected
    /// - The archive cannot be read or extracted
    pub fn with_package(mut self, path: impl AsRef<std::path::Path>) -> Result<Self, Error> {
        let package = crate::package::ExtractedPackage::from_path(path)?;

        tracing::info!(
            name = %package.name,
            has_native_extensions = package.has_native_extensions,
            "Loaded package"
        );

        // Check for incompatible configuration
        #[cfg(not(feature = "native-extensions"))]
        if package.has_native_extensions {
            return Err(ErrorKind::Initialization(format!(
                "Package '{}' contains native extensions but the 'native-extensions' feature is not enabled. \
                 Either use a pure-Python package or enable the 'native-extensions' feature.",
                package.name
            )).into());
        }

        // Store the extracted package - native extensions will be registered at build()
        // time when we know the mount index for computing dlopen paths
        self.packages.push(package);

        Ok(self)
    }

    /// Load a Python package from raw bytes.
    ///
    /// This is useful when downloading packages from URLs. The format must be
    /// specified explicitly since it cannot be detected from bytes alone.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use eryx::{Sandbox, PackageFormat};
    ///
    /// // Download a package (using your preferred HTTP client)
    /// let bytes = reqwest::get("https://example.com/numpy-wasi.tar.gz")
    ///     .await?
    ///     .bytes()
    ///     .await?;
    ///
    /// let sandbox = Sandbox::builder()
    ///     .with_package_bytes(&bytes, PackageFormat::TarGz, "numpy")?
    ///     .build()?;
    /// ```
    ///
    /// # Arguments
    ///
    /// * `bytes` - The raw package bytes
    /// * `format` - The package format (Wheel or TarGz)
    /// * `name_hint` - Package name hint used if detection fails (e.g., "numpy")
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The format is `Directory` (not supported for bytes)
    /// - The archive cannot be read or extracted
    pub fn with_package_bytes(
        mut self,
        bytes: &[u8],
        format: crate::package::PackageFormat,
        name_hint: impl Into<String>,
    ) -> Result<Self, Error> {
        let package = crate::package::ExtractedPackage::from_bytes(bytes, format, name_hint)?;

        tracing::info!(
            name = %package.name,
            has_native_extensions = package.has_native_extensions,
            "Loaded package from bytes"
        );

        // Check for incompatible configuration
        #[cfg(not(feature = "native-extensions"))]
        if package.has_native_extensions {
            return Err(ErrorKind::Initialization(format!(
                "Package '{}' contains native extensions but the 'native-extensions' feature is not enabled. \
                 Either use a pure-Python package or enable the 'native-extensions' feature.",
                package.name
            )).into());
        }

        // Store the extracted package - native extensions will be registered at build()
        // time when we know the mount index for computing dlopen paths
        self.packages.push(package);

        Ok(self)
    }
}

// Language transitions
impl<L: GuestLanguage, R> SandboxBuilder<L, R> {
    /// Run JavaScript instead.
    ///
    /// The language-neutral configuration (runtime source, callbacks, limits,
    /// network, secrets, ...) carries over. With the `embedded` and
    /// `javascript` features, the embedded JavaScript runtime is used; otherwise
    /// supply one with [`with_wasm_file()`](SandboxBuilder::with_wasm_file) or a
    /// precompiled equivalent, or [`build()`](SandboxBuilder::build) fails with
    /// [`ErrorKind::MissingRuntime`]. Python-only options set earlier make
    /// `build()` fail.
    #[must_use]
    pub fn javascript(self) -> SandboxBuilder<JavaScript, R> {
        self.transition()
    }

    /// Run the shell instead. See [`javascript()`](SandboxBuilder::javascript)
    /// for what carries over; the embedded shell runtime needs the `embedded`
    /// and `shell` features.
    ///
    /// Each callback is a shell command: `weather London --days 3`,
    /// `weather --json '{"city": "London"}'` or `invoke weather '{...}'`.
    /// Flag values are typed by the callback's parameters schema, the host
    /// binds positional arguments to its properties in order, and the result
    /// goes to stdout.
    /// The command exits 0 on success, 1 when the callback fails, 2 on a usage
    /// error, and 127 for `invoke` of an unknown name. A suspending callback
    /// stops the whole script. The book's "Callbacks in the Shell" section has
    /// the full rules.
    #[must_use]
    pub fn shell(self) -> SandboxBuilder<Shell, R> {
        self.transition()
    }
}

/// External commands, for the shell.
impl<R> SandboxBuilder<Shell, R> {
    /// Let the shell run `command` as the external command `name`.
    ///
    /// The shell finds it after its functions, builtins and callbacks, and
    /// runs it as a child process with `argv[0]` set to `name`. The child
    /// sees the sandbox's VFS mounts (with `unstable-vfs`, plus its own from
    /// `Command::with_mount`) and nothing else of the host, and has no
    /// network unless
    /// [`with_child_network`](Self::with_child_network) gives it some.
    /// Registering a name again replaces it.
    ///
    /// ```rust,ignore
    /// let curl = Command::from_file("curl.wasm")?;
    /// let sandbox = Sandbox::embedded().shell().with_command("curl", curl).build()?;
    /// ```
    #[must_use]
    pub fn with_command(mut self, name: impl Into<String>, command: Command) -> Self {
        self.commands.insert(name.into(), command);
        self
    }

    /// Register one command under several names, e.g. a multicall binary
    /// such as uutils coreutils, which picks the tool from `argv[0]`. It is
    /// compiled once, however many names it gets.
    ///
    /// ```rust,ignore
    /// let coreutils = Command::from_file("coreutils.wasm")?;
    /// let sandbox = Sandbox::embedded()
    ///     .shell()
    ///     .with_commands(["cat", "head", "sort"], coreutils)
    ///     .build()?;
    /// ```
    #[must_use]
    pub fn with_commands<I, S>(mut self, names: I, command: Command) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for name in names {
            self.commands.insert(name.into(), command.clone());
        }
        self
    }

    /// Let the commands' child processes reach the network (default
    /// [`ChildNetwork::None`](crate::ChildNetwork::None): no network).
    ///
    /// Children bring their own TLS, so they go through a forward proxy on
    /// the host that enforces the sandbox's [`NetConfig`](crate::NetConfig)
    /// (narrowed, with [`ChildNetwork::Narrow`](crate::ChildNetwork::Narrow))
    /// as `eryx:net` does for the guest: host and address checks, HTTP
    /// rules, and secret substitution. Each child gets `HTTPS_PROXY` and
    /// `HTTP_PROXY` (and their lowercase forms) pointing at the proxy, its
    /// CA certificate at `/etc/ssl/certs/ca-certificates.crt` (read-only),
    /// with `SSL_CERT_FILE`, `CURL_CA_BUNDLE`, `REQUESTS_CA_BUNDLE` and
    /// `NODE_EXTRA_CA_CERTS` naming it, and an env var with each secret's
    /// placeholder. It may connect to the proxy and nothing else. Only
    /// HTTP/1.1 is proxied; see [`Command::allow_tunnels`] for other
    /// protocols. The proxy lives for one execution.
    ///
    /// A command can have less (see [`Command::with_network`], and
    /// [`CommandOptions::with_network`](crate::CommandOptions::with_network)
    /// for one execution), never more.
    ///
    /// Needs [`with_network`](Self::with_network): [`build`](Self::build)
    /// fails without it. A [`SandboxPool`](crate::SandboxPool)'s sandboxes
    /// use each lease's network
    /// ([`PooledSandbox::with_network`](crate::PooledSandbox::with_network))
    /// instead: [`SandboxPool::new`](crate::SandboxPool::new) sets that up,
    /// and sandboxes for [`SandboxPool::with_builder`](crate::SandboxPool::with_builder)
    /// need [`with_network_per_lease`](Self::with_network_per_lease).
    /// Children of a lease without one stay offline.
    #[must_use]
    pub fn with_child_network(mut self, network: crate::net::ChildNetwork) -> Self {
        self.child_network = network;
        self
    }

    /// Build this sandbox for a [`SandboxPool::with_builder`](crate::SandboxPool::with_builder)
    /// pool whose leases set the network
    /// ([`PooledSandbox::with_network`](crate::PooledSandbox::with_network)),
    /// so [`with_child_network`](Self::with_child_network) needn't have
    /// [`with_network`](Self::with_network) at build time.
    /// [`SandboxPool::new`](crate::SandboxPool::new) does this itself.
    ///
    /// Fails closed: an execution without a network, such as a lease that
    /// didn't set one or a sandbox never given one with
    /// [`Sandbox::set_network`], gives children none
    /// (no proxy, no proxy env vars), whatever the child network and
    /// commands' networks say, and doesn't fail. Only an execution's
    /// [`CommandOptions::with_network`](crate::CommandOptions::with_network)
    /// giving a command network makes it fail to start.
    #[must_use]
    pub fn with_network_per_lease(mut self) -> Self {
        self.network_per_request = true;
        self
    }

    /// Give every execution's child processes `credential`: the child proxy
    /// adds it to their requests to its hosts, so they authenticate without
    /// the sandbox ever seeing the secret (see
    /// [`Credential`](crate::net::Credential)), and with
    /// [`for_script`](crate::net::Credential::for_script) the script's own
    /// requests get it too. For one execution, use
    /// [`ExecuteOptions::with_credential`]. A credential for children needs
    /// a child network; an execution fails to start if the credential is
    /// invalid or names a command that isn't registered, has no network or
    /// opens blind tunnels.
    ///
    /// Where it and an execution's own both apply to a request and set a
    /// header in common, the execution's wins, so a per-request token overrides
    /// a sandbox-wide default. Between the sandbox's own, the one given
    /// first wins.
    #[must_use]
    pub fn with_credential(mut self, credential: crate::net::Credential) -> Self {
        self.credentials.push(Arc::new(credential));
        self
    }

    /// Leave out the embedded shell's default commands (uutils coreutils,
    /// with the `coreutils` feature, and `sh`/`bash` for the commands that
    /// spawn them, see [`Command::guest`](crate::Command::guest)), so only
    /// commands registered with [`with_command`](Self::with_command) run.
    #[must_use]
    pub fn without_embedded_commands(mut self) -> Self {
        self.embedded_commands = false;
        self
    }
}

// Methods available in ANY state
impl<L: GuestLanguage, R> SandboxBuilder<L, R> {
    /// Add a runtime library (callbacks + preamble + stubs).
    ///
    /// A library's callbacks work in every guest language. Its preamble and
    /// type stubs are Python: for another language, [`build`](Self::build)
    /// fails if the library has a preamble, and the stubs are unused.
    ///
    /// A callback name registered twice makes [`build`](Self::build) fail.
    #[must_use]
    pub fn with_library(mut self, library: RuntimeLibrary) -> Self {
        // Add callbacks from the library
        for callback in library.callbacks {
            insert_callback(
                &mut self.callbacks,
                &mut self.duplicate_callback,
                Arc::from(callback),
            );
        }

        // Append preamble
        if !library.python_preamble.is_empty() {
            if !self.preamble.is_empty() {
                self.preamble.push('\n');
            }
            self.preamble.push_str(&library.python_preamble);
        }

        // Append type stubs
        if !library.type_stubs.is_empty() {
            if !self.type_stubs.is_empty() {
                self.type_stubs.push('\n');
            }
            self.type_stubs.push_str(&library.type_stubs);
        }

        self
    }

    /// Add individual callbacks.
    ///
    /// A callback name registered twice makes [`build`](Self::build) fail.
    #[must_use]
    pub fn with_callbacks(mut self, callbacks: Vec<Box<dyn Callback>>) -> Self {
        for callback in callbacks {
            insert_callback(
                &mut self.callbacks,
                &mut self.duplicate_callback,
                Arc::from(callback),
            );
        }
        self
    }

    /// Add a single callback.
    ///
    /// A callback name registered twice makes [`build`](Self::build) fail,
    /// as does one the guest already uses itself, which the callback could
    /// otherwise only be reached through `invoke()` under: a JavaScript
    /// global (`fetch`, `crypto`, ...), including the first part of a dotted
    /// name, or a shell builtin or command. A Python builtin is logged as a
    /// warning for now.
    #[must_use]
    pub fn with_callback(mut self, callback: impl Callback + 'static) -> Self {
        insert_callback(
            &mut self.callbacks,
            &mut self.duplicate_callback,
            Arc::new(callback),
        );
        self
    }

    /// Install the callbacks under `namespace` (#964) rather than as
    /// top-level names: with `"tools"`, a callback `get_time` is
    /// `await tools.get_time()` in Python and JavaScript and the command
    /// `tools.get_time` in the shell, and a prefix callback `mcp.*` is
    /// `tools.mcp.<server>.<tool>`. Off by default.
    ///
    /// Only the namespace then has to stay clear of the guest's own names
    /// (see [`with_callback`](Self::with_callback)), and it applies to
    /// callbacks a pool sets per request as well. The callbacks themselves
    /// still see their own names; `list_callbacks()`, trace events and
    /// callback journals show the namespaced ones. So does code that calls
    /// them: a library's preamble or type stubs
    /// ([`with_library`](Self::with_library)) that call `get_time()` or
    /// `invoke("get_time")` must say `tools.get_time()` instead.
    ///
    /// [`build`](Self::build) fails unless `namespace` is an identifier
    /// (`[A-Za-z_][A-Za-z0-9_]*`).
    #[must_use]
    pub fn with_callback_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.callback_namespace = Some(namespace.into());
        self
    }

    /// Set a trace handler for execution progress.
    #[must_use]
    pub fn with_trace_handler<H: TraceHandler + 'static>(mut self, handler: H) -> Self {
        self.trace_handler = Some(Arc::new(handler));
        self
    }

    /// Configure whether execution trace events are collected in the result.
    ///
    /// Trace collection is disabled by default. It installs Python's
    /// `sys.settrace` hook, which fires on every line, call and return in the
    /// guest, so its cost scales with the amount of Python executed rather
    /// than with sandbox setup. Measured on a Ryzen 9 7950X (wasmtime 48,
    /// fresh instance per call), enabled vs disabled:
    ///
    /// | Workload | On | Off |
    /// |---|---|---|
    /// | `pass` | 1.28 ms | 1.08 ms |
    /// | `json.loads` + `string.Template(...).substitute(...)` | 3.7 ms | 0.9 ms |
    /// | `sum(i * i for i in range(20_000))` | 369 ms | 3.8 ms |
    ///
    /// Enable it only if you read [`ExecuteResult::trace`]:
    ///
    /// ```rust,ignore
    /// let sandbox = Sandbox::embedded().with_trace_collection(true).build()?;
    /// ```
    ///
    /// Each execution keeps at most 16 MiB of trace events; later events
    /// are dropped.
    ///
    /// This also applies to [`InProcessSession`](crate::session::InProcessSession)s
    /// created from the sandbox. A configured [`TraceHandler`] always keeps
    /// tracing enabled regardless of this setting; only the retention of
    /// events in the result is controlled here.
    #[must_use]
    pub const fn with_trace_collection(mut self, enabled: bool) -> Self {
        self.collect_trace = enabled;
        self
    }

    /// Set an output handler for streaming stdout.
    #[must_use]
    pub fn with_output_handler<H: OutputHandler + 'static>(mut self, handler: H) -> Self {
        self.output_handler = Some(Arc::new(handler));
        self
    }

    /// Set resource limits.
    #[must_use]
    pub const fn with_resource_limits(mut self, limits: ResourceLimits) -> Self {
        self.resource_limits = limits;
        self
    }

    /// Set the name of the user variable captured as the structured result.
    ///
    /// After each `execute()`, the variable with this name is read from the script's
    /// namespace, JSON-serialized, and returned as [`ExecuteResult::result`]. If the
    /// value is not JSON-serializable, [`ExecuteResult::result_error`] explains why and
    /// `result` is `None` — execution still succeeds. Defaults to `"result"`.
    #[must_use]
    pub fn with_result_variable(mut self, name: impl Into<String>) -> Self {
        self.result_variable = name.into();
        self
    }

    /// Enable TLS networking with the given configuration.
    ///
    /// This allows Python code in the sandbox to make HTTPS requests using
    /// libraries like `requests` or `httpx`. The configuration controls which
    /// hosts are allowed, connection limits, and timeouts.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use eryx::{Sandbox, NetConfig};
    ///
    /// let sandbox = Sandbox::embedded()
    ///     .with_network(NetConfig::default())
    ///     .build()?;
    ///
    /// // Python code can now use requests/httpx
    /// sandbox.execute(r#"
    /// import requests
    /// r = requests.get("https://httpbin.org/get")
    /// print(r.status_code)
    /// "#).await?;
    /// ```
    ///
    /// # Security
    ///
    /// By default, connections to localhost and private networks (RFC1918) are blocked.
    /// Use [`NetConfig::allow_localhost`] or [`NetConfig::permissive`] for testing.
    #[must_use]
    pub fn with_network(mut self, config: crate::net::NetConfig) -> Self {
        self.net_config = Some(config);
        self
    }

    /// Add a secret that will be substituted at the network boundary.
    ///
    /// The sandbox will receive a placeholder via environment variable,
    /// and the real value will be injected only when making HTTP requests
    /// to allowed hosts.
    ///
    /// Placeholders are automatically scrubbed from stdout/stderr/files to
    /// prevent leakage (see [`scrub_stdout`](Self::scrub_stdout),
    /// [`scrub_stderr`](Self::scrub_stderr), [`scrub_files`](Self::scrub_files)).
    ///
    /// # Arguments
    ///
    /// * `name` - Environment variable name (e.g., "OPENAI_API_KEY")
    /// * `value` - The real secret value
    /// * `allowed_hosts` - Host patterns where this secret can be used.
    ///   Supports wildcards: `*.example.com`, `api.*.com`.
    ///
    /// # `allowed_hosts` Behavior
    ///
    /// - **Empty `allowed_hosts`**: Falls back to `NetConfig.allowed_hosts`, as
    ///   long as `allow_all_hosts` is off.
    /// - A secret with no hosts either way makes [`build`](Self::build) fail
    ///   when networking is enabled: it is never sent to "any host".
    ///
    /// # Security
    ///
    /// - Sandboxed code only sees a placeholder like `ERYX_SECRET_PLACEHOLDER_abc123`,
    ///   in `os.environ` (Python) or `process.env` (JavaScript)
    /// - Real value is substituted transparently when making HTTPS requests
    /// - Host checks use the TCP connection target; the TLS server name and any
    ///   HTTP `Host` header must name that same host
    /// - The real value is replaced by the placeholder in data read back from
    ///   the network
    /// - Placeholders are scrubbed from all outputs by default
    /// - Secrets are ephemeral (regenerated on each sandbox creation)
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let sandbox = Sandbox::embedded()
    ///     .with_secret("OPENAI_API_KEY", "sk-real-key", vec!["api.openai.com"])
    ///     .with_network(NetConfig::default().allow_host("api.openai.com"))
    ///     .build()?;
    ///
    /// // Python code:
    /// // key = os.environ["OPENAI_API_KEY"]  # Gets placeholder
    /// // requests.get("https://api.openai.com", headers={"Authorization": f"Bearer {key}"})
    /// // # Real key is injected transparently
    /// ```
    #[must_use]
    pub fn with_secret(
        self,
        name: impl Into<String>,
        value: impl Into<String>,
        allowed_hosts: Vec<String>,
    ) -> Self {
        self.with_secret_config(
            name,
            crate::secrets::SecretConfig::new(value, allowed_hosts),
        )
    }

    /// Add a secret configured with [`SecretConfig`](crate::SecretConfig),
    /// e.g. one limited to a header with
    /// [`only_in_header`](crate::SecretConfig::only_in_header). Otherwise as
    /// [`with_secret`](Self::with_secret).
    #[must_use]
    pub fn with_secret_config(
        mut self,
        name: impl Into<String>,
        secret: crate::secrets::SecretConfig,
    ) -> Self {
        self.secrets.insert(name.into(), secret);
        self
    }

    /// Set the environment variable `name` to `value` for every execution:
    /// in `os.environ` (Python), `process.env` (JavaScript), or exported in
    /// the shell, so its commands inherit it. For ordinary configuration,
    /// such as `GIT_AUTHOR_NAME`: the value isn't a secret, so it isn't
    /// scrubbed from output and the code can print it. Put secrets in
    /// [`with_secret`](Self::with_secret). Setting a name again replaces its
    /// value.
    ///
    /// [`build`](Self::build) fails if `name` doesn't match
    /// `[A-Za-z_][A-Za-z0-9_]*`, is one the sandbox sets itself (`HOME`,
    /// `PATH`, `PWD`, `USER`, `TMPDIR`, `TERM`, `LANG`, `LC_ALL`), one the
    /// shell manages (`UID`, `RANDOM`, `SHELLOPTS`, any `BASH*`, ...) or a
    /// secret's, or if `value` contains a NUL byte. The same names are
    /// refused in every language.
    #[must_use]
    pub fn with_env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }

    /// Control stdout scrubbing (default: All when secrets configured).
    ///
    /// Accepts `bool` (for convenience) or `OutputScrubPolicy` (for future extensibility).
    ///
    /// When enabled, secret placeholders are replaced with `[REDACTED]` in stdout.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// .scrub_stdout(true)   // Enable scrubbing (default)
    /// .scrub_stdout(false)  // Disable for debugging
    /// ```
    #[must_use]
    pub fn scrub_stdout(mut self, policy: impl Into<crate::secrets::OutputScrubPolicy>) -> Self {
        self.scrub_stdout = policy.into();
        self
    }

    /// Control stderr scrubbing (default: All when secrets configured).
    ///
    /// Accepts `bool` (for convenience) or `OutputScrubPolicy` (for future extensibility).
    ///
    /// When enabled, secret placeholders are replaced with `[REDACTED]` in stderr.
    #[must_use]
    pub fn scrub_stderr(mut self, policy: impl Into<crate::secrets::OutputScrubPolicy>) -> Self {
        self.scrub_stderr = policy.into();
        self
    }

    /// Control scrubbing of the structured `result` channel (default: `false`).
    ///
    /// Unlike stdout/stderr — which are scrubbed by default because they tend to be
    /// surfaced to humans/LLMs — the `result` (and `result_error`) field is a
    /// programmatic side channel, so secret-placeholder scrubbing is opt-in. When
    /// enabled, placeholders in [`ExecuteResult::result`] and
    /// [`ExecuteResult::result_error`] are replaced with `[REDACTED]`.
    #[must_use]
    pub fn scrub_result(mut self, enabled: bool) -> Self {
        self.scrub_result = enabled;
        self
    }

    /// Control file scrubbing (default: All when secrets configured).
    ///
    /// Accepts `bool` or `FileScrubPolicy` for forward compatibility.
    ///
    /// When enabled, secret placeholders are replaced with `[REDACTED]` when
    /// writing files to the VFS.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Phase 1: Simple boolean
    /// .scrub_files(true)
    ///
    /// // Path-based policies (experimental)
    /// .scrub_files(FileScrubPolicy::except(vec!["/tmp/cache/*"]))
    /// ```
    #[must_use]
    pub fn scrub_files(mut self, policy: impl Into<crate::secrets::FileScrubPolicy>) -> Self {
        self.scrub_files = policy.into();
        self
    }

    /// Add a host filesystem volume mount.
    ///
    /// Mounts a host directory into the sandbox at the specified guest path,
    /// using cap-std for capability-based security.
    #[cfg(feature = "unstable-vfs")]
    #[must_use]
    pub fn with_volume(mut self, volume: crate::session::VolumeMount) -> Self {
        self.volumes.push(volume);
        self
    }

    /// Add multiple host filesystem volume mounts.
    #[cfg(feature = "unstable-vfs")]
    #[must_use]
    pub fn with_volumes(
        mut self,
        volumes: impl IntoIterator<Item = crate::session::VolumeMount>,
    ) -> Self {
        self.volumes.extend(volumes);
        self
    }

    /// Mount `environment` (a package set built ahead of time; see
    /// [`crate::environment`]) read-only into the sandbox, so its code can
    /// import what it exports: `import { z } from "zod"` in JavaScript.
    ///
    /// [`build()`](SandboxBuilder::build) fails if the environment is for
    /// another language, or if it no longer hashes to what it did when it
    /// was loaded (load it with
    /// [`Environment::load_expecting`](crate::environment::Environment::load_expecting)
    /// to pin a hash). Each sandbox built from this builder, and each one a
    /// pool or factory makes from it, checks again.
    #[cfg(feature = "environment")]
    #[must_use]
    pub fn with_environment(mut self, environment: &crate::environment::Environment) -> Self {
        self.environment = Some(PinnedEnvironment {
            root: environment.root().to_path_buf(),
            hash: environment.manifest().content.hash.clone(),
            language: environment.manifest().language,
        });
        self
    }
}

// Build only available once a runtime is configured
impl<L: GuestLanguage> SandboxBuilder<L, state::Has> {
    /// Convert this builder into a reusable factory closure.
    ///
    /// The factory keeps the wasm source, language, stdlib and library paths,
    /// result variable, trace-collection setting, callback namespace and shell
    /// commands, and builds fresh sandboxes from them on demand. Anything else
    /// would be silently lost
    /// (per-request settings are reset whenever a sandbox returns to the
    /// pool, and the rest is not carried over), so builders that set it are
    /// rejected; use [`SandboxPool::with_builder`](crate::SandboxPool::with_builder)
    /// for those.
    ///
    /// This is used by [`SandboxPool`](crate::SandboxPool) to recreate sandboxes
    /// since `build()` consumes the builder.
    ///
    /// # Errors
    ///
    /// Returns an error naming the settings the factory would drop.
    pub(crate) fn into_factory(
        self,
    ) -> Result<Box<dyn Fn() -> Result<Sandbox, Error> + Send + Sync>, Error> {
        let dropped = self.settings_dropped_by_factory();
        if !dropped.is_empty() {
            return Err(ErrorKind::Initialization(format!(
                "SandboxPool::new cannot keep these builder settings: {}. Set callbacks, \
                 handlers and resource limits on each PooledSandbox, or use \
                 SandboxPool::with_builder to build every sandbox yourself",
                dropped.join(", ")
            ))
            .into());
        }

        let wasm_source = match self.wasm_source {
            // Share the bytes between sandboxes instead of copying them each time.
            #[cfg(any(feature = "embedded", feature = "preinit"))]
            WasmSource::PrecompiledBytes(bytes) => {
                WasmSource::PrecompiledArtifact(PrecompiledArtifact::new(bytes))
            }
            source => source,
        };
        let stdlib_path = self.stdlib_path;
        let library_path = self.library_path;
        #[cfg(feature = "environment")]
        let environment = self.environment;
        let result_variable = self.result_variable;
        let collect_trace = self.collect_trace;
        let commands = self.commands;
        let embedded_commands = self.embedded_commands;
        let child_network = self.child_network;
        let credentials = self.credentials;
        let callback_namespace = self.callback_namespace;

        Ok(Box::new(move || {
            let mut builder = SandboxBuilder::new();
            builder.wasm_source = wasm_source.clone();
            builder.stdlib_path = stdlib_path.clone();
            builder.library_path = library_path.clone();
            #[cfg(feature = "environment")]
            {
                builder.environment = environment.clone();
            }
            builder.result_variable = result_variable.clone();
            builder.collect_trace = collect_trace;
            builder.commands = commands.clone();
            builder.embedded_commands = embedded_commands;
            // Each lease sets the network (PooledSandbox::with_network);
            // without one, children stay offline.
            builder.child_network = child_network.clone();
            builder.credentials = credentials.clone();
            builder.callback_namespace = callback_namespace.clone();
            builder.network_per_request = true;
            builder.transition::<L, state::Has>().build()
        }))
    }

    /// Names of the settings [`into_factory`](Self::into_factory) cannot keep.
    fn settings_dropped_by_factory(&self) -> Vec<&'static str> {
        let mut dropped = Vec::new();
        if !self.callbacks.is_empty() {
            dropped.push("callbacks");
        }
        if !self.preamble.is_empty() || !self.type_stubs.is_empty() {
            dropped.push("libraries/preamble");
        }
        if self.trace_handler.is_some() {
            dropped.push("trace handler");
        }
        if self.output_handler.is_some() {
            dropped.push("output handler");
        }
        if self.resource_limits != ResourceLimits::default() {
            dropped.push("resource limits");
        }
        if !self.packages.is_empty() {
            dropped.push("packages");
        }
        #[cfg(feature = "native-extensions")]
        if !self.native_extensions.is_empty() {
            dropped.push("native extensions");
        }
        #[cfg(feature = "native-extensions")]
        if self.cache.is_some() || self.filesystem_cache.is_some() {
            dropped.push("component cache");
        }
        if self.net_config.is_some() {
            dropped.push("network");
        }
        // Scrub policies only matter with secrets.
        if !self.secrets.is_empty() {
            dropped.push("secrets");
        }
        #[cfg(feature = "unstable-vfs")]
        if !self.volumes.is_empty() {
            dropped.push("volumes");
        }
        dropped
    }

    /// Build the sandbox.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No WASM component was specified and no default is available
    /// - The WASM component cannot be loaded
    /// - The WebAssembly runtime fails to initialize
    /// - Two callbacks (including those from libraries) share a name
    ///
    /// # Native Extensions
    ///
    /// If native extensions are registered (via `with_native_extension()` or
    /// `with_package()` with `.so` files), late-linking is used automatically.
    /// This overrides any `with_embedded_runtime()` setting since native
    /// extensions must be linked into the runtime.
    #[allow(unused_mut)] // mut needed when native-extensions feature is enabled
    #[tracing::instrument(
        name = "SandboxBuilder::build",
        skip(self),
        fields(
            callbacks = self.callbacks.len(),
            packages = self.packages.len(),
            has_trace_handler = self.trace_handler.is_some(),
            timeout = ?self.resource_limits.execution_timeout,
            fuel_limit = ?self.resource_limits.max_fuel,
        )
    )]
    pub fn build(mut self) -> Result<Sandbox, Error> {
        check_duplicate_callback(self.duplicate_callback.take())?;
        if let Some(ns) = &self.callback_namespace {
            crate::callback::NamespacedCallback::check_namespace(ns)?;
            self.callbacks = std::mem::take(&mut self.callbacks)
                .into_values()
                .map(|cb| {
                    let cb = crate::callback::NamespacedCallback::new(ns, cb)?;
                    Ok((cb.name().to_string(), Arc::new(cb) as Arc<dyn Callback>))
                })
                .collect::<Result<_, Error>>()?;
        }
        self.check_language()?;
        let preamble = language_preamble(L::LANGUAGE, &self.secrets, &self.env, &self.preamble)?;
        crate::secrets::check_placeholders(&self.secrets).map_err(ErrorKind::Initialization)?;
        if let Some(net) = &self.net_config {
            net.validate().map_err(ErrorKind::Initialization)?;
            net.check_secret_hosts(&self.secrets)
                .map_err(ErrorKind::Initialization)?;
        }

        // First, compute mount indices and register native extensions from packages
        // with correct dlopen paths. Mount index 0 is reserved for explicit site-packages.
        #[cfg(feature = "native-extensions")]
        {
            let start_index = usize::from(self.library_path.is_some());
            for (pkg_idx, package) in self.packages.iter().enumerate() {
                let mount_index = start_index + pkg_idx;
                for ext in &package.native_extensions {
                    let dlopen_path = format!(
                        "{}/{}",
                        crate::wasm::site_packages_mount_path(mount_index),
                        ext.relative_path
                    );
                    self.native_extensions
                        .push(eryx_runtime::linker::NativeExtension::new(
                            dlopen_path,
                            ext.bytes.clone(),
                        ));
                }
            }
        }

        // Set up default cache for native extensions if none specified
        // This avoids re-linking on every sandbox creation
        #[cfg(all(feature = "native-extensions", feature = "embedded"))]
        if !self.native_extensions.is_empty()
            && self.filesystem_cache.is_none()
            && self.cache.is_none()
        {
            match crate::cache::default_cache_root().and_then(|root| {
                crate::cache::FilesystemCache::new(root.join("components"))
                    .map_err(|e| ErrorKind::Initialization(e.to_string()).into())
            }) {
                Ok(cache) => {
                    tracing::debug!(?cache, "Using default cache directory");
                    self.filesystem_cache = Some(cache.clone());
                    self.cache = Some(Arc::new(cache));
                }
                Err(e) => tracing::warn!(error = %e, "Component cache disabled"),
            }
        }

        // If native extensions are specified, use late-linking to create the component.
        // This OVERRIDES any wasm_source setting (including embedded runtime) because
        // native extensions must be linked into the runtime at this point.
        #[cfg(feature = "native-extensions")]
        let executor = if !self.native_extensions.is_empty() {
            // Warn if user explicitly set embedded runtime - it will be ignored
            #[cfg(feature = "embedded")]
            if matches!(self.wasm_source, WasmSource::EmbeddedRuntime) {
                tracing::info!(
                    "Native extensions detected - using late-linking instead of embedded runtime"
                );
            }
            self.build_executor_with_extensions()?
        } else {
            self.build_executor_from_source()?
        };

        #[cfg(not(feature = "native-extensions"))]
        let executor = self.build_executor_from_source()?;

        // Determine the stdlib path: explicit > embedded > auto-detected. A
        // failure to extract the embedded stdlib is an error rather than a
        // reason to go looking for a possibly mismatched one on disk. Only
        // Python has a stdlib.
        let stdlib_path = match (L::LANGUAGE, self.stdlib_path.clone()) {
            (Language::Python, None) => Some(default_python_stdlib()?),
            (_, path) => path,
        };

        // Collect all library paths: explicit path first, then package paths
        let mut library_paths = Vec::new();
        if let Some(explicit_path) = self.library_path.clone() {
            library_paths.push(explicit_path);
        }
        for package in &self.packages {
            library_paths.push(package.python_path.clone());
        }

        let executor = executor.with_language(L::LANGUAGE);
        let executor = match stdlib_path {
            Some(stdlib) => executor.with_stdlib(&stdlib),
            None => executor,
        };
        let executor = library_paths
            .into_iter()
            .fold(executor, |exec, path| exec.with_library_path(&path));
        #[cfg(feature = "environment")]
        let executor = match &self.environment {
            Some(pinned) => {
                let environment = check_environment(pinned, L::LANGUAGE)?;
                executor.with_environment(environment.root())
            }
            None => executor,
        };

        // The embedded shell runs the embedded coreutils, except where a
        // command of the same name was registered.
        #[cfg(all(feature = "embedded", feature = "coreutils"))]
        let commands = {
            let mut commands = self.commands;
            if L::LANGUAGE == Language::Shell
                && self.embedded_commands
                && matches!(self.wasm_source, WasmSource::EmbeddedRuntime)
            {
                let coreutils = crate::embedded::coreutils()?;
                for tool in crate::embedded::COREUTILS_TOOLS {
                    commands.insert_if_absent(tool, &coreutils);
                }
                // `sh`/`bash` for commands that run them (git's aliases and
                // hooks); the shell itself runs them in its own guest.
                #[cfg(feature = "shell")]
                {
                    let sh = crate::embedded::shell_command()?;
                    for name in ["sh", "bash"] {
                        commands.insert_if_absent(name, &sh);
                    }
                }
            }
            commands
        };
        #[cfg(not(all(feature = "embedded", feature = "coreutils")))]
        let commands = self.commands;
        crate::reserved::check(
            L::LANGUAGE,
            self.callbacks.keys().map(String::as_str),
            commands_not_replaced(&self.callbacks, commands.registered_names()),
        )?;

        // Apply the configured result-capture variable name, and hand the
        // executor the packages whose directories it mounts.
        if let crate::net::ChildNetwork::Narrow(config) = &self.child_network {
            config
                .validate()
                .map_err(|e| ErrorKind::Initialization(format!("child network: {e}")))?;
        }
        if !matches!(self.child_network, crate::net::ChildNetwork::None)
            && self.net_config.is_none()
            && !self.network_per_request
        {
            return Err(ErrorKind::Initialization(
                "with_child_network needs with_network: children use the sandbox's network policy"
                    .to_string(),
            )
            .into());
        }
        commands.check_networks(!matches!(
            self.child_network,
            crate::net::ChildNetwork::None
        ))?;
        let executor = executor
            .with_result_variable(self.result_variable)
            .with_commands(commands)
            .with_child_network(self.child_network)
            .with_credentials(self.credentials)
            .with_packages(self.packages);

        let built = Arc::new(PerRequestSettings {
            callbacks: Arc::new(self.callbacks),
            trace_handler: self.trace_handler,
            output_handler: self.output_handler,
            resource_limits: self.resource_limits,
            preamble,
            net_config: self.net_config,
            secrets: self.secrets,
            #[cfg(feature = "unstable-vfs")]
            volumes: self.volumes.clone(),
        });
        Ok(Sandbox {
            executor: Arc::new(executor),
            callbacks: Arc::clone(&built.callbacks),
            callback_namespace: self.callback_namespace,
            preamble: built.preamble.clone(),
            library_preamble: self.preamble,
            type_stubs: self.type_stubs,
            trace_handler: built.trace_handler.clone(),
            collect_trace: self.collect_trace,
            output_handler: built.output_handler.clone(),
            resource_limits: built.resource_limits.clone(),
            net_config: built.net_config.clone(),
            secrets: built.secrets.clone(),
            env: self.env,
            scrub_stdout: self.scrub_stdout,
            scrub_stderr: self.scrub_stderr,
            scrub_result: self.scrub_result,
            scrub_files: self.scrub_files,
            #[cfg(feature = "unstable-vfs")]
            volumes: self.volumes,
            #[cfg(feature = "unstable-vfs")]
            vfs_storage: None,
            built,
        })
    }

    /// Check that the selected language can run with this configuration.
    fn check_language(&self) -> Result<(), Error> {
        let language = L::LANGUAGE;
        if language == Language::Python {
            return Ok(());
        }
        let uses_embedded = match &self.wasm_source {
            WasmSource::None => true,
            #[cfg(feature = "embedded")]
            WasmSource::EmbeddedRuntime => true,
            _ => false,
        };
        #[cfg(feature = "embedded")]
        let embedded = crate::embedded::has_runtime(language);
        #[cfg(not(feature = "embedded"))]
        let embedded = false;
        if uses_embedded && !embedded {
            return Err(ErrorKind::MissingRuntime { language }.into());
        }
        let mut python_only = Vec::new();
        if self.stdlib_path.is_some() {
            python_only.push("a stdlib");
        }
        if self.library_path.is_some() {
            python_only.push("site-packages");
        }
        if !self.packages.is_empty() {
            python_only.push("packages");
        }
        #[cfg(feature = "native-extensions")]
        if !self.native_extensions.is_empty() {
            python_only.push("native extensions");
        }
        if !python_only.is_empty() {
            return Err(ErrorKind::Initialization(format!(
                "{} are only supported for Python, not {language}",
                python_only.join(", ")
            ))
            .into());
        }
        Ok(())
    }

    /// Build executor from the configured WASM source.
    fn build_executor_from_source(&self) -> Result<Executor, Error> {
        let executor = match &self.wasm_source {
            WasmSource::Bytes(bytes) => Executor::from_binary(bytes)?,
            WasmSource::File(path) => Executor::from_file(path)?,

            #[cfg(any(feature = "embedded", feature = "preinit"))]
            WasmSource::PrecompiledBytes(bytes) => {
                // SAFETY: User is responsible for only using trusted pre-compiled bytes.
                // The `with_precompiled_bytes` method is already marked unsafe, so the
                // caller has acknowledged this responsibility.
                #[allow(unsafe_code)]
                unsafe {
                    Executor::from_precompiled(bytes)?
                }
            }

            #[cfg(any(feature = "embedded", feature = "preinit"))]
            WasmSource::PrecompiledArtifact(artifact) => {
                // SAFETY: User is responsible for only using trusted pre-compiled bytes.
                // The `with_precompiled_artifact` method is already marked unsafe, so
                // the caller has acknowledged this responsibility.
                #[allow(unsafe_code)]
                unsafe {
                    artifact.to_executor()?
                }
            }

            #[cfg(any(feature = "embedded", feature = "preinit"))]
            WasmSource::PrecompiledFile(source) => {
                // SAFETY: User is responsible for only using trusted pre-compiled files.
                // The `with_precompiled_file` method is already marked unsafe, so the
                // caller has acknowledged this responsibility.
                #[allow(unsafe_code)]
                unsafe {
                    source.to_executor()?
                }
            }

            #[cfg(feature = "embedded")]
            WasmSource::EmbeddedRuntime => {
                // Use the optimized path that leverages InstancePreCache
                Executor::from_embedded_runtime_for(L::LANGUAGE)?
            }

            WasmSource::None => {
                // If embedded feature is enabled, use it automatically as the default
                #[cfg(feature = "embedded")]
                {
                    tracing::debug!("No WASM source specified, using embedded runtime");
                    // Use the optimized path that leverages InstancePreCache
                    Executor::from_embedded_runtime_for(L::LANGUAGE)?
                }

                #[cfg(not(feature = "embedded"))]
                {
                    let msg = "No WASM component specified. Use with_wasm_bytes() or with_wasm_file(). \
                               Or enable the `embedded` feature for automatic runtime loading.";

                    return Err(ErrorKind::Initialization(msg.to_string()).into());
                }
            }
        };

        let stamp: Option<crate::wasm::LanguageStamp> = match &self.wasm_source {
            #[cfg(any(feature = "embedded", feature = "preinit"))]
            WasmSource::PrecompiledBytes(bytes) => crate::wasm::language_stamp(bytes),
            #[cfg(any(feature = "embedded", feature = "preinit"))]
            WasmSource::PrecompiledArtifact(artifact) => artifact.language_stamp(),
            #[cfg(any(feature = "embedded", feature = "preinit"))]
            WasmSource::PrecompiledFile(source) => source.language_stamp(),
            _ => None,
        };
        if let Some(stamp) = stamp {
            if stamp.language != L::LANGUAGE {
                return Err(ErrorKind::Initialization(format!(
                    "this precompiled runtime runs {}, but the sandbox is for {}",
                    stamp.language,
                    L::LANGUAGE
                ))
                .into());
            }
            stamp.check_guest()?;
        }

        Ok(executor)
    }

    /// Build executor with native extensions, using cache if available.
    ///
    /// When a cache is configured and the `embedded` feature is enabled,
    /// this will:
    /// 1. Check the cache for a pre-compiled component
    /// 2. If found, load from cache (fast path)
    /// 3. If not found, link extensions, pre-compile, cache, and return
    #[cfg(feature = "native-extensions")]
    fn build_executor_with_extensions(&self) -> Result<Executor, Error> {
        #[cfg(feature = "embedded")]
        use crate::cache::{CacheKey, InstancePreCache};

        #[cfg(feature = "embedded")]
        let cache_key = CacheKey::from_extensions(&self.native_extensions);

        // Tier 1: Check InstancePreCache first (fastest - just Clone)
        #[cfg(feature = "embedded")]
        if let Some(instance_pre) = InstancePreCache::global().get(&cache_key) {
            tracing::debug!(
                key = %cache_key.to_hex(),
                "instance_pre cache hit - returning cached executor"
            );
            return Executor::from_cached_instance_pre(instance_pre);
        }

        // Tier 2: Try filesystem cache (mmap-based, faster than bytes).
        // An entry that fails to load (corrupt, or built by an incompatible
        // engine) is relinked below, and the fresh `put` replaces it.
        #[cfg(feature = "embedded")]
        let mut cached_entry_failed = false;
        #[cfg(feature = "embedded")]
        if let Some(fs_cache) = &self.filesystem_cache
            && let Some(path) = fs_cache.get_path(&cache_key)
        {
            tracing::debug!(
                key = %cache_key.to_hex(),
                path = %path.display(),
                "component cache hit - loading via mmap"
            );
            // SAFETY: wasmtime does not validate pre-compiled code, so this
            // relies on the directory being trustworthy: either the default
            // cache, which `FilesystemCache::new` checked is private to this
            // user (and `get_path` skips entries others could have written),
            // or a directory the caller vouched for via the unsafe
            // `with_cache_dir`. Truncated or engine-incompatible entries are
            // rejected by wasmtime's header checks and relinked below.
            // Use with_key to populate InstancePreCache for future calls.
            #[allow(unsafe_code)]
            match unsafe { Executor::from_precompiled_file_with_key(&path, cache_key.clone()) } {
                Ok(executor) => return Ok(executor),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        path = %path.display(),
                        "cached component failed to load - relinking"
                    );
                    cached_entry_failed = true;
                }
            }
        }

        // Tier 2 (continued): Fall back to in-memory byte cache (for InMemoryCache users)
        #[cfg(feature = "embedded")]
        if let Some(cache) = &self.cache
            && !cached_entry_failed
        {
            if let Some(precompiled) = cache.get(&cache_key) {
                tracing::debug!(
                    key = %cache_key.to_hex(),
                    "component cache hit - loading from bytes"
                );
                // Load and populate InstancePreCache for future calls
                // SAFETY: the cache is the default private one or one the
                // caller vouched for via the unsafe `with_cache`/`with_cache_dir`.
                #[allow(unsafe_code)]
                match unsafe { Executor::from_precompiled(&precompiled) } {
                    Ok(executor) => {
                        InstancePreCache::global().put(cache_key, executor.instance_pre().clone());
                        return Ok(executor);
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        key = %cache_key.to_hex(),
                        "cached component failed to load - relinking"
                    ),
                }
            } else {
                tracing::debug!(
                    key = %cache_key.to_hex(),
                    "component cache miss - will link and compile"
                );
            }
        }

        // Cache miss or no cache - link the component
        let component_bytes =
            eryx_runtime::linker::link_with_extensions(&self.native_extensions)
                .map_err(|e| ErrorKind::Initialization(format!("late-linking failed: {e}")))?;

        // Pre-compile and cache if available
        #[cfg(feature = "embedded")]
        if let Some(cache) = &self.cache {
            let precompiled = Executor::precompile(&component_bytes)?;

            // Cache the pre-compiled bytes
            if let Err(e) = cache.put(&cache_key, precompiled.clone()) {
                tracing::warn!(
                    error = %e,
                    "failed to cache pre-compiled component"
                );
            } else {
                tracing::debug!(
                    key = %cache_key.to_hex(),
                    size = precompiled.len(),
                    "cached pre-compiled component"
                );
            }

            // Load from pre-compiled bytes and populate InstancePreCache
            // SAFETY: We just created these bytes from `precompile()` above.
            #[allow(unsafe_code)]
            let executor = unsafe { Executor::from_precompiled(&precompiled) }?;
            InstancePreCache::global().put(cache_key, executor.instance_pre().clone());
            return Ok(executor);
        }

        // No cache or embedded feature - create executor directly from linked bytes
        Executor::from_binary(&component_bytes)
    }
}

/// Result of a replay-aware execution via [`Sandbox::execute_with_journal`].
///
/// The [`journal`](Self::journal) is always present — even when
/// [`result`](Self::result) is an error or the run suspended — so a later
/// resubmission can replay every callback that completed.
#[derive(Debug)]
#[non_exhaustive]
pub struct ReplayOutcome {
    /// The execution result, exactly as [`Sandbox::execute`] would return it.
    ///
    /// When [`suspended`](Self::suspended) is `Some`, this is `Err` — the guest
    /// was halted (its fuel poisoned) the instant the callback suspended, so
    /// there is no normal output. Callers should branch on `suspended` first and
    /// treat this error as the expected consequence of a suspension rather than a
    /// failure.
    pub result: Result<ExecuteResult, Error>,
    /// The callback journal recorded during this run, in initiation order. The
    /// suspended callback itself is *not* recorded, so it re-runs live on resume.
    pub journal: CallbackJournal,
    /// How many callbacks were served from the previous journal (cache hits).
    pub replayed_callbacks: u32,
    /// Set when a callback requested suspension via
    /// [`CallbackError::Suspend`](crate::CallbackError::Suspend). Carries the
    /// callback name, arguments, and opaque reason so the caller can decide what
    /// to wait for before resuming with [`journal`](Self::journal).
    pub suspended: Option<SuspendedCallback>,
}

impl ReplayOutcome {
    /// Collect the outcome of a run that used `state`.
    pub(crate) fn from_state(
        state: &Mutex<ReplayState>,
        code: &str,
        result: Result<ExecuteResult, Error>,
    ) -> Self {
        let guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self {
            journal: guard.build_journal(code),
            replayed_callbacks: guard.replayed_count(),
            suspended: guard.suspended().cloned(),
            result,
        }
    }
}

/// Result of executing Python code in the sandbox.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExecuteResult {
    /// Complete stdout output as raw bytes (also streamed via `OutputHandler` if configured).
    pub stdout: Vec<u8>,
    /// Complete stderr output as raw bytes (also streamed via `OutputHandler` if configured).
    pub stderr: Vec<u8>,
    /// Collected trace events, empty unless enabled with
    /// [`SandboxBuilder::with_trace_collection`] (also streamed via
    /// `TraceHandler` if configured).
    pub trace: Vec<TraceEvent>,
    /// JSON-serialized value of the script's result variable (default name
    /// `result`, configurable via [`SandboxBuilder::with_result_variable`]), or
    /// `None` if the variable was not set.
    ///
    /// The variable is consumed (cleared from the namespace) after each execution,
    /// so in a persistent session a later run that does not set it reports `None`
    /// rather than re-reporting a stale value.
    pub result: Option<String>,
    /// Why result capture failed (e.g. the value was not JSON-serializable), or
    /// `None` when capture succeeded or no result variable was set.
    pub result_error: Option<String>,
    /// Whether a session lost its Python state before this run.
    ///
    /// An earlier call on the session was cancelled (its future dropped) or
    /// halted without a snapshot to roll back to, so the instance was reset:
    /// variables from before that call are gone, and the preamble ran again.
    /// Reported once, by the first successful run after the reset. Always
    /// `false` for [`Sandbox::execute`], which keeps no state.
    pub state_was_reset: bool,
    /// Whether trace events or streamed output chunks were dropped because
    /// the execution reached the per-stream limit (16 MiB of queued events
    /// each), so handlers and [`trace`](Self::trace) saw only part of it.
    /// `stdout`/`stderr` here are complete.
    pub stream_truncated: bool,
    /// Execution statistics.
    pub stats: ExecuteStats,
}

impl ExecuteResult {
    /// Decode stdout as UTF-8, replacing invalid sequences with U+FFFD.
    #[must_use]
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Decode stderr as UTF-8, replacing invalid sequences with U+FFFD.
    #[must_use]
    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// Try to decode stdout as valid UTF-8.
    pub fn stdout_utf8(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.stdout)
    }

    /// Try to decode stderr as valid UTF-8.
    pub fn stderr_utf8(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.stderr)
    }
}

/// Statistics about sandbox execution.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExecuteStats {
    /// Total execution time.
    pub duration: Duration,
    /// Number of callback invocations.
    pub callback_invocations: u32,
    /// Peak memory usage in bytes (if available): the guest instance's
    /// largest linear memory, plus what its child processes (shell commands,
    /// nested shells, `python3`) held at the same time. Children have a pool
    /// of their own, so this can exceed
    /// [`ResourceLimits::max_memory_bytes`](crate::ResourceLimits::max_memory_bytes),
    /// which limits the guest's. In a session, which keeps its instance,
    /// that's the peak so far, not just this execution's growth: linear
    /// memory never shrinks, so it never falls between executions.
    pub peak_memory_bytes: Option<u64>,
    /// Fuel consumed during execution (if fuel tracking is enabled).
    ///
    /// This measures the number of WASM instructions executed. The value
    /// is always present when the engine has fuel consumption enabled,
    /// regardless of whether a fuel limit was set.
    pub fuel_consumed: Option<u64>,
    /// Bytes the execution sent over the network, as the guest and its
    /// child processes wrote them.
    pub network_bytes_sent: u64,
    /// Bytes the execution received over the network, as the guest and its
    /// child processes read them.
    pub network_bytes_received: u64,
    /// How the execution's child commands ended (shell commands, nested
    /// shells, `python3`, however deep), with how many ended each way, most
    /// frequent first: the same `command` and `outcome` as
    /// `eryx_commands_total` counts, except that a name that wasn't found is
    /// kept if it looks like a command's (see
    /// [`CommandOutcome::command`](crate::process::CommandOutcome::command)).
    /// Empty when it ran none. A command still
    /// running when the execution returns (a background job it never waited
    /// for) is counted only by the metric, once it ends.
    pub command_outcomes: Vec<crate::process::CommandOutcome>,
}

/// Resource limits for sandbox execution.
///
/// Start from [`ResourceLimits::default()`] (or [`ResourceLimits::unlimited()`])
/// and adjust with the `with_*` methods:
///
/// ```rust
/// use std::time::Duration;
/// use eryx::ResourceLimits;
///
/// let limits = ResourceLimits::default()
///     .with_execution_timeout(Duration::from_secs(5))
///     .with_max_memory_bytes(64 * 1024 * 1024)
///     .with_max_fuel(None); // disable a single limit
/// ```
///
/// This type is `#[non_exhaustive]`: new limits get added as new things become
/// boundable, so it cannot be built with a struct literal from outside the
/// crate. Its fields stay public, so reading them - and mutating them on a value
/// you own - both still work.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResourceLimits {
    /// Maximum execution time for the entire script.
    pub execution_timeout: Option<Duration>,
    /// Maximum time for a single callback invocation.
    pub callback_timeout: Option<Duration>,
    /// Maximum memory usage in bytes.
    pub max_memory_bytes: Option<u64>,
    /// Maximum number of callback invocations.
    pub max_callback_invocations: Option<u32>,
    /// Maximum fuel (instructions) allowed for execution.
    ///
    /// Fuel provides fine-grained, deterministic execution bounds at the
    /// instruction level. When fuel runs out, execution traps. This enables:
    /// - **Deterministic bounds**: Same code with same fuel limit always
    ///   executes the same number of instructions
    /// - **Fine-grained control**: Instruction-level granularity (vs. epoch's ~10ms)
    /// - **Billing/metering**: Track exactly how much "work" code performed
    ///
    /// When `None`, fuel is set to `u64::MAX` for tracking-only mode (fuel
    /// consumed is still reported in [`ExecuteStats`]).
    ///
    /// Fuel is opt-in: it is `None` in [`ResourceLimits::default()`], because
    /// how much fuel a script needs depends entirely on the workload, so no
    /// default value suits everyone. The default CPU bound is wall-clock
    /// time, [`execution_timeout`](Self::execution_timeout).
    pub max_fuel: Option<u64>,
    /// Maximum total bytes the in-memory virtual filesystem may hold.
    ///
    /// VFS file contents live in *host* memory, outside
    /// [`max_memory_bytes`](Self::max_memory_bytes), and the script picks its own
    /// write offsets - so this is what stops a script from making the host
    /// allocate arbitrarily much via `f.seek(2**40); f.write(b'X')`. Scripts see
    /// the limit as `ENOSPC`.
    ///
    /// Applies with the `unstable-vfs` feature, and with `shell` to the shell's
    /// `/tmp`, and only to the storage eryx creates itself; storage you construct and pass in carries its own limit (see
    /// `eryx::vfs::InMemoryStorage::with_max_bytes`). `None` uses the `eryx-vfs`
    /// default of 64 MiB. A tree too large for this or
    /// [`max_vfs_entries`](Self::max_vfs_entries) belongs on a host-directory
    /// volume, which neither limit applies to.
    pub max_vfs_bytes: Option<u64>,
    /// Maximum number of files and directories the in-memory virtual
    /// filesystem may hold.
    ///
    /// Each entry is also charged against
    /// [`max_vfs_bytes`](Self::max_vfs_bytes) (its path, twice for a directory, plus 64 bytes), so
    /// this mainly bounds operations that visit every entry, such as listing,
    /// removing or renaming a directory. Scripts see the limit as `ENOSPC`.
    /// Applies to the same storage as `max_vfs_bytes`. `None` uses the
    /// `eryx-vfs` default of 65,536.
    pub max_vfs_entries: Option<usize>,
    /// Maximum host files and directories a script may hold open at once
    /// beneath host mounts (the stdlib, site-packages and volumes).
    ///
    /// Each one is a host file descriptor. Opens past the limit fail with
    /// `EDQUOT` until the script closes some. Only applies with the
    /// `unstable-vfs` feature. `None` uses the `eryx-vfs` default of 256. All sandboxes in
    /// the process also share one total; see
    /// `eryx::vfs::set_process_max_open_host_files`.
    pub max_open_host_files: Option<usize>,
    /// Maximum host memory the arguments and environment of an execution's
    /// child processes may hold at once.
    ///
    /// Like [`max_vfs_bytes`](Self::max_vfs_bytes), this is *host* memory
    /// outside [`max_memory_bytes`](Self::max_memory_bytes). A spawn that
    /// would exceed it fails, and the shell reports the command as failed.
    /// (Each child's stdin, stdout and stderr stream through fixed 64 KiB
    /// pipes.) Only applies to shell sandboxes with commands. `None` uses the
    /// default of 64 MiB.
    pub max_child_host_bytes: Option<u64>,
    /// Maximum memory an execution's running child processes may hold
    /// together: their linear memories, tables and instance metadata.
    ///
    /// This is on top of [`max_memory_bytes`](Self::max_memory_bytes), which
    /// bounds only the guest's own memory, so raising it raises how much host
    /// memory one execution can use. A command that doesn't fit isn't started
    /// (or fails as it grows), and the shell's stderr says the pool is full.
    /// Each running command reserves its initial memory: about 4 MiB for a
    /// coreutils command, 17 MiB for `python3`. Only applies to shell
    /// sandboxes with commands. `None` uses the default of 256 MiB.
    pub max_child_memory_bytes: Option<u64>,
    /// How long a command the shell starts may wait for room before it's
    /// refused: for one of the 64 places for running commands, or for
    /// [`max_child_memory_bytes`](Self::max_child_memory_bytes) to fit its
    /// initial memory.
    ///
    /// Commands started in the background (`&`, `xargs -P`) beyond either
    /// limit then wait for others to finish, rather than failing at once. A
    /// running command that asks for more memory never waits, it fails as
    /// before. At most 256 commands wait at once per execution for a place or
    /// their instance metadata (besides the running ones waiting for their
    /// initial memory); past that a command is refused at once. Only the
    /// shell's own commands wait, not those a command or nested shell starts. Only applies to shell sandboxes with
    /// commands. `None` uses the default of 30 seconds, and zero refuses at
    /// once, as before this limit.
    pub max_child_spawn_wait: Option<Duration>,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            execution_timeout: Some(Duration::from_secs(30)),
            callback_timeout: Some(Duration::from_secs(10)),
            max_memory_bytes: Some(128 * 1024 * 1024), // 128 MB
            max_callback_invocations: Some(1000),
            max_fuel: None,               // Unlimited by default, but still tracked
            max_vfs_bytes: None,          // eryx-vfs default (64 MiB)
            max_vfs_entries: None,        // eryx-vfs default (65,536)
            max_open_host_files: None,    // eryx-vfs default (256)
            max_child_host_bytes: None,   // 64 MiB
            max_child_memory_bytes: None, // 256 MiB
            max_child_spawn_wait: None,   // 30 seconds
        }
    }
}

impl ResourceLimits {
    /// Limits with every bound disabled.
    ///
    /// Only for code you trust: scripts can then run indefinitely and consume
    /// memory without bound.
    ///
    /// [`max_vfs_bytes`](Self::max_vfs_bytes) and
    /// [`max_vfs_entries`](Self::max_vfs_entries) are the exception and stay at
    /// their defaults. They bound *host* memory rather than the guest, so
    /// clearing them would let a script abort the process rather than merely
    /// outstay its welcome; raise them explicitly if you need more room.
    /// [`max_open_host_files`](Self::max_open_host_files) likewise stays at its
    /// default, since host descriptors are shared with the whole process,
    /// and [`max_child_host_bytes`](Self::max_child_host_bytes) and
    /// [`max_child_memory_bytes`](Self::max_child_memory_bytes) for the same
    /// reason as `max_vfs_bytes`.
    #[must_use]
    pub fn unlimited() -> Self {
        Self {
            execution_timeout: None,
            callback_timeout: None,
            max_memory_bytes: None,
            max_callback_invocations: None,
            max_fuel: None,
            max_vfs_bytes: None,
            max_vfs_entries: None,
            max_open_host_files: None,
            max_child_host_bytes: None,
            max_child_memory_bytes: None,
            max_child_spawn_wait: None,
        }
    }

    /// Set the maximum execution time for the entire script.
    ///
    /// Pass `None` to remove the limit.
    #[must_use]
    pub fn with_execution_timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.execution_timeout = timeout.into();
        self
    }

    /// Set the maximum time for a single callback invocation.
    ///
    /// Pass `None` to remove the limit.
    #[must_use]
    pub fn with_callback_timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.callback_timeout = timeout.into();
        self
    }

    /// Set the maximum guest memory in bytes.
    ///
    /// Pass `None` to remove the limit.
    #[must_use]
    pub fn with_max_memory_bytes(mut self, bytes: impl Into<Option<u64>>) -> Self {
        self.max_memory_bytes = bytes.into();
        self
    }

    /// Set the maximum number of callback invocations.
    ///
    /// Pass `None` to remove the limit.
    #[must_use]
    pub fn with_max_callback_invocations(mut self, count: impl Into<Option<u32>>) -> Self {
        self.max_callback_invocations = count.into();
        self
    }

    /// Set the maximum fuel (WASM instructions) allowed for execution.
    ///
    /// Pass `None` for tracking-only mode, where fuel is still reported in
    /// [`ExecuteStats`] but never runs out.
    #[must_use]
    pub fn with_max_fuel(mut self, fuel: impl Into<Option<u64>>) -> Self {
        self.max_fuel = fuel.into();
        self
    }

    /// Set the maximum total bytes the in-memory virtual filesystem may hold.
    ///
    /// Pass `None` to use the `eryx-vfs` default of 64 MiB. There is no way to
    /// remove this limit: see [`max_vfs_bytes`](Self::max_vfs_bytes).
    #[must_use]
    pub fn with_max_vfs_bytes(mut self, bytes: impl Into<Option<u64>>) -> Self {
        self.max_vfs_bytes = bytes.into();
        self
    }

    /// Set the maximum number of files and directories the in-memory virtual
    /// filesystem may hold.
    ///
    /// Pass `None` to use the `eryx-vfs` default of 65,536. Like
    /// [`max_vfs_bytes`](Self::max_vfs_bytes), there is no way to remove this
    /// limit; see [`max_vfs_entries`](Self::max_vfs_entries).
    #[must_use]
    pub fn with_max_vfs_entries(mut self, entries: impl Into<Option<usize>>) -> Self {
        self.max_vfs_entries = entries.into();
        self
    }

    /// Set how many host files a script may hold open at once.
    ///
    /// Pass `None` to use the `eryx-vfs` default of 256; see
    /// [`max_open_host_files`](Self::max_open_host_files).
    #[must_use]
    pub fn with_max_open_host_files(mut self, max: impl Into<Option<usize>>) -> Self {
        self.max_open_host_files = max.into();
        self
    }

    /// Set how much host memory child processes may hold at once.
    ///
    /// Pass `None` to use the default of 64 MiB; see
    /// [`max_child_host_bytes`](Self::max_child_host_bytes).
    #[must_use]
    pub fn with_max_child_host_bytes(mut self, bytes: impl Into<Option<u64>>) -> Self {
        self.max_child_host_bytes = bytes.into();
        self
    }

    /// Set how much memory running child processes may hold together.
    ///
    /// Pass `None` to use the default of 256 MiB; see
    /// [`max_child_memory_bytes`](Self::max_child_memory_bytes).
    #[must_use]
    pub fn with_max_child_memory_bytes(mut self, bytes: impl Into<Option<u64>>) -> Self {
        self.max_child_memory_bytes = bytes.into();
        self
    }

    /// Set how long a command may wait for room before it's refused.
    ///
    /// Pass `None` to use the default of 30 seconds, or zero to refuse at
    /// once; see [`max_child_spawn_wait`](Self::max_child_spawn_wait).
    #[must_use]
    pub fn with_max_child_spawn_wait(mut self, wait: impl Into<Option<Duration>>) -> Self {
        self.max_child_spawn_wait = wait.into();
        self
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::callback::{CallbackError, TypedCallback};
    use crate::schema::JsonSchema;
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::future::Future;
    use std::pin::Pin;

    // ==========================================================================
    // ResourceLimits tests
    // ==========================================================================

    #[test]
    fn resource_limits_default_has_reasonable_values() {
        let limits = ResourceLimits::default();

        // Should have execution timeout
        assert!(limits.execution_timeout.is_some());
        let exec_timeout = limits.execution_timeout.unwrap();
        assert!(exec_timeout >= Duration::from_secs(1));
        assert!(exec_timeout <= Duration::from_secs(300));

        // Should have callback timeout
        assert!(limits.callback_timeout.is_some());
        let cb_timeout = limits.callback_timeout.unwrap();
        assert!(cb_timeout >= Duration::from_secs(1));
        assert!(cb_timeout <= Duration::from_secs(60));

        // Should have memory limit
        assert!(limits.max_memory_bytes.is_some());
        let mem_limit = limits.max_memory_bytes.unwrap();
        assert!(mem_limit >= 1024 * 1024); // At least 1 MB
        assert!(mem_limit <= 1024 * 1024 * 1024); // At most 1 GB

        // Should have callback invocation limit
        assert!(limits.max_callback_invocations.is_some());
        let cb_limit = limits.max_callback_invocations.unwrap();
        assert!(cb_limit >= 1);
    }

    #[test]
    fn resource_limits_can_disable_all_limits() {
        let limits = ResourceLimits::unlimited();

        assert!(limits.execution_timeout.is_none());
        assert!(limits.callback_timeout.is_none());
        assert!(limits.max_memory_bytes.is_none());
        assert!(limits.max_callback_invocations.is_none());
        assert!(limits.max_fuel.is_none());
        // Host-memory bound: `unlimited()` leaves it at the eryx-vfs default.
        assert!(limits.max_vfs_bytes.is_none());
    }

    /// The `with_*` setters take `impl Into<Option<T>>`, so both a bare value and
    /// `None` have to work at the call site - that inference is the whole
    /// ergonomic case for the builder, and it is easy to break.
    #[test]
    fn resource_limits_builder_accepts_values_and_none() {
        let limits = ResourceLimits::default()
            .with_execution_timeout(Duration::from_secs(5))
            .with_callback_timeout(Duration::from_millis(500))
            .with_max_memory_bytes(64 * 1024 * 1024)
            .with_max_callback_invocations(10)
            .with_max_fuel(1_000_000)
            .with_max_vfs_bytes(8 * 1024 * 1024);

        assert_eq!(limits.execution_timeout, Some(Duration::from_secs(5)));
        assert_eq!(limits.callback_timeout, Some(Duration::from_millis(500)));
        assert_eq!(limits.max_memory_bytes, Some(64 * 1024 * 1024));
        assert_eq!(limits.max_callback_invocations, Some(10));
        assert_eq!(limits.max_fuel, Some(1_000_000));
        assert_eq!(limits.max_vfs_bytes, Some(8 * 1024 * 1024));

        let cleared = limits
            .with_execution_timeout(None)
            .with_callback_timeout(None)
            .with_max_memory_bytes(None)
            .with_max_callback_invocations(None)
            .with_max_fuel(None)
            .with_max_vfs_bytes(None);

        assert!(cleared.execution_timeout.is_none());
        assert!(cleared.callback_timeout.is_none());
        assert!(cleared.max_memory_bytes.is_none());
        assert!(cleared.max_callback_invocations.is_none());
        assert!(cleared.max_fuel.is_none());
        assert!(cleared.max_vfs_bytes.is_none());
    }

    #[test]
    fn resource_limits_can_set_custom_values() {
        let limits = ResourceLimits::default()
            .with_execution_timeout(Duration::from_secs(5))
            .with_callback_timeout(Duration::from_millis(500))
            .with_max_memory_bytes(64 * 1024 * 1024)
            .with_max_callback_invocations(10)
            .with_max_fuel(1_000_000)
            .with_max_vfs_bytes(8 * 1024 * 1024);

        assert_eq!(limits.execution_timeout, Some(Duration::from_secs(5)));
        assert_eq!(limits.callback_timeout, Some(Duration::from_millis(500)));
        assert_eq!(limits.max_memory_bytes, Some(64 * 1024 * 1024));
        assert_eq!(limits.max_callback_invocations, Some(10));
        assert_eq!(limits.max_fuel, Some(1_000_000));
        assert_eq!(limits.max_vfs_bytes, Some(8 * 1024 * 1024));
    }

    #[test]
    fn resource_limits_is_clone() {
        let limits = ResourceLimits::default();
        let cloned = limits.clone();

        assert_eq!(limits.execution_timeout, cloned.execution_timeout);
        assert_eq!(limits.callback_timeout, cloned.callback_timeout);
        assert_eq!(limits.max_memory_bytes, cloned.max_memory_bytes);
        assert_eq!(
            limits.max_callback_invocations,
            cloned.max_callback_invocations
        );
        assert_eq!(limits.max_fuel, cloned.max_fuel);
    }

    #[test]
    fn resource_limits_is_debug() {
        let limits = ResourceLimits::default();
        let debug = format!("{:?}", limits);

        assert!(debug.contains("ResourceLimits"));
        assert!(debug.contains("execution_timeout"));
        assert!(debug.contains("callback_timeout"));
    }

    #[test]
    fn resource_limits_partial_override() {
        // Common pattern: override just one limit
        let limits = ResourceLimits::default().with_max_callback_invocations(5);

        assert_eq!(limits.max_callback_invocations, Some(5));
        // Others should be default
        assert!(limits.execution_timeout.is_some());
        assert!(limits.callback_timeout.is_some());
        assert!(limits.max_memory_bytes.is_some());
    }

    // ==========================================================================
    // ExecuteResult tests
    // ==========================================================================

    #[test]
    fn execute_result_is_debug() {
        let result = ExecuteResult {
            stdout: b"Hello".to_vec(),
            stderr: Vec::new(),
            trace: vec![],
            result: None,
            result_error: None,
            state_was_reset: false,
            stream_truncated: false,
            stats: ExecuteStats {
                duration: Duration::from_millis(100),
                callback_invocations: 5,
                peak_memory_bytes: Some(1024),
                fuel_consumed: Some(50000),
                network_bytes_sent: 0,
                network_bytes_received: 0,
                command_outcomes: Vec::new(),
            },
        };

        let debug = format!("{:?}", result);
        assert!(debug.contains("ExecuteResult"));
        assert!(debug.contains("stdout"));
        assert!(debug.contains("[72, 101, 108, 108, 111]"));
    }

    #[test]
    fn execute_result_is_clone() {
        let result = ExecuteResult {
            stdout: b"Test output".to_vec(),
            stderr: Vec::new(),
            trace: vec![],
            result: None,
            result_error: None,
            state_was_reset: false,
            stream_truncated: false,
            stats: ExecuteStats {
                duration: Duration::from_millis(50),
                callback_invocations: 2,
                peak_memory_bytes: Some(2048),
                fuel_consumed: Some(12345),
                network_bytes_sent: 0,
                network_bytes_received: 0,
                command_outcomes: Vec::new(),
            },
        };

        let cloned = result.clone();
        assert_eq!(cloned.stdout, b"Test output");
        assert_eq!(cloned.stats.callback_invocations, 2);
        assert_eq!(cloned.stats.fuel_consumed, Some(12345));
    }

    // ==========================================================================
    // ExecuteStats tests
    // ==========================================================================

    #[test]
    fn execute_stats_is_debug() {
        let stats = ExecuteStats {
            duration: Duration::from_secs(1),
            callback_invocations: 10,
            peak_memory_bytes: Some(1024 * 1024),
            fuel_consumed: Some(100000),
            network_bytes_sent: 0,
            network_bytes_received: 0,
            command_outcomes: Vec::new(),
        };

        let debug = format!("{:?}", stats);
        assert!(debug.contains("ExecuteStats"));
        assert!(debug.contains("callback_invocations"));
        assert!(debug.contains("fuel_consumed"));
    }

    #[test]
    fn execute_stats_is_clone() {
        let stats = ExecuteStats {
            duration: Duration::from_millis(250),
            callback_invocations: 3,
            peak_memory_bytes: None,
            fuel_consumed: Some(5000),
            network_bytes_sent: 0,
            network_bytes_received: 0,
            command_outcomes: Vec::new(),
        };

        let cloned = stats.clone();
        assert_eq!(cloned.duration, Duration::from_millis(250));
        assert_eq!(cloned.callback_invocations, 3);
        assert!(cloned.peak_memory_bytes.is_none());
        assert_eq!(cloned.fuel_consumed, Some(5000));
    }

    #[test]
    fn execute_stats_peak_memory_can_be_none() {
        let stats = ExecuteStats {
            duration: Duration::from_millis(100),
            callback_invocations: 0,
            peak_memory_bytes: None,
            fuel_consumed: None,
            network_bytes_sent: 0,
            network_bytes_received: 0,
            command_outcomes: Vec::new(),
        };

        assert!(stats.peak_memory_bytes.is_none());
        assert!(stats.fuel_consumed.is_none());
    }

    // ==========================================================================
    // SandboxBuilder tests
    // ==========================================================================

    #[test]
    fn sandbox_builder_new_creates_default() {
        let builder = SandboxBuilder::new();
        let debug = format!("{:?}", builder);

        assert!(debug.contains("SandboxBuilder"));
    }

    #[test]
    fn sandbox_builder_default_equals_new() {
        let builder1 = SandboxBuilder::new();
        let builder2 = SandboxBuilder::default();

        // Both should have same debug representation structure
        let debug1 = format!("{:?}", builder1);
        let debug2 = format!("{:?}", builder2);

        // Both should contain SandboxBuilder
        assert!(debug1.contains("SandboxBuilder"));
        assert!(debug2.contains("SandboxBuilder"));
    }

    #[test]
    fn sandbox_builder_is_debug() {
        let builder = SandboxBuilder::new();
        let debug = format!("{:?}", builder);

        assert!(debug.contains("SandboxBuilder"));
        assert!(debug.contains("callbacks"));
        assert!(debug.contains("resource_limits"));
    }

    // Test callbacks for builder tests
    #[derive(Deserialize, JsonSchema)]
    struct TestArgs {
        value: String,
    }

    struct TestCallback;

    impl TypedCallback for TestCallback {
        type Args = TestArgs;

        fn name(&self) -> &str {
            "test"
        }

        fn description(&self) -> &str {
            "A test callback"
        }

        fn invoke_typed(
            &self,
            args: TestArgs,
        ) -> Pin<Box<dyn Future<Output = Result<Value, CallbackError>> + Send + '_>> {
            Box::pin(async move { Ok(json!({"value": args.value})) })
        }
    }

    struct AnotherCallback;

    impl TypedCallback for AnotherCallback {
        type Args = ();

        fn name(&self) -> &str {
            "another"
        }

        fn description(&self) -> &str {
            "Another callback"
        }

        fn invoke_typed(
            &self,
            _args: (),
        ) -> Pin<Box<dyn Future<Output = Result<Value, CallbackError>> + Send + '_>> {
            Box::pin(async move { Ok(json!({})) })
        }
    }

    /// Test that typestate prevents building without configuration.
    ///
    /// With typestate pattern, calling `build()` without configuring runtime and stdlib
    /// is a **compile-time error**, not a runtime error. This test documents the API design.
    ///
    /// The following code would NOT compile:
    /// ```compile_fail
    /// use eryx::Sandbox;
    /// let sandbox = Sandbox::builder().build(); // ERROR: build() not available
    /// ```
    #[test]
    fn sandbox_builder_typestate_prevents_unconfigured_build() {
        // This test verifies that the typestate pattern is in place.
        // The actual compile-time checking is documented above.
        //
        // We can verify that a fully-configured builder does have build():
        let _builder = SandboxBuilder::new()
            .with_wasm_bytes(vec![])
            .with_python_stdlib("/fake/path");
        // _builder.build() would work here (though fail at runtime due to invalid WASM)
    }

    /// Test that sandbox creation succeeds with Sandbox::embedded().
    #[test]
    #[cfg(feature = "embedded")]
    fn sandbox_embedded_builds_successfully() {
        let result = Sandbox::embedded().build();

        assert!(
            result.is_ok(),
            "Sandbox::embedded() should build successfully"
        );
    }

    /// Test that with_embedded_runtime() transitions to fully-configured state.
    #[test]
    #[cfg(feature = "embedded")]
    fn sandbox_builder_with_embedded_runtime_builds() {
        let result = SandboxBuilder::new().with_embedded_runtime().build();

        assert!(
            result.is_ok(),
            "with_embedded_runtime() should provide both runtime and stdlib"
        );
    }

    #[test]
    fn sandbox_builder_with_callback_is_chainable() {
        // This should compile - testing the builder pattern
        let _builder = SandboxBuilder::new()
            .with_callback(TestCallback)
            .with_callback(AnotherCallback);
    }

    #[test]
    fn sandbox_builder_with_callbacks_accepts_vec() {
        let callbacks: Vec<Box<dyn Callback>> =
            vec![Box::new(TestCallback), Box::new(AnotherCallback)];

        let _builder = SandboxBuilder::new().with_callbacks(callbacks);
    }

    #[test]
    fn sandbox_builder_rejects_duplicate_callback_names() {
        let builder = || {
            SandboxBuilder::new()
                .with_wasm_bytes(vec![])
                .with_python_stdlib("/fake/stdlib")
        };
        let library = RuntimeLibrary::new().with_callback(TestCallback);
        for result in [
            builder()
                .with_callback(TestCallback)
                .with_callback(TestCallback)
                .build(),
            builder()
                .with_library(library)
                .with_callback(TestCallback)
                .build(),
        ] {
            let err = result.expect_err("duplicate callback should fail build");
            assert!(err.to_string().contains("'test'"), "{err}");
        }
    }

    #[test]
    fn sandbox_builder_with_resource_limits_is_chainable() {
        let limits = ResourceLimits::default().with_max_callback_invocations(5);

        let _builder = SandboxBuilder::new().with_resource_limits(limits);
    }

    #[test]
    fn sandbox_builder_with_wasm_bytes_accepts_vec() {
        // Just test that the builder accepts bytes - actual loading tested elsewhere
        let _builder = SandboxBuilder::new().with_wasm_bytes(vec![0u8; 10]);
    }

    #[test]
    fn sandbox_builder_with_wasm_file_accepts_path() {
        let _builder = SandboxBuilder::new().with_wasm_file("/path/to/file.wasm");
        let _builder = SandboxBuilder::new().with_wasm_file(std::path::PathBuf::from("/path"));
    }

    #[test]
    fn sandbox_builder_full_chain() {
        // Test the full builder pattern (won't build without valid WASM)
        let _builder = SandboxBuilder::new()
            .with_wasm_bytes(vec![])
            .with_callback(TestCallback)
            .with_callback(AnotherCallback)
            .with_resource_limits(ResourceLimits::default());

        // Building will fail due to invalid WASM, but the chain works
    }

    // ==========================================================================
    // Sandbox accessor tests (using a mock approach)
    // ==========================================================================

    // Note: Full Sandbox tests require valid WASM and are in integration tests.
    // These test the accessor methods and types.

    #[test]
    fn sandbox_builder_creates_sandbox_with_valid_wasm() {
        // This test would require valid WASM bytes, so we just verify
        // that the builder pattern compiles correctly
        let builder = Sandbox::builder()
            .with_wasm_bytes(vec![]) // Invalid, but tests the API
            .with_python_stdlib("/fake/stdlib") // Required for typestate
            .with_callback(TestCallback)
            .with_resource_limits(ResourceLimits::default().with_max_callback_invocations(100));

        // Try to build - will fail due to invalid WASM
        let result = builder.build();
        assert!(result.is_err()); // Expected - invalid WASM bytes
    }

    // ==========================================================================
    // WasmSource tests (internal)
    // ==========================================================================

    #[test]
    fn wasm_source_default_is_none() {
        let source = WasmSource::default();
        assert!(matches!(source, WasmSource::None));
    }

    // ==========================================================================
    // Edge case tests
    // ==========================================================================

    #[test]
    fn resource_limits_zero_values() {
        // Zero limits should be representable (though may not be useful)
        let limits = ResourceLimits::default()
            .with_execution_timeout(Duration::ZERO)
            .with_callback_timeout(Duration::ZERO)
            .with_max_memory_bytes(0)
            .with_max_callback_invocations(0)
            .with_max_fuel(0)
            .with_max_vfs_bytes(0);

        assert_eq!(limits.execution_timeout, Some(Duration::ZERO));
        assert_eq!(limits.max_callback_invocations, Some(0));
        assert_eq!(limits.max_fuel, Some(0));
    }

    #[test]
    fn resource_limits_very_large_values() {
        let limits = ResourceLimits::default()
            .with_execution_timeout(Duration::from_secs(86400 * 365)) // 1 year
            .with_callback_timeout(Duration::from_secs(3600)) // 1 hour
            .with_max_memory_bytes(u64::MAX)
            .with_max_callback_invocations(u32::MAX)
            .with_max_fuel(u64::MAX)
            .with_max_vfs_bytes(u64::MAX);

        assert_eq!(limits.max_callback_invocations, Some(u32::MAX));
        assert_eq!(limits.max_memory_bytes, Some(u64::MAX));
        assert_eq!(limits.max_fuel, Some(u64::MAX));
    }

    #[test]
    fn execute_stats_zero_duration() {
        let stats = ExecuteStats {
            duration: Duration::ZERO,
            callback_invocations: 0,
            peak_memory_bytes: Some(0),
            fuel_consumed: Some(0),
            network_bytes_sent: 0,
            network_bytes_received: 0,
            command_outcomes: Vec::new(),
        };

        assert_eq!(stats.duration, Duration::ZERO);
        assert_eq!(stats.callback_invocations, 0);
        assert_eq!(stats.fuel_consumed, Some(0));
    }

    #[test]
    fn execute_result_empty_stdout() {
        let result = ExecuteResult {
            stdout: Vec::new(),
            stderr: Vec::new(),
            trace: vec![],
            result: None,
            result_error: None,
            state_was_reset: false,
            stream_truncated: false,
            stats: ExecuteStats {
                duration: Duration::from_millis(1),
                callback_invocations: 0,
                peak_memory_bytes: None,
                fuel_consumed: None,
                network_bytes_sent: 0,
                network_bytes_received: 0,
                command_outcomes: Vec::new(),
            },
        };

        assert!(result.stdout.is_empty());
        assert!(result.trace.is_empty());
    }

    #[test]
    fn execute_result_with_trace_events() {
        use crate::trace::{TraceEvent, TraceEventKind};

        let result = ExecuteResult {
            stdout: b"output".to_vec(),
            stderr: Vec::new(),
            trace: vec![
                TraceEvent {
                    lineno: 1,
                    event: TraceEventKind::Line,
                    context: None,
                },
                TraceEvent {
                    lineno: 2,
                    event: TraceEventKind::Call {
                        function: "foo".to_string(),
                    },
                    context: None,
                },
            ],
            result: None,
            result_error: None,
            state_was_reset: false,
            stream_truncated: false,
            stats: ExecuteStats {
                duration: Duration::from_millis(100),
                callback_invocations: 1,
                peak_memory_bytes: Some(1024),
                fuel_consumed: Some(25000),
                network_bytes_sent: 0,
                network_bytes_received: 0,
                command_outcomes: Vec::new(),
            },
        };

        assert_eq!(result.trace.len(), 2);
        assert_eq!(result.trace[0].lineno, 1);
    }

    // ==========================================================================
    // Unhappy path tests (explicit configuration errors)
    // ==========================================================================

    #[test]
    fn sandbox_builder_wasm_file_not_found() {
        let result = Sandbox::builder()
            .with_wasm_file("/nonexistent/path/to/runtime-python.wasm")
            .with_python_stdlib("/fake/stdlib")
            .build();

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("No such file")
                || err.contains("not found")
                || err.contains("failed to read"),
            "Expected file not found error, got: {err}"
        );
    }

    #[test]
    fn sandbox_builder_invalid_wasm_bytes() {
        let result = Sandbox::builder()
            .with_wasm_bytes(vec![0, 1, 2, 3]) // Invalid WASM magic bytes
            .with_python_stdlib("/fake/stdlib")
            .build();

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // wasmtime returns various errors for invalid WASM
        assert!(
            err.contains("magic") || err.contains("invalid") || err.contains("failed"),
            "Expected WASM parsing error, got: {err}"
        );
    }

    #[test]
    fn python_options_do_not_carry_over_to_another_language() {
        let err = Sandbox::builder()
            .with_wasm_bytes(vec![])
            .with_python_stdlib("/fake/stdlib")
            .javascript()
            .build()
            .unwrap_err();
        assert!(
            matches!(err.kind(), ErrorKind::Initialization(msg) if msg.contains("javascript")),
            "{err}"
        );
    }

    #[cfg(feature = "unstable-internals")]
    #[test]
    fn working_dir_preamble_enters_normal_absolute_paths() {
        assert_eq!(
            working_dir_preamble(Language::Shell, "/it's").unwrap(),
            "cd -- '/it'\\''s' || exit 1\n"
        );
        assert_eq!(
            working_dir_preamble(Language::Python, "/workspace").unwrap(),
            "__import__('os').chdir(\"/workspace\")\n\
             __import__('os').environ['PWD'] = \"/workspace\"\n"
        );
        assert!(working_dir_preamble(Language::Shell, "/").is_ok());
        for bad in [
            "",
            "workspace",
            "/a/",
            "//a",
            "/a//b",
            "/a/./b",
            "/a/..",
            "/../etc",
            "/a\0b",
        ] {
            assert!(
                working_dir_preamble(Language::Shell, bad).is_err(),
                "{bad:?}"
            );
        }
        let err = working_dir_preamble(Language::JavaScript, "/workspace").unwrap_err();
        assert!(err.to_string().contains("not JavaScript"), "{err}");
    }

    #[cfg(feature = "unstable-internals")]
    #[test]
    fn globals_preamble_passes_the_json_through() {
        let none: [&str; 0] = [];
        assert_eq!(globals_preamble(Language::Python, "", none).unwrap(), "");
        // Too big for serde_json's integers: the guest parses the original.
        // and beyond f64's range: the guest parses the original.
        let globals =
            r#"{"x": {"__proto__": 1}, "big": 123456789012345678901234567890, "huge": 1e400}"#;
        let literal = serde_json::to_string(globals).unwrap();
        assert_eq!(
            globals_preamble(Language::Python, globals, none).unwrap(),
            format!("globals().update(__import__('json').loads({literal}))\n")
        );
        assert_eq!(
            globals_preamble(Language::JavaScript, globals, none).unwrap(),
            format!(
                "new Function('$eryx', \"big = $eryx.big;huge = $eryx.huge;x = $eryx.x;\")\
                 (JSON.parse({literal}));\n"
            )
        );
    }

    #[cfg(feature = "unstable-internals")]
    #[test]
    fn globals_preamble_refuses_bad_globals() {
        let refused = |language, globals: &str, callbacks: &[&str]| {
            let err = globals_preamble(language, globals, callbacks.iter().copied()).unwrap_err();
            assert!(matches!(err.kind(), ErrorKind::Initialization(_)), "{err}");
            err.to_string()
        };
        assert!(refused(Language::Python, "{", &[]).contains("JSON object"));
        assert!(refused(Language::Python, "[1]", &[]).contains("JSON object"));
        assert!(refused(Language::JavaScript, "1", &[]).contains("JSON object"));
        assert!(refused(Language::Shell, r#"{"a": 1}"#, &[]).contains("shell"));
        assert!(refused(Language::Python, r#"{"a-b": 1}"#, &[]).contains("invalid global name"));
        assert!(refused(Language::Python, r#"{"": 1}"#, &[]).contains("invalid global name"));
        assert!(refused(Language::Python, r#"{"print": 1}"#, &[]).contains("Python builtin"));
        assert!(refused(Language::Python, r#"{"__file__": 1}"#, &[]).contains("dunder"));
        assert!(refused(Language::Python, r#"{"lambda": 1}"#, &[]).contains("keyword"));
        assert!(refused(Language::JavaScript, r#"{"class": 1}"#, &[]).contains("keyword"));
        assert!(
            refused(Language::JavaScript, r#"{"$eryx": 1}"#, &[]).contains("invalid global name")
        );
        assert!(
            refused(Language::JavaScript, r#"{"__proto__": 1}"#, &[]).contains("JavaScript global")
        );
        assert!(
            refused(Language::JavaScript, r#"{"fetch": 1}"#, &[]).contains("JavaScript global")
        );
        assert!(
            refused(Language::Python, r#"{"mcp": 1}"#, &["mcp.github.search"]).contains("callback")
        );
        // What one language reserves, another can use.
        let none: [&str; 0] = [];
        assert!(globals_preamble(Language::Python, r#"{"fetch": 1}"#, none).is_ok());
        assert!(globals_preamble(Language::JavaScript, r#"{"__x__": 1}"#, none).is_ok());
    }

    #[test]
    fn shell_preamble_exports_placeholders() {
        let no_env = std::collections::BTreeMap::new();
        let secret = crate::secrets::SecretConfig::new("real-value", vec!["a.test".to_string()]);
        let placeholder = secret.placeholder().to_string();
        let secrets = HashMap::from([("TOKEN".to_string(), secret.clone())]);
        let preamble = language_preamble(Language::Shell, &secrets, &no_env, "").unwrap();
        assert_eq!(preamble, format!("export TOKEN='{placeholder}'\n"));
        assert!(!preamble.contains("real-value"));
        assert_eq!(
            language_preamble(Language::Shell, &HashMap::new(), &no_env, "").unwrap(),
            ""
        );

        // Quotes in a placeholder can't end the quoting.
        let quoted = crate::secrets::SecretConfig {
            placeholder: "it's".to_string(),
            ..secret.clone()
        };
        let preamble = language_preamble(
            Language::Shell,
            &HashMap::from([("Q".to_string(), quoted)]),
            &no_env,
            "",
        )
        .unwrap();
        assert_eq!(preamble, "export Q='it'\\''s'\n");

        let bad = HashMap::from([("NOT-A-NAME".to_string(), secret)]);
        assert!(language_preamble(Language::Shell, &bad, &no_env, "").is_err());
        assert!(language_preamble(Language::Shell, &HashMap::new(), &no_env, "import os").is_err());
    }

    #[test]
    fn javascript_preamble_sets_process_env_placeholders() {
        let no_env = std::collections::BTreeMap::new();
        let secret = crate::secrets::SecretConfig::new("real-value", vec!["a.test".to_string()]);
        let placeholder = secret.placeholder().to_string();
        let secrets = HashMap::from([("TOKEN".to_string(), secret)]);

        let preamble = language_preamble(Language::JavaScript, &secrets, &no_env, "").unwrap();
        assert_eq!(
            preamble,
            format!(
                "Object.defineProperty(globalThis, 'process', {{ value: {{ env: \
                 Object.freeze(JSON.parse(\"{{\\\"TOKEN\\\":\\\"{placeholder}\\\"}}\")) }}, \
                 writable: true, configurable: true }});\n"
            )
        );
        assert!(!preamble.contains("real-value"));
        assert_eq!(
            language_preamble(Language::JavaScript, &HashMap::new(), &no_env, "").unwrap(),
            ""
        );
        let err =
            language_preamble(Language::JavaScript, &secrets, &no_env, "import os").unwrap_err();
        assert!(err.to_string().contains("library preambles"), "{err}");
    }

    /// A value that would end each language's quoting and run code if it
    /// weren't escaped.
    const HOSTILE: &str = "a'b\"c\\d\n$(touch /tmp/x)`id`\u{2028}'); import os #";

    fn env(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn env_preamble_sets_variables_with_secrets() {
        let secret = crate::secrets::SecretConfig::new("real-value", vec!["a.test".to_string()]);
        let placeholder = secret.placeholder().to_string();
        let secrets = HashMap::from([("TOKEN".to_string(), secret)]);
        let vars = env(&[("GIT_AUTHOR_NAME", "Eryx"), ("A", "1")]);

        assert_eq!(
            language_preamble(Language::Shell, &secrets, &vars, "").unwrap(),
            format!("export A='1'\nexport GIT_AUTHOR_NAME='Eryx'\nexport TOKEN='{placeholder}'\n")
        );
        assert_eq!(
            language_preamble(Language::Python, &secrets, &vars, "x = 1\n").unwrap(),
            format!(
                "import os\nos.environ[\"A\"] = \"1\"\n\
                 os.environ[\"GIT_AUTHOR_NAME\"] = \"Eryx\"\n\
                 os.environ[\"TOKEN\"] = \"{placeholder}\"\nx = 1\n"
            )
        );
        let js = language_preamble(Language::JavaScript, &secrets, &vars, "").unwrap();
        assert!(
            js.contains(&format!(
                r#"JSON.parse("{{\"A\":\"1\",\"GIT_AUTHOR_NAME\":\"Eryx\",\"TOKEN\":\"{placeholder}\"}}")"#
            )),
            "{js}"
        );
        // Without secrets, the variables alone.
        assert_eq!(
            language_preamble(Language::Shell, &HashMap::new(), &vars, "").unwrap(),
            "export A='1'\nexport GIT_AUTHOR_NAME='Eryx'\n"
        );
    }

    #[test]
    fn env_preamble_escapes_values() {
        let vars = env(&[("V", HOSTILE)]);
        let none = HashMap::new();

        // Shell: one single-quoted word, `'` closed, escaped and reopened.
        let shell = language_preamble(Language::Shell, &none, &vars, "").unwrap();
        let quoted = HOSTILE.replace('\'', "'\\''");
        assert_eq!(shell, format!("export V='{quoted}'\n"));

        // Python: the value is a JSON string literal, which Python reads as
        // the same string.
        let python = language_preamble(Language::Python, &none, &vars, "").unwrap();
        let literal = serde_json::to_string(HOSTILE).unwrap();
        assert_eq!(
            python,
            format!("import os\nos.environ[\"V\"] = {literal}\n")
        );

        // JavaScript: the JSON object is itself one JSON string literal,
        // parsed back to the same value.
        let js = language_preamble(Language::JavaScript, &none, &vars, "").unwrap();
        let start = js.find("JSON.parse(").unwrap() + "JSON.parse(".len();
        let end = js.rfind(")) }").unwrap();
        let object: String = serde_json::from_str(&js[start..end]).unwrap();
        let parsed: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&object).unwrap();
        assert_eq!(parsed, vars);
    }

    #[test]
    fn env_preamble_refuses_bad_names_and_values() {
        let secret = crate::secrets::SecretConfig::new("v", vec!["a.test".to_string()]);
        let secrets = HashMap::from([("TOKEN".to_string(), secret)]);
        for language in [Language::Python, Language::JavaScript, Language::Shell] {
            let refused = |vars: &[(&str, &str)], expected: &str| {
                let err = language_preamble(language, &secrets, &env(vars), "").unwrap_err();
                assert!(
                    err.to_string().contains(expected),
                    "{language} {vars:?}: {err}"
                );
            };
            refused(&[("NOT-A-NAME", "x")], "invalid environment variable name");
            refused(&[("1X", "x")], "invalid environment variable name");
            refused(&[("", "x")], "invalid environment variable name");
            refused(&[("A B", "x")], "invalid environment variable name");
            refused(&[("X=Y", "x")], "invalid environment variable name");
            for (name, _) in crate::wasm::SHELL_ENV {
                refused(&[(name, "x")], "set by the sandbox itself");
            }
            for name in ["UID", "RANDOM", "SHELLOPTS", "BASHOPTS", "BASH_ENV"] {
                refused(&[(name, "x")], "managed by the shell");
            }
            refused(&[("TOKEN", "x")], "collides with the secret TOKEN");
            refused(&[("NUL", "a\0b")], "NUL byte");
            assert!(language_preamble(language, &secrets, &env(&[("_ok1", "")]), "").is_ok());
        }
    }

    #[test]
    fn site_packages_do_not_carry_over_to_another_language() {
        let err = Sandbox::builder()
            .with_wasm_bytes(vec![])
            .with_site_packages("/fake/site-packages")
            .shell()
            .build()
            .unwrap_err();
        assert!(
            matches!(err.kind(), ErrorKind::Initialization(msg)
                if msg.contains("site-packages") && msg.contains("shell")),
            "{err}"
        );
    }

    #[cfg(all(feature = "embedded", not(feature = "shell")))]
    #[test]
    fn non_python_language_has_no_embedded_runtime() {
        let err = Sandbox::embedded().shell().build().unwrap_err();
        assert!(
            matches!(
                err.kind(),
                ErrorKind::MissingRuntime {
                    language: Language::Shell,
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn sandbox_builder_empty_wasm_bytes() {
        let result = Sandbox::builder()
            .with_wasm_bytes(vec![])
            .with_python_stdlib("/fake/stdlib")
            .build();

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("unexpected end")
                || err.contains("empty")
                || err.contains("failed")
                || err.contains("magic"),
            "Expected empty WASM error, got: {err}"
        );
    }

    #[test]
    fn sandbox_builder_with_auto_stdlib_returns_result() {
        // with_auto_stdlib() returns a Result - it may succeed or fail depending
        // on whether a stdlib is found in standard locations.
        // We just verify the API works correctly.
        let result = Sandbox::builder()
            .with_wasm_bytes(vec![])
            .with_auto_stdlib();

        // Either Ok (stdlib found) or Err (MissingStdlib)
        match result {
            Ok(builder) => {
                // Stdlib was found, builder is now fully configured
                // Build will fail due to invalid WASM, but typestate is satisfied
                let build_result = builder.build();
                assert!(build_result.is_err()); // Invalid WASM
            }
            Err(e) => {
                // Stdlib not found - should be MissingStdlib error
                let err_str = e.to_string();
                assert!(
                    err_str.contains("stdlib") || err_str.contains("Python"),
                    "Expected stdlib-related error, got: {err_str}"
                );
            }
        }
    }

    #[test]
    #[cfg(not(feature = "embedded"))]
    fn sandbox_builder_requires_explicit_config_without_embedded() {
        // Without the embedded feature, Sandbox::builder() returns SandboxBuilder<Needs, Needs>
        // and build() is not available until both are configured.
        //
        // This is a compile-time check, but we verify the types work correctly:
        let builder = Sandbox::builder();

        // Can add callbacks without configuring runtime/stdlib
        let builder = builder.with_callback(TestCallback);

        // Must configure both to get build()
        let builder = builder
            .with_wasm_bytes(vec![1, 2, 3])
            .with_python_stdlib("/fake");

        // Now build() is available (will fail due to invalid WASM, but that's expected)
        let result = builder.build();
        assert!(result.is_err()); // Invalid WASM
    }
}
