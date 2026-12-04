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

use std::time::Instant;

use common::{ServerProcess, exchange, volume};
use eryx_server::proto::eryx::v1::{
    ChildNetwork, ExecuteRequest, ExecuteResult, Language, NetworkConfig, ResourceLimits, S3Store,
    Volume, child_network, volume as store,
};

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set: see the top of this file"))
}

/// Credentials for the store, and where one volume's objects go in the
/// bucket: under a prefix for this run of the test, then `volume`.
fn s3(run: u128, volume: &str) -> S3Store {
    S3Store {
        endpoint: var("ERYX_VOLUME_TEST_S3_ENDPOINT"),
        region: std::env::var("ERYX_VOLUME_TEST_S3_REGION").unwrap_or("us-east-1".to_string()),
        bucket: var("ERYX_VOLUME_TEST_S3_BUCKET"),
        prefix: format!("tests/grpc-{run}/{volume}/"),
        access_key_id: var("ERYX_VOLUME_TEST_S3_ACCESS_KEY_ID"),
        secret_access_key: var("ERYX_VOLUME_TEST_S3_SECRET_ACCESS_KEY"),
        session_token: std::env::var("ERYX_VOLUME_TEST_S3_SESSION_TOKEN").unwrap_or_default(),
        path_style: true,
    }
}

fn run_id() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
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
async fn clone_then_grep(store: impl Fn() -> Option<store::Store>, cache_key: &str) -> Vec<u8> {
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
        "clone: {:.1?}, {files} files; stored {} objects, {} MiB; {} MiB of files in {} chunks",
        started.elapsed(),
        stats.objects_stored,
        stats.bytes_stored >> 20,
        stats.used_bytes >> 20,
        stats.chunks,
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
        "grep: {:.1?}, {grep_files} files with {needle:?}; fetched {} objects, {} MiB",
        started.elapsed(),
        stats.objects_fetched,
        stats.bytes_fetched >> 20,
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
    )
    .await;
    assert_eq!(lines(&again.result)[0], git_files.to_string());
    if !cache_key.is_empty() {
        let stats = again.result.volumes[0].stats.unwrap();
        assert_eq!(stats.objects_fetched, 0, "{stats:?}");
    }
    after.root
}

/// The client sends credentials for the volume's part of the bucket, and
/// the server signs its own requests.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs an S3 service, ERYX_TEST_GIT_WASM and the network: see the top of this file"]
async fn git_clones_into_a_volume_with_s3_credentials() {
    let config = s3(run_id(), "tenant-c/work");
    clone_then_grep(|| Some(store::Store::S3(config.clone())), "tenant-c/work").await;
}
