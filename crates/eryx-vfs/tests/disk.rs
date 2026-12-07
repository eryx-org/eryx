//! `GuestFsMount` on a disk: files in a disk of opaque chunks, with the
//! filesystem a WebAssembly guest of its own, and a WASI program's
//! descriptors on the mount routed to the guest's.
//!
//! The filesystem guest (crates/eryx-guest-fs) is built on first use, which
//! needs the `wasm32-unknown-unknown` target, and so is the WASI 0.3 probe
//! every test drives the mount with (tests/fixtures/p3-fs-probe), which
//! needs `wasm32-wasip3`. Tests of what only WASI 0.2 programs can do build
//! the probe for `wasm32-wasip2` too.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use eryx_disk::{
    Device, DeviceError, Disk, DiskOptions, Geometry, Hash, MemoryDevice, MemoryObjects,
};
use eryx_vfs::{
    ArcStorage, GuestFs, GuestFsMount, GuestFsOptions, HybridVfsCtx, HybridVfsState, HybridVfsView,
    VfsError, add_hybrid_vfs_to_linker, add_hybrid_vfs_to_linker_p3,
};
use tokio::sync::{Mutex, Semaphore};
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;
use wasmtime_wasi::{I32Exit, WasiCtx, WasiCtxView, WasiView};

/// 64 KiB of file data a chunk, 4,096 chunks.
const GEOMETRY: Geometry = Geometry {
    chunk_max: 64 * 1024 + 1,
    chunk_count: 4096,
};

/// Build a crate of this repository for a wasm target and return the path of
/// what it built.
fn build(manifest: &str, target: &str, artifact: &str) -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(manifest);
    let name = manifest.parent().unwrap().file_name().unwrap().to_owned();
    let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "--quiet", "--release", "--locked"])
        .args(["--target", target, "--manifest-path"])
        .arg(&manifest)
        .env("CARGO_TARGET_DIR", &target_dir)
        .status()
        .expect("running cargo");
    assert!(
        status.success(),
        "building {} failed; is the {target} target installed (`rustup target add {target}`)?",
        manifest.display()
    );
    target_dir.join(target).join("release").join(artifact)
}

/// The filesystem guest as a component: the module cargo builds, wrapped as
/// `wasm-tools component new` does.
fn guest_component() -> &'static Vec<u8> {
    static COMPONENT: OnceLock<Vec<u8>> = OnceLock::new();
    COMPONENT.get_or_init(|| {
        let module = build(
            "../eryx-guest-fs/Cargo.toml",
            "wasm32-unknown-unknown",
            "eryx_guest_fs.wasm",
        );
        wit_component::ComponentEncoder::default()
            .module(&std::fs::read(module).unwrap())
            .unwrap()
            .validate(true)
            .encode()
            .unwrap()
    })
}

fn guest() -> &'static GuestFs {
    static GUEST: OnceLock<GuestFs> = OnceLock::new();
    GUEST.get_or_init(|| GuestFs::new(guest_component()).unwrap())
}

/// A filesystem guest whose listings never end (tests/fixtures/endless-fs).
fn endless_guest() -> GuestFs {
    let module = build(
        "tests/fixtures/endless-fs/Cargo.toml",
        "wasm32-unknown-unknown",
        "endless_fs.wasm",
    );
    let component = wit_component::ComponentEncoder::default()
        .module(&std::fs::read(module).unwrap())
        .unwrap()
        .validate(true)
        .encode()
        .unwrap();
    GuestFs::new(&component).unwrap()
}

fn formatting() -> GuestFsOptions {
    GuestFsOptions {
        format: true,
        ..GuestFsOptions::default()
    }
}

/// A device, shared with the mount, which lets go of it once it ends.
fn shared<D>(device: D) -> Arc<Mutex<D>> {
    Arc::new(Mutex::new(device))
}

/// A disk's version, mounted: a new one for `None`.
async fn mount_disk(
    objects: &Arc<MemoryObjects>,
    root: Option<Hash>,
) -> (GuestFsMount, Arc<Mutex<Disk>>) {
    let disk = match root {
        Some(root) => Disk::open(objects.clone(), root, DiskOptions::default())
            .await
            .unwrap(),
        None => Disk::create(objects.clone(), GEOMETRY, DiskOptions::default()),
    };
    let disk = shared(disk);
    let options = GuestFsOptions {
        format: root.is_none(),
        ..GuestFsOptions::default()
    };
    let mount = GuestFsMount::mount(guest(), disk.clone(), options)
        .await
        .unwrap();
    (mount, disk)
}

/// What a run of `disk` lands: the root of its next version, if it has one.
async fn land(disk: Arc<Mutex<Disk>>) -> Option<Hash> {
    let disk = Arc::try_unwrap(disk)
        .expect("the mount let go of the disk")
        .into_inner();
    disk.finish().await.unwrap().root
}

/// Unmount, and land what the run left as the disk's next version.
async fn finish(mount: GuestFsMount, disk: Arc<Mutex<Disk>>) -> Option<Hash> {
    mount.unmount().await.unwrap().synced.unwrap();
    drop(mount);
    land(disk).await
}

#[track_caller]
fn sound(problems: Vec<String>) {
    assert_eq!(problems, Vec::<String>::new());
}

/// Bytes that don't compress, different for every seed: the probe's
/// `noise`.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// What the probe's `sum` prints for `data`.
fn sum(data: &[u8]) -> String {
    let hash = data.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{} {hash:016x}", data.len())
}

fn ok() -> (i32, String) {
    (0, "ok".to_string())
}

// ---------------------------------------------------------------------------
// The probe: a WASI program with the mount as its /data
// ---------------------------------------------------------------------------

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

fn probe_engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        // As tests/p3_filesystem.rs sets it up.
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        config.wasm_component_model_more_async_builtins(true);
        config.async_stack_size(16 << 20);
        config.max_wasm_stack(8 << 20);
        Engine::new(&config).unwrap()
    })
}

fn probe() -> &'static Component {
    static PROBE: OnceLock<Component> = OnceLock::new();
    PROBE.get_or_init(|| {
        let path = build(
            "tests/fixtures/p3-fs-probe/Cargo.toml",
            "wasm32-wasip3",
            "p3-fs-probe.wasm",
        );
        Component::from_file(probe_engine(), path).unwrap()
    })
}

/// The probe built for WASI 0.2: the same program, whose filesystem calls
/// go through the hybrid VFS's WASI 0.2 bindings instead.
fn probe_p2() -> &'static Component {
    static PROBE: OnceLock<Component> = OnceLock::new();
    PROBE.get_or_init(|| {
        let path = build(
            "tests/fixtures/p3-fs-probe/Cargo.toml",
            "wasm32-wasip2",
            "p3-fs-probe.wasm",
        );
        Component::from_file(probe_engine(), path).unwrap()
    })
}

