//! Directories whose files outlive a run (`ExecuteRequest.volumes`).
//!
//! A volume is a numbered array of chunks of bytes, each kept in an object
//! store under its hash ([`eryx_volume`]). The filesystem that makes files of
//! them is a WebAssembly guest of its own ([`GuestFsStorage`]), so nothing
//! here sees a path or a file name from a volume: what this module handles
//! is what the *client* sent (where to mount, which version, where the
//! objects are) and hashes the server computed itself.
//!
//! A volume's objects are reached one of three ways, the client's choice:
//!
//! - URLs the client signs as they are needed: a [`VolumeUrlRequest`] on the
//!   response stream, answered by a [`VolumeUrlResponse`], as mounts ask for
//!   files. The server never has the store's credentials.
//! - S3 credentials the client sent, which the server signs with.
//! - A directory of the server's own (`--volume-store-dir`).
//!
//! A run [opens](Volumes::open) its volumes before its code starts and
//! [finishes](Volumes::finish) them after: that stores what the code changed
//! and gives each volume's new root, which the client keeps for the next
//! run.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eryx::vfs::{VfsError, VfsStorage};
use eryx::{CancellationToken, VolumeMount};
use eryx_vfs::{GuestFs, GuestFsOptions, GuestFsStorage, GuestFsUsage};
use eryx_volume::{
    Access, Cache, Device as _, DirObjects, Geometry, Hash, HttpObjects, ObjectError, ObjectRef,
    ObjectStore, Outcome, S3Config, S3Signer, SignedRequest, UrlSigner, VolumeOptions,
};
use futures::FutureExt as _;
use tokio::sync::{mpsc, oneshot};
use tonic::Status;
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::mounts::{MountRoots, inside};
use crate::proto::eryx::v1::{
    self as proto, Mount, ServerMessage, VolumeObject, VolumeResult, VolumeStats, VolumeUrl,
    VolumeUrlRequest, VolumeUrlResponse, server_message, volume, volume_url_request,
    volume_url_response,
};

/// One run's view of a volume: the chunks, as `eryx_volume` keeps them.
type Chunks = eryx_volume::Volume;

/// The smallest chunk a new volume may have, in bytes.
pub const MIN_CHUNK_BYTES: u32 = 64 << 10;
/// The largest chunk a volume may have, in bytes. A volume holds some tens
/// of chunks in memory at once (those being fetched, and those being
/// stored), so this bounds what one costs the host.
pub const MAX_CHUNK_BYTES: u32 = 4 << 20;
/// The chunk size of a new volume whose request names none.
pub const DEFAULT_CHUNK_BYTES: u32 = 1 << 20;
/// What a chunk's size is a multiple of: the filesystem's page.
const CHUNK_ALIGN: u32 = 4096;
/// The fewest chunks the filesystem can work with.
const MIN_CHUNKS: u64 = 16;
/// The most chunks a volume may have. The server holds the list of a mounted
/// volume's chunks in memory, 32 bytes each and a few copies of it, so this
/// bounds what a volume that is full costs: some hundred megabytes.
pub const MAX_CHUNKS: u32 = 1 << 20;
/// The largest object the server reads: a chunk and the byte naming its
/// encoding, which is more than any manifest object a volume within
/// [`VolumeLimits::max_bytes`] has.
const MAX_OBJECT_BYTES: usize = MAX_CHUNK_BYTES as usize + 1;
/// Objects in one [`VolumeUrlRequest`].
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
/// What one call into a volume's filesystem may take beyond
/// [`VolumeLimits::timeout`]: enough that when a volume takes too long to
/// open or to store, it is that limit which is reported, and not a
/// filesystem stopped a moment earlier for the same reason.
const CALL_SLACK: Duration = Duration::from_secs(1);
/// Most of the client's words kept from a refusal to sign.
const MAX_REFUSAL: usize = 200;

