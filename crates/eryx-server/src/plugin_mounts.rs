//! Directories served by filesystem plugins (`ExecuteRequest.plugin_mounts`).
//!
//! A filesystem plugin is a component that is a filesystem
//! ([`eryx_vfs::FsPlugin`]): the code's file operations under a mount are
//! routed to it, paths unread, and what it keeps is objects stored under
//! hashes computed here. What a mount starts from (`config`) and what it
//! leaves (its outcome) are the plugin's bytes, passed between it and the
//! client unread. So nothing here knows what a plugin is for: which ones
//! the server has is the operator's choice (`--fs-plugin NAME=PATH`).
//!
//! A mount's objects are reached as a disk's are, through the same stores
//! and the same signed-URL requests (see [`crate::disks`]).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use eryx::vfs::VfsError;
use eryx::{CancellationToken, VolumeMount};
use eryx_vfs::{FsPlugin, PluginMount, PluginMountOptions, PluginObjects};
use tokio::sync::mpsc;
use tonic::Status;

use crate::disks::{Store, UrlRequests, object_store, parse_store};
use crate::mounts::{MountRoots, inside};
use crate::proto::eryx::v1::{
    self as proto, Disk, Mount, PluginMountResult, ServerMessage, disk, plugin_mount,
};

/// Most bytes of a mount's config.
const MAX_CONFIG: usize = 64 << 10;

/// Limits on a request's plugin mounts, set by the operator.
#[derive(Debug, Clone)]
pub struct PluginLimits {
    /// Plugin mounts one request may have. Zero refuses them all.
    pub max_mounts: usize,
    /// Most memory one mount's plugin may use.
    pub max_memory_bytes: usize,
    /// Longest a run's plugin mounts may take to open before its code
    /// starts, and to commit after it; and one call into a plugin.
    pub timeout: Duration,
    /// Longest the client may take to answer a URL request.
    pub sign_timeout: Duration,
}

impl Default for PluginLimits {
    fn default() -> Self {
        Self {
            max_mounts: 4,
            max_memory_bytes: 512 << 20,
            timeout: Duration::from_secs(300),
            sign_timeout: Duration::from_secs(30),
        }
    }
}

/// What a server needs to serve plugin mounts: its plugins, by name, and
/// how it reaches their stores.
pub struct PluginService {
    plugins: HashMap<String, FsPlugin>,
    client: reqwest::Client,
    store_dir: Option<PathBuf>,
    limits: PluginLimits,
}

impl std::fmt::Debug for PluginService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<&String> = self.plugins.keys().collect();
        names.sort();
        f.debug_struct("PluginService")
            .field("plugins", &names)
            .field("store_dir", &self.store_dir)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl PluginService {
    /// Serve plugin mounts with `plugins`, by name.
    ///
    /// # Errors
    ///
    /// If the HTTP client the stores are reached with can't be made.
    pub fn new(plugins: HashMap<String, FsPlugin>) -> Result<Self, String> {
        Ok(Self {
            plugins,
            client: crate::disks::http_client()?,
            store_dir: None,
            limits: PluginLimits::default(),
        })
    }

    /// Set the limits on each request's plugin mounts.
    #[must_use]
    pub fn with_limits(mut self, limits: PluginLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Serve `server` stores from directories under `dir`, as disks do.
    #[must_use]
    pub fn with_store_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.store_dir = Some(dir.into());
        self
    }
}

/// A request's plugin mount, checked.
pub struct PluginSpec {
    path: String,
    plugin: String,
    config: Vec<u8>,
    read_only: bool,
    store: Store,
}

impl std::fmt::Debug for PluginSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not the config, which is the plugin's, nor the store, which may
        // hold credentials.
        f.debug_struct("PluginSpec")
            .field("path", &self.path)
            .field("plugin", &self.plugin)
            .field("read_only", &self.read_only)
            .field("store", &self.store.label())
            .finish_non_exhaustive()
    }
}

