//! What the disk tests share: a server with the disk filesystem and the
//! store plugins, a client, and an object store that takes the requests the
//! S3 plugin signs, and those the Cloud Storage and Azure plugins authorize
//! with a token.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use eryx::{PoolConfig, Sandbox, SandboxBuilder, SandboxPool, state};
use eryx_server::disks::{DiskService, StorePlugin};
use eryx_server::proto::eryx::v1::eryx_client::EryxClient;
use eryx_server::proto::eryx::v1::{
    CallbackDeclaration, CallbackOutcome, CallbackResponse, ClientMessage, Disk, DiskLayer,
    ExecuteRequest, ExecuteResult, Language, PluginStore, ServerStore, callback_response,
    client_message, disk, disk_layer, server_message,
};
use eryx_server::service::{EryxService, PoolFactory};
use eryx_vfs::GuestFs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Server};

// ============================================================================
// The server
// ============================================================================

/// The disk filesystem guest as a component, built from
/// crates/eryx-guest-fs and encoded as `wasm-tools component new` does,
/// once per process: what `--disk-fs` takes.
pub fn fs_component() -> &'static [u8] {
    static COMPONENT: OnceLock<Vec<u8>> = OnceLock::new();
    COMPONENT.get_or_init(|| {
        let target = "wasm32-unknown-unknown";
        let manifest =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../eryx-guest-fs/Cargo.toml");
        let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("eryx-guest-fs");
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--release", "--locked"])
            .args(["--target", target, "--manifest-path"])
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("running cargo");
        assert!(
            status.success(),
            "building the disk filesystem failed; is the {target} target installed \
             (`rustup target add {target}`)?"
        );
        let module = target_dir.join(target).join("release/eryx_guest_fs.wasm");
        wit_component::ComponentEncoder::default()
            .module(&std::fs::read(module).unwrap())
            .unwrap()
            .validate(true)
            .encode()
            .unwrap()
    })
}

/// The disk filesystem guest, compiled once per process.
pub fn fs() -> GuestFs {
    static FS: OnceLock<GuestFs> = OnceLock::new();
    FS.get_or_init(|| GuestFs::new(fs_component()).unwrap())
        .clone()
}

/// The store plugins of crates/eryx-store-plugins.
pub const STORE_PLUGINS: [&str; 4] = ["s3", "gcs", "azure", "misbehaving"];

/// The store plugin `name` (one of [`STORE_PLUGINS`]) as a component, built
/// with the others from crates/eryx-store-plugins and encoded as
/// `wasm-tools component new` does, once per process: what
/// `--disk-store-plugin` takes.
pub fn store_plugin_component(name: &str) -> &'static [u8] {
    static COMPONENTS: OnceLock<HashMap<&'static str, Vec<u8>>> = OnceLock::new();
    let components = COMPONENTS.get_or_init(|| {
        let target = "wasm32-unknown-unknown";
        let manifest =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../eryx-store-plugins/Cargo.toml");
        let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("eryx-store-plugins");
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--release", "--locked", "--workspace"])
            .args(["--target", target, "--manifest-path"])
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("running cargo");
        assert!(
            status.success(),
            "building the store plugins failed; is the {target} target installed \
             (`rustup target add {target}`)?"
        );
        STORE_PLUGINS
            .into_iter()
            .map(|name| {
                let module = target_dir
                    .join(target)
                    .join(format!("release/eryx_store_{name}.wasm"));
                let component = wit_component::ComponentEncoder::default()
                    .module(&std::fs::read(module).unwrap())
                    .unwrap()
                    .validate(true)
                    .encode()
                    .unwrap();
                (name, component)
            })
            .collect()
    });
    &components[name]
}

/// The store plugin `name`, compiled once per process.
pub fn store_plugin(name: &str) -> StorePlugin {
    static PLUGINS: OnceLock<Mutex<HashMap<String, StorePlugin>>> = OnceLock::new();
    let mut plugins = PLUGINS.get_or_init(Mutex::default).lock().unwrap();
    plugins
        .entry(name.to_string())
        .or_insert_with(|| StorePlugin::new(store_plugin_component(name)).unwrap())
        .clone()
}

/// Write the store plugin `name` into `dir`, for `--disk-store-plugin`.
pub fn store_plugin_file(dir: &std::path::Path, name: &str) -> PathBuf {
    let path = dir.join(format!("{name}.wasm"));
    std::fs::write(&path, store_plugin_component(name)).unwrap();
    path
}

/// A store a plugin reaches, with `config`.
pub fn plugin_store(name: &str, config: &serde_json::Value) -> PluginStore {
    PluginStore {
        name: name.to_string(),
        config: config.to_string().into_bytes(),
    }
}