/// Operator-set limits on a request's volumes (the `--volume-*` and
/// `--max-volume*` flags). Not client-controllable: they bound what a volume
/// costs the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeLimits {
    /// Volumes one request may have. Zero refuses them all.
    pub max_volumes: usize,
    /// The largest volume a request may make or open, in bytes.
    pub max_bytes: u64,
    /// The size of a new volume whose request names none, in bytes.
    pub default_bytes: u64,
    /// Most memory one volume's filesystem may use while it is mounted.
    pub max_memory_bytes: usize,
    /// Bytes of written chunks one volume holds in memory before the oldest
    /// are stored.
    pub stage_bytes: usize,
    /// Longest a run's volumes may take to open before its code starts, and
    /// to store their changes after it.
    pub timeout: Duration,
    /// Longest the client may take to answer a [`VolumeUrlRequest`].
    pub sign_timeout: Duration,
}

impl Default for VolumeLimits {
    fn default() -> Self {
        Self {
            max_volumes: 4,
            max_bytes: 1 << 40,
            default_bytes: 64 << 30,
            max_memory_bytes: 512 << 20,
            stage_bytes: 64 << 20,
            timeout: Duration::from_secs(300),
            sign_timeout: Duration::from_secs(30),
        }
    }
}

/// What a server needs to serve volumes: the filesystem guest, and how it
/// reaches their stores.
#[derive(Debug)]
pub struct VolumeService {
    fs: GuestFs,
    client: reqwest::Client,
    cache: Option<Cache>,
    store_dir: Option<PathBuf>,
    limits: VolumeLimits,
}

impl VolumeService {
    /// Volumes whose filesystem is the guest `fs`, with the default limits,
    /// no cache and no store of the server's own.
    ///
    /// # Errors
    ///
    /// If `fs` asks for more than a volume and the time, or the HTTP client
    /// the stores are reached with can't be made.
    pub fn new(fs: GuestFs) -> Result<Self, String> {
        // A volume's chunks are all a filesystem gets here. One that wants
        // more (WASI, say) would fail every mount: better to say so now.
        fs.runs_on::<Chunks>()
            .map_err(|e| format!("the filesystem guest can't run on a volume: {e:#}"))?;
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
            .map_err(|e| format!("the volumes' HTTP client: {e}"))?;
        Ok(Self {
            fs,
            client,
            cache: None,
            store_dir: None,
            limits: VolumeLimits::default(),
        })
    }

    /// Set the limits on each request's volumes.
    #[must_use]
    pub fn with_limits(mut self, limits: VolumeLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Keep chunks of volumes whose requests give a `cache_key` in `cache`,
    /// between runs.
    #[must_use]
    pub fn with_cache(mut self, cache: Cache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Serve `Volume.server` stores from directories under `dir`.
    #[must_use]
    pub fn with_store_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.store_dir = Some(dir.into());
        self
    }

    /// The limits on each request's volumes.
    #[must_use]
    pub fn limits(&self) -> &VolumeLimits {
        &self.limits
    }
}

/// Where a volume's objects are.
enum Store {
    /// Behind URLs the client signs when asked.
    SignedUrls,
    /// In S3, signed for here.
    S3(Arc<S3Signer>),
    /// In the server's directory of this name.
    Server(String),
}

impl Store {
    /// The `store` label of the volumes' metrics.
    fn label(&self) -> &'static str {
        match self {
            Self::SignedUrls => "signed_urls",
            Self::S3(_) => "s3",
            Self::Server(_) => "server",
        }
    }
}

/// The `store` label values of the volumes' metrics.
const STORES: [&str; 3] = ["signed_urls", "s3", "server"];

/// A request's volume, checked.
pub struct VolumeSpec {
    path: String,
    root: Option<Hash>,
    read_only: bool,
    /// The geometry to make it with, if it is new.
    geometry: Geometry,
    hot: Vec<u32>,
    cache_key: String,
    store: Store,
}