/// A store for the probe with the mount as its `/data` and `args` as its
/// arguments, and where what it prints goes.
fn probe_store(mount: &GuestFsMount, args: &[&str]) -> (Store<State>, MemoryOutputPipe) {
    // The program's only filesystem is the disk: the context's own storage
    // is mounted nowhere.
    let unused = ArcStorage::new(Arc::new(eryx_vfs::InMemoryStorage::new()));
    let mut vfs = HybridVfsCtx::new(unused);
    vfs.add_guest_fs_preopen("/data", mount.clone());
    let stdout = MemoryOutputPipe::new(1 << 20);
    let wasi = WasiCtx::builder()
        .args(&[&["probe"], args].concat())
        .stdout(stdout.clone())
        .stderr(stdout.clone())
        .build();
    let store = Store::new(
        probe_engine(),
        State {
            wasi,
            table: ResourceTable::new(),
            vfs,
        },
    );
    (store, stdout)
}

/// The probe's exit code and what it printed, or what it trapped with.
fn exited(
    result: wasmtime::Result<Result<(), ()>>,
    stdout: &MemoryOutputPipe,
) -> Result<(i32, String), String> {
    let code = match result {
        Ok(Ok(())) => 0,
        Ok(Err(())) => 1,
        Err(err) => match err.downcast_ref::<I32Exit>() {
            Some(exit) => exit.0,
            None => return Err(format!("{err:?}")),
        },
    };
    let out = String::from_utf8(stdout.contents().to_vec()).unwrap();
    Ok((code, out.trim_end().to_string()))
}

/// Run the probe (see tests/fixtures/p3-fs-probe) with the mount as its
/// `/data`, returning its exit code and what it printed.
async fn run(mount: &GuestFsMount, args: &[&str]) -> (i32, String) {
    let engine = probe_engine();
    let mut linker = Linker::<State>::new(engine);
    wasmtime_wasi::p3::add_to_linker(&mut linker).unwrap();
    linker.allow_shadowing(true);
    add_hybrid_vfs_to_linker_p3(&mut linker).unwrap();

    let (mut store, stdout) = probe_store(mount, args);
    let command =
        wasmtime_wasi::p3::bindings::Command::instantiate_async(&mut store, probe(), &linker)
            .await
            .unwrap();
    let result = store
        .run_concurrent(async move |accessor| command.wasi_cli_run().call_run(accessor).await)
        .await
        .and_then(|r| r);
    exited(result, &stdout).unwrap_or_else(|trap| panic!("the probe trapped: {trap}"))
}

/// [`run`] the probe built for WASI 0.2: what it trapped with, if it did.
async fn run_p2(mount: &GuestFsMount, args: &[&str]) -> Result<(i32, String), String> {
    run_p2_keeping_store(mount, args).await.0
}

/// [`run_p2`], and the probe's store, with whatever its program left open.
async fn run_p2_keeping_store(
    mount: &GuestFsMount,
    args: &[&str],
) -> (Result<(i32, String), String>, Store<State>) {
    let mut linker = Linker::<State>::new(probe_engine());
    wasmtime_wasi::p2::add_to_linker_async(&mut linker).unwrap();
    linker.allow_shadowing(true);
    add_hybrid_vfs_to_linker(&mut linker).unwrap();

    let (mut store, stdout) = probe_store(mount, args);
    let command =
        wasmtime_wasi::p2::bindings::Command::instantiate_async(&mut store, probe_p2(), &linker)
            .await
            .unwrap();
    let result = command.wasi_cli_run().call_run(&mut store).await;
    (exited(result, &stdout), store)
}

// ---------------------------------------------------------------------------
// The guest
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_guest_is_given_a_disk_a_clock_and_streams_and_nothing_else() {
    // What the guest asks for: chunks, the time, and the streams its files
    // are read and written through. No more of WASI, and no directory.
    let engine = Engine::default();
    let component = Component::new(&engine, guest_component()).unwrap();
    let mut imports: Vec<String> = component
        .component_type()
        .imports(&engine)
        .map(|(name, _)| name.to_string())
        .collect();
    imports.sort();
    assert_eq!(
        imports,
        [
            "eryx:disk/device@0.1.0",
            "wasi:clocks/wall-clock@0.2.12",
            "wasi:io/error@0.2.12",
            "wasi:io/streams@0.2.12",
        ]
    );

    // Something that serves no filesystem is not a filesystem guest.
    for other in [
        "(component)",
        r#"(component (import "wasi:cli/environment@0.2.0" (instance)))"#,
    ] {
        let error = format!("{:#}", GuestFs::new(other.as_bytes()).unwrap_err());
        assert!(error.contains("exports no wasi:filesystem"), "{error}");
    }
}

