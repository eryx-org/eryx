//! Directories whose files outlive a run (`ExecuteRequest.disks`).
//!
//! A disk is a numbered array of chunks of bytes, each kept in an object
//! store under its hash ([`eryx_disk`]). The filesystem that makes files of
//! them is a WebAssembly guest of its own ([`GuestFsStorage`]), so nothing
//! here sees a path or a file name from a disk: what this module handles
//! is what the *client* sent (where to mount, which version, where the
//! objects are) and hashes the server computed itself.
//!
//! A disk's objects are reached one of three ways, the client's choice:
//!
//! - URLs the client signs as they are needed: a [`DiskUrlRequest`] on the
//!   response stream, answered by a [`DiskUrlResponse`], as mounts ask for
//!   files. The server never has the store's credentials.
//! - S3 credentials the client sent, which the server signs with.
//! - A directory of the server's own (`--disk-store-dir`).
//!
//! A run [opens](Disks::open) its disks before its code starts and
//! [finishes](Disks::finish) them after: that stores what the code changed
//! and gives each disk's new root, which the client keeps for the next
//! run.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eryx::vfs::{VfsError, VfsStorage};
use eryx::{CancellationToken, VolumeMount};
use eryx_disk::{
    Access, Cache, Device as _, DirObjects, DiskOptions, Geometry, Hash, HttpObjects, ObjectError,
    ObjectRef, ObjectStore, Outcome, S3Config, S3Signer, SignedRequest, UrlSigner,
};
use eryx_vfs::{GuestFs, GuestFsOptions, GuestFsStorage, GuestFsUsage};
use futures::FutureExt as _;
use tokio::sync::{mpsc, oneshot};
use tonic::Status;
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::mounts::{MountRoots, inside};
use crate::proto::eryx::v1::{
    self as proto, DiskObject, DiskResult, DiskStats, DiskUrl, DiskUrlRequest, DiskUrlResponse,
    Mount, ServerMessage, disk, disk_url_request, disk_url_response, server_message,
};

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
/// Objects in one [`DiskUrlRequest`].
const SIGN_BATCH: usize = 256;
/// Chunk indexes a request may name as `hot`.
const MAX_HOT: usize = 1024;
/// Bytes a `cache_key` may have.
const MAX_CACHE_KEY: usize = 256;
/// Bytes a signed URL may have, and its headers together.
const MAX_URL: usize = 16 << 10;
/// How long the server's own S3 signatures stay valid: each is used at once.
const S3_EXPIRES: Duration = Duration::from_secs(15 * 60);
/// The longest one request to a store may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// What one call into a disk's filesystem may take beyond
/// [`DiskLimits::timeout`]: enough that when a disk takes too long to
/// open or to store, it is that limit which is reported, and not a
/// filesystem stopped a moment earlier for the same reason.
const CALL_SLACK: Duration = Duration::from_secs(1);
/// Most of the client's words kept from a refusal to sign.
const MAX_REFUSAL: usize = 200;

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
    /// Longest the client may take to answer a [`DiskUrlRequest`].
    pub sign_timeout: Duration,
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
            sign_timeout: Duration::from_secs(30),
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
    /// # Errors
    ///
    /// If `fs` asks for more than a disk and the time, or the HTTP client
    /// the stores are reached with can't be made.
    pub fn new(fs: GuestFs) -> Result<Self, String> {
        // A disk's chunks are all a filesystem gets here. One that wants
        // more (WASI, say) would fail every mount: better to say so now.
        fs.runs_on::<Chunks>()
            .map_err(|e| format!("the filesystem guest can't run on a disk: {e:#}"))?;
        let client = http_client()?;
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

/// The HTTP client object stores are reached with.
///
/// # Errors
///
/// If it can't be made.
pub(crate) fn http_client() -> Result<reqwest::Client, String> {
    // reqwest is built without a TLS provider and makes no client until
    // the process has one.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    reqwest::Client::builder()
        // A signature is for one host: a redirect leads to a request that
        // isn't signed, and maybe somewhere the objects shouldn't go.
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|e| format!("the object stores' HTTP client: {e}"))
}

/// Where a disk's (or a plugin mount's) objects are.
pub(crate) enum Store {
    /// Behind URLs the client signs when asked.
    SignedUrls,
    /// In S3, signed for here.
    S3(Arc<S3Signer>),
    /// In the server's directory of this name.
    Server(String),
}

