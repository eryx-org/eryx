//! End-to-end tests for disks (`ExecuteRequest.disks`): the test plays
//! the client, over real gRPC, and the object store, over real HTTP.
//!
//! The disk filesystem guest (crates/eryx-guest-fs) is built on first use,
//! which needs `rustup target add wasm32-unknown-unknown`.
//!
//! `tests/disks_s3.rs` runs git against a disk in a real S3 service.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::atomic::Ordering;

use common::{
    AZURE_SAS, Client, GCS_TOKEN, ObjectServer, Seen, disk, disks_service, exchange, hex_hash,
    plugin_store, python, server_layer, server_store, start, start_with, stdout,
};
use eryx_server::disks::DiskLimits;
use eryx_server::proto::eryx::v1::{
    Capability, DiskLayer, ExecuteRequest, FailureKind, GetInfoRequest, Language, Mount,
    PluginStore, disk, disk_layer,
};

/// Files written in one run are there in the next, which opens the root the
/// first one left. The objects land under the store's prefix, named by
/// nothing but their hashes.
#[tokio::test]
async fn python_keeps_its_files_across_runs() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || store.store("tenant-1/home");

    let first = exchange(
        channel.clone(),
        python(
            r"
import os, json
os.makedirs('/mnt/home/notes/2024')
with open('/mnt/home/notes/2024/todo.md', 'w') as f:
    f.write('- water the plants\n')
with open('/mnt/home/state.json', 'w') as f:
    json.dump({'runs': 1}, f)
with open('/mnt/home/big.bin', 'wb') as f:
    for i in range(40):
        f.write(bytes([i]) * 65536)
print(sorted(os.listdir('/mnt/home')))
",
            vec![disk("/mnt/home", &[], s3())],
        ),
    )
    .await;
    assert_eq!(
        stdout(&first.result),
        "['big.bin', 'notes', 'state.json']\n"
    );
    let left = &first.result.disks[0];
    assert_eq!(left.path, "/mnt/home");
    assert!(left.changed && left.error.is_empty(), "{left:?}");
    assert_eq!(left.root.len(), 32);
    let stats = left.stats.unwrap();
    assert!(
        stats.objects_stored > 0 && stats.bytes_stored > 0,
        "{stats:?}"
    );
    // Three files and two directories, beside the root; 2.5 MiB and a bit.
    assert_eq!(stats.entries, 6);
    assert!(
        (2_621_440..2_700_000).contains(&stats.used_bytes),
        "{stats:?}"
    );
    assert!(stats.free_bytes > 60 << 30, "{stats:?}");
    // The store holds what the server said it stored, the root among it,
    // all of it under the disk's prefix.
    assert_eq!(store.objects().len() as u64, stats.objects_stored);
    assert!(store.has("tenant-1/home", &left.root));
    assert!(
        store
            .objects()
            .keys()
            .all(|path| path.starts_with("/disks/tenant-1/home/")),
        "{:?}",
        store.objects().keys()
    );

    // The next run, from the root the first one left.
    let second = exchange(
        channel.clone(),
        python(
            r"
import os, json
print(open('/mnt/home/notes/2024/todo.md').read(), end='')
state = json.load(open('/mnt/home/state.json'))
state['runs'] += 1
json.dump(state, open('/mnt/home/state.json', 'w'))
data = open('/mnt/home/big.bin', 'rb').read()
print(len(data), all(data[i * 65536] == i for i in range(40)))
os.remove('/mnt/home/big.bin')
os.rename('/mnt/home/notes', '/mnt/home/archive')
",
            vec![disk("/mnt/home", &left.root, s3())],
        ),
    )
    .await;
    assert_eq!(stdout(&second.result), "- water the plants\n2621440 True\n");
    let next = &second.result.disks[0];
    assert!(next.changed && next.error.is_empty(), "{next:?}");
    assert_ne!(next.root, left.root);
    let stats = next.stats.unwrap();
    assert!(stats.objects_fetched > 0, "{stats:?}");
    assert_eq!(stats.entries, 5);
    assert!(stats.used_bytes < 1000, "{stats:?}");

    // A run that only reads leaves no version: its root is the one it got.
    let puts = store.puts("tenant-1/home");
    let third = exchange(
        channel.clone(),
        python(
            r"
import os, json
print(json.load(open('/mnt/home/state.json')), sorted(os.listdir('/mnt/home/archive/2024')))
print(os.path.exists('/mnt/home/big.bin'), os.path.exists('/mnt/home/notes'))
",
            vec![disk("/mnt/home", &next.root, s3())],
        ),
    )
    .await;
    assert_eq!(
        stdout(&third.result),
        "{'runs': 2} ['todo.md']\nFalse False\n"
    );
    let same = &third.result.disks[0];
    assert!(!same.changed && same.error.is_empty(), "{same:?}");
    assert_eq!(same.root, next.root);
    assert_eq!(same.stats.unwrap().objects_stored, 0);
    assert_eq!(store.puts("tenant-1/home"), puts);

    // The first version is still whole: versions share objects, and none
    // is ever changed.
    let old = exchange(
        channel,
        python(
            "print(len(open('/mnt/home/big.bin', 'rb').read()))",
            vec![disk("/mnt/home", &left.root, s3())],
        ),
    )
    .await;
    assert_eq!(stdout(&old.result), "2621440\n");
}

/// The shell and its commands (each a child process) work on a disk as on
/// any directory, and find it as they left it.
#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_works_in_a_disk() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || store.store("t/v");
    let shell = |code: &str, root: &[u8]| ExecuteRequest {
        code: code.to_string(),
        language: Language::Shell.into(),
        disks: vec![disk("/mnt/work", root, s3())],
        working_dir: "/mnt/work".to_string(),
        ..Default::default()
    };

    let first = exchange(
        channel.clone(),
        shell(
            "mkdir -p src/deep docs\n\
             echo 'fn main() {}' > src/main.rs\n\
             printf 'one\\ntwo\\nthree\\n' > docs/list.txt\n\
             echo needle > src/deep/hay.txt\n\
             cp -r src copy && mv copy/main.rs copy/renamed.rs\n\
             cat src/main.rs docs/list.txt | wc -l\n\
             grep -r needle . | sort\n\
             rm -r copy/deep && ls copy\n\
             echo more >> docs/list.txt && tail -n 1 docs/list.txt",
            &[],
        ),
    )
    .await;
    assert_eq!(
        stdout(&first.result),
        "4\n./copy/deep/hay.txt:needle\n./src/deep/hay.txt:needle\nrenamed.rs\nmore\n"
    );
    let left = &first.result.disks[0];
    assert!(left.changed, "{left:?}");

    let second = exchange(
        channel,
        shell(
            "ls && cat docs/list.txt copy/renamed.rs && ls src/deep && grep -rl needle .",
            &left.root,
        ),
    )
    .await;
    assert_eq!(
        stdout(&second.result),
        "copy\ndocs\nsrc\none\ntwo\nthree\nmore\nfn main() {}\nhay.txt\n\
         ./src/deep/hay.txt\n"
    );
    assert!(!second.result.disks[0].changed);
}

