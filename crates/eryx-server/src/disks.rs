//! Directories whose files outlive a run (`ExecuteRequest.disks`).
//!
//! A disk is a numbered array of chunks of bytes, each kept in an object
//! store under its hash ([`eryx_disk`]). The filesystem that makes files of
//! them is a WebAssembly guest of its own, and the sandbox's descriptors on
//! a disk are routed to the guest's ([`GuestFsMount`]), so nothing here sees
//! a path or a file name from a disk: what this module handles is what the
//! *client* sent (where to mount, which version, where the objects are) and
//! hashes the server computed itself.
//!
//! A disk's objects are reached one of these ways, the client's choice:
//!
//! - Credentials the client sent, narrowed to the disk's prefix the way
//!   each store does it: S3 credentials the server signs with, a Cloud
//!   Storage token or an Azure shared access signature the server sends
//!   with each request.
//! - A directory of the server's own (`--disk-store-dir`).
//!
//! A disk can be made from layers: versions in stores of their own, read
//! only, whose objects it reads from there ([`eryx_disk::Layer`]).
//!
//! A run [opens](Disks::open) its disks before its code starts and
//! [finishes](Disks::finish) them after: that stores what the code changed
//! and gives each disk's new root, which the client keeps for the next
//! run.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eryx::VolumeMount;
use eryx::vfs::VfsError;
use eryx_disk::{
    AzureConfig, AzureSigner, Cache, Device as _, DirObjects, DiskError, DiskOptions, GCS_ENDPOINT,
    GcsConfig, GcsSigner, Geometry, Hash, HttpObjects, Layer, ObjectError, ObjectStore, Outcome,
    S3Config, S3Signer, UrlSigner,
};
use eryx_vfs::{GuestFs, GuestFsMount, GuestFsOptions, GuestFsUsage};
use tokio::sync::Mutex;
use tonic::Status;

use crate::mounts::{MountRoots, inside};
use crate::proto::eryx::v1::{self as proto, DiskResult, DiskStats, Mount, disk, disk_layer};

/// One run's view of a disk: the chunks, as `eryx_disk` keeps them.
type Chunks = eryx_disk::Disk;

/// The smallest chunk a new disk may have, in bytes.
pub const MIN_CHUNK_BYTES: u32 = 64 << 10;
/// The largest chunk a disk may have, in bytes. A disk holds some tens
/// of chunks in memory at once (those being fetched, and those being
/// stored), so this bounds what one costs the host.
pub const MAX_CHUNK_BYTES: u32 = 4 << 20;
/// The chunk size of a new disk whose request names none.
pub const DEFAULT_CHUNK_BYTES: u32 = 1 << 20;
/// What a chunk's size is a multiple of: the filesystem's page.
const CHUNK_ALIGN: u32 = 4096;
/// The fewest chunks the filesystem can work with.
const MIN_CHUNKS: u64 = 16;
/// The most chunks a disk may have. The server holds the list of a mounted
/// disk's chunks in memory, 32 bytes each and a few copies of it, so this
/// bounds what a disk that is full costs: some hundred megabytes.
pub const MAX_CHUNKS: u32 = 1 << 20;
/// The largest object the server reads: a chunk and the byte naming its
/// encoding, which is more than any manifest object a disk within
/// [`DiskLimits::max_bytes`] has.
const MAX_OBJECT_BYTES: usize = MAX_CHUNK_BYTES as usize + 1;
/// Chunk indexes a request may name as `hot`.
const MAX_HOT: usize = 1024;
/// Bytes a `cache_key` may have.
const MAX_CACHE_KEY: usize = 256;
/// Layers one disk may have. Each one's list of objects is read as the
/// disk opens and held while it is mounted.
const MAX_LAYERS: usize = 4;
/// How long the server's own S3 signatures stay valid: each is used at once.
const S3_EXPIRES: Duration = Duration::from_secs(15 * 60);
/// The longest one request to a store may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// What one call into a disk's filesystem may take beyond
/// [`DiskLimits::timeout`]: enough that when a disk takes too long to
/// open or to store, it is that limit which is reported, and not a
/// filesystem stopped a moment earlier for the same reason.
const CALL_SLACK: Duration = Duration::from_secs(1);