/// Check a request's plugin mounts against its `mounts` and `disks`, the
/// `roots` they may go under and the server's plugins and limits.
///
/// # Errors
///
/// `FAILED_PRECONDITION` if this server serves no plugin mounts, and
/// `INVALID_ARGUMENT` for what is wrong with the request.
pub fn check(
    requested: &[proto::PluginMount],
    mounts: &[Mount],
    disks: &[Disk],
    roots: &MountRoots,
    service: Option<&PluginService>,
) -> Result<Vec<PluginSpec>, Status> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    let Some(service) = service else {
        return Err(Status::failed_precondition(
            "plugin_mounts: this server has no filesystem plugins (see --fs-plugin)",
        ));
    };
    let invalid = |message: String| Status::invalid_argument(format!("plugin_mounts: {message}"));
    if requested.len() > service.limits.max_mounts {
        return Err(invalid(format!(
            "a request can have at most {} plugin mounts",
            service.limits.max_mounts
        )));
    }
    let mut specs: Vec<PluginSpec> = Vec::with_capacity(requested.len());
    for mount in requested {
        let path = &mount.path;
        if !roots.allow(path) {
            return Err(invalid(format!("path {path:?} must be {roots}")));
        }
        let other = mounts
            .iter()
            .map(|m| &m.path)
            .chain(disks.iter().map(|d| &d.path))
            .chain(specs.iter().map(|s| &s.path))
            .find(|other| inside(path, other) || inside(other, path));
        if let Some(other) = other {
            return Err(invalid(format!("paths {other:?} and {path:?} overlap")));
        }
        if !service.plugins.contains_key(&mount.plugin) {
            return Err(invalid(format!(
                "{path:?}: this server has no plugin {:?}",
                mount.plugin
            )));
        }
        if mount.config.len() > MAX_CONFIG {
            return Err(invalid(format!(
                "{path:?}: config can have at most {MAX_CONFIG} bytes"
            )));
        }
        // The same stores as a disk's, so the same checks.
        let store = mount.store.clone().map(|store| match store {
            plugin_mount::Store::SignedUrls(urls) => disk::Store::SignedUrls(urls),
            plugin_mount::Store::S3(s3) => disk::Store::S3(s3),
            plugin_mount::Store::Server(server) => disk::Store::Server(server),
        });
        let store = parse_store(
            store.as_ref(),
            service.store_dir.is_some(),
            "plugin_mounts",
            "plugin mount",
            path,
        )?;
        specs.push(PluginSpec {
            path: path.clone(),
            plugin: mount.plugin.clone(),
            config: mount.config.clone(),
            read_only: mount.read_only,
            store,
        });
    }
    Ok(specs)
}

/// Where a run's plugin mount is.
enum State {
    /// Not opened, or given up on.
    Closed,
    Mounted(PluginMount),
    /// It could not be opened, and why.
    Failed(String),
}

/// A run's plugin mounts: opened before its code starts, committed after.
pub struct PluginMounts {
    service: Arc<PluginService>,
    urls: Arc<UrlRequests>,
    mounts: Vec<(PluginSpec, State)>,
}

impl std::fmt::Debug for PluginMounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let specs: Vec<&PluginSpec> = self.mounts.iter().map(|(spec, _)| spec).collect();
        f.debug_struct("PluginMounts")
            .field("mounts", &specs)
            .finish()
    }
}

/// Why a mount failed, for the client: none of eryx-vfs's errors here quote
/// a path or what an object holds, and a plugin's refusals are its own
/// words.
fn reason(error: VfsError) -> String {
    match error {
        VfsError::Storage(reason) | VfsError::Io(reason) => reason,
        other => other.to_string(),
    }
}

impl PluginMounts {
    /// The plugin mounts of a request (already [`check`]ed). The URLs they
    /// need signed are asked for on `requests`, until `closed`.
    #[must_use]
    pub fn new(
        specs: Vec<PluginSpec>,
        service: Arc<PluginService>,
        requests: mpsc::WeakSender<ServerMessage>,
        closed: CancellationToken,
    ) -> Self {
        let urls = UrlRequests::new(requests, closed, service.limits.sign_timeout);
        Self {
            service,
            urls,
            mounts: specs
                .into_iter()
                .map(|spec| (spec, State::Closed))
                .collect(),
        }
    }