/// With S3 credentials the S3 plugin signs each request, and the objects are
/// where the credentials' prefix says.
#[tokio::test]
async fn the_server_signs_with_s3_credentials() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || {
        Some(disk::Store::Plugin(plugin_store(
            "s3",
            &serde_json::json!({
                "endpoint": store.base,
                "region": "eu-west-1",
                "bucket": "disks",
                "prefix": "tenant 7/home/",
                "access_key_id": "AKIDEXAMPLE",
                "secret_access_key": "not-a-real-secret",
                "session_token": "a-session-token",
                "path_style": true,
            }),
        )))
    };

    let first = exchange(
        channel.clone(),
        python(
            "open('/mnt/home/a.txt', 'w').write('kept in s3')",
            vec![disk("/mnt/home", &[], s3())],
        ),
    )
    .await;
    stdout(&first.result);
    let left = &first.result.disks[0];
    assert!(left.changed, "{left:?}");
    // The key is the prefix and the hash; the bucket goes in the path.
    assert!(store.has("tenant 7/home", &left.root));
    let seen = store.seen();
    assert!(!seen.is_empty());
    for request in &seen {
        assert!(
            request.query.contains("X-Amz-Credential=AKIDEXAMPLE%2F")
                && request.query.contains("%2Feu-west-1%2Fs3%2Faws4_request")
                && request
                    .query
                    .contains("X-Amz-Security-Token=a-session-token")
                && request.query.contains("X-Amz-Signature="),
            "{request:?}"
        );
        assert!(!request.query.contains("not-a-real-secret"));
    }

    let second = exchange(
        channel.clone(),
        python(
            "print(open('/mnt/home/a.txt').read())",
            vec![disk("/mnt/home", &left.root, s3())],
        ),
    )
    .await;
    assert_eq!(stdout(&second.result), "kept in s3\n");

    // Credentials the store doesn't take: the disk can't be opened, and
    // neither the status' text nor the result quotes a URL or a key.
    store.state.refuse.store(true, Ordering::Relaxed);
    let refused = exchange(
        channel,
        python("print('ran')", vec![disk("/mnt/home", &left.root, s3())]),
    )
    .await;
    let result = &refused.result;
    assert!(!result.success && result.stdout.is_empty());
    assert_eq!(result.failure_kind(), FailureKind::SandboxError);
    assert_eq!(
        result.error,
        "disk /mnt/home could not be opened: object store: GET: HTTP 403"
    );
    assert_eq!(
        result.disks[0].error,
        "the disk could not be opened: object store: GET: HTTP 403"
    );
    assert_eq!(result.disks[0].root, left.root);
}

/// With a Cloud Storage token or an Azure shared access signature the
/// server signs nothing: it sends the credential with each request as the
/// client gave it, and the objects are where the prefix says. A disk can be
/// in one store and its layer in another.
#[tokio::test]
async fn the_server_sends_cloud_storage_and_azure_credentials() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let gcs = || Some(disk::Store::Plugin(store.gcs("shared")));
    let azure = || Some(disk::Store::Plugin(store.azure("tenant-1/home")));
    let under = |prefix: &str| -> Vec<Seen> {
        let under = format!("/disks/{prefix}/");
        store
            .seen()
            .into_iter()
            .filter(|request| request.path.starts_with(&under))
            .collect()
    };

    // A version in Cloud Storage, to make a disk from.
    let made = exchange(
        channel.clone(),
        python(
            "open('/mnt/v/base.txt', 'w').write('from cloud storage')",
            vec![disk("/mnt/v", &[], gcs())],
        ),
    )
    .await;
    stdout(&made.result);
    let base = made.result.disks[0].root.clone();
    assert!(store.has("shared", &base));
    let bearer = format!("Bearer {GCS_TOKEN}");
    for request in under("shared") {
        // The token goes in a header, and nothing in the query.
        assert_eq!(
            request.header("authorization"),
            Some(bearer.as_str()),
            "{request:?}"
        );
        assert!(request.query.is_empty(), "{request:?}");
    }

    // A disk in Azure made from it.
    let fork = |root: &[u8]| {
        let mut disk = disk("/mnt/v", root, azure());
        disk.layers = vec![DiskLayer {
            root: base.clone(),
            store: Some(disk_layer::Store::Plugin(store.gcs("shared"))),
            cache_key: String::new(),
        }];
        vec![disk]
    };
    let first = exchange(
        channel.clone(),
        python(
            "print(open('/mnt/v/base.txt').read())\n\
             open('/mnt/v/mine.txt', 'w').write('in azure')",
            fork(&base),
        ),
    )
    .await;
    assert_eq!(stdout(&first.result), "from cloud storage\n");
    let left = &first.result.disks[0];
    assert!(left.changed, "{left:?}");
    assert!(store.has("tenant-1/home", &left.root));
    let requests = under("tenant-1/home");
    assert!(requests.iter().any(|request| request.method == "PUT"));
    for request in &requests {
        // The signature is the query, as it was given less its `?`, and a
        // blob that is stored is a block blob.
        assert_eq!(request.query, AZURE_SAS, "{request:?}");
        assert_eq!(request.header("authorization"), None, "{request:?}");
        if request.method == "PUT" {
            assert_eq!(
                request.header("x-ms-blob-type"),
                Some("BlockBlob"),
                "{request:?}"
            );
        }
    }

    let second = exchange(
        channel.clone(),
        python(
            "print(open('/mnt/v/base.txt').read(), open('/mnt/v/mine.txt').read())",
            fork(&left.root),
        ),
    )
    .await;
    assert_eq!(stdout(&second.result), "from cloud storage in azure\n");

    // A token the store doesn't take: the disk can't be opened, and the
    // result quotes neither the token nor a URL.
    let other = store.gcs_with("shared", "another-token");
    let refused = exchange(
        channel,
        python(
            "print('ran')",
            vec![disk("/mnt/v", &base, Some(disk::Store::Plugin(other)))],
        ),
    )
    .await;
    assert_eq!(
        refused.result.error,
        "disk /mnt/v could not be opened: object store: GET: HTTP 403"
    );
}

