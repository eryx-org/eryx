//! End-to-end tests for the WASI 0.3 hybrid VFS: a real `wasm32-wasip3`
//! command (tests/fixtures/p3-fs-probe) runs under a p3 linker whose
//! `wasi:filesystem@0.3.0` is shadowed by `add_hybrid_vfs_to_linker_p3`.
//!
//! The probe is built on first use, which needs the `wasm32-wasip3` target:
//! `rustup target add wasm32-wasip3`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use eryx_vfs::{
    ArcStorage, DirPerms, FilePerms, HybridVfsCtx, HybridVfsState, HybridVfsView, InMemoryStorage,
    VfsStorage, add_hybrid_vfs_to_linker_p3,
};
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;
use wasmtime_wasi::{I32Exit, WasiCtx, WasiCtxView, WasiView};

struct State {
    wasi: WasiCtx,
    table: ResourceTable,
    vfs: HybridVfsCtx<ArcStorage>,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl HybridVfsView for State {
    type Storage = ArcStorage;

    fn hybrid_vfs(&mut self) -> HybridVfsState<'_, ArcStorage> {
        HybridVfsState::new(&mut self.vfs, &mut self.table)
    }
}

/// Build the probe component once per test process.
fn probe() -> &'static PathBuf {
    static PROBE: OnceLock<PathBuf> = OnceLock::new();
    PROBE.get_or_init(|| {
        let manifest =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/p3-fs-probe/Cargo.toml");
        let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("p3-fs-probe");
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--release", "--locked"])
            .args(["--target", "wasm32-wasip3", "--manifest-path"])
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("running cargo");
        assert!(
            status.success(),
            "building the p3 probe failed; is the wasm32-wasip3 target installed \
             (`rustup target add wasm32-wasip3`)?"
        );
        target_dir.join("wasm32-wasip3/release/p3-fs-probe.wasm")
    })
}

fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        // Go's wasip3 runtime needs these too (see eryx-org/eryx-commands'
        // clis/smoke.sh).
        config.wasm_component_model_more_async_builtins(true);
        config.async_stack_size(16 << 20);
        config.max_wasm_stack(8 << 20);
        Engine::new(&config).unwrap()
    })
}

/// Run the probe with `args` against `vfs`, returning its exit code and stdout.
async fn run(vfs: HybridVfsCtx<ArcStorage>, args: &[&str]) -> (i32, String) {
    run_component(vfs, probe(), &[&["probe"], args].concat(), &[]).await
}

/// Run the command component at `path` with `argv` and `env` against `vfs`,
/// returning its exit code and stdout.
async fn run_component(
    vfs: HybridVfsCtx<ArcStorage>,
    path: &std::path::Path,
    argv: &[&str],
    env: &[(&str, &str)],
) -> (i32, String) {
    let engine = engine();
    let component = Component::from_file(engine, path).unwrap();
    let mut linker = Linker::<State>::new(engine);
    wasmtime_wasi::p3::add_to_linker(&mut linker).unwrap();
    linker.allow_shadowing(true);
    add_hybrid_vfs_to_linker_p3(&mut linker).unwrap();

    let stdout = MemoryOutputPipe::new(1 << 20);
    let wasi = WasiCtx::builder()
        .args(argv)
        .envs(env)
        .stdout(stdout.clone())
        .stderr(stdout.clone())
        .build();
    let mut store = Store::new(
        engine,
        State {
            wasi,
            table: ResourceTable::new(),
            vfs,
        },
    );
    let command =
        wasmtime_wasi::p3::bindings::Command::instantiate_async(&mut store, &component, &linker)
            .await
            .unwrap();
    let result = store
        .run_concurrent(async move |accessor| command.wasi_cli_run().call_run(accessor).await)
        .await
        .and_then(|r| r);
    let code = match result {
        Ok(Ok(())) => 0,
        Ok(Err(())) => 1,
        Err(err) => err
            .downcast_ref::<I32Exit>()
            .map(|exit| exit.0)
            .unwrap_or_else(|| panic!("probe trapped: {err:?}")),
    };
    let out = String::from_utf8(stdout.contents().to_vec()).unwrap();
    (code, out.trim_end().to_string())
}

fn storage(max_bytes: Option<u64>) -> ArcStorage {
    let inner = match max_bytes {
        Some(max) => InMemoryStorage::with_max_bytes(max),
        None => InMemoryStorage::new(),
    };
    ArcStorage::new(Arc::new(inner))
}

fn ctx(storage: &ArcStorage) -> HybridVfsCtx<ArcStorage> {
    let mut ctx = HybridVfsCtx::new(storage.clone());
    ctx.add_vfs_preopen("/data", DirPerms::all(), FilePerms::all());
    ctx
}