/// What a device does with its chunks is its own business: a mount asks it
/// for them by number, and lets go of it at the end.
#[tokio::test]
async fn a_device_of_ones_own_serves_the_guest() {
    #[derive(Default)]
    struct Counted {
        chunks: std::collections::HashMap<u32, Bytes>,
        gets: usize,
        puts: usize,
        flushes: usize,
    }

    #[async_trait::async_trait]
    impl Device for Counted {
        fn geometry(&self) -> Geometry {
            GEOMETRY
        }

        async fn get(&mut self, index: u32) -> Result<Option<Bytes>, DeviceError> {
            self.gets += 1;
            Ok(self.chunks.get(&index).cloned())
        }

        async fn put(&mut self, index: u32, data: Bytes) -> Result<(), DeviceError> {
            self.puts += 1;
            self.chunks.insert(index, data);
            Ok(())
        }

        async fn discard(&mut self, first: u32, count: u32) -> Result<(), DeviceError> {
            for index in first..first.saturating_add(count) {
                self.chunks.remove(&index);
            }
            Ok(())
        }

        async fn flush(&mut self) -> Result<(), DeviceError> {
            self.flushes += 1;
            Ok(())
        }
    }

    let device = shared(Counted::default());
    let mount = GuestFsMount::mount(guest(), device.clone(), formatting())
        .await
        .unwrap();
    assert_eq!(run(&mount, &["write", "/data/a.txt", "kept"]).await, ok());
    mount.unmount().await.unwrap().synced.unwrap();
    {
        let device = device.lock().await;
        assert!(device.puts > 0 && device.flushes > 0, "nothing was stored");
    }

    // The same chunks, mounted again, hold the file.
    let gets = device.lock().await.gets;
    let mount = GuestFsMount::mount(guest(), device.clone(), GuestFsOptions::default())
        .await
        .unwrap();
    assert_eq!(
        run(&mount, &["read", "/data/a.txt"]).await,
        (0, "kept".into())
    );
    mount.abandon().await;
    assert!(device.lock().await.gets > gets);
    // Ended, the mount has let go of the device.
    drop(mount);
    assert_eq!(Arc::strong_count(&device), 1);
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_program_reads_and_writes_files_on_a_disk() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;

    // The mount point is the disk's root, empty.
    assert_eq!(run(&mount, &["ls", "/data"]).await, (0, "".into()));
    assert_eq!(run(&mount, &["write", "/data/a.txt", "hello"]).await, ok());
    assert_eq!(
        run(&mount, &["read", "/data/a.txt"]).await,
        (0, "hello".into())
    );
    assert_eq!(
        run(&mount, &["append", "/data/a.txt", " world"]).await,
        ok()
    );
    assert_eq!(
        run(&mount, &["write", "/data/b.txt", "from the probe"]).await,
        ok()
    );
    assert_eq!(run(&mount, &["mkdir", "/data/sub"]).await, ok());
    assert_eq!(
        run(&mount, &["rename", "/data/b.txt", "/data/sub/c.txt"]).await,
        ok()
    );
    assert_eq!(
        run(&mount, &["ls", "/data", "--", "read", "/data/sub/c.txt"]).await,
        (0, "a.txt\nsub\nfrom the probe".into())
    );
    assert_eq!(run(&mount, &["excl", "/data/lock"]).await, ok());
    assert_eq!(
        run(&mount, &["excl", "/data/lock"]).await,
        (1, "error: AlreadyExists".into())
    );
    assert_eq!(
        run(&mount, &["read", "/data/nope"]).await,
        (1, "error: NotFound".into())
    );
    assert_eq!(
        run(&mount, &["rmdir", "/data/sub"]).await,
        (1, "error: DirectoryNotEmpty".into())
    );
    assert_eq!(run(&mount, &["rm", "/data/sub/c.txt"]).await, ok());
    assert_eq!(run(&mount, &["ls", "/data/sub"]).await, (0, "".into()));
    assert_eq!(
        run(&mount, &["rm", "/data/sub"]).await,
        (1, "error: IsADirectory".into())
    );

    // Bytes at an offset, and a file cut short.
    assert_eq!(
        run(&mount, &["noise", "/data/n", "7", "100000"]).await,
        ok()
    );
    assert_eq!(
        run(&mount, &["noiseat", "/data/n", "70000", "8", "50000"]).await,
        ok()
    );
    let mut n = noise(7, 100_000);
    n.truncate(70_000);
    n.extend(noise(8, 50_000));
    assert_eq!(run(&mount, &["sum", "/data/n"]).await, (0, sum(&n)));
    assert_eq!(run(&mount, &["truncate", "/data/n", "1000"]).await, ok());
    assert_eq!(run(&mount, &["sum", "/data/n"]).await, (0, sum(&n[..1000])));

    // A megabyte and a half, written 64 KiB at a time through a stream.
    assert_eq!(run(&mount, &["fill", "/data/big", "1572864"]).await, ok());
    assert_eq!(
        run(&mount, &["sum", "/data/big"]).await,
        (0, sum(&vec![b'x'; 1_572_864]))
    );

    // A file read after its name is gone, which is gone for good once it
    // is closed.
    assert_eq!(run(&mount, &["write", "/data/t", "spooled"]).await, ok());
    assert_eq!(
        run(&mount, &["unlinkread", "/data/t"]).await,
        (0, "spooled".into())
    );
    assert_eq!(
        run(&mount, &["ls", "/data"]).await,
        (0, "a.txt\nbig\nlock\nn\nsub".into())
    );

    // And it is all there for the next run.
    sound(mount.check(true).await.unwrap());
    let usage = mount.usage().await.unwrap();
    assert_eq!(usage.entries, 6);
    assert_eq!(usage.total_bytes, 4096 * 64 * 1024);
    let root = finish(mount, disk).await.unwrap();
    let (mount, _disk) = mount_disk(&objects, Some(root)).await;
    assert_eq!(
        run(&mount, &["read", "/data/a.txt"]).await,
        (0, "hello world".into())
    );
    assert_eq!(
        run(&mount, &["ls", "/data"]).await,
        (0, "a.txt\nbig\nlock\nn\nsub".into())
    );
}