/// A server that keeps disks itself: objects in a directory, named by
/// their hash, one directory for each store's name.
#[tokio::test]
async fn the_server_keeps_a_disk_in_its_own_directory() {
    let dir = tempfile::tempdir().unwrap();
    let channel = start_with(disks_service().with_store_dir(dir.path())).await;

    let first = exchange(
        channel.clone(),
        python(
            "open('/mnt/home/a.txt', 'w').write('on the server')",
            vec![disk("/mnt/home", &[], server_store("alice"))],
        ),
    )
    .await;
    stdout(&first.result);
    let left = &first.result.disks[0];
    assert!(left.changed, "{left:?}");
    let names: Vec<String> = std::fs::read_dir(dir.path().join("alice"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.contains(&hex_hash(&left.root)), "{names:?}");
    assert!(names.iter().all(|name| name.len() == 64), "{names:?}");

    let second = exchange(
        channel.clone(),
        python(
            "print(open('/mnt/home/a.txt').read())",
            vec![disk("/mnt/home", &left.root, server_store("alice"))],
        ),
    )
    .await;
    assert_eq!(stdout(&second.result), "on the server\n");

    // Another name is another store: it has no such version.
    let other = exchange(
        channel,
        python(
            "print('ran')",
            vec![disk("/mnt/home", &left.root, server_store("bob"))],
        ),
    )
    .await;
    assert!(!other.result.success);
    assert_eq!(
        other.result.error,
        "disk /mnt/home could not be opened: no such object"
    );
}

/// A read-only disk takes no changes and leaves no version; a disk
/// beside a mount and another disk is its own.
#[tokio::test]
async fn disks_mount_read_only_and_side_by_side() {
    let store = ObjectServer::start().await;
    let channel = start().await;

    let made = exchange(
        channel.clone(),
        python(
            "open('/mnt/a/f', 'w').write('a'); open('/mnt/b/f', 'w').write('b')",
            vec![
                disk("/mnt/a", &[], store.store("a")),
                disk("/mnt/b", &[], store.store("b")),
            ],
        ),
    )
    .await;
    stdout(&made.result);
    let (a, b) = (&made.result.disks[0], &made.result.disks[1]);
    assert_eq!((a.path.as_str(), b.path.as_str()), ("/mnt/a", "/mnt/b"));
    assert!(a.changed && b.changed);
    assert_ne!(a.root, b.root);

    let mut read_only = disk("/mnt/a", &a.root, store.store("a"));
    read_only.read_only = true;
    let puts = store.puts("a");
    let run = exchange(
        channel,
        python(
            r"
import errno
print(open('/mnt/a/f').read(), open('/mnt/b/f').read())
for change in (lambda: open('/mnt/a/f', 'w'), lambda: open('/mnt/a/new', 'w')):
    try:
        change()
        print('changed')
    except OSError as e:
        print(errno.errorcode[e.errno])
open('/mnt/b/f', 'a').write('+')
",
            vec![read_only, disk("/mnt/b", &b.root, store.store("b"))],
        ),
    )
    .await;
    // The filesystem says it is read-only, as one mounted read-only does.
    assert_eq!(stdout(&run.result), "a b\nEROFS\nEROFS\n");
    let (a2, b2) = (&run.result.disks[0], &run.result.disks[1]);
    assert!(!a2.changed && a2.root == a.root, "{a2:?}");
    assert!(b2.changed && b2.root != b.root, "{b2:?}");
    // Nothing of the read-only disk was stored.
    assert_eq!(store.puts("a"), puts);
}

/// What a request can get wrong, and what a server can't do, is refused
/// before anything runs.
#[tokio::test]
async fn bad_disks_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let limits = DiskLimits {
        max_disks: 2,
        max_bytes: 1 << 30,
        ..DiskLimits::default()
    };
    let channel = start_with(
        disks_service()
            .with_store_dir(dir.path())
            .with_limits(limits),
    )
    .await;
    let refused = |disks: Vec<_>, mounts: Vec<Mount>| {
        let channel = channel.clone();
        async move {
            let request = ExecuteRequest {
                mounts,
                ..python("print('ran')", disks)
            };
            let status = Client::new(channel).refused(request).await;
            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status}");
            status.message().to_string()
        }
    };
    // A store a request can name; nothing is fetched from it here.
    let s3_config = || {
        serde_json::json!({
            "endpoint": "https://s3.example.com",
            "region": "r",
            "bucket": "b",
            "access_key_id": "k",
            "secret_access_key": "s",
        })
    };
    let s3 = || Some(disk::Store::Plugin(plugin_store("s3", &s3_config())));
    // The same store through another plugin, with another config.
    let through = |name: &str, config: serde_json::Value| {
        let name = name.to_string();
        move |v: &mut eryx_server::proto::eryx::v1::Disk| {
            v.store = Some(disk::Store::Plugin(plugin_store(&name, &config)));
        }
    };
    let ok = |path: &str| disk(path, &[], s3());
    let with = |edit: &dyn Fn(&mut eryx_server::proto::eryx::v1::Disk)| {
        let mut disk = ok("/mnt/v");
        edit(&mut disk);
        vec![disk]
    };

    for (disks, mounts, message) in [
        (
            vec![ok("/mnt/a"), ok("/mnt/b"), ok("/mnt/c")],
            vec![],
            "disks: a request can have at most 2 disks",
        ),
        (
            vec![ok("/data/v")],
            vec![],
            "disks: disk path \"/data/v\" must be a path under /mnt/",
        ),
        (
            vec![ok("/mnt/a/../b")],
            vec![],
            "disks: disk path \"/mnt/a/../b\" must be a path under /mnt/",
        ),
        (
            vec![ok("/mnt/a"), ok("/mnt/a/b")],
            vec![],
            "disks: paths \"/mnt/a\" and \"/mnt/a/b\" overlap",
        ),
        (
            vec![ok("/mnt/repo")],
            vec![Mount {
                path: "/mnt/repo/sub".into(),
                ..Mount::default()
            }],
            "disks: paths \"/mnt/repo/sub\" and \"/mnt/repo\" overlap",
        ),
        (
            with(&|v| v.root = vec![1; 31]),
            vec![],
            "disks: disk \"/mnt/v\": root must be 32 bytes, or empty for a new disk",
        ),
        (
            with(&|v| v.read_only = true),
            vec![],
            "disks: disk \"/mnt/v\": a new disk can't be read-only",
        ),
        (
            with(&|v| v.store = None),
            vec![],
            "disks: disk \"/mnt/v\": it needs a store",
        ),
        (
            with(&|v| v.size_bytes = (1 << 30) + 1),
            vec![],
            "disks: disk \"/mnt/v\": size_bytes is more than this server's largest disk, \
             1073741824 bytes (--max-disk-bytes)",
        ),
        (
            with(&|v| v.chunk_bytes = 65537),
            vec![],
            "disks: disk \"/mnt/v\": chunk_bytes must be a multiple of 4096 from 65536 to \
             4194304",
        ),
        (
            with(&|v| v.chunk_bytes = 8 << 20),
            vec![],
            "disks: disk \"/mnt/v\": chunk_bytes must be a multiple of 4096 from 65536 to \
             4194304",
        ),
        (
            with(&|v| v.hot = vec![0; 1025]),
            vec![],
            "disks: disk \"/mnt/v\": hot can have at most 1024 indexes",
        ),
        (
            with(&|v| v.cache_key = "k".repeat(257)),
            vec![],
            "disks: disk \"/mnt/v\": cache_key can have at most 256 bytes",
        ),
        (
            with(&|v| v.store = server_store("../alice")),
            vec![],
            "disks: disk \"/mnt/v\": the server store's name must be 1 to 64 of \
             [A-Za-z0-9_-]",
        ),
        (
            with(&|v| v.store = server_store("")),
            vec![],
            "disks: disk \"/mnt/v\": the server store's name must be 1 to 64 of \
             [A-Za-z0-9_-]",
        ),
        (
            with(&through("s3", {
                let mut config = s3_config();
                config["secret_access_key"] = serde_json::Value::Null;
                config
            })),
            vec![],
            "disks: disk \"/mnt/v\": store plugin \"s3\": secret_access_key is required",
        ),
        (
            with(&through("s3", {
                let mut config = s3_config();
                config["endpoint"] = "s3.example.com/bucket".into();
                config
            })),
            vec![],
            "disks: disk \"/mnt/v\": store plugin \"s3\": endpoint must be the service's URL, \
             http or https, without a path",
        ),
        (
            with(&|v| {
                v.store = Some(disk::Store::Plugin(PluginStore {
                    name: "s3".into(),
                    config: b"endpoint=https://s3.example.com".to_vec(),
                }));
            }),
            vec![],
            "disks: disk \"/mnt/v\": store plugin \"s3\": the config is not JSON (line 1, \
             column 1)",
        ),
        (
            with(&through("gcs", serde_json::json!({"bucket": "b"}))),
            vec![],
            "disks: disk \"/mnt/v\": store plugin \"gcs\": access_token is required",
        ),
        (
            with(&through(
                "gcs",
                serde_json::json!({"bucket": "b/../other", "access_token": "t"}),
            )),
            vec![],
            "disks: disk \"/mnt/v\": store plugin \"gcs\": bucket is not a bucket's name",
        ),
        (
            with(&through(
                "azure",
                serde_json::json!({
                    "endpoint": "https://a.blob.core.windows.net",
                    "container": "c",
                    "sas_token": "https://a.blob.core.windows.net/c?sv=2025-07-05&sig=x y",
                }),
            )),
            vec![],
            "disks: disk \"/mnt/v\": store plugin \"azure\": sas_token is not a shared access \
             signature's query string (sv=...&sig=...)",
        ),
        (
            with(&|v| {
                v.root = vec![1; 32];
                v.layers = vec![DiskLayer {
                    root: vec![1; 32],
                    store: Some(disk_layer::Store::Plugin(plugin_store(
                        "azure",
                        &serde_json::json!({
                            "endpoint": "https://a.blob.core.windows.net",
                            "sas_token": "sv=2025-07-05&sig=x",
                        }),
                    ))),
                    cache_key: String::new(),
                }];
            }),
            vec![],
            "disks: disk \"/mnt/v\": layer 0: store plugin \"azure\": container is required",
        ),
        (
            with(&|v| {
                v.store = Some(disk::Store::Plugin(PluginStore {
                    name: "s3!".into(),
                    config: Vec::new(),
                }));
            }),
            vec![],
            "disks: disk \"/mnt/v\": plugin.name must be 1 to 64 of [A-Za-z0-9_-]",
        ),
        (
            with(&|v| {
                v.store = Some(disk::Store::Plugin(PluginStore {
                    name: "s3".into(),
                    config: vec![b' '; (64 << 10) + 1],
                }));
            }),
            vec![],
            "disks: disk \"/mnt/v\": plugin.config can have at most 65536 bytes",
        ),
        (
            with(&|v| v.layers = vec![server_layer(&[1; 32], "base", "")]),
            vec![],
            "disks: disk \"/mnt/v\": a new disk can't have layers",
        ),
        (
            with(&|v| {
                v.root = vec![1; 32];
                v.layers = vec![server_layer(&[1; 32], "base", ""); 5];
            }),
            vec![],
            "disks: disk \"/mnt/v\": a disk can have at most 4 layers",
        ),
        (
            with(&|v| {
                v.root = vec![1; 32];
                v.layers = vec![server_layer(&[1; 31], "base", "")];
            }),
            vec![],
            "disks: disk \"/mnt/v\": layer 0: root must be 32 bytes",
        ),
        (
            with(&|v| {
                v.root = vec![1; 32];
                let mut layer = server_layer(&[1; 32], "base", "");
                layer.store = None;
                v.layers = vec![server_layer(&[1; 32], "base", ""), layer];
            }),
            vec![],
            "disks: disk \"/mnt/v\": layer 1: it needs a store",
        ),
        (
            with(&|v| {
                v.root = vec![1; 32];
                v.layers = vec![server_layer(&[1; 32], "../base", "")];
            }),
            vec![],
            "disks: disk \"/mnt/v\": layer 0: the server store's name must be 1 to 64 of \
             [A-Za-z0-9_-]",
        ),
        (
            with(&|v| {
                v.root = vec![1; 32];
                v.layers = vec![server_layer(&[1; 32], "base", &"k".repeat(257))];
            }),
            vec![],
            "disks: disk \"/mnt/v\": layer 0: cache_key can have at most 256 bytes",
        ),
    ] {
        assert_eq!(refused(disks, mounts).await, message);
    }

    // A disk made where more was allowed is not opened where less is:
    // a version's size is its own, and the limit holds for it too.
    let big = start_with(disks_service().with_store_dir(dir.path())).await;
    let mut wide = disk("/mnt/v", &[], server_store("wide"));
    wide.size_bytes = 8 << 30;
    wide.chunk_bytes = 4 << 20;
    let made = exchange(big, python("pass", vec![wide])).await;
    let root = made.result.disks[0].root.clone();
    assert!(made.result.success && root.len() == 32);
    let opened = exchange(
        channel.clone(),
        python(
            "print('ran')",
            vec![disk("/mnt/v", &root, server_store("wide"))],
        ),
    )
    .await;
    assert!(opened.result.stdout.is_empty());
    assert_eq!(
        opened.result.error,
        "disk /mnt/v could not be opened: the disk is larger than this server takes: 2048 \
         chunks of 4194304 bytes (--max-disk-bytes)"
    );

    // A server that keeps no disks itself, and one that serves none.
    let no_dir = start().await;
    // (With room for a disk this large, but not in chunks this small.)
    let mut fine = disk("/mnt/v", &[], s3());
    (fine.size_bytes, fine.chunk_bytes) = (128 << 30, 65536);
    let status = Client::new(no_dir.clone())
        .refused(python("", vec![fine]))
        .await;
    assert_eq!(
        status.message(),
        "disks: disk \"/mnt/v\": size_bytes is more than 1048576 chunks of 65536 bytes: a \
         disk that large needs larger chunks (chunk_bytes)"
    );
    let status = Client::new(no_dir.clone())
        .refused(python("", vec![disk("/mnt/v", &[], server_store("alice"))]))
        .await;
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        status.message(),
        "disks: disk \"/mnt/v\": this server keeps no disks itself (see --disk-store-dir)"
    );
    // Nor for a layer.
    let mut layered = disk("/mnt/v", &[1; 32], s3());
    layered.layers = vec![server_layer(&[1; 32], "base", "")];
    let status = Client::new(no_dir.clone())
        .refused(python("", vec![layered]))
        .await;
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        status.message(),
        "disks: disk \"/mnt/v\": this server keeps no disks itself (see --disk-store-dir)"
    );
    // Nor a plugin it wasn't started with.
    let nfs = Some(disk::Store::Plugin(plugin_store(
        "nfs",
        &serde_json::json!({}),
    )));
    let status = Client::new(no_dir.clone())
        .refused(python("", vec![disk("/mnt/v", &[], nfs)]))
        .await;
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        status.message(),
        "disks: disk \"/mnt/v\": this server has no store plugin \"nfs\" (see \
         --disk-store-plugin)"
    );
    let none = common::start_without_disks().await;
    let status = Client::new(none.clone())
        .refused(python("", vec![ok("/mnt/v")]))
        .await;
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        status.message(),
        "disks: this server has no disk filesystem (see --disk-fs)"
    );

    // Which a client can tell beforehand: only a server that serves disks
    // says it does, in GetInfo and in every result, and GetInfo names the
    // plugins it reaches stores with.
    let info = |channel: tonic::transport::Channel| async move {
        let mut client =
            eryx_server::proto::eryx::v1::eryx_client::EryxClient::new(channel.clone());
        let info = client
            .get_info(GetInfoRequest {})
            .await
            .unwrap()
            .into_inner();
        let ran = exchange(channel, python("pass", vec![])).await;
        assert_eq!(info.capabilities, ran.result.capabilities);
        (info.capabilities, info.disk_store_plugins)
    };
    let disks = Capability::Disks as i32;
    let (capabilities, plugins) = info(no_dir).await;
    assert!(capabilities.contains(&disks));
    assert_eq!(plugins, ["azure", "gcs", "s3"]);
    let (capabilities, plugins) = info(none).await;
    assert!(!capabilities.contains(&disks));
    assert!(plugins.is_empty());
}

