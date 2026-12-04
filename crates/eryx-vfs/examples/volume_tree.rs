//! Load a directory of the host into a volume through the filesystem guest,
//! then time what a run that has none of it does, with a store that takes
//! as long to answer as an object store does.
//!
//! ```text
//! cargo build --release --target wasm32-unknown-unknown --manifest-path crates/eryx-guest-fs/Cargo.toml
//! cargo run --release -p eryx-vfs --features volume --example volume_tree -- \
//!     crates/eryx-guest-fs/target/wasm32-unknown-unknown/release/eryx_guest_fs.wasm <directory> [file-to-read]
//! ```
//!
//! The guest may be the module cargo builds or the component made of it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use eryx_vfs::{GuestFs, GuestFsOptions, GuestFsStorage, VfsStorage};
use eryx_volume::{
    Access, Cache, Geometry, Hash, MemoryObjects, ObjectError, ObjectRef, ObjectStore, Outcome,
    Volume, VolumeOptions,
};

const GEOMETRY: Geometry = Geometry {
    chunk_max: (1 << 20) + 1,
    chunk_count: 16384,
};
/// What a request to an object store costs before any byte moves.
const GET: Duration = Duration::from_millis(20);
const PUT: Duration = Duration::from_millis(30);

/// A store that answers as slowly as one across a network.
struct Slow(Arc<MemoryObjects>);

#[async_trait::async_trait]
impl ObjectStore for Slow {
    async fn get(&self, hash: &Hash) -> Result<Bytes, ObjectError> {
        tokio::time::sleep(GET).await;
        self.0.get(hash).await
    }

    async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError> {
        tokio::time::sleep(PUT).await;
        self.0.put(hash, data).await
    }

    async fn prepare(&self, access: Access, objects: &[ObjectRef]) -> Result<(), ObjectError> {
        self.0.prepare(access, objects).await
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let kind = entry.file_type().unwrap();
        // The storage interface has no links yet: they are left out.
        if kind.is_symlink() {
            continue;
        }
        out.push(entry.path());
        if kind.is_dir() {
            walk(&entry.path(), out);
        }
    }
}

struct Run {
    storage: Arc<GuestFsStorage<Volume>>,
    started: Instant,
}

async fn open(
    fs: &GuestFs,
    objects: &Arc<MemoryObjects>,
    root: Option<Hash>,
    options: VolumeOptions,
) -> Run {
    let started = Instant::now();
    let store: Arc<dyn ObjectStore> = Arc::new(Slow(objects.clone()));
    let volume = match root {
        Some(root) => Volume::open(store, root, options).await.unwrap(),
        None => Volume::create(store, GEOMETRY, options),
    };
    let mount = GuestFsOptions {
        format: root.is_none(),
        ..GuestFsOptions::default()
    };
    let storage = GuestFsStorage::mount(fs, volume, "/w", mount)
        .await
        .unwrap();
    Run {
        storage: Arc::new(storage),
        started,
    }
}

/// Unmount, land the version and say what the run cost.
async fn finish(what: &str, run: Run) -> Outcome {
    let unmounted = run.storage.unmount().await.unwrap();
    unmounted.synced.unwrap();
    let outcome = unmounted.backing.finish().await.unwrap();
    let s = &outcome.stats;
    println!(
        "{what}: {:.2} s; {} GETs ({:.1} MiB), {} PUTs ({:.1} MiB), {} from the cache; {}",
        run.started.elapsed().as_secs_f64(),
        s.object_gets,
        s.object_get_bytes as f64 / 1048576.0,
        s.object_puts,
        s.object_put_bytes as f64 / 1048576.0,
        s.cache_hits,
        match outcome.root {
            Some(_) => format!("a new version, {} chunks changed", s.chunks_dirty),
            None => "no new version".to_string(),
        }
    );
    outcome
}

