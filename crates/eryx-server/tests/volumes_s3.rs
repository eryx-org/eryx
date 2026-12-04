//! The whole of it, as a client of the shipped server has it: over gRPC, the
//! shell's `git` clones a repository into a volume whose objects are in a
//! real S3 service, and a later run greps the clone.
//!
//! Not run by default. It needs an S3 service with a bucket (one that checks
//! signatures, such as LocalStack with `S3_SKIP_SIGNATURE_VALIDATION=0`),
//! git as a command component (eryx-commands' `eryx-gpl/git`), and the
//! network, to clone from:
//!
//! ```sh
//! ERYX_VOLUME_TEST_S3_ENDPOINT=http://127.0.0.1:4566 \
//! ERYX_VOLUME_TEST_S3_BUCKET=eryx-volume-test \
//! ERYX_VOLUME_TEST_S3_ACCESS_KEY_ID=... ERYX_VOLUME_TEST_S3_SECRET_ACCESS_KEY=... \
//! ERYX_TEST_GIT_WASM=git.wasm \
//!     cargo nextest run -p eryx-server --test volumes_s3 --run-ignored only
//! ```
//!
//! `ERYX_VOLUME_TEST_S3_REGION` defaults to `us-east-1`, and the bucket goes
//! in the path. `ERYX_TEST_GIT_REPOSITORY` (what `git clone` is given:
//! options and a URL on github.com) and `ERYX_TEST_GIT_NEEDLE` (what to grep
//! for) default to a small repository.
#![cfg(feature = "shell")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{ServerProcess, Signer, exchange, signed_urls, volume};
use eryx_server::proto::eryx::v1::{
    ChildNetwork, ExecuteRequest, ExecuteResult, HttpHeader, Language, NetworkConfig,
    ResourceLimits, S3Store, Volume, VolumeUrl, VolumeUrls, child_network, volume as store,
    volume_url_request, volume_url_response,
};
use eryx_volume::{
    Access, Hash, HttpObjects, ObjectRef, ObjectStore, S3Config, S3Signer, UrlSigner,
};

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set: see the top of this file"))
}

/// The client's credentials for the store, and where one volume's objects
/// go in the bucket: under a prefix for this run of the test, then `volume`.
fn s3(run: u128, volume: &str) -> S3Config {
    S3Config {
        endpoint: var("ERYX_VOLUME_TEST_S3_ENDPOINT"),
        region: std::env::var("ERYX_VOLUME_TEST_S3_REGION").unwrap_or("us-east-1".to_string()),
        bucket: var("ERYX_VOLUME_TEST_S3_BUCKET"),
        prefix: format!("tests/grpc-{run}/{volume}/"),
        access_key_id: var("ERYX_VOLUME_TEST_S3_ACCESS_KEY_ID"),
        secret_access_key: var("ERYX_VOLUME_TEST_S3_SECRET_ACCESS_KEY"),
        session_token: std::env::var("ERYX_VOLUME_TEST_S3_SESSION_TOKEN").ok(),
        path_style: true,
        expires: Duration::from_secs(300),
        // What a client that signs should do: each PUT only for the bytes
        // the object is named after.
        bind_content: true,
    }
}

fn run_id() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// A client that signs URLs for one volume with its own S3 credentials: an
/// object's key is the volume's prefix and the hash the server named.
fn client_signer(config: S3Config) -> Signer {
    let signer = S3Signer::new(config).unwrap();
    Signer::answering(move |request| {
        let access = match request.method() {
            volume_url_request::Method::Get => Access::Get,
            volume_url_request::Method::Put => Access::Put,
            volume_url_request::Method::Unspecified => {
                return volume_url_response::Result::Error("no method".to_string());
            }
        };
        let objects: Vec<ObjectRef> = request
            .objects
            .iter()
            .map(|object| ObjectRef {
                hash: Hash::try_from(object.hash.as_slice()).expect("a SHA-256"),
                len: object.size,
            })
            .collect();
        // Signing is arithmetic: nothing is awaited.
        let signed = futures::executor::block_on(signer.sign(access, &objects)).unwrap();
        volume_url_response::Result::Urls(VolumeUrls {
            urls: signed
                .into_iter()
                .map(|request| VolumeUrl {
                    url: request.url,
                    headers: request
                        .headers
                        .into_iter()
                        .map(|(name, value)| HttpHeader { name, value })
                        .collect(),
                })
                .collect(),
        })
    })
}

