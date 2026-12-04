//! What the volume tests share: a server with the volume filesystem, a
//! client that signs URLs when asked, and an object store that takes only
//! requests signed for it.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use eryx::{PoolConfig, Sandbox, SandboxBuilder, SandboxPool, state};
use eryx_server::proto::eryx::v1::eryx_client::EryxClient;
use eryx_server::proto::eryx::v1::{
    CallbackDeclaration, CallbackOutcome, CallbackResponse, ClientMessage, ExecuteRequest,
    ExecuteResult, HttpHeader, Language, ServerStore, SignedUrlStore, Volume, VolumeUrl,
    VolumeUrlRequest, VolumeUrlResponse, VolumeUrls, callback_response, client_message,
    server_message, volume, volume_url_request, volume_url_response,
};
use eryx_server::service::{EryxService, PoolFactory};
use eryx_server::volumes::VolumeService;
use eryx_vfs::VolumeFs;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Server};

// ============================================================================
// The server
// ============================================================================

/// The volume filesystem guest as a component, built from
/// crates/eryx-guest-fs and encoded as `wasm-tools component new` does,
/// once per process: what `--volume-fs` takes.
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
            "building the volume filesystem failed; is the {target} target installed \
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

/// The volume filesystem guest, compiled once per process.
pub fn fs() -> VolumeFs {
    static FS: OnceLock<VolumeFs> = OnceLock::new();
    FS.get_or_init(|| VolumeFs::new(fs_component()).unwrap())
        .clone()
}

/// The production server binary, started with `args` on a port of its own.
/// It stops when this is dropped.
pub struct ServerProcess {
    pub channel: Channel,
    child: tokio::process::Child,
    /// What `--volume-fs` was given, kept until the server is gone.
    _files: tempfile::TempDir,
}

