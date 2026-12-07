//! Sandboxed programs with their files in a disk: numbered chunks of bytes
//! that the host stores and never reads, with the filesystem a WebAssembly
//! guest of its own (`eryx_vfs::GuestFsMount`), whose descriptors the
//! sandbox's are routed to.
//!
//! The filesystem guest (crates/eryx-guest-fs) is built on first use, which
//! needs `rustup target add wasm32-unknown-unknown`.
//!
//! ```sh
//! cargo nextest run -p eryx --features embedded,shell,unstable-vfs --test disk_storage
//! ```
#![cfg(all(feature = "embedded", feature = "unstable-vfs"))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use eryx::vfs::{GuestFs, GuestFsMount, GuestFsOptions};
use eryx::{Sandbox, VolumeMount};
use eryx_disk::{Disk, DiskOptions, Geometry, Hash, MemoryObjects};
use tokio::sync::Mutex;

/// A gibibyte of megabyte chunks.
const GEOMETRY: Geometry = Geometry {
    chunk_max: (1 << 20) + 1,
    chunk_count: 1024,
};

fn guest() -> &'static GuestFs {
    static GUEST: OnceLock<GuestFs> = OnceLock::new();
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
        GuestFs::new(&component).unwrap()
    })
}

/// A disk's version, mounted.
struct Mounted {
    mount: GuestFsMount,
    disk: Arc<Mutex<Disk>>,
}

impl Mounted {
    /// A version of a disk (a new one for `None`).
    async fn new(objects: &Arc<MemoryObjects>, root: Option<Hash>, read_only: bool) -> Self {
        let options = DiskOptions {
            read_only,
            ..DiskOptions::default()
        };
        let disk = match root {
            Some(root) => Disk::open(objects.clone(), root, options).await.unwrap(),
            None => Disk::create(objects.clone(), GEOMETRY, options),
        };
        let disk = Arc::new(Mutex::new(disk));
        let options = GuestFsOptions {
            read_only,
            format: root.is_none(),
            ..GuestFsOptions::default()
        };
        let mount = GuestFsMount::mount(guest(), disk.clone(), options)
            .await
            .unwrap();
        Self { mount, disk }
    }

    /// The disk at `/workspace`.
    fn volume(&self) -> VolumeMount {
        VolumeMount::guest_fs("/workspace", self.mount.clone())
    }

    /// Run Python with the disk at `/workspace`; what it printed.
    async fn python(&self, code: &str) -> String {
        let sandbox = Sandbox::embedded()
            .with_volume(self.volume())
            .build()
            .unwrap();
        let result = sandbox.execute(code).await.unwrap();
        assert!(result.stderr_text().is_empty(), "{}", result.stderr_text());
        result.stdout_text().to_string()
    }

    /// The filesystem's own check of everything on the disk.
    async fn problems(&self) -> Vec<String> {
        self.mount.check(true).await.unwrap()
    }

    /// Unmount, and land what the run left as the disk's next version.
    async fn finish(self) -> Option<Hash> {
        let unmounted = self.mount.unmount().await.unwrap();
        unmounted.synced.unwrap();
        eprintln!(
            "the filesystem had {} MiB of memory at most",
            unmounted.memory_peak >> 20
        );
        drop(self.mount);
        let disk = Arc::try_unwrap(self.disk)
            .expect("the filesystem let go of the disk")
            .into_inner();
        disk.finish().await.unwrap().root
    }
}