/// The production server binary, started with `args` on a port of its own.
/// It stops when this is dropped.
pub struct ServerProcess {
    pub channel: Channel,
    child: tokio::process::Child,
    /// What `--disk-fs` was given, kept until the server is gone.
    _files: tempfile::TempDir,
}

impl ServerProcess {
    /// Start the server with `args` and connect to it. It is given the
    /// disk filesystem as `--disk-fs`, unless
    /// `ERYX_TEST_EMBEDDED_DISK_FS` is set: then the server under test was
    /// built with one (`ERYX_DISK_FS_WASM`), and serves disks with that.
    pub async fn start(args: &[&str]) -> Self {
        Self::start_with_plugins(args, &[]).await
    }

    /// Start the server as [`start`](Self::start) does, with the store
    /// plugins `plugins` (of [`STORE_PLUGINS`]) as `--disk-store-plugin`s
    /// under their own names.
    pub async fn start_with_plugins(args: &[&str], plugins: &[&str]) -> Self {
        let files = tempfile::tempdir().unwrap();
        let mut disk_fs = Vec::new();
        if std::env::var_os("ERYX_TEST_EMBEDDED_DISK_FS").is_none() {
            let path = files.path().join("disk-fs.wasm");
            std::fs::write(&path, fs_component()).unwrap();
            disk_fs = vec!["--disk-fs".into(), path.into_os_string()];
        }
        for name in plugins {
            let path = store_plugin_file(files.path(), name);
            disk_fs.push("--disk-store-plugin".into());
            disk_fs.push(format!("{name}={}", path.display()).into());
        }
        let addr = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_eryx-server"))
            .args(["--listen-addr", &addr.to_string()])
            .args(["--metrics-addr", "127.0.0.1:0"])
            .args(["--pool-max-size", "2", "--pool-min-idle", "1"])
            .args(&disk_fs)
            .args(args)
            .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let channel = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "the server exited at startup"
                );
                let endpoint = Channel::from_shared(format!("http://{addr}")).unwrap();
                if let Ok(channel) = endpoint.connect().await {
                    return channel;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the server did not start listening");
        Self {
            channel,
            child,
            _files: files,
        }
    }

