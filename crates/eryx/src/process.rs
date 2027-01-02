//! External commands for the shell guest: `eryx:process`.
//!
//! A [`Command`] is a WASI 0.2 or 0.3 command component (one that exports
//! `wasi:cli/run`), compiled once on the child engine (the shared engine's
//! configuration with on-demand allocation, so children never take the
//! sandboxes' pooling slots; #833). A shell sandbox
//! registers commands by name
//! ([`SandboxBuilder::with_command`](crate::SandboxBuilder::with_command)), and
//! the shell spawns them as child processes through the `eryx:process`
//! interface. Each spawn instantiates from the command's cached
//! pre-instance, so children get the engine's fuel metering and epoch
//! interruption without recompiling.
//!
//! A child's stdin, stdout and stderr are component-model streams, piped
//! through small host buffers to its WASI stdio, so pipeline stages run
//! concurrently and a full pipe makes its writer wait. The child runs while
//! the guest awaits its `wait`.
//!
//! What a child can reach:
//! - **Files:** with `unstable-vfs` or `shell`, a
//!   [fork](eryx_vfs::HybridVfsCtx::fork) of the parent's hybrid VFS, so the
//!   same mounts and permissions, plus its command's own mounts
//!   (`Command::with_mount`, with `unstable-vfs`), and nothing else.
//!   Without either, no filesystem.
//! - **Network:** through the child proxy only, when the sandbox has one
//!   (#812); otherwise none.
//! - **Commands:** a child whose command was registered with
//!   [`Command::allow_spawn`] runs commands itself through
//!   `eryx:process/run`, to completion, or `eryx:process/pipe`, with live
//!   pipes (see [`piped`]), with the same commands, filesystem, network and
//!   execution limits, at most `MAX_SPAWN_DEPTH` deep.
//! - **Limits:** children burn the parent execution's fuel as they run,
//!   overshooting it by at most one epoch tick of work per running child,
//!   and stop at its timeout and cancellation. The
//!   running children share one pool of memory
//!   ([`ResourceLimits::max_child_memory_bytes`](crate::ResourceLimits::max_child_memory_bytes)),
//!   on top of the parent's own limit, and the host memory their arguments hold is
//!   bounded by the execution's `ChildBudget`.

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use wasmtime::component::{
    Access, Accessor, Component, Destination, HasSelf, Linker, Resource, ResourceTable, Source,
    StreamConsumer, StreamProducer, StreamReader, StreamResult, VecBuffer,
};
use wasmtime::{
    AsContext, AsContextMut, Engine, ResourceLimiter, Store, StoreContextMut, UpdateDeadline,
};
use wasmtime_wasi::p2::bindings::sockets::ip_name_lookup as p2_lookup;
use wasmtime_wasi::p3::bindings::sockets::ip_name_lookup as p3_lookup;
use wasmtime_wasi::p3::bindings::sockets::types as p3_sockets;
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::error::{Error, ErrorKind};
use crate::wasm::ExecutorState;

mod cached;
mod count;
mod footprint;
pub use count::{
    CommandOutcome, CommandTally, Outcome as CommandOutcomeKind, register_command_metrics,
};
mod imports;
mod pipe;
mod piped;
mod preview1;
mod vmctx;

pub(crate) use imports::missing_message;
pub use imports::{CommandImport, CommandInfo, ImportSupport};

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "eryx:process/spawner",
        // `spawn` needs the parent's store to pipe the streams, and `wait`
        // to charge it the child's fuel.
        imports: {
            "eryx:process/process.[static]child.spawn": store,
            default: async,
        },
        with: { "eryx:process/process.child": super::ChildProcess },
    });
}

mod child_bindings {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "eryx:process/child",
        with: { "eryx:process/pipe.piped": super::piped::Piped },
    });
}

use bindings::eryx::process::process::{
    Host, HostChild, HostChildWithStore, ProcessError, Spawned,
};
use child_bindings::eryx::process::run::{Output, RunError};

/// Bytes each of a child's stdin, stdout and stderr pipes holds before its
/// writer has to wait for the reader.
const PIPE_CAPACITY: usize = 64 * 1024;
/// Default for [`ResourceLimits::max_child_memory_bytes`](crate::ResourceLimits::max_child_memory_bytes):
/// the memory an execution's running children may grow to together, on top
/// of the parent's own limit.
pub(crate) const DEFAULT_CHILD_MEMORY_BYTES: u64 = 256 * 1024 * 1024;
/// Children spawned and not yet finished, at most, per execution.
const MAX_LIVE_CHILDREN: usize = 64;
/// Default for [`ResourceLimits::max_child_spawn_wait`](crate::ResourceLimits::max_child_spawn_wait):
/// how long a spawn waits for a live slot or room in the child memory pool
/// before it's refused.
pub(crate) const DEFAULT_CHILD_SPAWN_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// Spawns waiting for a live slot or their instance metadata at once, at
/// most, per execution. Past it a spawn is refused at once, so a fan-out of
/// thousands can't queue without bound: each waiting spawn holds its pipes.
/// A child waiting for its initial memory as it's instantiated isn't counted:
/// it already holds a live slot, so at most [`MAX_LIVE_CHILDREN`] do.
const MAX_SPAWN_WAITERS: usize = 256;
/// Bytes of argv and env one spawn may pass, at most (like `ARG_MAX`),
/// counting each string's header as well as its text.
const MAX_ARGS_BYTES: usize = 2 * 1024 * 1024;
/// How deep children may spawn children: the shell's are depth 1, so a
/// command it runs may start commands three levels down (git running `git`
/// running a hook, say).
const MAX_SPAWN_DEPTH: usize = 4;
/// Most of each of stdout and stderr a nested `run` keeps.
const MAX_RUN_OUTPUT: usize = 16 * 1024 * 1024;
/// Resource handles (streams, pollables, files, sockets and the like) one
/// child may hold at once, well above what real commands use: the host keeps
/// each, outside the child's memory limit.
const MAX_CHILD_HANDLES: usize = 16 * 1024;
/// TCP sockets one child may hold open at once. Creating one opens a host
/// socket before any address is checked, so this, with
/// [`MAX_EXECUTION_SOCKETS`] and the process-wide limit, keeps a script from
/// exhausting the host's file descriptors.
const MAX_CHILD_SOCKETS: usize = 32;
/// Fibers one child's store may hold at once: wasmtime's default, pinned
/// here so it can't change under us. Every thread of a command built with
/// cooperative threads (eryx-build's `[build] threads`) runs on a fiber of
/// its own, as does each guest task, and each fiber's stack comes from the
/// allocator: with the pooling one, from the pool every sandbox shares.
/// Past this the command fails, not the thread's spawn. pnpm 12 needs 49 at
/// its peak (a 72-package install fails at 48).
const MAX_CHILD_FIBERS: u32 = 64;
/// TCP sockets an execution's children may hold open at once, together.
const MAX_EXECUTION_SOCKETS: usize = 128;
/// TCP sockets children may hold open at once across the process.
static PROCESS_CHILD_SOCKETS: AtomicUsize = AtomicUsize::new(0);

/// The process-wide limit on children's sockets: a quarter of the soft
/// `RLIMIT_NOFILE` (at least 64, at most 4096), or 1024 where there's none.
fn max_process_child_sockets() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        #[cfg(unix)]
        let soft = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
        #[cfg(not(unix))]
        let soft: Option<u64> = None;
        soft.map_or(1024, |n| {
            usize::try_from(n / 4).unwrap_or(4096).clamp(64, 4096)
        })
    })
}

/// A child's open TCP sockets, counted against the child's, its execution's
/// and the process's limits, and given back as they close (or the child's
/// store is dropped).
#[derive(Default)]
struct ChildSockets {
    /// Table indices of the sockets it created, and whether through WASI 0.3
    /// (whose sockets are another resource type); dropped ones are pruned.
    live: Vec<(u32, bool)>,
    /// Sockets its execution's children hold.
    execution: Arc<AtomicUsize>,
    /// What to tell it, if it has no network, the first time it tries to
    /// use some (see [`OfflineNotice`]).
    offline: Option<OfflineNotice>,
}

/// The line a child without network gets on its stderr the first time a
/// name lookup or socket of its is refused, since its own error ("Could not
/// resolve host") reads like a DNS problem (#1080).
struct OfflineNotice {
    line: String,
    stderr: pipe::Writer,
}

impl ChildSockets {
    fn new(execution: Arc<AtomicUsize>, offline: Option<OfflineNotice>) -> Self {
        Self {
            live: Vec::new(),
            execution,
            offline,
        }
    }

    /// A name lookup or socket was refused: tell an offline child why, once.
    /// Best effort: dropped if its stderr is closed or full.
    fn refused(&mut self) {
        use wasmtime_wasi::p2::OutputStream;
        let Some(OfflineNotice { line, mut stderr }) = self.offline.take() else {
            return;
        };
        if stderr.check_write().is_ok_and(|room| room >= line.len()) {
            let _ = stderr.write(line.into());
        }
    }

    fn release(&self, n: usize) {
        self.execution.fetch_sub(n, Ordering::Relaxed);
        PROCESS_CHILD_SOCKETS.fetch_sub(n, Ordering::Relaxed);
    }

    /// Forget sockets the child has dropped.
    fn prune(&mut self, table: &ResourceTable) {
        let before = self.live.len();
        self.live.retain(|&(rep, p3)| {
            if p3 {
                table
                    .get(&Resource::<wasmtime_wasi::sockets::TcpSocket>::new_borrow(
                        rep,
                    ))
                    .is_ok()
            } else {
                table
                    .get(&Resource::<wasmtime_wasi::p2::TcpSocket>::new_borrow(rep))
                    .is_ok()
            }
        });
        self.release(before - self.live.len());
    }

    /// Reserve one more socket, if every limit allows it.
    fn admit(&self) -> bool {
        if self.live.len() >= MAX_CHILD_SOCKETS {
            return false;
        }
        if self.execution.fetch_add(1, Ordering::Relaxed) >= MAX_EXECUTION_SOCKETS {
            self.execution.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        if PROCESS_CHILD_SOCKETS.fetch_add(1, Ordering::Relaxed) >= max_process_child_sockets() {
            self.release(1);
            return false;
        }
        true
    }
}

impl Drop for ChildSockets {
    fn drop(&mut self) {
        self.release(self.live.len());
    }
}

/// `wasi:sockets/tcp-create-socket` and `ip-name-lookup` for children:
/// wasmtime-wasi's, with sockets counted against [`ChildSockets`] and
/// refusals reported to offline children (see [`OfflineNotice`]).
struct CountedSockets;

impl wasmtime::component::HasData for CountedSockets {
    type Data<'a> = CountedSocketsView<'a>;
}

struct CountedSocketsView<'a> {
    sockets: wasmtime_wasi::sockets::WasiSocketsCtxView<'a>,
    budget: &'a mut ChildSockets,
}

// The interface's error conversions, as wasmtime-wasi's.
impl wasmtime_wasi::p2::bindings::sockets::network::Host for CountedSocketsView<'_> {
    fn convert_error_code(
        &mut self,
        error: wasmtime_wasi::p2::SocketError,
    ) -> wasmtime::Result<wasmtime_wasi::p2::bindings::sockets::network::ErrorCode> {
        self.sockets.convert_error_code(error)
    }

    fn network_error_code(
        &mut self,
        err: Resource<wasmtime::Error>,
    ) -> wasmtime::Result<Option<wasmtime_wasi::p2::bindings::sockets::network::ErrorCode>> {
        self.sockets.network_error_code(err)
    }
}

impl wasmtime_wasi::p2::bindings::sockets::network::HostNetwork for CountedSocketsView<'_> {
    fn drop(
        &mut self,
        this: Resource<wasmtime_wasi::p2::bindings::sockets::network::Network>,
    ) -> wasmtime::Result<()> {
        wasmtime_wasi::p2::bindings::sockets::network::HostNetwork::drop(&mut self.sockets, this)
    }
}

impl wasmtime_wasi::p2::bindings::sockets::tcp_create_socket::Host for CountedSocketsView<'_> {
    fn create_tcp_socket(
        &mut self,
        family: wasmtime_wasi::p2::bindings::sockets::network::IpAddressFamily,
    ) -> wasmtime_wasi::p2::SocketResult<Resource<wasmtime_wasi::p2::TcpSocket>> {
        self.budget.prune(self.sockets.table);
        if !self.budget.admit() {
            return Err(
                wasmtime_wasi::p2::bindings::sockets::network::ErrorCode::NewSocketLimit.into(),
            );
        }
        let created =
            wasmtime_wasi::p2::bindings::sockets::tcp_create_socket::Host::create_tcp_socket(
                &mut self.sockets,
                family,
            );
        match created {
            Ok(socket) => {
                self.budget.live.push((socket.rep(), false));
                Ok(socket)
            }
            Err(e) => {
                self.budget.release(1);
                self.budget.refused();
                Err(e)
            }
        }
    }
}

// Name lookups, as wasmtime-wasi's. Children never resolve names themselves
// (the proxy does), so every lookup fails; an offline child is told why.
impl p2_lookup::Host for CountedSocketsView<'_> {
    fn resolve_addresses(
        &mut self,
        network: Resource<wasmtime_wasi::p2::Network>,
        name: String,
    ) -> wasmtime_wasi::p2::SocketResult<Resource<p2_lookup::ResolveAddressStream>> {
        let resolved = p2_lookup::Host::resolve_addresses(&mut self.sockets, network, name);
        if resolved.is_err() {
            self.budget.refused();
        }
        resolved
    }
}

impl p2_lookup::HostResolveAddressStream for CountedSocketsView<'_> {
    fn resolve_next_address(
        &mut self,
        stream: Resource<p2_lookup::ResolveAddressStream>,
    ) -> wasmtime_wasi::p2::SocketResult<Option<p2_lookup::IpAddress>> {
        p2_lookup::HostResolveAddressStream::resolve_next_address(&mut self.sockets, stream)
    }

    fn subscribe(
        &mut self,
        stream: Resource<p2_lookup::ResolveAddressStream>,
    ) -> wasmtime::Result<Resource<wasmtime_wasi::p2::DynPollable>> {
        p2_lookup::HostResolveAddressStream::subscribe(&mut self.sockets, stream)
    }

    async fn drop(
        &mut self,
        stream: Resource<p2_lookup::ResolveAddressStream>,
    ) -> wasmtime::Result<()> {
        p2_lookup::HostResolveAddressStream::drop(&mut self.sockets, stream).await
    }
}

/// WASI 0.3's `[static]tcp-socket.create`, counted against [`ChildSockets`]
/// as [`CountedSockets`] counts WASI 0.2's.
fn create_p3_tcp_socket(
    mut store: StoreContextMut<'_, ChildState>,
    (family,): (p3_sockets::IpAddressFamily,),
) -> wasmtime::Result<(Result<Resource<wasmtime_wasi::sockets::TcpSocket>, p3_sockets::ErrorCode>,)>
{
    let state = store.data_mut();
    state.sockets.prune(&state.table);
    if !state.sockets.admit() {
        // WASI 0.3 has no `new-socket-limit`.
        return Ok((Err(p3_sockets::ErrorCode::Other(Some(
            "socket limit reached".into(),
        ))),));
    }
    let mut sockets = wasmtime_wasi::sockets::WasiSocketsCtxView {
        ctx: state.wasi.sockets(),
        table: &mut state.table,
    };
    match p3_sockets::HostTcpSocket::create(&mut sockets, family) {
        Ok(socket) => {
            state.sockets.live.push((socket.rep(), true));
            Ok((Ok(socket),))
        }
        Err(e) => {
            state.sockets.release(1);
            state.sockets.refused();
            Ok((Err(e.downcast()?),))
        }
    }
}

/// What WASI 0.3's `resolve-addresses` returns.
type Resolved = Result<Vec<p3_sockets::IpAddress>, p3_lookup::ErrorCode>;

/// WASI 0.3's `resolve-addresses`, as wasmtime-wasi's, telling an offline
/// child why it failed (see [`OfflineNotice`]).
fn resolve_p3_addresses(
    accessor: &wasmtime::component::Accessor<ChildState>,
    (name,): (String,),
) -> std::pin::Pin<Box<dyn Future<Output = wasmtime::Result<(Resolved,)>> + Send + '_>> {
    use p3_lookup::HostWithStore;
    Box::pin(async move {
        let sockets = accessor.with_getter::<wasmtime_wasi::sockets::WasiSockets>(|state| {
            wasmtime_wasi::sockets::WasiSocketsCtxView {
                ctx: state.wasi.sockets(),
                table: &mut state.table,
            }
        });
        let resolved =
            <wasmtime_wasi::sockets::WasiSockets as HostWithStore<ChildState>>::resolve_addresses(
                &sockets, name,
            )
            .await?;
        if resolved.is_err() {
            accessor.with(|mut access| access.get().sockets.refused());
        }
        Ok((resolved,))
    })
}

/// The interface holding WASI 0.3's `tcp-socket.create`, as wasmtime-wasi
/// links it.
const P3_SOCKETS: &str = "wasi:sockets/types@0.3.0";
/// That function's name in it.
const P3_TCP_CREATE: &str = "[static]tcp-socket.create";
/// The interface holding WASI 0.3's `resolve-addresses`, as wasmtime-wasi
/// links it.
const P3_NAME_LOOKUP: &str = "wasi:sockets/ip-name-lookup@0.3.0";
/// That function's name in it.
const P3_RESOLVE: &str = "resolve-addresses";

/// Replace wasmtime-wasi's WASI 0.3 `tcp-socket.create` in `linker` with
/// [`create_p3_tcp_socket`].
///
/// Fails unless wasmtime-wasi defined it under [`P3_SOCKETS`]: after a
/// wasmtime-wasi upgrade moves the interface to another version, children
/// would otherwise create sockets through it uncounted.
fn count_p3_sockets(linker: &mut Linker<ChildState>) -> wasmtime::Result<()> {
    linker.allow_shadowing(false);
    let defined = linker
        .instance(P3_SOCKETS)?
        .func_wrap(P3_TCP_CREATE, create_p3_tcp_socket)
        .is_err();
    linker.allow_shadowing(true);
    if !defined {
        wasmtime::bail!("wasmtime-wasi no longer links `{P3_TCP_CREATE}` in `{P3_SOCKETS}`");
    }
    linker
        .instance(P3_SOCKETS)?
        .func_wrap(P3_TCP_CREATE, create_p3_tcp_socket)
}

/// Replace wasmtime-wasi's WASI 0.3 `resolve-addresses` in `linker` with
/// [`resolve_p3_addresses`], failing unless wasmtime-wasi defined it under
/// [`P3_NAME_LOOKUP`] (as [`count_p3_sockets`] does).
fn notice_p3_lookups(linker: &mut Linker<ChildState>) -> wasmtime::Result<()> {
    linker.allow_shadowing(false);
    let defined = linker
        .instance(P3_NAME_LOOKUP)?
        .func_wrap_concurrent(P3_RESOLVE, resolve_p3_addresses)
        .is_err();
    linker.allow_shadowing(true);
    if !defined {
        wasmtime::bail!("wasmtime-wasi no longer links `{P3_RESOLVE}` in `{P3_NAME_LOOKUP}`");
    }
    linker
        .instance(P3_NAME_LOOKUP)?
        .func_wrap_concurrent(P3_RESOLVE, resolve_p3_addresses)
}

/// Where a child finds the proxy's CA certificate (see [`ChildNet`]).
const CA_DIR: &str = "/etc/ssl/certs";
/// The CA bundle's file name in [`CA_DIR`].
const CA_FILE: &str = "ca-certificates.crt";
/// The env vars naming the proxy.
const PROXY_ENV: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"];
/// The env vars naming the CA bundle.
const CA_ENV: [&str; 4] = [
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];
/// Default for [`ResourceLimits::max_child_host_bytes`](crate::ResourceLimits::max_child_host_bytes).
pub(crate) const DEFAULT_CHILD_HOST_BYTES: u64 = 64 * 1024 * 1024;

/// An execution's limits on its children, from its
/// [`ResourceLimits`](crate::ResourceLimits) (`None` for the defaults).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ChildLimits {
    /// [`ResourceLimits::max_child_host_bytes`](crate::ResourceLimits::max_child_host_bytes).
    pub(crate) host_bytes: Option<u64>,
    /// [`ResourceLimits::max_child_memory_bytes`](crate::ResourceLimits::max_child_memory_bytes).
    pub(crate) memory_bytes: Option<u64>,
    /// [`ResourceLimits::max_child_spawn_wait`](crate::ResourceLimits::max_child_spawn_wait).
    pub(crate) spawn_wait: Option<std::time::Duration>,
}

impl ChildLimits {
    pub(crate) fn of(limits: &crate::ResourceLimits) -> Self {
        Self {
            host_bytes: limits.max_child_host_bytes,
            memory_bytes: limits.max_child_memory_bytes,
            spawn_wait: limits.max_child_spawn_wait,
        }
    }
}

/// `bytes` in whole MiB, rounded up, for notices.
fn mib(bytes: u64) -> u64 {
    bytes.div_ceil(1024 * 1024)
}

/// Where the host tells a process why a command it started was refused or
/// couldn't start (its own error, `limit-exceeded` or `spawn-failed`, doesn't
/// say which limit): one line on its stderr, as [`OfflineNotice`] does for
/// the network.
#[derive(Clone, Default)]
enum Notices {
    /// Nowhere (an isolated run, or a unit test).
    #[default]
    None,
    /// The guest's own stderr (fd 2): the shell's, for its commands.
    Guest(crate::wasm::FdCapture),
    /// A child's stderr, for the commands it runs.
    Child(pipe::Writer),
}

