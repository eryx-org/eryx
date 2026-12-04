//! `GuestFsStorage` on a volume: files in a volume of opaque chunks, with
//! the filesystem a WebAssembly guest of its own.
//!
//! The filesystem guest (crates/eryx-guest-fs) is built on first use, which
//! needs the `wasm32-unknown-unknown` target; the tests that run a program
//! against the volume also build the WASI 0.3 probe
//! (tests/fixtures/p3-fs-probe), which needs `wasm32-wasip3`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use eryx_vfs::{
    ArcStorage, DirPerms, FilePerms, GuestFs, GuestFsBacking, GuestFsOptions, GuestFsState,
    GuestFsStorage, HybridVfsCtx, HybridVfsState, HybridVfsView, VfsError, VfsStorage,
    add_hybrid_vfs_to_linker_p3,
};
use eryx_volume::{
    Device, DeviceError, Geometry, Hash, MemoryDevice, MemoryObjects, Volume, VolumeOptions,
};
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

fn formatting() -> GuestFsOptions {
    GuestFsOptions {
        format: true,
        ..GuestFsOptions::default()
    }
}

/// A new volume in `objects`, mounted at `/data`.
async fn new_volume(objects: &Arc<MemoryObjects>) -> Arc<GuestFsStorage<Volume>> {
    let volume = Volume::create(objects.clone(), GEOMETRY, VolumeOptions::default());
    Arc::new(
        GuestFsStorage::mount(guest(), volume, "/data", formatting())
            .await
            .unwrap(),
    )
}

/// The version `root` of a volume in `objects`, mounted at `/data`.
async fn open_volume(objects: &Arc<MemoryObjects>, root: Hash) -> Arc<GuestFsStorage<Volume>> {
    let volume = Volume::open(objects.clone(), root, VolumeOptions::default())
        .await
        .unwrap();
    let options = GuestFsOptions::default();
    Arc::new(
        GuestFsStorage::mount(guest(), volume, "/data", options)
            .await
            .unwrap(),
    )
}

/// Unmount, and land what the run flushed as the volume's next version.
async fn finish(storage: &GuestFsStorage<Volume>) -> Option<Hash> {
    let unmounted = storage.unmount().await.unwrap();
    unmounted.synced.unwrap();
    unmounted.backing.finish().await.unwrap().root
}

#[track_caller]
fn sound(problems: Vec<String>) {
    assert_eq!(problems, Vec::<String>::new());
}

/// Bytes that don't compress, different for every seed.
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

/// A backing that offers a guest nothing.
struct Nothing;

impl GuestFsBacking for Nothing {
    fn add_to_linker(_: &mut Linker<GuestFsState<Self>>) -> wasmtime::Result<()> {
        Ok(())
    }
}

/// A backing that isn't a [`Device`]: it serves the guest's imports itself,
/// from chunks it keeps in memory, and counts what it is asked.
#[derive(Default)]
struct Counted {
    chunks: std::collections::HashMap<u32, Vec<u8>>,
    gets: usize,
    puts: usize,
    flushes: usize,
}

mod on_volume {
    wasmtime::component::bindgen!({
        path: "wit-volume",
        world: "on-volume",
        imports: { default: async },
    });
}

use on_volume::eryx::volume::device as wit_device;

impl wit_device::Host for Counted {
    async fn get_geometry(&mut self) -> wit_device::Geometry {
        wit_device::Geometry {
            chunk_max: GEOMETRY.chunk_max,
            chunk_count: GEOMETRY.chunk_count,
        }
    }

    async fn get(&mut self, index: u32) -> Result<Option<Vec<u8>>, wit_device::Error> {
        self.gets += 1;
        Ok(self.chunks.get(&index).cloned())
    }

    async fn put(&mut self, index: u32, data: Vec<u8>) -> Result<(), wit_device::Error> {
        self.puts += 1;
        self.chunks.insert(index, data);
        Ok(())
    }

    async fn discard(&mut self, first: u32, count: u32) -> Result<(), wit_device::Error> {
        for index in first..first.saturating_add(count) {
            self.chunks.remove(&index);
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), wit_device::Error> {
        self.flushes += 1;
        Ok(())
    }
}

impl GuestFsBacking for Counted {
    fn add_to_linker(linker: &mut Linker<GuestFsState<Self>>) -> wasmtime::Result<()> {
        wit_device::add_to_linker::<_, wasmtime::component::HasSelf<Self>>(linker, |state| {
            state.backing()
        })
    }
}

/// What a guest is kept in is its backing's business, not the storage's: a
/// backing defines the guest's imports, and gets itself back at the end.
#[tokio::test]
async fn a_backing_of_ones_own_serves_the_guest() {
    guest().runs_on::<Counted>().unwrap();
    let storage = GuestFsStorage::mount(guest(), Counted::default(), "/data", formatting())
        .await
        .unwrap();
    storage.write("/data/a.txt", b"kept").await.unwrap();
    let unmounted = storage.unmount().await.unwrap();
    unmounted.synced.unwrap();
    let backing = unmounted.backing;
    assert!(
        backing.puts > 0 && backing.flushes > 0,
        "nothing was stored"
    );

    // The same chunks, mounted again, hold the file.
    let storage = GuestFsStorage::mount(guest(), backing, "/data", GuestFsOptions::default())
        .await
        .unwrap();
    assert_eq!(storage.read("/data/a.txt").await.unwrap(), b"kept");
    assert!(storage.abandon().await.unwrap().gets > 0);
}

#[tokio::test]
async fn the_guest_is_given_a_volume_and_a_clock_and_nothing_else() {
    // What the guest asks for: chunks and the time. No WASI, no directory.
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
        ["eryx:guest-fs/clock@0.1.0", "eryx:volume/device@0.1.0"]
    );

