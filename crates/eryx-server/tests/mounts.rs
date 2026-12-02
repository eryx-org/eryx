//! End-to-end tests for client-served mounts (`ExecuteRequest.mounts`): the
//! test plays the client, answering the server's `FsRequest`s from a small
//! in-memory tree.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use eryx::{PoolConfig, Sandbox, SandboxPool};
use eryx_server::proto::eryx::v1::eryx_client::EryxClient;
use eryx_server::proto::eryx::v1::{
    CallbackDeclaration, CallbackOutcome, CallbackResponse, ClientMessage, ExecuteRequest,
    ExecuteResult, FileKind, FsAccess, FsChange, FsEntry, FsError, FsErrorCode, FsListing,
    FsMetadata, FsResponse, Language, Mount, SupportingFile, callback_response, client_message,
    fs_access, fs_change, fs_request, fs_response, server_message,
};
use eryx_server::service::EryxService;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Server};

/// What the client serves at `/mnt/repo`: path (relative to the mount) and
/// contents. `private/key` is refused: its stat fails.
fn tree() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("README.md", b"hello mounts\n".to_vec()),
        ("src/main.py", b"print('hi')\n".to_vec()),
        // Bigger than a block, so it's read in several
        (
            "big.bin",
            (0..300_000u32).map(|i| (i % 251) as u8).collect(),
        ),
        ("private/key", b"nope".to_vec()),
    ]
}

/// Answer one `FsRequest` from `tree`.
fn answer(op: fs_request::Op, path: &str) -> fs_response::Result {
    let files: Vec<(String, Vec<u8>)> = tree().into_iter().map(|(p, c)| (p.into(), c)).collect();
    answer_from(&files, op, path, &|_| false)
}

/// A file's metadata, with the version a client might attach: here just the
/// path
fn meta(p: &str, c: &[u8]) -> FsMetadata {
    FsMetadata {
        is_dir: false,
        size: c.len() as u64,
        modified: Some(1_700_000_000.0),
        version: Some(format!("v:{p}")),
    }
}

/// A directory's metadata, versioned like [`meta`]
fn dir(p: &str) -> FsMetadata {
    FsMetadata {
        is_dir: true,
        version: Some(format!("v:{p}/")),
        ..FsMetadata::default()
    }
}

/// Answer one `FsRequest` from `files`, nesting the listings of the
/// subdirectories `nest` takes in a listing's answer.
fn answer_from(
    files: &[(String, Vec<u8>)],
    op: fs_request::Op,
    path: &str,
    nest: &dyn Fn(&str) -> bool,
) -> fs_response::Result {
    let file = files.iter().find(|(p, _)| *p == path);
    let is_dir = path.is_empty()
        || files
            .iter()
            .any(|(p, _)| p.starts_with(&format!("{path}/")));
    let error = |code: FsErrorCode| {
        fs_response::Result::Error(FsError {
            code: code.into(),
            message: String::new(),
        })
    };
    match (op, file.map(|(p, c)| (p.as_str(), c))) {
        (_, Some(("private/key", _))) => error(FsErrorCode::PermissionDenied),
        (fs_request::Op::Stat(_), Some((p, c))) => fs_response::Result::Stat(meta(p, c)),
        (fs_request::Op::Stat(_), None) if is_dir => fs_response::Result::Stat(dir(path)),
        (fs_request::Op::List(_), None) if is_dir => {
            fs_response::Result::Listing(list(files, path, nest))
        }
        (fs_request::Op::List(_), Some(_)) => error(FsErrorCode::NotADirectory),
        (fs_request::Op::Read(read), Some((_, c))) => {
            let from = (read.offset as usize).min(c.len());
            let to = (from + read.len as usize).min(c.len());
            fs_response::Result::Data(c[from..to].to_vec())
        }
        (fs_request::Op::Read(_), None) if is_dir => error(FsErrorCode::IsADirectory),
        _ => error(FsErrorCode::NotFound),
    }
}

/// The listing of the directory `path` in `files`, with the listings of the
/// subdirectories `nest` takes nested in it.
fn list(files: &[(String, Vec<u8>)], path: &str, nest: &dyn Fn(&str) -> bool) -> FsListing {
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    let mut entries: Vec<FsEntry> = Vec::new();
    for (p, c) in files {
        let Some(rest) = p.strip_prefix(&prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((sub, _)) if !entries.iter().any(|e| e.name == sub) => {
                let sub_path = format!("{prefix}{sub}");
                entries.push(FsEntry {
                    name: sub.into(),
                    metadata: Some(dir(&sub_path)),
                    content: None,
                    listing: nest(&sub_path).then(|| list(files, &sub_path, nest)),
                });
            }
            Some(_) => {}
            None => entries.push(FsEntry {
                name: rest.into(),
                metadata: Some(meta(p, c)),
                // Small files come with the listing
                content: (c.len() < 64).then(|| c.clone()),
                listing: None,
            }),
        }
    }
    FsListing { entries }
}

async fn start_server() -> Channel {
    start_server_with(eryx_server::service::ServerLimits::default()).await
}