impl Store {
    /// The `store` label of the disks' metrics.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::SignedUrls => "signed_urls",
            Self::S3(_) => "s3",
            Self::Server(_) => "server",
        }
    }
}

/// The `store` label values of the disks' metrics.
const STORES: [&str; 3] = ["signed_urls", "s3", "server"];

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
}

impl std::fmt::Debug for DiskSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not the store: it may hold credentials.
        f.debug_struct("DiskSpec")
            .field("path", &self.path)
            .field("new", &self.root.is_none())
            .field("read_only", &self.read_only)
            .field("store", &self.store.label())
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
        let geometry = match root {
            // A version has the geometry it was made with, which is checked
            // against the limits once it is read.
            Some(_) => Geometry {
                chunk_max: 0,
                chunk_count: 0,
            },
            None => new_geometry(disk, limits).map_err(|e| invalid(&e))?,
        };
        let store = parse_store(
            disk.store.as_ref(),
            service.store_dir.is_some(),
            "disks",
            "disk",
            path,
        )?;
        specs.push(DiskSpec {
            path: path.clone(),
            root,
            read_only: disk.read_only,
            geometry,
            hot: disk.hot.clone(),
            cache_key: disk.cache_key.clone(),
            store,
        });
    }
    Ok(specs)
}

/// Where a request's disk or plugin mount at `path` keeps its objects, checked.
/// `what` names the request's field in errors, and `noun` one of its
/// entries.
///
/// # Errors
///
/// `INVALID_ARGUMENT` for a store that is missing or malformed, and
/// `FAILED_PRECONDITION` for a server store on a server without one.
pub(crate) fn parse_store(
    store: Option<&disk::Store>,
    has_store_dir: bool,
    what: &str,
    noun: &str,
    path: &str,
) -> Result<Store, Status> {
    let invalid =
        |message: &str| Status::invalid_argument(format!("{what}: {noun} {path:?}: {message}"));
    Ok(match store {
        None => return Err(invalid("it needs a store")),
        Some(disk::Store::SignedUrls(_)) => Store::SignedUrls,
        Some(disk::Store::S3(s3)) => Store::S3(Arc::new(s3_signer(s3).map_err(|e| invalid(&e))?)),
        Some(disk::Store::Server(server)) => {
            if !has_store_dir {
                return Err(Status::failed_precondition(format!(
                    "{what}: {noun} {path:?}: this server keeps no disks itself \
                     (see --disk-store-dir)"
                )));
            }
            let name = &server.name;
            let plain = (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            if !plain {
                return Err(invalid(
                    "the server store's name must be 1 to 64 of [A-Za-z0-9_-]",
                ));
            }
            Store::Server(name.clone())
        }
    })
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

/// The signer for a request's S3 store.
fn s3_signer(s3: &proto::S3Store) -> Result<S3Signer, String> {
    for (field, value) in [
        ("endpoint", &s3.endpoint),
        ("region", &s3.region),
        ("bucket", &s3.bucket),
        ("access_key_id", &s3.access_key_id),
        ("secret_access_key", &s3.secret_access_key),
    ] {
        if value.is_empty() {
            return Err(format!("s3.{field} is required"));
        }
    }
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

// ============================================================================
// URLs the client signs
// ============================================================================

type UrlAnswer = Result<Vec<DiskUrl>, String>;

/// A run's side of the stream for [`DiskUrlRequest`]s: what the disks
/// ask through, and what the stream's reader hands the client's answers to.
pub struct UrlRequests {
    requests: mpsc::WeakSender<ServerMessage>,
    closed: CancellationToken,
    pending: Mutex<HashMap<String, oneshot::Sender<UrlAnswer>>>,
    timeout: Duration,
}

impl std::fmt::Debug for UrlRequests {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UrlRequests").finish_non_exhaustive()
    }
}

/// A poisoned lock only means another task panicked; the map is still
/// consistent.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn refused(why: impl std::fmt::Display) -> ObjectError {
    ObjectError::Failed(format!("sign: {why}"))
}

impl UrlRequests {
    /// The requests of a run, asked on `requests` until `closed`, each
    /// answered within `timeout`.
    pub(crate) fn new(
        requests: mpsc::WeakSender<ServerMessage>,
        closed: CancellationToken,
        timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            requests,
            closed,
            pending: Mutex::default(),
            timeout,
        })
    }

    /// Whether the request `op_id` is waiting for its answer here.
    pub fn waiting_for(&self, op_id: &str) -> bool {
        lock(&self.pending).contains_key(op_id)
    }

    /// Take the client's answer to a request.
    pub fn reply(&self, response: DiskUrlResponse) {
        let Some(tx) = lock(&self.pending).remove(&response.op_id) else {
            tracing::debug!(op_id = %response.op_id, "disk_url_response for no pending request");
            return;
        };
        let answer = match response.result {
            Some(disk_url_response::Result::Urls(urls)) => Ok(urls.urls),
            Some(disk_url_response::Result::Error(error)) => {
                Err(error.chars().take(MAX_REFUSAL).collect())
            }
            None => Err("an empty disk_url_response".to_string()),
        };
        let _ = tx.send(answer);
    }

    /// When the run is done, requests still waiting for an answer fail.
    pub fn close(&self) {
        lock(&self.pending).clear();
    }

    /// Ask the client to sign `objects` of `disk` and wait for its
    /// answer: one request for each of them, in order.
    async fn sign(
        &self,
        disk: &str,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<SignedRequest>, ObjectError> {
        let mut signed = Vec::with_capacity(objects.len());
        for batch in objects.chunks(SIGN_BATCH) {
            signed.extend(self.sign_batch(disk, access, batch).await?);
        }
        Ok(signed)
    }

    async fn sign_batch(
        &self,
        disk: &str,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<SignedRequest>, ObjectError> {
        let gone = || refused("the client can no longer answer");
        let (method, label) = match access {
            Access::Get => (disk_url_request::Method::Get, "get"),
            Access::Put => (disk_url_request::Method::Put, "put"),
        };
        let span = tracing::info_span!(
            "disk_url_request",
            method = label,
            objects = objects.len(),
            otel.status_description = tracing::field::Empty,
        );
        let trace_context = {
            let cx = span.context();
            let mut fields = HashMap::new();
            opentelemetry::global::get_text_map_propagator(|propagator| {
                propagator.inject_context(&cx, &mut fields);
            });
            fields.remove("traceparent").unwrap_or_default()
        };
        let failed = span.clone();
        async move {
            if self.closed.is_cancelled() {
                return Err(gone());
            }
            let requests = self.requests.upgrade().ok_or_else(gone)?;
            let op_id = uuid::Uuid::new_v4().to_string();
            let (tx, rx) = oneshot::channel();
            lock(&self.pending).insert(op_id.clone(), tx);
            let message = ServerMessage {
                message: Some(server_message::Message::DiskUrlRequest(DiskUrlRequest {
                    op_id: op_id.clone(),
                    disk: disk.to_string(),
                    method: method.into(),
                    objects: objects
                        .iter()
                        .map(|object| DiskObject {
                            hash: object.hash.to_vec(),
                            size: object.len,
                        })
                        .collect(),
                    trace_context,
                })),
            };
            if requests.send(message).await.is_err() {
                lock(&self.pending).remove(&op_id);
                return Err(gone());
            }
            drop(requests);
            let sent = Instant::now();
            let answer = tokio::select! {
                answer = rx => answer.map_err(|_| gone())?,
                () = self.closed.cancelled() => return Err(gone()),
                () = tokio::time::sleep(self.timeout) => {
                    lock(&self.pending).remove(&op_id);
                    return Err(refused("the client took too long to answer"));
                }
            };
            metrics::histogram!("eryx_disk_url_request_duration_seconds", "method" => label)
                .record(sent.elapsed().as_secs_f64());
            let urls = answer.map_err(|why| refused(format_args!("the client refused: {why}")))?;
            if urls.len() != objects.len() {
                return Err(refused("the client's answer has the wrong number of URLs"));
            }
            urls.into_iter().map(signed_request).collect()
        }
        .inspect(move |answer| {
            if answer.is_err() {
                failed.record("otel.status_description", "disk url request failed");
            }
        })
        .instrument(span)
        .await
    }
}

/// The request a URL of the client's stands for, once it is known to be one
/// the server can make. Never quotes the URL: it is a credential.
fn signed_request(url: DiskUrl) -> Result<SignedRequest, ObjectError> {
    let bad = || refused("the client's answer has a URL that isn't an http or https one");
    let size = url.url.len()
        + url
            .headers
            .iter()
            .map(|h| h.name.len() + h.value.len())
            .sum::<usize>();
    if size > MAX_URL {
        return Err(refused("the client's answer has a URL that is too long"));
    }
    let parsed = url::Url::parse(&url.url).map_err(|_| bad())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(bad());
    }
    let mut headers = Vec::with_capacity(url.headers.len());
    for header in url.headers {
        let valid = http::HeaderName::from_bytes(header.name.as_bytes()).is_ok()
            && http::HeaderValue::from_str(&header.value).is_ok();
        if !valid {
            return Err(refused("the client's answer has a header that isn't one"));
        }
        headers.push((header.name, header.value));
    }
    Ok(SignedRequest {
        url: url.url,
        headers,
        // The client doesn't say; its URLs are asked for as they are needed
        // and used within the minute, or asked for again.
        valid_for: None,
    })
}