    /// Whether the server is still running.
    pub fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

/// What serves disks, with the default limits, the S3, Cloud Storage and
/// Azure store plugins, no cache and no store of its own.
pub fn disks_service() -> DiskService {
    ["s3", "gcs", "azure"]
        .into_iter()
        .fold(DiskService::new(fs()).unwrap(), |disks, name| {
            disks.with_store_plugin(name, store_plugin(name))
        })
}

/// A server that serves disks.
pub async fn start() -> Channel {
    start_with(disks_service()).await
}

/// A server that serves disks with `disks`.
pub async fn start_with(disks: DiskService) -> Channel {
    serve(service(shell).await.with_disks(disks)).await
}

/// A server built without the disk filesystem.
pub async fn start_without_disks() -> Channel {
    serve(service(shell).await).await
}

/// The shell as the server's pool builds it: the embedded commands.
pub fn shell() -> SandboxBuilder<eryx::language::Shell, state::Has> {
    Sandbox::embedded().shell()
}

/// A service with a Python pool and, on its first shell request, a pool of
/// the shells `shell` makes.
pub async fn service(
    shell: impl Fn() -> SandboxBuilder<eryx::language::Shell, state::Has> + Send + Sync + 'static,
) -> EryxService {
    let config = PoolConfig::default().with_max_size(4);
    let pool = SandboxPool::new(Sandbox::embedded(), config.clone())
        .await
        .unwrap();
    let service = EryxService::new(Arc::new(pool));
    let create: PoolFactory = Arc::new(move || {
        let (shell, config) = (shell(), config.clone());
        Box::pin(async move { Ok(Arc::new(SandboxPool::new(shell, config).await?)) })
    });
    service.with_lazy_pool(eryx::Language::Shell, create)
}

/// Serve `service` on a port of its own and connect to it.
pub async fn serve(service: EryxService) -> Channel {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let service = service.into_server();
    tokio::spawn(async move {
        Server::builder()
            .add_service(service)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap()
}

// ============================================================================
// Requests
// ============================================================================

/// A request to run Python `code` with `disks`.
pub fn python(code: &str, disks: Vec<Disk>) -> ExecuteRequest {
    ExecuteRequest {
        code: code.to_string(),
        language: Language::Python.into(),
        disks,
        ..Default::default()
    }
}

/// The version `root` of a disk (a new one for none) at `path`, in
/// `store`.
pub fn disk(path: &str, root: &[u8], store: Option<disk::Store>) -> Disk {
    Disk {
        path: path.to_string(),
        root: root.to_vec(),
        store,
        ..Disk::default()
    }
}

/// The server's own store of this name.
pub fn server_store(name: &str) -> Option<disk::Store> {
    Some(disk::Store::Server(ServerStore {
        name: name.to_string(),
    }))
}

/// The version `root` in the server's own store `name`, as a layer.
pub fn server_layer(root: &[u8], name: &str, cache_key: &str) -> DiskLayer {
    DiskLayer {
        root: root.to_vec(),
        store: Some(disk_layer::Store::Server(ServerStore {
            name: name.to_string(),
        })),
        cache_key: cache_key.to_string(),
    }
}

/// A callback, which [`exchange`] answers by suspending.
pub fn callback(name: &str) -> CallbackDeclaration {
    CallbackDeclaration {
        name: name.to_string(),
        ..Default::default()
    }
}

/// The output of a run that worked.
pub fn stdout(result: &ExecuteResult) -> String {
    assert!(
        result.success,
        "{}\n{}",
        result.error,
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8_lossy(&result.stdout).into_owned()
}

/// A hash as objects are named by it.
pub fn hex_hash(hash: &[u8]) -> String {
    hex::encode(hash)
}

// ============================================================================
// The client
// ============================================================================

/// A run as its client saw it.
pub struct Run {
    pub result: ExecuteResult,
    pub stdout_events: Vec<u8>,
}

/// Send `request` and answer the server until its result: any callback by
/// suspending.
pub async fn exchange(channel: Channel, request: ExecuteRequest) -> Run {
    let mut client = EryxClient::new(channel)
        .max_decoding_message_size(64 << 20)
        .max_encoding_message_size(64 << 20);
    let (tx, rx) = mpsc::channel(16);
    tx.send(ClientMessage {
        message: Some(client_message::Message::ExecuteRequest(Box::new(request))),
    })
    .await
    .unwrap();
    let mut stream = client
        .execute(ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();
    let mut stdout_events = Vec::new();
    while let Some(msg) = stream.message().await.unwrap() {
        match msg.message {
            Some(server_message::Message::CallbackRequest(request)) => {
                tx.send(ClientMessage {
                    message: Some(client_message::Message::CallbackResponse(
                        CallbackResponse {
                            request_id: request.request_id,
                            outcome: CallbackOutcome::Suspend.into(),
                            result: Some(callback_response::Result::Error("later".into())),
                        },
                    )),
                })
                .await
                .unwrap();
            }
            Some(server_message::Message::OutputEvent(event)) => {
                stdout_events.extend_from_slice(&event.data);
            }
            Some(server_message::Message::ExecuteResult(result)) => {
                return Run {
                    result: *result,
                    stdout_events,
                };
            }
            _ => {}
        }
    }
    panic!("the stream ended without an ExecuteResult");
}

/// A client for what [`exchange`] doesn't do.
pub struct Client(EryxClient<Channel>);

impl Client {
    pub fn new(channel: Channel) -> Self {
        Self(EryxClient::new(channel))
    }

    /// Send `request`, which the server refuses outright, and return why.
    pub async fn refused(mut self, request: ExecuteRequest) -> tonic::Status {
        let (tx, rx) = mpsc::channel(1);
        tx.send(ClientMessage {
            message: Some(client_message::Message::ExecuteRequest(Box::new(request))),
        })
        .await
        .unwrap();
        self.0.execute(ReceiverStream::new(rx)).await.unwrap_err()
    }

    /// Send `request`, wait until the code has written `marker` to its
    /// output, and then go away.
    pub async fn disconnected_after(mut self, request: ExecuteRequest, marker: &str) {
        let (tx, rx) = mpsc::channel(16);
        tx.send(ClientMessage {
            message: Some(client_message::Message::ExecuteRequest(Box::new(request))),
        })
        .await
        .unwrap();
        let mut stream = self
            .0
            .execute(ReceiverStream::new(rx))
            .await
            .unwrap()
            .into_inner();
        let mut output = Vec::new();
        while let Some(msg) = stream.message().await.unwrap() {
            match msg.message {
                Some(server_message::Message::OutputEvent(event)) => {
                    output.extend_from_slice(&event.data);
                    if String::from_utf8_lossy(&output).contains(marker) {
                        return;
                    }
                }
                Some(server_message::Message::ExecuteResult(result)) => {
                    panic!("the run finished before {marker:?}: {result:?}");
                }
                _ => {}
            }
        }
        panic!("the stream ended before {marker:?}");
    }
}

// ============================================================================
// The object store
// ============================================================================

/// A request the store got.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    /// The path, decoded.
    pub path: String,
    pub query: String,
    /// The headers, with their names in lowercase.
    pub headers: Vec<(String, String)>,
}

impl Seen {
    /// The value of the header `name` (lowercase), if the request had it.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// What the store holds and saw.
#[derive(Default)]
pub struct StoreState {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    seen: Mutex<Vec<Seen>>,
    /// Answer this many requests with a 503 first.
    pub fail: AtomicU64,
    /// Refuse every request, as a store does credentials it doesn't take.
    pub refuse: AtomicBool,
    /// Milliseconds to wait before answering a `GET`, and a `PUT`.
    pub slow_gets: AtomicU64,
    pub slow_puts: AtomicU64,
}

/// An object store that speaks enough of S3, Cloud Storage's XML API and
/// Azure Blob Storage for a disk, with its bucket (or container) in the
/// path: a `PUT` stores its body under its path and a `GET` serves it, if
/// the request is signed the S3 way, carries [`GCS_TOKEN`], or has
/// [`AZURE_SAS`] for its query. An S3 signature isn't checked: a real S3
/// does that (`tests/disks_s3.rs`, and eryx-disk's own tests).
pub struct ObjectServer {
    /// `http://127.0.0.1:PORT`.
    pub base: String,
    pub state: Arc<StoreState>,
}

/// The bucket [`ObjectServer::s3`] and [`ObjectServer::gcs`] name, and the
/// container [`ObjectServer::azure`] does.
const BUCKET: &str = "disks";

/// The token [`ObjectServer::gcs`] gives, which the store takes.
pub const GCS_TOKEN: &str = "a-downscoped-token";

/// The shared access signature [`ObjectServer::azure`] gives, which the
/// store takes: exactly this query and no other, as a SAS is signed.
pub const AZURE_SAS: &str = "sv=2025-07-05&sr=d&sdd=1&sp=rw&se=2099-01-01T00%3A00%3A00Z\
                             &sig=bm90LXJlYWw%2B%2F%3D";

fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

impl ObjectServer {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(StoreState::default());
        let serving = state.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve_objects(socket, serving.clone()));
            }
        });
        Self { base, state }
    }