/// The store is not trusted with what a disk holds: a root it doesn't
/// have, bytes that aren't the object's, and a store that is down all fail
/// the run before or as its code reads, and nothing else.
#[tokio::test]
async fn a_store_that_fails_or_lies_is_caught() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || store.store("t");
    let made = exchange(
        channel.clone(),
        python(
            // Bytes that don't compress, so that its chunks are whole ones.
            "import os; open('/mnt/v/f', 'wb').write(os.urandom(2097152))",
            vec![disk("/mnt/v", &[], s3())],
        ),
    )
    .await;
    let root = made.result.disks[0].root.clone();
    stdout(&made.result);
    let read = || {
        python(
            r"
import errno
try:
    print(len(open('/mnt/v/f', 'rb').read()))
except OSError as e:
    print(type(e).__name__, errno.errorcode[e.errno])
",
            vec![disk("/mnt/v", &root, s3())],
        )
    };

    // A root the store has nothing under.
    let run = exchange(
        channel.clone(),
        python("", vec![disk("/mnt/v", &[7; 32], s3())]),
    )
    .await;
    assert_eq!(
        run.result.error,
        "disk /mnt/v could not be opened: no such object"
    );
    // An object that isn't a manifest, named as one.
    let chunk = store
        .objects()
        .into_iter()
        .find(|(_, data)| data.len() > 100_000)
        .map(|(path, _)| path)
        .unwrap();
    let not_a_root = hex::decode(chunk.rsplit('/').next().unwrap()).unwrap();
    let run = exchange(
        channel.clone(),
        python("", vec![disk("/mnt/v", &not_a_root, s3())]),
    )
    .await;
    assert_eq!(
        run.result.error,
        "disk /mnt/v could not be opened: not a disk manifest"
    );

    // The store hands out other bytes for a chunk of file data: the read
    // fails, in the code, as an I/O error.
    let honest = store.objects();
    store.replace(&chunk, vec![0; 100]);
    let run = exchange(channel.clone(), read()).await;
    assert_eq!(stdout(&run.result), "OSError EIO\n");
    assert!(!run.result.disks[0].changed);
    // And for the root: the disk can't be opened.
    store.restore(honest.clone());
    store.replace(
        &ObjectServer::path("t", &root),
        b"EDM1 not this one".to_vec(),
    );
    let run = exchange(channel.clone(), read()).await;
    assert_eq!(
        run.result.error,
        "disk /mnt/v could not be opened: an object does not match its hash"
    );

    // A store that is down: tried again, then the disk can't be opened.
    store.restore(honest);
    store.state.fail.store(1000, Ordering::Relaxed);
    let run = exchange(channel.clone(), read()).await;
    assert_eq!(
        run.result.error,
        "disk /mnt/v could not be opened: object store: GET: HTTP 503"
    );
    // One that recovers after two failures is not noticed.
    store.state.fail.store(2, Ordering::Relaxed);
    let run = exchange(channel, read()).await;
    assert_eq!(stdout(&run.result), "2097152\n");
}

