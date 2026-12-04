//! Sandboxed programs on a filesystem plugin's mount: a component that is a
//! filesystem, exporting plain `wasi:filesystem`, whose descriptors the
//! sandbox's are routed to (`eryx_vfs::PluginMount`). The host passes paths
//! to it unread and stores what it keeps as content-addressed objects.
//!
//! The plugin here is the disk plugin (crates/eryx-disk-plugin): the
//! filesystem of `disk_storage.rs`, with the disk itself inside the plugin
//! too. It is built on first use, which needs
//! `rustup target add wasm32-unknown-unknown`.
//!
//! ```sh
//! cargo nextest run -p eryx --features embedded,shell,unstable-vfs --test fs_plugin
//! ```
#![cfg(all(feature = "embedded", feature = "unstable-vfs"))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use eryx::{Sandbox, VolumeMount};
use eryx_disk::MemoryObjects;
use eryx_vfs::{FsPlugin, PluginMount, PluginMountOptions, PluginObjects};

/// A new disk: a gibibyte of megabyte chunks.
const NEW: &str = r#"{"geometry": {"chunk_max": 1048577, "chunk_count": 1024}}"#;

fn plugin() -> &'static FsPlugin {
    static PLUGIN: OnceLock<FsPlugin> = OnceLock::new();
    PLUGIN.get_or_init(|| {
        let manifest =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../eryx-disk-plugin/Cargo.toml");
        let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("eryx-disk-plugin");
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--release", "--locked"])
            .args(["--target", "wasm32-unknown-unknown", "--manifest-path"])
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("running cargo");
        assert!(
            status.success(),
            "building the disk plugin failed; is the wasm32-unknown-unknown target \
             installed (`rustup target add wasm32-unknown-unknown`)?"
        );
        let module =
            std::fs::read(target_dir.join("wasm32-unknown-unknown/release/eryx_disk_plugin.wasm"))
                .unwrap();
        // As `wasm-tools component new` makes it.
        let component = wit_component_wasmtime::ComponentEncoder::default()
            .module(&module)
            .unwrap()
            .validate(true)
            .encode()
            .unwrap();
        FsPlugin::new(&component).unwrap()
    })
}

/// The disk `config` names, mounted.
async fn mount(objects: &Arc<MemoryObjects>, config: &str, read_only: bool) -> PluginMount {
    let options = PluginMountOptions {
        read_only,
        ..PluginMountOptions::default()
    };
    PluginMount::mount(
        plugin(),
        PluginObjects::new(objects.clone()),
        config.as_bytes(),
        options,
    )
    .await
    .unwrap()
}

/// Commit, and return the config that opens what the run left: `None` if
/// it left nothing new.
async fn commit(mount: &PluginMount) -> Option<String> {
    let commit = mount.commit().await.unwrap();
    eprintln!(
        "the plugin had {} MiB of memory at most",
        commit.memory_peak >> 20
    );
    if commit.outcome.is_empty() {
        return None;
    }
    let outcome: serde_json::Value = serde_json::from_slice(&commit.outcome).unwrap();
    let root = outcome["root"].as_str()?;
    Some(serde_json::json!({ "root": root }).to_string())
}

/// Python reads and writes files on a plugin mount, links included, and the
/// next run finds them.
#[tokio::test]
async fn python_keeps_its_files_on_a_plugin_mount() {
    let objects = Arc::new(MemoryObjects::new());
    let disk = mount(&objects, NEW, false).await;
    let sandbox = Sandbox::embedded()
        .with_volume(VolumeMount::plugin("/workspace", disk.clone()))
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
os.symlink('notes.md', '/workspace/link')
os.symlink('pkg/sub', '/workspace/sublink')
os.link('/workspace/notes.md', '/workspace/hard')
print(sorted(os.listdir('/workspace')), sorted(os.listdir('/workspace/pkg/sub')))
print(os.path.getsize('/workspace/pkg/sub/big.bin'), os.path.isdir('/workspace/pkg'))
print(os.readlink('/workspace/link'), os.path.islink('/workspace/link'))
print(open('/workspace/link').read() == open('/workspace/notes.md').read())
print(sorted(os.listdir('/workspace/sublink')))
print(os.stat('/workspace/hard').st_nlink, os.path.samefile('/workspace/hard', '/workspace/notes.md'))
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
        "['hard', 'link', 'notes.md', 'pkg', 'sublink'] ['big.bin', 'moved.json']\n\
         2621440 True\n\
         notes.md True\n\
         True\n\
         ['big.bin', 'moved.json']\n\
         2 True\n\
         /workspace ['pkg', 'sublink'] ['hard', 'link', 'notes.md']\n\
         /workspace/pkg ['sub'] []\n\
         /workspace/pkg/sub [] ['big.bin', 'moved.json']\n\
         OSError\n"
    );
    drop(sandbox);
    let config = commit(&disk).await.expect("the run changed the disk");

    // Another run, another sandbox, another instance of the plugin, the same
    // disk a version later.
    let disk = mount(&objects, &config, false).await;
    let sandbox = Sandbox::embedded()
        .with_volume(VolumeMount::plugin("/workspace", disk.clone()))
        .build()
        .unwrap();
    let result = sandbox
        .execute(
            r#"
import json, os
print(open('/workspace/notes.md').read(), end='')
print(json.load(open('/workspace/pkg/sub/moved.json')))
data = open('/workspace/pkg/sub/big.bin', 'rb').read()
print(len(data), data[65536 * 3 + 5:65536 * 3 + 12], data[65536 * 39], data[0])
print(os.readlink('/workspace/link'), open('/workspace/link').read(), end='')
with open('/workspace/hard', 'a') as f:
    f.write('through the hard link\n')
print(open('/workspace/notes.md').read().splitlines()[-1])
"#,
        )
        .await
        .unwrap();
    assert!(result.stderr_text().is_empty(), "{}", result.stderr_text());
    assert_eq!(
        result.stdout_text(),
        "first\nsecond\n{'answer': 42}\n2621440 b'patched' 39 0\n\
         notes.md first\nsecond\n\
         through the hard link\n"
    );
    drop(sandbox);
    let config = commit(&disk).await.expect("the run changed the disk");

    // A run that only reads leaves no new version.
    let disk = mount(&objects, &config, false).await;
    let sandbox = Sandbox::embedded()
        .with_volume(VolumeMount::plugin("/workspace", disk.clone()))
        .build()
        .unwrap();
    let result = sandbox
        .execute("print(open('/workspace/hard').read().count('\\n'))")
        .await
        .unwrap();
    assert_eq!(result.stdout_text(), "3\n");
    drop(sandbox);
    assert_eq!(commit(&disk).await, None);
}