/// Signs for one disk by asking the client.
struct ClientSigner {
    urls: Arc<UrlRequests>,
    disk: String,
}

#[async_trait::async_trait]
impl UrlSigner for ClientSigner {
    async fn sign(
        &self,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<SignedRequest>, ObjectError> {
        self.urls.sign(&self.disk, access, objects).await
    }
}

// ============================================================================
// A run's disks
// ============================================================================

/// Where a run's disk is.
enum State {
    /// Not opened, or given up on.
    Closed,
    Mounted(Arc<GuestFsStorage<Chunks>>),
    /// It could not be opened, and why.
    Failed(String),
}

/// A run's disks: opened before its code starts, finished after.
pub struct Disks {
    service: Arc<DiskService>,
    urls: Arc<UrlRequests>,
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
    /// The disks of a request (already [`check`]ed). The URLs they need
    /// signed are asked for on `requests`, and fail at once after `closed`,
    /// when the client can no longer answer. The sender is weak, so the
    /// disks never keep the response stream open.
    #[must_use]
    pub fn new(
        specs: Vec<DiskSpec>,
        service: Arc<DiskService>,
        requests: mpsc::WeakSender<ServerMessage>,
        closed: CancellationToken,
    ) -> Self {
        let urls = UrlRequests::new(requests, closed, service.limits.sign_timeout);
        Self {
            service,
            urls,
            disks: specs
                .into_iter()
                .map(|spec| (spec, State::Closed))
                .collect(),
        }
    }