    /// The store, through the S3 plugin, with credentials for the objects
    /// under `prefix/` (which it takes without checking them).
    pub fn s3(&self, prefix: &str) -> PluginStore {
        plugin_store(
            "s3",
            &serde_json::json!({
                "endpoint": self.base,
                "region": "eu-west-1",
                "bucket": BUCKET,
                "prefix": format!("{prefix}/"),
                "access_key_id": "AKIDEXAMPLE",
                "secret_access_key": "not-a-real-secret",
                "session_token": "a-session-token",
                "path_style": true,
            }),
        )
    }

    /// A disk's store: the objects under `prefix/`.
    pub fn store(&self, prefix: &str) -> Option<disk::Store> {
        Some(disk::Store::Plugin(self.s3(prefix)))
    }

    /// The version `root`, with its objects under `prefix/`, as a layer.
    pub fn layer(&self, root: &[u8], prefix: &str, cache_key: &str) -> DiskLayer {
        DiskLayer {
            root: root.to_vec(),
            store: Some(disk_layer::Store::Plugin(self.s3(prefix))),
            cache_key: cache_key.to_string(),
        }
    }

    /// The store through the Cloud Storage plugin, with `token` for the
    /// objects under `prefix/`.
    pub fn gcs_with(&self, prefix: &str, token: &str) -> PluginStore {
        plugin_store(
            "gcs",
            &serde_json::json!({
                "endpoint": self.base,
                "bucket": BUCKET,
                "prefix": format!("{prefix}/"),
                "access_token": token,
            }),
        )
    }

    /// The store through the Cloud Storage plugin, with a token for the
    /// objects under `prefix/` (which it takes without checking what it
    /// allows).
    pub fn gcs(&self, prefix: &str) -> PluginStore {
        self.gcs_with(prefix, GCS_TOKEN)
    }

    /// The store through the Azure plugin, with a shared access signature
    /// for the blobs under `prefix/`, written with the `?` before it.
    pub fn azure(&self, prefix: &str) -> PluginStore {
        plugin_store(
            "azure",
            &serde_json::json!({
                "endpoint": self.base,
                "container": BUCKET,
                "prefix": format!("{prefix}/"),
                "sas_token": format!("?{AZURE_SAS}"),
            }),
        )
    }