/// A directory is listed as the program reads it, a page of entries at a
/// time, from WASI 0.3 and 0.2 alike: one of more entries than a page
/// lists whole, a listing left part-way leaves the filesystem as it was,
/// and a directory removed as it is listed is removed whole.
#[tokio::test]
async fn a_directory_of_many_pages_lists_whole() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;
    // Two pages and some, and two exactly.
    let mut listings = Vec::new();
    for (dir, files) in [("/data/a", 600), ("/data/b", 512)] {
        let names: Vec<String> = (0..files).map(|file| format!("file-{file:03}")).collect();
        let mut args = vec!["mkdir".to_string(), dir.to_string()];
        for name in &names {
            args.extend([
                "--".to_string(),
                "create".to_string(),
                format!("{dir}/{name}"),
            ]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert_eq!(run(&mount, &args).await.0, 0);
        listings.push((dir, names.join("\n")));
    }

    for (dir, listing) in &listings {
        assert_eq!(run(&mount, &["ls", dir]).await, (0, listing.clone()));
        assert_eq!(run_p2(&mount, &["ls", dir]).await, Ok((0, listing.clone())));
        assert_eq!(run(&mount, &["first", dir]).await, (0, "file-000".into()));
        assert_eq!(
            run_p2(&mount, &["first", dir]).await,
            Ok((0, "file-000".into()))
        );
    }
    sound(mount.check(false).await.unwrap());

    assert_eq!(run(&mount, &["rmtree", "/data/a"]).await, ok());
    assert_eq!(run_p2(&mount, &["rmtree", "/data/b"]).await, Ok(ok()));
    assert_eq!(run(&mount, &["ls", "/data"]).await, (0, "".into()));
    sound(mount.check(true).await.unwrap());
    assert!(finish(mount, disk).await.is_some());
}

/// A guest that has gone wrong may list a directory without end. That
/// costs the program that reads it, which takes what it wants, and the
/// host a page of it; a name longer than any filesystem keeps fails the
/// listing.
#[tokio::test]
async fn a_listing_that_never_ends_costs_the_host_a_page() {
    let options = GuestFsOptions {
        call_timeout: Duration::from_secs(5),
        ..GuestFsOptions::default()
    };
    let mount = GuestFsMount::mount(
        &endless_guest(),
        shared(MemoryDevice::new(GEOMETRY)),
        options,
    )
    .await
    .unwrap();
    let name = "x".repeat(4096);
    assert_eq!(run(&mount, &["first", "/data"]).await, (0, name.clone()));
    assert_eq!(run_p2(&mount, &["first", "/data"]).await, Ok((0, name)));
    for (code, out) in [
        run(&mount, &["first", "/data/long"]).await,
        run_p2(&mount, &["first", "/data/long"]).await.unwrap(),
    ] {
        assert!(code == 1 && out.starts_with("error: "), "{out}");
    }
    // Nothing it answered stopped it.
    mount.unmount().await.unwrap().synced.unwrap();
}

/// A program's store may be dropped where no runtime is, with a listing
/// the program never closed: the guest's listing is let go of all the
/// same, and the mount carries on.
#[test]
fn a_listing_left_open_goes_with_its_store_wherever_it_is_dropped() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk, store) = runtime.block_on(async {
        let (mount, disk) = mount_disk(&objects, None).await;
        let mut args = vec!["mkdir".to_string(), "/data/dir".to_string()];
        for file in 0..300 {
            args.extend([
                "--".to_string(),
                "create".to_string(),
                format!("/data/dir/{file:03}"),
            ]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert_eq!(run(&mount, &args).await.0, 0);
        let (left, store) = run_p2_keeping_store(&mount, &["leave", "/data/dir"]).await;
        assert_eq!(left, Ok((0, "000".into())));
        (mount, disk, store)
    });
    drop(store);
    runtime.block_on(async {
        assert_eq!(run(&mount, &["ls", "/data"]).await, (0, "dir".into()));
        sound(mount.check(false).await.unwrap());
        assert!(finish(mount, disk).await.is_some());
    });
}

/// Nothing leads out of a disk: not a path, not `..`, not a link. Paths
/// that would are refused as on any of the sandbox's mounts.
#[tokio::test]
async fn a_program_cannot_leave_the_disk() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, _disk) = mount_disk(&objects, None).await;
    assert_eq!(
        run(
            &mount,
            &["mkdir", "/data/sub", "--", "write", "/data/inside", "in"]
        )
        .await,
        (0, "ok\nok".into())
    );
    for path in ["/outside", "/etc/passwd"] {
        let (code, out) = run(&mount, &["read", path]).await;
        assert_eq!(code, 1, "{path}: {out}");
    }
    for path in ["/data/../outside", "/data/sub/../../outside", "/data/.."] {
        assert_eq!(
            run(&mount, &["read", path]).await,
            (1, "error: PermissionDenied".into()),
            "{path}"
        );
    }
    assert_eq!(
        run(&mount, &["write", "/data/sub/../../escaped", "x"]).await,
        (1, "error: PermissionDenied".into())
    );
    // Climbing back up to the mount itself is fine.
    assert_eq!(
        run(&mount, &["read", "/data/sub/../inside"]).await,
        (0, "in".into())
    );
    // A link is followed by the filesystem, which has nothing above its
    // root, and can't be made to lead out of the mount.
    assert_eq!(
        run(&mount, &["symlink", "../../../etc", "/data/sub/up"]).await,
        ok()
    );
    assert_eq!(
        run(&mount, &["realpath", "/data/sub/up"]).await,
        (1, "error: NotFound".into())
    );
    assert_eq!(
        run(&mount, &["symlink", "/etc", "/data/etc"]).await,
        (1, "error: PermissionDenied".into())
    );
    assert_eq!(
        run(&mount, &["ls", "/data"]).await,
        (0, "inside\nsub".into())
    );
}