/// Operator-set limits on a request's disks (the `--disk-*` and
/// `--max-disk*` flags). Not client-controllable: they bound what a disk
/// costs the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskLimits {
    /// Disks one request may have. Zero refuses them all.
    pub max_disks: usize,
    /// The largest disk a request may make or open, in bytes.
    pub max_bytes: u64,
    /// The size of a new disk whose request names none, in bytes.
    pub default_bytes: u64,
    /// Most memory one disk's filesystem may use while it is mounted.
    pub max_memory_bytes: usize,
    /// Bytes of written chunks one disk holds in memory before the oldest
    /// are stored.
    pub stage_bytes: usize,
    /// Longest a run's disks may take to open before its code starts, and
    /// to store their changes after it.
    pub timeout: Duration,
}

impl Default for DiskLimits {
    fn default() -> Self {
        Self {
            max_disks: 4,
            max_bytes: 1 << 40,
            default_bytes: 64 << 30,
            max_memory_bytes: 512 << 20,
            stage_bytes: 64 << 20,
            timeout: Duration::from_secs(300),
        }
    }
}

/// What a server needs to serve disks: the filesystem guest, and how it
/// reaches their stores.
#[derive(Debug)]
pub struct DiskService {
    fs: GuestFs,
    client: reqwest::Client,
    cache: Option<Cache>,
    store_dir: Option<PathBuf>,
    limits: DiskLimits,
}

impl DiskService {
    /// Disks whose filesystem is the guest `fs`, with the default limits,
    /// no cache and no store of the server's own.
    ///
    /// A guest that asks for more than a disk and the time was refused
    /// already, when it was compiled ([`GuestFs::new`]).
    ///
    /// # Errors
    ///
    /// If the HTTP client the stores are reached with can't be made.
    pub fn new(fs: GuestFs) -> Result<Self, String> {
        // reqwest is built without a TLS provider and makes no client until
        // the process has one.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = reqwest::Client::builder()
            // A signature is for one host: a redirect leads to a request
            // that isn't signed, and maybe somewhere the objects shouldn't
            // go.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("the disks' HTTP client: {e}"))?;
        Ok(Self {
            fs,
            client,
            cache: None,
            store_dir: None,
            limits: DiskLimits::default(),
        })
    }

    /// Set the limits on each request's disks.
    #[must_use]
    pub fn with_limits(mut self, limits: DiskLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Keep chunks of disks whose requests give a `cache_key` in `cache`,
    /// between runs.
    #[must_use]
    pub fn with_cache(mut self, cache: Cache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Serve `Disk.server` stores from directories under `dir`.
    #[must_use]
    pub fn with_store_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.store_dir = Some(dir.into());
        self
    }

    /// The limits on each request's disks.
    #[must_use]
    pub fn limits(&self) -> &DiskLimits {
        &self.limits
    }
}

/// Where a disk's objects are, or a layer's.
enum Store {
    /// Behind URLs authorized here, in S3, Cloud Storage or Azure: the
    /// metrics' `store` label says which.
    Http(&'static str, Arc<dyn UrlSigner>),
    /// In the server's directory of this name.
    Server(String),
}

impl Store {
    /// The `store` label of the disks' metrics.
    fn label(&self) -> &'static str {
        match self {
            Self::Http(label, _) => label,
            Self::Server(_) => "server",
        }
    }
}

/// The `store` label values of the disks' metrics.
const STORES: [&str; 4] = ["s3", "gcs", "azure", "server"];

/// A disk's layer, checked.
struct LayerSpec {
    root: Hash,
    store: Store,
    cache_key: String,
}

/// A request's disk, checked.
pub struct DiskSpec {
    path: String,
    root: Option<Hash>,
    read_only: bool,
    /// The geometry to make it with, if it is new.
    geometry: Geometry,
    hot: Vec<u32>,
    cache_key: String,
    store: Store,
    layers: Vec<LayerSpec>,
}

impl std::fmt::Debug for DiskSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not the store: it may hold credentials.
        f.debug_struct("DiskSpec")
            .field("path", &self.path)
            .field("new", &self.root.is_none())
            .field("read_only", &self.read_only)
            .field("store", &self.store.label())
            .field("layers", &self.layers.len())
            .finish_non_exhaustive()
    }
}

