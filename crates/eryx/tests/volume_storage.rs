//! Sandboxed programs with their files in a volume: numbered chunks of bytes
//! that the host stores and never reads, with the filesystem a WebAssembly
//! guest of its own (`eryx_vfs::VolumeStorage`).
//!
//! The filesystem guest (crates/eryx-guest-fs) is built on first use, which
//! needs `rustup target add wasm32-unknown-unknown`.
//!
//! ```sh
//! cargo nextest run -p eryx --features embedded,shell,unstable-vfs --test volume_storage
//! ```
#![cfg(all(feature = "embedded", feature = "unstable-vfs"))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use eryx::{Sandbox, VolumeMount};
use eryx_vfs::{VfsStorage, VolumeFs, VolumeMountOptions, VolumeStorage};
use eryx_volume::{Geometry, Hash, MemoryObjects, Volume, VolumeOptions};

/// A gibibyte of megabyte chunks.
const GEOMETRY: Geometry = Geometry {
    chunk_max: (1 << 20) + 1,
    chunk_count: 1024,
};

fn guest() -> &'static VolumeFs {
    static GUEST: OnceLock<VolumeFs> = OnceLock::new();
    GUEST.get_or_init(|| {
        let manifest =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../eryx-guest-fs/Cargo.toml");
        let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("eryx-guest-fs");
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--release", "--locked"])
            .args(["--target", "wasm32-unknown-unknown", "--manifest-path"])
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("running cargo");
        assert!(
            status.success(),
            "building the filesystem guest failed; is the wasm32-unknown-unknown target \
             installed (`rustup target add wasm32-unknown-unknown`)?"
        );
        let module =
            std::fs::read(target_dir.join("wasm32-unknown-unknown/release/eryx_guest_fs.wasm"))
                .unwrap();
        // As `wasm-tools component new` makes it.
        let component = wit_component_wasmtime::ComponentEncoder::default()
            .module(&module)
            .unwrap()
            .validate(true)
            .encode()
            .unwrap();
        VolumeFs::new(&component).unwrap()
    })
}

/// A version of a volume (a new one for `None`), mounted at `/workspace`.
async fn mount(objects: &Arc<MemoryObjects>, root: Option<Hash>) -> Arc<VolumeStorage<Volume>> {
    let options = VolumeOptions::default();
    let volume = match root {
        Some(root) => Volume::open(objects.clone(), root, options).await.unwrap(),
        None => Volume::create(objects.clone(), GEOMETRY, options),
    };
    let mount = VolumeMountOptions {
        format: root.is_none(),
        ..VolumeMountOptions::default()
    };
    let storage = VolumeStorage::mount(guest(), volume, "/workspace", mount)
        .await
        .unwrap();
    Arc::new(storage)
}

/// Unmount, and land what the run left as the volume's next version.
async fn finish(storage: &VolumeStorage<Volume>) -> Option<Hash> {
    let unmounted = storage.unmount().await.unwrap();
    unmounted.synced.unwrap();
    eprintln!(
        "the filesystem had {} MiB of memory at most",
        unmounted.memory_peak >> 20
    );
    unmounted.device.finish().await.unwrap().root
}

/// Python reads and writes files on a volume, and the next run finds them.
#[tokio::test]
async fn python_keeps_its_files_in_a_volume() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = mount(&objects, None).await;
    let sandbox = Sandbox::embedded()
        .with_volume(VolumeMount::storage("/workspace", storage.clone()))
        .build()
        .unwrap();
    let result = sandbox
        .execute(
            r#"
import os, json
os.makedirs('/workspace/pkg/sub')
with open('/workspace/pkg/data.json', 'w') as f:
    json.dump({'answer': 42}, f)
with open('/workspace/pkg/sub/big.bin', 'wb') as f:
    for i in range(48):
        f.write(bytes([i]) * 65536)
with open('/workspace/notes.md', 'a') as f:
    f.write('first\n')
with open('/workspace/notes.md', 'a') as f:
    f.write('second\n')
os.rename('/workspace/pkg/data.json', '/workspace/pkg/sub/moved.json')
with open('/workspace/pkg/sub/big.bin', 'r+b') as f:
    f.seek(65536 * 3 + 5)
    f.write(b'patched')
    f.truncate(65536 * 40)
open('/workspace/gone', 'w').write('x')
os.remove('/workspace/gone')
print(sorted(os.listdir('/workspace')), sorted(os.listdir('/workspace/pkg/sub')))
print(os.path.getsize('/workspace/pkg/sub/big.bin'), os.path.isdir('/workspace/pkg'))
for root, dirs, files in os.walk('/workspace'):
    print(root, sorted(dirs), sorted(files))
try:
    os.rmdir('/workspace/pkg')
except OSError as e:
    print(type(e).__name__)
"#,
        )
        .await
        .unwrap();
    assert!(result.stderr_text().is_empty(), "{}", result.stderr_text());
    assert_eq!(
        result.stdout_text(),
        "['notes.md', 'pkg'] ['big.bin', 'moved.json']\n\
         2621440 True\n\
         /workspace ['pkg'] ['notes.md']\n\
         /workspace/pkg ['sub'] []\n\
         /workspace/pkg/sub [] ['big.bin', 'moved.json']\n\
         OSError\n"
    );
    drop(sandbox);
    assert!(storage.check(true).await.unwrap().is_empty());
    let root = finish(&storage).await.expect("the run changed the volume");

    // Another run, another sandbox, the same volume a version later.
    let storage = mount(&objects, Some(root)).await;
    let sandbox = Sandbox::embedded()
        .with_volume(VolumeMount::storage("/workspace", storage.clone()))
        .build()
        .unwrap();
    let result = sandbox
        .execute(
            r#"
import json
print(open('/workspace/notes.md').read(), end='')
print(json.load(open('/workspace/pkg/sub/moved.json')))
data = open('/workspace/pkg/sub/big.bin', 'rb').read()
print(len(data), data[65536 * 3 + 5:65536 * 3 + 12], data[65536 * 39], data[0])
"#,
        )
        .await
        .unwrap();
    assert_eq!(
        result.stdout_text(),
        "first\nsecond\n{'answer': 42}\n2621440 b'patched' 39 0\n"
    );
    drop(sandbox);
    // It only read: there is no new version to land.
    assert_eq!(finish(&storage).await, None);
}