async fn stat_everything(storage: &GuestFsStorage<Volume>) -> usize {
    let mut seen = 0;
    let mut todo = vec!["/w".to_string()];
    while let Some(dir) = todo.pop() {
        for entry in storage.list(&dir).await.unwrap() {
            seen += 1;
            if entry.metadata.is_dir {
                todo.push(format!("{dir}/{}", entry.name));
            }
        }
    }
    seen
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let guest = std::fs::read(args.next().expect("the filesystem guest")).unwrap();
    let source = PathBuf::from(args.next().expect("a directory to load"));
    let probe = args.next();
    // A module is made a component, as `wasm-tools component new` does.
    let guest = if guest[4..8] == [1, 0, 0, 0] {
        wit_component::ComponentEncoder::default()
            .module(&guest)
            .unwrap()
            .validate(true)
            .encode()
            .unwrap()
    } else {
        guest
    };
    let started = Instant::now();
    let fs = GuestFs::new(&guest).unwrap();
    println!(
        "filesystem guest: {} KiB, compiled in {:.2} s",
        guest.len() / 1024,
        started.elapsed().as_secs_f64()
    );
    let inside = |path: &Path| {
        let rest = path.strip_prefix(&source).unwrap();
        format!(
            "/w/{}",
            String::from_utf8_lossy(rest.as_os_str().as_bytes())
        )
    };
    let mut paths = Vec::new();
    walk(&source, &mut paths);
    let objects = Arc::new(MemoryObjects::new());

    // ---- load -----------------------------------------------------------
    let run = open(&fs, &objects, None, VolumeOptions::default()).await;
    let (mut files, mut dirs, mut bytes) = (0u64, 0u64, 0u64);
    for path in &paths {
        if path.is_dir() {
            dirs += 1;
            run.storage.mkdir(&inside(path)).await.unwrap();
        } else {
            files += 1;
            let data = std::fs::read(path).unwrap();
            bytes += data.len() as u64;
            run.storage.write(&inside(path), &data).await.unwrap();
        }
    }
    println!(
        "tree: {files} files, {dirs} directories, {:.0} MiB",
        bytes as f64 / 1048576.0
    );
    let usage = run.storage.usage().await.unwrap();
    let loaded = finish("load", run).await;
    let root = loaded.root.unwrap();
    println!(
        "volume: {:.0} MiB of names and metadata, {:.0} MiB of file data; {} objects in the store",
        usage.meta_bytes as f64 / 1048576.0,
        usage.used_bytes as f64 / 1048576.0,
        objects.len()
    );

    let cache = || {
        let dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(Cache::new(dir.path(), 8 << 30).unwrap());
        (dir, cache)
    };
    let cold = |hot: Vec<u32>| VolumeOptions {
        hot,
        ..VolumeOptions::default()
    };

    // ---- a worker that has none of it -----------------------------------
    let run = open(&fs, &objects, Some(root), cold(Vec::new())).await;
    assert_eq!(stat_everything(&run.storage).await, paths.len());
    let stats = finish("stat every entry, cold", run).await;

    let run = open(&fs, &objects, Some(root), cold(stats.hot)).await;
    assert_eq!(stat_everything(&run.storage).await, paths.len());
    finish("stat every entry, cold, with the last run's hot list", run).await;

    let probe = probe.unwrap_or_else(|| {
        let deep = paths
            .iter()
            .filter(|p| p.is_file())
            .max_by_key(|p| p.components().count());
        inside(deep.expect("a file"))
            .trim_start_matches("/w/")
            .to_string()
    });
    let probe = format!("/w/{probe}");
    let run = open(&fs, &objects, Some(root), cold(Vec::new())).await;
    let data = run.storage.read(&probe).await.unwrap();
    println!("  ({probe}, {} bytes)", data.len());
    let one = finish("read one file, cold", run).await;
    let run = open(&fs, &objects, Some(root), cold(one.hot)).await;
    run.storage.read(&probe).await.unwrap();
    finish("read one file, cold, with the last run's hot list", run).await;

    // ---- every file -------------------------------------------------------
    let (_dir, kept) = cache();
    let with_cache = || VolumeOptions {
        cache: Some(kept.clone()),
        ..VolumeOptions::default()
    };
    let run = open(&fs, &objects, Some(root), with_cache()).await;
    let mut read = 0u64;
    for path in paths.iter().filter(|p| p.is_file()) {
        let data = run.storage.read(&inside(path)).await.unwrap();
        assert!(
            data == std::fs::read(path).unwrap(),
            "{} differs",
            path.display()
        );
        read += data.len() as u64;
    }
    assert_eq!(read, bytes);
    finish("read every file and compare it with the source, cold", run).await;

    let run = open(&fs, &objects, Some(root), with_cache()).await;
    for path in paths.iter().filter(|p| p.is_file()) {
        run.storage.read(&inside(path)).await.unwrap();
    }
    finish("read every file again, chunks cached on the worker", run).await;
    let run = open(&fs, &objects, Some(root), with_cache()).await;
    assert_eq!(stat_everything(&run.storage).await, paths.len());
    finish("stat every entry, chunks cached on the worker", run).await;

    // ---- changes -----------------------------------------------------------
    let run = open(&fs, &objects, Some(root), with_cache()).await;
    run.storage.append(&probe, b"\n# edited\n").await.unwrap();
    let edited = finish("edit one file and commit", run).await;
    let root = edited.root.unwrap();

    let run = open(&fs, &objects, Some(root), cold(Vec::new())).await;
    run.storage
        .write("/w/NOTES.md", b"remember the milk\n")
        .await
        .unwrap();
    let noted = finish("add a small file and commit, cold", run).await;
    let root = noted.root.unwrap();

    // ---- what one call costs ---------------------------------------------
    let run = open(&fs, &objects, Some(root), with_cache()).await;
    run.storage.read(&probe).await.unwrap();
    let started = Instant::now();
    for _ in 0..20_000 {
        run.storage.stat(&probe).await.unwrap();
    }
    let stat = started.elapsed().as_secs_f64() / 20_000.0 * 1e6;
    let started = Instant::now();
    for _ in 0..20_000 {
        run.storage.read_at(&probe, 0, 4096).await.unwrap();
    }
    let read = started.elapsed().as_secs_f64() / 20_000.0 * 1e6;
    println!("one call, everything at hand: stat {stat:.1} us, read {read:.1} us");
    finish("20,000 stats and reads of one file", run).await;

    let run = open(&fs, &objects, Some(root), with_cache()).await;
    let problems = run.storage.check(true).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    finish("check the filesystem, every chunk read", run).await;
    println!("{} objects in the store", objects.len());
}
