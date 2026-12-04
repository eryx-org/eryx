//! Load a directory of the host into a volume, check that it reads back the
//! same, and report what the volume was asked: how many chunks hold it, and
//! how many a run that has none of them reads or writes for a few common
//! jobs.
//!
//! ```text
//! cargo run --release -p eryx-volfs --example tree -- <directory> [file-to-read] [subtree-to-delete]
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use eryx_volfs::{ChunkError, Chunks, Fs, Geometry, Kind, MemoryChunks, Options, ROOT};

const GEOMETRY: Geometry = Geometry {
    chunk_max: (1 << 20) + 1,
    chunk_count: 8192,
};

/// A volume as a worker that has none of it sees it: a chunk it asks for
/// costs a round trip to the store, unless an earlier one brought it along.
/// It reads ahead as the host does, by index alone: on a miss, this chunk and
/// the next ones the volume has, twice as many each time up to 32.
struct Remote {
    chunks: MemoryChunks,
    at_hand: std::collections::HashSet<u32>,
    window: u32,
    rounds: u32,
    fetched: u32,
}

impl Remote {
    fn new(chunks: MemoryChunks) -> Self {
        Self {
            chunks,
            at_hand: Default::default(),
            window: 1,
            rounds: 0,
            fetched: 0,
        }
    }
}

impl Chunks for Remote {
    fn geometry(&self) -> Geometry {
        self.chunks.geometry()
    }

    fn get(&mut self, index: u32) -> Result<Option<Vec<u8>>, ChunkError> {
        let chunk = self.chunks.get(index)?;
        if chunk.is_some() && self.at_hand.insert(index) {
            self.rounds += 1;
            self.fetched += 1;
            self.window = (self.window * 2).min(32);
            let mut next = index + 1;
            let mut more = self.window - 1;
            while more > 0 && next < self.geometry().chunk_count && next < index + 8 * self.window {
                if self.chunks.chunks()[next as usize].is_some() && self.at_hand.insert(next) {
                    self.fetched += 1;
                    more -= 1;
                }
                next += 1;
            }
        }
        Ok(chunk)
    }

    fn put(&mut self, index: u32, data: &[u8]) -> Result<(), ChunkError> {
        self.at_hand.insert(index);
        self.chunks.put(index, data)
    }

    fn discard(&mut self, first: u32, count: u32) -> Result<(), ChunkError> {
        self.chunks.discard(first, count)
    }