/// Check a request's disks against its `mounts`, the `roots` both may go
/// under and the server's limits.
///
/// # Errors
///
/// `FAILED_PRECONDITION` if this server can't serve them (it has no disk
/// filesystem, or no store of its own for a `server` store), and
/// `INVALID_ARGUMENT` for what is wrong with the request.
pub fn check(
    disks: &[proto::Disk],
    mounts: &[Mount],
    roots: &MountRoots,
    service: Option<&DiskService>,
) -> Result<Vec<DiskSpec>, Status> {
    if disks.is_empty() {
        return Ok(Vec::new());
    }
    let Some(service) = service else {
        return Err(Status::failed_precondition(
            "disks: this server has no disk filesystem (see --disk-fs)",
        ));
    };
    let limits = &service.limits;
    let invalid = |message: String| Status::invalid_argument(format!("disks: {message}"));
    if disks.len() > limits.max_disks {
        return Err(invalid(format!(
            "a request can have at most {} disks",
            limits.max_disks
        )));
    }
    let mut specs: Vec<DiskSpec> = Vec::with_capacity(disks.len());
    for disk in disks {
        let path = &disk.path;
        if !roots.allow(path) {
            return Err(invalid(format!("disk path {path:?} must be {roots}")));
        }
        let other = mounts
            .iter()
            .map(|m| &m.path)
            .chain(specs.iter().map(|s| &s.path))
            .find(|other| inside(path, other) || inside(other, path));
        if let Some(other) = other {
            return Err(invalid(format!("paths {other:?} and {path:?} overlap")));
        }
        let invalid = |message: &str| invalid(format!("disk {path:?}: {message}"));
        let no_store_dir = || {
            Status::failed_precondition(format!(
                "disks: disk {path:?}: this server keeps no disks itself \
                 (see --disk-store-dir)"
            ))
        };
        let root = match disk.root.len() {
            0 => None,
            _ => Some(
                Hash::try_from(disk.root.as_slice())
                    .map_err(|_| invalid("root must be 32 bytes, or empty for a new disk"))?,
            ),
        };
        if disk.read_only && root.is_none() {
            return Err(invalid("a new disk can't be read-only"));
        }
        if disk.hot.len() > MAX_HOT {
            return Err(invalid(&format!("hot can have at most {MAX_HOT} indexes")));
        }
        if disk.cache_key.len() > MAX_CACHE_KEY {
            return Err(invalid(&format!(
                "cache_key can have at most {MAX_CACHE_KEY} bytes"
            )));
        }
        if !disk.layers.is_empty() && root.is_none() {
            return Err(invalid("a new disk can't have layers"));
        }
        if disk.layers.len() > MAX_LAYERS {
            return Err(invalid(&format!(
                "a disk can have at most {MAX_LAYERS} layers"
            )));
        }
        let geometry = match root {
            // A version has the geometry it was made with, which is checked
            // against the limits once it is read.
            Some(_) => Geometry {
                chunk_max: 0,
                chunk_count: 0,
            },
            None => new_geometry(disk, limits).map_err(|e| invalid(&e))?,
        };
        let store = match &disk.store {
            None => return Err(invalid("it needs a store")),
            Some(disk::Store::S3(s3)) => s3_store(s3).map_err(|e| invalid(&e))?,
            Some(disk::Store::Gcs(gcs)) => gcs_store(gcs).map_err(|e| invalid(&e))?,
            Some(disk::Store::Azure(azure)) => azure_store(azure).map_err(|e| invalid(&e))?,
            Some(disk::Store::Server(_)) if service.store_dir.is_none() => {
                return Err(no_store_dir());
            }
            Some(disk::Store::Server(server)) => {
                server_store(&server.name).map_err(|e| invalid(&e))?
            }
        };
        let mut layers = Vec::with_capacity(disk.layers.len());
        for (i, layer) in disk.layers.iter().enumerate() {
            let invalid = |message: &str| invalid(&format!("layer {i}: {message}"));
            let root = Hash::try_from(layer.root.as_slice())
                .map_err(|_| invalid("root must be 32 bytes"))?;
            if layer.cache_key.len() > MAX_CACHE_KEY {
                return Err(invalid(&format!(
                    "cache_key can have at most {MAX_CACHE_KEY} bytes"
                )));
            }
            let store = match &layer.store {
                None => return Err(invalid("it needs a store")),
                Some(disk_layer::Store::S3(s3)) => s3_store(s3).map_err(|e| invalid(&e))?,
                Some(disk_layer::Store::Gcs(gcs)) => gcs_store(gcs).map_err(|e| invalid(&e))?,
                Some(disk_layer::Store::Azure(azure)) => {
                    azure_store(azure).map_err(|e| invalid(&e))?
                }
                Some(disk_layer::Store::Server(_)) if service.store_dir.is_none() => {
                    return Err(no_store_dir());
                }
                Some(disk_layer::Store::Server(server)) => {
                    server_store(&server.name).map_err(|e| invalid(&e))?
                }
            };
            layers.push(LayerSpec {
                root,
                store,
                cache_key: layer.cache_key.clone(),
            });
        }
        specs.push(DiskSpec {
            path: path.clone(),
            root,
            read_only: disk.read_only,
            geometry,
            hot: disk.hot.clone(),
            cache_key: disk.cache_key.clone(),
            store,
            layers,
        });
    }
    Ok(specs)
}