/// A plugin mount that is read-only takes no writes, and commits nothing.
#[tokio::test]
async fn python_cannot_change_a_read_only_plugin_mount() {
    let objects = Arc::new(MemoryObjects::new());
    let disk = mount(&objects, NEW, false).await;
    let sandbox = Sandbox::embedded()
        .with_volume(VolumeMount::plugin("/workspace", disk.clone()))
        .build()
        .unwrap();
    sandbox
        .execute("open('/workspace/f', 'w').write('kept')")
        .await
        .unwrap();
    drop(sandbox);
    let config = commit(&disk).await.unwrap();

    let disk = mount(&objects, &config, true).await;
    let sandbox = Sandbox::embedded()
        .with_volume(VolumeMount::plugin("/workspace", disk.clone()))
        .build()
        .unwrap();
    let result = sandbox
        .execute(
            r#"
import os
print(open('/workspace/f').read())
changes = (
    lambda: open('/workspace/f', 'w'),
    lambda: open('/workspace/g', 'w'),
    lambda: os.mkdir('/workspace/d'),
    lambda: os.symlink('f', '/workspace/l'),
    lambda: os.remove('/workspace/f'),
)
for change in changes:
    try:
        change()
        print('changed')
    except OSError as e:
        print(type(e).__name__)
"#,
        )
        .await
        .unwrap();
    assert!(result.stderr_text().is_empty(), "{}", result.stderr_text());
    assert_eq!(
        result.stdout_text(),
        "kept\nOSError\nOSError\nOSError\nOSError\nOSError\n"
    );
    drop(sandbox);
    assert_eq!(commit(&disk).await, None);
}

/// The shell and its commands (uutils coreutils, each a child process of its
/// own, and WASI 0.3 guests) work on a plugin mount as on any directory.
#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_and_its_commands_work_on_a_plugin_mount() {
    let objects = Arc::new(MemoryObjects::new());
    let disk = mount(&objects, NEW, false).await;
    let sandbox = Sandbox::embedded()
        .shell()
        .with_volume(VolumeMount::plugin("/workspace", disk.clone()))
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
    // The bundled commands have no `ln`: Python makes a link on the same
    // mount, for the shell's next run to follow.
    let sandbox = Sandbox::embedded()
        .with_volume(VolumeMount::plugin("/workspace", disk.clone()))
        .build()
        .unwrap();
    sandbox
        .execute("import os; os.symlink('docs/list.txt', '/workspace/list')")
        .await
        .unwrap();
    drop(sandbox);
    let config = commit(&disk).await.unwrap();

    // The next run's shell finds it all there.
    let disk = mount(&objects, &config, false).await;
    let sandbox = Sandbox::embedded()
        .shell()
        .with_volume(VolumeMount::plugin("/workspace", disk.clone()))
        .build()
        .unwrap();
    let out = sandbox
        .execute(
            "cd /workspace && ls && cat list && cat src/deep/er/hay.txt && test -L list && echo link",
        )
        .await
        .unwrap();
    assert_eq!(
        out.stdout_utf8().unwrap(),
        "docs\nlist\nsrc\none\ntwo\nthree\nmore\nneedle\nlink\n"
    );
    drop(sandbox);
    assert_eq!(commit(&disk).await, None);
}