async fn start_server_with(limits: eryx_server::service::ServerLimits) -> Channel {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pool = SandboxPool::new(Sandbox::embedded(), PoolConfig::default().with_max_size(2))
        .await
        .unwrap();
    let service = EryxService::new(Arc::new(pool)).with_limits(limits);
    #[cfg(feature = "shell")]
    let service = {
        let create: eryx_server::service::PoolFactory = Arc::new(|| {
            Box::pin(async {
                let config = PoolConfig::default().with_max_size(2);
                Ok(Arc::new(
                    SandboxPool::new(Sandbox::embedded().shell(), config).await?,
                ))
            })
        });
        service.with_lazy_pool(eryx::Language::Shell, create)
    };
    #[cfg(feature = "javascript")]
    let service = {
        let create: eryx_server::service::PoolFactory = Arc::new(|| {
            Box::pin(async {
                let config = PoolConfig::default().with_max_size(2);
                Ok(Arc::new(
                    SandboxPool::new(Sandbox::embedded().javascript(), config).await?,
                ))
            })
        });
        service.with_lazy_pool(eryx::Language::JavaScript, create)
    };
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

/// Run `code` with `tree` mounted at `/mnt/repo`, answering the server's
/// file operations, and return the result and how many it asked for.
async fn run(channel: Channel, language: Language, code: &str) -> (ExecuteResult, usize) {
    let request = ExecuteRequest {
        code: code.to_string(),
        language: language.into(),
        mounts: vec![Mount {
            path: "/mnt/repo".into(),
            ..Mount::default()
        }],
        ..Default::default()
    };
    run_request(channel, request).await
}

/// Send `request`, answering the server's file operations from `tree`.
async fn run_request(channel: Channel, request: ExecuteRequest) -> (ExecuteResult, usize) {
    let (result, ops, changes, accesses) = exchange(channel, request).await;
    assert!(changes.is_empty(), "{changes:?}");
    assert!(accesses.is_empty(), "{accesses:?}");
    (result, ops)
}

/// Send `request`, answering the server's file operations from `tree` (and
/// any callback by suspending), and return the result, how many operations
/// it asked for, the changes it sent for writable mounts, and the accesses
/// it reported.
async fn exchange(
    channel: Channel,
    request: ExecuteRequest,
) -> (ExecuteResult, usize, Vec<FsChange>, Vec<FsAccess>) {
    exchange_with(channel, request, &|op, path| answer(op, path)).await
}

/// [`exchange`], answering the server's file operations with `answer`.
async fn exchange_with(
    channel: Channel,
    request: ExecuteRequest,
    answer: &(dyn Fn(fs_request::Op, &str) -> fs_response::Result + Sync),
) -> (ExecuteResult, usize, Vec<FsChange>, Vec<FsAccess>) {
    let mut client = EryxClient::new(channel);
    let (tx, rx) = mpsc::channel(16);
    let mount = request.mounts.first().map(|m| m.path.clone());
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
    let mut ops = 0;
    let mut changes = Vec::new();
    let mut accesses = Vec::new();
    while let Some(msg) = stream.message().await.unwrap() {
        match msg.message {
            Some(server_message::Message::FsRequest(req)) => {
                ops += 1;
                assert_eq!(Some(&req.mount), mount.as_ref());
                let result = answer(req.op.unwrap(), &req.path);
                tx.send(ClientMessage {
                    message: Some(client_message::Message::FsResponse(FsResponse {
                        op_id: req.op_id,
                        result: Some(result),
                    })),
                })
                .await
                .unwrap();
            }
            Some(server_message::Message::FsChange(change)) => {
                assert!(accesses.is_empty(), "an FsChange after an FsAccess");
                changes.push(change);
            }
            Some(server_message::Message::FsAccess(access)) => accesses.push(access),
            Some(server_message::Message::CallbackRequest(req)) => {
                tx.send(ClientMessage {
                    message: Some(client_message::Message::CallbackResponse(
                        CallbackResponse {
                            request_id: req.request_id,
                            outcome: CallbackOutcome::Suspend.into(),
                            result: Some(callback_response::Result::Error("later".into())),
                        },
                    )),
                })
                .await
                .unwrap();
            }
            Some(server_message::Message::ExecuteResult(result)) => {
                assert_eq!(result.fs_changes as usize, changes.len());
                assert_eq!(result.fs_accesses as usize, accesses.len());
                return (*result, ops, changes, accesses);
            }
            _ => {}
        }
    }
    panic!("the stream ended without an ExecuteResult");
}

fn stdout(result: &ExecuteResult) -> String {
    assert!(
        result.success,
        "{}\n{}",
        result.error,
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8_lossy(&result.stdout).into_owned()
}

#[tokio::test]
async fn python_reads_a_mount() {
    let channel = start_server().await;
    let code = r"
import os
print(sorted(os.listdir('/mnt/repo')))
print(open('/mnt/repo/README.md').read(), end='')
print(open('/mnt/repo/src/main.py').read(), end='')
data = open('/mnt/repo/big.bin', 'rb').read()
print(len(data), data == bytes(i % 251 for i in range(300_000)))
print(os.path.isdir('/mnt/repo/src'), os.path.getsize('/mnt/repo/README.md'))
for path, error in [('/mnt/repo/missing', FileNotFoundError), ('/mnt/repo/private/key', PermissionError)]:
    try:
        open(path).read()
    except error:
        print('refused', path)
try:
    open('/mnt/repo/new.txt', 'w')
except OSError:
    print('read-only')
";
    let (result, ops) = run(channel.clone(), Language::Python, code).await;
    assert_eq!(
        stdout(&result),
        "['README.md', 'big.bin', 'private', 'src']\n\
         hello mounts\n\
         print('hi')\n\
         300000 True\n\
         True 13\n\
         refused /mnt/repo/missing\n\
         refused /mnt/repo/private/key\n\
         read-only\n"
    );
    // The listings bring the small files: the rest is big.bin's blocks and
    // a few stats
    assert!(ops < 15, "{ops} file operations");

    // Supporting files and mounts together: the files' VFS and the mounts
    // are both there
    let request = ExecuteRequest {
        code: "import helper\nprint(helper.X, open('/mnt/repo/README.md').read(), end='')".into(),
        files: vec![SupportingFile {
            name: "helper.py".into(),
            content: "X = 42".into(),
            kind: FileKind::Module.into(),
        }],
        mounts: vec![Mount {
            path: "/mnt/repo".into(),
            ..Mount::default()
        }],
        ..Default::default()
    };
    let (result, _) = run_request(channel.clone(), request).await;
    assert_eq!(stdout(&result), "42 hello mounts\n");

    // A request without mounts has none, and never asks
    let request = ExecuteRequest {
        code: "import os\nprint(os.path.exists('/mnt/repo'))".into(),
        ..Default::default()
    };
    let (result, ops) = run_request(channel, request).await;
    assert_eq!(stdout(&result), "False\n");
    assert_eq!(ops, 0);
}

#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_reads_a_mount() {
    let channel = start_server().await;
    let code = r#"
for f in /mnt/repo/*; do echo "$f"; done
read -r line < /mnt/repo/README.md; echo "$line"
cat /mnt/repo/src/main.py
[ -d /mnt/repo/src ] && echo dir
echo x > /mnt/repo/new.txt 2>/dev/null || echo read-only
"#;
    let (result, _) = run(channel, Language::Shell, code).await;
    assert_eq!(
        stdout(&result),
        "/mnt/repo/README.md\n/mnt/repo/big.bin\n/mnt/repo/private\n/mnt/repo/src\n\
         hello mounts\n\
         print('hi')\n\
         dir\n\
         read-only\n"
    );
}

#[cfg(feature = "javascript")]
#[tokio::test]
async fn javascript_reads_a_mount() {
    let channel = start_server().await;
    let code = r"
        const fs = require('fs');
        console.log(fs.readdirSync('/mnt/repo').sort().join(','));
        console.log(fs.readFileSync('/mnt/repo/src/main.py', 'utf8').trim());
        console.log(fs.readFileSync('/mnt/repo/big.bin').length);
        try { fs.writeFileSync('/mnt/repo/new.txt', 'x') } catch (e) { console.log('read-only') }
    ";
    let (result, _) = run(channel, Language::Javascript, code).await;
    assert_eq!(
        stdout(&result),
        "README.md,big.bin,private,src\nprint('hi')\n300000\nread-only\n"
    );
}

/// With `--mount-root /workspace`, a mount can be at `/workspace` itself, and
/// `/mnt/` no longer takes mounts
#[tokio::test]
async fn the_operators_mount_root_applies() {
    let limits = eryx_server::service::ServerLimits {
        mount_roots: eryx_server::mounts::MountRoots::new(["/workspace".to_string()]).unwrap(),
        ..Default::default()
    };
    let channel = start_server_with(limits).await;
    let request = |path: &str| ExecuteRequest {
        code: "import os\nprint(sorted(os.listdir('/workspace')))\n\
               print(open('/workspace/README.md').read(), end='')"
            .into(),
        mounts: vec![Mount {
            path: path.into(),
            ..Mount::default()
        }],
        ..Default::default()
    };
    let (result, _) = run_request(channel.clone(), request("/workspace")).await;
    assert_eq!(
        stdout(&result),
        "['README.md', 'big.bin', 'private', 'src']\nhello mounts\n"
    );

    // A writable mount at the root: its changes are relative to it
    let writable = ExecuteRequest {
        code: "open('/workspace/new.txt', 'w').write('hi')".into(),
        mounts: vec![Mount {
            path: "/workspace".into(),
            writable: true,
            ..Mount::default()
        }],
        ..Default::default()
    };
    let (result, _, changes, _) = exchange(channel.clone(), writable).await;
    assert!(result.success, "{}", result.error);
    let changes: Vec<_> = changes
        .into_iter()
        .map(|c| (c.mount, c.path, c.change))
        .collect();
    assert!(
        matches!(
            &changes[..],
            [(mount, path, Some(fs_change::Change::Write(w)))]
                if mount == "/workspace" && path == "new.txt" && w.data == b"hi"
        ),
        "{changes:?}"
    );

    let mut client = EryxClient::new(channel);
    let (tx, rx) = mpsc::channel(1);
    tx.send(ClientMessage {
        message: Some(client_message::Message::ExecuteRequest(Box::new(request(
            "/mnt/repo",
        )))),
    })
    .await
    .unwrap();
    let status = client.execute(ReceiverStream::new(rx)).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("/workspace"), "{status:?}");
}

/// The operator's limits apply: more mounts than `max_mounts` are refused,
/// and file operations past `max_ops` fail
#[tokio::test]
async fn the_operators_mount_limits_apply() {
    let limits = eryx_server::service::ServerLimits {
        mounts: eryx_server::mounts::MountLimits {
            max_mounts: 1,
            max_ops: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    let channel = start_server_with(limits).await;

    let mut client = EryxClient::new(channel.clone());
    let (tx, rx) = mpsc::channel(1);
    let two = ["/mnt/a", "/mnt/b"].map(|path| Mount {
        path: path.into(),
        ..Mount::default()
    });
    tx.send(ClientMessage {
        message: Some(client_message::Message::ExecuteRequest(Box::new(
            ExecuteRequest {
                code: "print(1)".into(),
                mounts: two.to_vec(),
                ..Default::default()
            },
        ))),
    })
    .await
    .unwrap();
    let status = client.execute(ReceiverStream::new(rx)).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("at most 1"), "{status:?}");

    // Reading the tree needs more than two operations: the ones past the
    // limit fail without asking the client
    let code = r"
import os
try:
    for root, _, files in os.walk('/mnt/repo'):
        for name in files:
            open(os.path.join(root, name), 'rb').read()
except OSError:
    print('limited')
";
    let (result, ops) = run(channel, Language::Python, code).await;
    assert_eq!(stdout(&result), "limited\n");
    assert_eq!(ops, 2);
}

/// A run with `tree` mounted writable at `/mnt/repo`: its result and its
/// changes, as `(path, change)` with each file's chunks joined
async fn run_writable(
    channel: Channel,
    language: Language,
    code: &str,
) -> (ExecuteResult, Vec<(String, String)>) {
    let request = ExecuteRequest {
        code: code.to_string(),
        language: language.into(),
        mounts: vec![Mount {
            path: "/mnt/repo".into(),
            writable: true,
            ..Mount::default()
        }],
        ..Default::default()
    };
    let (result, _, changes, _) = exchange(channel, request).await;
    let mut out: Vec<(String, String)> = Vec::new();
    for change in changes {
        assert_eq!(change.mount, "/mnt/repo");
        match change.change.unwrap() {
            fs_change::Change::Remove(_) => out.push((change.path, "remove".into())),
            fs_change::Change::Mkdir(_) => out.push((change.path, "mkdir".into())),
            fs_change::Change::Write(write) => {
                let data = String::from_utf8_lossy(&write.data).into_owned();
                match out.last_mut() {
                    Some((path, text)) if write.offset > 0 && *path == change.path => {
                        text.push_str(&data);
                    }
                    _ => out.push((change.path, format!("write {data}"))),
                }
            }
        }
    }
    (result, out)
}

#[tokio::test]
async fn python_changes_a_writable_mount() {
    let channel = start_server().await;
    let code = r"
import errno, os, shutil
with open('/mnt/repo/README.md', 'a') as f:
    f.write('more\n')
open('/mnt/repo/src/main.py', 'w').write('print(2)\n')
os.makedirs('/mnt/repo/out/logs')
open('/mnt/repo/out/logs/run.txt', 'w').write('ok')
os.remove('/mnt/repo/big.bin')
os.rename('/mnt/repo/src/main.py', '/mnt/repo/main.py')
try:
    os.rename('/mnt/repo/src', '/mnt/repo/lib')
except OSError as e:
    print('exdev', e.errno == errno.EXDEV)
shutil.move('/mnt/repo/src', '/mnt/repo/lib')
print(sorted(os.listdir('/mnt/repo')))
print(open('/mnt/repo/README.md').read(), end='')
";
    let (result, changes) = run_writable(channel, Language::Python, code).await;
    assert_eq!(
        stdout(&result),
        "exdev True\n\
         ['README.md', 'lib', 'main.py', 'out', 'private']\n\
         hello mounts\nmore\n"
    );
    let changes: Vec<(&str, &str)> = changes
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    assert_eq!(
        changes,
        [
            ("src/main.py", "remove"),
            ("big.bin", "remove"),
            ("src", "remove"),
            ("lib", "mkdir"),
            ("out", "mkdir"),
            ("out/logs", "mkdir"),
            ("README.md", "write hello mounts\nmore\n"),
            ("main.py", "write print(2)\n"),
            ("out/logs/run.txt", "write ok"),
        ]
    );
}

#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_changes_a_writable_mount() {
    let channel = start_server().await;
    let code =
        "echo hi > /mnt/repo/new.txt; rm /mnt/repo/README.md; mkdir /mnt/repo/d; ls /mnt/repo";
    let (result, changes) = run_writable(channel, Language::Shell, code).await;
    assert_eq!(stdout(&result), "big.bin\nd\nnew.txt\nprivate\nsrc\n");
    assert_eq!(
        changes,
        [
            ("README.md".into(), "remove".into()),
            ("d".into(), "mkdir".into()),
            ("new.txt".into(), "write hi\n".into()),
        ]
    );
}

/// A failed run's changes still come, as far as it got
#[tokio::test]
async fn a_failed_runs_changes_still_come() {
    let channel = start_server().await;
    let code = "open('/mnt/repo/partial.txt', 'w').write('half')\nraise SystemExit(1)";
    let (result, changes) = run_writable(channel, Language::Python, code).await;
    assert!(!result.success);
    assert_eq!(changes, [("partial.txt".into(), "write half".into())]);
}

#[tokio::test]
async fn bad_mounts_are_refused() {
    let channel = start_server().await;
    let mut client = EryxClient::new(channel);
    let (tx, rx) = mpsc::channel(1);
    tx.send(ClientMessage {
        message: Some(client_message::Message::ExecuteRequest(Box::new(
            ExecuteRequest {
                code: "print(1)".into(),
                mounts: vec![Mount {
                    path: "/etc".into(),
                    ..Mount::default()
                }],
                ..Default::default()
            },
        ))),
    })
    .await
    .unwrap();
    let status = client.execute(ReceiverStream::new(rx)).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("/mnt/"), "{status:?}");
}

/// Run `request` with its mount reporting access, and return its result and
/// what it reported, as `(path, kind, version)`
async fn accessed(
    channel: Channel,
    mut request: ExecuteRequest,
) -> (ExecuteResult, Vec<(String, fs_access::Kind, String)>) {
    for mount in &mut request.mounts {
        mount.report_access = true;
    }
    let (result, _, _, accesses) = exchange(channel, request).await;
    let accesses = accesses
        .into_iter()
        .map(|a| {
            assert_eq!(a.mount, "/mnt/repo");
            {
                let kind = a.kind();
                (a.path, kind, a.version)
            }
        })
        .collect();
    (result, accesses)
}

fn mounted(language: Language, code: &str, writable: bool) -> ExecuteRequest {
    ExecuteRequest {
        code: code.into(),
        language: language.into(),
        mounts: vec![Mount {
            path: "/mnt/repo".into(),
            writable,
            ..Mount::default()
        }],
        ..Default::default()
    }
}

fn access(path: &str, kind: fs_access::Kind, version: &str) -> (String, fs_access::Kind, String) {
    (path.into(), kind, version.into())
}

use fs_access::Kind::{Listed, Missing, Read, Stated};

/// Only what the code used is reported: a listing's names, not the files it
/// brought; a file read from its inline content; a size; a missing path
#[tokio::test]
async fn python_reports_what_the_code_used() {
    let channel = start_server().await;
    let code = r"
import os
os.listdir('/mnt/repo')
os.listdir('/mnt/repo/src')
open('/mnt/repo/README.md').read()
os.path.getsize('/mnt/repo/big.bin')
os.path.exists('/mnt/repo/missing')
";
    let (result, accesses) = accessed(channel, mounted(Language::Python, code, false)).await;
    stdout(&result);
    assert_eq!(
        accesses,
        [
            access("", Listed, "v:/"),
            access("README.md", Read, "v:README.md"),
            access("big.bin", Stated, "v:big.bin"),
            access("missing", Missing, ""),
            access("src", Listed, "v:src/"),
        ]
    );
}

#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_reports_what_the_code_used() {
    let channel = start_server().await;
    // A glob reads only the directory's names; `ls` stats each entry too
    let code = "echo /mnt/repo/* > /dev/null; cat /mnt/repo/src/main.py > /dev/null";
    let (result, accesses) = accessed(channel, mounted(Language::Shell, code, false)).await;
    stdout(&result);
    assert_eq!(
        accesses,
        [
            access("", Listed, "v:/"),
            access("src/main.py", Read, "v:src/main.py"),
        ]
    );
}

/// On a writable mount, what the code reads back from its own writes isn't
/// reported, nor is copying a file up to append to it; what it creates is
/// missing
#[tokio::test]
async fn a_writable_mount_reports_only_the_clients_files() {
    let channel = start_server().await;
    let code = r"
import os
open('/mnt/repo/new.txt', 'w').write('x')
open('/mnt/repo/new.txt').read()
with open('/mnt/repo/README.md', 'a') as f:
    f.write('more')
open('/mnt/repo/README.md').read()
os.mkdir('/mnt/repo/out')
open('/mnt/repo/out/a', 'w').write('a')
";
    let (result, accesses) = accessed(channel, mounted(Language::Python, code, true)).await;
    stdout(&result);
    assert_eq!(
        accesses,
        [
            access("README.md", Stated, "v:README.md"),
            access("new.txt", Missing, ""),
            access("out", Missing, ""),
            access("out/a", Missing, ""),
        ]
    );
}

/// A path the code creates that the client doesn't have is reported as
/// missing, as its creation depends on it not being there: a run that only
/// creates still reports what it relied on. A path inside a directory the
/// code made is looked up on the client too, so it's missing as well
#[tokio::test]
async fn python_reports_the_paths_it_creates() {
    let channel = start_server().await;
    let code = r"
import os
open('/mnt/repo/new.md', 'w').write('x')
os.mkdir('/mnt/repo/d')
open('/mnt/repo/d/inner', 'w').write('y')
";
    let (result, accesses) = accessed(channel, mounted(Language::Python, code, true)).await;
    stdout(&result);
    assert_eq!(
        accesses,
        [
            access("d", Missing, ""),
            access("d/inner", Missing, ""),
            access("new.md", Missing, ""),
        ]
    );
}

#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_reports_the_paths_it_creates() {
    let channel = start_server().await;
    let code = "date > /mnt/repo/new.md; mkdir /mnt/repo/d; echo y > /mnt/repo/d/inner";
    let (result, accesses) = accessed(channel, mounted(Language::Shell, code, true)).await;
    stdout(&result);
    assert_eq!(
        accesses,
        [
            access("d", Missing, ""),
            access("d/inner", Missing, ""),
            access("new.md", Missing, ""),
        ]
    );
}

/// A failed run reports what it used, as its changes come; a suspended one
/// doesn't, as it starts again from the client's files
#[tokio::test]
async fn failed_runs_report_and_suspended_ones_dont() {
    let channel = start_server().await;
    let code = "open('/mnt/repo/README.md').read()\nraise SystemExit(1)";
    let (result, accesses) =
        accessed(channel.clone(), mounted(Language::Python, code, false)).await;
    assert!(!result.success);
    assert_eq!(accesses, [access("README.md", Read, "v:README.md")]);

    let code = "open('/mnt/repo/README.md').read()\nawait approve()";
    let mut request = mounted(Language::Python, code, true);
    request.callbacks = vec![CallbackDeclaration {
        command: false,
        name: "approve".into(),
        ..Default::default()
    }];
    let (result, accesses) = accessed(channel, request).await;
    assert!(result.suspended, "{}", result.error);
    assert!(accesses.is_empty(), "{accesses:?}");
    assert_eq!(result.fs_accesses, 0);
}

/// Past `max_access_entries` paths, the report is cut short and says so
#[tokio::test]
async fn the_access_report_is_bounded() {
    let limits = eryx_server::service::ServerLimits {
        mounts: eryx_server::mounts::MountLimits {
            max_access_entries: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    let channel = start_server_with(limits).await;
    let code = r"
for name in ['README.md', 'src/main.py', 'big.bin']:
    open('/mnt/repo/' + name, 'rb').read()
";
    let (result, accesses) = accessed(channel, mounted(Language::Python, code, false)).await;
    stdout(&result);
    assert!(result.fs_accesses_truncated);
    assert_eq!(accesses.len(), 2, "{accesses:?}");
}

/// Run `code` with `tree` mounted writable at `/mnt/repo` with a write
/// budget of `budget`, returning its output and changes
async fn run_budgeted(channel: Channel, budget: u64, code: &str) -> (ExecuteResult, Vec<FsChange>) {
    let request = ExecuteRequest {
        code: code.to_string(),
        mounts: vec![Mount {
            path: "/mnt/repo".into(),
            writable: true,
            max_write_bytes: Some(budget),
            ..Mount::default()
        }],
        ..Default::default()
    };
    let (result, _, changes, _) = exchange(channel, request).await;
    (result, changes)
}

/// A mount's write budget fails writes past it when they're made, but its
/// files stay readable and deletable. As with the server's limit, a
/// positional write fails with ENOSPC and a write through a stream with EIO
/// (see `vfs_correctness`).
#[tokio::test]
async fn a_mounts_write_budget_applies() {
    let channel = start_server().await;
    let code = r"
import errno, os
def write(path, data, mode='w'):
    try:
        with open(path, mode) as f:
            f.write(data)
        print('wrote', path)
    except OSError as e:
        print('full', path, errno.errorcode[e.errno])
write('/mnt/repo/a.txt', 'x' * 600)
write('/mnt/repo/b.txt', 'x' * 600)
fd = os.open('/mnt/repo/c.bin', os.O_CREAT | os.O_WRONLY)
try:
    os.pwrite(fd, b'x' * 600, 0)
except OSError as e:
    print('full', errno.errorcode[e.errno])
os.close(fd)
os.remove('/mnt/repo/c.bin')
# Writing part of a file the client served copies it whole
write('/mnt/repo/big.bin', b'y', 'r+b')
print(open('/mnt/repo/README.md').read(), end='')
# Deleting what the run wrote gives its space back
os.remove('/mnt/repo/a.txt')
write('/mnt/repo/b.txt', 'x' * 600)
os.remove('/mnt/repo/src/main.py')
";
    let (result, changes) = run_budgeted(channel.clone(), 1000, code).await;
    assert_eq!(
        stdout(&result),
        "wrote /mnt/repo/a.txt\n\
         full /mnt/repo/b.txt EIO\n\
         full ENOSPC\n\
         full /mnt/repo/big.bin EIO\n\
         hello mounts\n\
         wrote /mnt/repo/b.txt\n"
    );
    let paths: Vec<_> = changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["src/main.py", "b.txt"]);

    // With nothing left, the code still reads and deletes, and deleting what
    // it wrote gives the space back
    let code = r"
import errno, os
print(open('/mnt/repo/README.md').read(), end='')
for write in [lambda: open('/mnt/repo/new.txt', 'w'), lambda: os.mkdir('/mnt/repo/d')]:
    try:
        write()
    except OSError as e:
        print('full', errno.errorcode[e.errno])
os.remove('/mnt/repo/big.bin')
";
    let (result, changes) = run_budgeted(channel.clone(), 0, code).await;
    assert_eq!(stdout(&result), "hello mounts\nfull ENOSPC\nfull ENOSPC\n");
    let paths: Vec<_> = changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["big.bin"]);
}

/// A budget can't raise the server's limit
#[tokio::test]
async fn a_write_budget_only_lowers_the_servers_limit() {
    let limits = eryx_server::service::ServerLimits {
        mounts: eryx_server::mounts::MountLimits {
            max_write_bytes: 4096,
            ..Default::default()
        },
        ..Default::default()
    };
    let channel = start_server_with(limits).await;
    let code = r"
import errno
try:
    with open('/mnt/repo/large.txt', 'w') as f:
        f.write('x' * 8192)
except OSError as e:
    print('full', errno.errorcode[e.errno])
";
    let (result, _) = run_budgeted(channel.clone(), 1 << 30, code).await;
    assert_eq!(stdout(&result), "full EIO\n");

    // And it's only for writable mounts
    let mut client = EryxClient::new(channel);
    let (tx, rx) = mpsc::channel(1);
    tx.send(ClientMessage {
        message: Some(client_message::Message::ExecuteRequest(Box::new(
            ExecuteRequest {
                code: "print(1)".into(),
                mounts: vec![Mount {
                    path: "/mnt/repo".into(),
                    max_write_bytes: Some(1),
                    ..Mount::default()
                }],
                ..Default::default()
            },
        ))),
    })
    .await
    .unwrap();
    let status = client.execute(ReceiverStream::new(rx)).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("writable"), "{status:?}");
}

// ============================================================================
// Nested listings (`FsEntry.listing`)
// ============================================================================

/// `dirs` directories `d0`..., each with `subdirs` directories `e0`... of
/// two small files, and a file of their own.
fn wide_tree(dirs: usize, subdirs: usize) -> Vec<(String, Vec<u8>)> {
    let mut files = vec![("top.txt".to_string(), b"top".to_vec())];
    for d in 0..dirs {
        files.push((format!("d{d}/own.txt"), format!("own {d}").into_bytes()));
        for e in 0..subdirs {
            for x in 0..2 {
                let path = format!("d{d}/e{e}/x{x}.txt");
                files.push((path.clone(), path.into_bytes()));
            }
        }
    }
    files
}

/// What a client asked for, as `list <path>`, `stat <path>` or `read <path>`.
type Asked = std::sync::Mutex<Vec<String>>;

/// Run `request`, answering from `files` and nesting the listings `nest`
/// takes: the result, what was asked for, and the changes.
async fn run_nested(
    channel: Channel,
    request: ExecuteRequest,
    files: &[(String, Vec<u8>)],
    nest: &(dyn Fn(&str) -> bool + Sync),
) -> (ExecuteResult, Vec<String>, Vec<FsChange>) {
    let asked = Asked::default();
    let answer = |op: fs_request::Op, path: &str| {
        let kind = match &op {
            fs_request::Op::Stat(_) => "stat",
            fs_request::Op::List(_) => "list",
            fs_request::Op::Read(_) => "read",
        };
        asked.lock().unwrap().push(format!("{kind} {path}"));
        answer_from(files, op, path, nest)
    };
    let (result, _, changes, _) = exchange_with(channel, request, &answer).await;
    (result, asked.into_inner().unwrap(), changes)
}

fn lists(asked: &[String]) -> Vec<&str> {
    asked
        .iter()
        .filter_map(|a| a.strip_prefix("list "))
        .collect()
}

const WALK: &str = r"
import os
for root, dirs, files in sorted(os.walk('/mnt/repo')):
    dirs.sort()
    for name in sorted(files):
        path = os.path.join(root, name)
        print(path, os.path.getsize(path), open(path).read())
";

/// A client that nests every listing in the root's answers a whole walk,
/// stats and reads included, with one request
#[tokio::test]
async fn python_walks_nested_listings_with_one_request() {
    let channel = start_server().await;
    let files = wide_tree(3, 2);
    let request = || mounted(Language::Python, WALK, false);
    let (flat, flat_asked, _) = run_nested(channel.clone(), request(), &files, &|_| false).await;
    let (nested, asked, _) = run_nested(channel, request(), &files, &|_| true).await;
    assert_eq!(stdout(&nested), stdout(&flat));
    assert!(stdout(&nested).contains("/mnt/repo/d2/e1/x1.txt 12 d2/e1/x1.txt\n"));
    assert_eq!(lists(&flat_asked).len(), 1 + 3 + 3 * 2, "{flat_asked:?}");
    assert_eq!(lists(&asked), [""], "{asked:?}");
    assert!(
        asked.len() <= 2,
        "the listing, and the mount's stat: {asked:?}"
    );
}

#[cfg(feature = "shell")]
#[tokio::test]
async fn ls_r_walks_nested_listings_with_one_request() {
    let channel = start_server().await;
    let files = wide_tree(3, 2);
    let request = || mounted(Language::Shell, "ls -R /mnt/repo", false);
    let (flat, flat_asked, _) = run_nested(channel.clone(), request(), &files, &|_| false).await;
    let (nested, asked, _) = run_nested(channel, request(), &files, &|_| true).await;
    assert_eq!(stdout(&nested), stdout(&flat));
    assert!(stdout(&nested).contains("/mnt/repo/d1/e0:\nx0.txt\nx1.txt\n"));
    assert_eq!(lists(&flat_asked).len(), 10, "{flat_asked:?}");
    assert_eq!(lists(&asked), [""], "{asked:?}");
}

/// Directories the client leaves out are listed with requests of their own
#[tokio::test]
async fn a_partly_nested_tree_asks_for_the_rest() {
    let channel = start_server().await;
    let files = wide_tree(3, 2);
    let request = mounted(Language::Python, WALK, false);
    // Everything but d1 and what's in it
    let nest = |p: &str| p != "d1" && !p.starts_with("d1/");
    let (result, asked, _) = run_nested(channel, request, &files, &nest).await;
    assert!(stdout(&result).contains("/mnt/repo/d1/e1/x0.txt 12 d1/e1/x0.txt\n"));
    let mut listed = lists(&asked);
    listed.sort_unstable();
    assert_eq!(listed, ["", "d1", "d1/e0", "d1/e1"]);
}

/// Nested entries count towards the per-directory entries and the listing
/// bytes: past either, the answer fails as a top-level listing would
#[tokio::test]
async fn nested_listings_count_towards_the_listing_limits() {
    let code = r"
import os
try:
    os.listdir('/mnt/repo')
    print('listed')
except OSError:
    print('limited')
";
    let files = wide_tree(1, 4);
    for (mounts, nested) in [
        // The root and d0 have two entries; d0/e* has four (d0 has five)
        (
            eryx_server::mounts::MountLimits {
                max_dir_entries: 4,
                ..Default::default()
            },
            "limited",
        ),
        // The root alone fits, the tree doesn't
        (
            eryx_server::mounts::MountLimits {
                max_listing_bytes: 400,
                ..Default::default()
            },
            "limited",
        ),
    ] {
        let limits = eryx_server::service::ServerLimits {
            mounts,
            ..Default::default()
        };
        let channel = start_server_with(limits).await;
        let request = || mounted(Language::Python, code, false);
        let (flat, ..) = run_nested(channel.clone(), request(), &files, &|_| false).await;
        assert_eq!(stdout(&flat), "listed\n", "{mounts:?}");
        let (result, ..) = run_nested(channel, request(), &files, &|_| true).await;
        assert_eq!(stdout(&result), format!("{nested}\n"), "{mounts:?}");
    }
}

/// A malformed nested listing fails the listing it came in, and the run
/// goes on
#[tokio::test]
async fn a_malformed_nested_listing_fails_its_answer() {
    let channel = start_server().await;
    let code = r"
import os
try:
    os.listdir('/mnt/repo')
except OSError:
    print('refused')
print(open('/mnt/repo/README.md').read(), end='')
";
    let answer = |op: fs_request::Op, path: &str| match (&op, path) {
        (fs_request::Op::List(_), "") => {
            let mut listing = list(&tree_files(), "", &|_| false);
            // A listing on a file
            let readme = listing.entries.iter_mut().find(|e| e.name == "README.md");
            readme.unwrap().listing = Some(FsListing::default());
            fs_response::Result::Listing(listing)
        }
        _ => answer(op, path),
    };
    let request = mounted(Language::Python, code, false);
    let (result, ..) = exchange_with(channel, request, &answer).await;
    assert_eq!(stdout(&result), "refused\nhello mounts\n");
}

fn tree_files() -> Vec<(String, Vec<u8>)> {
    tree().into_iter().map(|(p, c)| (p.into(), c)).collect()
}

/// A writable mount's overlay merges nested listings as it does fetched
/// ones, deletions included. (Before the root is listed, nothing nested is
/// known: changes made first look their paths up with requests.)
#[tokio::test]
async fn a_writable_mount_merges_nested_listings() {
    let channel = start_server().await;
    let code = r"
import os, shutil
list(os.walk('/mnt/repo'))
open('/mnt/repo/d0/e0/new.txt', 'w').write('new')
os.remove('/mnt/repo/d0/e1/x0.txt')
shutil.rmtree('/mnt/repo/d1')
print(sorted(os.listdir('/mnt/repo')))
print(sorted(os.listdir('/mnt/repo/d0/e0')), sorted(os.listdir('/mnt/repo/d0/e1')))
print(sum(len(f) for _, _, f in os.walk('/mnt/repo')))
";
    let files = wide_tree(2, 2);
    let request = mounted(Language::Python, code, true);
    let (result, asked, changes) = run_nested(channel, request, &files, &|_| true).await;
    assert_eq!(
        stdout(&result),
        "['d0', 'top.txt']\n\
         ['new.txt', 'x0.txt', 'x1.txt'] ['x1.txt']\n\
         6\n"
    );
    assert_eq!(lists(&asked), [""], "{asked:?}");
    let mut changes: Vec<String> = changes
        .into_iter()
        .map(|c| match c.change.unwrap() {
            fs_change::Change::Remove(_) => format!("remove {}", c.path),
            fs_change::Change::Mkdir(_) => format!("mkdir {}", c.path),
            fs_change::Change::Write(w) => {
                format!("write {} {}", c.path, String::from_utf8_lossy(&w.data))
            }
        })
        .collect();
    changes.sort_unstable();
    let mut want = vec![
        "remove d0/e1/x0.txt".to_string(),
        "remove d1".into(),
        "write d0/e0/new.txt new".into(),
    ];
    for path in ["d1/own.txt", "d1/e0", "d1/e1"].into_iter().chain([
        "d1/e0/x0.txt",
        "d1/e0/x1.txt",
        "d1/e1/x0.txt",
        "d1/e1/x1.txt",
    ]) {
        want.push(format!("remove {path}"));
    }
    want.sort_unstable();
    assert_eq!(changes, want);
}

/// One answer is one operation however many listings it nests, so a tree
/// of more directories than --max-mount-ops can be walked
#[tokio::test]
async fn a_nested_answer_is_one_operation() {
    let channel = start_server().await;
    let files = wide_tree(40, 30);
    let code = r"
import os
dirs = files = 0
for root, ds, fs in os.walk('/mnt/repo'):
    dirs += 1
    for name in fs:
        files += len(open(os.path.join(root, name), 'rb').read()) > 0
print(dirs, files)
";
    let request = mounted(Language::Python, code, false);
    let (result, asked, _) = run_nested(channel, request, &files, &|_| true).await;
    assert_eq!(
        stdout(&result),
        format!("{} {}\n", 1 + 40 + 40 * 30, files.len())
    );
    assert_eq!(lists(&asked), [""], "{asked:?}");
}

/// WASI has no file modes, so what a run can write is what `access(W_OK)`
/// says: its mount's writability, which `ls -l` shows as the modes it would
/// have on an ordinary filesystem
#[tokio::test]
async fn access_follows_the_mounts_writability() {
    let channel = start_server().await;
    let code = r"
import os
print([os.access(p, os.W_OK) for p in ['/mnt/repo', '/mnt/repo/README.md', '/mnt/repo/src', '/tmp']])
";
    let (result, _) = run(channel.clone(), Language::Python, code).await;
    assert_eq!(stdout(&result), "[False, False, False, True]\n");
    let (result, _) = run_writable(channel, Language::Python, code).await;
    assert_eq!(stdout(&result), "[True, True, True, True]\n");
}

#[cfg(feature = "shell")]
#[tokio::test]
async fn ls_shows_the_mounts_writability() {
    let channel = start_server().await;
    let code = "ls -ld /dev/null /mnt/repo /mnt/repo/README.md /tmp | cut -c1-10";
    let (result, _) = run(channel.clone(), Language::Shell, code).await;
    assert_eq!(
        stdout(&result),
        "crw-rw-rw-\ndr-xr-xr-x\n-r--r--r--\ndrwxr-xr-x\n"
    );
    let (result, _) = run_writable(channel.clone(), Language::Shell, code).await;
    assert_eq!(
        stdout(&result),
        "crw-rw-rw-\ndrwxr-xr-x\n-rw-r--r--\ndrwxr-xr-x\n"
    );

    // Checking each entry's writability costs no more file operations
    let (_, plain) = run(channel.clone(), Language::Shell, "ls /mnt/repo").await;
    let (_, long) = run(channel, Language::Shell, "ls -l /mnt/repo").await;
    assert_eq!(long, plain);
}

/// A server whose shell runs `cat` from this build's coreutils, with
/// `host` mounted read-only at `/deps` for it alone, as
/// `--shell-command-mount cat=HOST:/deps` registers it.
#[cfg(feature = "shell")]
async fn start_server_with_command_mount(
    limits: eryx_server::service::ServerLimits,
    host: &std::path::Path,
) -> Channel {
    let coreutils =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../eryx-runtime/coreutils.cwasm");
    // SAFETY: this build's own precompiled coreutils, which the server's
    // embedded shell commands come from too.
    let cat = unsafe { eryx::Command::from_precompiled_file(&coreutils) }
        .unwrap()
        .with_mount(eryx::session::VolumeMount::read_only(host, "/deps"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pool = SandboxPool::new(Sandbox::embedded(), PoolConfig::default().with_max_size(1))
        .await
        .unwrap();
    let create: eryx_server::service::PoolFactory = Arc::new(move || {
        let builder = Sandbox::embedded().shell().with_command("cat", cat.clone());
        Box::pin(async move {
            let config = PoolConfig::default().with_max_size(1);
            Ok(Arc::new(SandboxPool::new(builder, config).await?))
        })
    });
    let service = EryxService::new(Arc::new(pool))
        .with_limits(limits)
        .with_lazy_pool(eryx::Language::Shell, create)
        .into_server();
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

/// A command's host-directory mount (`--shell-command-mount`) is read by the
/// server itself: reading it asks the client nothing and takes nothing from
/// the limits on client-served mounts, so a request's own mount keeps its
/// whole budget, down to exactly what reading it needs.
#[cfg(feature = "shell")]
#[tokio::test]
async fn command_host_mounts_take_nothing_from_client_mount_limits() {
    let deps = tempfile::tempdir().unwrap();
    for i in 0..20 {
        std::fs::write(deps.path().join(format!("f{i}")), "x".repeat(4096)).unwrap();
    }
    let client_only = "cat /mnt/repo/README.md";
    let both = "for i in $(seq 0 19); do cat /deps/f$i; done | wc -c; cat /mnt/repo/README.md";

    let channel =
        start_server_with_command_mount(eryx_server::service::ServerLimits::default(), deps.path())
            .await;
    let (result, needed) = run(channel.clone(), Language::Shell, client_only).await;
    assert_eq!(stdout(&result), "hello mounts\n");
    let (result, ops) = run(channel, Language::Shell, both).await;
    assert_eq!(stdout(&result), "81920\nhello mounts\n");
    assert_eq!(ops, needed, "reading /deps asked the client");

    let limits = eryx_server::service::ServerLimits {
        mounts: eryx_server::mounts::MountLimits {
            max_ops: u32::try_from(needed).unwrap(),
            // Under the 80 KiB the host reads move, so neither fits if
            // they count.
            max_transfer_bytes: 64 * 1024,
            max_cache_bytes: 64 * 1024,
            ..Default::default()
        },
        ..Default::default()
    };
    let channel = start_server_with_command_mount(limits, deps.path()).await;
    let (result, ops) = run(channel, Language::Shell, both).await;
    assert_eq!(stdout(&result), "81920\nhello mounts\n");
    assert_eq!(ops, needed);
}

/// A writable mount of an empty tree, a fresh workspace, is there from the
/// start: the shell can `cd` into it, make directories and `cd` into them,
/// and only a directory that isn't there fails, with ENOENT.
#[cfg(feature = "shell")]
#[tokio::test]
async fn an_empty_writable_mount_is_usable_at_once() {
    let channel = start_server().await;
    let request = ExecuteRequest {
        code: "cd /mnt/repo && pwd && mkdir -p a/b && cd a/b && pwd && echo hi > f && cat f; \
               cd /mnt/repo/missing; echo \"rc=$?\""
            .to_string(),
        language: Language::Shell.into(),
        mounts: vec![Mount {
            path: "/mnt/repo".into(),
            writable: true,
            ..Mount::default()
        }],
        ..Default::default()
    };
    let (result, _, changes, _) = exchange_with(channel, request, &|op, path| {
        answer_from(&[], op, path, &|_| false)
    })
    .await;
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.success, "{}: {stderr}", result.error);
    assert_eq!(
        String::from_utf8_lossy(&result.stdout),
        "/mnt/repo\n/mnt/repo/a/b\nhi\nrc=1\n",
        "{stderr}"
    );
    assert!(stderr.contains("No such file or directory"), "{stderr}");
    let paths: Vec<_> = changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["a", "a/b", "a/b/f"]);
}

/// `request` with `tree` mounted writable at `/mnt/repo` and the code
/// started in `working_dir`.
fn in_dir(language: Language, code: &str, working_dir: &str) -> ExecuteRequest {
    ExecuteRequest {
        working_dir: working_dir.into(),
        ..mounted(language, code, true)
    }
}

/// With working_dir, the shell starts there, with PWD set: relative paths,
/// such as a `mkdir`, land in the mount, and a child command starts there too.
#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_starts_in_the_working_dir() {
    let channel = start_server().await;
    let code = r#"pwd; echo "$PWD"; mkdir x; read -r line < README.md; echo "$line"; bash -c 'pwd; cat src/main.py'"#;
    let (result, _, changes, _) =
        exchange(channel.clone(), in_dir(Language::Shell, code, "/mnt/repo")).await;
    assert_eq!(
        stdout(&result),
        "/mnt/repo\n/mnt/repo\nhello mounts\n/mnt/repo\nprint('hi')\n"
    );
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].path, "x");

    // Unset, it's `/` as before.
    let (result, _) = run(channel, Language::Shell, r#"pwd; echo "$PWD""#).await;
    assert_eq!(stdout(&result), "/\n/\n");
}

/// With working_dir, Python starts there: `os.getcwd()`, `PWD` and relative
/// paths.
#[tokio::test]
async fn python_starts_in_the_working_dir() {
    let channel = start_server().await;
    let code = "import os\nprint(os.getcwd(), os.environ['PWD'])\n\
                print(open('README.md').read(), end='')\nos.mkdir('x')";
    let (result, _, changes, _) =
        exchange(channel.clone(), in_dir(Language::Python, code, "/mnt/repo")).await;
    assert_eq!(stdout(&result), "/mnt/repo /mnt/repo\nhello mounts\n");
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].path, "x");

    let (result, _) = run(channel, Language::Python, "import os\nprint(os.getcwd())").await;
    assert_eq!(stdout(&result), "/\n");
}

/// A working_dir that doesn't exist fails the run before the code, saying
/// which directory.
#[tokio::test]
async fn a_missing_working_dir_fails_the_run() {
    let channel = start_server().await;
    let shell = cfg!(feature = "shell").then_some((Language::Shell, "echo ran"));
    for (language, code) in [Some((Language::Python, "print('ran')")), shell]
        .into_iter()
        .flatten()
    {
        let (result, _, _, _) =
            exchange(channel.clone(), in_dir(language, code, "/mnt/repo/nope")).await;
        assert!(!result.success, "{language:?}");
        assert!(
            result.stdout.is_empty(),
            "{language:?}: {:?}",
            result.stdout
        );
        let said = format!(
            "{}{}",
            result.error,
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(said.contains("/mnt/repo/nope"), "{language:?}: {said}");
    }
}

/// A working_dir that isn't a normal absolute path, or one for JavaScript,
/// is refused.
#[tokio::test]
async fn bad_working_dirs_are_refused() {
    let channel = start_server().await;
    let javascript = cfg!(feature = "javascript").then_some((Language::Javascript, "/mnt/repo"));
    let cases = [
        (Language::Python, "mnt/repo"),
        (Language::Python, "/mnt/repo/"),
        (Language::Python, "/mnt/../etc"),
        (Language::Python, "/mnt/./repo"),
    ];
    for (language, dir) in cases.into_iter().chain(javascript) {
        let mut client = EryxClient::new(channel.clone());
        let (tx, rx) = mpsc::channel(1);
        tx.send(ClientMessage {
            message: Some(client_message::Message::ExecuteRequest(Box::new(in_dir(
                language, "1", dir,
            )))),
        })
        .await
        .unwrap();
        let status = client.execute(ReceiverStream::new(rx)).await.unwrap_err();
        assert_eq!(
            status.code(),
            tonic::Code::InvalidArgument,
            "{dir}: {status:?}"
        );
        assert!(status.message().contains("working_dir"), "{status:?}");
    }
}