/// A request's S3 store.
fn s3_store(s3: &proto::S3Store) -> Result<Store, String> {
    Ok(Store::Http("s3", Arc::new(s3_signer(s3)?)))
}

/// A request's Cloud Storage store.
fn gcs_store(gcs: &proto::GcsStore) -> Result<Store, String> {
    Ok(Store::Http("gcs", Arc::new(gcs_signer(gcs)?)))
}

/// A request's Azure Blob Storage store.
fn azure_store(azure: &proto::AzureStore) -> Result<Store, String> {
    Ok(Store::Http("azure", Arc::new(azure_signer(azure)?)))
}

/// A request's store on the server, by its name.
fn server_store(name: &str) -> Result<Store, String> {
    let plain = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !plain {
        return Err("the server store's name must be 1 to 64 of [A-Za-z0-9_-]".to_string());
    }
    Ok(Store::Server(name.to_string()))
}

/// The geometry of the new disk a request asks for.
fn new_geometry(disk: &proto::Disk, limits: &DiskLimits) -> Result<Geometry, String> {
    let chunk_bytes = match disk.chunk_bytes {
        0 => DEFAULT_CHUNK_BYTES,
        bytes => bytes,
    };
    if !(MIN_CHUNK_BYTES..=MAX_CHUNK_BYTES).contains(&chunk_bytes)
        || !chunk_bytes.is_multiple_of(CHUNK_ALIGN)
    {
        return Err(format!(
            "chunk_bytes must be a multiple of {CHUNK_ALIGN} from {MIN_CHUNK_BYTES} to \
             {MAX_CHUNK_BYTES}"
        ));
    }
    let size = match disk.size_bytes {
        0 => limits.default_bytes.min(limits.max_bytes),
        bytes => bytes,
    };
    if size > limits.max_bytes {
        return Err(format!(
            "size_bytes is more than this server's largest disk, {} bytes \
             (--max-disk-bytes)",
            limits.max_bytes
        ));
    }
    let chunks = size.div_ceil(u64::from(chunk_bytes)).max(MIN_CHUNKS);
    let chunk_count = u32::try_from(chunks)
        .ok()
        .filter(|chunks| *chunks <= MAX_CHUNKS)
        .ok_or_else(|| {
            format!(
                "size_bytes is more than {MAX_CHUNKS} chunks of {chunk_bytes} bytes: a disk \
                 that large needs larger chunks (chunk_bytes)"
            )
        })?;
    Ok(Geometry {
        // Beside its bytes a chunk has one that names how they are encoded.
        chunk_max: chunk_bytes + 1,
        chunk_count,
    })
}

/// Refuse a request's store (`s3`, `gcs`, `azure`) that leaves one of these
/// fields empty.
fn required(store: &str, fields: &[(&str, &String)]) -> Result<(), String> {
    match fields.iter().find(|(_, value)| value.is_empty()) {
        Some((field, _)) => Err(format!("{store}.{field} is required")),
        None => Ok(()),
    }
}