/// What a failed script wrote is stored, for the client to keep or not; what
/// a suspended run wrote is not, as its replay will write it again.
#[tokio::test]
async fn failed_runs_store_their_changes_and_suspended_ones_do_not() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || store.store("t");

    let failed = exchange(
        channel.clone(),
        python(
            "open('/mnt/v/before', 'w').write('x')\nraise RuntimeError('boom')",
            vec![disk("/mnt/v", &[], s3())],
        ),
    )
    .await;
    assert!(!failed.result.success);
    assert_eq!(failed.result.failure_kind(), FailureKind::ScriptFailed);
    let left = &failed.result.disks[0];
    assert!(left.changed && left.error.is_empty(), "{left:?}");

    // The exchange answers every callback by suspending.
    let objects = store.objects().len();
    let suspended = exchange(
        channel.clone(),
        ExecuteRequest {
            callbacks: vec![common::callback("later")],
            ..python(
                "open('/mnt/v/during', 'w').write('y')\nawait later()\nprint('resumed')",
                vec![disk("/mnt/v", &left.root, s3())],
            )
        },
    )
    .await;
    assert!(suspended.result.suspended);
    let unchanged = &suspended.result.disks[0];
    assert!(
        !unchanged.changed && unchanged.error.is_empty(),
        "{unchanged:?}"
    );
    assert_eq!(unchanged.root, left.root);
    assert_eq!(store.objects().len(), objects);

    let after = exchange(
        channel,
        python(
            "import os; print(sorted(os.listdir('/mnt/v')))",
            vec![disk("/mnt/v", &left.root, s3())],
        ),
    )
    .await;
    assert_eq!(stdout(&after.result), "['before']\n");
}

/// Code that runs out of time is stopped, and what it had written by then
/// is stored.
#[tokio::test]
async fn a_run_that_times_out_keeps_what_it_wrote() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || store.store("t");
    let run = exchange(
        channel.clone(),
        ExecuteRequest {
            resource_limits: Some(eryx_server::proto::eryx::v1::ResourceLimits {
                execution_timeout_ms: 1500,
                ..Default::default()
            }),
            ..python(
                "open('/mnt/v/f', 'w').write('written')\nwhile True: pass",
                vec![disk("/mnt/v", &[], s3())],
            )
        },
    )
    .await;
    assert_eq!(run.result.failure_kind(), FailureKind::Timeout);
    let left = &run.result.disks[0];
    assert!(left.changed && left.error.is_empty(), "{left:?}");
    let after = exchange(
        channel,
        python(
            "print(open('/mnt/v/f').read())",
            vec![disk("/mnt/v", &left.root, s3())],
        ),
    )
    .await;
    assert_eq!(stdout(&after.result), "written\n");
}

/// With a `cache_key`, a server with a cache directory reads a disk's
/// chunks there the next time; another key's run finds none of them.
#[tokio::test]
async fn a_cache_key_keeps_chunks_on_the_server_between_runs() {
    let store = ObjectServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let cache = eryx_disk::Cache::new(dir.path(), 1 << 30).unwrap();
    let channel = start_with(disks_service().with_cache(cache)).await;
    let s3 = || store.store("t");
    let keyed = |root: &[u8], key: &str| {
        let mut disk = disk("/mnt/v", root, s3());
        disk.cache_key = key.to_string();
        vec![disk]
    };
    let made = exchange(
        channel.clone(),
        python(
            // Bytes that don't repeat, so that every chunk is its own object.
            "import os; open('/mnt/v/f', 'wb').write(os.urandom(4194304))",
            keyed(&[], "tenant-1"),
        ),
    )
    .await;
    stdout(&made.result);
    let root = made.result.disks[0].root.clone();
    let read = "print(len(open('/mnt/v/f', 'rb').read()))";

    // The same key: nothing is fetched, or even asked for.
    let requests = store.seen().len();
    let again = exchange(channel.clone(), python(read, keyed(&root, "tenant-1"))).await;
    assert_eq!(stdout(&again.result), "4194304\n");
    let stats = again.result.disks[0].stats.unwrap();
    assert_eq!(stats.objects_fetched, 0, "{stats:?}");
    assert!(stats.cache_hits >= 4, "{stats:?}");
    assert_eq!(store.seen().len(), requests);

    // No key: nothing is cached, and everything comes from the store.
    let none = exchange(channel.clone(), python(read, keyed(&root, ""))).await;
    assert_eq!(stdout(&none.result), "4194304\n");
    let uncached = none.result.disks[0].stats.unwrap();
    assert!(uncached.objects_fetched >= 6, "{uncached:?}");
    assert_eq!(uncached.cache_hits, 0, "{uncached:?}");
    // Another key finds nothing of the first one's: it fetches as much.
    let other = exchange(channel.clone(), python(read, keyed(&root, "tenant-2"))).await;
    assert_eq!(stdout(&other.result), "4194304\n");
    let stats = other.result.disks[0].stats.unwrap();
    assert_eq!(stats.objects_fetched, uncached.objects_fetched, "{stats:?}");
    // What the other key's run fetched is kept for it, and only for it.
    let other = exchange(channel, python(read, keyed(&root, "tenant-2"))).await;
    assert_eq!(other.result.disks[0].stats.unwrap().objects_fetched, 0);
}