impl std::fmt::Debug for VolumeSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not the store: it may hold credentials.
        f.debug_struct("VolumeSpec")
            .field("path", &self.path)
            .field("new", &self.root.is_none())
            .field("read_only", &self.read_only)
            .field("store", &self.store.label())
            .finish_non_exhaustive()
    }
}

/// Check a request's volumes against its `mounts`, the `roots` both may go
/// under and the server's limits.
///
/// # Errors
///
/// `FAILED_PRECONDITION` if this server can't serve them (it has no volume
/// filesystem, or no store of its own for a `server` store), and
/// `INVALID_ARGUMENT` for what is wrong with the request.
pub fn check(
    volumes: &[proto::Volume],
    mounts: &[Mount],
    roots: &MountRoots,
    service: Option<&VolumeService>,
) -> Result<Vec<VolumeSpec>, Status> {
    if volumes.is_empty() {
        return Ok(Vec::new());
    }
    let Some(service) = service else {
        return Err(Status::failed_precondition(
            "volumes: this server has no volume filesystem (see --volume-fs)",
        ));
    };
    let limits = &service.limits;
    let invalid = |message: String| Status::invalid_argument(format!("volumes: {message}"));
    if volumes.len() > limits.max_volumes {
        return Err(invalid(format!(
            "a request can have at most {} volumes",
            limits.max_volumes
        )));
    }
    let mut specs: Vec<VolumeSpec> = Vec::with_capacity(volumes.len());
    for volume in volumes {
        let path = &volume.path;
        if !roots.allow(path) {
            return Err(invalid(format!("volume path {path:?} must be {roots}")));
        }
        let other = mounts
            .iter()
            .map(|m| &m.path)
            .chain(specs.iter().map(|s| &s.path))
            .find(|other| inside(path, other) || inside(other, path));
        if let Some(other) = other {
            return Err(invalid(format!("paths {other:?} and {path:?} overlap")));
        }
        let invalid = |message: &str| invalid(format!("volume {path:?}: {message}"));
        let root = match volume.root.len() {
            0 => None,
            _ => Some(
                Hash::try_from(volume.root.as_slice())
                    .map_err(|_| invalid("root must be 32 bytes, or empty for a new volume"))?,
            ),
        };
        if volume.read_only && root.is_none() {
            return Err(invalid("a new volume can't be read-only"));
        }
        if volume.hot.len() > MAX_HOT {
            return Err(invalid(&format!("hot can have at most {MAX_HOT} indexes")));
        }
        if volume.cache_key.len() > MAX_CACHE_KEY {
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
            None => new_geometry(volume, limits).map_err(|e| invalid(&e))?,
        };
        let store = match &volume.store {
            None => return Err(invalid("it needs a store")),
            Some(volume::Store::SignedUrls(_)) => Store::SignedUrls,
            Some(volume::Store::S3(s3)) => {
                Store::S3(Arc::new(s3_signer(s3).map_err(|e| invalid(&e))?))
            }
            Some(volume::Store::Server(server)) => {
                if service.store_dir.is_none() {
                    return Err(Status::failed_precondition(format!(
                        "volumes: volume {path:?}: this server keeps no volumes itself \
                         (see --volume-store-dir)"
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
        };
        specs.push(VolumeSpec {
            path: path.clone(),
            root,
            read_only: volume.read_only,
            geometry,
            hot: volume.hot.clone(),
            cache_key: volume.cache_key.clone(),
            store,
        });
    }
    Ok(specs)
}

/// The geometry of the new volume a request asks for.
fn new_geometry(volume: &proto::Volume, limits: &VolumeLimits) -> Result<Geometry, String> {
    let chunk_bytes = match volume.chunk_bytes {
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
    let size = match volume.size_bytes {
        0 => limits.default_bytes.min(limits.max_bytes),
        bytes => bytes,
    };
    if size > limits.max_bytes {
        return Err(format!(
            "size_bytes is more than this server's largest volume, {} bytes \
             (--max-volume-bytes)",
            limits.max_bytes
        ));
    }
    let chunks = size.div_ceil(u64::from(chunk_bytes)).max(MIN_CHUNKS);
    let chunk_count = u32::try_from(chunks)
        .ok()
        .filter(|chunks| *chunks <= MAX_CHUNKS)
        .ok_or_else(|| {
            format!(
                "size_bytes is more than {MAX_CHUNKS} chunks of {chunk_bytes} bytes: a volume \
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

type UrlAnswer = Result<Vec<VolumeUrl>, String>;

/// A run's side of the stream for [`VolumeUrlRequest`]s: what the volumes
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
    /// Take the client's answer to a request.
    pub fn reply(&self, response: VolumeUrlResponse) {
        let Some(tx) = lock(&self.pending).remove(&response.op_id) else {
            tracing::debug!(op_id = %response.op_id, "volume_url_response for no pending request");
            return;
        };
        let answer = match response.result {
            Some(volume_url_response::Result::Urls(urls)) => Ok(urls.urls),
            Some(volume_url_response::Result::Error(error)) => {
                Err(error.chars().take(MAX_REFUSAL).collect())
            }
            None => Err("an empty volume_url_response".to_string()),
        };
        let _ = tx.send(answer);
    }

    /// When the run is done, requests still waiting for an answer fail.
    pub fn close(&self) {
        lock(&self.pending).clear();
    }

    /// Ask the client to sign `objects` of `volume` and wait for its
    /// answer: one request for each of them, in order.
    async fn sign(
        &self,
        volume: &str,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<SignedRequest>, ObjectError> {
        let mut signed = Vec::with_capacity(objects.len());
        for batch in objects.chunks(SIGN_BATCH) {
            signed.extend(self.sign_batch(volume, access, batch).await?);
        }
        Ok(signed)
    }

    async fn sign_batch(
        &self,
        volume: &str,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<SignedRequest>, ObjectError> {
        let gone = || refused("the client can no longer answer");
        let (method, label) = match access {
            Access::Get => (volume_url_request::Method::Get, "get"),
            Access::Put => (volume_url_request::Method::Put, "put"),
        };
        let span = tracing::info_span!(
            "volume_url_request",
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
                message: Some(server_message::Message::VolumeUrlRequest(
                    VolumeUrlRequest {
                        op_id: op_id.clone(),
                        volume: volume.to_string(),
                        method: method.into(),
                        objects: objects
                            .iter()
                            .map(|object| VolumeObject {
                                hash: object.hash.to_vec(),
                                size: object.len,
                            })
                            .collect(),
                        trace_context,
                    },
                )),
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
            metrics::histogram!("eryx_volume_url_request_duration_seconds", "method" => label)
                .record(sent.elapsed().as_secs_f64());
            let urls = answer.map_err(|why| refused(format_args!("the client refused: {why}")))?;
            if urls.len() != objects.len() {
                return Err(refused("the client's answer has the wrong number of URLs"));
            }
            urls.into_iter().map(signed_request).collect()
        }
        .inspect(move |answer| {
            if answer.is_err() {
                failed.record("otel.status_description", "volume url request failed");
            }
        })
        .instrument(span)
        .await
    }
}

/// The request a URL of the client's stands for, once it is known to be one
/// the server can make. Never quotes the URL: it is a credential.
fn signed_request(url: VolumeUrl) -> Result<SignedRequest, ObjectError> {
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

/// Signs for one volume by asking the client.
struct ClientSigner {
    urls: Arc<UrlRequests>,
    volume: String,
}

#[async_trait::async_trait]
impl UrlSigner for ClientSigner {
    async fn sign(
        &self,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<SignedRequest>, ObjectError> {
        self.urls.sign(&self.volume, access, objects).await
    }
}

// ============================================================================
// A run's volumes
// ============================================================================

/// Where a run's volume is.
enum State {
    /// Not opened, or given up on.
    Closed,
    Mounted(Arc<GuestFsStorage<Chunks>>),
    /// It could not be opened, and why.
    Failed(String),
}

/// A run's volumes: opened before its code starts, finished after.
pub struct Volumes {
    service: Arc<VolumeService>,
    urls: Arc<UrlRequests>,
    volumes: Vec<(VolumeSpec, State)>,
}

impl std::fmt::Debug for Volumes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let specs: Vec<&VolumeSpec> = self.volumes.iter().map(|(spec, _)| spec).collect();
        f.debug_struct("Volumes").field("volumes", &specs).finish()
    }
}

/// Why a volume failed, for the client: an error from the volume's own
/// layers, none of which quote a path, a URL or anything a chunk holds.
fn vfs_reason(error: VfsError) -> String {
    match error {
        VfsError::Storage(reason) | VfsError::Io(reason) => reason,
        other => other.to_string(),
    }
}

impl Volumes {
    /// The volumes of a request (already [`check`]ed). The URLs they need
    /// signed are asked for on `requests`, and fail at once after `closed`,
    /// when the client can no longer answer. The sender is weak, so the
    /// volumes never keep the response stream open.
    #[must_use]
    pub fn new(
        specs: Vec<VolumeSpec>,
        service: Arc<VolumeService>,
        requests: mpsc::WeakSender<ServerMessage>,
        closed: CancellationToken,
    ) -> Self {
        let urls = Arc::new(UrlRequests {
            requests,
            closed,
            pending: Mutex::default(),
            timeout: service.limits.sign_timeout,
        });
        Self {
            service,
            urls,
            volumes: specs
                .into_iter()
                .map(|spec| (spec, State::Closed))
                .collect(),
        }
    }

    /// What the stream's reader hands the client's [`VolumeUrlResponse`]s
    /// to.
    #[must_use]
    pub fn urls(&self) -> Arc<UrlRequests> {
        Arc::clone(&self.urls)
    }

    /// Open every volume and start its filesystem, and return what the
    /// sandbox mounts: one storage volume each.
    ///
    /// # Errors
    ///
    /// Which volume could not be opened, and why, for the client. The run
    /// can't start; [`finish`](Self::finish) still reports on each volume.
    pub async fn open(&mut self) -> Result<Vec<VolumeMount>, String> {
        let started = Instant::now();
        let (service, urls) = (&self.service, &self.urls);
        let opening = self.volumes.iter().map(|(spec, _)| async move {
            let opened = tokio::time::timeout(service.limits.timeout, open(service, urls, spec))
                .await
                .unwrap_or_else(|_| Err("it took too long to open".to_string()));
            let result = if opened.is_ok() { "ok" } else { "error" };
            metrics::counter!(
                "eryx_volume_opens_total",
                "store" => spec.store.label(),
                "result" => result,
            )
            .increment(1);
            opened
        });
        let opened = futures::future::join_all(opening).await;
        metrics::histogram!("eryx_volume_open_duration_seconds")
            .record(started.elapsed().as_secs_f64());

        let mut mounts = Vec::with_capacity(opened.len());
        let mut failed = None;
        for ((spec, state), opened) in self.volumes.iter_mut().zip(opened) {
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
                    tracing::warn!(volume = %spec.path, %reason, "a volume could not be opened");
                    failed.get_or_insert_with(|| {
                        format!("volume {} could not be opened: {reason}", spec.path)
                    });
                    *state = State::Failed(reason);
                }
            }
        }
        match failed {
            None => Ok(mounts),
            Some(failed) => {
                // No code will run: the volumes that did open are left as
                // they were.
                self.abandon().await;
                Err(failed)
            }
        }
    }

    /// Stop every volume's filesystem without storing anything. A volume
    /// that failed to open stays failed, for [`finish`](Self::finish) to
    /// report.
    async fn abandon(&mut self) {
        for (_, state) in &mut self.volumes {
            if let State::Mounted(storage) = state {
                let _ = storage.abandon().await;
                *state = State::Closed;
            }
        }
    }

    /// Stop every volume's filesystem and, with `store`, store what the run
    /// changed. Returns what each volume is left as, in the request's
    /// order: a result whose `error` is set means the run's changes to that
    /// volume are lost.
    ///
    /// Without `store` (the run was suspended, or never started) nothing is
    /// stored and every volume stays at the version it was opened from.
    pub async fn finish(mut self, store: bool) -> Vec<VolumeResult> {
        let started = Instant::now();
        let service = &self.service;
        let finishing = std::mem::take(&mut self.volumes)
            .into_iter()
            .map(|(spec, state)| finish(service, spec, state, store));
        let results = futures::future::join_all(finishing).await;
        self.urls.close();
        if store {
            metrics::histogram!("eryx_volume_store_duration_seconds")
                .record(started.elapsed().as_secs_f64());
        }
        results
    }
}

impl Drop for Volumes {
    fn drop(&mut self) {
        self.urls.close();
    }
}

/// Open one volume and start its filesystem.
async fn open(
    service: &VolumeService,
    urls: &Arc<UrlRequests>,
    spec: &VolumeSpec,
) -> Result<Arc<GuestFsStorage<Chunks>>, String> {
    let limits = &service.limits;
    let http = |signer: Arc<dyn UrlSigner>| -> Arc<dyn ObjectStore> {
        Arc::new(
            HttpObjects::new(service.client.clone(), signer)
                .with_max_object_bytes(MAX_OBJECT_BYTES),
        )
    };
    let objects = match &spec.store {
        Store::SignedUrls => http(Arc::new(ClientSigner {
            urls: Arc::clone(urls),
            volume: spec.path.clone(),
        })),
        Store::S3(signer) => http(Arc::clone(signer) as _),
        Store::Server(name) => {
            // `check` refuses a server store on a server without the
            // directory.
            let Some(dir) = &service.store_dir else {
                return Err("this server keeps no volumes itself".to_string());
            };
            let objects = DirObjects::new(dir.join(name))
                .map_err(|e| format!("the server's store could not be opened: {}", e.kind()))?;
            Arc::new(objects)
        }
    };
    let cache = match (&service.cache, spec.cache_key.is_empty()) {
        (Some(cache), false) => Some(Arc::new(cache.scope(spec.cache_key.as_bytes()))),
        _ => None,
    };
    let options = VolumeOptions {
        read_only: spec.read_only,
        cache,
        stage_bytes: limits.stage_bytes,
        hot: spec.hot.clone(),
        // A version brings its own geometry, which is as much the store's
        // word as the client's: it is held to what a new volume is.
        max_geometry: Some(Geometry {
            chunk_max: MAX_CHUNK_BYTES + 1,
            chunk_count: MAX_CHUNKS,
        }),
        ..VolumeOptions::default()
    };
    let chunks = match spec.root {
        Some(root) => Chunks::open(objects, root, options)
            .await
            .map_err(|e| e.to_string())?,
        None => Chunks::create(objects, spec.geometry, options),
    };
    // And to the operator's limit on a volume's size.
    let geometry = chunks.geometry();
    let bytes = u64::from(geometry.chunk_count) * u64::from(geometry.chunk_max.saturating_sub(1));
    if bytes > limits.max_bytes {
        return Err(format!(
            "the volume is larger than this server takes: {} chunks of {} bytes \
             (--max-volume-bytes)",
            geometry.chunk_count,
            geometry.chunk_max.saturating_sub(1)
        ));
    }
    let mount = GuestFsOptions {
        read_only: spec.read_only,
        format: spec.root.is_none(),
        max_memory: limits.max_memory_bytes,
        // Storing a run's changes is one call, which waits for every
        // upload: it may take as long as the volume may.
        call_timeout: limits.timeout + CALL_SLACK,
        ..GuestFsOptions::default()
    };
    GuestFsStorage::mount(&service.fs, chunks, spec.path.clone(), mount)
        .await
        .map(Arc::new)
        .map_err(vfs_reason)
}

/// Stop one volume's filesystem, store what the run changed if `store`, and
/// say what the volume is left as.
async fn finish(
    service: &VolumeService,
    spec: VolumeSpec,
    state: State,
    store: bool,
) -> VolumeResult {
    let label = spec.store.label();
    let (path, base) = (spec.path, spec.root);
    // The volume as the run found it: nothing of the run's is in it.
    let unchanged = |error: String, outcome: Option<Outcome>, usage: Option<GuestFsUsage>| {
        let (hot, stats) = match outcome {
            Some(outcome) => {
                let stats = stats(&outcome, usage);
                (outcome.hot, Some(stats))
            }
            None => (Vec::new(), None),
        };
        VolumeResult {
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
                format!("the volume could not be opened: {reason}"),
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

    // What became of the volume: what the run did with it, how full its
    // filesystem says it is, and why its changes weren't stored, if not.
    let stored = tokio::time::timeout(service.limits.timeout, async {
        let usage = storage.usage().await.ok();
        let unmounted = match storage.unmount().await {
            Ok(unmounted) => unmounted,
            Err(e) => return (None, usage, Some(vfs_reason(e))),
        };
        metrics::histogram!("eryx_volume_fs_memory_bytes").record(unmounted.memory_peak as f64);
        if let Err(e) = unmounted.synced {
            // What the filesystem held never all reached the volume, so
            // there is no state to make a version of. The filesystem only
            // knows that the volume failed it; the volume knows how.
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
                    volume = %path,
                    failed_fetches = outcome.stats.failed_gets,
                    first = %failure,
                    "a volume's store failed requests during the run"
                );
            }
            let stats = stats(&outcome, usage);
            VolumeResult {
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
            let reason = reason.unwrap_or_else(|| "the volume was lost".to_string());
            tracing::warn!(volume = %path, %reason, "a volume's changes could not be stored");
            metrics::counter!("eryx_volume_store_failures_total", "store" => label).increment(1);
            if let Some(outcome) = &outcome {
                record(label, outcome);
            }
            unchanged(
                format!("the volume's changes could not be stored: {reason}"),
                outcome,
                usage,
            )
        }
    }
}

/// What a run did with a volume, for the client.
fn stats(outcome: &Outcome, usage: Option<GuestFsUsage>) -> VolumeStats {
    let stats = &outcome.stats;
    VolumeStats {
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

/// Count what a run asked of a volume's store.
fn record(store: &'static str, outcome: &Outcome) {
    let stats = &outcome.stats;
    for (op, objects, bytes) in [
        ("get", stats.object_gets, stats.object_get_bytes),
        ("put", stats.object_puts, stats.object_put_bytes),
    ] {
        metrics::counter!("eryx_volume_objects_total", "store" => store, "op" => op)
            .increment(objects);
        metrics::counter!("eryx_volume_object_bytes_total", "store" => store, "op" => op)
            .increment(bytes);
    }
    metrics::counter!("eryx_volume_cache_hits_total").increment(stats.cache_hits);
}

/// Register the volumes' counters at zero (see
/// [`crate::metrics::register_zero`]).
pub(crate) fn register_zero() {
    for store in STORES {
        for result in ["ok", "error"] {
            metrics::counter!("eryx_volume_opens_total", "store" => store, "result" => result)
                .increment(0);
        }
        for op in ["get", "put"] {
            metrics::counter!("eryx_volume_objects_total", "store" => store, "op" => op)
                .increment(0);
            metrics::counter!("eryx_volume_object_bytes_total", "store" => store, "op" => op)
                .increment(0);
        }
        metrics::counter!("eryx_volume_store_failures_total", "store" => store).increment(0);
    }
    metrics::counter!("eryx_volume_cache_hits_total").increment(0);
}