#[tokio::test]
async fn p3_guest_reads_and_writes_vfs_files() {
    let storage = storage(None);

    assert_eq!(
        run(ctx(&storage), &["write", "/data/a.txt", "hello"]).await,
        (0, "ok".into())
    );
    assert_eq!(storage.read("/data/a.txt").await.unwrap(), b"hello");

    storage
        .write("/data/b.txt", b"from the host")
        .await
        .unwrap();
    assert_eq!(
        run(ctx(&storage), &["read", "/data/b.txt"]).await,
        (0, "from the host".into())
    );

    assert_eq!(
        run(ctx(&storage), &["append", "/data/a.txt", " world"]).await,
        (0, "ok".into())
    );
    assert_eq!(storage.read("/data/a.txt").await.unwrap(), b"hello world");

    assert_eq!(
        run(ctx(&storage), &["mkdir", "/data/sub"]).await,
        (0, "ok".into())
    );
    assert_eq!(
        run(ctx(&storage), &["rename", "/data/b.txt", "/data/sub/c.txt"]).await,
        (0, "ok".into())
    );
    assert_eq!(
        run(ctx(&storage), &["ls", "/data"]).await,
        (0, "a.txt\nsub".into())
    );
    assert_eq!(
        run(ctx(&storage), &["rm", "/data/sub/c.txt"]).await,
        (0, "ok".into())
    );
    assert_eq!(
        run(ctx(&storage), &["ls", "/data/sub"]).await,
        (0, "".into())
    );
}

#[tokio::test]
async fn p3_guest_cannot_reach_paths_outside_its_mounts() {
    let storage = storage(None);
    storage.write("/outside", b"secret").await.unwrap();
    storage.mkdir("/data").await.unwrap();
    storage.mkdir("/data/sub").await.unwrap();

    for path in [
        "/outside",
        "/etc/passwd",
        "/data/../outside",
        "/data/sub/../../outside",
    ] {
        let (code, out) = run(ctx(&storage), &["read", path]).await;
        assert_eq!(code, 1, "{path}: {out}");
        assert!(out.starts_with("error:"), "{path}: {out}");
    }
    let (code, out) = run(ctx(&storage), &["write", "/data/sub/../../escaped", "x"]).await;
    assert_eq!(code, 1, "{out}");
    assert!(!storage.exists("/escaped").await.unwrap());
}

#[tokio::test]
async fn p3_guest_writes_stop_at_the_storage_quota() {
    // Each write is checked against the quota, so a 1 MiB file can't fit.
    let storage = storage(Some(256 * 1024));
    let (code, out) = run(ctx(&storage), &["fill", "/data/big", "1048576"]).await;
    assert_eq!((code, out.as_str()), (1, "error: StorageFull"));
    let size = storage.stat("/data/big").await.unwrap().size;
    assert!(size <= 256 * 1024, "{size}");
}

#[tokio::test]
async fn p3_guest_reads_a_file_after_unlinking_it() {
    let storage = storage(None);
    storage.mkdir("/data").await.unwrap();
    storage.write("/data/t", b"spooled").await.unwrap();
    assert_eq!(
        run(ctx(&storage), &["unlinkread", "/data/t"]).await,
        (0, "spooled".into())
    );
    // Closing the descriptor deleted it.
    assert!(!storage.exists("/data/t").await.unwrap());
}

/// Concurrent writers to one storage can't overshoot its quota together: the
/// quota is charged inside storage, under its lock, at the moment of each
/// write, not checked ahead of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p3_concurrent_writes_cannot_overshoot_the_quota() {
    const QUOTA: u64 = 256 * 1024;
    let storage = storage(Some(QUOTA));
    let ctx_a = ctx(&storage);
    let ctx_b = ctx(&storage);
    let ctx_c = ctx(&storage);
    // Each fits alone; together they are well over the quota.
    let ((a, _), (b, _), (c, _)) = tokio::join!(
        run(ctx_a, &["fill", "/data/a", "163840"]),
        run(ctx_b, &["fill", "/data/b", "163840"]),
        run(ctx_c, &["fill", "/data/c", "163840"]),
    );
    assert!([a, b, c].contains(&1), "every writer finished: {a} {b} {c}");
    let mut total = 0;
    for f in ["/data/a", "/data/b", "/data/c"] {
        total += storage.stat(f).await.map_or(0, |m| m.size);
    }
    assert!(
        total <= QUOTA,
        "{total} bytes stored, over the {QUOTA} quota"
    );
}

/// Concurrent appending guests (e.g. git children writing one reflog) keep
/// every record intact instead of overwriting each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p3_concurrent_appenders_keep_every_record() {
    const GUESTS: usize = 4;
    const RECORDS: usize = 40;
    let storage = storage(None);
    let runs: Vec<_> = (0..GUESTS)
        .map(|g| {
            let vfs = ctx(&storage);
            tokio::spawn(async move {
                let (tag, n) = (format!("g{g}"), RECORDS.to_string());
                run(vfs, &["appendn", "/data/log", &tag, &n]).await
            })
        })
        .collect();
    for r in runs {
        assert_eq!(r.await.unwrap(), (0, "ok".into()));
    }
    let log = String::from_utf8(storage.read("/data/log").await.unwrap()).unwrap();
    let mut lines: Vec<&str> = log.lines().collect();
    lines.sort_unstable();
    let mut expected: Vec<String> = (0..GUESTS)
        .flat_map(|g| (0..RECORDS).map(move |i| format!("g{g}-{i:03}")))
        .collect();
    expected.sort_unstable();
    assert_eq!(lines, expected);
}