/// A program makes and follows links on a disk through wasi-libc as pnpm
/// does: a package's files hard links to a store's, its directory a
/// relative symbolic link, `lstat` and `O_NOFOLLOW` to tell the links from
/// what they lead to, and link counts and inode numbers to tell files
/// apart. The next run finds them all as they were.
#[tokio::test]
async fn a_program_links_files_on_a_disk() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;
    assert_eq!(
        run(
            &mount,
            &[
                "mkdir",
                "/data/pkg",
                "--",
                "write",
                "/data/pkg/index.js",
                "exports.one = 1"
            ]
        )
        .await,
        (0, "ok\nok".into())
    );

    // A hard link: one file, the same number and two names under each name.
    assert_eq!(
        run(&mount, &["link", "/data/pkg/index.js", "/data/pkg/hard.js"]).await,
        ok()
    );
    let (code, index) = run(&mount, &["stat", "/data/pkg/index.js"]).await;
    assert!(code == 0 && index.starts_with("file 2 "), "{index}");
    assert_eq!(
        run(&mount, &["lstat", "/data/pkg/hard.js"]).await,
        (0, index.clone())
    );
    // A write under one name is read under the other, and renaming one
    // over the other changes nothing: they are one file.
    assert_eq!(
        run(
            &mount,
            &["append", "/data/pkg/hard.js", "; exports.two = 2"]
        )
        .await,
        ok()
    );
    assert_eq!(
        run(&mount, &["read", "/data/pkg/index.js"]).await,
        (0, "exports.one = 1; exports.two = 2".into())
    );
    assert_eq!(
        run(
            &mount,
            &["rename", "/data/pkg/hard.js", "/data/pkg/index.js"]
        )
        .await,
        ok()
    );
    assert_eq!(
        run(&mount, &["stat", "/data/pkg/hard.js"]).await,
        (0, index.clone())
    );

    // A symbolic link to a directory, relative as pnpm makes them.
    assert_eq!(run(&mount, &["mkdir", "/data/node_modules"]).await, ok());
    assert_eq!(
        run(&mount, &["symlink", "../pkg", "/data/node_modules/pkg"]).await,
        ok()
    );
    assert_eq!(
        run(&mount, &["readlink", "/data/node_modules/pkg"]).await,
        (0, "../pkg".into())
    );
    let (_, link) = run(&mount, &["lstat", "/data/node_modules/pkg"]).await;
    assert!(link.starts_with("symlink 1 "), "{link}");
    let (_, dir) = run(&mount, &["stat", "/data/node_modules/pkg"]).await;
    assert!(dir.starts_with("dir "), "{dir}");
    // The link's number is its own, not its directory's. (`stat` through
    // it has the link's number too with wasi-libc before
    // WebAssembly/wasi-libc#914, which asks for it without following.)
    let (_, target) = run(&mount, &["lstat", "/data/pkg"]).await;
    assert!(target.starts_with("dir "), "{target}");
    assert_ne!(link.rsplit(' ').next(), target.rsplit(' ').next());
    assert_eq!(
        run(&mount, &["stat", "/data/node_modules/pkg/hard.js"]).await,
        (0, index.clone())
    );
    assert_eq!(
        run(&mount, &["realpath", "/data/node_modules/pkg/hard.js"]).await,
        (0, "/data/pkg/hard.js".into())
    );
    // `O_NOFOLLOW` refuses the link, and opens anything else.
    assert_eq!(
        run(&mount, &["nofollow", "/data/node_modules/pkg"]).await,
        (1, "error: FilesystemLoop".into())
    );
    assert_eq!(run(&mount, &["nofollow", "/data/pkg/index.js"]).await, ok());

    // An absolute link is a path in the sandbox, read back as it was made;
    // one that leads nowhere still lists, with the kind it is, and making a
    // file there exclusively finds the link.
    assert_eq!(
        run(&mount, &["symlink", "/data/pkg/index.js", "/data/absolute"]).await,
        ok()
    );
    assert_eq!(
        run(
            &mount,
            &["readlink", "/data/absolute", "--", "read", "/data/absolute"]
        )
        .await,
        (
            0,
            "/data/pkg/index.js\nexports.one = 1; exports.two = 2".into()
        )
    );
    assert_eq!(
        run(&mount, &["symlink", "nowhere", "/data/dangling"]).await,
        ok()
    );
    assert_eq!(
        run(&mount, &["types", "/data"]).await,
        (
            0,
            "absolute symlink\ndangling symlink\nnode_modules dir\npkg dir".into()
        )
    );
    assert_eq!(
        run(&mount, &["excl", "/data/dangling"]).await,
        (1, "error: AlreadyExists".into())
    );

    // What can't be.
    for (args, error) in [
        (["link", "/data/pkg", "/data/pkg2"], "PermissionDenied"),
        (
            ["link", "/data/pkg/index.js", "/data/absolute"],
            "AlreadyExists",
        ),
        (["symlink", "x", "/data/pkg/index.js"], "AlreadyExists"),
        (["symlink", "/", "/data/root"], "PermissionDenied"),
    ] {
        assert_eq!(
            run(&mount, &args).await,
            (1, format!("error: {error}")),
            "{args:?}"
        );
    }
    assert_eq!(
        run(&mount, &["readlink", "/data/pkg/index.js"]).await,
        (1, "error: InvalidInput".into())
    );
    assert_eq!(
        run(
            &mount,
            &[
                "symlink",
                "loop-b",
                "/data/loop-a",
                "--",
                "symlink",
                "loop-a",
                "/data/loop-b",
                "--",
                "read",
                "/data/loop-a"
            ]
        )
        .await,
        (1, "ok\nok\nerror: FilesystemLoop".into())
    );
    sound(mount.check(true).await.unwrap());

    // All of it is there for the next run.
    let root = finish(mount, disk).await.unwrap();
    let (mount, disk) = mount_disk(&objects, Some(root)).await;
    assert_eq!(
        run(
            &mount,
            &[
                "readlink",
                "/data/node_modules/pkg",
                "--",
                "stat",
                "/data/pkg/hard.js",
                "--",
                "readlink",
                "/data/absolute"
            ]
        )
        .await,
        (0, format!("../pkg\n{index}\n/data/pkg/index.js"))
    );

    // Removing a tree removes the links in it, not what they lead to, and
    // removing a name leaves the file its others.
    assert_eq!(run(&mount, &["rmtree", "/data/node_modules"]).await, ok());
    assert_eq!(
        run(&mount, &["read", "/data/pkg/index.js"]).await,
        (0, "exports.one = 1; exports.two = 2".into())
    );
    assert_eq!(run(&mount, &["rm", "/data/pkg/hard.js"]).await, ok());
    let (_, index) = run(&mount, &["stat", "/data/pkg/index.js"]).await;
    assert!(index.starts_with("file 1 "), "{index}");
    sound(mount.check(true).await.unwrap());
    assert!(finish(mount, disk).await.is_some());
}

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_run_lands_a_version_the_next_run_opens() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;
    let big = noise(1, 300_000);
    assert_eq!(
        run(
            &mount,
            &[
                "mkdir",
                "/data/src",
                "--",
                "noise",
                "/data/src/big",
                "1",
                "300000",
                "--",
                "write",
                "/data/note",
                "first run"
            ]
        )
        .await,
        (0, "ok\nok\nok".into())
    );
    let ended = mount.clone();
    let first = finish(mount, disk).await.expect("a new disk has a version");
    // Unmounted, the mount answers nothing.
    assert_eq!(run(&ended, &["read", "/data/note"]).await.0, 1);
    assert!(ended.unmount().await.is_err());

    // A run that only reads lands nothing, and stores nothing; nor do
    // changes that find nothing to change.
    let stored = objects.len();
    let (mount, disk) = mount_disk(&objects, Some(first)).await;
    assert_eq!(
        run(
            &mount,
            &[
                "read",
                "/data/note",
                "--",
                "sum",
                "/data/src/big",
                "--",
                "ls",
                "/data/src",
                "--",
                "create",
                "/data/note",
                "--",
                "mkdir",
                "/data/src"
            ]
        )
        .await,
        (
            1,
            format!("first run\n{}\nbig\nok\nerror: AlreadyExists", sum(&big))
        )
    );
    assert_eq!(finish(mount, disk).await, None);
    assert_eq!(objects.len(), stored);

    // A run that changes something lands the next version, and the one
    // before is still there to open.
    let (mount, disk) = mount_disk(&objects, Some(first)).await;
    assert_eq!(
        run(
            &mount,
            &[
                "append",
                "/data/note",
                ", second run",
                "--",
                "rm",
                "/data/src/big"
            ]
        )
        .await,
        (0, "ok\nok".into())
    );
    let second = finish(mount, disk).await.expect("the run changed the disk");
    assert_ne!(second, first);

    let (mount, _disk) = mount_disk(&objects, Some(second)).await;
    assert_eq!(
        run(&mount, &["read", "/data/note", "--", "ls", "/data/src"]).await,
        (0, "first run, second run".into())
    );
    sound(mount.check(true).await.unwrap());
    let (mount, _disk) = mount_disk(&objects, Some(first)).await;
    assert_eq!(run(&mount, &["sum", "/data/src/big"]).await, (0, sum(&big)));
    sound(mount.check(true).await.unwrap());
}

/// A run's changes are stored when it unmounts: one that is given up on,
/// or dropped, lands nothing, whatever its program synced.
#[tokio::test]
async fn a_mount_given_up_on_lands_nothing() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;
    assert_eq!(run(&mount, &["write", "/data/kept", "kept"]).await, ok());
    let root = finish(mount, disk).await.unwrap();

    let (mount, disk) = mount_disk(&objects, Some(root)).await;
    assert_eq!(run(&mount, &["write", "/data/lost", "x"]).await, ok());
    mount.abandon().await;
    assert_eq!(run(&mount, &["read", "/data/kept"]).await.0, 1);
    drop(mount);
    assert_eq!(land(disk).await, None);

    let (mount, disk) = mount_disk(&objects, Some(root)).await;
    assert_eq!(run(&mount, &["write", "/data/more", "x"]).await, ok());
    drop(mount);
    assert_eq!(land(disk).await, None);

    let (mount, _disk) = mount_disk(&objects, Some(root)).await;
    assert_eq!(run(&mount, &["ls", "/data"]).await, (0, "kept".into()));
    sound(mount.check(true).await.unwrap());
}