impl std::fmt::Debug for Notices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::None => "None",
            Self::Guest(_) => "Guest",
            Self::Child(_) => "Child",
        })
    }
}

impl Notices {
    /// Write `line`, best effort: dropped if a child's stderr is closed or
    /// full.
    fn write(&self, line: &str) {
        use wasmtime_wasi::p2::OutputStream;
        match self {
            Self::None => {}
            Self::Guest(stderr) => stderr.push(line.as_bytes()),
            Self::Child(stderr) => {
                let mut stderr = stderr.clone();
                if stderr.check_write().is_ok_and(|room| room >= line.len()) {
                    let _ = stderr.write(line.to_owned().into());
                }
            }
        }
    }
}

/// Host memory held for an execution's children's argv and env, outside the
/// guest's memory limit. The shell spawns every pipeline stage before running
/// any, so without this a script could make the host hold many large
/// argument lists at once. (Their stdio pipes are `PIPE_CAPACITY` each.)
///
/// Clones share it: nested children (see [`Spawner`]) draw on their
/// execution's.
#[derive(Debug, Clone)]
pub(crate) struct ChildBudget {
    limit: u64,
    used: Arc<AtomicU64>,
    /// Children spawned and not yet finished (or dropped), out of
    /// [`MAX_LIVE_CHILDREN`].
    live: Arc<AtomicUsize>,
    /// Linear memory the running children hold, out of `memory_limit`.
    memory: Arc<MemoryPool>,
    /// The most `memory` may hold.
    memory_limit: usize,
    /// How long a spawn waits for a live slot or room in `memory`.
    spawn_wait: std::time::Duration,
    /// The guest's stderr, where refusals of its own spawns are reported
    /// (see [`Notices`]).
    stderr: Option<crate::wasm::FdCapture>,
    /// Fuel children burned that their caller was never charged, because
    /// the run was dropped before its final charge (see [`Owed`]). The
    /// execution's guest is charged it on its next spawn or charge.
    owed_fuel: Arc<AtomicU64>,
    /// How the execution's commands ended, however deep.
    pub(crate) outcomes: count::CommandTally,
}

impl Default for ChildBudget {
    fn default() -> Self {
        Self::new(ChildLimits::default(), None)
    }
}

impl ChildBudget {
    /// A budget within `limits` (the defaults for `None`s), telling the
    /// guest through `stderr` when one of its spawns is refused.
    pub(crate) fn new(limits: ChildLimits, stderr: Option<crate::wasm::FdCapture>) -> Self {
        let memory = limits.memory_bytes.unwrap_or(DEFAULT_CHILD_MEMORY_BYTES);
        Self {
            limit: limits.host_bytes.unwrap_or(DEFAULT_CHILD_HOST_BYTES),
            used: Arc::default(),
            live: Arc::default(),
            memory: Arc::default(),
            memory_limit: usize::try_from(memory).unwrap_or(usize::MAX),
            spawn_wait: limits.spawn_wait.unwrap_or(DEFAULT_CHILD_SPAWN_WAIT),
            stderr,
            owed_fuel: Arc::default(),
            outcomes: count::CommandTally::default(),
        }
    }

    /// Take the fuel owed by dropped runs (see [`Owed`]), to charge the
    /// execution's guest.
    fn take_owed_fuel(&self) -> u64 {
        self.owed_fuel.swap(0, Ordering::Relaxed)
    }

    /// Owe the execution `fuel` a dropped run burned uncharged.
    fn owe_fuel(&self, fuel: u64) {
        self.owed_fuel.fetch_add(fuel, Ordering::Relaxed);
    }

    /// What a child running `cmd` is told when the memory pool can't fit it.
    fn pool_full(&self, cmd: &str) -> String {
        let used = self.memory.used.load(Ordering::Relaxed) as u64;
        // Not counting the one refused.
        let others = self.live.load(Ordering::Relaxed).saturating_sub(1);
        // Its own pool may have had room the server's budget didn't.
        let server = crate::MemoryBudget::global().map_or_else(String::new, |budget| {
            format!(
                "; server memory: {} of {} MiB in use",
                mib(budget.used()),
                mib(budget.limit())
            )
        });
        format!(
            "eryx: not enough memory for {cmd} (child memory pool full: {} of {} MiB in use; {others} commands running{server})\n",
            mib(used),
            mib(self.memory_limit as u64),
        )
    }

    /// Refuse a spawn over the live-child limit, telling its spawner why.
    fn refuse_live(&self, notices: &Notices) {
        tracing::warn!("child spawn over the live-child limit");
        notices.write(&format!(
            "eryx: too many commands running (limit {MAX_LIVE_CHILDREN})\n"
        ));
    }

    /// Refuse a spawn of `name`, needing `needs` bytes of instance
    /// metadata, that the memory pool can't fit, telling its spawner why.
    fn refuse_memory(&self, notices: &Notices, name: &str, needs: usize) {
        tracing::warn!(
            needs,
            used = self.memory.used.load(Ordering::Relaxed),
            "no room in the child memory pool for a child's instance metadata"
        );
        notices.write(&self.pool_full(name));
    }

    /// The children's memory pool, which the execution's own
    /// [`MemoryTracker`](crate::wasm::MemoryTracker) reports the peak of.
    pub(crate) fn memory(&self) -> Arc<MemoryPool> {
        Arc::clone(&self.memory)
    }

    /// Take `bytes` from the budget, or fail if that would overdraw it.
    fn charge(&self, bytes: u64) -> Result<(), ProcessError> {
        let charged = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|&u| u <= self.limit)
            });
        if let Err(used) = charged {
            tracing::warn!(
                limit = self.limit,
                used,
                bytes,
                "child host-memory budget exhausted"
            );
            return Err(ProcessError::LimitExceeded);
        }
        Ok(())
    }

    fn release(&self, bytes: u64) {
        let _ = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_sub(bytes))
            });
    }
}

/// Add the `eryx:process` interface to a sandbox linker.
pub(crate) fn add_to_linker(linker: &mut Linker<ExecutorState>) -> wasmtime::Result<()> {
    bindings::eryx::process::process::add_to_linker::<_, HasSelf<ExecutorState>>(linker, |s| s)?;
    bindings::eryx::process::execution::add_to_linker::<_, HasSelf<ExecutorState>>(linker, |s| s)
}

/// A WASI 0.2 or 0.3 command component that a shell sandbox can run as an
/// external command.
///
/// Cloning is cheap: clones share the compiled component, so registering one
/// multicall binary under several names (see
/// [`SandboxBuilder::with_commands`](crate::SandboxBuilder::with_commands))
/// compiles it once.
#[derive(Clone)]
pub struct Command {
    pre: Pre,
    /// Whether its children's `CONNECT`s are blind tunnels.
    tunnels: bool,
    /// Whether its children may run commands themselves.
    spawns: bool,
    /// Host memory its instances' metadata takes, charged to the children's
    /// memory pool while one runs (see `vmctx`).
    vmctx: usize,
    /// Its network, if it's been narrowed from the execution's: at
    /// registration (see [`Command::with_network`]), or for one execution
    /// (see [`CommandOptions::with_network`]), which replaces that.
    network: Option<crate::net::ChildNetwork>,
    /// The credentials its requests get in this execution (see
    /// [`Credential`](crate::net::Credential)).
    credentials: Vec<Arc<crate::net::Credential>>,
    /// Its default environment (see [`Command::with_env`]).
    env: Vec<(String, String)>,
    /// What it and its children see mounted on top of their parent's
    /// filesystem (see [`Command::with_mount`]).
    #[cfg(feature = "unstable-vfs")]
    mounts: Vec<crate::session::VolumeMount>,
}

/// Per-execution options for one registered command, which can only take
/// away from what it has: see
/// [`ExecuteOptions::with_command_options`](crate::ExecuteOptions::with_command_options).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct CommandOptions {
    network: Option<crate::net::ChildNetwork>,
    no_tunnels: bool,
    no_spawn: bool,
    no_credentials: bool,
}

impl CommandOptions {
    /// No changes: the command as registered.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Give this command's children `network` instead of the execution's
    /// child network, within it: [`ChildNetwork::None`](crate::ChildNetwork::None)
    /// takes their network away, [`Inherit`](crate::ChildNetwork::Inherit)
    /// keeps the execution's, and [`Narrow`](crate::ChildNetwork::Narrow)
    /// allows only what both it and the execution's allow. Their connections
    /// and bytes count against the narrowed config's limits and the
    /// execution's. An execution with no child network can't give one
    /// command any: the execution fails to start.
    #[must_use]
    pub fn with_network(mut self, network: crate::net::ChildNetwork) -> Self {
        self.network = Some(network);
        self
    }

    /// No blind tunnels for this command's children in this execution, even
    /// if it was registered with [`Command::allow_tunnels`].
    #[must_use]
    pub fn without_tunnels(mut self) -> Self {
        self.no_tunnels = true;
        self
    }

    /// Don't let this command run commands in this execution, even if it was
    /// registered with [`Command::allow_spawn`].
    #[must_use]
    pub fn without_spawn(mut self) -> Self {
        self.no_spawn = true;
        self
    }

    /// No [`Credential`](crate::net::Credential)s for this command's
    /// requests in this execution, even ones given for every child.
    #[must_use]
    pub fn without_credentials(mut self) -> Self {
        self.no_credentials = true;
        self
    }
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Command").finish_non_exhaustive()
    }
}