    fn flush(&mut self) -> Result<(), ChunkError> {
        self.chunks.flush()
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

fn mount(device: MemoryChunks) -> Fs<Remote> {
    Fs::mount(Remote::new(device), Options::default(), now).unwrap()
}

/// Unmount, say what the step asked of the volume, and mount again on a
/// worker that has nothing of it.
fn report(what: &str, started: Instant, fs: Fs<Remote>) -> Fs<Remote> {
    let elapsed = started.elapsed().as_secs_f64();
    let remote = fs.unmount().unwrap();
    let mut device = remote.chunks;
    let (_, written) = device.touched();
    let stats = device.stats();
    println!(
        "{what}: {elapsed:.2} s; {} chunks fetched in {} round trips; {written} written ({} KiB), {} discarded",
        remote.fetched,
        remote.rounds,
        stats.put_bytes / 1024,
        stats.discards
    );
    device.reset_stats();
    mount(device)
}

/// Every file, directory and link under `dir`, in the order a checkout
/// makes them.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        out.push(entry.path());
        if entry.file_type().unwrap().is_dir() {
            walk(&entry.path(), out);
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let source = PathBuf::from(args.next().expect("a directory to load"));
    let probe = args.next();
    let subtree = args.next();
    let inside = |path: &Path| {
        path.strip_prefix(&source)
            .unwrap()
            .as_os_str()
            .as_bytes()
            .to_vec()
    };

    let mut paths = Vec::new();
    walk(&source, &mut paths);

    // ---- load -----------------------------------------------------------
    let format = Options {
        format: true,
        ..Options::default()
    };
    let mut fs = Fs::mount(Remote::new(MemoryChunks::new(GEOMETRY)), format, now).unwrap();
    let started = Instant::now();
    let (mut files, mut dirs, mut links, mut bytes) = (0u64, 0u64, 0u64, 0u64);
    for path in &paths {
        let meta = path.symlink_metadata().unwrap();
        let name = inside(path);
        if meta.is_dir() {
            dirs += 1;
            fs.mkdir(ROOT, &name, meta.permissions().mode()).unwrap();
        } else if meta.is_symlink() {
            links += 1;
            let target = std::fs::read_link(path).unwrap();
            fs.symlink(target.as_os_str().as_bytes(), ROOT, &name)
                .unwrap();
        } else {
            files += 1;
            let data = std::fs::read(path).unwrap();
            bytes += data.len() as u64;
            fs.create(ROOT, &name, meta.permissions().mode(), true, false)
                .unwrap();
            // As a program would write it: 64 KiB at a time.
            let mut offset = 0;
            for piece in data.chunks(64 << 10) {
                assert_eq!(
                    fs.write(ROOT, &name, offset, piece, false).unwrap(),
                    piece.len()
                );
                offset += piece.len() as u64;
            }
        }
    }
    println!(
        "tree: {files} files, {dirs} directories, {links} links, {:.0} MiB",
        bytes as f64 / 1048576.0
    );
    let usage_before = fs.usage().unwrap();
    let mut fs = report("load", started, fs);
    {
        let usage = fs.usage().unwrap();
        assert_eq!(usage, usage_before);
        println!(
            "volume: {} chunks for names and inodes, {} for file data",
            usage.meta_chunks, usage.pack_chunks
        );
    }
    let device = fs.unmount().unwrap().chunks;
    println!(
        "stored: {} chunks, {:.0} MiB",
        device.live_chunks(),
        device.stored_bytes() as f64 / 1048576.0
    );
    let mut fs = mount(device);
    let problems = fs.check(true).unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let mut fs = mount(fs.unmount().unwrap().chunks);

    // ---- the same tree comes back ---------------------------------------
    let started = Instant::now();
    for path in &paths {
        let meta = path.symlink_metadata().unwrap();
        let name = inside(path);
        let attr = fs.stat(ROOT, &name, false).unwrap();
        if meta.is_dir() {
            assert_eq!(attr.kind, Kind::Directory);
        } else if meta.is_symlink() {
            let target = std::fs::read_link(path).unwrap();
            assert_eq!(
                fs.read_link(ROOT, &name).unwrap(),
                target.as_os_str().as_bytes()
            );
        } else {
            let data = std::fs::read(path).unwrap();
            assert_eq!(attr.size, data.len() as u64);
            let mut back = Vec::with_capacity(data.len());
            while back.len() < data.len() {
                let piece = fs.read(ROOT, &name, back.len() as u64, 1 << 20).unwrap();
                assert!(!piece.is_empty());
                back.extend(piece);
            }
            assert!(back == data, "{} differs", path.display());
        }
        assert_eq!(attr.mode, meta.permissions().mode() & 0o7777);
    }
    let mut fs = report("read every file and compare", started, fs);

    // ---- stat everything: a listing of every directory ------------------
    let started = Instant::now();
    let mut seen = 0;
    let mut todo = vec![Vec::new()];
    while let Some(dir) = todo.pop() {
        let mut after: Option<Vec<u8>> = None;
        loop {
            let page = fs.list(ROOT, &dir, after.as_deref(), 1000).unwrap();
            let done = page.len() < 1000;
            for entry in &page {
                seen += 1;
                if entry.attr.kind == Kind::Directory {
                    let mut child = dir.clone();
                    if !child.is_empty() {
                        child.push(b'/');
                    }
                    child.extend_from_slice(&entry.name);
                    todo.push(child);
                }
            }
            after = page.last().map(|e| e.name.clone());
            if done {
                break;
            }
        }
    }
    assert_eq!(seen, paths.len());
    let mut fs = report("stat every entry", started, fs);

    // ---- one file ---------------------------------------------------------
    let probe = probe.map(|p| p.into_bytes()).unwrap_or_else(|| {
        let deep = paths
            .iter()
            .filter(|p| p.is_file())
            .max_by_key(|p| p.components().count());
        inside(deep.expect("a file"))
    });
    let started = Instant::now();
    let data = fs.read(ROOT, &probe, 0, 1 << 20).unwrap();
    println!(
        "  ({}, {} bytes)",
        String::from_utf8_lossy(&probe),
        data.len()
    );
    let mut fs = report("read one file", started, fs);

    // ---- edit it and commit ---------------------------------------------
    let started = Instant::now();
    fs.append(ROOT, &probe, b"\n# edited\n", false).unwrap();
    let mut fs = report("edit one file and sync", started, fs);
    let started = Instant::now();
    fs.append(ROOT, &probe, b"# again\n", false).unwrap();
    let mut fs = report("edit it again and sync", started, fs);

    // ---- a new small file -------------------------------------------------
    let started = Instant::now();
    fs.write(ROOT, b"NOTES.md", 0, b"remember the milk\n", true)
        .unwrap();
    let mut fs = report("add a small file and sync", started, fs);

    // ---- delete a subtree ---------------------------------------------------
    if let Some(subtree) = subtree {
        let before = fs.usage().unwrap();
        let started = Instant::now();
        let mut doomed: Vec<&PathBuf> = paths
            .iter()
            .filter(|p| p.strip_prefix(source.join(&subtree)).is_ok())
            .collect();
        doomed.reverse();
        for path in &doomed {
            let name = inside(path);
            if path.symlink_metadata().unwrap().is_dir() {
                fs.remove_dir(ROOT, &name).unwrap();
            } else {
                fs.remove_file(ROOT, &name).unwrap();
            }
        }
        let after = fs.usage().unwrap();
        println!(
            "  ({} entries; file data {} -> {} chunks, {:.0} MiB of it unused)",
            doomed.len(),
            before.pack_chunks,
            after.pack_chunks,
            after.dead_bytes as f64 / 1048576.0
        );
        let mut fs = report(&format!("delete {subtree} and sync"), started, fs);
        let problems = fs.check(true).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let device = fs.unmount().unwrap().chunks;
        println!(
            "stored: {} chunks, {:.0} MiB",
            device.live_chunks(),
            device.stored_bytes() as f64 / 1048576.0
        );
    }
}