/// The server as shipped, with git as a shell command that may run its
/// helpers, and room for a clone that takes a while.
async fn server(cache: &std::path::Path) -> ServerProcess {
    let git = format!("git={}", var("ERYX_TEST_GIT_WASM"));
    ServerProcess::start(&[
        "--shell-command",
        &git,
        "--shell-command-spawn",
        "git",
        "--max-execution-timeout-ms",
        "900000",
        "--volume-timeout-ms",
        "900000",
        "--volume-cache-dir",
        cache.to_str().unwrap(),
    ])
    .await
}

/// A shell script in the volume at `/mnt/work`, with github.com reachable
/// for its commands.
fn shell(script: &str, volume: Volume) -> ExecuteRequest {
    ExecuteRequest {
        code: format!("export HOME=/tmp\n{script}"),
        language: Language::Shell.into(),
        volumes: vec![volume],
        working_dir: "/mnt/work".to_string(),
        env: [
            ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
            ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
        ]
        .into(),
        network_config: Some(NetworkConfig {
            allowed_hosts: vec!["github.com".to_string()],
            child_network: Some(Box::new(ChildNetwork {
                mode: child_network::Mode::Inherit.into(),
                narrow: None,
            })),
            ..NetworkConfig::default()
        }),
        resource_limits: Some(ResourceLimits {
            execution_timeout_ms: 900_000,
            ..ResourceLimits::default()
        }),
        ..ExecuteRequest::default()
    }
}

fn lines(result: &ExecuteResult) -> Vec<String> {
    assert!(
        result.success,
        "{}\n{}\n{:?}",
        result.error,
        String::from_utf8_lossy(&result.stderr),
        result.volumes
    );
    String::from_utf8_lossy(&result.stdout)
        .lines()
        .map(|line| line.trim().to_string())
        .collect()
}

/// Clone into a new volume in `store`, then grep the clone in a run of its
/// own, on a server that has none of it cached. Returns the root the clone
/// left.
async fn clone_then_grep(
    store: impl Fn() -> Option<store::Store>,
    signer: &Signer,
    cache_key: &str,
) -> Vec<u8> {
    let repository = std::env::var("ERYX_TEST_GIT_REPOSITORY")
        .unwrap_or_else(|_| "https://github.com/octocat/Hello-World.git".to_string());
    let needle = std::env::var("ERYX_TEST_GIT_NEEDLE").unwrap_or_else(|_| "Hello".to_string());
    let keyed = |root: &[u8]| {
        let mut volume = volume("/mnt/work", root, store());
        volume.cache_key = cache_key.to_string();
        volume
    };

    let cache = tempfile::tempdir().unwrap();
    let cloning = server(cache.path()).await;
    let started = Instant::now();
    let clone = exchange(
        cloning.channel.clone(),
        shell(
            &format!(
                "git clone -q {repository} repo && cd repo && git log -1 --format=%H \
                 && git status --short | wc -l && git ls-files | wc -l"
            ),
            keyed(&[]),
        ),
        signer,
    )
    .await;
    let out = lines(&clone.result);
    let (head, files) = (out[0].clone(), out[2].parse::<u64>().unwrap());
    assert_eq!(head.len(), 40, "{out:?}");
    // What git checked out is what it finds there.
    assert_eq!(out[1], "0", "{out:?}");
    assert!(files > 0);
    let left = clone.result.volumes[0].clone();
    assert!(left.changed && left.error.is_empty(), "{left:?}");
    let stats = left.stats.unwrap();
    eprintln!(
        "clone: {:.1?}, {files} files; stored {} objects, {} MiB; {} MiB of files in {} chunks; \
         {} URL requests",
        started.elapsed(),
        stats.objects_stored,
        stats.bytes_stored >> 20,
        stats.used_bytes >> 20,
        stats.chunks,
        clone.url_requests.len()
    );
    drop(cloning);

    // Another server, with nothing of the volume but its root: every byte
    // it greps comes from the store.
    let cache = tempfile::tempdir().unwrap();
    let grepping = server(cache.path()).await;
    let started = Instant::now();
    let mut reopened = keyed(&left.root);
    reopened.hot = left.hot.clone();
    let grep = exchange(
        grepping.channel.clone(),
        shell(
            &format!(
                "cd repo && git log -1 --format=%H && git status --short | wc -l \
                 && grep -rl -- '{needle}' . | wc -l && git grep -l -- '{needle}' | wc -l"
            ),
            reopened,
        ),
        signer,
    )
    .await;
    let out = lines(&grep.result);
    assert_eq!(out[0], head);
    assert_eq!(out[1], "0", "{out:?}");
    let (grep_files, git_files) = (
        out[2].parse::<u64>().unwrap(),
        out[3].parse::<u64>().unwrap(),
    );
    // grep reads .git too; git grep, the files git tracks.
    assert!(git_files > 0 && grep_files >= git_files, "{out:?}");
    let after = grep.result.volumes[0].clone();
    let stats = after.stats.unwrap();
    assert!(stats.objects_fetched > 0, "{stats:?}");
    eprintln!(
        "grep: {:.1?}, {grep_files} files with {needle:?}; fetched {} objects, {} MiB; \
         {} URL requests",
        started.elapsed(),
        stats.objects_fetched,
        stats.bytes_fetched >> 20,
        grep.url_requests.len()
    );
    // `git status` refreshes its index, which is a change: the root to
    // keep is the one this run left.
    assert!(after.error.is_empty(), "{after:?}");

    // The same server again: it has the chunks now, and fetches none.
    let again = exchange(
        grepping.channel.clone(),
        shell(
            &format!("cd repo && git grep -l -- '{needle}' | wc -l"),
            keyed(&after.root),
        ),
        signer,
    )
    .await;
    assert_eq!(lines(&again.result)[0], git_files.to_string());
    if !cache_key.is_empty() {
        let stats = again.result.volumes[0].stats.unwrap();
        assert_eq!(stats.objects_fetched, 0, "{stats:?}");
    }
    after.root
}