/// The chunks a run read first come back as `hot`, for the next run to
/// fetch together as it opens the disk (eryx-disk's tests count that
/// they are), and a run given them finds its files as before.
#[tokio::test]
async fn a_hot_list_is_fetched_as_the_disk_opens() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || store.store("t");
    let made = exchange(
        channel.clone(),
        python(
            r"
import os
for i in range(50):
    os.makedirs(f'/mnt/v/d{i}')
    open(f'/mnt/v/d{i}/f', 'w').write(str(i) * 3000)
",
            vec![disk("/mnt/v", &[], s3())],
        ),
    )
    .await;
    stdout(&made.result);
    let root = made.result.disks[0].root.clone();
    let read = "print(sum(len(open(f'/mnt/v/d{i}/f').read()) for i in range(50)))";

    let cold = exchange(
        channel.clone(),
        python(read, vec![disk("/mnt/v", &root, s3())]),
    )
    .await;
    assert_eq!(stdout(&cold.result), "270000\n");
    let hot = cold.result.disks[0].hot.clone();
    assert!(!hot.is_empty() && hot.len() <= 128, "{hot:?}");

    let mut warm = disk("/mnt/v", &root, s3());
    warm.hot = hot.clone();
    let warm = exchange(channel, python(read, vec![warm])).await;
    assert_eq!(stdout(&warm.result), "270000\n");
    assert_eq!(warm.result.disks[0].hot, hot);
}

/// Two runs from one root each leave a version of their own: neither sees
/// the other's changes, and the client picks.
#[tokio::test]
async fn runs_from_one_root_do_not_see_each_other() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || store.store("t");
    let made = exchange(
        channel.clone(),
        python(
            "open('/mnt/v/shared', 'w').write('base')",
            vec![disk("/mnt/v", &[], s3())],
        ),
    )
    .await;
    let root = made.result.disks[0].root.clone();
    let write = |name: &'static str| {
        let (channel, root) = (channel.clone(), root.clone());
        async move {
            let code = format!(
                "import os, time\nopen('/mnt/v/{name}', 'w').write('{name}')\ntime.sleep(0.3)\n\
                 print(sorted(os.listdir('/mnt/v')))"
            );
            let request = python(&code, vec![disk("/mnt/v", &root, s3())]);
            exchange(channel, request).await
        }
    };
    let (one, two) = tokio::join!(write("one"), write("two"));
    assert_eq!(stdout(&one.result), "['one', 'shared']\n");
    assert_eq!(stdout(&two.result), "['shared', 'two']\n");
    let roots: Vec<_> = [&one, &two]
        .iter()
        .map(|run| run.result.disks[0].root.clone())
        .collect();
    assert!(roots[0] != roots[1] && roots[0] != root && roots[1] != root);
}

/// Symbolic and hard links work on a disk and are there in the next run.
/// A path's `..` and every link are resolved by the disk's filesystem, not
/// the server, and nothing links from one disk into another or out of it.
/// An absolute link is from the disk's root, wherever the disk is mounted.
#[tokio::test]
async fn links_work_on_a_disk_and_stay_on_it() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let made = exchange(
        channel.clone(),
        python(
            r"
import os
os.makedirs('/mnt/v/store/pkg')
open('/mnt/v/store/pkg/index.js', 'w').write('module.exports = 1\n')
os.makedirs('/mnt/v/app/node_modules')
os.symlink('../../store/pkg', '/mnt/v/app/node_modules/pkg')
os.symlink('/mnt/v/store', '/mnt/v/app/store')
os.link('/mnt/v/store/pkg/index.js', '/mnt/v/app/copy.js')
print(os.readlink('/mnt/v/app/node_modules/pkg'), open('/mnt/v/app/node_modules/pkg/index.js').read(), end='')
print(os.readlink('/mnt/v/app/store'), os.listdir('/mnt/v/app/store/pkg'))
print(os.stat('/mnt/v/app/copy.js').st_nlink, os.path.islink('/mnt/v/app/node_modules/pkg'))
import errno
for link in (lambda: os.link('/mnt/v/store/pkg/index.js', '/mnt/w/elsewhere.js'),
             lambda: os.symlink('/mnt/w', '/mnt/v/w'),
             lambda: os.symlink('/tmp', '/mnt/v/tmp')):
    try:
        link()
        print('linked')
    except OSError as e:
        print(errno.errorcode[e.errno])
",
            vec![
                disk("/mnt/v", &[], store.store("v")),
                disk("/mnt/w", &[], store.store("w")),
            ],
        ),
    )
    .await;
    assert_eq!(
        stdout(&made.result),
        "../../store/pkg module.exports = 1\n\
         /mnt/v/store ['index.js']\n\
         2 True\n\
         EXDEV\nEPERM\nEPERM\n"
    );
    let root = made.result.disks[0].root.clone();

    let again = exchange(
        channel,
        python(
            r"
import os
open('/mnt/elsewhere/app/copy.js', 'a').write('// changed\n')
print(open('/mnt/elsewhere/app/node_modules/pkg/index.js').read(), end='')
print(os.path.realpath('/mnt/elsewhere/app/node_modules/pkg'))
print(os.readlink('/mnt/elsewhere/app/store'), os.listdir('/mnt/elsewhere/app/store/pkg'))
os.remove('/mnt/elsewhere/app/node_modules/pkg')
print(os.path.exists('/mnt/elsewhere/store/pkg/index.js'))
",
            vec![disk("/mnt/elsewhere", &root, store.store("v"))],
        ),
    )
    .await;
    // One file under two names: a write through one is seen through the
    // other, and removing a link leaves what it led to. Mounted somewhere
    // else, the absolute link leads where it did.
    assert_eq!(
        stdout(&again.result),
        "module.exports = 1\n// changed\n\
         /mnt/elsewhere/store/pkg\n\
         /mnt/elsewhere/store ['index.js']\n\
         True\n"
    );
}