    // And what it is given is what its backing offers, with the time: a
    // device offers itself, so the guest runs on one.
    guest().runs_on::<MemoryDevice>().unwrap();
    guest().runs_on::<Volume>().unwrap();
    // On a backing that offers nothing, its import is one nobody answers:
    // it is not started, here or when it is mounted. A guest that grew a
    // WASI import would fare the same on a device.
    let error = format!("{:#}", guest().runs_on::<Nothing>().unwrap_err());
    assert!(error.contains("eryx:volume/device"), "{error}");
    let refused = GuestFsStorage::mount(guest(), Nothing, "/data", formatting()).await;
    assert!(
        matches!(&refused, Err(VfsError::Storage(why)) if why.contains("did not start")),
        "{refused:?}"
    );

    // Something that serves no filesystem is not a filesystem guest.
    let other = r#"(component (import "wasi:cli/environment@0.2.0" (instance)))"#;
    let error = GuestFs::new(other.as_bytes()).unwrap_err().to_string();
    assert!(error.contains("eryx:guest-fs/filesystem"), "{error}");
}

#[tokio::test]
async fn a_volume_serves_files_as_any_storage_does() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = new_volume(&objects).await;

    // The mount point is the volume's root.
    assert!(storage.stat("/data").await.unwrap().is_dir);
    assert!(storage.exists("/data").await.unwrap());
    assert_eq!(storage.list("/data").await.unwrap().len(), 0);
    storage.mkdir_sync("/data").unwrap();
    assert!(storage.mkdir_sync("/data/x").is_err());

    storage.write("/data/a.txt", b"hello").await.unwrap();
    assert_eq!(storage.read("/data/a.txt").await.unwrap(), b"hello");
    assert_eq!(storage.append("/data/a.txt", b" world").await.unwrap(), 11);
    assert_eq!(
        storage.read_at("/data/a.txt", 6, 100).await.unwrap(),
        b"world"
    );
    assert_eq!(storage.read_at("/data/a.txt", 11, 5).await.unwrap(), b"");
    storage.write_at("/data/a.txt", 13, b"!").await.unwrap();
    assert_eq!(
        storage.read("/data/a.txt").await.unwrap(),
        b"hello world\0\0!"
    );
    storage.set_size("/data/a.txt", 5).await.unwrap();
    // Writing replaces what was there.
    storage.write("/data/a.txt", b"hi").await.unwrap();
    assert_eq!(storage.read("/data/a.txt").await.unwrap(), b"hi");
    let meta = storage.stat("/data/a.txt").await.unwrap();
    assert_eq!((meta.is_dir, meta.size), (false, 2));

    // Made by whoever asks first, and only by them if they insist.
    assert!(storage.create_file("/data/new", true).await.unwrap());
    assert!(!storage.create_file("/data/new", false).await.unwrap());
    assert!(matches!(
        storage.create_file("/data/new", true).await,
        Err(VfsError::AlreadyExists(_))
    ));
    // Appending and writing at an offset make the file too.
    assert_eq!(storage.append("/data/log", b"one\n").await.unwrap(), 4);
    storage.write_at("/data/empty", 0, b"").await.unwrap();
    assert_eq!(storage.stat("/data/empty").await.unwrap().size, 0);

    storage.mkdir("/data/sub").await.unwrap();
    assert!(!storage.create_file("/data/sub", false).await.unwrap());
    storage.mkdir("/data/sub/deep").await.unwrap();
    storage
        .rename("/data/a.txt", "/data/sub/deep/b.txt")
        .await
        .unwrap();
    assert!(!storage.exists("/data/a.txt").await.unwrap());
    assert_eq!(storage.read("/data/sub/deep/b.txt").await.unwrap(), b"hi");
    let names = |entries: Vec<eryx_vfs::DirEntry>| -> Vec<(String, bool, u64)> {
        entries
            .into_iter()
            .map(|e| (e.name, e.metadata.is_dir, e.metadata.size))
            .collect()
    };
    assert_eq!(
        names(storage.list("/data").await.unwrap()),
        [
            ("empty".to_string(), false, 0),
            ("log".to_string(), false, 4),
            ("new".to_string(), false, 0),
            ("sub".to_string(), true, 0),
        ]
    );

    let at = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
    storage
        .set_times("/data/log", None, Some(at))
        .await
        .unwrap();
    assert_eq!(storage.stat("/data/log").await.unwrap().modified, at);

    // What a storage says when it can't.
    let kind = |result: Result<(), VfsError>| std::mem::discriminant(&result.unwrap_err());
    let is = |error: VfsError| std::mem::discriminant(&error);
    assert_eq!(
        kind(storage.read("/data/nope").await.map(drop)),
        is(VfsError::NotFound(String::new()))
    );
    assert_eq!(
        kind(storage.read("/data/sub").await.map(drop)),
        is(VfsError::NotFile(String::new()))
    );
    assert_eq!(
        kind(storage.list("/data/log").await.map(drop)),
        is(VfsError::NotDirectory(String::new()))
    );
    assert_eq!(
        kind(storage.mkdir("/data/sub").await),
        is(VfsError::AlreadyExists(String::new()))
    );
    assert_eq!(
        kind(storage.mkdir("/data/no/sub").await),
        is(VfsError::NotFound(String::new()))
    );
    assert_eq!(
        kind(storage.rmdir("/data/sub").await),
        is(VfsError::DirectoryNotEmpty(String::new()))
    );
    assert_eq!(
        kind(storage.rmdir("/data").await),
        is(VfsError::PermissionDenied(String::new()))
    );
    assert_eq!(
        kind(storage.delete("/data/sub").await),
        is(VfsError::NotFile(String::new()))
    );
    assert_eq!(
        kind(storage.delete("/data/nope").await),
        is(VfsError::NotFound(String::new()))
    );
    assert_eq!(
        kind(storage.set_size("/data/nope", 1).await),
        is(VfsError::NotFound(String::new()))
    );
    assert_eq!(
        kind(storage.rename("/data/sub", "/data/sub/deep/in").await),
        is(VfsError::InvalidPath(String::new()))
    );
    // A path that isn't the volume's is nowhere, and what the storage says
    // of a path never repeats it.
    for outside in ["/other/a", "/database", "/"] {
        let error = storage.read(outside).await.unwrap_err();
        assert!(matches!(error, VfsError::NotFound(_)), "{outside}: {error}");
    }
    let error = storage
        .read("/data/a-name-the-sandbox-chose")
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("a-name"), "{error}");
    let long = format!("/data/{}", "x/".repeat(3000));
    assert!(matches!(
        storage.read(&long).await,
        Err(VfsError::NameTooLong(_))
    ));

    storage.delete("/data/sub/deep/b.txt").await.unwrap();
    storage.rmdir("/data/sub/deep").await.unwrap();
    storage.rmdir("/data/sub").await.unwrap();
    sound(storage.check(true).await.unwrap());
    let usage = storage.usage().await.unwrap();
    assert_eq!((usage.entries, usage.used_bytes), (4, 4));
    assert_eq!(usage.total_bytes, 4096 * 64 * 1024);
}