/// The signer for a request's S3 store.
fn s3_signer(s3: &proto::S3Store) -> Result<S3Signer, String> {
    required(
        "s3",
        &[
            ("endpoint", &s3.endpoint),
            ("region", &s3.region),
            ("bucket", &s3.bucket),
            ("access_key_id", &s3.access_key_id),
            ("secret_access_key", &s3.secret_access_key),
        ],
    )?;
    S3Signer::new(S3Config {
        endpoint: s3.endpoint.clone(),
        region: s3.region.clone(),
        bucket: s3.bucket.clone(),
        prefix: s3.prefix.clone(),
        access_key_id: s3.access_key_id.clone(),
        secret_access_key: s3.secret_access_key.clone(),
        session_token: (!s3.session_token.is_empty()).then(|| s3.session_token.clone()),
        path_style: s3.path_style,
        expires: S3_EXPIRES,
        // Not every store that speaks S3 knows the checksum header, and
        // signing for it protects nothing from whoever holds the
        // credentials, as the server does here.
        bind_content: false,
    })
    .map_err(|_| "s3.endpoint must be the service's URL, http or https, without a path".to_string())
}

/// The signer for a request's Cloud Storage store.
fn gcs_signer(gcs: &proto::GcsStore) -> Result<GcsSigner, String> {
    required(
        "gcs",
        &[("bucket", &gcs.bucket), ("access_token", &gcs.access_token)],
    )?;
    let endpoint = match gcs.endpoint.as_str() {
        "" => GCS_ENDPOINT,
        endpoint => endpoint,
    };
    GcsSigner::new(GcsConfig {
        endpoint: endpoint.to_string(),
        bucket: gcs.bucket.clone(),
        prefix: gcs.prefix.clone(),
        access_token: gcs.access_token.clone(),
    })
    .map_err(refused)
}

/// The signer for a request's Azure Blob Storage store.
fn azure_signer(azure: &proto::AzureStore) -> Result<AzureSigner, String> {
    required(
        "azure",
        &[
            ("endpoint", &azure.endpoint),
            ("container", &azure.container),
            ("sas_token", &azure.sas_token),
        ],
    )?;
    AzureSigner::new(AzureConfig {
        endpoint: azure.endpoint.clone(),
        container: azure.container.clone(),
        prefix: azure.prefix.clone(),
        sas_token: azure.sas_token.clone(),
    })
    .map_err(refused)
}

/// Why a store's signer refused what it was given, as it says it: which
/// part, and never the credential.
fn refused(error: ObjectError) -> String {
    match error {
        ObjectError::Failed(reason) => reason,
        other => other.to_string(),
    }
}

// ============================================================================
// A run's disks
// ============================================================================

/// Where a run's disk is.
enum State {
    /// Not opened, or given up on.
    Closed,
    /// Its filesystem is mounted on it.
    Mounted {
        mount: GuestFsMount,
        /// The disk, which the mount shares until it ends.
        chunks: Arc<Mutex<Chunks>>,
    },
    /// It could not be opened, and why.
    Failed(String),
}

/// A run's disks: opened before its code starts, finished after.
pub struct Disks {
    service: Arc<DiskService>,
    disks: Vec<(DiskSpec, State)>,
}

impl std::fmt::Debug for Disks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let specs: Vec<&DiskSpec> = self.disks.iter().map(|(spec, _)| spec).collect();
        f.debug_struct("Disks").field("disks", &specs).finish()
    }
}

/// Why a disk failed, for the client: an error from the disk's own
/// layers, none of which quote a path, a URL or anything a chunk holds.
fn vfs_reason(error: VfsError) -> String {
    match error {
        VfsError::Storage(reason) | VfsError::Io(reason) => reason,
        other => other.to_string(),
    }
}

impl Disks {
    /// The disks of a request (already [`check`]ed).
    #[must_use]
    pub fn new(specs: Vec<DiskSpec>, service: Arc<DiskService>) -> Self {
        Self {
            service,
            disks: specs
                .into_iter()
                .map(|spec| (spec, State::Closed))
                .collect(),
        }
    }

