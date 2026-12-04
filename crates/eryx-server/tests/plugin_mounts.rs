//! End-to-end tests for plugin mounts (`ExecuteRequest.plugin_mounts`): the
//! test plays the client, over real gRPC, and the object store, over real
//! HTTP, as `tests/disks.rs` does for disks.
//!
//! The plugin is the disk plugin (crates/eryx-disk-plugin), built on first
//! use, which needs `rustup target add wasm32-unknown-unknown`. Nothing
//! here or in the server knows what its config and outcome mean but the
//! test: to the server they are bytes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use common::{Client, ObjectServer, exchange, serve, service, shell, stdout};
use eryx_server::plugin_mounts::PluginService;
use eryx_server::proto::eryx::v1::{
    Capability, ExecuteRequest, GetInfoRequest, Language, PluginMount, SignedUrlStore,
    disk_url_request, plugin_mount,
};
use eryx_vfs::FsPlugin;

/// The disk plugin, compiled once per process.
fn disk_plugin() -> FsPlugin {
    static PLUGIN: OnceLock<FsPlugin> = OnceLock::new();
    PLUGIN
        .get_or_init(|| {
            let target = "wasm32-unknown-unknown";
            let manifest =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../eryx-disk-plugin/Cargo.toml");
            let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("eryx-disk-plugin");
            let status = std::process::Command::new(env!("CARGO"))
                .args(["build", "--quiet", "--release", "--locked"])
                .args(["--target", target, "--manifest-path"])
                .arg(&manifest)
                .env("CARGO_TARGET_DIR", &target_dir)
                .status()
                .expect("running cargo");
            assert!(
                status.success(),
                "building the disk plugin failed; is the {target} target installed \
                 (`rustup target add {target}`)?"
            );
            let module = target_dir
                .join(target)
                .join("release/eryx_disk_plugin.wasm");
            let component = wit_component::ComponentEncoder::default()
                .module(&std::fs::read(module).unwrap())
                .unwrap()
                .validate(true)
                .encode()
                .unwrap();
            FsPlugin::new(&component).unwrap()
        })
        .clone()
}

/// A server with one plugin, `disk`.
async fn start() -> tonic::transport::Channel {
    let plugins = HashMap::from([("disk".to_string(), disk_plugin())]);
    serve(
        service(shell)
            .await
            .with_plugins(PluginService::new(plugins).unwrap()),
    )
    .await
}

/// A request to run Python `code` with `mounts`.
fn python(code: &str, mounts: Vec<PluginMount>) -> ExecuteRequest {
    ExecuteRequest {
        code: code.to_string(),
        language: Language::Python.into(),
        plugin_mounts: mounts,
        ..Default::default()
    }
}

/// The disk plugin at `path`, mounted from `config`, its objects behind
/// URLs the client signs.
fn mount(path: &str, config: &str) -> PluginMount {
    PluginMount {
        path: path.to_string(),
        plugin: "disk".to_string(),
        config: config.as_bytes().to_vec(),
        read_only: false,
        store: Some(plugin_mount::Store::SignedUrls(SignedUrlStore {})),
    }
}

/// The config that opens what a run's mount left, from its outcome: the
/// client's reading of the plugin's bytes, not the server's.
fn next_config(outcome: &[u8]) -> String {
    let outcome: serde_json::Value = serde_json::from_slice(outcome).unwrap();
    let root = outcome["root"].as_str().expect("a new version");
    serde_json::json!({ "root": root }).to_string()
}