#[tokio::test]
async fn a_read_only_disk_refuses_changes() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;
    assert_eq!(run(&mount, &["write", "/data/f", "data"]).await, ok());
    let root = finish(mount, disk).await.unwrap();

    let disk = Disk::open(
        objects.clone(),
        root,
        DiskOptions {
            read_only: true,
            ..DiskOptions::default()
        },
    )
    .await
    .unwrap();
    let disk = shared(disk);
    let options = GuestFsOptions {
        read_only: true,
        ..GuestFsOptions::default()
    };
    let mount = GuestFsMount::mount(guest(), disk.clone(), options)
        .await
        .unwrap();
    assert!(mount.read_only());
    assert_eq!(run(&mount, &["read", "/data/f"]).await, (0, "data".into()));
    for args in [
        &["write", "/data/f", "x"][..],
        &["write", "/data/g", "x"],
        &["append", "/data/f", "x"],
        &["truncate", "/data/f", "0"],
        &["rm", "/data/f"],
        &["mkdir", "/data/d"],
        &["rename", "/data/f", "/data/g"],
        &["symlink", "f", "/data/l"],
        &["link", "/data/f", "/data/h"],
    ] {
        assert_eq!(
            run(&mount, args).await,
            (1, "error: ReadOnlyFilesystem".into()),
            "{args:?}"
        );
    }
    assert_eq!(finish(mount, disk).await, None);

    // An empty disk is not formatted by a mount that may not write, and
    // isn't a filesystem to a mount that doesn't format it.
    let options = GuestFsOptions {
        read_only: true,
        format: true,
        ..GuestFsOptions::default()
    };
    let empty = shared(MemoryDevice::new(GEOMETRY));
    let refused = GuestFsMount::mount(guest(), empty.clone(), options).await;
    assert!(matches!(refused, Err(VfsError::Storage(_))), "{refused:?}");
    let refused = GuestFsMount::mount(guest(), empty, GuestFsOptions::default()).await;
    assert!(matches!(refused, Err(VfsError::Storage(_))), "{refused:?}");
}

// ---------------------------------------------------------------------------
// Devices that fail
// ---------------------------------------------------------------------------

/// A device that can be made to fail to store, to never answer, or to wait
/// before it answers.
struct Unreliable {
    inner: MemoryDevice,
    fail_puts: Arc<AtomicBool>,
    hang: Arc<AtomicBool>,
    /// Every `get` waits for a permit.
    gate: Option<Arc<Semaphore>>,
}

impl Unreliable {
    fn new() -> Self {
        Self {
            inner: MemoryDevice::new(GEOMETRY),
            fail_puts: Arc::default(),
            hang: Arc::default(),
            gate: None,
        }
    }
}

#[async_trait::async_trait]
impl Device for Unreliable {
    fn geometry(&self) -> Geometry {
        self.inner.geometry()
    }

    async fn get(&mut self, index: u32) -> Result<Option<Bytes>, DeviceError> {
        if self.hang.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        self.inner.get(index).await
    }

    async fn put(&mut self, index: u32, data: Bytes) -> Result<(), DeviceError> {
        if self.fail_puts.load(Ordering::Relaxed) {
            return Err(DeviceError::Failed);
        }
        self.inner.put(index, data).await
    }

    async fn discard(&mut self, first: u32, count: u32) -> Result<(), DeviceError> {
        self.inner.discard(first, count).await
    }

    async fn flush(&mut self) -> Result<(), DeviceError> {
        self.inner.flush().await
    }
}

/// A device with `/data/f`, `bytes` of noise, on it, unmounted: a mount of
/// it has none of the file in memory.
async fn with_a_file(device: &Arc<Mutex<Unreliable>>, bytes: usize) -> Vec<u8> {
    let mount = GuestFsMount::mount(guest(), device.clone(), formatting())
        .await
        .unwrap();
    let length = bytes.to_string();
    assert_eq!(run(&mount, &["noise", "/data/f", "2", &length]).await, ok());
    mount.unmount().await.unwrap().synced.unwrap();
    noise(2, bytes)
}

#[tokio::test]
async fn a_device_that_fails_stops_the_filesystem_and_nothing_else() {
    let device = shared(Unreliable::new());
    let fail_puts = device.lock().await.fail_puts.clone();
    let data = with_a_file(&device, 1000).await;

    // The device stops storing. The run's changes can't be stored, and the
    // mount says so.
    let mount = GuestFsMount::mount(guest(), device.clone(), GuestFsOptions::default())
        .await
        .unwrap();
    fail_puts.store(true, Ordering::Relaxed);
    run(&mount, &["write", "/data/lost", "x"]).await;
    let unmounted = mount.unmount().await.unwrap();
    assert!(
        matches!(unmounted.synced, Err(VfsError::Storage(_))),
        "{:?}",
        unmounted.synced
    );

    // What was stored before is what the device has, and it mounts again.
    fail_puts.store(false, Ordering::Relaxed);
    let mount = GuestFsMount::mount(guest(), device.clone(), GuestFsOptions::default())
        .await
        .unwrap();
    assert_eq!(
        run(&mount, &["ls", "/data", "--", "sum", "/data/f"]).await,
        (0, format!("f\n{}", sum(&data)))
    );
    sound(mount.check(true).await.unwrap());
}

#[tokio::test]
async fn a_call_that_does_not_return_is_given_up_on() {
    let device = shared(Unreliable::new());
    let hang = device.lock().await.hang.clone();
    with_a_file(&device, 200_000).await;
    let options = GuestFsOptions {
        call_timeout: Duration::from_millis(200),
        ..GuestFsOptions::default()
    };
    let mount = GuestFsMount::mount(guest(), device.clone(), options)
        .await
        .unwrap();
    hang.store(true, Ordering::Relaxed);
    let started = std::time::Instant::now();
    assert_eq!(run(&mount, &["sum", "/data/f"]).await.0, 1);
    assert!(started.elapsed() < Duration::from_secs(5));
    // The guest was cut off part-way: it is not asked anything again.
    hang.store(false, Ordering::Relaxed);
    assert_eq!(run(&mount, &["ls", "/data"]).await.0, 1);
    assert!(mount.unmount().await.unwrap().synced.is_err());
}