/// A disk can be made from a version in another store, a layer: what the
/// layer's version names is read from the layer's store, and what the runs
/// change is stored in the disk's own. Two tenants' disks made from one
/// layer share its objects, and its cached chunks, and nothing else.
#[tokio::test]
async fn a_disk_made_from_a_layer_stores_only_what_changed() {
    let store = ObjectServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let cache = eryx_disk::Cache::new(dir.path(), 1 << 30).unwrap();
    let channel = start_with(disks_service().with_cache(cache)).await;

    // The layer: a version of its own, in its own part of the store.
    let made = exchange(
        channel.clone(),
        python(
            r"
import os
os.makedirs('/mnt/v/lib')
for i in range(16):
    with open(f'/mnt/v/lib/m{i}.bin', 'wb') as f:
        f.write(bytes([i]) * 16 + os.urandom(262144))
",
            vec![disk("/mnt/v", &[], store.store("base"))],
        ),
    )
    .await;
    stdout(&made.result);
    let base = made.result.disks[0].root.clone();
    let base_puts = store.puts("base");
    let names = |prefix: &str| -> std::collections::HashSet<String> {
        let under = format!("/disks/{prefix}/");
        store
            .objects()
            .into_keys()
            .filter_map(|path| path.strip_prefix(&under).map(str::to_string))
            .collect()
    };
    let fork = |root: &[u8], tenant: &str| {
        let mut disk = disk("/mnt/v", root, store.store(tenant));
        disk.layers = vec![store.layer(&base, "base", "base")];
        disk.cache_key = tenant.to_string();
        vec![disk]
    };
    let read = "import os\nprint(len(os.listdir('/mnt/v/lib')), open('/mnt/v/lib/m7.bin', \
                'rb').read(1)[0])";

    // A tenant's disk starts as the layer's version itself.
    let first = exchange(
        channel.clone(),
        python(
            &format!(
                "{read}\nopen('/mnt/v/lib/m7.bin', 'wb').write(b'mine')\n\
                 open('/mnt/v/notes.md', 'w').write('kept')"
            ),
            fork(&base, "tenant-1"),
        ),
    )
    .await;
    assert_eq!(stdout(&first.result), "16 7\n");
    let left = &first.result.disks[0];
    assert!(left.changed && left.error.is_empty(), "{left:?}");
    // The layer's store got nothing, and the tenant's holds only what is
    // new: no object of the layer's was stored again.
    assert_eq!(store.puts("base"), base_puts);
    let (layer, tenant) = (names("base"), names("tenant-1"));
    assert!(tenant.contains(&hex_hash(&left.root)), "{tenant:?}");
    assert!(tenant.is_disjoint(&layer), "{tenant:?}");
    assert!(
        tenant.len() < layer.len(),
        "{} of {}",
        tenant.len(),
        layer.len()
    );

    // The next run reads from both, with the same layer.
    let second = exchange(
        channel.clone(),
        python(
            "import os\nprint(sorted(os.listdir('/mnt/v')), open('/mnt/v/lib/m7.bin', \
             'rb').read(), open('/mnt/v/lib/m8.bin', 'rb').read(1)[0], \
             open('/mnt/v/notes.md').read())",
            fork(&left.root, "tenant-1"),
        ),
    )
    .await;
    assert_eq!(
        stdout(&second.result),
        "['lib', 'notes.md'] b'mine' 8 kept\n"
    );
    assert!(!second.result.disks[0].changed);
    // Without the layer, what the version has of it is nowhere: reading it
    // fails as a store that lost it does.
    let alone = exchange(
        channel.clone(),
        python(
            r"
import errno
try:
    print(open('/mnt/v/lib/m8.bin', 'rb').read(1)[0])
except OSError as e:
    print(type(e).__name__, errno.errorcode[e.errno])
",
            vec![disk("/mnt/v", &left.root, store.store("tenant-1"))],
        ),
    )
    .await;
    assert_eq!(stdout(&alone.result), "OSError EIO\n");

    // Another tenant's disk made from the same layer: what the first one
    // read of it is in the cache under the layer's key, and what the first
    // one wrote is not there.
    let other = exchange(channel, python(read, fork(&base, "tenant-2"))).await;
    assert_eq!(stdout(&other.result), "16 7\n");
    let stats = other.result.disks[0].stats.unwrap();
    assert_eq!(stats.objects_fetched, 0, "{stats:?}");
    assert!(stats.cache_hits > 0, "{stats:?}");
    assert!(names("tenant-2").is_empty());
}

/// A disk is as large as it was made, and the code is told when it is
/// full: ENOSPC for a positional write, and as on a mount past its budget,
/// EIO for one through a stream. What fitted is kept.
#[tokio::test]
async fn a_full_disk_refuses_more() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || store.store("t");
    // 32 chunks of 64 KiB: two megabytes, names and all.
    let mut small = disk("/mnt/v", &[], s3());
    (small.size_bytes, small.chunk_bytes) = (2 << 20, 65536);
    let run = exchange(
        channel.clone(),
        python(
            r"
import errno, os
open('/mnt/v/kept', 'w').write('fits')
fd = os.open('/mnt/v/big', os.O_CREAT | os.O_WRONLY)
try:
    for i in range(64):
        os.pwrite(fd, os.urandom(65536), i * 65536)
    print('written')
except OSError as e:
    print(errno.errorcode[e.errno], i)
os.close(fd)
try:
    with open('/mnt/v/more', 'wb') as f:
        f.write(os.urandom(65536))
    print('written')
except OSError as e:
    print(errno.errorcode[e.errno])
print(open('/mnt/v/kept').read(), os.path.getsize('/mnt/v/big'))
",
            vec![small],
        ),
    )
    .await;
    // 32 chunks, less the few that hold the filesystem's own records. The
    // write that didn't fit wrote nothing.
    assert_eq!(stdout(&run.result), "ENOSPC 24\nEIO\nfits 1572864\n");
    let left = &run.result.disks[0];
    assert!(left.changed && left.error.is_empty(), "{left:?}");
    let stats = left.stats.unwrap();
    assert!(
        stats.chunks <= 32 && stats.free_bytes < 1 << 20,
        "{stats:?}"
    );

    let after = exchange(
        channel,
        python(
            "print(open('/mnt/v/kept').read())",
            vec![disk("/mnt/v", &left.root, s3())],
        ),
    )
    .await;
    assert_eq!(stdout(&after.result), "fits\n");
}

/// The operator's limits on what a disk may take: a filesystem that
/// needs more memory than it may have stops, and a store that takes too
/// long is not waited for. Each costs its run, not the disk or the
/// server.
#[tokio::test]
async fn a_disk_is_held_to_the_servers_limits() {
    let store = ObjectServer::start().await;
    let s3 = || store.store("t");
    let write = |root: &[u8]| {
        python(
            r"
import os
try:
    with open('/mnt/v/f', 'ab') as f:
        for _ in range(48):
            f.write(os.urandom(1 << 20))
    print('written')
except OSError as e:
    print(type(e).__name__)
",
            vec![disk("/mnt/v", root, s3())],
        )
    };
    let read = |root: &[u8]| {
        python(
            "import os; print(os.path.getsize('/mnt/v/f'))",
            vec![disk("/mnt/v", root, s3())],
        )
    };
    let made = exchange(start().await, write(&[])).await;
    assert_eq!(stdout(&made.result), "written\n");
    let root = made.result.disks[0].root.clone();
    let limited = |limits: DiskLimits| start_with(disks_service().with_limits(limits));

    // Too little memory for the filesystem to hold what it is writing.
    let tight = limited(DiskLimits {
        max_memory_bytes: 24 << 20,
        ..DiskLimits::default()
    })
    .await;
    let run = exchange(tight.clone(), write(&root)).await;
    assert_eq!(String::from_utf8_lossy(&run.result.stdout), "OSError\n");
    assert!(!run.result.success);
    let left = &run.result.disks[0];
    assert_eq!(
        left.error,
        "the disk's changes could not be stored: the filesystem has stopped"
    );
    assert!(!left.changed && left.root == root);
    // The next run has a filesystem of its own.
    let run = exchange(tight, read(&root)).await;
    assert_eq!(stdout(&run.result), "50331648\n");

    // A store that answers too slowly, for a disk to open or to store.
    let hurried = limited(DiskLimits {
        timeout: std::time::Duration::from_millis(400),
        ..DiskLimits::default()
    })
    .await;
    store.state.slow_gets.store(2000, Ordering::Relaxed);
    let run = exchange(hurried.clone(), read(&root)).await;
    assert_eq!(
        run.result.error,
        "disk /mnt/v could not be opened: it took too long to open"
    );
    store.state.slow_gets.store(0, Ordering::Relaxed);
    store.state.slow_puts.store(2000, Ordering::Relaxed);
    let run = exchange(
        hurried,
        python(
            "open('/mnt/v/small', 'w').write('x'); print('ran')",
            vec![disk("/mnt/v", &root, s3())],
        ),
    )
    .await;
    assert_eq!(String::from_utf8_lossy(&run.result.stdout), "ran\n");
    assert_eq!(
        run.result.error,
        "disk /mnt/v: the disk's changes could not be stored: they took too long to store"
    );
    assert_eq!(run.result.disks[0].root, root);
    store.state.slow_puts.store(0, Ordering::Relaxed);
}