/// Files and links written in one run are there in the next, which mounts
/// what the first one committed. The client signs every URL, and the
/// objects land where it signs them, under names the server made from
/// nothing but hashes.
#[tokio::test]
async fn python_keeps_its_files_on_a_plugin_mount_across_runs() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let signer = store.signer("tenant-1/home");

    let first = exchange(
        channel.clone(),
        python(
            r"
import os
os.makedirs('/mnt/home/notes/2024')
with open('/mnt/home/notes/2024/todo.md', 'w') as f:
    f.write('- water the plants\n')
with open('/mnt/home/big.bin', 'wb') as f:
    for i in range(40):
        f.write(bytes([i]) * 65536)
os.symlink('notes/2024/todo.md', '/mnt/home/todo')
print(sorted(os.listdir('/mnt/home')))
",
            vec![mount("/mnt/home", "{}")],
        ),
        &signer,
    )
    .await;
    assert!(first.result.success, "{:?}", first.result.error);
    assert_eq!(stdout(&first.result), "['big.bin', 'notes', 'todo']\n");
    let left = &first.result.plugin_mounts[0];
    assert_eq!(left.path, "/mnt/home");
    assert!(left.committed && left.error.is_empty(), "{left:?}");
    // Everything the plugin stored is where the client signed: under the
    // mount's prefix.
    assert!(!store.objects().is_empty());
    assert!(
        store
            .objects()
            .keys()
            .all(|path| path.starts_with("/tenant-1/home/")),
        "{:?}",
        store.objects().keys()
    );
    for request in &first.url_requests {
        assert_eq!(request.disk, "/mnt/home");
        for object in &request.objects {
            assert_eq!(object.hash.len(), 32);
            let put = request.method() == disk_url_request::Method::Put;
            assert_eq!(object.size > 0, put, "{request:?}");
        }
    }

    // The next run, from what the first one left.
    let config = next_config(&left.outcome);
    let second = exchange(
        channel.clone(),
        python(
            r"
import os
print(open('/mnt/home/todo').read(), end='')
print(os.readlink('/mnt/home/todo'))
data = open('/mnt/home/big.bin', 'rb').read()
print(len(data), data[65536 * 39], data[0])
",
            vec![mount("/mnt/home", &config)],
        ),
        &signer,
    )
    .await;
    assert!(second.result.success, "{:?}", second.result.error);
    assert_eq!(
        stdout(&second.result),
        "- water the plants\nnotes/2024/todo.md\n2621440 39 0\n"
    );
    let left = &second.result.plugin_mounts[0];
    assert!(left.committed && left.error.is_empty(), "{left:?}");
    // It only read: the plugin says there is no new version.
    let outcome: serde_json::Value = serde_json::from_slice(&left.outcome).unwrap();
    assert!(outcome["root"].is_null(), "{outcome}");
}

/// A server says whether it has plugins, and refuses plugin mounts it can't
/// serve.
#[tokio::test]
async fn plugin_mounts_need_a_plugin_the_server_has() {
    let capabilities = |channel: tonic::transport::Channel| async move {
        let mut client =
            eryx_server::proto::eryx::v1::eryx_client::EryxClient::new(channel.clone());
        client
            .get_info(GetInfoRequest {})
            .await
            .unwrap()
            .into_inner()
            .capabilities
    };
    let plugins = Capability::FsPlugins as i32;

    let without = serve(service(shell).await).await;
    assert!(!capabilities(without.clone()).await.contains(&plugins));
    let status = Client::new(without)
        .refused(python("", vec![mount("/mnt/home", "{}")]))
        .await;
    assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{status:?}");

    let with = start().await;
    assert!(capabilities(with.clone()).await.contains(&plugins));
    let mut unknown = mount("/mnt/home", "{}");
    unknown.plugin = "nope".to_string();
    let status = Client::new(with.clone())
        .refused(python("", vec![unknown]))
        .await;
    assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
    let mut storeless = mount("/mnt/home", "{}");
    storeless.store = None;
    let status = Client::new(with).refused(python("", vec![storeless])).await;
    assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");

    // A refusal from the plugin fails the run before its code, with why.
    let store = ObjectServer::start().await;
    let ran = exchange(
        start().await,
        python("print('ran')", vec![mount("/mnt/home", "not json")]),
        &store.signer("tenant-1/home"),
    )
    .await;
    assert!(!ran.result.success);
    assert!(ran.result.stdout.is_empty());
    assert!(
        ran.result.error.contains("/mnt/home"),
        "{}",
        ran.result.error
    );
}