/// An operation the guest has begun is finished, whoever stops waiting
/// for it: the guest is never left half-way through a call, and a sandbox
/// that is stopped in the middle of one leaves a filesystem to store.
#[tokio::test]
async fn a_program_stopped_mid_call_leaves_a_filesystem_to_store() {
    let device = shared(Unreliable::new());
    let data = with_a_file(&device, 200_000).await;
    let gate = Arc::new(Semaphore::new(1 << 20));
    device.lock().await.gate = Some(gate.clone());
    let mount = GuestFsMount::mount(guest(), device.clone(), GuestFsOptions::default())
        .await
        .unwrap();
    // From here, the device answers nothing: the mount has read what it
    // needs, and none of the file.
    let open = gate.available_permits() as u32;
    gate.acquire_many(open).await.unwrap().forget();

    // The device doesn't answer, and the program is stopped while the
    // guest waits for it.
    let stopped =
        tokio::time::timeout(Duration::from_millis(300), run(&mount, &["sum", "/data/f"])).await;
    assert!(stopped.is_err(), "{stopped:?}");

    // Once it answers, the guest finishes the call by itself, and what
    // comes after waits its turn.
    gate.add_permits(100_000);
    assert_eq!(run(&mount, &["sum", "/data/f"]).await, (0, sum(&data)));
    assert_eq!(run(&mount, &["write", "/data/g", "after"]).await, ok());
    mount.unmount().await.unwrap().synced.unwrap();
    device.lock().await.gate = None;
    let mount = GuestFsMount::mount(guest(), device.clone(), GuestFsOptions::default())
        .await
        .unwrap();
    assert_eq!(run(&mount, &["read", "/data/g"]).await, (0, "after".into()));
    sound(mount.check(true).await.unwrap());
}

/// A disk is whatever an earlier run left in it. One that holds anything
/// but a filesystem costs that disk's guest, which fails or is stopped,
/// and nothing of the host.
#[tokio::test]
async fn a_disk_that_was_tampered_with_fails_in_the_guest() {
    const FILES: u64 = 200;
    let device = shared(MemoryDevice::new(GEOMETRY));
    let mount = GuestFsMount::mount(guest(), device.clone(), formatting())
        .await
        .unwrap();
    let mut args = vec!["mkdir".to_string(), "/data/dir".to_string()];
    for file in 0..FILES {
        args.extend([
            "--".to_string(),
            "noise".to_string(),
            format!("/data/dir/file-{file}"),
            file.to_string(),
            "3000".to_string(),
        ]);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_eq!(run(&mount, &args).await.0, 0);
    mount.unmount().await.unwrap().synced.unwrap();
    drop(mount);
    let mut good = Arc::try_unwrap(device).unwrap().into_inner();
    let mut live: Vec<(u32, Bytes)> = Vec::new();
    for index in 0..GEOMETRY.chunk_count {
        if let Some(chunk) = good.get(index).await.unwrap() {
            live.push((index, chunk));
        }
    }
    assert!(live.len() > 10);

    // What a sound disk gives: every file listed, a few of them read, and
    // a new one written.
    let mut names: Vec<String> = (0..FILES).map(|file| format!("file-{file}")).collect();
    names.sort();
    let mut expected = names.join("\n");
    let mut args = vec![
        "ls".to_string(),
        "/data/dir".to_string(),
        "--".to_string(),
        "write".to_string(),
        "/data/dir/new".to_string(),
        "x".to_string(),
    ];
    expected.push_str("\nok");
    for file in (0..FILES).step_by(7) {
        args.extend([
            "--".to_string(),
            "sum".to_string(),
            format!("/data/dir/file-{file}"),
        ]);
        expected.push('\n');
        expected.push_str(&sum(&noise(file, 3000)));
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    // Every chunk in turn: cut short, filled with noise, or swapped for
    // another's.
    let mut noticed = 0;
    for (round, (index, chunk)) in live.iter().enumerate() {
        let mut device = MemoryDevice::new(GEOMETRY);
        for (other, chunk) in &live {
            device.put(*other, chunk.clone()).await.unwrap();
        }
        let damaged: Bytes = match round % 3 {
            0 => chunk.slice(..chunk.len() / 2),
            1 => noise(round as u64, chunk.len()).into(),
            _ => live[(round + 1) % live.len()].1.clone(),
        };
        device.put(*index, damaged).await.unwrap();

        let options = GuestFsOptions {
            call_timeout: Duration::from_secs(20),
            ..GuestFsOptions::default()
        };
        // Whatever it does, it comes back: with an answer, or an error.
        let Ok(mount) = GuestFsMount::mount(guest(), shared(device), options).await else {
            noticed += 1;
            continue;
        };
        let mut failed = run(&mount, &args).await != (0, expected.clone());
        failed |= mount
            .check(true)
            .await
            .map_or(true, |problems| !problems.is_empty());
        failed |= mount.unmount().await.map_or(true, |u| u.synced.is_err());
        noticed += usize::from(failed);
    }
    // Most damage is noticed; none of it is the host's problem.
    assert!(
        noticed * 2 > live.len(),
        "{noticed} of {} noticed",
        live.len()
    );
    // The sound one still is.
    let mount = GuestFsMount::mount(guest(), shared(good), GuestFsOptions::default())
        .await
        .unwrap();
    assert_eq!(run(&mount, &args).await, (0, expected));
}

/// A full disk says so (`ENOSPC`) and loses nothing for it: what a file
/// held before a write that didn't fit is still there.
#[tokio::test]
async fn a_full_disk_has_no_room_for_changes_and_loses_nothing() {
    // 32 chunks of 64 KiB: two megabytes, less the filesystem's own.
    let small = Geometry {
        chunk_max: 64 * 1024 + 1,
        chunk_count: 32,
    };
    let mount = GuestFsMount::mount(guest(), shared(MemoryDevice::new(small)), formatting())
        .await
        .unwrap();
    let full = (1, "error: StorageFull".to_string());
    assert_eq!(
        run(
            &mount,
            &[
                "noise",
                "/data/f",
                "1",
                "200000",
                "--",
                "write",
                "/data/small",
                "small"
            ]
        )
        .await,
        (0, "ok\nok".into())
    );

    // Fill what is left.
    assert_eq!(run(&mount, &["fill", "/data/fill", "4194304"]).await, full);
    let free = mount.usage().await.unwrap().free_bytes;
    assert!(free < 64 * 1024, "{free}");

    // Nothing more fits: not over what a file holds, and not in a file
    // that isn't there.
    assert_eq!(
        run(&mount, &["noiseat", "/data/f", "10", "4", "100000"]).await,
        full
    );
    assert_eq!(
        run(&mount, &["noise", "/data/new", "7", "100000"]).await,
        full
    );
    assert_eq!(
        run(&mount, &["sum", "/data/f", "--", "read", "/data/small"]).await,
        (0, format!("{}\nsmall", sum(&noise(1, 200_000))))
    );
    sound(mount.check(true).await.unwrap());

    // Removing a file gives its room back.
    assert_eq!(
        run(
            &mount,
            &[
                "rm",
                "/data/fill",
                "--",
                "noise",
                "/data/new",
                "7",
                "100000"
            ]
        )
        .await,
        (0, "ok\nok".into())
    );
    assert_eq!(
        run(&mount, &["sum", "/data/new"]).await,
        (0, sum(&noise(7, 100_000)))
    );
    sound(mount.check(true).await.unwrap());
    mount.unmount().await.unwrap().synced.unwrap();
}

#[tokio::test]
async fn a_guest_is_held_to_its_memory() {
    let options = GuestFsOptions {
        // Less than the guest needs to hold eight megabytes of file data.
        max_memory: 4 << 20,
        ..formatting()
    };
    let failed =
        match GuestFsMount::mount(guest(), shared(MemoryDevice::new(GEOMETRY)), options).await {
            Err(_) => true,
            Ok(mount) => {
                run(&mount, &["noise", "/data/f", "3", "8388608"]).await.0 != 0
                    || mount.unmount().await.unwrap().synced.is_err()
            }
        };
    assert!(failed, "the guest used more memory than it was allowed");

    // One with room says how much it took: more than what it was written,
    // and no more than it was allowed.
    let options = GuestFsOptions {
        max_memory: 64 << 20,
        ..formatting()
    };
    let mount = GuestFsMount::mount(guest(), shared(MemoryDevice::new(GEOMETRY)), options)
        .await
        .unwrap();
    assert_eq!(
        run(&mount, &["noise", "/data/f", "3", "8388608"]).await,
        ok()
    );
    let unmounted = mount.unmount().await.unwrap();
    unmounted.synced.unwrap();
    assert!(
        (8 << 20..=64 << 20).contains(&unmounted.memory_peak),
        "{}",
        unmounted.memory_peak
    );
}

/// What a WASI 0.2 program writes to a stream waits in the host's memory
/// until it goes to the guest, so a write past what `check-write`
/// permitted traps, as WASI says it does. std's writes keep to the permit,
/// and what was permitted lands.
#[tokio::test]
async fn a_wasi_0_2_program_writes_no_more_than_check_write_permits() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;
    assert_eq!(
        run_p2(
            &mount,
            &["fill", "/data/big", "1572864", "--", "sum", "/data/big"]
        )
        .await,
        Ok((0, format!("ok\n{}", sum(&vec![b'x'; 1_572_864]))))
    );

    let trapped = run_p2(&mount, &["unpermitted", "over"]).await.unwrap_err();
    assert!(trapped.contains("write not permitted"), "{trapped}");
    // The write that was permitted went to the guest as the stream went.
    assert_eq!(
        run(&mount, &["sum", "/data/over"]).await,
        (0, sum(&[b'x'; 64 * 1024]))
    );
    sound(mount.check(true).await.unwrap());
    assert!(finish(mount, disk).await.is_some());
}

/// A stream outlives the descriptor it was opened on, as WASI has it: a
/// program that drops the descriptor first still reads the stream to its
/// end, and the filesystem carries on. The guest's descriptor goes once the
/// stream does.
#[tokio::test]
async fn a_stream_outlives_its_descriptor() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;
    assert_eq!(
        run(
            &mount,
            &["write", "/data/kept", "read after its file closed"]
        )
        .await,
        (0, "ok".to_string())
    );
    assert_eq!(
        run_p2(&mount, &["orphaned", "kept"]).await,
        Ok((0, "read after its file closed".to_string()))
    );
    // The mount is as it was: what comes next still works, and lands.
    assert_eq!(
        run(
            &mount,
            &["append", "/data/kept", "!", "--", "read", "/data/kept"]
        )
        .await,
        (0, "ok\nread after its file closed!".to_string())
    );
    sound(mount.check(true).await.unwrap());
    assert!(finish(mount, disk).await.is_some());
}