    /// Open every disk and start its filesystem, and return what the
    /// sandbox mounts: one volume each, whose descriptors are routed to the
    /// disk's filesystem.
    ///
    /// # Errors
    ///
    /// Which disk could not be opened, and why, for the client. The run
    /// can't start; [`finish`](Self::finish) still reports on each disk.
    pub async fn open(&mut self) -> Result<Vec<VolumeMount>, String> {
        let started = Instant::now();
        let service = &self.service;
        let opening = self.disks.iter().map(|(spec, _)| async move {
            let opened = tokio::time::timeout(service.limits.timeout, open(service, spec))
                .await
                .unwrap_or_else(|_| Err("it took too long to open".to_string()));
            let result = if opened.is_ok() { "ok" } else { "error" };
            metrics::counter!(
                "eryx_disk_opens_total",
                "store" => spec.store.label(),
                "result" => result,
            )
            .increment(1);
            opened
        });
        let opened = futures::future::join_all(opening).await;
        metrics::histogram!("eryx_disk_open_duration_seconds")
            .record(started.elapsed().as_secs_f64());

        let mut mounts = Vec::with_capacity(opened.len());
        let mut failed = None;
        for ((spec, state), opened) in self.disks.iter_mut().zip(opened) {
            match opened {
                Ok((mount, chunks)) => {
                    // The mount is read-only if the disk is, and says so.
                    mounts.push(VolumeMount::guest_fs(spec.path.clone(), mount.clone()));
                    *state = State::Mounted { mount, chunks };
                }
                Err(reason) => {
                    tracing::warn!(disk = %spec.path, %reason, "a disk could not be opened");
                    failed.get_or_insert_with(|| {
                        format!("disk {} could not be opened: {reason}", spec.path)
                    });
                    *state = State::Failed(reason);
                }
            }
        }
        match failed {
            None => Ok(mounts),
            Some(failed) => {
                // No code will run: the disks that did open are left as
                // they were.
                self.abandon().await;
                Err(failed)
            }
        }
    }

    /// Stop every disk's filesystem without storing anything. A disk
    /// that failed to open stays failed, for [`finish`](Self::finish) to
    /// report.
    async fn abandon(&mut self) {
        for (_, state) in &mut self.disks {
            if let State::Mounted { mount, .. } = state {
                mount.abandon().await;
                *state = State::Closed;
            }
        }
    }

    /// Stop every disk's filesystem and, with `store`, store what the run
    /// changed. Returns what each disk is left as, in the request's
    /// order: a result whose `error` is set means the run's changes to that
    /// disk are lost.
    ///
    /// Without `store` (the run was suspended, or never started) nothing is
    /// stored and every disk stays at the version it was opened from.
    pub async fn finish(mut self, store: bool) -> Vec<DiskResult> {
        let started = Instant::now();
        let service = &self.service;
        let finishing = std::mem::take(&mut self.disks)
            .into_iter()
            .map(|(spec, state)| finish(service, spec, state, store));
        let results = futures::future::join_all(finishing).await;
        if store {
            metrics::histogram!("eryx_disk_store_duration_seconds")
                .record(started.elapsed().as_secs_f64());
        }
        results
    }
}

/// The objects in `store`.
fn objects_in(service: &DiskService, store: &Store) -> Result<Arc<dyn ObjectStore>, String> {
    match store {
        Store::Http(_, signer) => Ok(Arc::new(
            HttpObjects::new(service.client.clone(), Arc::clone(signer))
                .with_max_object_bytes(MAX_OBJECT_BYTES),
        )),
        Store::Server(name) => {
            // `check` refuses a server store on a server without the
            // directory.
            let Some(dir) = &service.store_dir else {
                return Err("this server keeps no disks itself".to_string());
            };
            let objects = DirObjects::new(dir.join(name))
                .map_err(|e| format!("the server's store could not be opened: {}", e.kind()))?;
            Ok(Arc::new(objects))
        }
    }
}

/// The server's cache, as the requests with `key` see it; none without a
/// key.
fn cache(service: &DiskService, key: &str) -> Option<Arc<Cache>> {
    match (&service.cache, key.is_empty()) {
        (Some(cache), false) => Some(Arc::new(cache.scope(key.as_bytes()))),
        _ => None,
    }
}