/// Python reads and writes files on a disk, and the next run finds them.
#[tokio::test]
async fn python_keeps_its_files_in_a_disk() {
    let objects = Arc::new(MemoryObjects::new());
    let disk = Mounted::new(&objects, None, false).await;
    let printed = disk
        .python(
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
        .await;
    assert_eq!(
        printed,
        "['notes.md', 'pkg'] ['big.bin', 'moved.json']\n\
         2621440 True\n\
         /workspace ['pkg'] ['notes.md']\n\
         /workspace/pkg ['sub'] []\n\
         /workspace/pkg/sub [] ['big.bin', 'moved.json']\n\
         OSError\n"
    );
    assert!(disk.problems().await.is_empty());
    let root = disk.finish().await.expect("the run changed the disk");

    // Another run, another sandbox, the same disk a version later.
    let disk = Mounted::new(&objects, Some(root), false).await;
    let printed = disk
        .python(
            r#"
import json
print(open('/workspace/notes.md').read(), end='')
print(json.load(open('/workspace/pkg/sub/moved.json')))
data = open('/workspace/pkg/sub/big.bin', 'rb').read()
print(len(data), data[65536 * 3 + 5:65536 * 3 + 12], data[65536 * 39], data[0])
"#,
        )
        .await;
    assert_eq!(
        printed,
        "first\nsecond\n{'answer': 42}\n2621440 b'patched' 39 0\n"
    );
    // It only read: there is no new version to land.
    assert_eq!(disk.finish().await, None);
}

/// A disk mounted read-only takes no writes, and its run lands nothing.
#[tokio::test]
async fn python_cannot_change_a_read_only_disk() {
    let objects = Arc::new(MemoryObjects::new());
    let disk = Mounted::new(&objects, None, false).await;
    disk.python("open('/workspace/f', 'w').write('kept')").await;
    let root = disk.finish().await.unwrap();

    let disk = Mounted::new(&objects, Some(root), true).await;
    let printed = disk
        .python(
            r#"
import errno, os
print(open('/workspace/f').read())
for change in (lambda: open('/workspace/f', 'w'), lambda: open('/workspace/g', 'w'),
               lambda: os.mkdir('/workspace/d'), lambda: os.symlink('f', '/workspace/l')):
    try:
        change()
        print('changed')
    except OSError as e:
        print(errno.errorcode[e.errno])
"#,
        )
        .await;
    // As a filesystem mounted read-only says.
    assert_eq!(printed, "kept\nEROFS\nEROFS\nEROFS\nEROFS\n");
    assert_eq!(disk.finish().await, None);
}

/// A volume marked read-only over a filesystem mounted writable is refused,
/// rather than mounted writable.
#[tokio::test]
async fn a_read_only_volume_needs_a_read_only_filesystem() {
    let objects = Arc::new(MemoryObjects::new());
    let disk = Mounted::new(&objects, None, false).await;
    let mut volume = disk.volume();
    volume.read_only = true;
    let refused = match Sandbox::embedded().with_volume(volume).build() {
        Ok(sandbox) => sandbox.execute("open('/workspace/f', 'w')").await.err(),
        Err(e) => Some(e),
    };
    let refused = refused.expect("a read-only volume over a writable filesystem was mounted");
    assert!(
        refused.to_string().contains("mounted writable"),
        "{refused}"
    );
}

/// The shell and its commands (uutils coreutils, each a child process of its
/// own) work on a disk as on any directory.
#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_and_its_commands_work_in_a_disk() {
    let objects = Arc::new(MemoryObjects::new());
    let disk = Mounted::new(&objects, None, false).await;
    let sandbox = Sandbox::embedded()
        .shell()
        .with_volume(disk.volume())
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
    assert!(disk.problems().await.is_empty());
    let root = disk.finish().await.unwrap();

    // The next run's shell finds it all there.
    let disk = Mounted::new(&objects, Some(root), false).await;
    let sandbox = Sandbox::embedded()
        .shell()
        .with_volume(disk.volume())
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
    assert_eq!(disk.finish().await, None);
}

/// The shell and its commands on a disk with links in it, as pnpm leaves
/// one: a link to a directory is followed where a path goes through it,
/// copied as a link, and removed without what it leads to, and `cp -l`
/// gives a file a second name, one file with one inode under both.
#[cfg(feature = "shell")]
#[tokio::test]
async fn the_shell_and_its_commands_handle_links_in_a_disk() {
    let objects = Arc::new(MemoryObjects::new());
    let disk = Mounted::new(&objects, None, false).await;
    disk.python(
        r"
import os
os.makedirs('/workspace/pkg')
open('/workspace/pkg/index.js', 'w').write('one\n')
os.makedirs('/workspace/node_modules')
os.symlink('../pkg', '/workspace/node_modules/pkg')
",
    )
    .await;
    let sandbox = Sandbox::embedded()
        .shell()
        .with_volume(disk.volume())
        .build()
        .unwrap();
    let out = sandbox
        .execute(
            "cd /workspace\n\
             readlink node_modules/pkg\n\
             realpath node_modules/pkg/index.js\n\
             cat node_modules/pkg/index.js\n\
             test -L node_modules/pkg && test -d node_modules/pkg && echo a link to a dir\n\
             cp -l pkg/index.js pkg/copy.js\n\
             echo two >> pkg/copy.js\n\
             cat pkg/index.js\n\
             cp -r node_modules copied && readlink copied/pkg\n\
             rm -r node_modules copied\n\
             ls\n\
             ls pkg",
        )
        .await
        .unwrap();
    assert_eq!(
        out.stdout_utf8().unwrap(),
        "../pkg\n\
         /workspace/pkg/index.js\n\
         one\n\
         a link to a dir\n\
         one\ntwo\n\
         ../pkg\n\
         pkg\n\
         copy.js\nindex.js\n"
    );
    drop(sandbox);
    let printed = disk
        .python(
            r"
import os
index, copy = os.stat('/workspace/pkg/index.js'), os.stat('/workspace/pkg/copy.js')
print(index.st_nlink, index.st_ino == copy.st_ino)
",
        )
        .await;
    assert_eq!(printed, "2 True\n");
    assert!(disk.problems().await.is_empty());
}