/// A file a program unlinked and never closed is let go of when the
/// program's store is, not only at unmount: its descriptor goes with the
/// store, and with it the guest's hold on the file.
#[tokio::test]
async fn a_file_left_open_and_unlinked_goes_with_its_program() {
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;
    assert_eq!(
        run(&mount, &["fill", "/data/big", "1048576"]).await,
        (0, "ok".to_string())
    );
    let used = mount.usage().await.unwrap().used_bytes;
    let (left, store) = run_p2_keeping_store(&mount, &["unlinkkeep", "/data/big"]).await;
    assert_eq!(left, Ok((0, "ok".to_string())));
    // Unlinked but open: its bytes are still in use.
    assert_eq!(mount.usage().await.unwrap().used_bytes, used);
    drop(store);
    // And once the program is gone, they are not.
    let after = mount.usage().await.unwrap().used_bytes;
    assert!(after < used, "{after} of {used} still in use");
    assert_eq!(run(&mount, &["ls", "/data"]).await, (0, String::new()));
    sound(mount.check(true).await.unwrap());
    assert!(finish(mount, disk).await.is_some());
}

/// Programs appending to one file at once, a line a write, through streams,
/// and each writing a file of its own: every line lands once, and every
/// file whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn programs_appending_together_keep_every_line_once() {
    const PROGRAMS: usize = 4;
    const LINES: usize = 40;
    let objects = Arc::new(MemoryObjects::new());
    let (mount, disk) = mount_disk(&objects, None).await;
    let runs: Vec<_> = (0..PROGRAMS)
        .map(|program| {
            let mount = mount.clone();
            tokio::spawn(async move {
                let (tag, n) = (format!("p{program}"), LINES.to_string());
                let own = format!("/data/p{program}");
                let seed = program.to_string();
                run(
                    &mount,
                    &[
                        "appendn",
                        "/data/log",
                        &tag,
                        &n,
                        "--",
                        "noise",
                        &own,
                        &seed,
                        "5000",
                    ],
                )
                .await
            })
        })
        .collect();
    for run in runs {
        assert_eq!(run.await.unwrap(), (0, "ok\nok".into()));
    }
    let (_, log) = run(&mount, &["read", "/data/log"]).await;
    let mut lines: Vec<&str> = log.lines().collect();
    lines.sort_unstable();
    let mut expected: Vec<String> = (0..PROGRAMS)
        .flat_map(|p| (0..LINES).map(move |l| format!("p{p}-{l:03}")))
        .collect();
    expected.sort_unstable();
    assert_eq!(lines, expected);
    for program in 0..PROGRAMS {
        assert_eq!(
            run(&mount, &["sum", &format!("/data/p{program}")]).await,
            (0, sum(&noise(program as u64, 5000)))
        );
    }
    sound(mount.check(true).await.unwrap());
    assert!(finish(mount, disk).await.is_some());
}