/// Open one disk and mount its filesystem on it.
async fn open(
    service: &DiskService,
    spec: &DiskSpec,
) -> Result<(GuestFsMount, Arc<Mutex<Chunks>>), String> {
    let limits = &service.limits;
    let objects = objects_in(service, &spec.store)?;
    let mut layers = Vec::with_capacity(spec.layers.len());
    for layer in &spec.layers {
        layers.push(Layer {
            objects: objects_in(service, &layer.store)?,
            root: layer.root,
            cache: cache(service, &layer.cache_key),
        });
    }
    let options = DiskOptions {
        read_only: spec.read_only,
        cache: cache(service, &spec.cache_key),
        layers,
        stage_bytes: limits.stage_bytes,
        hot: spec.hot.clone(),
        // A version brings its own geometry, which is as much the store's
        // word as the client's: it is held to what a new disk is.
        max_geometry: Some(Geometry {
            chunk_max: MAX_CHUNK_BYTES + 1,
            chunk_count: MAX_CHUNKS,
        }),
        // And every version it opens, its own and each layer's, to the
        // operator's limit on a disk's size, before more than the version's
        // root is fetched: a layer's list of chunks is held in memory for
        // the run, as the disk's own is. eryx-disk counts all of a chunk's
        // bytes, and the size below doesn't count the one the filesystem
        // keeps for a chunk's encoding, so allow one a chunk; the disk's
        // own size is held to the exact limit below.
        max_bytes: Some(limits.max_bytes.saturating_add(u64::from(MAX_CHUNKS))),
        ..DiskOptions::default()
    };
    // The operator's limit on a disk's size, in what a disk's chunks hold
    // for its files.
    let bytes = |geometry: Geometry| {
        u64::from(geometry.chunk_count) * u64::from(geometry.chunk_max.saturating_sub(1))
    };
    let too_large = |geometry: Geometry| {
        format!(
            "the disk is larger than this server takes: {} chunks of {} bytes \
             (--max-disk-bytes)",
            geometry.chunk_count,
            geometry.chunk_max.saturating_sub(1)
        )
    };
    let chunks = match spec.root {
        Some(root) => Chunks::open(objects, root, options)
            .await
            .map_err(|e| match e {
                // Refused on its root (the disk's, or a layer's), before more
                // of it was fetched.
                DiskError::TooLarge(geometry) if bytes(geometry) > limits.max_bytes => {
                    too_large(geometry)
                }
                e => e.to_string(),
            })?,
        None => Chunks::create(objects, spec.geometry, options),
    };
    // And exactly, on the disk's own size.
    let geometry = chunks.geometry();
    if bytes(geometry) > limits.max_bytes {
        return Err(too_large(geometry));
    }
    let mount = GuestFsOptions {
        read_only: spec.read_only,
        format: spec.root.is_none(),
        max_memory: limits.max_memory_bytes,
        // Storing a run's changes is one call, which waits for every
        // upload: it may take as long as the disk may.
        call_timeout: limits.timeout + CALL_SLACK,
    };
    let chunks = Arc::new(Mutex::new(chunks));
    GuestFsMount::mount(&service.fs, Arc::clone(&chunks), mount)
        .await
        .map(|mount| (mount, chunks))
        .map_err(vfs_reason)
}

/// The disk, once the mount that shared it has ended.
fn released(chunks: Arc<Mutex<Chunks>>) -> Option<Chunks> {
    Arc::try_unwrap(chunks).ok().map(Mutex::into_inner)
}