#[tokio::test]
async fn a_run_lands_a_version_the_next_run_opens() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = new_volume(&objects).await;
    let big = noise(1, 300_000);
    storage.mkdir("/data/src").await.unwrap();
    storage.write("/data/src/big", &big).await.unwrap();
    storage.write("/data/note", b"first run").await.unwrap();
    let first = finish(&storage).await.expect("a new volume has a version");
    // Unmounted, the storage answers nothing.
    assert!(storage.read("/data/note").await.is_err());
    assert!(storage.unmount().await.is_err());

    // A run that only reads lands nothing, and stores nothing.
    let stored = objects.len();
    let storage = open_volume(&objects, first).await;
    assert_eq!(storage.read("/data/note").await.unwrap(), b"first run");
    assert_eq!(storage.read("/data/src/big").await.unwrap(), big);
    assert_eq!(storage.list("/data/src").await.unwrap().len(), 1);
    // Nor do changes that find nothing to change.
    assert!(!storage.create_file("/data/note", false).await.unwrap());
    assert!(storage.mkdir("/data/src").await.is_err());
    assert_eq!(finish(&storage).await, None);
    assert_eq!(objects.len(), stored);

    // A run that changes something lands the next version, and the one
    // before is still there to open.
    let storage = open_volume(&objects, first).await;
    storage.append("/data/note", b", second run").await.unwrap();
    storage.delete("/data/src/big").await.unwrap();
    let second = finish(&storage).await.expect("the run changed the volume");
    assert_ne!(second, first);

    let storage = open_volume(&objects, second).await;
    assert_eq!(
        storage.read("/data/note").await.unwrap(),
        b"first run, second run"
    );
    assert!(!storage.exists("/data/src/big").await.unwrap());
    sound(storage.check(true).await.unwrap());
    let storage = open_volume(&objects, first).await;
    assert_eq!(storage.read("/data/src/big").await.unwrap(), big);
    sound(storage.check(true).await.unwrap());
}

#[tokio::test]
async fn what_was_not_synced_is_in_no_version() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = new_volume(&objects).await;
    storage.write("/data/kept", b"synced").await.unwrap();
    storage.sync().await.unwrap();
    storage.write("/data/lost", b"not synced").await.unwrap();

    // The run is given up on: what it synced is what can be landed.
    let volume = storage.abandon().await.unwrap();
    assert!(storage.read("/data/kept").await.is_err());
    let root = volume.finish().await.unwrap().root.unwrap();
    let storage = open_volume(&objects, root).await;
    assert_eq!(storage.read("/data/kept").await.unwrap(), b"synced");
    assert!(!storage.exists("/data/lost").await.unwrap());
    sound(storage.check(true).await.unwrap());

    // A storage that is dropped lands nothing at all.
    let stored = objects.len();
    storage.write("/data/more", b"x").await.unwrap();
    storage.sync().await.unwrap();
    drop(storage);
    tokio::task::yield_now().await;
    let storage = open_volume(&objects, root).await;
    assert!(!storage.exists("/data/more").await.unwrap());
    // Its chunks were stored, and no version names them.
    assert!(objects.len() > stored);
}

