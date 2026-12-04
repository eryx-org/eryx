# eryx-vfs

Virtual Filesystem for the Eryx Python sandbox.

This crate provides a custom `wasi:filesystem` implementation backed by pluggable storage backends, allowing sandboxed Python code to read and write files that persist across sandbox executions.

## Architecture

The VFS consists of several key components:

- **`VfsStorage`** - A trait for pluggable storage backends
- **`InMemoryStorage`** - An in-memory implementation for testing and ephemeral use
- **`HybridVfsCtx`** - Combines real filesystem access with virtual storage
- **`ScrubbingStorage`** - A wrapper that scrubs secret placeholders from writes
- **`OverlayStorage`** - A copy-on-write overlay of a read-only storage

## Usage

### Basic In-Memory VFS

```rust
use eryx_vfs::{InMemoryStorage, VfsCtx, add_vfs_to_linker};
use std::sync::Arc;

// Create storage
let storage = Arc::new(InMemoryStorage::new());

// Create VFS context
let vfs_ctx = VfsCtx::new(storage);

// Add to wasmtime linker (after adding wasmtime-wasi)
wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
add_vfs_to_linker(&mut linker)?;
```

### Hybrid Filesystem

The hybrid VFS allows combining real filesystem access with virtual storage:

```rust
use eryx_vfs::{HybridVfsCtx, HybridPreopen, RealDir};

let hybrid_ctx = HybridVfsCtx::new()
    .with_preopen(HybridPreopen::Real(RealDir {
        host_path: "/path/on/host".into(),
        guest_path: "/data".into(),
        dir_perms: DirPerms::all(),
        file_perms: FilePerms::all(),
    }));
```

### WASI 0.3 guests

`add_hybrid_vfs_to_linker_p3` shadows `wasi:filesystem@0.3.0` with the same
`HybridVfsCtx`, so `wasm32-wasip3` components see the same mounts,
permissions and storage quota as WASI 0.2 guests. Every operation delegates
to the p2 implementation's checks; only the types and streams differ.

```rust
wasmtime_wasi::p3::add_to_linker(&mut linker)?;
linker.allow_shadowing(true);
add_hybrid_vfs_to_linker_p3(&mut linker)?;
```

## Secret Scrubbing

The `ScrubbingStorage` wrapper can automatically scrub secret placeholders from file writes, preventing accidental leakage of sensitive data:

```rust
use eryx_vfs::{InMemoryStorage, ScrubbingStorage, VfsSecretConfig, VfsFileScrubPolicy};
use std::collections::HashMap;

let storage = InMemoryStorage::new();

let mut secrets = HashMap::new();
secrets.insert("API_KEY".to_string(), VfsSecretConfig {
    placeholder: "ERYX_SECRET_PLACEHOLDER_abc123".to_string(),
});

let scrubbing_storage = ScrubbingStorage::new(
    storage,
    secrets,
    VfsFileScrubPolicy::All,
);
```

### Scrubbing Policies

- `VfsFileScrubPolicy::All` - Scrub all files (default)
- `VfsFileScrubPolicy::None` - Disable scrubbing
- `VfsFileScrubPolicy::Except(patterns)` - Scrub all files except those matching a glob pattern (experimental)
- `VfsFileScrubPolicy::Only(patterns)` - Only scrub files matching a glob pattern (experimental)

Patterns match the normalized path: `*` matches within one path segment, `**`
across segments (`/cache/**` is everything under `/cache`), and `?` one
character. Under the path-based policies, renaming a file from an unscrubbed
path to a scrubbed one scrubs it again, and renaming directories is refused.

## Copy-on-Write Overlay

`OverlayStorage` serves a directory of a read-only lower storage, with writes
going to an `InMemoryStorage` upper layer (copying a lower file up whole when
it's partly written) and deletions recorded as whiteouts. The lower storage is
never written, so many overlays can share one: mount a fresh overlay per run
as an `eryx` storage volume (`VolumeMount::storage`) to give every sandbox the
same starting files and its own writes.

```rust
use eryx_vfs::{InMemoryStorage, OverlayStorage, VfsStorage};
use std::sync::Arc;

// Once, shared by every run: the prebuilt files under /cache
let cache = InMemoryStorage::new();
cache.mkdir_sync("/cache")?;
let lower: Arc<dyn VfsStorage> = Arc::new(cache);
// Per run, at most 64 MiB of writes
let upper = Arc::new(InMemoryStorage::with_max_bytes(64 << 20));
let overlay = OverlayStorage::new("/cache", Arc::clone(&lower), upper)?;
```

`OverlayStorage::changes` lists what the overlay did (removals, new
directories, written files), in an order that can be applied elsewhere.

## A Filesystem That Runs in the Sandbox

Every storage above keeps a sandbox's files on the host, by path.
`GuestFsStorage` (feature `guest-fs`) keeps none: the filesystem is a
WebAssembly guest of its own, which the storage runs under Wasmtime with a
memory limit and a time limit, and passes each operation's path as a string.
What a path means is decided inside the sandbox.

What the guest keeps its files in is its backing (`GuestFsBacking`), which
defines the guest's imports. A guest is offered the time and what its
backing defines, and nothing else. With the `disk` feature, any
`eryx_disk::Device` is a backing: numbered chunks of bytes, which the host
stores (in an object store, with `eryx_disk::Disk`) and never reads.

```rust
use eryx_disk::{DirObjects, Disk, DiskOptions, Geometry};
use eryx_vfs::{GuestFs, GuestFsOptions, GuestFsStorage};
use std::sync::Arc;

// Once: the filesystem guest (crates/eryx-guest-fs, `mise run build-fs-guest`)
let fs = GuestFs::new(&std::fs::read("disk-fs.wasm")?)?;
// Per run: a disk, and the guest's filesystem on it
let objects = Arc::new(DirObjects::new("/var/lib/disks/tenant-1")?);
let geometry = Geometry { chunk_max: (1 << 20) + 1, chunk_count: 65536 };
let disk = Disk::create(objects, geometry, DiskOptions::default());
let options = GuestFsOptions { format: true, ..Default::default() };
let storage = Arc::new(GuestFsStorage::mount(&fs, disk, "/workspace", options).await?);
// eryx::VolumeMount::storage("/workspace", storage.clone())

// After the run: what it left is the disk's next version
let unmounted = storage.unmount().await?;
unmounted.synced?;
let root = unmounted.backing.finish().await?.root;
```

See [`docs/disks.md`](https://github.com/eryx-org/eryx/blob/main/docs/disks.md).

## Testing

```bash
cargo test -p eryx-vfs
```

`tests/p3_filesystem.rs` builds a small `wasm32-wasip3` probe
(`tests/fixtures/p3-fs-probe`), which needs `rustup target add wasm32-wasip3`.