/// git (ERYX_TEST_GIT_WASM: eryx-commands' C git with HTTPS) clones a
/// repository from GitHub into a disk, and the next run greps it there.
///
/// ```sh
/// ERYX_TEST_GIT_WASM=git.wasm cargo nextest run -p eryx \
///     --features embedded,shell,unstable-vfs --test disk_storage --run-ignored only
/// ```
#[cfg(feature = "shell")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs ERYX_TEST_GIT_WASM (git with HTTPS) and the network"]
async fn git_clones_into_a_disk() {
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
    let disk = Mounted::new(&objects, None, false).await;
    let sandbox = shell().with_volume(disk.volume()).build().unwrap();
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
    let usage = disk.mount.usage().await.unwrap();
    eprintln!("usage: {usage:?}");
    let problems = disk.problems().await;
    assert!(problems.is_empty(), "{problems:?}");
    let started = std::time::Instant::now();
    let root = disk.finish().await.expect("the clone changed the disk");
    eprintln!("finish: {:?}, {} objects", started.elapsed(), objects.len());

    // Another run, on what the first one left in the store.
    let disk = Mounted::new(&objects, Some(root), false).await;
    let sandbox = shell().with_volume(disk.volume()).build().unwrap();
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

/// pnpm (ERYX_TEST_PNPM_WASM: eryx-recipes' `eryx:pnpm`, a WASI 0.3 command
/// with cooperative threads) installs from the npm registry into a disk
/// with its defaults, as on a local one: its store goes on the disk, as the
/// place its project can hard link from (pnpm finds that by trying), each
/// package's files are hard links to the store's, and each dependency is a
/// symbolic link into `node_modules/.pnpm`. The next run installs from that
/// store, downloading nothing. (It still asks the registry: pnpm checks a
/// lockfile against its supply-chain policies there.)
///
/// ```sh
/// ERYX_TEST_PNPM_WASM=pnpm.wasm cargo nextest run -p eryx \
///     --features embedded,shell,unstable-vfs --test disk_storage --run-ignored only
/// ```
#[cfg(feature = "shell")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs ERYX_TEST_PNPM_WASM and the network"]
async fn pnpm_installs_into_a_disk() {
    use eryx::{ChildNetwork, Command, NetConfig};

    let pnpm = std::env::var_os("ERYX_TEST_PNPM_WASM").expect("ERYX_TEST_PNPM_WASM");
    // Compiled once: the runs share it.
    let pnpm = Command::from_file(pnpm).unwrap();
    let run = async |disk: &Mounted, script: &str| {
        let sandbox = Sandbox::embedded()
            .shell()
            .with_command("pnpm", pnpm.clone())
            .with_network(NetConfig::default().allow_host("registry.npmjs.org"))
            .with_child_network(ChildNetwork::Inherit)
            .with_resource_limits(
                eryx::ResourceLimits::default()
                    .with_execution_timeout(Some(std::time::Duration::from_secs(600))),
            )
            .with_volume(disk.volume())
            .build()
            .unwrap();
        let script = format!("export HOME=/tmp; cd /workspace/app && {script}");
        let out = match sandbox.execute(&script).await {
            Ok(out) => out,
            Err(e) => panic!("{e}"),
        };
        let printed = format!(
            "{}{}",
            out.stdout_utf8().unwrap(),
            String::from_utf8_lossy(&out.stderr)
        );
        eprintln!("{printed}");
        printed
    };
    // How the package's file and the links to it look.
    let look = r"
import os
modules = '/workspace/app/node_modules'
print(os.readlink(modules + '/is-odd'))
print(os.readlink(modules + '/.pnpm/is-odd@3.0.1/node_modules/is-number'))
index = os.stat(modules + '/is-odd/index.js')
print(index.st_nlink, index.st_ino, os.path.isdir('/workspace/.pnpm-store'))
";

    let objects = Arc::new(MemoryObjects::new());
    let disk = Mounted::new(&objects, None, false).await;
    disk.python(
        r#"
import os
os.makedirs('/workspace/app')
open('/workspace/app/package.json', 'w').write('{"name":"app","version":"0.0.0","private":true}')
"#,
    )
    .await;
    let printed = run(&disk, "pnpm add --ignore-scripts is-odd@3.0.1").await;
    assert!(printed.contains("+ is-odd 3.0.1"), "{printed}");

    // The dependency is a link to its package in the virtual store, and its
    // own dependency a link beside it there. A package's file is a second
    // name of the store's: one copy of it.
    let installed = disk.python(look).await;
    let mut lines = installed.lines();
    assert_eq!(lines.next(), Some(".pnpm/is-odd@3.0.1/node_modules/is-odd"));
    assert_eq!(
        lines.next(),
        Some("../../is-number@6.0.0/node_modules/is-number")
    );
    let index: Vec<&str> = lines.next().unwrap().split(' ').collect();
    assert_eq!((index[0], index[2]), ("2", "True"), "{installed}");
    eprintln!("usage: {:?}", disk.mount.usage().await.unwrap());
    let problems = disk.problems().await;
    assert!(problems.is_empty(), "{problems:?}");
    let root = disk.finish().await.expect("the install changed the disk");

    // The next run installs from the store it finds on the disk: the same
    // files, linked again.
    let disk = Mounted::new(&objects, Some(root), false).await;
    let printed = run(
        &disk,
        "rm -r node_modules && pnpm install --frozen-lockfile --ignore-scripts",
    )
    .await;
    assert!(printed.contains("reused 2, downloaded 0"), "{printed}");
    assert_eq!(disk.python(look).await, installed);
    assert!(disk.problems().await.is_empty());
}