#[tokio::test]
async fn a_read_only_volume_refuses_changes() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = new_volume(&objects).await;
    storage.write("/data/f", b"data").await.unwrap();
    let root = finish(&storage).await.unwrap();

    let volume = Volume::open(
        objects.clone(),
        root,
        VolumeOptions {
            read_only: true,
            ..VolumeOptions::default()
        },
    )
    .await
    .unwrap();
    let options = GuestFsOptions {
        read_only: true,
        ..GuestFsOptions::default()
    };
    let storage = GuestFsStorage::mount(guest(), volume, "/data", options)
        .await
        .unwrap();
    assert_eq!(storage.read("/data/f").await.unwrap(), b"data");
    for refused in [
        storage.write("/data/f", b"x").await,
        storage.write("/data/g", b"x").await,
        storage.delete("/data/f").await,
        storage.mkdir("/data/d").await,
        storage.set_size("/data/f", 0).await,
    ] {
        assert!(
            matches!(refused, Err(VfsError::PermissionDenied(_))),
            "{refused:?}"
        );
    }
    storage.sync().await.unwrap();
    assert_eq!(finish(&storage).await, None);

    // An empty volume is not formatted by a mount that may not write.
    let empty = MemoryDevice::new(GEOMETRY);
    let options = GuestFsOptions {
        read_only: true,
        format: true,
        ..GuestFsOptions::default()
    };
    let refused = GuestFsStorage::mount(guest(), empty, "/data", options).await;
    assert!(matches!(refused, Err(VfsError::Storage(_))));
    let empty = MemoryDevice::new(GEOMETRY);
    let refused = GuestFsStorage::mount(guest(), empty, "/data", GuestFsOptions::default()).await;
    assert!(matches!(refused, Err(VfsError::Storage(_))));
}