/// `O_CREAT|O_EXCL` from concurrent guests admits exactly one, as lockfiles
/// (e.g. git's `index.lock`) rely on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p3_exclusive_create_admits_exactly_one_guest() {
    let storage = storage(None);
    let runs: Vec<_> = (0..6)
        .map(|_| {
            let vfs = ctx(&storage);
            tokio::spawn(async move { run(vfs, &["excl", "/data/index.lock"]).await })
        })
        .collect();
    let mut won = 0;
    for r in runs {
        match r.await.unwrap() {
            (0, _) => won += 1,
            (1, out) => assert_eq!(out, "error: AlreadyExists"),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(won, 1);
}

#[tokio::test]
async fn p3_guest_cannot_write_to_a_read_only_mount() {
    let storage = storage(None);
    storage.mkdir("/ro").await.unwrap();
    storage.write("/ro/f", b"original").await.unwrap();
    let mut vfs = HybridVfsCtx::new(storage.clone());
    vfs.add_vfs_preopen("/ro", DirPerms::READ, FilePerms::READ);

    assert_eq!(run(vfs, &["read", "/ro/f"]).await, (0, "original".into()));
    for args in [
        ["write", "/ro/f", "changed"],
        ["append", "/ro/f", "changed"],
        ["write", "/ro/new", "x"],
    ] {
        let mut vfs = HybridVfsCtx::new(storage.clone());
        vfs.add_vfs_preopen("/ro", DirPerms::READ, FilePerms::READ);
        let (code, out) = run(vfs, &args).await;
        assert_eq!(code, 1, "{args:?}: {out}");
    }
    let mut vfs = HybridVfsCtx::new(storage.clone());
    vfs.add_vfs_preopen("/ro", DirPerms::READ, FilePerms::READ);
    assert_eq!(run(vfs, &["mkdir", "/ro/d"]).await.0, 1);
    assert_eq!(storage.read("/ro/f").await.unwrap(), b"original");
    assert!(!storage.exists("/ro/new").await.unwrap());
}

/// A storage without links refuses to make one, as a filesystem without
/// them does (`EPERM`), and a hard link from one storage to another is
/// between two filesystems (`EXDEV`): what a program that can copy instead,
/// pnpm for one, takes as its cue to. A file there has one name, and is no
/// link to read (`EINVAL`) or to refuse opening.
#[tokio::test]
async fn p3_storage_without_links_refuses_them() {
    let other = storage(None);
    let storage = storage(None);
    let vfs = || {
        let mut vfs = ctx(&storage);
        vfs.add_storage_preopen("/other", other.clone(), DirPerms::all(), FilePerms::all());
        vfs
    };
    storage.mkdir("/data").await.unwrap();
    storage.write("/data/f", b"x").await.unwrap();

    let denied = (1, "error: PermissionDenied".to_string());
    assert_eq!(run(vfs(), &["symlink", "f", "/data/l"]).await, denied);
    assert_eq!(run(vfs(), &["link", "/data/f", "/data/g"]).await, denied);
    assert_eq!(
        run(vfs(), &["link", "/data/f", "/other/g"]).await,
        (1, "error: CrossesDevices".into())
    );
    assert_eq!(
        run(vfs(), &["readlink", "/data/f"]).await,
        (1, "error: InvalidInput".into())
    );
    assert_eq!(
        run(vfs(), &["readlink", "/data/nope"]).await,
        (1, "error: NotFound".into())
    );
    let (code, out) = run(vfs(), &["lstat", "/data/f"]).await;
    assert!(code == 0 && out.starts_with("file 1 "), "{out}");
    assert_eq!(run(vfs(), &["nofollow", "/data/f"]).await, (0, "ok".into()));
    assert_eq!(run(vfs(), &["types", "/data"]).await, (0, "f file".into()));
    assert!(!storage.exists("/data/l").await.unwrap());
    assert!(!storage.exists("/data/g").await.unwrap());
    assert!(!other.exists("/other/g").await.unwrap());
}

/// Opt-in: run a Go-built `gh` (wasip3) against the VFS. Set ERYX_TEST_GH_WASM
/// to its component, e.g. from the `CLI components` workflow's gh artifact.
#[tokio::test]
#[ignore = "needs ERYX_TEST_GH_WASM"]
async fn p3_gh_keeps_its_config_on_the_vfs() {
    let gh = std::env::var_os("ERYX_TEST_GH_WASM").expect("ERYX_TEST_GH_WASM");
    let storage = storage(None);
    let mut vfs = HybridVfsCtx::new(storage.clone());
    vfs.add_vfs_preopen("/home", DirPerms::all(), FilePerms::all());
    let (code, out) = run_component(
        vfs,
        &PathBuf::from(gh),
        &["gh", "config", "set", "editor", "vim"],
        &[("HOME", "/home"), ("GH_NO_UPDATE_NOTIFIER", "1")],
    )
    .await;
    assert_eq!(code, 0, "{out}");
    let config = storage.read("/home/.config/gh/config.yml").await.unwrap();
    assert!(String::from_utf8_lossy(&config).contains("editor: vim"));
}