    /// What the stream's reader hands the client's answers to.
    #[must_use]
    pub fn urls(&self) -> Arc<UrlRequests> {
        Arc::clone(&self.urls)
    }

    /// Start every mount's plugin, and return what the sandbox mounts.
    ///
    /// # Errors
    ///
    /// Which mount could not be opened, and why, for the client. The run
    /// can't start; [`finish`](Self::finish) still reports on each.
    pub async fn open(&mut self) -> Result<Vec<VolumeMount>, String> {
        let (service, urls) = (&self.service, &self.urls);
        let opening = self.mounts.iter().map(|(spec, _)| async move {
            tokio::time::timeout(service.limits.timeout, open(service, urls, spec))
                .await
                .unwrap_or_else(|_| Err("it took too long to open".to_string()))
        });
        let opened = futures::future::join_all(opening).await;
        let mut volumes = Vec::with_capacity(opened.len());
        let mut failed = None;
        for ((spec, state), opened) in self.mounts.iter_mut().zip(opened) {
            match opened {
                Ok(mount) => {
                    volumes.push(VolumeMount::plugin(spec.path.clone(), mount.clone()));
                    *state = State::Mounted(mount);
                }
                Err(reason) => {
                    tracing::warn!(mount = %spec.path, %reason, "a plugin mount could not be opened");
                    failed.get_or_insert_with(|| {
                        format!("plugin mount {} could not be opened: {reason}", spec.path)
                    });
                    *state = State::Failed(reason);
                }
            }
        }
        match failed {
            None => Ok(volumes),
            Some(failed) => {
                for (_, state) in &mut self.mounts {
                    if let State::Mounted(mount) = state {
                        mount.abandon().await;
                        *state = State::Closed;
                    }
                }
                Err(failed)
            }
        }
    }

    /// End every mount and, with `commit`, commit what the run changed.
    /// Returns what each is left as, in the request's order.
    pub async fn finish(mut self, commit: bool) -> Vec<PluginMountResult> {
        let timeout = self.service.limits.timeout;
        let finishing =
            std::mem::take(&mut self.mounts)
                .into_iter()
                .map(|(spec, state)| async move {
                    let mut result = PluginMountResult {
                        path: spec.path.clone(),
                        ..Default::default()
                    };
                    match state {
                        State::Closed => {}
                        State::Failed(reason) => result.error = reason,
                        State::Mounted(mount) if !commit || spec.read_only => mount.abandon().await,
                        State::Mounted(mount) => {
                            match tokio::time::timeout(timeout, mount.commit()).await {
                                Ok(Ok(committed)) => {
                                    result.committed = true;
                                    result.outcome = committed.outcome;
                                }
                                Ok(Err(e)) => result.error = reason(e),
                                Err(_) => {
                                    mount.abandon().await;
                                    result.error = "it took too long to commit".to_string();
                                }
                            }
                        }
                    }
                    result
                });
        let results = futures::future::join_all(finishing).await;
        self.urls.close();
        results
    }
}

impl Drop for PluginMounts {
    fn drop(&mut self) {
        self.urls.close();
    }
}

/// Start one mount's plugin.
async fn open(
    service: &PluginService,
    urls: &Arc<UrlRequests>,
    spec: &PluginSpec,
) -> Result<PluginMount, String> {
    let objects = object_store(
        &service.client,
        service.store_dir.as_deref(),
        urls,
        &spec.store,
        &spec.path,
    )?;
    // `check` let through only plugins the server has.
    let Some(plugin) = service.plugins.get(&spec.plugin) else {
        return Err(format!("no plugin {:?}", spec.plugin));
    };
    let options = PluginMountOptions {
        read_only: spec.read_only,
        max_memory: service.limits.max_memory_bytes,
        call_timeout: service.limits.timeout,
    };
    PluginMount::mount(plugin, PluginObjects::new(objects), &spec.config, options)
        .await
        .map_err(reason)
}