/// A device whose storage can be made to fail, to never answer, or to wait
/// before it stores anything.
struct Unreliable {
    inner: MemoryDevice,
    fail_puts: Arc<AtomicBool>,
    hang: Arc<AtomicBool>,
    /// Closed, every `put` waits for it to open.
    gate: Option<Arc<tokio::sync::Semaphore>>,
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
        self.inner.get(index).await
    }

    async fn put(&mut self, index: u32, data: Bytes) -> Result<(), DeviceError> {
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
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

#[tokio::test]
async fn storage_that_fails_stops_the_filesystem_and_nothing_else() {
    let fail_puts = Arc::new(AtomicBool::new(false));
    let device = Unreliable {
        inner: MemoryDevice::new(GEOMETRY),
        fail_puts: fail_puts.clone(),
        hang: Arc::default(),
        gate: None,
    };
    let storage = GuestFsStorage::mount(guest(), device, "/data", formatting())
        .await
        .unwrap();
    storage.write("/data/kept", b"synced").await.unwrap();
    storage.sync().await.unwrap();

    // The volume stops storing. The run's changes can't be landed, and the
    // filesystem says so for everything after.
    fail_puts.store(true, Ordering::Relaxed);
    storage.write("/data/lost", b"x").await.unwrap();
    assert!(matches!(storage.sync().await, Err(VfsError::Io(_))));
    fail_puts.store(false, Ordering::Relaxed);
    assert!(matches!(storage.sync().await, Err(VfsError::Io(_))));
    assert!(matches!(
        storage.read("/data/kept").await,
        Err(VfsError::Io(_))
    ));

    // What was flushed before is what the device has.
    let unmounted = storage.unmount().await.unwrap();
    assert!(unmounted.synced.is_err());
    let device = unmounted.backing.inner;
    let storage = GuestFsStorage::mount(guest(), device, "/data", GuestFsOptions::default())
        .await
        .unwrap();
    assert_eq!(storage.read("/data/kept").await.unwrap(), b"synced");
    assert!(!storage.exists("/data/lost").await.unwrap());
    sound(storage.check(true).await.unwrap());
}

#[tokio::test]
async fn a_call_that_does_not_return_is_given_up_on() {
    let hang = Arc::new(AtomicBool::new(false));
    let mut inner = MemoryDevice::new(GEOMETRY);
    // A volume with a file on it, mounted by a guest that has none of it in
    // memory.
    {
        let storage = GuestFsStorage::mount(guest(), inner, "/data", formatting())
            .await
            .unwrap();
        storage.write("/data/f", &noise(2, 200_000)).await.unwrap();
        inner = storage.unmount().await.unwrap().backing;
    }
    let device = Unreliable {
        inner,
        fail_puts: Arc::default(),
        hang: hang.clone(),
        gate: None,
    };
    let options = GuestFsOptions {
        call_timeout: Duration::from_millis(200),
        ..GuestFsOptions::default()
    };
    let storage = GuestFsStorage::mount(guest(), device, "/data", options)
        .await
        .unwrap();
    hang.store(true, Ordering::Relaxed);
    let started = std::time::Instant::now();
    assert!(matches!(
        storage.read("/data/f").await,
        Err(VfsError::Io(_))
    ));
    assert!(started.elapsed() < Duration::from_secs(5));
    // The guest was cut off part-way: it is not asked anything again.
    hang.store(false, Ordering::Relaxed);
    assert!(matches!(
        storage.stat("/data/f").await,
        Err(VfsError::Io(_))
    ));
    assert!(storage.unmount().await.unwrap().synced.is_err());
}

/// A volume is whatever an earlier run left in it. One that holds anything
/// but a filesystem costs that volume's guest, which fails or is stopped,
/// and nothing of the host.
#[tokio::test]
async fn a_volume_that_was_tampered_with_fails_in_the_guest() {
    let device = MemoryDevice::new(GEOMETRY);
    let storage = GuestFsStorage::mount(guest(), device, "/data", formatting())
        .await
        .unwrap();
    storage.mkdir("/data/dir").await.unwrap();
    for file in 0..200u64 {
        let data = noise(file, 3000);
        storage
            .write(&format!("/data/dir/file-{file}"), &data)
            .await
            .unwrap();
    }
    let mut good = storage.unmount().await.unwrap().backing;
    let live: Vec<u32> = {
        let mut live = Vec::new();
        for index in 0..GEOMETRY.chunk_count {
            if good.get(index).await.unwrap().is_some() {
                live.push(index);
            }
        }
        live
    };
    assert!(live.len() > 10);

    // Every chunk in turn: cut short, filled with noise, or swapped for
    // another's.
    let mut refused = 0;
    for (round, index) in live.iter().enumerate() {
        let mut device = MemoryDevice::new(GEOMETRY);
        for other in &live {
            let chunk = good.get(*other).await.unwrap().unwrap();
            device.put(*other, chunk).await.unwrap();
        }
        let chunk = good.get(*index).await.unwrap().unwrap();
        let damaged: Bytes = match round % 3 {
            0 => chunk.slice(..chunk.len() / 2),
            1 => noise(round as u64, chunk.len()).into(),
            _ => good
                .get(live[(round + 1) % live.len()])
                .await
                .unwrap()
                .unwrap(),
        };
        device.put(*index, damaged).await.unwrap();

        let options = GuestFsOptions {
            call_timeout: Duration::from_secs(20),
            ..GuestFsOptions::default()
        };
        // Whatever it does, it comes back: with an answer, or an error.
        let Ok(storage) = GuestFsStorage::mount(guest(), device, "/data", options).await else {
            refused += 1;
            continue;
        };
        let mut failed = storage.list("/data/dir").await.is_err();
        for file in (0..200u64).step_by(7) {
            match storage.read(&format!("/data/dir/file-{file}")).await {
                Ok(data) => failed |= data != noise(file, 3000),
                Err(_) => failed = true,
            }
        }
        failed |= storage.write("/data/dir/new", b"x").await.is_err();
        failed |= storage
            .check(true)
            .await
            .map_or(true, |problems| !problems.is_empty());
        failed |= storage.unmount().await.map_or(true, |u| u.synced.is_err());
        refused += usize::from(failed);
    }
    // Most damage is noticed; none of it is the host's problem.
    assert!(
        refused * 2 > live.len(),
        "{refused} of {} noticed",
        live.len()
    );
}

/// An operation that has begun is finished, whoever stops waiting for it:
/// the guest is never left half-way through a call, and a sandbox that is
/// stopped in the middle of one still has a filesystem to sync.
#[tokio::test]
async fn an_operation_is_finished_even_if_nobody_waits_for_it() {
    let gate = Arc::new(tokio::sync::Semaphore::new(1000));
    let device = Unreliable {
        inner: MemoryDevice::new(GEOMETRY),
        fail_puts: Arc::default(),
        hang: Arc::default(),
        gate: Some(gate.clone()),
    };
    let storage = GuestFsStorage::mount(guest(), device, "/data", formatting())
        .await
        .unwrap();
    storage.write("/data/f", b"written").await.unwrap();

    // The volume stops answering, and a sync is begun and given up on.
    gate.forget_permits(1000);
    {
        let mut sync = std::pin::pin!(storage.sync());
        let begun = std::future::poll_fn(|cx| std::task::Poll::Ready(sync.as_mut().poll(cx)));
        assert!(begun.await.is_pending());
    }
    // An operation never polled does nothing at all.
    drop(storage.write("/data/never", b"x"));

    // The sync goes on by itself once the volume answers, and what comes
    // after it waits its turn.
    gate.add_permits(1000);
    assert_eq!(storage.read("/data/f").await.unwrap(), b"written");
    storage.write("/data/g", b"not synced").await.unwrap();
    let device = storage.abandon().await.unwrap();
    let storage = GuestFsStorage::mount(guest(), device.inner, "/data", GuestFsOptions::default())
        .await
        .unwrap();
    assert_eq!(storage.read("/data/f").await.unwrap(), b"written");
    assert!(!storage.exists("/data/never").await.unwrap());
    assert!(!storage.exists("/data/g").await.unwrap());
}

/// An operation that can't finish when it is first polled goes on by
/// itself. A caller that then leaves its future alone, as a stream does
/// between a write and the next time its program looks at it, holds up
/// nobody: not the operation, and not the ones waiting for the guest
/// behind it.
#[tokio::test]
async fn an_operation_left_unpolled_holds_up_nothing() {
    use std::task::{Context, Poll, Waker};

    let gate = Arc::new(tokio::sync::Semaphore::new(1000));
    let device = Unreliable {
        inner: MemoryDevice::new(GEOMETRY),
        fail_puts: Arc::default(),
        hang: Arc::default(),
        gate: Some(gate.clone()),
    };
    let storage = GuestFsStorage::mount(guest(), device, "/data", formatting())
        .await
        .unwrap();
    let storage = Arc::new(storage);
    storage.write("/data/other", b"x").await.unwrap();
    // From here every chunk the guest stores waits at the gate.
    let open = gate.available_permits() as u32;
    gate.acquire_many(open).await.unwrap().forget();

    // More than a chunk of file data, so the guest stores one part-way
    // through the write. Polled once, without a waker, and then left: what
    // a stream's `write` does.
    let data = noise(1, 200_000);
    let mut write = Box::pin({
        let (storage, data) = (storage.clone(), data.clone());
        async move { storage.write_at("/data/big", 0, &data).await }
    });
    let polled = write.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    assert!(matches!(polled, Poll::Pending));

    // It has the guest, so another caller's operation waits its turn.
    let stat = tokio::spawn({
        let storage = storage.clone();
        async move { storage.stat("/data/other").await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!stat.is_finished());

    // The storage answers again. Nobody polls the write, and still it
    // finishes and lets the next one in.
    gate.add_permits(1000);
    let stat = tokio::time::timeout(Duration::from_secs(10), stat)
        .await
        .expect("an unpolled operation held up the next one")
        .unwrap();
    assert_eq!(stat.unwrap().size, 1);
    // Asked again, it has its answer ready.
    tokio::time::timeout(Duration::from_secs(10), write)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(storage.read("/data/big").await.unwrap(), data);
}

/// A file is as long as the sandbox says it is, and holes cost it nothing.
/// What a read returns is held on the host, so a read is bounded whatever
/// the file claims.
#[tokio::test]
async fn a_read_returns_no_more_than_it_may() {
    let options = GuestFsOptions {
        max_read: 1 << 20,
        ..formatting()
    };
    let storage = GuestFsStorage::mount(guest(), MemoryDevice::new(GEOMETRY), "/data", options)
        .await
        .unwrap();
    let too_large = |result: Result<Vec<u8>, VfsError>| {
        assert!(
            matches!(&result, Err(VfsError::Storage(why)) if why.contains("too large")),
            "{:?}",
            result.map(|data| data.len())
        );
    };
    // A terabyte of nothing, with a few bytes at its start.
    storage.write("/data/huge", b"start").await.unwrap();
    storage.set_size("/data/huge", 1 << 40).await.unwrap();
    too_large(storage.read("/data/huge").await);
    too_large(storage.read_at("/data/huge", 0, u64::MAX).await);
    too_large(storage.read_at("/data/huge", 5, (1 << 20) + 1).await);
    // Parts of it read as they should, up to the limit, and at its end.
    let part = storage.read_at("/data/huge", 0, 1 << 20).await.unwrap();
    assert_eq!((&part[..5], part.len()), (&b"start"[..], 1 << 20));
    let end = storage
        .read_at("/data/huge", (1 << 40) - 10, u64::MAX)
        .await;
    assert_eq!(end.unwrap(), [0; 10]);

    // A file of exactly as much reads whole; a byte more does not.
    let data = noise(9, 1 << 20);
    storage.write("/data/fits", &data).await.unwrap();
    assert_eq!(storage.read("/data/fits").await.unwrap(), data);
    storage.append("/data/fits", b"x").await.unwrap();
    too_large(storage.read("/data/fits").await);
    // And a file that isn't there is still that.
    assert!(matches!(
        storage.read_at("/data/none", 0, u64::MAX).await,
        Err(VfsError::NotFound(_))
    ));
}

/// A full volume says so and loses nothing for it: a write over part of a
/// file leaves the file as it was, and so does a write of its whole
/// contents, which needs room for the new ones beside the old.
#[tokio::test]
async fn a_write_a_full_volume_has_no_room_for_changes_nothing() {
    // 32 chunks of 64 KiB: two megabytes, less the filesystem's own.
    let small = Geometry {
        chunk_max: 64 * 1024 + 1,
        chunk_count: 32,
    };
    let storage = GuestFsStorage::mount(guest(), MemoryDevice::new(small), "/data", formatting())
        .await
        .unwrap();
    let full = |result: Result<(), VfsError>| {
        assert!(
            matches!(result, Err(VfsError::QuotaExceeded(_))),
            "{result:?}"
        );
    };
    let old = noise(1, 200_000);
    storage.write("/data/f", &old).await.unwrap();
    storage.write("/data/small", b"small").await.unwrap();
    // Whole contents that fit beside the old ones replace them.
    let next = noise(2, 150_000);
    storage.write("/data/f", &next).await.unwrap();
    assert_eq!(storage.read("/data/f").await.unwrap(), next);

    // Fill what is left, a chunk at a time.
    let mut filled = 0u64;
    while storage
        .write_at("/data/fill", filled, &noise(3, 65536))
        .await
        .is_ok()
    {
        filled += 65536;
    }
    assert!(filled > 1 << 20, "{filled}");
    assert_eq!(storage.usage().await.unwrap().free_bytes, 0);

    // Nothing more fits: not over what a file holds, not in place of it,
    // and not in place of a file that isn't there, which is not made.
    full(storage.write_at("/data/f", 10, &noise(4, 100_000)).await);
    full(storage.write("/data/f", &noise(5, 150_000)).await);
    full(storage.write("/data/small", &noise(6, 100_000)).await);
    full(storage.write("/data/new", &noise(7, 100_000)).await);
    assert_eq!(storage.read("/data/f").await.unwrap(), next);
    assert_eq!(storage.read("/data/small").await.unwrap(), b"small");
    assert!(!storage.exists("/data/new").await.unwrap());
    sound(storage.check(true).await.unwrap());

    // Emptying a file needs no room, and gives some back.
    storage.write("/data/fill", &[]).await.unwrap();
    storage.write("/data/f", &old).await.unwrap();
    assert_eq!(storage.read("/data/f").await.unwrap(), old);
    let device = storage.unmount().await.unwrap();
    device.synced.unwrap();
}

#[tokio::test]
async fn a_guest_is_held_to_its_memory() {
    let device = MemoryDevice::new(GEOMETRY);
    let options = GuestFsOptions {
        // Less than the guest needs to hold a megabyte of file data.
        max_memory: 4 << 20,
        ..formatting()
    };
    let mounted = GuestFsStorage::mount(guest(), device, "/data", options).await;
    let failed = match mounted {
        Err(_) => true,
        Ok(storage) => storage.write("/data/f", &noise(3, 8 << 20)).await.is_err(),
    };
    assert!(failed, "the guest used more memory than it was allowed");

    // One with room says how much it took: more than what it was written,
    // and no more than it was allowed.
    let options = GuestFsOptions {
        max_memory: 64 << 20,
        ..formatting()
    };
    let storage = GuestFsStorage::mount(guest(), MemoryDevice::new(GEOMETRY), "/data", options)
        .await
        .unwrap();
    storage.write("/data/f", &noise(3, 8 << 20)).await.unwrap();
    let unmounted = storage.unmount().await.unwrap();
    unmounted.synced.unwrap();
    assert!(
        (8 << 20..=64 << 20).contains(&unmounted.memory_peak),
        "{}",
        unmounted.memory_peak
    );
}

#[tokio::test]
async fn one_storage_is_used_by_many_at_once() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = new_volume(&objects).await;
    let writers: Vec<_> = (0..8u64)
        .map(|writer| {
            let storage = storage.clone();
            tokio::spawn(async move {
                for line in 0..50 {
                    storage
                        .append("/data/log", format!("w{writer}-{line:02}\n").as_bytes())
                        .await
                        .unwrap();
                    storage
                        .write(
                            &format!("/data/w{writer}"),
                            &noise(writer * 100 + line, 5000),
                        )
                        .await
                        .unwrap();
                }
            })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap();
    }
    // Every line once, whole: appends don't land on top of each other.
    let log = String::from_utf8(storage.read("/data/log").await.unwrap()).unwrap();
    let mut lines: Vec<&str> = log.lines().collect();
    lines.sort_unstable();
    let mut expected: Vec<String> = (0..8)
        .flat_map(|w| (0..50).map(move |l| format!("w{w}-{l:02}")))
        .collect();
    expected.sort_unstable();
    assert_eq!(lines, expected);
    for writer in 0..8u64 {
        let last = storage.read(&format!("/data/w{writer}")).await.unwrap();
        assert_eq!(last, noise(writer * 100 + 49, 5000));
    }
    sound(storage.check(true).await.unwrap());
}

// ---------------------------------------------------------------------------
// A WASI program on the volume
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

/// Run the probe (see tests/fixtures/p3-fs-probe) with the volume as its
/// `/data`, returning its exit code and what it printed.
async fn run(storage: &Arc<GuestFsStorage<Volume>>, args: &[&str]) -> (i32, String) {
    let engine = probe_engine();
    let mut linker = Linker::<State>::new(engine);
    wasmtime_wasi::p3::add_to_linker(&mut linker).unwrap();
    linker.allow_shadowing(true);
    add_hybrid_vfs_to_linker_p3(&mut linker).unwrap();

    // The program's only filesystem is the volume: the context's own storage
    // is mounted nowhere.
    let unused = ArcStorage::new(Arc::new(eryx_vfs::InMemoryStorage::new()));
    let mut vfs = HybridVfsCtx::new(unused);
    vfs.add_storage_preopen(
        "/data",
        ArcStorage::new(storage.clone()),
        DirPerms::all(),
        FilePerms::all(),
    );
    let stdout = MemoryOutputPipe::new(1 << 20);
    let wasi = WasiCtx::builder()
        .args(&[&["probe"], args].concat())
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
        wasmtime_wasi::p3::bindings::Command::instantiate_async(&mut store, probe(), &linker)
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
            .unwrap_or_else(|| panic!("the probe trapped: {err:?}")),
    };
    let out = String::from_utf8(stdout.contents().to_vec()).unwrap();
    (code, out.trim_end().to_string())
}

#[tokio::test]
async fn a_program_reads_and_writes_files_on_a_volume() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = new_volume(&objects).await;

    assert_eq!(
        run(&storage, &["write", "/data/a.txt", "hello"]).await,
        (0, "ok".into())
    );
    assert_eq!(storage.read("/data/a.txt").await.unwrap(), b"hello");
    storage
        .write("/data/b.txt", b"from the host")
        .await
        .unwrap();
    assert_eq!(
        run(&storage, &["read", "/data/b.txt"]).await,
        (0, "from the host".into())
    );
    assert_eq!(
        run(&storage, &["append", "/data/a.txt", " world"]).await,
        (0, "ok".into())
    );
    assert_eq!(storage.read("/data/a.txt").await.unwrap(), b"hello world");
    assert_eq!(
        run(&storage, &["mkdir", "/data/sub"]).await,
        (0, "ok".into())
    );
    assert_eq!(
        run(&storage, &["rename", "/data/b.txt", "/data/sub/c.txt"]).await,
        (0, "ok".into())
    );
    assert_eq!(
        run(&storage, &["ls", "/data"]).await,
        (0, "a.txt\nsub".into())
    );
    assert_eq!(
        run(&storage, &["excl", "/data/lock"]).await,
        (0, "ok".into())
    );
    assert_eq!(
        run(&storage, &["excl", "/data/lock"]).await,
        (1, "error: AlreadyExists".into())
    );
    assert_eq!(
        run(&storage, &["read", "/data/nope"]).await,
        (1, "error: NotFound".into())
    );
    assert_eq!(
        run(&storage, &["rm", "/data/sub/c.txt"]).await,
        (0, "ok".into())
    );
    assert_eq!(run(&storage, &["ls", "/data/sub"]).await, (0, "".into()));

    // A megabyte and a half, written 64 KiB at a time through a stream.
    assert_eq!(
        run(&storage, &["fill", "/data/big", "1572864"]).await,
        (0, "ok".into())
    );
    let big = storage.read("/data/big").await.unwrap();
    assert_eq!(big.len(), 1_572_864);
    assert!(big.iter().all(|b| *b == b'x'));

    // A file read after its name is gone, which is gone for good once it
    // is closed.
    storage.write("/data/t", b"spooled").await.unwrap();
    assert_eq!(
        run(&storage, &["unlinkread", "/data/t"]).await,
        (0, "spooled".into())
    );
    assert!(!storage.exists("/data/t").await.unwrap());

    // And it is all there for the next run.
    sound(storage.check(true).await.unwrap());
    let root = finish(&storage).await.unwrap();
    let storage = open_volume(&objects, root).await;
    assert_eq!(
        run(&storage, &["read", "/data/a.txt"]).await,
        (0, "hello world".into())
    );
    assert_eq!(
        run(&storage, &["ls", "/data"]).await,
        (0, "a.txt\nbig\nlock\nsub".into())
    );
}

#[tokio::test]
async fn a_program_cannot_leave_the_volume() {
    let objects = Arc::new(MemoryObjects::new());
    let storage = new_volume(&objects).await;
    storage.mkdir("/data/sub").await.unwrap();
    storage.write("/data/inside", b"in").await.unwrap();
    for path in [
        "/outside",
        "/etc/passwd",
        "/data/../outside",
        "/data/sub/../../outside",
    ] {
        let (code, out) = run(&storage, &["read", path]).await;
        assert_eq!(code, 1, "{path}: {out}");
    }
    let (code, out) = run(&storage, &["write", "/data/sub/../../escaped", "x"]).await;
    assert_eq!(code, 1, "{out}");
    assert_eq!(
        storage
            .list("/data")
            .await
            .unwrap()
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        ["inside", "sub"]
    );
}

/// Programs appending to one file at once, a line a write, through streams:
/// every line lands once. A storage that finishes what it starts is never
/// asked to start a write twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn programs_appending_together_keep_every_line_once() {
    const PROGRAMS: usize = 4;
    const LINES: usize = 40;
    let objects = Arc::new(MemoryObjects::new());
    let storage = new_volume(&objects).await;
    let runs: Vec<_> = (0..PROGRAMS)
        .map(|program| {
            let storage = storage.clone();
            tokio::spawn(async move {
                let (tag, n) = (format!("p{program}"), LINES.to_string());
                run(&storage, &["appendn", "/data/log", &tag, &n]).await
            })
        })
        .collect();
    for run in runs {
        assert_eq!(run.await.unwrap(), (0, "ok".into()));
    }
    let log = String::from_utf8(storage.read("/data/log").await.unwrap()).unwrap();
    let mut lines: Vec<&str> = log.lines().collect();
    lines.sort_unstable();
    let mut expected: Vec<String> = (0..PROGRAMS)
        .flat_map(|p| (0..LINES).map(move |l| format!("p{p}-{l:03}")))
        .collect();
    expected.sort_unstable();
    assert_eq!(lines, expected);
    sound(storage.check(true).await.unwrap());
}