/// A volume mounted read-only takes no writes, and its run lands nothing.
#[tokio::test]
async fn python_cannot_change_a_read_only_volume() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = mount(&objects, None).await;
    storage.write("/workspace/f", b"kept").await.unwrap();
    let root = finish(&storage).await.unwrap();

    let storage = mount(&objects, Some(root)).await;
    let sandbox = Sandbox::embedded()
        .with_volume(VolumeMount::read_only_storage(
            "/workspace",
            storage.clone(),
        ))
        .build()
        .unwrap();
    let result = sandbox
        .execute(
            r#"
print(open('/workspace/f').read())
for change in (lambda: open('/workspace/f', 'w'), lambda: open('/workspace/g', 'w')):
    try:
        change()
        print('changed')
    except OSError as e:
        print(type(e).__name__)
"#,
        )
        .await
        .unwrap();
    assert_eq!(
        result.stdout_text(),
        "kept\nPermissionError\nPermissionError\n"
    );
    drop(sandbox);
    assert_eq!(finish(&storage).await, None);
}

/// The shell and its commands (uutils coreutils, each a child process of its
/// own) work on a volume as on any directory.
#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_and_its_commands_work_in_a_volume() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = mount(&objects, None).await;
    let sandbox = Sandbox::embedded()
        .shell()
        .with_volume(VolumeMount::storage("/workspace", storage.clone()))
        .build()
        .unwrap();
    let out = sandbox
        .execute(
            "cd /workspace\n\
             mkdir -p src/deep/er docs\n\
             echo 'fn main() {}' > src/main.rs\n\
             printf 'one\\ntwo\\nthree\\n' > docs/list.txt\n\
             echo needle > src/deep/er/hay.txt\n\
             cp -r src copy\n\
             mv copy/main.rs copy/renamed.rs\n\
             cat src/main.rs docs/list.txt | wc -l\n\
             sort -r docs/list.txt | head -n 1\n\
             grep -r needle . | sort\n\
             ls -R copy\n\
             rm -r copy/deep\n\
             ls copy\n\
             echo more >> docs/list.txt\n\
             tail -n 1 docs/list.txt\n\
             test -d src/deep && echo dir\n\
             rm -r copy && test ! -e copy && echo gone",
        )
        .await
        .unwrap();
    assert_eq!(
        out.stdout_utf8().unwrap(),
        "4\n\
         two\n\
         ./copy/deep/er/hay.txt:needle\n\
         ./src/deep/er/hay.txt:needle\n\
         copy:\ndeep\nrenamed.rs\n\ncopy/deep:\ner\n\ncopy/deep/er:\nhay.txt\n\
         renamed.rs\n\
         more\n\
         dir\n\
         gone\n"
    );
    drop(sandbox);
    assert!(storage.check(true).await.unwrap().is_empty());
    let root = finish(&storage).await.unwrap();

    // The next run's shell finds it all there.
    let storage = mount(&objects, Some(root)).await;
    let sandbox = Sandbox::embedded()
        .shell()
        .with_volume(VolumeMount::storage("/workspace", storage.clone()))
        .build()
        .unwrap();
    let out = sandbox
        .execute("cd /workspace && ls && cat docs/list.txt && cat src/deep/er/hay.txt")
        .await
        .unwrap();
    assert_eq!(
        out.stdout_utf8().unwrap(),
        "docs\nsrc\none\ntwo\nthree\nmore\nneedle\n"
    );
    drop(sandbox);
    assert_eq!(finish(&storage).await, None);
}