/// The client keeps its credentials and signs a URL for each object the
/// server asks for, under the volume's own prefix. The server reaches that
/// part of the bucket and nothing else.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs an S3 service, ERYX_TEST_GIT_WASM and the network: see the top of this file"]
async fn git_clones_into_a_volume_the_client_signs_for() {
    let run = run_id();
    let tenant_a = s3(run, "tenant-a/work");
    let signer = client_signer(tenant_a.clone());
    let root = clone_then_grep(signed_urls, &signer, "tenant-a/work").await;

    // The version is in the bucket, where the client signed: its root is
    // an object under the volume's prefix, named by its hash.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let direct = |config: S3Config| {
        HttpObjects::new(
            reqwest::Client::new(),
            Arc::new(S3Signer::new(config).unwrap()),
        )
    };
    let root = Hash::try_from(root.as_slice()).unwrap();
    let manifest = direct(tenant_a).get(&root).await.unwrap();
    assert_eq!(&manifest[..4], b"GVM1");

    // Another tenant's signer signs under its own prefix, where this volume
    // is not: the server can't open it, whatever root it is given.
    let tenant_b = s3(run, "tenant-b/work");
    assert!(direct(tenant_b.clone()).get(&root).await.is_err());
    let cache = tempfile::tempdir().unwrap();
    let other = server(cache.path()).await;
    let refused = exchange(
        other.channel.clone(),
        shell("ls", volume("/mnt/work", &root, signed_urls())),
        &client_signer(tenant_b),
    )
    .await;
    assert!(!refused.result.success && refused.result.stdout.is_empty());
    assert_eq!(
        refused.result.error,
        "volume /mnt/work could not be opened: no such object"
    );
}

/// The client sends credentials for the volume's part of the bucket, and
/// the server signs its own requests: nothing is asked of the client.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs an S3 service, ERYX_TEST_GIT_WASM and the network: see the top of this file"]
async fn git_clones_into_a_volume_with_s3_credentials() {
    let config = s3(run_id(), "tenant-c/work");
    let store = || {
        Some(store::Store::S3(S3Store {
            endpoint: config.endpoint.clone(),
            region: config.region.clone(),
            bucket: config.bucket.clone(),
            prefix: config.prefix.clone(),
            access_key_id: config.access_key_id.clone(),
            secret_access_key: config.secret_access_key.clone(),
            session_token: config.session_token.clone().unwrap_or_default(),
            path_style: config.path_style,
        }))
    };
    clone_then_grep(store, &Signer::refusing(), "").await;
}