    /// Every object, by path: `/disks/PREFIX/HASH`.
    pub fn objects(&self) -> HashMap<String, Vec<u8>> {
        self.state.objects.lock().unwrap().clone()
    }

    /// The path of the object named `hash` under `prefix/`.
    pub fn path(prefix: &str, hash: &[u8]) -> String {
        format!("/{BUCKET}/{prefix}/{}", hex::encode(hash))
    }

    /// Whether the object named `hash` is under `prefix/`.
    pub fn has(&self, prefix: &str, hash: &[u8]) -> bool {
        let path = Self::path(prefix, hash);
        self.state.objects.lock().unwrap().contains_key(&path)
    }

    /// How many `PUT`s the store has had under `prefix/`.
    pub fn puts(&self, prefix: &str) -> usize {
        let under = format!("/{BUCKET}/{prefix}/");
        self.seen()
            .iter()
            .filter(|r| r.method == "PUT" && r.path.starts_with(&under))
            .count()
    }

    /// The requests so far.
    pub fn seen(&self) -> Vec<Seen> {
        self.state.seen.lock().unwrap().clone()
    }

    /// Put other bytes where an object is, as a store that lost or altered
    /// it would have.
    pub fn replace(&self, path: &str, data: Vec<u8>) {
        let mut objects = self.state.objects.lock().unwrap();
        assert!(objects.insert(path.to_string(), data).is_some(), "{path}");
    }

    /// Put back what [`objects`](Self::objects) returned.
    pub fn restore(&self, objects: HashMap<String, Vec<u8>>) {
        *self.state.objects.lock().unwrap() = objects;
    }
}

/// Serve one connection's requests.
async fn serve_objects(mut socket: tokio::net::TcpStream, state: Arc<StoreState>) {
    let mut buffer = Vec::new();
    loop {
        let head_end = loop {
            if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let mut more = [0u8; 16384];
            match socket.read(&mut more).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buffer.extend_from_slice(&more[..n]),
            }
        };
        let head = String::from_utf8(buffer[..head_end].to_vec()).unwrap();
        let mut lines = head.lines();
        let line = lines.next().unwrap().to_string();
        let headers: Vec<(String, String)> = lines
            .filter_map(|header| header.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        let header = |name: &str| {
            headers
                .iter()
                .find(|(header, _)| header == name)
                .map(|(_, value)| value.clone())
        };
        let length = header("content-length").map_or(0, |length| length.parse().unwrap());
        while buffer.len() < head_end + length {
            let mut more = [0u8; 65536];
            match socket.read(&mut more).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buffer.extend_from_slice(&more[..n]),
            }
        }
        let body = buffer[head_end..head_end + length].to_vec();
        buffer.drain(..head_end + length);

        let mut parts = line.split(' ');
        let (method, target) = (parts.next().unwrap(), parts.next().unwrap());
        let (raw_path, query) = target.split_once('?').unwrap_or((target, ""));
        let path = percent_decode(raw_path);
        state.seen.lock().unwrap().push(Seen {
            method: method.to_string(),
            path: path.clone(),
            query: query.to_string(),
            headers: headers.clone(),
        });
        let param = |name: &str| {
            query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        };

        let failing = state
            .fail
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok();
        let azure = query == AZURE_SAS;
        let authorized = !state.refuse.load(Ordering::Relaxed)
            && (param("X-Amz-Signature").is_some()
                || header("authorization") == Some(format!("Bearer {GCS_TOKEN}"))
                || azure);
        let slow = match method {
            "PUT" => &state.slow_puts,
            _ => &state.slow_gets,
        };
        tokio::time::sleep(Duration::from_millis(slow.load(Ordering::Relaxed))).await;
        let (status, answer) = if failing {
            ("503 Service Unavailable", b"try later".to_vec())
        } else if !authorized {
            ("403 Forbidden", b"no".to_vec())
        } else if azure
            && method == "PUT"
            && header("x-ms-blob-type").as_deref() != Some("BlockBlob")
        {
            // Azure won't guess which kind of blob to make.
            ("400 Bad Request", b"MissingRequiredHeader".to_vec())
        } else if method == "PUT" {
            state.objects.lock().unwrap().insert(path, body);
            ("200 OK", Vec::new())
        } else {
            match state.objects.lock().unwrap().get(&path) {
                Some(data) => ("200 OK", data.clone()),
                None => ("404 Not Found", b"none".to_vec()),
            }
        };
        let head = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n",
            answer.len()
        );
        if socket.write_all(head.as_bytes()).await.is_err()
            || socket.write_all(&answer).await.is_err()
        {
            return;
        }
    }
}