/// git (ERYX_TEST_GIT_WASM: eryx-commands' C git with HTTPS) clones a
/// repository from GitHub into a volume, and the next run greps it there.
///
/// ```sh
/// ERYX_TEST_GIT_WASM=git.wasm cargo nextest run -p eryx \
///     --features embedded,shell,unstable-vfs --test volume_storage --run-ignored only
/// ```
#[cfg(feature = "shell")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs ERYX_TEST_GIT_WASM (git with HTTPS) and the network"]
async fn git_clones_into_a_volume() {
    use eryx::{ChildNetwork, Command, NetConfig};

    let git = std::env::var_os("ERYX_TEST_GIT_WASM").expect("ERYX_TEST_GIT_WASM");
    let repository = std::env::var("ERYX_TEST_GIT_REPOSITORY")
        .unwrap_or_else(|_| "https://github.com/octocat/Hello-World.git".to_string());
    let needle = std::env::var("ERYX_TEST_GIT_NEEDLE").unwrap_or_else(|_| "Hello".to_string());
    let shell = || {
        Sandbox::embedded()
            .shell()
            .with_command(
                "git",
                Command::from_file(&git)
                    .unwrap()
                    .allow_spawn()
                    .with_env("GIT_CONFIG_NOSYSTEM", "1")
                    .with_env("GIT_TERMINAL_PROMPT", "0"),
            )
            .with_network(NetConfig::default().allow_host("github.com"))
            .with_child_network(ChildNetwork::Inherit)
            .with_resource_limits(
                eryx::ResourceLimits::default()
                    .with_execution_timeout(Some(std::time::Duration::from_secs(600))),
            )
    };

    let objects = Arc::new(MemoryObjects::new());
    let storage = mount(&objects, None).await;
    let sandbox = shell()
        .with_volume(VolumeMount::storage("/workspace", storage.clone()))
        .build()
        .unwrap();
    let started = std::time::Instant::now();
    let out = sandbox
        .execute(&format!(
            "export HOME=/tmp; cd /workspace && git clone -q {repository} repo && cd repo \
             && git log -1 --format=%H && git status --short | wc -l && git ls-files | wc -l"
        ))
        .await;
    let out = match out {
        Ok(out) => out,
        Err(e) => panic!("{e}"),
    };
    let cloned = out.stdout_utf8().unwrap().to_string();
    eprintln!(
        "clone: {:?}\n{cloned}{}",
        started.elapsed(),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut lines = cloned.lines();
    let (head, dirty, files) = (
        lines.next().unwrap().to_string(),
        lines.next().unwrap().trim().to_string(),
        lines.next().unwrap().trim().parse::<u64>().unwrap(),
    );
    assert_eq!(head.len(), 40, "{cloned}");
    // What git checked out is what it finds there.
    assert_eq!(dirty, "0", "{cloned}");
    assert!(files > 0);
    drop(sandbox);
    let usage = storage.usage().await.unwrap();
    eprintln!("usage: {usage:?}");
    let problems = storage.check(true).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let started = std::time::Instant::now();
    let root = finish(&storage)
        .await
        .expect("the clone changed the volume");
    eprintln!("finish: {:?}, {} objects", started.elapsed(), objects.len());

    // Another run, on what the first one left in the store.
    let storage = mount(&objects, Some(root)).await;
    let sandbox = shell()
        .with_volume(VolumeMount::storage("/workspace", storage.clone()))
        .build()
        .unwrap();
    let started = std::time::Instant::now();
    let out = sandbox
        .execute(&format!(
            "export HOME=/tmp; cd /workspace/repo && git log -1 --format=%H \
             && git status --short | wc -l && grep -rl -- '{needle}' . | wc -l \
             && git grep -l -- '{needle}' | wc -l"
        ))
        .await;
    let out = match out {
        Ok(out) => out,
        Err(e) => panic!("{e}"),
    };
    let found = out.stdout_utf8().unwrap().to_string();
    eprintln!(
        "grep: {:?}\n{found}{}",
        started.elapsed(),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut lines = found.lines();
    assert_eq!(lines.next().unwrap(), head);
    assert_eq!(lines.next().unwrap().trim(), "0");
    let grep: u64 = lines.next().unwrap().trim().parse().unwrap();
    let git_grep: u64 = lines.next().unwrap().trim().parse().unwrap();
    // grep also reads .git; git grep, the files git tracks.
    assert!(git_grep > 0 && grep >= git_grep, "{found}");
}