/// A client that goes away mid-run gets nothing stored: the disk is where
/// it was, and the server serves the next run.
#[tokio::test]
async fn a_client_that_goes_away_leaves_the_disk_as_it_was() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let s3 = || store.store("t");
    let made = exchange(
        channel.clone(),
        python(
            "open('/mnt/v/f', 'w').write('before')",
            vec![disk("/mnt/v", &[], s3())],
        ),
    )
    .await;
    let root = made.result.disks[0].root.clone();
    let roots = |store: &ObjectServer| {
        store
            .objects()
            .values()
            .filter(|data| data.starts_with(b"EDM1"))
            .count()
    };
    let versions = roots(&store);

    Client::new(channel.clone())
        .disconnected_after(
            python(
                "import time\nopen('/mnt/v/f', 'w').write('during')\nprint('wrote', flush=True)\n\
                 time.sleep(30)",
                vec![disk("/mnt/v", &root, s3())],
            ),
            "wrote",
        )
        .await;
    // The run is stopped, and with it its disk: no version is made.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(roots(&store), versions);

    let after = exchange(
        channel,
        python(
            "print(open('/mnt/v/f').read())",
            vec![disk("/mnt/v", &root, s3())],
        ),
    )
    .await;
    assert_eq!(stdout(&after.result), "before\n");
}

/// The server as it is shipped, started with the flags an operator gives:
/// a disk filesystem, a store of its own and a cache. What a disk holds
/// is there for the next run, and for the server started again.
#[tokio::test]
async fn the_server_binary_serves_disks() {
    let dir = tempfile::tempdir().unwrap();
    let (store, cache) = (dir.path().join("store"), dir.path().join("cache"));
    let args = [
        "--disk-store-dir",
        store.to_str().unwrap(),
        "--disk-cache-dir",
        cache.to_str().unwrap(),
        "--disk-default-bytes",
        "1073741824",
        "--max-disks",
        "1",
    ];
    let keyed = |root: &[u8]| {
        let mut disk = disk("/mnt/home", root, server_store("tenant-1"));
        disk.cache_key = "tenant-1".to_string();
        vec![disk]
    };

    let mut server = common::ServerProcess::start_with_plugins(&args, &["s3"]).await;
    let info = eryx_server::proto::eryx::v1::eryx_client::EryxClient::new(server.channel.clone())
        .get_info(GetInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(info.capabilities.contains(&(Capability::Disks as i32)));
    assert_eq!(info.disk_store_plugins, ["s3"]);
    // --disk-store-plugin: a disk whose requests the plugin authorizes.
    let objects = ObjectServer::start().await;
    let signed = exchange(
        server.channel.clone(),
        python(
            "open('/mnt/home/a.txt', 'w').write('through a plugin')",
            vec![disk("/mnt/home", &[], objects.store("binary"))],
        ),
    )
    .await;
    stdout(&signed.result);
    assert!(objects.has("binary", &signed.result.disks[0].root));
    let first = exchange(
        server.channel.clone(),
        python(
            "open('/mnt/home/a.txt', 'w').write('from the binary')",
            keyed(&[]),
        ),
    )
    .await;
    stdout(&first.result);
    let left = &first.result.disks[0];
    assert!(left.changed, "{left:?}");
    // --disk-default-bytes: a gibibyte, less what an empty disk uses.
    let free = left.stats.unwrap().free_bytes;
    assert!((900 << 20..1 << 30).contains(&free), "{free}");
    assert!(store.join("tenant-1").join(hex_hash(&left.root)).is_file());
    assert!(std::fs::read_dir(&cache).unwrap().count() > 0);
    // --max-disks.
    let two = vec![
        disk("/mnt/a", &[], server_store("tenant-1")),
        disk("/mnt/b", &[], server_store("tenant-1")),
    ];
    let status = Client::new(server.channel.clone())
        .refused(python("", two))
        .await;
    assert_eq!(
        status.message(),
        "disks: a request can have at most 1 disks"
    );
    assert!(server.running());
    drop(server);

    // Another server on the same directories: the disk is as it was left,
    // read from the cache the first one filled.
    let server = common::ServerProcess::start(&args).await;
    let second = exchange(
        server.channel.clone(),
        python("print(open('/mnt/home/a.txt').read())", keyed(&left.root)),
    )
    .await;
    assert_eq!(stdout(&second.result), "from the binary\n");
    let stats = second.result.disks[0].stats.unwrap();
    assert_eq!(stats.objects_fetched, 0, "{stats:?}");
    assert!(stats.cache_hits > 0, "{stats:?}");
}

/// A disk's layers are held to the server's limit on a disk's size, as the
/// disk itself is: one whose own version is small but whose layer's is not
/// is refused before its code runs, on the layer's root alone.
#[tokio::test]
async fn a_layer_larger_than_the_server_takes_is_refused() {
    let store = ObjectServer::start().await;
    let channel = start().await;
    let make = |prefix: &str, size_bytes: u64| {
        let mut disk = disk("/mnt/v", &[], store.store(prefix));
        disk.size_bytes = size_bytes;
        python("open('/mnt/v/f', 'w').write('x')", vec![disk])
    };
    // A small disk of its own, and a large version to make it from.
    let small = exchange(channel.clone(), make("tenant", 16 << 20)).await;
    stdout(&small.result);
    let small = small.result.disks[0].root.clone();
    let large = exchange(channel.clone(), make("base", 64 << 30)).await;
    stdout(&large.result);
    let large = large.result.disks[0].root.clone();

    let limited = start_with(disks_service().with_limits(DiskLimits {
        max_bytes: 1 << 30,
        ..DiskLimits::default()
    }))
    .await;
    let mut layered = disk("/mnt/v", &small, store.store("tenant"));
    layered.layers = vec![store.layer(&large, "base", "")];
    let run = exchange(limited, python("print('ran')", vec![layered])).await;
    assert!(!run.result.success);
    assert!(run.result.stdout.is_empty());
    assert!(
        run.result.error.contains("larger than this server takes"),
        "{}",
        run.result.error
    );
}