/// Stop one disk's filesystem, store what the run changed if `store`, and
/// say what the disk is left as.
async fn finish(service: &DiskService, spec: DiskSpec, state: State, store: bool) -> DiskResult {
    let label = spec.store.label();
    let (path, base) = (spec.path, spec.root);
    // The disk as the run found it: nothing of the run's is in it.
    let unchanged = |error: String, outcome: Option<Outcome>, usage: Option<GuestFsUsage>| {
        let (hot, stats) = match outcome {
            Some(outcome) => {
                let stats = stats(&outcome, usage);
                (outcome.hot, Some(stats))
            }
            None => (Vec::new(), None),
        };
        DiskResult {
            path: path.clone(),
            root: base.map(|root| root.to_vec()).unwrap_or_default(),
            changed: false,
            error,
            hot,
            stats,
        }
    };
    let (mount, chunks) = match state {
        State::Closed => return unchanged(String::new(), None, None),
        State::Failed(reason) => {
            return unchanged(
                format!("the disk could not be opened: {reason}"),
                None,
                None,
            );
        }
        State::Mounted { mount, chunks } => (mount, chunks),
    };
    if !store {
        mount.abandon().await;
        let outcome = released(chunks).map(Chunks::abandon);
        return unchanged(String::new(), outcome, None);
    }

    // What became of the disk: what the run did with it, how full its
    // filesystem says it is, and why its changes weren't stored, if not.
    let stored = tokio::time::timeout(service.limits.timeout, async {
        let usage = mount.usage().await.ok();
        let unmounted = match mount.unmount().await {
            Ok(unmounted) => unmounted,
            Err(e) => return (None, usage, Some(vfs_reason(e))),
        };
        metrics::histogram!("eryx_disk_fs_memory_bytes").record(unmounted.memory_peak as f64);
        // The mount has ended: the disk is this run's alone again.
        let Some(chunks) = released(chunks) else {
            return (None, usage, Some("the disk is still in use".to_string()));
        };
        if let Err(e) = unmounted.synced {
            // What the filesystem held never all reached the disk, so
            // there is no state to make a version of. The filesystem only
            // knows that the disk failed it; the disk knows how.
            let outcome = chunks.abandon();
            let reason = outcome.failure.clone().unwrap_or_else(|| vfs_reason(e));
            return (Some(outcome), usage, Some(reason));
        }
        match chunks.finish().await {
            Ok(outcome) => (Some(outcome), usage, None),
            Err(e) => (None, usage, Some(e.to_string())),
        }
    })
    .await
    .unwrap_or_else(|_| (None, None, Some("they took too long to store".to_string())));
    match stored {
        (Some(outcome), usage, None) => {
            record(label, &outcome);
            if let Some(failure) = &outcome.failure {
                // The code was told (its read failed); the operator wasn't.
                tracing::warn!(
                    disk = %path,
                    failed_fetches = outcome.stats.failed_gets,
                    first = %failure,
                    "a disk's store failed requests during the run"
                );
            }
            let stats = stats(&outcome, usage);
            DiskResult {
                path: path.clone(),
                root: outcome
                    .root
                    .or(base)
                    .map(|root| root.to_vec())
                    .unwrap_or_default(),
                changed: outcome.root.is_some(),
                error: String::new(),
                hot: outcome.hot,
                stats: Some(stats),
            }
        }
        (outcome, usage, reason) => {
            let reason = reason.unwrap_or_else(|| "the disk was lost".to_string());
            tracing::warn!(disk = %path, %reason, "a disk's changes could not be stored");
            metrics::counter!("eryx_disk_store_failures_total", "store" => label).increment(1);
            if let Some(outcome) = &outcome {
                record(label, outcome);
            }
            unchanged(
                format!("the disk's changes could not be stored: {reason}"),
                outcome,
                usage,
            )
        }
    }
}

/// What a run did with a disk, for the client.
fn stats(outcome: &Outcome, usage: Option<GuestFsUsage>) -> DiskStats {
    let stats = &outcome.stats;
    DiskStats {
        objects_fetched: stats.object_gets,
        bytes_fetched: stats.object_get_bytes,
        objects_stored: stats.object_puts,
        bytes_stored: stats.object_put_bytes,
        cache_hits: stats.cache_hits,
        chunks: stats.live_chunks,
        used_bytes: usage.map_or(0, |u| u.used_bytes),
        free_bytes: usage.map_or(0, |u| u.free_bytes),
        entries: usage.map_or(0, |u| u.entries),
    }
}

/// Count what a run asked of a disk's store.
fn record(store: &'static str, outcome: &Outcome) {
    let stats = &outcome.stats;
    for (op, objects, bytes) in [
        ("get", stats.object_gets, stats.object_get_bytes),
        ("put", stats.object_puts, stats.object_put_bytes),
    ] {
        metrics::counter!("eryx_disk_objects_total", "store" => store, "op" => op)
            .increment(objects);
        metrics::counter!("eryx_disk_object_bytes_total", "store" => store, "op" => op)
            .increment(bytes);
    }
    metrics::counter!("eryx_disk_cache_hits_total").increment(stats.cache_hits);
}

/// Register the disks' counters at zero (see
/// [`crate::metrics::register_zero`]).
pub(crate) fn register_zero() {
    for store in STORES {
        for result in ["ok", "error"] {
            metrics::counter!("eryx_disk_opens_total", "store" => store, "result" => result)
                .increment(0);
        }
        for op in ["get", "put"] {
            metrics::counter!("eryx_disk_objects_total", "store" => store, "op" => op).increment(0);
            metrics::counter!("eryx_disk_object_bytes_total", "store" => store, "op" => op)
                .increment(0);
        }
        metrics::counter!("eryx_disk_store_failures_total", "store" => store).increment(0);
    }
    metrics::counter!("eryx_disk_cache_hits_total").increment(0);
}