    /// What the stream's reader hands the client's [`DiskUrlResponse`]s
    /// to.
    #[must_use]
    pub fn urls(&self) -> Arc<UrlRequests> {
        Arc::clone(&self.urls)
    }

    /// Open every disk and start its filesystem, and return what the
    /// sandbox mounts: one storage volume each.
    ///
    /// # Errors
    ///
    /// Which disk could not be opened, and why, for the client. The run
    /// can't start; [`finish`](Self::finish) still reports on each disk.
    pub async fn open(&mut self) -> Result<Vec<VolumeMount>, String> {
        let started = Instant::now();
        let (service, urls) = (&self.service, &self.urls);
        let opening = self.disks.iter().map(|(spec, _)| async move {
            let opened = tokio::time::timeout(service.limits.timeout, open(service, urls, spec))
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
                Ok(storage) => {
                    let served: Arc<dyn VfsStorage> = Arc::clone(&storage) as _;
                    mounts.push(if spec.read_only {
                        VolumeMount::read_only_storage(spec.path.clone(), served)
                    } else {
                        VolumeMount::storage(spec.path.clone(), served)
                    });
                    *state = State::Mounted(storage);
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
            if let State::Mounted(storage) = state {
                let _ = storage.abandon().await;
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
        self.urls.close();
        if store {
            metrics::histogram!("eryx_disk_store_duration_seconds")
                .record(started.elapsed().as_secs_f64());
        }
        results
    }
}

impl Drop for Disks {
    fn drop(&mut self) {
        self.urls.close();
    }
}

/// Open one disk and start its filesystem.
async fn open(
    service: &DiskService,
    urls: &Arc<UrlRequests>,
    spec: &DiskSpec,
) -> Result<Arc<GuestFsStorage<Chunks>>, String> {
    let limits = &service.limits;
    let objects = object_store(
        &service.client,
        service.store_dir.as_deref(),
        urls,
        &spec.store,
        &spec.path,
    )?;
    let cache = match (&service.cache, spec.cache_key.is_empty()) {
        (Some(cache), false) => Some(Arc::new(cache.scope(spec.cache_key.as_bytes()))),
        _ => None,
    };
    let options = DiskOptions {
        read_only: spec.read_only,
        cache,
        stage_bytes: limits.stage_bytes,
        hot: spec.hot.clone(),
        // A version brings its own geometry, which is as much the store's
        // word as the client's: it is held to what a new disk is.
        max_geometry: Some(Geometry {
            chunk_max: MAX_CHUNK_BYTES + 1,
            chunk_count: MAX_CHUNKS,
        }),
        ..DiskOptions::default()
    };
    let chunks = match spec.root {
        Some(root) => Chunks::open(objects, root, options)
            .await
            .map_err(|e| e.to_string())?,
        None => Chunks::create(objects, spec.geometry, options),
    };
    // And to the operator's limit on a disk's size.
    let geometry = chunks.geometry();
    let bytes = u64::from(geometry.chunk_count) * u64::from(geometry.chunk_max.saturating_sub(1));
    if bytes > limits.max_bytes {
        return Err(format!(
            "the disk is larger than this server takes: {} chunks of {} bytes \
             (--max-disk-bytes)",
            geometry.chunk_count,
            geometry.chunk_max.saturating_sub(1)
        ));
    }
    let mount = GuestFsOptions {
        read_only: spec.read_only,
        format: spec.root.is_none(),
        max_memory: limits.max_memory_bytes,
        // Storing a run's changes is one call, which waits for every
        // upload: it may take as long as the disk may.
        call_timeout: limits.timeout + CALL_SLACK,
        ..GuestFsOptions::default()
    };
    GuestFsStorage::mount(&service.fs, chunks, spec.path.clone(), mount)
        .await
        .map(Arc::new)
        .map_err(vfs_reason)
}

/// The object store `store` names, for the disk or plugin mount at `path`:
/// its signed URLs are asked for on `urls`.
///
/// # Errors
///
/// If it is the server's own and can't be opened.
pub(crate) fn object_store(
    client: &reqwest::Client,
    store_dir: Option<&std::path::Path>,
    urls: &Arc<UrlRequests>,
    store: &Store,
    path: &str,
) -> Result<Arc<dyn ObjectStore>, String> {
    let http = |signer: Arc<dyn UrlSigner>| -> Arc<dyn ObjectStore> {
        Arc::new(HttpObjects::new(client.clone(), signer).with_max_object_bytes(MAX_OBJECT_BYTES))
    };
    Ok(match store {
        Store::SignedUrls => http(Arc::new(ClientSigner {
            urls: Arc::clone(urls),
            disk: path.to_string(),
        })),
        Store::S3(signer) => http(Arc::clone(signer) as _),
        Store::Server(name) => {
            // `check` refuses a server store on a server without the
            // directory.
            let Some(dir) = store_dir else {
                return Err("this server keeps no disks itself".to_string());
            };
            let objects = DirObjects::new(dir.join(name))
                .map_err(|e| format!("the server's store could not be opened: {}", e.kind()))?;
            Arc::new(objects)
        }
    })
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
    let storage = match state {
        State::Closed => return unchanged(String::new(), None, None),
        State::Failed(reason) => {
            return unchanged(
                format!("the disk could not be opened: {reason}"),
                None,
                None,
            );
        }
        State::Mounted(storage) => storage,
    };
    if !store {
        let outcome = storage.abandon().await.ok().map(Chunks::abandon);
        return unchanged(String::new(), outcome, None);
    }

    // What became of the disk: what the run did with it, how full its
    // filesystem says it is, and why its changes weren't stored, if not.
    let stored = tokio::time::timeout(service.limits.timeout, async {
        let usage = storage.usage().await.ok();
        let unmounted = match storage.unmount().await {
            Ok(unmounted) => unmounted,
            Err(e) => return (None, usage, Some(vfs_reason(e))),
        };
        metrics::histogram!("eryx_disk_fs_memory_bytes").record(unmounted.memory_peak as f64);
        if let Err(e) = unmounted.synced {
            // What the filesystem held never all reached the disk, so
            // there is no state to make a version of. The filesystem only
            // knows that the disk failed it; the disk knows how.
            let outcome = unmounted.backing.abandon();
            let reason = outcome.failure.clone().unwrap_or_else(|| vfs_reason(e));
            return (Some(outcome), usage, Some(reason));
        }
        match unmounted.backing.finish().await {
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