impl Command {
    /// Compile a command component from a `.wasm` file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read or compiled, or isn't a
    /// WASI 0.2 or 0.3 command (it must export `wasi:cli/run` and import only
    /// WASI).
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|e| {
            ErrorKind::Initialization(format!("failed to read command {}: {e}", path.display()))
        })?;
        Self::from_bytes(&bytes)
    }

    /// Compile a command from its `.wasm` bytes: a WASI 0.2 or 0.3 command
    /// component, or a WASI preview 1 command module (built for
    /// `wasm32-wasip1`, say), which is adapted into a 0.2 component first
    /// (see [`to_component`](Self::to_component)).
    ///
    /// # Errors
    ///
    /// Returns an error if the bytes don't compile, or aren't a WASI command.
    pub fn from_bytes(wasm: &[u8]) -> Result<Self, Error> {
        let wasm = preview1::to_component(wasm)?;
        let engine = crate::Executor::child_engine()?;
        let component =
            Component::from_binary(&engine, &wasm).map_err(ErrorKind::wasm_component)?;
        Self::from_component(&engine, &component, vmctx::estimate(&wasm))
    }

    /// `wasm` as a command component: unchanged if it's a component, and
    /// adapted into a WASI 0.2 command component if it's a WASI preview 1
    /// command module, with the `wasi_snapshot_preview1` adapter of the
    /// wasmtime eryx links (as `wasm-tools component new --adapt` does).
    /// [`from_bytes`](Self::from_bytes) does this itself; it's for compiling
    /// a preview 1 command ahead of time, as `eryx-precompile compile` does.
    ///
    /// # Errors
    ///
    /// Returns an error for a core module that isn't a preview 1 command: a
    /// reactor (no `_start`), or one that doesn't import
    /// `wasi_snapshot_preview1`.
    pub fn to_component(wasm: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>, Error> {
        preview1::to_component(wasm)
    }

    /// Inspect a command's `.wasm` bytes before registering it: which WASI
    /// version it runs as, each interface it imports and whether children get
    /// it, what it exports, and why it can't run, if it can't
    /// (`eryx-precompile commands inspect` prints this). It reads the
    /// component without compiling it.
    ///
    /// # Errors
    ///
    /// Returns an error if the bytes are neither a component nor a WASI
    /// preview 1 command module. One that can't run as a command is reported
    /// in [`CommandInfo::problem`] instead.
    pub fn inspect(wasm: &[u8]) -> Result<CommandInfo, Error> {
        let component = match preview1::to_component(wasm) {
            Ok(component) => component,
            // A preview 1 module eryx can't adapt (a reactor, say) is one it
            // can't run, not one it can't inspect.
            Err(e) if preview1::is_preview1(wasm) => {
                let why = match e.kind() {
                    ErrorKind::Initialization(why) => why.clone(),
                    _ => e.to_string(),
                };
                return Ok(CommandInfo::unadaptable(why));
            }
            Err(e) => return Err(e),
        };
        let mut info = imports::inspect(&component)?;
        info.preview1 = matches!(component, std::borrow::Cow::Owned(_));
        Ok(info)
    }

    /// Whether `precompiled` (or its last bytes) carries the stamp of what
    /// its instances need of the host's memory. Every command precompiled
    /// by [`Executor::precompile`](crate::Executor::precompile) (or its
    /// variants) does; one without it is charged 4 MiB per running child,
    /// which fits fewer children in their memory pool. Release builds check
    /// their commands with this.
    #[must_use]
    pub fn is_stamped(precompiled: &[u8]) -> bool {
        vmctx::stamped(precompiled).is_some()
    }

    /// Load a command precompiled by
    /// [`Executor::precompile`](crate::Executor::precompile) (or
    /// `eryx-precompile compile`, without `--language`).
    ///
    /// # Safety
    ///
    /// This function is unsafe because Wasmtime cannot fully validate
    /// pre-compiled components for safety. Only use this with pre-compiled
    /// bytes you control and trust. Using untrusted bytes can lead to arbitrary
    /// code execution. The same contract as
    /// [`Executor::from_precompiled`](crate::Executor::from_precompiled).
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::IncompatiblePrecompiled`] if another eryx version
    /// precompiled it, and an error if it isn't a WASI 0.2 or 0.3 command.
    #[cfg(any(feature = "embedded", feature = "preinit", feature = "env-pack"))]
    #[allow(unsafe_code)]
    pub unsafe fn from_precompiled(precompiled: &[u8]) -> Result<Self, Error> {
        let engine = crate::Executor::child_engine()?;
        // SAFETY: the caller guarantees the bytes are trusted eryx output.
        let component = unsafe { Component::deserialize(&engine, precompiled) }
            .map_err(crate::wasm::deserialize_error)?;
        Self::from_component(&engine, &component, precompiled_vmctx(precompiled))
    }

    /// Load a precompiled command from a file; see
    /// [`from_precompiled`](Self::from_precompiled).
    ///
    /// # Safety
    ///
    /// This function is unsafe because Wasmtime cannot fully validate
    /// pre-compiled components for safety. Only use this with files you
    /// control and trust. Using untrusted files can lead to arbitrary code
    /// execution. The file is memory-mapped, so it must also not be modified
    /// while the command is loaded.
    ///
    /// # Errors
    ///
    /// As for [`from_precompiled`](Self::from_precompiled).
    #[cfg(any(feature = "embedded", feature = "preinit", feature = "env-pack"))]
    #[allow(unsafe_code)]
    pub unsafe fn from_precompiled_file(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let engine = crate::Executor::child_engine()?;
        // SAFETY: the caller guarantees the file is trusted and unchanging.
        let component = unsafe { Component::deserialize_file(&engine, path) }
            .map_err(crate::wasm::deserialize_error)?;
        let vmctx = precompiled_vmctx(&file_tail(path).unwrap_or_default());
        Self::from_component(&engine, &component, vmctx)
    }

    /// Run `language`'s embedded runtime as a command, as the shell runs
    /// `python3 -c CODE`, through the runtime's `run-command` export: for
    /// Python, register it as `python` and `python3`, and for JavaScript as
    /// `node` and `js`, with
    /// [`SandboxBuilder::with_commands`](crate::SandboxBuilder::with_commands).
    /// Python, JavaScript and the shell can run as commands so far. The
    /// embedded shell already registers itself as `sh` and `bash`, for
    /// commands that [spawn](Self::allow_spawn) them (git's aliases and
    /// hooks), unless
    /// [`without_embedded_commands`](crate::SandboxBuilder::without_embedded_commands);
    /// the shell's own `sh` runs in its guest instead.
    ///
    /// A guest child is a fresh instance of the runtime (for Python, the
    /// pre-initialized interpreter with the embedded standard library; for
    /// JavaScript, QuickJS with `node:fs` on the shell's files). It
    /// sees the shell's filesystem, environment, working directory and
    /// stdio, burns the execution's fuel and counts against the children's
    /// memory like any child, and gets no callbacks and no network
    /// ([`with_network`](Self::with_network) doesn't apply to it, and a
    /// [`Credential`](crate::net::Credential) can't be for it). Python and
    /// JavaScript run no commands. The shell runs those of the command that
    /// spawned it, as a spawning command's child would
    /// ([`allow_spawn`](Self::allow_spawn) is implied): one level deeper,
    /// within its spawner's network.
    ///
    /// # Errors
    ///
    /// Returns an error if `language` can't run as a command, or its
    /// embedded runtime can't be extracted or loaded.
    #[cfg(all(feature = "embedded", any(feature = "unstable-vfs", feature = "shell")))]
    pub fn guest(language: crate::Language) -> Result<Self, Error> {
        let runtime = crate::embedded::runtime_path(language)?
            .ok_or(ErrorKind::MissingRuntime { language })?;
        let stdlib = match language {
            crate::Language::Python => Some(
                crate::embedded::EmbeddedResources::get()?
                    .stdlib_path
                    .clone(),
            ),
            _ => None,
        };
        // SAFETY: the runtime eryx embedded at build time, extracted and
        // checked against the embedded bytes.
        #[allow(unsafe_code)]
        unsafe {
            Self::guest_from_precompiled_file(language, runtime, stdlib)
        }
    }

    /// Run a precompiled `language` runtime as a command, like
    /// [`guest`](Self::guest) does the embedded one: for Python, with the
    /// standard library at `stdlib`. The runtime must have been precompiled
    /// by this eryx version and export `run-command`.
    ///
    /// # Safety
    ///
    /// As for [`from_precompiled_file`](Self::from_precompiled_file): only a
    /// file you trust, which mustn't change while the command is loaded.
    ///
    /// # Errors
    ///
    /// Returns an error if `language` can't run as a command, the file
    /// doesn't load, or it's stamped for another language.
    #[cfg(all(
        any(feature = "embedded", feature = "preinit"),
        any(feature = "unstable-vfs", feature = "shell")
    ))]
    #[allow(unsafe_code)]
    pub unsafe fn guest_from_precompiled_file(
        language: crate::Language,
        path: impl AsRef<Path>,
        stdlib: Option<std::path::PathBuf>,
    ) -> Result<Self, Error> {
        if !matches!(
            language,
            crate::Language::Python | crate::Language::JavaScript | crate::Language::Shell
        ) {
            return Err(ErrorKind::Initialization(format!(
                "{language} can't run as a command yet: only python, javascript and the shell can"
            ))
            .into());
        }
        let path = path.as_ref();
        // SAFETY: the caller vouches for the file.
        let executor = unsafe { crate::Executor::for_guest_command(language, path, stdlib) }?;
        Ok(Self {
            pre: Pre::Guest(Arc::new(executor)),
            tunnels: false,
            // The shell runs commands; it's what it's for.
            spawns: language == crate::Language::Shell,
            // Not `precompiled_vmctx`: a runtime is rarely stamped, so it'd
            // only warn.
            vmctx: usize::try_from(
                vmctx::stamped(&file_tail(path).unwrap_or_default()).unwrap_or(vmctx::UNSTAMPED),
            )
            .unwrap_or(usize::MAX),
            network: None,
            credentials: Vec::new(),
            env: Vec::new(),
            #[cfg(feature = "unstable-vfs")]
            mounts: Vec::new(),
        })
    }

    /// Mount `path` read-only as a Python guest command's site-packages, as
    /// [`SandboxBuilder::with_site_packages`](crate::SandboxBuilder::with_site_packages)
    /// does for a sandbox: at `/site-packages` the first time, where
    /// `eryx-precompile --site-packages` mounted the packages a runtime was
    /// pre-initialized with, so the modules they import lazily load.
    ///
    /// # Errors
    ///
    /// Returns an error if this isn't a Python guest command (see
    /// [`guest_from_precompiled_file`](Self::guest_from_precompiled_file)),
    /// or it has been cloned: call this first.
    #[cfg(all(
        any(feature = "embedded", feature = "preinit"),
        any(feature = "unstable-vfs", feature = "shell")
    ))]
    pub fn with_site_packages(
        mut self,
        path: impl Into<std::path::PathBuf>,
    ) -> Result<Self, Error> {
        let Pre::Guest(executor) = self.pre else {
            return Err(
                ErrorKind::Initialization("only a guest command has site-packages".into()).into(),
            );
        };
        if executor.language() != crate::Language::Python {
            return Err(ErrorKind::Initialization(
                "only a Python guest command has site-packages".into(),
            )
            .into());
        }
        let executor = Arc::try_unwrap(executor).map_err(|_| {
            ErrorKind::Initialization(
                "add site-packages to a guest command before cloning it".into(),
            )
        })?;
        self.pre = Pre::Guest(Arc::new(executor.with_library_path(path)));
        Ok(self)
    }

    /// Whether it runs a guest runtime (see [`guest`](Self::guest)).
    fn is_guest(&self) -> bool {
        #[cfg(all(
            any(feature = "embedded", feature = "preinit"),
            any(feature = "unstable-vfs", feature = "shell")
        ))]
        return matches!(self.pre, Pre::Guest(_));
        #[cfg(not(all(
            any(feature = "embedded", feature = "preinit"),
            any(feature = "unstable-vfs", feature = "shell")
        )))]
        false
    }

    /// `vfs` (its parent's, forked) with this command's mounts on top.
    #[cfg(feature = "unstable-vfs")]
    fn mount(
        &self,
        vfs: Option<eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>>,
    ) -> Result<Option<eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>>, Error> {
        if self.mounts.is_empty() {
            return Ok(vfs);
        }
        let mut vfs = vfs.unwrap_or_else(crate::wasm::empty_vfs);
        for volume in &self.mounts {
            vfs.unmount(&volume.guest_path);
            crate::session::executor::mount_volume(&mut vfs, volume)?;
        }
        Ok(Some(vfs))
    }

    fn from_component(engine: &Engine, component: &Component, vmctx: u64) -> Result<Self, Error> {
        #[cfg(test)]
        tests::COMPILED.with(|n| n.set(n.get() + 1));
        let pre = Pre::new(child_linker(engine)?, engine, component)?;
        Ok(Self {
            pre,
            tunnels: false,
            spawns: false,
            vmctx: usize::try_from(vmctx).unwrap_or(usize::MAX),
            network: None,
            credentials: Vec::new(),
            env: Vec::new(),
            #[cfg(feature = "unstable-vfs")]
            mounts: Vec::new(),
        })
    }

    /// Let this command's children open blind `CONNECT` tunnels through the
    /// child proxy, for protocols the proxy can't inspect (e.g. git over
    /// SSH-in-TLS, or a client pinning certificates), when the sandbox gives
    /// children network (see
    /// [`SandboxBuilder::with_child_network`](crate::SandboxBuilder::with_child_network)).
    ///
    /// A tunnel skips everything the proxy does with requests: **no** secret
    /// substitution (placeholders go out as they are), **no** HTTP rules (a
    /// host with rules is refused a tunnel), **no** scrubbing of responses,
    /// and nothing is checked beyond the `CONNECT` host and the addresses it
    /// resolves to, so the child can reach other virtual hosts served from
    /// the same address (e.g. behind a CDN). Every `CONNECT` from such a
    /// child is a tunnel.
    #[must_use]
    pub fn allow_tunnels(mut self) -> Self {
        self.tunnels = true;
        self
    }

    /// Give this command's children `network` instead of the sandbox's
    /// child network (see
    /// [`SandboxBuilder::with_child_network`](crate::SandboxBuilder::with_child_network)),
    /// within it, in every execution:
    /// [`ChildNetwork::None`](crate::ChildNetwork::None) takes their network
    /// away, [`Inherit`](crate::ChildNetwork::Inherit) keeps the sandbox's,
    /// and [`Narrow`](crate::ChildNetwork::Narrow) allows only what both it
    /// and the sandbox's allow, with its limits counted per name the command
    /// is registered under, on top of the execution's. Commands its children
    /// run (see [`allow_spawn`](Self::allow_spawn)) are held within it too.
    ///
    /// An execution's [`CommandOptions::with_network`] replaces it for that
    /// execution, within the sandbox's child network too.
    ///
    /// [`build`](crate::SandboxBuilder::build) fails if the sandbox gives
    /// children no network and this gives the command some, or if a
    /// [`Narrow`](crate::ChildNetwork::Narrow) config is invalid (see
    /// [`NetConfig::validate`](crate::NetConfig::validate)). A pool lease
    /// without a network (see
    /// [`SandboxBuilder::with_network_per_lease`](crate::SandboxBuilder::with_network_per_lease))
    /// leaves the command's children offline, whatever this says.
    #[must_use]
    pub fn with_network(mut self, network: crate::net::ChildNetwork) -> Self {
        self.network = Some(network);
        self
    }

    /// Let this command's children run commands themselves, through
    /// `eryx:process/run`, as git runs `git` for `stash` or `worktree add`,
    /// or `eryx:process/pipe`, with live pipes, as git runs its
    /// `remote-https` helper.
    ///
    /// They resolve names against the same commands and see the same
    /// filesystem as the shell's children, and share their execution's
    /// limits: its fuel, child memory, live children and host memory. Their
    /// network is held within this command's: each gets only what both this
    /// command's network and its own command's allow (none at all if this
    /// command has none, and tunnels only if both may), and credentials for
    /// its command only where this command's network reaches. Children nest
    /// at most 4 deep (the shell's are the first), and each nested run's
    /// stdout and stderr are capped at 16 MiB (a piped command's flow
    /// through pipes instead).
    /// A command spawns only if it was registered with this too.
    #[must_use]
    pub fn allow_spawn(mut self) -> Self {
        self.spawns = true;
        self
    }

    /// Start the command with `key` set to `value` unless whoever runs it
    /// (the shell, or a command that [spawns](Self::allow_spawn) it) sets
    /// `key` itself: a default, such as git's `GIT_CONFIG_NOSYSTEM=1` or
    /// go's `GOROOT`, that a script can still override (but not unset: a
    /// caller without `key` gets the default). Setting `key` again
    /// replaces its value. Its children get it only if the command passes it
    /// on, as it does the rest of its environment. The child proxy's
    /// variables (see
    /// [`SandboxBuilder::with_child_network`](crate::SandboxBuilder::with_child_network))
    /// replace a default of the same name.
    #[must_use]
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into();
        self.env.retain(|(k, _)| *k != key);
        self.env.push((key, value.into()));
        self
    }

    /// Mount `volume` in this command's filesystem: on top of the files it
    /// sees anyway (its parent's, which start as the sandbox's), for it and
    /// the commands it [spawns](Self::allow_spawn), not for the shell or other
    /// commands. Read-only unless `volume` is writable, and a storage volume
    /// (an overlay, say) works as it does for a sandbox. Register the same
    /// mount on each command of a group that needs it (go's `go`,
    /// `go-compile`, `go-asm` and `go-link` all need `GOROOT`): each command
    /// sees it, run by the shell or by another of them.
    ///
    /// A mount replaces whatever its parent has at the same path: the
    /// sandbox's volume, or the same mount from a command that spawned it.
    /// One below another mount (`/data/go` under `/data`) shows through
    /// it. The child proxy's CA certificate (see
    /// [`SandboxBuilder::with_child_network`](crate::SandboxBuilder::with_child_network))
    /// replaces a mount at its directory. A host directory is opened each
    /// time the command runs; if that fails, the command fails to start,
    /// with the reason on stderr.
    #[cfg(feature = "unstable-vfs")]
    #[must_use]
    pub fn with_mount(mut self, volume: crate::session::VolumeMount) -> Self {
        self.mounts.push(volume);
        self
    }
}

/// Stamp `precompiled`, wasmtime's output for `wasm`, with what its
/// instances need of the host's memory, if `wasm` is a command (it exports
/// `wasi:cli/run`), so a sandbox can charge each running child for it.
/// Every [`Executor::precompile`](crate::Executor::precompile) variant
/// calls this; runtimes, which aren't commands, are left alone.
pub(crate) fn stamp_if_command(precompiled: &mut Vec<u8>, wasm: &[u8]) {
    if imports::inspect(wasm).is_ok_and(|info| info.wasi.is_some()) {
        vmctx::stamp(precompiled, vmctx::estimate(wasm));
    }
}

/// What a precompiled command's instances need of the host's memory, as
/// [`stamp_if_command`] recorded it.
#[cfg(any(feature = "embedded", feature = "preinit", feature = "env-pack"))]
fn precompiled_vmctx(precompiled: &[u8]) -> u64 {
    vmctx::stamped(precompiled).unwrap_or_else(|| {
        tracing::warn!(
            "precompiled command has no instance-metadata stamp (not built by \
             Executor::precompile?): each child is charged {} MiB of the child memory pool",
            vmctx::UNSTAMPED >> 20
        );
        vmctx::UNSTAMPED
    })
}

/// The last bytes of `path`, where a stamp would be.
#[cfg(any(feature = "embedded", feature = "preinit", feature = "env-pack"))]
fn file_tail(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(vmctx::STAMP_LEN as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    Ok(tail)
}

/// An execution's network for its children: the sandbox's policy, secrets
/// and budget (shared with the guest's connections), and the proxies started
/// for them, one inspecting and one tunnelling per network (the execution's,
/// and each command's narrowed one). Nested children use the same one,
/// within their parent's network (see [`NetScope`]). They live as long as
/// the execution (see [`ExecutorState::disconnect`]), well inside their CAs'
/// validity.
pub(crate) struct ChildNet {
    net: crate::net::ChildNetPolicy,
    /// Commands' narrowed networks (see [`CommandOptions::with_network`]),
    /// by [`NetScope::narrowed`], made on first use.
    narrowed: HashMap<Vec<String>, crate::net::ChildNetPolicy>,
    /// Started proxies, by the network they serve ([`NetScope::narrowed`]),
    /// the command whose credentials they hold, if any, and whether they
    /// tunnel.
    proxies: HashMap<(Vec<String>, Option<String>, bool), ProxyLink>,
    /// TCP sockets its children hold, together.
    sockets: Arc<AtomicUsize>,
}

/// The network a child has, which any children it spawns are held within:
/// a nested child gets only what both its parent's network and its own
/// command's allow.
#[derive(Clone, Debug)]
struct NetScope {
    /// The commands whose narrowed networks it's within, outermost first
    /// (none: the execution's).
    narrowed: Vec<String>,
    /// Whether it may open blind tunnels.
    tunnels: bool,
}

impl NetScope {
    /// The shell's: its children get their commands' own networks.
    fn execution() -> Self {
        Self {
            narrowed: Vec::new(),
            tunnels: true,
        }
    }
}

/// A started proxy, and the host directory holding its CA certificate for
/// children to mount read-only at [`CA_DIR`].
struct ProxyLink {
    proxy: crate::net::ChildProxy,
    ca_dir: tempfile::TempDir,
}

impl ChildNet {
    /// From [`ConnectionManager::child_network`](crate::ConnectionManager::child_network).
    pub(crate) fn new(net: crate::net::ChildNetPolicy) -> Self {
        Self {
            net,
            narrowed: HashMap::new(),
            proxies: HashMap::new(),
            sockets: Arc::default(),
        }
    }

    /// The proxy for a child of the command `name` (`command`) spawned by a
    /// child with the network `within`, started on first use, and the
    /// child's own network; `None` if the command's network is
    /// [`ChildNetwork::None`](crate::ChildNetwork::None).
    fn link(
        &mut self,
        within: &NetScope,
        name: &str,
        command: &Command,
    ) -> std::io::Result<Option<(ChildLink, NetScope)>> {
        use crate::net::ChildNetwork;
        let mut scope = NetScope {
            narrowed: within.narrowed.clone(),
            tunnels: within.tunnels && command.tunnels,
        };
        /// The network `path` names, made by an earlier spawn's `link`.
        fn policy<'a>(
            net: &'a crate::net::ChildNetPolicy,
            narrowed: &'a HashMap<Vec<String>, crate::net::ChildNetPolicy>,
            path: &[String],
        ) -> std::io::Result<&'a crate::net::ChildNetPolicy> {
            if path.is_empty() {
                return Ok(net);
            }
            narrowed
                .get(path)
                .ok_or_else(|| std::io::Error::other("a parent's network is missing"))
        }
        match &command.network {
            None | Some(ChildNetwork::Inherit) => {}
            Some(ChildNetwork::None) => return Ok(None),
            Some(ChildNetwork::Narrow(config)) => {
                scope.narrowed.push(name.to_owned());
                if !self.narrowed.contains_key(&scope.narrowed) {
                    // Checked at build and per execution already, so this
                    // is only the policy's own guarantee.
                    let narrowed = policy(&self.net, &self.narrowed, &within.narrowed)?
                        .narrowed((**config).clone())
                        .map_err(|e| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                format!("command {name}'s network: {e}"),
                            )
                        })?;
                    self.narrowed.insert(scope.narrowed.clone(), narrowed);
                }
            }
        }
        let policy = policy(&self.net, &self.narrowed, &scope.narrowed)?;
        // A command with credentials gets a proxy of its own, so no other
        // command's children can use them.
        let own = (!command.credentials.is_empty()).then(|| name.to_owned());
        let key = (scope.narrowed.clone(), own, scope.tunnels);
        let link = match self.proxies.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let proxy = policy.start_proxy_with(scope.tunnels, &command.credentials, name)?;
                let ca_dir = tempfile::tempdir()?;
                std::fs::write(ca_dir.path().join(CA_FILE), proxy.ca_pem())?;
                entry.insert(ProxyLink { proxy, ca_dir })
            }
        };
        Ok(Some((
            ChildLink {
                proxy: link.proxy.addr(),
                proxy_auth: link.proxy.userinfo().map(str::to_owned),
                ca_dir: link.ca_dir.path().to_path_buf(),
                sockets: Arc::clone(&self.sockets),
            },
            scope,
        )))
    }
}

/// What a child needs to reach its proxy.
#[derive(Clone)]
struct ChildLink {
    proxy: std::net::SocketAddr,
    /// `user:password` the proxy requires, if it holds credentials.
    proxy_auth: Option<String>,
    ca_dir: std::path::PathBuf,
    /// Its execution's count of children's sockets.
    sockets: Arc<AtomicUsize>,
}

impl ChildLink {
    /// The env vars pointing a child's HTTP clients at the proxy and its CA.
    fn env(&self) -> Vec<(String, String)> {
        let proxy = match &self.proxy_auth {
            Some(auth) => format!("http://{auth}@{}", self.proxy),
            None => format!("http://{}", self.proxy),
        };
        let ca = format!("{CA_DIR}/{CA_FILE}");
        let named =
            |names: [&str; 4], value: String| names.map(|name| (name.to_owned(), value.clone()));
        named(PROXY_ENV, proxy)
            .into_iter()
            .chain(named(CA_ENV, ca))
            .collect()
    }
}

/// What a child needs to run commands of its own (see
/// [`Command::allow_spawn`]): its execution's commands, budget and network.
#[derive(Clone)]
pub(crate) struct Spawner {
    commands: Commands,
    budget: ChildBudget,
    /// Weak, so a child left unwaited can't keep the execution's proxies
    /// (and its secrets) alive after it ends.
    net: Option<std::sync::Weak<std::sync::Mutex<ChildNet>>>,
    /// The network of the child it spawns for, which its children are held
    /// within: `None` if that child has none, so they get none either.
    within: Option<NetScope>,
    /// How deep the children it spawns are (the shell's are 1).
    depth: usize,
    /// Where its children's process events go, for the shell's `wait` to
    /// report: shared by every descendant of one of the shell's children.
    traces: Option<Arc<std::sync::Mutex<NestedTraces>>>,
    /// The [`NestedTrace`] id of the process it spawns for, as its
    /// children's parent: `None` for the shell's child (or untraced).
    parent: Option<u64>,
    /// Where the process it spawns for is told why a command was refused.
    notices: Notices,
    /// When its execution times out, for a guest child's `time-left`.
    #[cfg(all(
        any(feature = "embedded", feature = "preinit"),
        any(feature = "unstable-vfs", feature = "shell")
    ))]
    deadline: Option<std::time::Instant>,
}

/// Nested children's process events, queued for the `wait` of the shell's
/// child they descend from: only it can reach the execution's trace.
#[derive(Default)]
struct NestedTraces {
    next: u64,
    events: Vec<NestedEvent>,
}

enum NestedEvent {
    Start {
        id: u64,
        /// Its caller's id; `None` for the shell's child.
        parent: Option<u64>,
        argv: Vec<String>,
        at: std::time::Instant,
    },
    End {
        id: u64,
        outcome: Result<i32, String>,
        at: std::time::Instant,
    },
}

impl NestedTraces {
    fn push(traces: &std::sync::Mutex<NestedTraces>, event: NestedEvent) {
        traces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .events
            .push(event);
    }
}

/// A nested child's process events: its start when made, its end when
/// [`end`](Self::end)ed, or `killed` if it's dropped first (its caller was
/// killed, or the execution ended, midway).
struct NestedTrace {
    traces: Arc<std::sync::Mutex<NestedTraces>>,
    id: u64,
    ended: bool,
}

impl NestedTrace {
    /// Start `run`'s trace, if `spawner` (its caller's) traces, and make it
    /// the parent of the children `run` spawns.
    fn start(spawner: &Spawner, run: &mut ChildRun) -> Option<Self> {
        let traces = spawner.traces.clone()?;
        let id = {
            let mut queue = traces
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.next += 1;
            queue.next
        };
        let at = std::time::Instant::now();
        let parent = spawner.parent;
        let argv = run.argv.clone();
        NestedTraces::push(
            &traces,
            NestedEvent::Start {
                id,
                parent,
                argv,
                at,
            },
        );
        if let Some(spawner) = &mut run.spawner {
            spawner.parent = Some(id);
        }
        Some(Self {
            traces,
            id,
            ended: false,
        })
    }

    fn end(mut self, outcome: Result<i32, String>) {
        self.ended = true;
        NestedTraces::push(
            &self.traces,
            NestedEvent::End {
                id: self.id,
                outcome,
                at: std::time::Instant::now(),
            },
        );
    }
}

impl Drop for NestedTrace {
    fn drop(&mut self) {
        if !self.ended {
            NestedTraces::push(
                &self.traces,
                NestedEvent::End {
                    id: self.id,
                    outcome: Err("killed".to_owned()),
                    at: std::time::Instant::now(),
                },
            );
        }
    }
}

/// A child ready to run, with the parent's ends of its pipes.
struct Prepared {
    run: ChildRun,
    stdin: pipe::Writer,
    stdout: pipe::Reader,
    stderr: pipe::Reader,
}

impl Spawner {
    /// The commands it runs.
    #[cfg(all(
        any(feature = "embedded", feature = "preinit"),
        any(feature = "unstable-vfs", feature = "shell")
    ))]
    pub(crate) fn commands(&self) -> Commands {
        self.commands.clone()
    }

    /// Set up a child running `cmd` (see [`Self::prepare_uncounted`]),
    /// counting a spawn refused before it runs. With `may_wait`, a spawn of
    /// the execution's shell over the live-child limit or the memory pool
    /// waits for room when it runs, rather than being refused now.
    fn prepare(
        &self,
        may_wait: bool,
        cmd: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cwd: String,
        #[cfg(any(feature = "unstable-vfs", feature = "shell"))] vfs: Option<
            eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>,
        >,
    ) -> Result<Prepared, ProcessError> {
        let name = cmd.clone();
        let registered = self.commands.get(&cmd).is_some();
        self.prepare_uncounted(
            may_wait,
            cmd,
            args,
            env,
            cwd,
            #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
            vfs,
        )
        .inspect_err(|e| count::refused(&name, registered, e, &self.budget.outcomes))
    }

    /// Set up a child running `cmd`: its command, environment, proxy, live
    /// slot and pipes, and its argv and env charged to the budget.
    fn prepare_uncounted(
        &self,
        may_wait: bool,
        cmd: String,
        args: Vec<String>,
        mut env: Vec<(String, String)>,
        cwd: String,
        #[cfg(any(feature = "unstable-vfs", feature = "shell"))] vfs: Option<
            eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>,
        >,
    ) -> Result<Prepared, ProcessError> {
        let spawned = std::time::Instant::now();
        if self.depth > MAX_SPAWN_DEPTH {
            tracing::warn!(cmd, depth = self.depth, "nested spawns too deep");
            return Err(ProcessError::LimitExceeded);
        }
        let command = self
            .commands
            .get(&cmd)
            .ok_or(ProcessError::CommandNotFound)?
            .clone();
        // The caller's values win over the command's defaults.
        for (key, value) in &command.env {
            if !env.iter().any(|(k, _)| k == key) {
                env.push((key.clone(), value.clone()));
            }
        }
        #[cfg(feature = "unstable-vfs")]
        let vfs = match command.mount(vfs) {
            Ok(vfs) => vfs,
            Err(e) => {
                self.notices.write(&format!("eryx: {cmd}: {e}\n"));
                return Err(ProcessError::SpawnFailed);
            }
        };
        // WASI 0.2 has no working directory; tell the child where it is.
        if !env.iter().any(|(k, _)| k == "PWD") {
            env.push(("PWD".to_owned(), cwd));
        }
        // With network, children get the proxy, a nested one no more than
        // the child spawning it. (Secrets' placeholders come from the shell,
        // which exports them.) Guest children have no network (yet), so no
        // proxy.
        let network = match (&self.net, &self.within) {
            (Some(_), _) if command.is_guest() => None,
            (Some(net), Some(within)) => match net
                .upgrade()
                .ok_or_else(|| std::io::Error::other("the execution has ended"))
                .and_then(|net| {
                    net.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .link(within, &cmd, &command)
                }) {
                Ok(link) => link,
                Err(e) => {
                    tracing::warn!(error = %e, "starting the child proxy failed");
                    return Err(ProcessError::SpawnFailed);
                }
            },
            _ => None,
        };
        let (network, scope) = network.unzip();
        // A guest has no proxy, so one that spawns (the shell) holds its
        // children within its spawner's network instead.
        let scope = if command.is_guest() {
            self.within.clone()
        } else {
            scope
        };
        // Python's and JavaScript's wording, naming the command.
        let offline = network.is_none().then(|| {
            let whose = if self.net.is_some() {
                "this command"
            } else {
                "commands in this sandbox"
            };
            format!(
                "eryx: networking not enabled for {whose} ({cmd} has no network)
"
            )
        });
        let mut argv = vec![cmd];
        argv.extend(args);
        // What the host holds, not just the text: each string's header too,
        // so many empty or short entries cost what they take.
        let argv_bytes = argv
            .iter()
            .map(|a| a.len() + size_of::<String>())
            .sum::<usize>();
        let args_bytes = argv_bytes
            + env
                .iter()
                .map(|(k, v)| k.len() + v.len() + 2 * size_of::<String>())
                .sum::<usize>();
        let name = &argv[0];
        if args_bytes > MAX_ARGS_BYTES {
            tracing::warn!(args_bytes, "child spawn over the argument limit");
            self.notices.write(&format!(
                "eryx: argument list too long for {name} ({args_bytes} bytes; limit {} MiB)\n",
                mib(MAX_ARGS_BYTES as u64)
            ));
            return Err(ProcessError::LimitExceeded);
        }
        // Only the execution's own shell's children wait (depth 1). A nested
        // or piped command's spawner holds a live slot and memory itself,
        // which may be what the spawn would wait for, so it's refused at once.
        let may_wait = may_wait && self.depth == 1 && !self.budget.spawn_wait.is_zero();
        let pool = &self.budget.memory;
        let limit = self.budget.memory_limit;
        // What it reserves: what it needs to start, or what runs of its
        // command have grown to (see `footprint`). A guest (a nested shell)
        // runs in its own store, so only its metadata is charged here.
        // Only a spawn that may wait reserves its learned footprint: one that
        // can't would be refused for room it may not need.
        let (reservation, mut memory) = if command.is_guest() {
            (command.vmctx, ChildMemory::empty(Arc::clone(pool), limit))
        } else {
            // A command that spawns reserves only its start: its children
            // draw on the same pool, and can't use room it reserved.
            let reservation = if may_wait && !command.spawns {
                footprint::reservation(name, command.vmctx, limit)
            } else {
                command.vmctx
            };
            (
                reservation,
                ChildMemory::empty(Arc::clone(pool), limit).learning(name),
            )
        };
        let live = LiveSlot::take(&self.budget.live, pool);
        let admitted = live.is_some() && memory.try_admit(reservation, command.vmctx);
        // Over a limit, the spawn waits for room when it runs (see
        // `ChildRun::wait_for_room`), if it may and there's a place to.
        let waiting = match (&live, admitted) {
            (Some(_), true) => None,
            // One the pool can't fit even alone never will.
            // A reservation learned in a larger pool may not fit this one.
            _ if !may_wait || reservation > self.budget.memory_limit => None,
            _ => {
                let joined = Waiting::join(pool, live.is_none(), reservation, command.vmctx);
                if joined.is_none() {
                    let reason = if live.is_none() {
                        count::WaitFor::Live
                    } else {
                        count::WaitFor::Memory
                    };
                    count::spawn_wait(reason, count::WaitResult::OverCap, None);
                }
                joined
            }
        };
        if waiting.is_none() {
            if live.is_none() {
                self.budget.refuse_live(&self.notices);
                return Err(ProcessError::LimitExceeded);
            }
            if !admitted {
                self.budget.refuse_memory(&self.notices, name, reservation);
                return Err(ProcessError::LimitExceeded);
            }
        }
        let mut args = Held {
            budget: self.budget.clone(),
            bytes: 0,
        };
        // A nested child's trace keeps a copy of its argv (see `NestedTrace`).
        let traced = if self.traces.is_some() { argv_bytes } else { 0 };
        if let Err(e) = args.charge((args_bytes + traced) as u64) {
            self.notices.write(&format!(
                "eryx: not enough room for {name}'s arguments (commands' arguments and environments hold {} of {} MiB)\n",
                mib(self.budget.used.load(Ordering::Relaxed)),
                mib(self.budget.limit),
            ));
            return Err(e);
        }

        let (stdin_tx, stdin_rx) = pipe::pipe(PIPE_CAPACITY);
        let (stdout_tx, stdout_rx) = pipe::pipe(PIPE_CAPACITY);
        let (stderr_tx, stderr_rx) = pipe::pipe(PIPE_CAPACITY);
        let run = ChildRun {
            spawned,
            pre: command.pre,
            argv,
            env,
            stdin: stdin_rx,
            stdout: stdout_tx,
            stderr: stderr_tx.clone(),
            fuel: 0,
            fuel_used: Arc::default(),
            memory,
            _live: live,
            waiting,
            may_wait,
            _args: args,
            network,
            offline,
            notices: self.notices.clone(),
            spawner: command.spawns.then(|| Spawner {
                within: scope,
                depth: self.depth + 1,
                traces: Some(self.traces.clone().unwrap_or_default()),
                // Set once its trace starts (`NestedTrace::start`).
                parent: None,
                notices: Notices::Child(stderr_tx.clone()),
                ..self.clone()
            }),
            #[cfg(all(
                any(feature = "embedded", feature = "preinit"),
                any(feature = "unstable-vfs", feature = "shell")
            ))]
            deadline: self.deadline,
            #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
            vfs,
        };
        Ok(Prepared {
            run,
            stdin: stdin_tx,
            stdout: stdout_rx,
            stderr: stderr_rx,
        })
    }
}

/// A host directory an isolated command sees, at `guest`.
#[cfg(feature = "env-pack")]
pub(crate) struct Mount<'a> {
    pub(crate) host: &'a Path,
    pub(crate) guest: &'a str,
    pub(crate) writable: bool,
}

/// What an isolated command may use.
#[cfg(feature = "env-pack")]
pub(crate) struct IsolatedLimits {
    /// Bytes of linear memory.
    pub(crate) memory: usize,
    /// Fuel (roughly, wasm instructions).
    pub(crate) fuel: u64,
    /// Wall-clock time.
    pub(crate) timeout: std::time::Duration,
    /// Bytes kept of each of stdout and stderr.
    pub(crate) output: usize,
}

#[cfg(feature = "env-pack")]
impl Command {
    /// Load a precompiled command to run with
    /// [`run_isolated`](Self::run_isolated): it's linked with plain WASI 0.2
    /// (a WASI 0.3 command fails to link), so its filesystem is the host
    /// directories it's given, never a sandbox's VFS (which `unstable-vfs`
    /// and `shell` put in place of WASI's filesystem for children, empty for
    /// one without a parent).
    ///
    /// # Safety
    ///
    /// As for [`from_precompiled`](Self::from_precompiled): only bytes eryx
    /// precompiled and you trust.
    #[allow(unsafe_code)]
    pub(crate) unsafe fn from_precompiled_isolated(precompiled: &[u8]) -> Result<Self, Error> {
        let engine = crate::Executor::child_engine()?;
        // SAFETY: the caller guarantees the bytes are trusted eryx output.
        let component = unsafe { Component::deserialize(&engine, precompiled) }
            .map_err(crate::wasm::deserialize_error)?;
        let pre = Pre::new(isolated_linker(&engine)?, &engine, &component)?;
        Ok(Self {
            pre,
            tunnels: false,
            spawns: false,
            vmctx: usize::try_from(precompiled_vmctx(precompiled)).unwrap_or(usize::MAX),
            network: None,
            credentials: Vec::new(),
            env: Vec::new(),
            #[cfg(feature = "unstable-vfs")]
            mounts: Vec::new(),
        })
    }

    /// Run the command on its own, outside any sandbox, with `argv`, no
    /// environment variables, empty stdin, no network (no sockets or name
    /// lookups), and only `mounts` as its filesystem, within `limits`.
    /// Returns its exit code, stdout and stderr. Load it with
    /// [`from_precompiled_isolated`](Self::from_precompiled_isolated), or
    /// with `unstable-vfs` or `shell` it sees an empty filesystem instead of
    /// `mounts`.
    pub(crate) async fn run_isolated(
        &self,
        argv: &[String],
        mounts: &[Mount<'_>],
        limits: &IsolatedLimits,
    ) -> Result<(i32, Vec<u8>, Vec<u8>), Error> {
        use wasmtime_wasi::p2::pipe::MemoryOutputPipe;

        let fail = |message: String| Error::from(ErrorKind::Execution(message));
        let stdout = MemoryOutputPipe::new(limits.output);
        let stderr = MemoryOutputPipe::new(limits.output);
        let mut wasi = WasiCtxBuilder::new();
        wasi.args(argv)
            .stdout(stdout.clone())
            .stderr(stderr.clone())
            .allow_tcp(false)
            .allow_udp(false)
            .allow_ip_name_lookup(false)
            .socket_addr_check(|_, _| Box::pin(async { false }));
        for mount in mounts {
            let perms = if mount.writable {
                wasmtime_wasi::FsPerms::ReadWrite
            } else {
                wasmtime_wasi::FsPerms::ReadOnly
            };
            wasi.preopened_dir(mount.host, mount.guest, perms)
                .map_err(|e| fail(format!("mounting {}: {e}", mount.host.display())))?;
        }
        let engine = self.pre.engine();
        crate::wasm::ensure_epoch_ticker(engine)?;
        let mut store = Store::new(
            engine,
            ChildState {
                wasi: wasi.build(),
                table: child_table(),
                // A pool of its own: an isolated run shares no execution's.
                limits: ChildMemory::reserve(Arc::default(), limits.memory, self.vmctx)
                    .ok_or_else(|| fail(format!("{} needs more memory than its limit", argv[0])))?,
                // No network: TCP is off.
                sockets: ChildSockets::default(),
                fuel: limits.fuel,
                fuel_used: Arc::default(),
                // Isolated commands run nothing else.
                spawner: None,
                stderr: None,
                piped: piped::Runs::default(),
                #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
                vfs: None,
            },
        );
        store.limiter(|s| &mut s.limits);
        store.set_max_fibers(MAX_CHILD_FIBERS);
        store
            .set_fuel(limits.fuel)
            .map_err(|e| fail(format!("setting fuel: {e}")))?;
        // Yield on every tick, so the timeout below can drop a CPU-bound run.
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(|_| Ok(UpdateDeadline::Yield(1)));

        let run = async {
            match self.pre.run(&mut store).await {
                Err(e) => Err(fail(format!("instantiating {}: {e}", argv[0]))),
                Ok(Err(e)) => Err(fail(format!("{} failed: {e}", argv[0]))),
                Ok(Ok(code)) => Ok(code),
            }
        };
        let code = tokio::time::timeout(limits.timeout, run)
            .await
            .map_err(|_| fail(format!("{} timed out after {:?}", argv[0], limits.timeout)))??;
        drop(store);
        Ok((code, stdout.contents().to_vec(), stderr.contents().to_vec()))
    }
}

/// A command pre-instantiated for the WASI version it targets, or a guest
/// runtime run through its `run-command` export (see [`Command::guest`]).
#[derive(Clone)]
enum Pre {
    P2(wasmtime_wasi::p2::bindings::CommandPre<ChildState>),
    P3(wasmtime_wasi::p3::bindings::CommandPre<ChildState>),
    /// Loaded on the child engine. Only with `embedded` or `preinit`: its one
    /// constructor, [`Command::guest_from_precompiled_file`], loads a
    /// precompiled runtime, which needs the unsafe code the crate forbids
    /// without them.
    #[cfg(all(
        any(feature = "embedded", feature = "preinit"),
        any(feature = "unstable-vfs", feature = "shell")
    ))]
    Guest(Arc<crate::Executor>),
}

impl Pre {
    /// Pre-instantiate `component` with `linker`: as WASI 0.3 if it exports
    /// 0.3's `wasi:cli/run`, else as WASI 0.2.
    fn new(
        linker: &Linker<ChildState>,
        engine: &Engine,
        component: &Component,
    ) -> Result<Self, Error> {
        let p3 = component
            .component_type()
            .exports(engine)
            .any(|(name, _)| name.starts_with("wasi:cli/run@0.3."));
        let pre = linker
            .instantiate_pre(component)
            .map_err(|e| imports::explain(engine, component, e))?;
        Ok(if p3 {
            Self::P3(
                wasmtime_wasi::p3::bindings::CommandPre::new(pre)
                    .map_err(|e| imports::explain(engine, component, e))?,
            )
        } else {
            Self::P2(
                wasmtime_wasi::p2::bindings::CommandPre::new(pre)
                    .map_err(|e| imports::explain(engine, component, e))?,
            )
        })
    }

    fn engine(&self) -> &Engine {
        match self {
            Self::P2(pre) => pre.engine(),
            Self::P3(pre) => pre.engine(),
            #[cfg(all(
                any(feature = "embedded", feature = "preinit"),
                any(feature = "unstable-vfs", feature = "shell")
            ))]
            Self::Guest(executor) => executor.engine(),
        }
    }

    /// Instantiate the command in `store` and run it. The outer error is a
    /// failed instantiation; the inner one a trap, other than an exit.
    async fn run(&self, store: &mut Store<ChildState>) -> wasmtime::Result<wasmtime::Result<i32>> {
        let ran = match self {
            #[cfg(all(
                any(feature = "embedded", feature = "preinit"),
                any(feature = "unstable-vfs", feature = "shell")
            ))]
            Self::Guest(_) => {
                return Err(wasmtime::Error::msg(
                    "a guest command runs in a sandbox store, not a child's",
                ));
            }
            Self::P2(pre) => {
                let command = pre.instantiate_async(&mut *store).await?;
                store.data_mut().limits.instantiating(None);
                command.wasi_cli_run().call_run(&mut *store).await
            }
            Self::P3(pre) => {
                let command = pre.instantiate_async(&mut *store).await?;
                store.data_mut().limits.instantiating(None);
                store
                    .run_concurrent(async move |accessor| {
                        command.wasi_cli_run().call_run(accessor).await
                    })
                    .await
                    .and_then(|ran| ran)
            }
        };
        Ok(match ran {
            Ok(Ok(())) => Ok(0),
            Ok(Err(())) => Ok(1),
            Err(e) => match e.downcast_ref::<wasmtime_wasi::I32Exit>() {
                Some(exit) => Ok(exit.0),
                None => Err(e),
            },
        })
    }
}

/// In-guest commands that count as commands for an execution's
/// allow-list: the shell's own `grep`, and `sh`/`bash` (nested shells).
/// `list-commands` names each one the execution allows, and the guest
/// refuses those it doesn't list.
const GUEST_COMMANDS: [&str; 3] = ["grep", "sh", "bash"];

/// The commands a sandbox can spawn, by name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Commands {
    registered: Arc<HashMap<String, Command>>,
    /// Which of [`GUEST_COMMANDS`] this execution allows; `None` allows all.
    guest: Option<Vec<&'static str>>,
}

impl Commands {
    /// The registered commands' names.
    pub(crate) fn registered_names(&self) -> impl Iterator<Item = &str> {
        self.registered.keys().map(String::as_str)
    }

    pub(crate) fn insert(&mut self, name: String, command: Command) {
        Arc::make_mut(&mut self.registered).insert(name, command);
    }

    /// Just the commands named in `allowed`, for one execution; `None`
    /// keeps them all, and `Some` of an empty list leaves none. Names that
    /// aren't registered or [`GUEST_COMMANDS`] are ignored.
    pub(crate) fn only(&self, allowed: Option<&[String]>) -> Self {
        let Some(allowed) = allowed else {
            return self.clone();
        };
        let mut registered = HashMap::new();
        let mut guest = Vec::new();
        for name in allowed {
            if let Some(command) = self.registered.get(name) {
                registered.insert(name.clone(), command.clone());
            } else if let Some(builtin) = GUEST_COMMANDS.iter().find(|b| **b == name) {
                guest.push(*builtin);
            } else {
                tracing::debug!(command = %name, "allowed command isn't registered");
            }
        }
        Self {
            registered: Arc::new(registered),
            guest: Some(guest),
        }
    }

    /// Check the networks commands were registered with (see
    /// [`Command::with_network`]) against the sandbox's child network:
    /// whether it gives children any (`child_net`).
    ///
    /// # Errors
    ///
    /// Fails if a command has network the sandbox doesn't give children, or
    /// an invalid narrowed config.
    pub(crate) fn check_networks(&self, child_net: bool) -> Result<(), Error> {
        use crate::net::ChildNetwork;
        for (name, command) in self.registered.iter() {
            if !child_net
                && matches!(
                    command.network,
                    Some(ChildNetwork::Inherit | ChildNetwork::Narrow(_))
                )
            {
                return Err(ErrorKind::Initialization(format!(
                    "command {name} can't have network: the sandbox gives children none"
                ))
                .into());
            }
            if let Some(ChildNetwork::Narrow(config)) = &command.network {
                config.validate().map_err(|e| {
                    ErrorKind::Initialization(format!("command {name}'s network: {e}"))
                })?;
            }
        }
        Ok(())
    }

    /// The commands one execution gets: just those in `allowed` (see
    /// [`only`](Self::only)), with `options` applied.
    ///
    /// # Errors
    ///
    /// Fails if an option names a command that isn't registered, or gives a
    /// command network when the execution has no child network
    /// (`child_net`), since an option can only take away; or if a credential
    /// is invalid, the execution has no child network, or a credential names
    /// a command that isn't registered, has no network or tunnels (so could
    /// never use it).
    pub(crate) fn for_execution(
        &self,
        allowed: Option<&[String]>,
        options: &HashMap<String, CommandOptions>,
        child_net: bool,
        credentials: &[Arc<crate::net::Credential>],
    ) -> Result<Self, Error> {
        use crate::net::ChildNetwork;
        let mut commands = self.only(allowed);
        for (name, option) in options {
            if !self.registered.contains_key(name) {
                return Err(ErrorKind::Initialization(format!(
                    "command options for {name}, which isn't a registered command"
                ))
                .into());
            }
            if !child_net
                && matches!(
                    option.network,
                    Some(ChildNetwork::Inherit | ChildNetwork::Narrow(_))
                )
            {
                return Err(ErrorKind::Initialization(format!(
                    "command {name} can't have network: the execution gives children none"
                ))
                .into());
            }
            if let Some(ChildNetwork::Narrow(config)) = &option.network {
                config.validate().map_err(|e| {
                    ErrorKind::Initialization(format!("command {name}'s network: {e}"))
                })?;
            }
            let registered = Arc::make_mut(&mut commands.registered);
            if let Some(command) = registered.get_mut(name) {
                command.tunnels &= !option.no_tunnels;
                command.spawns &= !option.no_spawn;
                if option.network.is_some() {
                    command.network.clone_from(&option.network);
                }
            }
        }
        self.attach_credentials(&mut commands, options, child_net, credentials)?;
        Ok(commands)
    }

    /// The registered commands one execution (`allowed`, `options`, as for
    /// [`Self::for_execution`]) may give one of `credentials` to, and so a
    /// proxy with a password: those it allows that have a network and that
    /// a credential is for.
    pub(crate) fn credentialed_names(
        &self,
        allowed: Option<&[String]>,
        options: &HashMap<String, CommandOptions>,
        credentials: &[&crate::net::Credential],
    ) -> Vec<String> {
        use crate::net::ChildNetwork;
        if credentials.is_empty() {
            return Vec::new();
        }
        self.only(allowed)
            .registered
            .iter()
            .filter(|(name, command)| {
                let option = options.get(*name);
                let network = option
                    .and_then(|o| o.network.as_ref())
                    .or(command.network.as_ref());
                !option.is_some_and(|o| o.no_credentials)
                    && !command.is_guest()
                    && !matches!(network, Some(ChildNetwork::None))
                    && credentials.iter().any(|c| c.for_command(name))
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Give each of `commands` the `credentials` that are for it, unless its
    /// options take them away; see [`Self::for_execution`] for the errors.
    fn attach_credentials(
        &self,
        commands: &mut Self,
        options: &HashMap<String, CommandOptions>,
        child_net: bool,
        credentials: &[Arc<crate::net::Credential>],
    ) -> Result<(), Error> {
        use crate::net::ChildNetwork;
        let fail = |message: String| Err(ErrorKind::Initialization(message).into());
        if credentials.is_empty() {
            return Ok(());
        }
        for credential in credentials {
            credential.validate().map_err(ErrorKind::Initialization)?;
        }
        if !child_net {
            // The script's own requests get those for it; any for children
            // could never be used.
            if credentials
                .iter()
                .any(|c| !c.is_for_script() || c.commands().is_some_and(|cs| !cs.is_empty()))
            {
                return fail(
                    "credentials for commands need a child network: the execution gives \
                     children none"
                        .into(),
                );
            }
            return Ok(());
        }
        for credential in credentials {
            for name in credential.commands().unwrap_or_default() {
                if !self.registered.contains_key(name) {
                    return fail(format!(
                        "a credential for {name}, which isn't a registered command"
                    ));
                }
            }
        }
        let registered = Arc::make_mut(&mut commands.registered);
        for (name, command) in registered.iter_mut() {
            if options.get(name).is_some_and(|o| o.no_credentials) {
                continue;
            }
            let named = || {
                credentials
                    .iter()
                    .any(|c| c.commands().is_some_and(|cs| cs.contains(name)))
            };
            if command.is_guest() {
                if named() {
                    return fail(format!(
                        "command {name} has a credential but runs a guest runtime, which has \
                         no network"
                    ));
                }
                continue;
            }
            if matches!(command.network, Some(ChildNetwork::None)) {
                if named() {
                    return fail(format!(
                        "command {name} has a credential but no network in this execution"
                    ));
                }
                continue;
            }
            if command.tunnels && named() {
                return fail(format!(
                    "command {name} has a credential but opens blind tunnels, which can't \
                     carry one: take its tunnels away with CommandOptions::without_tunnels"
                ));
            }
            command.credentials = credentials
                .iter()
                .filter(|c| c.for_command(name))
                .cloned()
                .collect();
        }
        Ok(())
    }

    /// What `list-commands` reports: the registered commands, and the
    /// guest's own the execution allows.
    fn names(&self) -> Vec<String> {
        let guest = GUEST_COMMANDS
            .iter()
            .filter(|b| {
                self.guest
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(b))
            })
            .filter(|b| !self.registered.contains_key(**b));
        self.registered
            .keys()
            .cloned()
            .chain(guest.map(|b| (*b).to_owned()))
            .collect()
    }

    /// The registered command `name`, if this execution may spawn it.
    fn get(&self, name: &str) -> Option<&Command> {
        self.registered.get(name)
    }

    /// Register `command` as `name` unless something already is.
    #[cfg(all(feature = "embedded", feature = "coreutils"))]
    pub(crate) fn insert_if_absent(&mut self, name: &str, command: &Command) {
        if !self.registered.contains_key(name) {
            Arc::make_mut(&mut self.registered).insert(name.to_owned(), command.clone());
        }
    }
}

/// The linker children are instantiated with: WASI 0.2 and 0.3, plus the
/// hybrid VFS with `unstable-vfs` or `shell`. Built once, for the child engine.
fn child_linker(engine: &Engine) -> Result<&'static Linker<ChildState>, Error> {
    static LINKER: OnceLock<Linker<ChildState>> = OnceLock::new();
    if let Some(linker) = LINKER.get() {
        return Ok(linker);
    }
    let wasm_err = |e: wasmtime::Error| ErrorKind::WasmEngine(e.to_string());
    let mut linker = Linker::<ChildState>::new(engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(wasm_err)?;
    wasmtime_wasi::p3::add_to_linker(&mut linker).map_err(wasm_err)?;
    linker.allow_shadowing(true);
    // Count children's sockets (see ChildSockets).
    wasmtime_wasi::p2::bindings::sockets::tcp_create_socket::add_to_linker::<_, CountedSockets>(
        &mut linker,
        |state: &mut ChildState| CountedSocketsView {
            sockets: wasmtime_wasi::sockets::WasiSocketsCtxView {
                ctx: state.wasi.sockets(),
                table: &mut state.table,
            },
            budget: &mut state.sockets,
        },
    )
    .map_err(wasm_err)?;
    p2_lookup::add_to_linker::<_, CountedSockets>(&mut linker, |state: &mut ChildState| {
        CountedSocketsView {
            sockets: wasmtime_wasi::sockets::WasiSocketsCtxView {
                ctx: state.wasi.sockets(),
                table: &mut state.table,
            },
            budget: &mut state.sockets,
        }
    })
    .map_err(wasm_err)?;
    count_p3_sockets(&mut linker).map_err(wasm_err)?;
    notice_p3_lookups(&mut linker).map_err(wasm_err)?;
    add_run_to_linker(&mut linker).map_err(wasm_err)?;
    piped::add_to_linker(&mut linker).map_err(wasm_err)?;
    #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
    {
        eryx_vfs::add_hybrid_vfs_to_linker(&mut linker)
            .map_err(|e| ErrorKind::WasmEngine(e.to_string()))?;
        eryx_vfs::add_hybrid_vfs_to_linker_p3(&mut linker)
            .map_err(|e| ErrorKind::WasmEngine(e.to_string()))?;
    }
    linker.allow_shadowing(false);
    Ok(LINKER.get_or_init(|| linker))
}

/// The linker isolated commands are instantiated with: WASI 0.2 only.
#[cfg(feature = "env-pack")]
fn isolated_linker(engine: &Engine) -> Result<&'static Linker<ChildState>, Error> {
    static LINKER: OnceLock<Linker<ChildState>> = OnceLock::new();
    if let Some(linker) = LINKER.get() {
        return Ok(linker);
    }
    let mut linker = Linker::<ChildState>::new(engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker)
        .map_err(|e| ErrorKind::WasmEngine(e.to_string()))?;
    Ok(LINKER.get_or_init(|| linker))
}

/// A child's store data.
pub(crate) struct ChildState {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: ChildMemory,
    sockets: ChildSockets,
    /// Fuel it may burn, and has burned as of its last epoch tick, nested
    /// run (which charges it its own children's) or, once its store is
    /// dropped, its end (see [`Metered`]).
    fuel: u64,
    fuel_used: Arc<AtomicU64>,
    /// How it runs commands of its own, if its command may.
    spawner: Option<Spawner>,
    /// Its stderr, which its piped children's stderr goes to (see
    /// [`piped`]); `None` when it's captured instead.
    stderr: Option<pipe::Writer>,
    /// Its piped commands (see [`piped`]), run by its pipe calls.
    piped: piped::Runs,
    #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
    vfs: Option<eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>>,
}

/// The memory an execution's running children hold, and the most the
/// execution held at once, its own guest's and its children's together: what
/// it reports as its peak memory.
#[derive(Debug, Default)]
pub(crate) struct MemoryPool {
    /// What the running children hold, out of the execution's
    /// `max_child_memory_bytes`: their reservations, or their use where
    /// that's more.
    used: AtomicUsize,
    /// What they use of that, for the execution's peak: a reservation they
    /// haven't grown into isn't memory anything holds.
    in_use: AtomicUsize,
    /// The execution's own guest memory (linear memory doesn't shrink).
    guest: AtomicU64,
    /// The most `guest + used` has been.
    peak: AtomicU64,
    /// Signalled whenever memory or a live slot is given back, for spawns
    /// waiting for room (see [`MemoryPool::wait_until`]).
    released: tokio::sync::Notify,
    /// Spawns waiting for room, out of [`MAX_SPAWN_WAITERS`].
    waiting: AtomicUsize,
}

impl MemoryPool {
    /// Take `bytes` of the pool if they fit within `limit`, and within the
    /// process's [`MemoryBudget`](crate::MemoryBudget) if one is installed.
    fn try_take(&self, limit: usize, bytes: usize) -> bool {
        let taken = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|&u| u <= limit)
            })
            .is_ok();
        if !taken {
            return false;
        }
        if !crate::budget::take(bytes as u64) {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
            return false;
        }
        self.record();
        true
    }

    /// Wake every spawn waiting for room.
    fn wake(&self) {
        self.released.notify_waiters();
    }

    /// Wait until `ready` gives something, retrying it each time memory or
    /// a live slot is given back, here or to the process's memory budget,
    /// or `None` once `until` passes.
    ///
    /// The wake-ups are registered before each try, so a release between a
    /// failed try and the wait still wakes it.
    async fn wait_until<R>(
        &self,
        until: tokio::time::Instant,
        mut ready: impl FnMut() -> Option<R>,
    ) -> Option<R> {
        loop {
            let mut released = std::pin::pin!(self.released.notified());
            released.as_mut().enable();
            let mut budget = std::pin::pin!(crate::budget::released());
            // Polled once, so it's registered before the try below.
            let _ = futures::poll!(budget.as_mut());
            if let Some(got) = ready() {
                return Some(got);
            }
            let either = async {
                tokio::select! {
                    () = released => {}
                    () = budget => {}
                }
            };
            if tokio::time::timeout_at(until, either).await.is_err() {
                return ready();
            }
        }
    }

    fn record(&self) {
        let used = self.in_use.load(Ordering::Relaxed) as u64;
        let total = self.guest.load(Ordering::Relaxed).saturating_add(used);
        self.peak.fetch_max(total, Ordering::Relaxed);
    }

    /// The execution's own guest memory grew to `bytes`.
    pub(crate) fn guest_grew(&self, bytes: u64) {
        self.guest.fetch_max(bytes, Ordering::Relaxed);
        self.record();
    }

    /// The most the guest and its children held at once.
    pub(crate) fn peak(&self) -> u64 {
        self.peak.load(Ordering::Relaxed)
    }
}

/// A child's share of `pool`, which may grow to `limit` (its execution's
/// `max_child_memory_bytes`), given back when its store is dropped.
#[derive(Debug)]
pub(crate) struct ChildMemory {
    pool: Arc<MemoryPool>,
    /// What it holds of the pool: its reservation, or what it uses once
    /// that's more.
    held: usize,
    /// What it uses: its instance metadata, memories and tables.
    used: usize,
    /// What it used once instantiated, and the most it has used: learned
    /// on its exit as its command's footprint (see [`footprint`]) when
    /// `command` names it.
    start: usize,
    peak: usize,
    command: Option<String>,
    limit: usize,
    /// Whether the pool has refused it anything.
    refused: bool,
    /// While the child is being instantiated, until when its memories' and
    /// tables' initial sizes may wait for room (see
    /// [`ChildMemory::instantiating`]). A running child's grows never wait:
    /// it could be waiting on memory only its own exit gives back.
    instantiating: Option<tokio::time::Instant>,
}

impl ChildMemory {
    /// A share of `pool` holding `bytes` already (for the child's instance
    /// metadata), or `None` if that doesn't fit `limit`: for a run with no
    /// learned reservation (an isolated one, or a test's).
    #[cfg(any(test, feature = "env-pack"))]
    fn reserve(pool: Arc<MemoryPool>, limit: usize, bytes: usize) -> Option<Self> {
        let mut memory = Self::empty(pool, limit);
        memory.try_hold(bytes).then_some(memory)
    }

    /// A share of `pool` holding nothing yet.
    fn empty(pool: Arc<MemoryPool>, limit: usize) -> Self {
        Self {
            pool,
            held: 0,
            used: 0,
            start: 0,
            peak: 0,
            command: None,
            limit,
            refused: false,
            instantiating: None,
        }
    }

    /// Learn its peak as a footprint of `command` when it's dropped.
    fn learning(mut self, command: &str) -> Self {
        self.command = Some(command.to_owned());
        self
    }

    /// Use `bytes` more, taking from the pool what doesn't fit its
    /// reservation, if that fits; without counting a refusal against the
    /// child.
    fn try_hold(&mut self, bytes: usize) -> bool {
        let used = self.used.saturating_add(bytes);
        let extra = used.saturating_sub(self.held);
        if extra > 0 && !self.pool.try_take(self.limit, extra) {
            return false;
        }
        self.held += extra;
        self.used = used;
        self.peak = self.peak.max(used);
        self.pool.in_use.fetch_add(bytes, Ordering::Relaxed);
        self.pool.record();
        true
    }

    /// Hold `reservation` of the pool and use `metadata` of it (its instance
    /// metadata), if the reservation fits.
    fn try_admit(&mut self, reservation: usize, metadata: usize) -> bool {
        let extra = reservation.saturating_sub(self.held);
        if extra > 0 && !self.pool.try_take(self.limit, extra) {
            return false;
        }
        self.held += extra;
        self.try_hold(metadata)
    }

    /// Let the child's initial memories and tables wait for room until
    /// `until`, while it's instantiated; `None` once it has been.
    fn instantiating(&mut self, until: Option<tokio::time::Instant>) {
        if until.is_none() && self.start == 0 {
            self.start = self.used;
        }
        self.instantiating = until;
    }

    /// Take `bytes` more of the pool, if they fit.
    fn charge(&mut self, bytes: usize) -> bool {
        let taken = self.try_hold(bytes);
        if !taken {
            self.refused = true;
        }
        taken
    }

    /// Like [`charge`](Self::charge), but while the child is being
    /// instantiated, wait for room rather than refuse at once.
    async fn charge_or_wait(&mut self, bytes: usize) -> bool {
        let Some(until) = self.instantiating else {
            return self.charge(bytes);
        };
        if self.try_hold(bytes) {
            return true;
        }
        // More than the whole pool or server budget: no release makes room.
        if self.used.saturating_add(bytes) > self.limit || crate::budget::never_fits(bytes as u64) {
            self.refused = true;
            return false;
        }
        {
            let pool = Arc::clone(&self.pool);
            let started = std::time::Instant::now();
            let got = pool
                .wait_until(until, || self.try_hold(bytes).then_some(()))
                .await;
            let result = count::WaitResult::of(got.is_some());
            count::spawn_wait(count::WaitFor::Memory, result, Some(started.elapsed()));
            if got.is_none() {
                self.refused = true;
            }
            got.is_some()
        }
    }

    /// Whether the pool has refused it anything: why it failed, if it did.
    pub(crate) fn refused(&self) -> bool {
        self.refused
    }
}

impl ResourceLimiter for ChildMemory {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        // A refused grow fails `memory.grow`, so the child sees an ordinary
        // allocation failure.
        Ok(self.charge(desired.saturating_sub(current)))
    }

    /// Table elements are host memory too: a pointer each. Children run on
    /// the on-demand child engine, where nothing else bounds a table (the
    /// pooling allocator's `table_elements` doesn't apply), so they're charged
    /// to the same pool, initial size included. A refused grow fails
    /// `table.grow` (returns -1).
    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let elements = desired.saturating_sub(current);
        Ok(self.charge(elements.saturating_mul(std::mem::size_of::<usize>())))
    }
}

#[async_trait::async_trait]
impl wasmtime::ResourceLimiterAsync for ChildMemory {
    async fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(self.charge_or_wait(desired.saturating_sub(current)).await)
    }

    async fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let elements = desired.saturating_sub(current);
        Ok(self
            .charge_or_wait(elements.saturating_mul(std::mem::size_of::<usize>()))
            .await)
    }
}

impl Drop for ChildMemory {
    fn drop(&mut self) {
        self.pool.used.fetch_sub(self.held, Ordering::Relaxed);
        self.pool.in_use.fetch_sub(self.used, Ordering::Relaxed);
        crate::budget::give(self.held as u64);
        self.pool.wake();
        // Only a run that was instantiated: one refused its initial memory
        // would teach its command a start it can't start with.
        if let Some(command) = &self.command
            && self.start > 0
        {
            footprint::record(command, self.start, self.peak);
        }
    }
}

/// A child's place among the execution's [`MAX_LIVE_CHILDREN`], held from
/// spawn until its run ends or is dropped.
struct LiveSlot(Arc<AtomicUsize>, Arc<MemoryPool>);

impl LiveSlot {
    /// Take a slot, or `None` if all are taken; giving it back wakes the
    /// spawns waiting on `pool`.
    fn take(live: &Arc<AtomicUsize>, pool: &Arc<MemoryPool>) -> Option<Self> {
        live.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < MAX_LIVE_CHILDREN).then_some(n + 1)
        })
        .ok()
        .map(|_| Self(Arc::clone(live), Arc::clone(pool)))
    }
}

/// A spawn waiting for room: its place among [`MAX_SPAWN_WAITERS`], and
/// what it's still owed.
struct Waiting {
    pool: Arc<MemoryPool>,
    /// It has no live slot yet.
    live: bool,
    /// What it reserves of the pool once admitted (see [`footprint`]).
    reservation: usize,
    /// Its instance metadata, used out of that reservation.
    metadata: usize,
}

impl Waiting {
    /// A place among the pool's waiting spawns, or `None` if they're full.
    fn join(
        pool: &Arc<MemoryPool>,
        live: bool,
        reservation: usize,
        metadata: usize,
    ) -> Option<Self> {
        pool.waiting
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < MAX_SPAWN_WAITERS).then_some(n + 1)
            })
            .ok()?;
        Some(Self {
            pool: Arc::clone(pool),
            live,
            reservation,
            metadata,
        })
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.pool.waiting.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for LiveSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
        self.1.wake();
    }
}

#[cfg(any(feature = "unstable-vfs", feature = "shell"))]
impl eryx_vfs::HybridVfsView for ChildState {
    type Storage = eryx_vfs::ArcStorage;

    fn hybrid_vfs(&mut self) -> eryx_vfs::HybridVfsState<'_, Self::Storage> {
        // A child without the parent's VFS sees an empty one.
        let vfs = self.vfs.get_or_insert_with(crate::wasm::empty_vfs);
        eryx_vfs::HybridVfsState::new(vfs, &mut self.table)
    }
}

impl WasiView for ChildState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

/// A child's resource table, holding at most [`MAX_CHILD_HANDLES`].
pub(crate) fn child_table() -> ResourceTable {
    let mut table = ResourceTable::new();
    table.set_max_capacity(MAX_CHILD_HANDLES);
    table
}

/// A spawned child, until `wait` runs it.
pub struct ChildProcess {
    /// What `wait` runs, until it does.
    run: Option<ChildRun>,
}

/// What `wait` runs a child with, taken out of its handle.
struct ChildRun {
    /// When it was spawned, for `eryx_command_duration_seconds`.
    spawned: std::time::Instant,
    pre: Pre,
    argv: Vec<String>,
    env: Vec<(String, String)>,
    /// The child's ends of its stdio pipes.
    stdin: pipe::Reader,
    stdout: pipe::Writer,
    stderr: pipe::Writer,
    /// Fuel the child may burn.
    fuel: u64,
    /// Fuel it has burned so far, as of its last epoch tick, or its end
    /// once its store is dropped (see [`Metered`]).
    fuel_used: Arc<AtomicU64>,
    /// Its share of the execution's pool of child memory, holding its
    /// instances' metadata from spawn.
    memory: ChildMemory,
    /// Its live slot, given back when the run ends or is dropped (a piped
    /// command's handle holds it instead, until it's dropped; see
    /// [`piped`]).
    _live: Option<LiveSlot>,
    /// What it still waits for before it starts, if it was spawned over the
    /// live-child limit or the memory pool.
    waiting: Option<Waiting>,
    /// Whether it may wait for room at all, its initial memory included
    /// (see [`Spawner::prepare`]).
    may_wait: bool,
    /// Its argv and env, charged to the execution's budget for as long as
    /// the run (which holds copies of them) lasts.
    _args: Held,
    /// Its proxy, if children have network.
    network: Option<ChildLink>,
    /// Without one, the line it gets when it tries the network (see
    /// [`OfflineNotice`]).
    offline: Option<String>,
    /// Where the process that spawned it is told if it fails for want of
    /// memory (see [`Notices`]).
    notices: Notices,
    /// How it runs commands of its own, if its command may.
    spawner: Option<Spawner>,
    /// When its execution times out (see [`Spawner`]).
    #[cfg(all(
        any(feature = "embedded", feature = "preinit"),
        any(feature = "unstable-vfs", feature = "shell")
    ))]
    deadline: Option<std::time::Instant>,
    #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
    vfs: Option<eryx_vfs::HybridVfsCtx<eryx_vfs::ArcStorage>>,
}

/// Meter a child's `store`: it may burn `fuel`, and publishes what it has
/// burned to `fuel_used` on every epoch tick, for `wait` to charge the
/// parent, and once more when the store is dropped (see [`Metered`]).
fn meter_child<T: 'static>(
    mut store: Store<T>,
    fuel: u64,
    fuel_used: Arc<AtomicU64>,
) -> Result<Metered<T>, String> {
    // Without this, a loop with no calls keeps its fuel count in a
    // register, and the epoch callback below reads a stale count.
    crate::wasm::sync_fuel_periodically(&mut store).map_err(|e| e.to_string())?;
    // Yield on every epoch tick, publishing the fuel burned so far. The
    // parent's timeout and cancellation race its whole execution, so
    // yielding also lets them drop a CPU-bound child as they would a guest
    // blocked in `time.sleep`.
    store.set_epoch_deadline(1);
    let published = Arc::clone(&fuel_used);
    store.epoch_deadline_callback(move |store| {
        let left = store.as_context().get_fuel().unwrap_or(0);
        published.store(fuel.saturating_sub(left), Ordering::Relaxed);
        Ok(UpdateDeadline::Yield(1))
    });
    store.set_fuel(fuel).map_err(|e| e.to_string())?;
    Ok(Metered {
        store,
        fuel,
        fuel_used,
    })
}

/// A child's store, which publishes the fuel it has burned when it's
/// dropped: a child killed between epoch ticks, or whose `wait` is
/// cancelled, would otherwise leave what it burned since its last tick
/// uncharged.
struct Metered<T: 'static> {
    store: Store<T>,
    fuel: u64,
    fuel_used: Arc<AtomicU64>,
}

impl<T> std::ops::Deref for Metered<T> {
    type Target = Store<T>;

    fn deref(&self) -> &Store<T> {
        &self.store
    }
}

impl<T> std::ops::DerefMut for Metered<T> {
    fn deref_mut(&mut self) -> &mut Store<T> {
        &mut self.store
    }
}

impl<T> Drop for Metered<T> {
    fn drop(&mut self) {
        // Fuel is always enabled on both engines; without it, keep the last
        // count rather than charge the whole grant.
        if let Ok(left) = self.store.get_fuel() {
            self.fuel_used
                .store(self.fuel.saturating_sub(left), Ordering::Relaxed);
        }
    }
}

/// What a run that waited too long for room fails with, so `wait` refuses
/// it as a spawn over the limit would have been.
const WAITED_FOR_ROOM: &str = "waited too long for room to start";

impl ChildRun {
    /// Wait until `until` for what `waiting` says the run lacks: a live slot,
    /// then room in the memory pool for its instance metadata. False, having
    /// told its spawner why, if it got either too late.
    async fn wait_for_room(&mut self, waiting: Waiting, until: tokio::time::Instant) -> bool {
        let budget = self._args.budget.clone();
        let pool = Arc::clone(&budget.memory);
        if waiting.live {
            let started = std::time::Instant::now();
            let slot = pool
                .wait_until(until, || LiveSlot::take(&budget.live, &pool))
                .await;
            let result = count::WaitResult::of(slot.is_some());
            count::spawn_wait(count::WaitFor::Live, result, Some(started.elapsed()));
            match slot {
                Some(slot) => self._live = Some(slot),
                None => {
                    budget.refuse_live(&self.notices);
                    return false;
                }
            }
        }
        let (reservation, metadata) = (waiting.reservation, waiting.metadata);
        if !self.memory.try_admit(reservation, metadata) {
            let started = std::time::Instant::now();
            let memory = &mut self.memory;
            let got = pool
                .wait_until(until, || {
                    memory.try_admit(reservation, metadata).then_some(())
                })
                .await
                .is_some();
            let result = count::WaitResult::of(got);
            count::spawn_wait(count::WaitFor::Memory, result, Some(started.elapsed()));
            if !got {
                budget.refuse_memory(&self.notices, &self.argv[0], reservation);
                return false;
            }
        }
        true
    }

    /// Run the child to completion, returning its exit code and the fuel it
    /// burned, and count how it ended (`killed` if it's dropped first).
    async fn run(self) -> (Result<i32, String>, u64) {
        let tally = self._args.budget.outcomes.clone();
        let mut counted = count::Run::new(&self.argv[0], self.spawned, tally);
        let (code, fuel_used, outcome) = self.run_uncounted().await;
        counted.outcome = outcome;
        (code, fuel_used)
    }

    /// Run the child to completion, returning its exit code, the fuel it
    /// burned and how it ended.
    async fn run_uncounted(mut self) -> (Result<i32, String>, u64, count::Outcome) {
        let until = tokio::time::Instant::now() + self._args.budget.spawn_wait;
        if let Some(waiting) = self.waiting.take()
            && !self.wait_for_room(waiting, until).await
        {
            return (
                Err(WAITED_FOR_ROOM.to_owned()),
                0,
                count::Outcome::SpawnDenied,
            );
        }
        #[cfg(all(
            any(feature = "embedded", feature = "preinit"),
            any(feature = "unstable-vfs", feature = "shell")
        ))]
        if let Pre::Guest(executor) = &self.pre {
            let executor = Arc::clone(executor);
            return self.run_guest(&executor).await;
        }
        // With a proxy, its env vars replace any of the same names the script
        // passed (libc takes a name's first value).
        let env: Vec<(String, String)> = match &self.network {
            Some(link) => self
                .env
                .iter()
                .filter(|(k, _)| !PROXY_ENV.contains(&k.as_str()) && !CA_ENV.contains(&k.as_str()))
                .cloned()
                .chain(link.env())
                .collect(),
            None => self.env.clone(),
        };
        let mut wasi = WasiCtxBuilder::new();
        wasi.args(&self.argv)
            .envs(&env)
            .stdin(self.stdin)
            .stdout(self.stdout)
            .stderr(self.stderr.clone())
            // The proxy resolves names; children reach it by address.
            .allow_ip_name_lookup(false)
            .allow_udp(false);
        // Report the shell's directory through `wasi:cli/environment`'s
        // initial-cwd too. wasi-libc ignores it (WebAssembly/wasi-libc#915);
        // other guest runtimes may not.
        if let Some((_, pwd)) = env.iter().find(|(k, _)| k == "PWD") {
            wasi.initial_cwd(pwd);
        }
        #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
        let mut vfs = self.vfs;
        // Without a proxy TCP stays off (wasmtime-wasi's default) and every
        // address is refused, so the child is offline. With one, it may only
        // connect to the proxy.
        if let Some(link) = &self.network {
            let proxy = link.proxy;
            wasi.allow_tcp(true).socket_addr_check(move |addr, use_| {
                use wasmtime_wasi::sockets::SocketAddrUse;
                let ok = match use_ {
                    SocketAddrUse::TcpConnect => addr == proxy,
                    // A connect checks the implicit bind to an ephemeral
                    // port first; nothing else may bind.
                    SocketAddrUse::TcpBind => addr.ip().is_unspecified() && addr.port() == 0,
                    _ => false,
                };
                Box::pin(async move { ok })
            });
            // The CA certificate only, read-only, at CA_DIR.
            #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
            let mounted = match vfs.as_mut() {
                Some(vfs) => {
                    vfs.unmount(CA_DIR);
                    vfs.add_real_preopen_path(
                        CA_DIR,
                        &link.ca_dir,
                        eryx_vfs::DirPerms::READ,
                        eryx_vfs::FilePerms::READ,
                    )
                }
                None => wasi
                    .preopened_dir(&link.ca_dir, CA_DIR, wasmtime_wasi::FsPerms::ReadOnly)
                    .map(|_| ())
                    .map_err(std::io::Error::other),
            };
            #[cfg(not(any(feature = "unstable-vfs", feature = "shell")))]
            let mounted = wasi
                .preopened_dir(&link.ca_dir, CA_DIR, wasmtime_wasi::FsPerms::ReadOnly)
                .map(|_| ())
                .map_err(std::io::Error::other);
            if let Err(e) = mounted {
                return (
                    Err(format!("mounting the proxy CA: {e}")),
                    0,
                    count::Outcome::SpawnFailed,
                );
            }
        }
        let wasi = wasi.build();
        let mut store = Store::new(
            self.pre.engine(),
            ChildState {
                wasi,
                table: child_table(),
                limits: self.memory,
                sockets: ChildSockets::new(
                    self.network
                        .as_ref()
                        .map(|link| Arc::clone(&link.sockets))
                        .unwrap_or_default(),
                    self.offline.map(|line| OfflineNotice {
                        line,
                        stderr: self.stderr.clone(),
                    }),
                ),
                fuel: self.fuel,
                fuel_used: Arc::clone(&self.fuel_used),
                spawner: self.spawner,
                stderr: Some(self.stderr),
                piped: piped::Runs::default(),
                #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
                vfs,
            },
        );
        // Its initial memories and tables may wait for room as it's
        // instantiated (cleared by `Pre::run` once it is).
        if self.may_wait {
            store.data_mut().limits.instantiating(Some(until));
        }
        store.limiter_async(|s| &mut s.limits);
        store.set_max_fibers(MAX_CHILD_FIBERS);
        let mut store = match meter_child(store, self.fuel, self.fuel_used) {
            Ok(store) => store,
            Err(e) => return (Err(e), 0, count::Outcome::SpawnFailed),
        };

        let ran = self.pre.run(&mut store).await;
        let refused = store.data().limits.refused();
        // How it ended, once, for its count and for what the shell is told.
        let (code, outcome, trapped) = match ran {
            Err(e) => (
                Err(format!("instantiate: {e}")),
                count::Outcome::instantiate_failed(&e, refused),
                trap_notice(&self.argv[0], &e),
            ),
            Ok(Err(e)) => (
                Err(format!("{}: {e}", self.argv[0])),
                count::Outcome::trapped(&e, refused),
                trap_notice(&self.argv[0], &e),
            ),
            Ok(Ok(code)) => (Ok(code), count::Outcome::exited(code), None),
        };
        // Failed to instantiate (its initial memory refused) or trapped
        // after a refused grow.
        if code.is_err() && refused {
            self.notices
                .write(&self._args.budget.pool_full(&self.argv[0]));
        } else if let Some(notice) = trapped {
            self.notices.write(&notice);
        }
        let fuel_used = self.fuel.saturating_sub(store.get_fuel().unwrap_or(0));
        // Dropping the store closes the child's ends of its pipes, which ends
        // its output streams.
        drop(store);
        (code, fuel_used, outcome)
    }
}

#[cfg(all(
    any(feature = "embedded", feature = "preinit"),
    any(feature = "unstable-vfs", feature = "shell")
))]
impl ChildRun {
    /// Run a guest command (see [`Command::guest`]): a fresh instance of
    /// `executor`'s runtime on the child's pipes and filesystem, plus the
    /// runtime's own read-only mounts, charging its memory to the
    /// children's pool.
    async fn run_guest(
        self,
        executor: &crate::Executor,
    ) -> (Result<i32, String>, u64, count::Outcome) {
        let mut wasi = WasiCtxBuilder::new();
        wasi.stdin(self.stdin)
            .stdout(self.stdout)
            .stderr(self.stderr)
            .allow_ip_name_lookup(false)
            .allow_udp(false);
        // A shell needs an argv[0] (see `add_shell_env`).
        if executor.language() == crate::Language::Shell {
            wasi.args(&self.argv);
        }
        let vfs = match crate::session::executor::command_vfs_context(executor, self.vfs) {
            Ok(vfs) => vfs,
            Err(e) => {
                return (
                    Err(format!("mounting the runtime's files: {e}")),
                    0,
                    count::Outcome::SpawnFailed,
                );
            }
        };
        let memory = crate::wasm::MemoryTracker::for_child(self.memory);
        let mut state = ExecutorState::for_command(wasi.build(), vfs, memory, self.spawner);
        // Its execution's, so `time-left` tells it the time it really has.
        state.deadline = self.deadline;
        state.published_fuel = Some((self.fuel, Arc::clone(&self.fuel_used)));
        let mut store = Store::new(executor.engine(), state);
        store.limiter(|s| &mut s.memory_tracker);
        store.set_max_fibers(MAX_CHILD_FIBERS);
        let mut store = match meter_child(store, self.fuel, self.fuel_used) {
            Ok(store) => store,
            Err(e) => return (Err(e), 0, count::Outcome::SpawnFailed),
        };
        // `prepare` put the shell's directory in PWD.
        let cwd = self
            .env
            .iter()
            .find(|(k, _)| k == "PWD")
            .map_or_else(|| "/".to_owned(), |(_, pwd)| pwd.clone());
        let name = self.argv[0].clone();
        let ran = executor
            .run_command(&mut store, self.argv, self.env, cwd)
            .await;
        let refused = store.data().memory_tracker.child_refused();
        let outcome = match &ran {
            Ok(code) => count::Outcome::exited(*code),
            Err(e) => count::Outcome::trapped(e, refused),
        };
        let code = ran.map_err(|e| format!("{name}: {e}"));
        if code.is_err() && refused {
            self.notices.write(&self._args.budget.pool_full(&name));
        }
        tracing::debug!(
            command = %name,
            peak_memory_bytes = store.data().memory_tracker.peak_memory_bytes(),
            "guest command finished"
        );
        let fuel_used = self.fuel.saturating_sub(store.get_fuel().unwrap_or(0));
        // Dropping the store closes the child's ends of its pipes.
        drop(store);
        (code, fuel_used, outcome)
    }
}

/// What the shell's stderr is told when a child command stops other than by
/// exiting, while starting or running: the trap, that it ran out of fuel,
/// or only that it failed, since other errors can name host details. None
/// for an interrupt: the execution's own error (a timeout, say) reports it.
/// The full error, with its wasm backtrace, goes to the log alone (`child
/// command failed`).
fn trap_notice(cmd: &str, e: &wasmtime::Error) -> Option<String> {
    match e.downcast_ref::<wasmtime::Trap>() {
        Some(wasmtime::Trap::Interrupt) => None,
        Some(wasmtime::Trap::OutOfFuel) => Some(format!("eryx: {cmd}: ran out of fuel\n")),
        Some(trap) => Some(format!("eryx: {cmd}: trapped: {trap}\n")),
        None => Some(format!("eryx: {cmd}: failed (the host's log has why)\n")),
    }
}

/// Feeds a guest's `stream<u8>` into a child's stdin pipe.
struct PipeConsumer(pipe::Writer);

impl<D> StreamConsumer<D> for PipeConsumer {
    type Item = u8;

    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<'_, D>,
        src: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let mut src = src.as_direct(store);
        let buf = src.remaining()?;
        // A zero-length write waits for the child to want input: the shell
        // feeds a child its stdin only then, so a child that never reads it
        // leaves it for the next command.
        if buf.is_empty() {
            return match self.0.poll_wanted(cx) {
                Poll::Ready(true) => Poll::Ready(Ok(StreamResult::Completed)),
                Poll::Ready(false) => Poll::Ready(Ok(StreamResult::Dropped)),
                Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
                Poll::Pending => Poll::Pending,
            };
        }
        match self.0.poll_write(cx, buf) {
            Poll::Ready(Some(n)) => {
                src.mark_read(n);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            // The child exited or closed its stdin.
            Poll::Ready(_) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Feeds a child's stdout or stderr pipe into a `stream<u8>` for the guest.
struct PipeProducer(pipe::Reader);

impl<D> StreamProducer<D> for PipeProducer {
    type Item = u8;
    type Buffer = VecBuffer<u8>;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        dst: Destination<'a, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        // A zero-length read asks whether output is ready, which a pipe can't
        // tell without reading; say yes.
        if dst.remaining(store.as_context_mut())? == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        let mut dst = dst.as_direct(store, PIPE_CAPACITY);
        match self.0.poll_read(cx, dst.remaining()?) {
            // End of file: the child exited, or closed the stream.
            Poll::Ready(0) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Ready(n) => {
                dst.mark_written(n);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl ExecutorState {
    /// Take the fuel dropped runs owe (see [`Owed`]), to charge this guest
    /// if it's the execution's: a guest run as a command leaves it to the
    /// execution's own guest, whose `wait` is charging it as it runs.
    fn take_owed_fuel(&self) -> u64 {
        if self.nested.is_some() {
            return 0;
        }
        self.child_budget.take_owed_fuel()
    }

    /// How the guest spawns children: the shell's are depth 1.
    fn spawner(&self) -> Spawner {
        if let Some(nested) = &self.nested {
            return nested.clone();
        }
        Spawner {
            commands: self.commands.clone(),
            budget: self.child_budget.clone(),
            net: self.child_net.as_ref().map(Arc::downgrade),
            within: Some(NetScope::execution()),
            depth: 1,
            traces: None,
            parent: None,
            notices: self
                .child_budget
                .stderr
                .clone()
                .map_or(Notices::None, Notices::Guest),
            #[cfg(all(
                any(feature = "embedded", feature = "preinit"),
                any(feature = "unstable-vfs", feature = "shell")
            ))]
            deadline: self.deadline,
        }
    }

    /// Start waiting on `child`: what to run it with, given `fuel` left in
    /// the parent.
    ///
    /// The child may burn all of it: it's charged to the parent each time it
    /// yields, once per epoch tick, so children together overshoot the
    /// parent's fuel by at most one tick of work each, for up to
    /// [`MAX_LIVE_CHILDREN`] of them, and one that runs out of its own has
    /// emptied the parent too. A child stopped between ticks is charged the
    /// rest when it's dropped (see [`Owed`]). An unlimited parent leaves its
    /// children bounded only by its timeout.
    fn take_child_run(
        &mut self,
        child: &Resource<ChildProcess>,
        fuel: u64,
    ) -> Result<ChildRun, ProcessError> {
        if self.suspended.is_some() {
            return Err(ProcessError::SpawnFailed);
        }
        let child = self
            .table
            .get_mut(child)
            .map_err(|_| ProcessError::IoError)?;
        let mut run = child.run.take().ok_or(ProcessError::IoError)?;
        run.fuel = fuel;
        Ok(run)
    }
}

impl Host for ExecutorState {
    async fn list_commands(&mut self) -> Vec<String> {
        self.commands.names()
    }
}

impl bindings::eryx::process::execution::Host for ExecutorState {
    async fn time_left(&mut self) -> Option<u64> {
        let left = self
            .deadline?
            .saturating_duration_since(std::time::Instant::now());
        Some(u64::try_from(left.as_nanos()).unwrap_or(u64::MAX))
    }

    async fn kill_children(&mut self) {
        std::mem::take(&mut self.kill_children).cancel();
    }
}

impl HostChild for ExecutorState {
    async fn drop(&mut self, child: Resource<ChildProcess>) -> wasmtime::Result<()> {
        // A run not yet waited on gives back its budget as it's dropped.
        self.table.delete(child)?;
        Ok(())
    }
}

impl<T: Send> HostChildWithStore<T> for HasSelf<ExecutorState> {
    fn spawn(
        mut host: Access<'_, T, Self>,
        cmd: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cwd: String,
        stdin: StreamReader<u8>,
    ) -> Result<Spawned, ProcessError> {
        if host.get().suspended.is_some() {
            return Err(ProcessError::SpawnFailed);
        }
        // Charge what dropped runs owe here too: a script that keeps
        // spawning and killing children may never finish a `wait`.
        let owed = host.get().take_owed_fuel();
        if owed > 0 {
            let mut store = host.as_context_mut();
            let left = store.get_fuel().unwrap_or(0).saturating_sub(owed);
            // Fuel is always enabled on both engines.
            let _ = store.set_fuel(left);
            // The guest traps (`FuelExhausted`) as soon as it resumes.
            if left == 0 {
                return Err(ProcessError::SpawnFailed);
            }
        }
        let state = host.get();
        let Prepared {
            run,
            stdin: stdin_tx,
            stdout: stdout_rx,
            stderr: stderr_rx,
        } = state.spawner().prepare(
            true,
            cmd,
            args,
            env,
            cwd,
            #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
            state
                .hybrid_vfs_ctx
                .as_ref()
                .map(eryx_vfs::HybridVfsCtx::fork),
        )?;
        let child = ChildProcess { run: Some(run) };
        let spawned = (|| -> wasmtime::Result<Spawned> {
            stdin.pipe(&mut host, PipeConsumer(stdin_tx))?;
            let stdout = StreamReader::new(&mut host, PipeProducer(stdout_rx))?;
            let stderr = StreamReader::new(&mut host, PipeProducer(stderr_rx))?;
            let child = host.get().table.push(child)?;
            Ok(Spawned {
                child,
                stdout,
                stderr,
            })
        })();
        spawned.map_err(|e| {
            tracing::warn!(error = %e, "connecting a child's stdio failed");
            ProcessError::SpawnFailed
        })
    }

    /// Run the child, charging the parent the fuel it burns as it runs.
    ///
    /// If the parent runs out, the child is killed and the parent's fuel left
    /// at 0, so the guest traps (`FuelExhausted`) as soon as it resumes,
    /// before it can see this call's result.
    async fn wait(
        accessor: &Accessor<T, Self>,
        child: Resource<ChildProcess>,
    ) -> Result<i32, ProcessError> {
        let mut run = accessor.with(|mut access| {
            let fuel = access.as_context_mut().get_fuel().unwrap_or(0);
            access.get().take_child_run(&child, fuel)
        })?;
        // The child is charged on its epoch ticks, so they must run even in
        // an execution with no timeout or cancellation. Without them it
        // would be charged only when it exits, and children running at once
        // could each burn all the fuel the parent has left.
        if let Err(e) = crate::wasm::ensure_epoch_ticker(run.pre.engine()) {
            tracing::warn!(error = %e, "no epoch ticker to charge the child by; not running it");
            return Err(ProcessError::SpawnFailed);
        }
        // A guest run as a command (a nested shell) has no trace of its own:
        // its children's events join its spawner's queue, for the `wait`
        // of the shell's child it descends from to report.
        let spawner = accessor.with(|mut access| {
            let nested = access.get().nested.as_ref();
            nested.filter(|s| s.traces.is_some()).cloned()
        });
        let (trace, queued, nested) = match spawner {
            Some(spawner) => (None, NestedTrace::start(&spawner, &mut run), None),
            None => (
                accessor.with(|mut access| access.get().trace_process_start(&run.argv, None)),
                None,
                // Its descendants' process events, reported as they come.
                run.spawner.as_ref().and_then(|s| s.traces.clone()),
            ),
        };
        let mut reported: HashMap<u64, crate::wasm::ProcessTrace> = HashMap::new();
        // The shell's child, the parent of the queue's top-level children.
        let root_pid = trace.as_ref().map(|trace| trace.pid);
        let mut report_nested = || {
            let Some(nested) = &nested else { return };
            let events = std::mem::take(
                &mut nested
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .events,
            );
            if events.is_empty() {
                return;
            }
            accessor.with(|mut access| {
                let state = access.get();
                for event in events {
                    match event {
                        NestedEvent::Start {
                            id,
                            parent,
                            argv,
                            at,
                        } => {
                            let ppid = match parent {
                                None => root_pid,
                                Some(parent) => reported.get(&parent).map(|trace| trace.pid),
                            };
                            // A child whose parent's start wasn't sent (the
                            // trace budget ran out) isn't reported either, so
                            // it can't pass for the shell's own child.
                            let Some(ppid) = ppid else { continue };
                            if let Some(trace) = state.trace_process_start_at(&argv, Some(ppid), at)
                            {
                                reported.insert(id, trace);
                            }
                        }
                        NestedEvent::End { id, outcome, at } => {
                            if let Some(trace) = reported.remove(&id) {
                                let outcome = outcome.as_ref().copied().map_err(String::as_str);
                                trace.end_at(state, outcome, at);
                            }
                        }
                    }
                }
            });
        };
        let fuel_used = Arc::clone(&run.fuel_used);
        // `kill-children` ends the run without polling it again.
        let killed = accessor.with(|mut access| access.get().kill_children.clone());
        let mut killed = std::pin::pin!(killed.cancelled_owned());
        // Before `running`, so a `wait` the guest cancels drops the child
        // first and then owes what it burned since its last charge.
        let mut owed = Owed {
            budget: run._args.budget.clone(),
            fuel_used: Arc::clone(&fuel_used),
            charged: 0,
        };
        // Move what the child has burned since the last charge to the parent,
        // with what dropped runs owe; false once the parent has none left.
        let mut charge = |used: u64| {
            let delta = used.saturating_sub(owed.charged);
            owed.charged = owed.charged.max(used);
            accessor.with(|mut access| {
                let delta = delta.saturating_add(access.get().take_owed_fuel());
                let mut store = access.as_context_mut();
                let left = store.get_fuel().unwrap_or(0).saturating_sub(delta);
                // Fuel is always enabled on both engines.
                let _ = store.set_fuel(left);
                // A guest run as a command publishes its total for its own
                // spawner now: its epoch callback doesn't run while it waits,
                // so its children's burn would otherwise reach the execution
                // only once it runs again.
                if let Some((fuel, used)) = &access.get().published_fuel {
                    used.store(fuel.saturating_sub(left), Ordering::Relaxed);
                }
                left > 0
            })
        };
        // Boxed, so it can be dropped (killing its descendants) before the
        // last report.
        let mut running = Box::pin(run.run());
        let finished = std::future::poll_fn(|cx| {
            if killed.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Some((Ok(KILLED), fuel_used.load(Ordering::Relaxed))));
            }
            let polled = running.as_mut().poll(cx);
            report_nested();
            match polled {
                Poll::Ready(done) => Poll::Ready(Some(done)),
                // The child yielded (an epoch tick) or is waiting on a pipe.
                Poll::Pending if charge(fuel_used.load(Ordering::Relaxed)) => Poll::Pending,
                Poll::Pending => Poll::Ready(None),
            }
        })
        .await;
        // A child killed midway left its descendants' ends queued.
        drop(running);
        report_nested();
        const OUT_OF_FUEL: &str = "the parent ran out of fuel";
        // A killed child's count was read before it was dropped, and its
        // store published its last one as it was.
        let outcome = match finished {
            Some((code, used)) if charge(used.max(fuel_used.load(Ordering::Relaxed))) => code,
            _ => {
                tracing::warn!("parent ran out of fuel; killed its child");
                Err(OUT_OF_FUEL.to_owned())
            }
        };
        if let Err(e) = &outcome
            && e != OUT_OF_FUEL
            && e != WAITED_FOR_ROOM
        {
            tracing::warn!(error = %e, "child command failed");
        }
        if let Some(trace) = trace {
            accessor.with(|mut access| {
                trace.end(
                    access.get(),
                    outcome.as_ref().copied().map_err(String::as_str),
                )
            });
        }
        if let Some(queued) = queued {
            queued.end(outcome.clone());
        }
        outcome.map_err(|e| match e.as_str() {
            WAITED_FOR_ROOM => ProcessError::LimitExceeded,
            _ => ProcessError::SpawnFailed,
        })
    }
}

/// Owes a run's uncharged fuel to its execution if the run is dropped
/// before its final charge: a `wait` the guest cancels (`kill` of a job),
/// or a caller killed midway. Declared before the run's future, so the run
/// (and its [`Metered`] store, which publishes its final count) is dropped
/// first.
struct Owed {
    budget: ChildBudget,
    fuel_used: Arc<AtomicU64>,
    /// How much of `fuel_used` has been charged to the caller.
    charged: u64,
}

impl Drop for Owed {
    fn drop(&mut self) {
        let owed = self
            .fuel_used
            .load(Ordering::Relaxed)
            .saturating_sub(self.charged);
        self.budget.owe_fuel(owed);
    }
}

/// Charge the execution's guest what dropped runs still owe (see
/// [`Owed`]), once its call has returned: a child killed after the guest's
/// last spawn or `wait` would otherwise go uncharged, and a session's next
/// execution would pay for it.
pub(crate) fn settle_owed_fuel(store: &mut Store<ExecutorState>) {
    let owed = store.data().take_owed_fuel();
    if owed > 0 {
        let left = store.get_fuel().unwrap_or(0).saturating_sub(owed);
        // Fuel is always enabled on both engines.
        let _ = store.set_fuel(left);
    }
}

/// A child's exit code when `kill-children` stops it: `SIGKILL`'s.
const KILLED: i32 = 128 + 9;

/// Link `eryx:process/run` for children (see [`run_nested`]).
fn add_run_to_linker(linker: &mut Linker<ChildState>) -> wasmtime::Result<()> {
    type Params = (String, Vec<String>, Vec<(String, String)>, String, Vec<u8>);
    linker.instance("eryx:process/run@0.1.0")?.func_wrap_async(
        "run",
        |store, (cmd, args, env, cwd, stdin): Params| {
            Box::new(async move {
                let ran = run_nested(store, cmd, args, env, cwd, stdin).await;
                Ok((ran.map_err(|e| match e {
                    ProcessError::CommandNotFound => RunError::CommandNotFound,
                    ProcessError::LimitExceeded => RunError::LimitExceeded,
                    ProcessError::SpawnFailed | ProcessError::IoError => RunError::SpawnFailed,
                }),))
            })
        },
    )
}

/// What a nested run holds of its execution's [`ChildBudget`], given back
/// when it's dropped: when `run` returns, or when its caller is killed
/// midway.
struct Held {
    budget: ChildBudget,
    bytes: u64,
}

impl Held {
    fn charge(&mut self, bytes: u64) -> Result<(), ProcessError> {
        self.budget.charge(bytes)?;
        self.bytes += bytes;
        Ok(())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

/// One of a nested run's output streams, read into memory as it's written.
struct Capture {
    reader: Option<pipe::Reader>,
    data: Vec<u8>,
}

impl Capture {
    /// Read what's there into `data`, charging it to `held`: `Ready(Ok)` at
    /// end of file, an error past `MAX_RUN_OUTPUT` or the budget.
    fn poll(&mut self, cx: &Context<'_>, held: &mut Held) -> Poll<Result<(), ProcessError>> {
        let Some(reader) = &self.reader else {
            return Poll::Ready(Ok(()));
        };
        let mut buf = [0; 16 * 1024];
        loop {
            match reader.poll_read(cx, &mut buf) {
                Poll::Ready(0) => {
                    self.reader = None;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(n) => {
                    if self.data.len() + n > MAX_RUN_OUTPUT {
                        tracing::warn!("nested command's output over the limit");
                        return Poll::Ready(Err(ProcessError::LimitExceeded));
                    }
                    held.charge(n as u64)?;
                    self.data.extend_from_slice(&buf[..n]);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Move the fuel a nested child has burned since the last charge (`used`
/// in all, `charged` of it already moved) to its caller, and publish the
/// caller's total, for its own parent to charge. False once the caller has
/// none left.
fn charge_caller(
    store: &mut StoreContextMut<'_, ChildState>,
    charged: &mut u64,
    used: u64,
) -> bool {
    let delta = used.saturating_sub(*charged);
    *charged = (*charged).max(used);
    let left = store.get_fuel().unwrap_or(0).saturating_sub(delta);
    // Fuel is always enabled on both engines.
    let _ = store.set_fuel(left);
    let state = store.data();
    state
        .fuel_used
        .store(state.fuel.saturating_sub(left), Ordering::Relaxed);
    left > 0
}

/// `eryx:process/run`: run `cmd` to completion for the child whose store
/// this is, as `wait` does for the guest's children.
///
/// The nested child gets the caller's fuel left, and
/// what it burns is charged to the caller as it runs, so it rolls up to the
/// execution. Its argv, env, stdin and captured output are held against
/// the execution's [`ChildBudget`] until this returns (or is dropped).
async fn run_nested(
    mut store: StoreContextMut<'_, ChildState>,
    cmd: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    cwd: String,
    input: Vec<u8>,
) -> Result<Output, ProcessError> {
    let state = store.data_mut();
    let Some(spawner) = state.spawner.clone() else {
        tracing::warn!(
            cmd,
            "a child whose command may not spawn tried to run a command"
        );
        return Err(ProcessError::SpawnFailed);
    };
    let Prepared {
        mut run,
        stdin,
        stdout,
        stderr,
    } = spawner.prepare(
        true,
        cmd,
        args,
        env,
        cwd,
        #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
        state.vfs.as_ref().map(eryx_vfs::HybridVfsCtx::fork),
    )?;
    // Its input and output; the run holds its argv and env.
    let mut held = Held {
        budget: spawner.budget.clone(),
        bytes: 0,
    };
    held.charge(input.len() as u64)?;
    // Only once it can't be refused, so a refused child reports nothing.
    let trace = NestedTrace::start(&spawner, &mut run);
    run.fuel = store.get_fuel().unwrap_or(0);
    let fuel_used = Arc::clone(&run.fuel_used);
    // Before `running`, so a caller killed midway drops the child first and
    // then owes what it burned since its last charge.
    let mut owed = Owed {
        budget: held.budget.clone(),
        fuel_used: Arc::clone(&fuel_used),
        charged: 0,
    };
    // Boxed, so it can be dropped (publishing its final count) before the
    // last charge.
    let mut running = Box::pin(run.run());
    let mut done = None;
    let mut stdin = Some(stdin);
    let mut fed = 0;
    let mut out = Capture {
        reader: Some(stdout),
        data: Vec::new(),
    };
    let mut err = Capture {
        reader: Some(stderr),
        data: Vec::new(),
    };
    // Move what the child has burned since the last charge to the caller
    // (and publish the caller's total, for its own parent to charge);
    // false once the caller has none left.
    let mut charge = |store: &mut StoreContextMut<'_, ChildState>, used: u64| {
        charge_caller(store, &mut owed.charged, used)
    };
    let result = std::future::poll_fn(|cx| {
        while let Some(writer) = &stdin {
            if fed == input.len() {
                // Closing its stdin ends the child's input.
                stdin = None;
                break;
            }
            match writer.poll_write(cx, &input[fed..]) {
                Poll::Ready(Some(n)) => fed += n,
                // It exited, or closed its stdin.
                Poll::Ready(None) => stdin = None,
                Poll::Pending => break,
            }
        }
        if let Poll::Ready(Err(e)) = out.poll(cx, &mut held) {
            return Poll::Ready(Err(e));
        }
        if let Poll::Ready(Err(e)) = err.poll(cx, &mut held) {
            return Poll::Ready(Err(e));
        }
        if done.is_none()
            && let Poll::Ready(finished) = running.as_mut().poll(cx)
        {
            done = Some(finished);
        }
        match &done {
            Some(_) if out.reader.is_none() && err.reader.is_none() => Poll::Ready(Ok(done.take())),
            // Output is still draining; the child's exit closed its pipes.
            Some(_) => Poll::Pending,
            None if charge(&mut store, fuel_used.load(Ordering::Relaxed)) => Poll::Pending,
            None => Poll::Ready(Ok(None)),
        }
    })
    .await;
    drop(held);
    // Stopped if it's still running (its output was over the limit), so its
    // store publishes its final count.
    drop(running);
    // Charge what it burned however it ended, before any error returns.
    let used = match &result {
        Ok(Some((_, used))) => *used,
        _ => fuel_used.load(Ordering::Relaxed),
    };
    let fuel_left = charge(&mut store, used);
    if let Some(trace) = trace {
        trace.end(match &result {
            Ok(Some((code, _))) => code.clone(),
            Ok(None) => Err("its caller ran out of fuel".to_owned()),
            Err(e) => Err(format!("{e:?}")),
        });
    }
    let Some((code, _)) = result? else {
        tracing::warn!("caller ran out of fuel; killed its nested child");
        return Err(ProcessError::SpawnFailed);
    };
    if !fuel_left {
        return Err(ProcessError::SpawnFailed);
    }
    let status = code.map_err(|e| {
        tracing::warn!(error = %e, "nested command failed");
        ProcessError::SpawnFailed
    })?;
    Ok(Output {
        status,
        stdout: out.data,
        stderr: err.data,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    thread_local! {
        /// How many commands this thread has linked into a pre-instance:
        /// per thread, so tests running alongside don't count.
        pub(super) static COMPILED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(crate) fn test_cmd_wasm() -> Vec<u8> {
        test_cmd_wasm_for("wasm32-wasip2")
    }

    pub(crate) fn test_cmd_wasm_for(target: &str) -> Vec<u8> {
        let manifest =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test-cmd/Cargo.toml");
        let target_dir = std::env::temp_dir().join("eryx-unit-test-cmd");
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--release", "--locked"])
            .args(["--target", target, "--manifest-path"])
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .unwrap();
        assert!(status.success(), "building tests/fixtures/test-cmd failed");
        std::fs::read(target_dir.join(format!("{target}/release/eryx-test-cmd.wasm"))).unwrap()
    }

    /// The socket counter only goes in where wasmtime-wasi linked WASI 0.3's
    /// `tcp-socket.create`, so a version it no longer links fails loudly.
    #[test]
    fn p3_sockets_are_counted_only_where_wasmtime_wasi_links_them() {
        let engine = crate::Executor::child_engine().unwrap();
        let mut linker = Linker::<ChildState>::new(&engine);
        assert!(count_p3_sockets(&mut linker).is_err());
        wasmtime_wasi::p3::add_to_linker(&mut linker).unwrap();
        count_p3_sockets(&mut linker).unwrap();
    }

    /// What a nested run holds of the budget comes back however it ends,
    /// including when it's dropped midway (a timeout, or its caller killed).
    #[test]
    fn nested_runs_give_back_their_budget() {
        let budget = ChildBudget::new(
            ChildLimits {
                host_bytes: Some(100),
                ..ChildLimits::default()
            },
            None,
        );
        let mut held = Held {
            budget: budget.clone(),
            bytes: 0,
        };
        held.charge(60).unwrap();
        assert!(held.charge(60).is_err());
        assert_eq!(budget.used.load(Ordering::Relaxed), 60);
        drop(held);
        assert_eq!(budget.used.load(Ordering::Relaxed), 0);
    }

    /// The largest core instance `wasm` creates, as wasmtime sizes it: the
    /// pooling allocator refuses an instance over its limit, saying how many
    /// bytes it needed, so raise the limit to that until every one fits.
    async fn largest_instance(wasm: &[u8]) -> u64 {
        let mut limit = 1;
        loop {
            let mut pooling = wasmtime::PoolingAllocationConfig::new();
            pooling.max_core_instance_size(limit);
            match pooling_refusal(wasm, pooling).await {
                Some(needed) => {
                    assert!(needed > limit);
                    limit = needed;
                }
                None => return limit as u64,
            }
        }
    }

    /// What wasmtime needs for all of `wasm`'s instance metadata, core
    /// instances and `VMComponentContext` together: its pooling limit on a
    /// component instance reports the total.
    async fn component_total(wasm: &[u8]) -> u64 {
        let mut pooling = wasmtime::PoolingAllocationConfig::new();
        pooling.max_core_instance_size(64 << 20);
        pooling.max_component_instance_size(1);
        pooling_refusal(wasm, pooling).await.expect("refused") as u64
    }

    /// The bytes a pooling allocator under `pooling` says `wasm` needs, if it
    /// refuses to compile or instantiate it.
    async fn pooling_refusal(
        wasm: &[u8],
        pooling: wasmtime::PoolingAllocationConfig,
    ) -> Option<usize> {
        let mut config = wasmtime::Config::new();
        config.wasm_component_model_async(true);
        config.wasm_component_model_more_async_builtins(true);
        config.allocation_strategy(wasmtime::InstanceAllocationStrategy::Pooling(pooling));
        let engine = Engine::new(&config).unwrap();
        // wasmtime checks when compiling, and again when instantiating.
        let tried = async {
            let component = Component::new(&engine, wasm)?;
            let mut linker = Linker::<()>::new(&engine);
            linker.define_unknown_imports_as_traps(&component)?;
            let mut store = Store::new(&engine, ());
            linker.instantiate_async(&mut store, &component).await
        };
        let e = tried.await.err()?;
        let message = format!("{e:#}");
        let needed = message
            .split_once("requires ")
            .and_then(|(_, rest)| rest.split_once(' '))
            .and_then(|(n, _)| n.parse::<usize>().ok())
            .unwrap_or_else(|| panic!("unexpected error: {message}"));
        Some(needed)
    }

    /// The estimate a command is charged for its instances' metadata covers
    /// what wasmtime allocates for its largest instance, closely.
    #[tokio::test]
    async fn instance_metadata_estimates_match_wasmtime() {
        for target in ["wasm32-wasip2", "wasm32-wasip3"] {
            let wasm = test_cmd_wasm_for(target);
            let actual = largest_instance(&wasm).await;
            let estimated = vmctx::largest(&wasm);
            assert!(
                estimated >= actual && estimated <= actual + actual / 20,
                "{target}: estimated {estimated}, wasmtime {actual}"
            );
            // The pool is charged the total: every core instance (none
            // missed or counted twice) and the component's own context.
            let actual = component_total(&wasm).await;
            let estimated = vmctx::estimate(&wasm);
            assert!(
                estimated >= actual && estimated <= actual + actual / 20 + 16 * 1024,
                "{target}: estimated total {estimated}, wasmtime {actual}"
            );
        }
    }

    /// A precompiled command carries its estimate in its stamp; one without
    /// is charged [`vmctx::UNSTAMPED`]. Commands precompiled on the shared
    /// engine's configuration ([`Executor::precompile`](crate::Executor::precompile))
    /// load on the child engine.
    #[cfg(any(feature = "embedded", feature = "preinit", feature = "env-pack"))]
    #[test]
    #[allow(unsafe_code)]
    fn precompiled_commands_carry_their_estimate() {
        let wasm = test_cmd_wasm();
        let precompiled = crate::Executor::precompile(&wasm).unwrap();
        assert!(Command::is_stamped(&precompiled));
        // Without the stamp, it's charged the conservative figure, and the
        // check rejects it.
        let unstamped = &precompiled[..precompiled.len() - vmctx::STAMP_LEN];
        assert!(!Command::is_stamped(unstamped));
        // SAFETY: built just above, less its trailer.
        let plain = unsafe { Command::from_precompiled(unstamped) }.unwrap();
        assert_eq!(plain.vmctx as u64, vmctx::UNSTAMPED);
        // SAFETY: as above, with a trailer wasmtime ignores.
        let stamped = unsafe { Command::from_precompiled(&precompiled) }.unwrap();
        assert_eq!(stamped.vmctx as u64, vmctx::estimate(&wasm));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tc.cwasm");
        std::fs::write(&path, &precompiled).unwrap();
        // SAFETY: as above.
        let from_file = unsafe { Command::from_precompiled_file(&path) }.unwrap();
        assert_eq!(from_file.vmctx, stamped.vmctx);
    }

    /// Growing a child's tables is charged to its memory pool, a pointer per
    /// element, and refused once the pool is full; the charge comes back
    /// when the child ends.
    #[test]
    fn table_growth_is_charged_to_the_pool() {
        let pool = Arc::new(MemoryPool::default());
        let ptr = std::mem::size_of::<usize>();
        let mut child = ChildMemory::reserve(Arc::clone(&pool), 100 * ptr, 0).unwrap();
        assert!(child.table_growing(0, 60, None).unwrap());
        assert_eq!(pool.used.load(Ordering::Relaxed), 60 * ptr);
        assert!(!child.table_growing(60, 120, None).unwrap());
        assert!(child.memory_growing(0, 40 * ptr, None).unwrap());
        assert!(!child.memory_growing(40 * ptr, 41 * ptr, None).unwrap());
        drop(child);
        assert_eq!(pool.used.load(Ordering::Relaxed), 0);
    }

    /// Commands run on the child engine: with the pooling allocator on the
    /// shared engine, that's another engine, allocating on demand, so
    /// children take none of the sandboxes' pool slots.
    #[test]
    fn commands_run_on_the_on_demand_child_engine() {
        let shared = crate::Executor::shared_engine().unwrap();
        let command = Command::from_bytes(&test_cmd_wasm()).unwrap();
        let engine = command.pre.engine();
        assert!(engine.pooling_allocator_metrics().is_none());
        assert_eq!(
            Engine::same(engine, &shared),
            shared.pooling_allocator_metrics().is_none(),
            "the child engine is the shared one exactly when that is on-demand"
        );
        assert!(Engine::same(
            engine,
            &crate::Executor::child_engine().unwrap()
        ));
    }

    /// The child engine has no per-instance limit of its own, so the charge
    /// for instance metadata is what bounds a child there: one whose estimate
    /// doesn't fit the child memory pool isn't started.
    #[cfg(all(feature = "embedded", feature = "shell"))]
    #[tokio::test]
    async fn the_child_engine_refuses_an_estimate_over_the_limit() {
        let fits = Command::from_bytes(&test_cmd_wasm()).unwrap();
        let engine = fits.pre.engine().clone();
        assert!(engine.pooling_allocator_metrics().is_none());
        let component = Component::from_binary(&engine, &test_cmd_wasm()).unwrap();
        let too_big =
            Command::from_component(&engine, &component, DEFAULT_CHILD_MEMORY_BYTES + 1).unwrap();
        let sandbox = crate::Sandbox::embedded()
            .shell()
            .with_command("fits", fits)
            .with_command("too-big", too_big)
            .build()
            .unwrap();
        sandbox.execute("echo hi | fits > /dev/null").await.unwrap();
        let err = sandbox.execute("echo hi | too-big").await.unwrap_err();
        assert!(err.to_string().contains("too-big: limit-exceeded"), "{err}");
    }

    /// A child whose instances' metadata doesn't fit the memory pool isn't
    /// started; its share is given back once it ends.
    #[test]
    fn instance_metadata_is_charged_to_the_pool() {
        let pool = Arc::new(MemoryPool::default());
        let held = ChildMemory::reserve(Arc::clone(&pool), 100, 60).unwrap();
        assert_eq!(pool.used.load(Ordering::Relaxed), 60);
        assert!(ChildMemory::reserve(Arc::clone(&pool), 100, 60).is_none());
        drop(held);
        assert_eq!(pool.used.load(Ordering::Relaxed), 0);
    }

    /// A release between a waiter's failed try and its wait still wakes it:
    /// the wake-up is registered before the try.
    #[tokio::test]
    async fn a_release_right_after_a_failed_try_wakes_the_waiter() {
        let pool = Arc::new(MemoryPool::default());
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut tries = 0;
        let started = std::time::Instant::now();
        let got = pool
            .wait_until(until, || {
                tries += 1;
                if tries == 1 {
                    // Released after this try failed, before the wait.
                    pool.wake();
                    None
                } else {
                    Some(())
                }
            })
            .await;
        assert_eq!(got, Some(()));
        assert_eq!(tries, 2);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    /// Memory given back wakes a spawn waiting for it.
    #[tokio::test]
    async fn given_back_memory_wakes_a_waiter() {
        let pool = Arc::new(MemoryPool::default());
        let held = ChildMemory::reserve(Arc::clone(&pool), 100, 60).unwrap();
        let mut waiter = ChildMemory::empty(Arc::clone(&pool), 100);
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            drop(held);
        };
        let wait = pool.wait_until(until, || waiter.try_hold(60).then_some(()));
        let ((), got) = tokio::join!(release, wait);
        assert_eq!(got, Some(()));
    }

    /// The execution's peak counts what children use, not what they've
    /// reserved and not grown into; their reservation still fills the pool.
    #[test]
    fn reservations_are_not_counted_in_the_peak() {
        let pool = Arc::new(MemoryPool::default());
        let mut child = ChildMemory::empty(Arc::clone(&pool), 100);
        assert!(child.try_admit(80, 1));
        assert_eq!(pool.peak(), 1);
        assert!(
            !ChildMemory::empty(Arc::clone(&pool), 100).try_admit(30, 1),
            "the reservation is held"
        );
        assert!(child.try_hold(9));
        assert_eq!(pool.peak(), 10);
        drop(child);
        assert_eq!(pool.used.load(Ordering::Relaxed), 0);
        assert_eq!(pool.in_use.load(Ordering::Relaxed), 0);
    }

    /// Only a run that was instantiated teaches its command a footprint: one
    /// refused its initial memory would wear down the learned start.
    #[test]
    fn only_instantiated_runs_are_learned() {
        let pool = Arc::new(MemoryPool::default());
        let name = "process-test-learned";
        let mut refused = ChildMemory::empty(Arc::clone(&pool), 1 << 30).learning(name);
        assert!(refused.try_hold(1 << 20));
        drop(refused);
        assert_eq!(
            footprint::reservation(name, 1, 1 << 30),
            1,
            "nothing learned"
        );
        let mut ran = ChildMemory::empty(Arc::clone(&pool), 1 << 30).learning(name);
        assert!(ran.try_hold(2 << 20));
        ran.instantiating(None);
        assert!(ran.try_hold(8 << 20));
        drop(ran);
        assert_eq!(footprint::reservation(name, 1, 1 << 30), 10 << 20);
    }

    /// At most [`MAX_SPAWN_WAITERS`] spawns wait at once; a place is given
    /// back when its spawn stops waiting.
    #[test]
    fn spawns_waiting_for_room_are_bounded() {
        let pool = Arc::new(MemoryPool::default());
        let waiting: Vec<_> = (0..MAX_SPAWN_WAITERS)
            .map(|_| Waiting::join(&pool, true, 0, 0).unwrap())
            .collect();
        assert!(Waiting::join(&pool, true, 0, 0).is_none());
        drop(waiting);
        assert!(Waiting::join(&pool, true, 0, 0).is_some());
    }

    /// While a child is instantiated, its initial memory waits for room; once
    /// it runs, a grow is refused at once, even from size 0.
    #[tokio::test]
    async fn only_instantiation_waits_for_memory() {
        let pool = Arc::new(MemoryPool::default());
        let _held = ChildMemory::reserve(Arc::clone(&pool), 100, 100).unwrap();
        let mut child = ChildMemory::empty(Arc::clone(&pool), 100);
        let started = std::time::Instant::now();
        assert!(!child.charge_or_wait(10).await, "running: refused at once");
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        child.instantiating(Some(
            tokio::time::Instant::now() + std::time::Duration::from_millis(200),
        ));
        assert!(!child.charge_or_wait(10).await, "nothing gives room back");
        assert!(started.elapsed() >= std::time::Duration::from_millis(200));
        assert!(child.refused());
    }
    /// The pool's peak is the most the guest and its live children held at
    /// once: a child's memory is added to the guest's while it runs, not
    /// after it ends.
    #[test]
    fn the_peak_adds_live_children_to_the_guest() {
        let pool = Arc::new(MemoryPool::default());
        pool.guest_grew(100);
        let mut child = ChildMemory::reserve(Arc::clone(&pool), 1000, 10).unwrap();
        assert!(child.memory_growing(0, 40, None).unwrap());
        assert_eq!(pool.peak(), 150);
        drop(child);
        // Guest growth after the child ended doesn't add the child again.
        pool.guest_grew(120);
        assert_eq!(pool.peak(), 150);
        pool.guest_grew(200);
        assert_eq!(pool.peak(), 200);
    }

    /// A command is linked for the WASI version whose `wasi:cli/run` it
    /// exports; a component exporting neither isn't a command.
    #[test]
    fn commands_are_linked_for_their_wasi_version() {
        let p2 = Command::from_bytes(&test_cmd_wasm()).unwrap();
        assert!(matches!(p2.pre, Pre::P2(_)));
        let p3 = Command::from_bytes(&test_cmd_wasm_for("wasm32-wasip3")).unwrap();
        assert!(matches!(p3.pre, Pre::P3(_)));

        let engine = crate::Executor::child_engine().unwrap();
        let empty = Component::new(&engine, "(component)").unwrap();
        assert!(Command::from_component(&engine, &empty, 0).is_err());
    }

    /// A command using the component model's threading builtins loads:
    /// wasip3 commands built against wasi-libc's cooperative-threads sysroot
    /// (`eryx-build`'s `[build] threads`) use them for `std::thread`, and
    /// the engine refuses them unless its config turns them on.
    #[test]
    fn commands_using_threads_load() {
        let wasm = wat::parse_str(
            r#"(component
                (core module $m
                    (import "" "thread.index" (func $index (result i32)))
                    (import "" "thread.yield" (func $yield (result i32)))
                    (func (export "run") (result i32)
                        (drop (call $index))
                        (drop (call $yield))
                        (i32.const 0)))
                (core func $index (canon thread.index))
                (core func $yield (canon thread.yield))
                (core instance $i (instantiate $m (with "" (instance
                    (export "thread.index" (func $index))
                    (export "thread.yield" (func $yield))))))
                (func $run (result (result)) (canon lift (core func $i "run")))
                (instance $cli (export "run" (func $run)))
                (export "wasi:cli/run@0.2.0" (instance $cli))
            )"#,
        )
        .unwrap();
        Command::from_bytes(&wasm).unwrap();
    }

    /// A command importing what children don't get is refused at load with
    /// each such import named, and one exporting no `wasi:cli/run` is told
    /// it isn't a command; `inspect` reports every import.
    #[test]
    fn unsupported_imports_are_named_at_load() {
        let wasm = wat::parse_str(
            r#"(component
                (import "wasi:http/outgoing-handler@0.2.0" (instance))
                (import "wasi:cli/environment@0.2.0" (instance))
                (import "wasi:cli/stdout@0.1.0" (instance))
            )"#,
        )
        .unwrap();
        let err = Command::from_bytes(&wasm).unwrap_err();
        let ErrorKind::CommandImports { missing } = err.kind() else {
            panic!("{err}");
        };
        let names: Vec<_> = missing.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            ["wasi:http/outgoing-handler@0.2.0", "wasi:cli/stdout@0.1.0"]
        );
        assert!(
            err.to_string().contains("children get no wasi:http"),
            "{err}"
        );

        let info = Command::inspect(&wasm).unwrap();
        assert_eq!(info.problem.as_deref(), Some(err.to_string().as_str()));
        assert_eq!(info.wasi, None);
        assert_eq!(info.imports.len(), 3);
        assert_eq!(info.imports[1].support, ImportSupport::Provided);

        let empty = wat::parse_str("(component)").unwrap();
        let err = Command::from_bytes(&empty).unwrap_err();
        assert!(err.to_string().contains("not a WASI command"), "{err}");
        let info = Command::inspect(&empty).unwrap();
        assert!(info.problem.unwrap().contains("not a WASI command"));
        let module = wat::parse_str("(module)").unwrap();
        assert!(Command::inspect(&module).is_err());

        let info = Command::inspect(&test_cmd_wasm()).unwrap();
        assert!(info.runnable(), "{:?}", info.problem);
        assert_eq!(info.wasi, Some("0.2"));
        assert!(
            info.imports
                .iter()
                .all(|i| !matches!(i.support, ImportSupport::Missing(_))),
            "{:?}",
            info.imports
        );
    }

    /// The table of what children get agrees with the real child linker:
    /// a probe component importing each interface of the WIT wasmtime-wasi
    /// links (with its real types) links exactly when `support` says
    /// children get it, and so do probes children don't get.
    #[test]
    fn import_support_matches_the_child_linker() {
        use wit_component_wasmtime::{ComponentEncoder, StringEncoding};
        use wit_parser_wasmtime::{LiftLowerAbi, ManglingAndAbi, Resolve};

        // The WIT of the wasmtime-wasi in Cargo.lock, from cargo's registry
        // sources (where the build got it).
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lock = std::fs::read_to_string(manifest.join("../../Cargo.lock"))
            .expect("reading the workspace Cargo.lock");
        let version = lock
            .split("\n[[package]]\n")
            .find_map(|p| p.strip_prefix("name = \"wasmtime-wasi\"\nversion = \""))
            .and_then(|v| v.split('"').next())
            .expect("wasmtime-wasi in Cargo.lock");
        let cargo_home = std::env::var_os("CARGO_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cargo")))
            .expect("CARGO_HOME or HOME");
        let registry = cargo_home.join("registry/src");
        let src = std::fs::read_dir(&registry)
            .unwrap_or_else(|e| panic!("reading {}: {e}", registry.display()))
            .flatten()
            .map(|index| index.path().join(format!("wasmtime-wasi-{version}/src")))
            .find(|src| src.join("p2/wit").is_dir())
            .unwrap_or_else(|| {
                panic!(
                    "wasmtime-wasi {version}'s sources aren't in {}",
                    registry.display()
                )
            });

        // A component importing `interface` from the WIT in `dir`, plus
        // `extra` WIT defining packages of its own.
        let probe = |dir: &Path, interface: &str, extra: Option<&str>, abi| {
            let mut resolve = Resolve::default();
            resolve.push_dir(dir).unwrap();
            if let Some(extra) = extra {
                resolve.push_str("extra.wit", extra).unwrap();
            }
            let world = format!("package eryx:probe;\nworld probe {{ import {interface}; }}\n");
            let package = resolve.push_str("probe.wit", &world).unwrap();
            let world = resolve.select_world(&[package], Some("probe")).unwrap();
            let mut module = wit_component_wasmtime::dummy_module(
                &resolve,
                world,
                abi,
                wit_component_wasmtime::IndexType::I32,
            );
            wit_component_wasmtime::embed_component_metadata(
                &mut module,
                &resolve,
                world,
                StringEncoding::UTF8,
                false,
            )
            .unwrap();
            ComponentEncoder::default()
                .module(&module)
                .unwrap()
                .encode()
                .unwrap()
        };

        let mut probes = Vec::new();
        for (dir, abi) in [
            ("p2/wit", ManglingAndAbi::Legacy(LiftLowerAbi::Sync)),
            (
                "p3/wit",
                ManglingAndAbi::Legacy(LiftLowerAbi::AsyncCallback),
            ),
        ] {
            let dir = src.join(dir);
            let mut resolve = Resolve::default();
            resolve.push_dir(&dir).unwrap();
            for (_, package) in &resolve.packages {
                if package.name.namespace != "wasi" {
                    continue;
                }
                let version = package.name.version.as_ref().unwrap();
                for name in package.interfaces.keys() {
                    let interface = format!("wasi:{}/{name}@{version}", package.name.name);
                    probes.push((interface.clone(), probe(&dir, &interface, None, abi)));
                }
            }
        }
        assert!(probes.len() > 40, "{}", probes.len());
        // What children don't get, with real types: another version of an
        // interface they do get, a prerelease, and a package they don't.
        let p2 = src.join("p2/wit");
        let sync = ManglingAndAbi::Legacy(LiftLowerAbi::Sync);
        for (interface, wit) in [
            (
                "wasi:cli/environment@0.1.0",
                "package wasi:cli@0.1.0;\ninterface environment { get-arguments: func() -> list<string>; }",
            ),
            (
                "wasi:random/random@0.3.0-rc-2025-09-16",
                "package wasi:random@0.3.0-rc-2025-09-16;\ninterface random { get-random-u64: func() -> u64; }",
            ),
            (
                "wasi:http/outgoing-handler@0.2.0",
                "package wasi:http@0.2.0;\ninterface outgoing-handler { handle: func(); }",
            ),
        ] {
            probes.push((interface.to_owned(), probe(&p2, interface, Some(wit), sync)));
        }

        let engine = crate::Executor::child_engine().unwrap();
        let linker = child_linker(&engine).unwrap();
        let mut disagree = Vec::new();
        for (name, wasm) in &probes {
            let component = Component::new(&engine, wasm).unwrap();
            let links = linker
                .instantiate_pre(&component)
                .map(drop)
                .map_err(|e| format!("{e:#}"));
            let provided = !matches!(imports::support(name), ImportSupport::Missing(_));
            if links.is_ok() != provided {
                disagree.push(format!(
                    "{name}: support says {provided}, linking: {links:?}"
                ));
            }
        }
        assert!(disagree.is_empty(), "{disagree:#?}");
    }

    /// A WASI preview 1 module is adapted only if it's a command: a reactor
    /// (no `_start`) and a module not importing `wasi_snapshot_preview1` are
    /// refused, and components pass through unchanged.
    #[test]
    fn only_preview1_commands_are_adapted() {
        let reactor = wat::parse_str(
            r#"(module
                (import "wasi_snapshot_preview1" "proc_exit" (func (param i32)))
                (memory (export "memory") 1)
                (func (export "_initialize")))"#,
        )
        .unwrap();
        let err = Command::to_component(&reactor).unwrap_err();
        assert!(err.to_string().contains("reactor"), "{err}");
        let plain = wat::parse_str("(module (func (export \"_start\")))").unwrap();
        let err = Command::to_component(&plain).unwrap_err();
        assert!(err.to_string().contains("wasi_snapshot_preview1"), "{err}");
        // Inspecting says a preview 1 module can't run, rather than failing.
        let info = Command::inspect(&reactor).unwrap();
        assert!(info.preview1 && !info.runnable(), "{info:?}");
        assert!(info.problem.unwrap().contains("reactor"));
        assert!(Command::inspect(&plain).is_err());

        let wasm = test_cmd_wasm();
        assert!(matches!(
            Command::to_component(&wasm).unwrap(),
            std::borrow::Cow::Borrowed(_)
        ));
        let p1 = test_cmd_wasm_for("wasm32-wasip1");
        let adapted = Command::to_component(&p1).unwrap();
        assert!(wasmparser::Parser::is_component(&adapted));
        let info = Command::inspect(&p1).unwrap();
        assert!(info.preview1 && info.runnable(), "{info:?}");
        assert_eq!(info.wasi, Some("0.2"));
        assert!(matches!(Command::from_bytes(&p1).unwrap().pre, Pre::P2(_)));
    }

    /// Only commands that can get a credential (allowed, with a network, not
    /// opted out, and one is for them) have their proxy's password scrubbed.
    #[test]
    fn credentialed_names_are_those_a_credential_can_reach() {
        use crate::net::{ChildNetwork, Credential};
        let command = Command::from_bytes(&test_cmd_wasm()).unwrap();
        let mut commands = Commands::default();
        for name in ["gh", "git", "cat", "ls"] {
            commands.insert(name.into(), command.clone());
        }
        let names = |allowed: Option<&[String]>,
                     options: &HashMap<String, CommandOptions>,
                     credentials: &[&Credential]| {
            let mut names = commands.credentialed_names(allowed, options, credentials);
            names.sort();
            names
        };
        let none = HashMap::new();
        let gh = Credential::bearer("s")
            .for_hosts(["api.github.com"])
            .for_commands(["gh"]);
        let any = Credential::bearer("s").for_hosts(["github.com"]);
        assert!(names(None, &none, &[]).is_empty());
        assert_eq!(names(None, &none, &[&gh]), ["gh"]);
        assert_eq!(names(None, &none, &[&any]), ["cat", "gh", "git", "ls"]);
        // Not allowed, no network, or opted out: no password to scrub.
        let allowed = ["gh".to_owned(), "git".to_owned(), "cat".to_owned()];
        let options = HashMap::from([
            (
                "git".to_owned(),
                CommandOptions::new().with_network(ChildNetwork::None),
            ),
            (
                "cat".to_owned(),
                CommandOptions::new().without_credentials(),
            ),
        ]);
        assert_eq!(names(Some(&allowed), &options, &[&any]), ["gh"]);
    }

    /// A run of `command` with `argv` on the given pipes, with unlimited
    /// fuel and a child's default memory.
    fn child_run(
        command: &Command,
        argv: &[&str],
        stdin: pipe::Reader,
        stdout: pipe::Writer,
        stderr: pipe::Writer,
    ) -> ChildRun {
        ChildRun {
            spawned: std::time::Instant::now(),
            pre: command.pre.clone(),
            argv: argv.iter().map(|&a| a.to_owned()).collect(),
            env: vec![],
            stdin,
            stdout,
            stderr,
            fuel: u64::MAX,
            fuel_used: Arc::default(),
            memory: ChildMemory::reserve(Arc::default(), DEFAULT_CHILD_MEMORY_BYTES as usize, 0)
                .unwrap(),
            _live: LiveSlot::take(&Arc::default(), &Arc::default()),
            waiting: None,
            may_wait: false,
            _args: Held {
                budget: ChildBudget::default(),
                bytes: 0,
            },
            network: None,
            offline: None,
            notices: Notices::None,
            spawner: None,
            #[cfg(all(
                any(feature = "embedded", feature = "preinit"),
                any(feature = "unstable-vfs", feature = "shell")
            ))]
            deadline: None,
            #[cfg(any(feature = "unstable-vfs", feature = "shell"))]
            vfs: None,
        }
    }

    /// A child spinning in a loop with no calls in it, which keeps its fuel
    /// count in a register, publishes what it burns as it runs, so `wait`
    /// can charge the parent before the child exits.
    ///
    /// This only needs the child to get some CPU, not to get it at a
    /// particular rate, so it holds on a loaded machine.
    #[tokio::test]
    async fn a_spinning_child_publishes_its_fuel_as_it_runs() {
        let command = Command::from_bytes(&test_cmd_wasm()).unwrap();
        crate::wasm::ensure_epoch_ticker(command.pre.engine()).unwrap();
        let (_stdin_tx, stdin) = pipe::pipe(PIPE_CAPACITY);
        let (stdout, _stdout_rx) = pipe::pipe(PIPE_CAPACITY);
        let (stderr, _stderr_rx) = pipe::pipe(PIPE_CAPACITY);
        let run = child_run(&command, &["tc", "spin"], stdin, stdout, stderr);
        let fuel_used = Arc::clone(&run.fuel_used);
        // Far more than starting the command burns, which a stale count
        // could still show.
        const SPUN: u64 = 1_000_000_000;
        let charged = async {
            while fuel_used.load(Ordering::Relaxed) < SPUN {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            (code, _) = run.run() => panic!("`tc spin` exited: {code:?}"),
            () = charged => {}
        }
    }

    /// Each run is counted by how it ended: a trap is neither an exit nor a
    /// limit, and a run dropped midway is killed.
    #[tokio::test]
    async fn runs_are_counted_by_outcome() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let command = Command::from_bytes(&test_cmd_wasm()).unwrap();
        crate::wasm::ensure_epoch_ticker(command.pre.engine()).unwrap();
        // The parent's ends stay open (output to a closed pipe would fail
        // the run).
        let mut ends = Vec::new();
        let mut run = |argv: &[&str]| {
            let (stdin_tx, stdin) = pipe::pipe(PIPE_CAPACITY);
            let (stdout, stdout_rx) = pipe::pipe(PIPE_CAPACITY);
            let (stderr, stderr_rx) = pipe::pipe(PIPE_CAPACITY);
            ends.push((stdin_tx, stdout_rx, stderr_rx));
            child_run(&command, argv, stdin, stdout, stderr)
        };
        assert_eq!(run(&["tc", "exit", "0"]).run().await.0.unwrap(), 0);
        assert_eq!(run(&["tc", "exit", "3"]).run().await.0.unwrap(), 3);
        assert!(run(&["tc", "trap"]).run().await.0.is_err());
        let mut starved = run(&["tc", "busy", "100"]);
        starved.fuel = 10_000_000;
        assert!(starved.run().await.0.is_err());
        let mut cramped = run(&["tc", "oom", "256"]);
        cramped.memory = ChildMemory::reserve(Arc::default(), 32 << 20, 0).unwrap();
        assert!(cramped.run().await.0.is_err());
        let spinning = run(&["tc", "spin"]);
        let stopped =
            tokio::time::timeout(std::time::Duration::from_millis(50), spinning.run()).await;
        assert!(stopped.is_err());

        let rendered = handle.render();
        for outcome in [
            "ok",
            "nonzero_exit",
            "trap",
            "out_of_fuel",
            "memory_limit",
            "killed",
        ] {
            let labels = format!(r#"{{command="tc",outcome="{outcome}"}}"#);
            for series in [
                format!("eryx_commands_total{labels} 1"),
                format!("eryx_command_duration_seconds_count{labels} 1"),
            ] {
                assert!(
                    rendered.contains(&series),
                    "missing {series} in:\n{rendered}"
                );
            }
        }
        // Wall time from spawn: the spinning run lasted until it was dropped.
        let killed = rendered
            .lines()
            .find_map(|line| {
                line.strip_prefix(
                    r#"eryx_command_duration_seconds_sum{command="tc",outcome="killed"} "#,
                )
            })
            .and_then(|sum| sum.parse::<f64>().ok())
            .unwrap();
        assert!(killed >= 0.05, "{killed}");
    }

    /// Running reuses the command's `CommandPre`: nothing is compiled or
    /// linked after `Command::from_bytes`, however many children run.
    #[tokio::test]
    async fn runs_reuse_the_compiled_command() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let command = Command::from_bytes(&test_cmd_wasm()).unwrap();
        let compiled = COMPILED.with(std::cell::Cell::get);
        for input in ["one", "two"] {
            let (mut stdin_tx, stdin) = pipe::pipe(PIPE_CAPACITY);
            let (stdout, mut stdout_rx) = pipe::pipe(PIPE_CAPACITY);
            let (stderr, _stderr_rx) = pipe::pipe(PIPE_CAPACITY);
            stdin_tx.write_all(input.as_bytes()).await.unwrap();
            drop(stdin_tx);
            let run = child_run(&command, &["upper"], stdin, stdout, stderr);
            let (code, fuel_used) = run.run().await;
            assert_eq!(code.unwrap(), 0);
            assert!(fuel_used > 0);
            let mut out = String::new();
            stdout_rx.read_to_string(&mut out).await.unwrap();
            assert_eq!(out, input.to_uppercase());
        }
        assert_eq!(COMPILED.with(std::cell::Cell::get), compiled);
    }
}
