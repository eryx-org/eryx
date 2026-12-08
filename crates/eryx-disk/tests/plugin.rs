//! `StorePlugin` with the S3 plugin (crates/eryx-store-plugins/s3), against a
//! store that speaks enough of S3 for a disk, and with the misbehaving one,
//! against the host's limits.
//!
//! The plugins are built on first use, which needs `rustup target add
//! wasm32-wasip3`, unless `ERYX_STORE_PLUGINS` names a directory of ones
//! built elsewhere.

#![cfg(feature = "plugin")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use eryx_disk::{
    AddressFilter, Device, Disk, DiskOptions, Geometry, Hash, ObjectError, ObjectStore, OpenError,
    PluginPolicy, StorePlugin,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The plugin `name` (`s3`, `misbehaving`) of crates/eryx-store-plugins:
/// from `ERYX_STORE_PLUGINS` if it is set, or built once per process.
fn component(name: &str) -> Vec<u8> {
    static BUILT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let dir = BUILT.get_or_init(|| {
        if let Ok(dir) = std::env::var("ERYX_STORE_PLUGINS") {
            return dir.into();
        }
        let target = "wasm32-wasip3";
        let manifest = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../eryx-store-plugins/Cargo.toml"
        );
        let target_dir =
            std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("eryx-store-plugins");
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--release", "--locked", "--workspace"])
            .args(["--target", target, "--manifest-path", manifest])
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("running cargo");
        assert!(
            status.success(),
            "building the store plugins failed; is the {target} target installed?"
        );
        target_dir.join(target).join("release")
    });
    let path = dir.join(format!("eryx_store_{name}.wasm"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn client() -> reqwest::ClientBuilder {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    reqwest::Client::builder()
}

/// What the test store saw and holds.
#[derive(Default)]
struct Server {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    /// Each request's method and path, and whether it was signed.
    seen: Mutex<Vec<(String, String, bool)>>,
    /// Wait this long before answering each request.
    delay: Mutex<Duration>,
}

/// A store that keeps what is `PUT` to a path and serves it to a `GET`, if
/// the request is signed the S3 way (the signature itself isn't checked).
async fn serve(server: Arc<Server>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.set_nodelay(true).unwrap();
            let server = server.clone();
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                loop {
                    let head_end = loop {
                        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                        let mut more = [0u8; 4096];
                        match socket.read(&mut more).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buffer.extend_from_slice(&more[..n]),
                        }
                    };
                    let head = String::from_utf8(buffer[..head_end].to_vec()).unwrap();
                    let mut lines = head.lines();
                    let line = lines.next().unwrap().to_string();
                    let length: usize = lines
                        .filter_map(|header| header.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, value)| value.trim().parse().unwrap());
                    while buffer.len() < head_end + length {
                        let mut more = [0u8; 4096];
                        match socket.read(&mut more).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buffer.extend_from_slice(&more[..n]),
                        }
                    }
                    let body = buffer[head_end..head_end + length].to_vec();
                    buffer.drain(..head_end + length);

                    let mut parts = line.split(' ');
                    let (method, target) = (parts.next().unwrap(), parts.next().unwrap());
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    let signed = query.contains("X-Amz-Signature=");
                    server.seen.lock().unwrap().push((
                        method.to_string(),
                        path.to_string(),
                        signed,
                    ));
                    let delay = *server.delay.lock().unwrap();
                    // Even a zero sleep waits for the timer's next tick.
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let (status, answer) = if !signed {
                        ("403 Forbidden", Vec::new())
                    } else if method == "PUT" {
                        server
                            .objects
                            .lock()
                            .unwrap()
                            .insert(path.to_string(), body);
                        ("200 OK", Vec::new())
                    } else {
                        match server.objects.lock().unwrap().get(path) {
                            Some(data) => ("200 OK", data.clone()),
                            None => ("404 Not Found", Vec::new()),
                        }
                    };
                    // One write: a head and a body written apart wait on
                    // the peer's delayed ACK.
                    let mut out = format!(
                        "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n",
                        answer.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(&answer);
                    if socket.write_all(&out).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    format!("http://{address}")
}

fn config(endpoint: &str, prefix: &str) -> Vec<u8> {
    serde_json::json!({
        "endpoint": endpoint,
        "region": "eu-west-1",
        "bucket": "disks",
        "prefix": prefix,
        "access_key_id": "AKIDEXAMPLE",
        "secret_access_key": "not-a-secret", // pragma: allowlist secret
        "path_style": true,
    })
    .to_string()
    .into_bytes()
}

fn object(seed: u8, len: usize) -> (Hash, Bytes) {
    let data = vec![seed; len];
    (Sha256::digest(&data).into(), Bytes::from(data))
}

async fn plugin(policy: PluginPolicy) -> (StorePlugin, Arc<Server>, String) {
    let plugin = StorePlugin::new(&component("s3"), client(), policy).unwrap();
    let server = Arc::new(Server::default());
    let endpoint = serve(server.clone()).await;
    (plugin, server, endpoint)
}

#[tokio::test]
async fn objects_round_trip_through_the_plugin() {
    let (plugin, server, endpoint) = plugin(PluginPolicy::default()).await;
    let objects = plugin.open(config(&endpoint, "tenant 1/")).await.unwrap();

    let (hash, data) = object(7, 3000);
    objects.put(&hash, data.clone()).await.unwrap();
    assert_eq!(objects.get(&hash).await.unwrap(), data);
    let missing = object(8, 10).0;
    assert!(matches!(
        objects.get(&missing).await,
        Err(ObjectError::NotFound)
    ));

    let seen = server.seen.lock().unwrap().clone();
    let path = format!("/disks/tenant%201/{}", hex::encode(hash));
    assert_eq!(seen[0], ("PUT".to_string(), path.clone(), true));
    assert_eq!(seen[1], ("GET".to_string(), path, true));
}

#[tokio::test]
async fn a_disk_lives_in_a_plugins_store() {
    let (plugin, _server, endpoint) = plugin(PluginPolicy::default()).await;
    let objects: Arc<dyn ObjectStore> =
        Arc::new(plugin.open(config(&endpoint, "t/")).await.unwrap());
    let geometry = Geometry {
        chunk_max: (1 << 20) + 1,
        chunk_count: 64,
    };
    let mut disk = Disk::create(objects.clone(), geometry, DiskOptions::default());
    for index in 0..16u32 {
        disk.put(index, Bytes::from(vec![index as u8; 1 << 20]))
            .await
            .unwrap();
    }
    disk.flush().await.unwrap();
    let root = disk.finish().await.unwrap().root.unwrap();

    let mut disk = Disk::open(objects, root, DiskOptions::default())
        .await
        .unwrap();
    for index in 0..16u32 {
        let data = disk.get(index).await.unwrap().unwrap();
        assert_eq!(data, vec![index as u8; 1 << 20]);
    }
    assert_eq!(disk.get(16).await.unwrap(), None);
}

/// Calls into the one instance run at once, and so do a call's requests.
#[tokio::test]
async fn requests_run_concurrently() {
    let (plugin, server, endpoint) = plugin(PluginPolicy::default()).await;
    let objects = plugin.open(config(&endpoint, "t/")).await.unwrap();
    let all: Vec<_> = (0..16).map(|seed| object(seed, 100)).collect();
    objects.put_many(all.clone()).await.unwrap();
    *server.delay.lock().unwrap() = Duration::from_millis(200);

    let started = Instant::now();
    let fetched = objects
        .get_many(all.iter().map(|(hash, _)| *hash).collect())
        .await
        .unwrap();
    assert!(fetched.iter().all(Result::is_ok));
    let one_call = started.elapsed();

    let started = Instant::now();
    let fetched = futures::future::join_all(all.iter().map(|(hash, _)| objects.get(hash))).await;
    assert!(fetched.iter().all(Result::is_ok));
    let many_calls = started.elapsed();

    // 16 requests of 200 ms each, one after another, would take 3.2 s.
    assert!(one_call < Duration::from_millis(800), "{one_call:?}");
    assert!(many_calls < Duration::from_millis(800), "{many_calls:?}");
    eprintln!("16 GETs at 200 ms: one call {one_call:?}, 16 calls {many_calls:?}");
}

#[tokio::test]
async fn a_host_the_policy_does_not_allow_is_not_reached() {
    let policy = PluginPolicy {
        allowed_hosts: vec!["*.amazonaws.com".to_string()],
        ..PluginPolicy::default()
    };
    let (plugin, server, endpoint) = plugin(policy).await;
    let objects = plugin.open(config(&endpoint, "t/")).await.unwrap();
    let (hash, data) = object(1, 10);
    let error = objects.put(&hash, data).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "object store: PUT: the host refused the request"
    );
    assert!(server.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_bad_config_is_refused_without_quoting_it() {
    let (plugin, _server, _endpoint) = plugin(PluginPolicy::default()).await;
    let error = plugin
        .open(br#"{"secret_access_key": "hunter2"}"#.to_vec())
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("hunter2"), "{error}");
    let error = plugin
        .open(config("ftp://example.com", "t/"))
        .await
        .unwrap_err();
    assert!(matches!(error, OpenError::Refused(_)), "{error:?}");
    assert_eq!(error.to_string(), "s3: endpoint is not a service URL");
}

/// No loopback, private or link-local address, as a server's policy says:
/// not as an address in the URL, nor as what a name resolves to.
#[tokio::test]
async fn an_address_the_policy_does_not_allow_is_not_reached() {
    let policy = PluginPolicy {
        addresses: Some(AddressFilter(Arc::new(|ip: IpAddr| !ip.is_loopback()))),
        ..PluginPolicy::default()
    };
    let (plugin, server, endpoint) = plugin(policy).await;
    let by_name = endpoint.replace("127.0.0.1", "localhost");
    for endpoint in [endpoint, by_name] {
        let objects = plugin.open(config(&endpoint, "t/")).await.unwrap();
        let (hash, data) = object(1, 10);
        let error = objects.put(&hash, data).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "object store: PUT: the host refused the request",
            "{endpoint}"
        );
    }
    assert!(server.seen.lock().unwrap().is_empty());
}

/// The misbehaving plugin, with tight limits.
fn misbehaving() -> StorePlugin {
    let policy = PluginPolicy {
        max_memory: 32 << 20,
        call_timeout: Duration::from_millis(500),
        ..PluginPolicy::default()
    };
    StorePlugin::new(&component("misbehaving"), client(), policy).unwrap()
}

#[tokio::test]
async fn a_plugin_that_fails_to_open_is_stopped() {
    let plugin = misbehaving();
    let open = async |mode: &str| plugin.open(mode.as_bytes().to_vec()).await.unwrap_err();

    // Its refusal, cut to a line.
    let refused = open("refuse-long").await;
    assert!(matches!(&refused, OpenError::Refused(words) if words == "refused"));
    let started = Instant::now();
    assert_eq!(
        open("open-loop").await.to_string(),
        "the store plugin took too long"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    let trapped = open("open-trap").await;
    assert!(matches!(trapped, OpenError::Failed(_)), "{trapped:?}");
    let trapped = trapped.to_string();
    assert!(
        trapped.starts_with("the store plugin trapped: ")
            && trapped.len() <= 520
            && !trapped.contains('\n')
    );
}

#[tokio::test]
async fn a_plugin_that_misbehaves_fails_only_its_store() {
    let plugin = misbehaving();
    let (hash, data) = object(1, 10);
    let fine = plugin.open(b"hold".to_vec()).await.unwrap();
    fine.put(&hash, data.clone()).await.unwrap();

    for mode in ["loop", "grow", "trap"] {
        let store = plugin.open(mode.as_bytes().to_vec()).await.unwrap();
        let started = Instant::now();
        let error = store.get(&hash).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "object store: the store plugin stopped",
            "{mode}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{mode}");
        // And it isn't called again.
        assert!(store.put(&hash, data.clone()).await.is_err(), "{mode}");
    }

    // What it says of an object is cut to a line; an answer for the wrong
    // number of objects is no answer.
    let long = plugin.open(b"long-error".to_vec()).await.unwrap();
    assert_eq!(
        long.get(&hash).await.unwrap_err().to_string(),
        "object store: it failed"
    );
    let short = plugin.open(b"short".to_vec()).await.unwrap();
    assert_eq!(
        short.get(&hash).await.unwrap_err().to_string(),
        "object store: the store plugin answered for the wrong number of objects"
    );
    // The other store, on the same plugin, never noticed.
    assert_eq!(fine.get(&hash).await.unwrap(), data);
}