impl ServerProcess {
    /// Start the server with `args` and connect to it. It is given the
    /// volume filesystem as `--volume-fs`, unless
    /// `ERYX_TEST_EMBEDDED_VOLUME_FS` is set: then the server under test was
    /// built with one (`ERYX_VOLUME_FS_WASM`), and serves volumes with that.
    pub async fn start(args: &[&str]) -> Self {
        let files = tempfile::tempdir().unwrap();
        let mut volume_fs = Vec::new();
        if std::env::var_os("ERYX_TEST_EMBEDDED_VOLUME_FS").is_none() {
            let path = files.path().join("volume-fs.wasm");
            std::fs::write(&path, fs_component()).unwrap();
            volume_fs = vec!["--volume-fs".into(), path.into_os_string()];
        }
        let addr = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_eryx-server"))
            .args(["--listen-addr", &addr.to_string()])
            .args(["--metrics-addr", "127.0.0.1:0"])
            .args(["--pool-max-size", "2", "--pool-min-idle", "1"])
            .args(&volume_fs)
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

/// What serves volumes, with the default limits, no cache and no store of
/// its own.
pub fn volumes_service() -> VolumeService {
    VolumeService::new(fs()).unwrap()
}

/// A server that serves volumes.
pub async fn start() -> Channel {
    start_with(volumes_service()).await
}

/// A server that serves volumes with `volumes`.
pub async fn start_with(volumes: VolumeService) -> Channel {
    serve(service(shell).await.with_volumes(volumes)).await
}

/// A server built without the volume filesystem.
pub async fn start_without_volumes() -> Channel {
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

/// A request to run Python `code` with `volumes`.
pub fn python(code: &str, volumes: Vec<Volume>) -> ExecuteRequest {
    ExecuteRequest {
        code: code.to_string(),
        language: Language::Python.into(),
        volumes,
        ..Default::default()
    }
}

/// The version `root` of a volume (a new one for none) at `path`, in
/// `store`.
pub fn volume(path: &str, root: &[u8], store: Option<volume::Store>) -> Volume {
    Volume {
        path: path.to_string(),
        root: root.to_vec(),
        store,
        ..Volume::default()
    }
}

/// A store the client signs the URLs of.
pub fn signed_urls() -> Option<volume::Store> {
    Some(volume::Store::SignedUrls(SignedUrlStore {}))
}

/// The server's own store of this name.
pub fn server_store(name: &str) -> Option<volume::Store> {
    Some(volume::Store::Server(ServerStore {
        name: name.to_string(),
    }))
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

/// How a client answers a `VolumeUrlRequest`: with a result, or not at all.
type Answer = dyn Fn(&VolumeUrlRequest) -> Option<volume_url_response::Result> + Send + Sync;

/// How a client answers a `VolumeUrlRequest`.
#[derive(Clone)]
pub struct Signer(Arc<Answer>);

impl Signer {
    /// Answers with what `answer` returns.
    pub fn answering(
        answer: impl Fn(&VolumeUrlRequest) -> volume_url_response::Result + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(move |request| Some(answer(request))))
    }

    /// Never answers.
    pub fn silent() -> Self {
        Self(Arc::new(|_| None))
    }

    /// Signs nothing.
    pub fn refusing() -> Self {
        Self::answering(|_| volume_url_response::Result::Error("not today".to_string()))
    }

    /// Signs as this one does, but only requests for `method`.
    pub fn only(self, method: volume_url_request::Method) -> Self {
        Self(Arc::new(move |request| {
            if request.method() == method {
                (self.0)(request)
            } else {
                Some(volume_url_response::Result::Error("not today".to_string()))
            }
        }))
    }

    /// Signs as this one does, with `map` applied to every URL.
    pub fn mapping(self, map: impl Fn(VolumeUrl) -> VolumeUrl + Send + Sync + 'static) -> Self {
        Self(Arc::new(move |request| match (self.0)(request) {
            Some(volume_url_response::Result::Urls(urls)) => {
                Some(volume_url_response::Result::Urls(VolumeUrls {
                    urls: urls.urls.into_iter().map(&map).collect(),
                }))
            }
            other => other,
        }))
    }

    /// The answer to `request`, or none if the client stays silent.
    pub fn answer(&self, request: &VolumeUrlRequest) -> Option<volume_url_response::Result> {
        (self.0)(request)
    }
}

/// A run as its client saw it.
pub struct Run {
    pub result: ExecuteResult,
    /// The URL requests the server made, in order.
    pub url_requests: Vec<VolumeUrlRequest>,
    pub stdout_events: Vec<u8>,
}

/// Send `request` and answer the server until its result: URL requests
/// with `signer`, and any callback by suspending.
pub async fn exchange(channel: Channel, request: ExecuteRequest, signer: &Signer) -> Run {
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
    let mut url_requests = Vec::new();
    let mut stdout_events = Vec::new();
    while let Some(msg) = stream.message().await.unwrap() {
        match msg.message {
            Some(server_message::Message::VolumeUrlRequest(request)) => {
                if let Some(result) = signer.answer(&request) {
                    tx.send(ClientMessage {
                        message: Some(client_message::Message::VolumeUrlResponse(
                            VolumeUrlResponse {
                                op_id: request.op_id.clone(),
                                result: Some(result),
                            },
                        )),
                    })
                    .await
                    .unwrap();
                }
                url_requests.push(request);
            }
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
                    url_requests,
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

    /// Send `request`, answer the server with `signer` until the code has
    /// written `marker` to its output, and then go away.
    pub async fn disconnected_after(
        mut self,
        request: ExecuteRequest,
        signer: &Signer,
        marker: &str,
    ) {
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
                Some(server_message::Message::VolumeUrlRequest(request)) => {
                    let result = signer.answer(&request);
                    tx.send(ClientMessage {
                        message: Some(client_message::Message::VolumeUrlResponse(
                            VolumeUrlResponse {
                                op_id: request.op_id,
                                result,
                            },
                        )),
                    })
                    .await
                    .unwrap();
                }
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

    /// Send `request` and nothing after it (the stream is half-closed), and
    /// return the result.
    pub async fn half_closed(mut self, request: ExecuteRequest) -> ExecuteResult {
        let message = ClientMessage {
            message: Some(client_message::Message::ExecuteRequest(Box::new(request))),
        };
        let mut stream = self
            .0
            .execute(tokio_stream::once(message))
            .await
            .unwrap()
            .into_inner();
        while let Some(msg) = stream.message().await.unwrap() {
            if let Some(server_message::Message::ExecuteResult(result)) = msg.message {
                return *result;
            }
        }
        panic!("the stream ended without an ExecuteResult");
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
}

/// What the store holds and saw.
#[derive(Default)]
pub struct StoreState {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    seen: Mutex<Vec<Seen>>,
    /// Answer this many requests with a 503 first.
    pub fail: AtomicU64,
    /// Refuse requests signed the S3 way.
    pub refuse_s3: AtomicBool,
    /// Milliseconds to wait before answering a `GET`, and a `PUT`.
    pub slow_gets: AtomicU64,
    pub slow_puts: AtomicU64,
    /// `PUT`s that came without the checksum their URL was signed with.
    pub unbound_puts: AtomicU64,
}

/// An object store behind URLs that carry their own authorization, as S3's
/// presigned ones do: a `PUT` stores its body under its path and a `GET`
/// serves it, each only with the signature [`ObjectServer::signer`] gives
/// for that method, path and (for a `PUT`) size and SHA-256. Requests signed
/// the S3 way are taken as they come: a real S3 checks those.
pub struct ObjectServer {
    /// `http://127.0.0.1:PORT`.
    pub base: String,
    pub state: Arc<StoreState>,
}

/// What the store signs its URLs with.
const SECRET: &[u8] = b"the store's own secret";

/// The signature for `method` on `path`, of a body of `size` bytes whose
/// SHA-256 is `checksum` in hex (both empty for a `GET`).
fn signature(method: &str, path: &str, size: &str, checksum: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [SECRET, method.as_bytes(), path.as_bytes(), size.as_bytes()] {
        hasher.update(part);
        hasher.update(b"\n");
    }
    hasher.update(checksum.as_bytes());
    hex::encode(hasher.finalize())
}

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

    /// A client's signer for the volume whose objects are under `prefix`:
    /// each object's key is the prefix and its hash, and a `PUT` is signed
    /// for the object's size and hash.
    pub fn signer(&self, prefix: &str) -> Signer {
        let (base, prefix) = (self.base.clone(), prefix.to_string());
        Signer::answering(move |request| {
            let method = match request.method() {
                volume_url_request::Method::Get => "GET",
                volume_url_request::Method::Put => "PUT",
                volume_url_request::Method::Unspecified => {
                    return volume_url_response::Result::Error("no method".to_string());
                }
            };
            let urls = request
                .objects
                .iter()
                .map(|object| {
                    assert_eq!(object.hash.len(), 32, "an object's name is a SHA-256");
                    let path = format!("/{prefix}/{}", hex::encode(&object.hash));
                    if method == "GET" {
                        let sig = signature(method, &path, "", "");
                        return VolumeUrl {
                            url: format!("{base}{path}?sig={sig}"),
                            headers: Vec::new(),
                        };
                    }
                    let (size, checksum) = (object.size.to_string(), hex::encode(&object.hash));
                    let sig = signature(method, &path, &size, &checksum);
                    VolumeUrl {
                        url: format!("{base}{path}?size={size}&sig={sig}"),
                        headers: vec![HttpHeader {
                            name: "x-checksum-sha256".to_string(),
                            value: checksum,
                        }],
                    }
                })
                .collect();
            volume_url_response::Result::Urls(VolumeUrls { urls })
        })
    }

    /// Every object, by path.
    pub fn objects(&self) -> HashMap<String, Vec<u8>> {
        self.state.objects.lock().unwrap().clone()
    }

    /// Whether the object named `hash` is under `prefix`.
    pub fn has(&self, prefix: &str, hash: &[u8]) -> bool {
        let path = format!("/{prefix}/{}", hex::encode(hash));
        self.state.objects.lock().unwrap().contains_key(&path)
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
        let (mut length, mut checksum) = (0, String::new());
        for header in lines {
            let Some((name, value)) = header.split_once(':') else {
                continue;
            };
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse().unwrap(),
                "x-checksum-sha256" => checksum = value.trim().to_string(),
                _ => {}
            }
        }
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
        let authorized = if param("X-Amz-Signature").is_some() {
            !state.refuse_s3.load(Ordering::Relaxed)
        } else if method == "PUT" {
            if checksum.is_empty() {
                state.unbound_puts.fetch_add(1, Ordering::Relaxed);
            }
            // Signed for this size and these bytes, and they are these.
            let size = param("size").unwrap_or_default();
            param("sig") == Some(signature(method, raw_path, &size, &checksum))
                && size == length.to_string()
                && checksum == hex::encode(Sha256::digest(&body))
        } else {
            param("sig") == Some(signature(method, raw_path, "", ""))
        };
        let slow = match method {
            "PUT" => &state.slow_puts,
            _ => &state.slow_gets,
        };
        tokio::time::sleep(Duration::from_millis(slow.load(Ordering::Relaxed))).await;
        let (status, answer) = if failing {
            ("503 Service Unavailable", b"try later".to_vec())
        } else if !authorized {
            ("403 Forbidden", b"no".to_vec())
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
