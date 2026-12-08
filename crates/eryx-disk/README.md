# eryx-disk

Disks for the [eryx](https://github.com/eryx-org/eryx) sandbox: storage that
outlives a run, and that the host stores without reading.

A disk is a numbered array of chunks. Each chunk is an object in an object
store, under the SHA-256 of its bytes, and a version of a disk is the list
of its chunks' hashes. A filesystem that runs inside the sandbox keeps its
files in one (`eryx-vfs`'s `GuestFsMount`), through the `Device` trait:
`get`, `put`, `discard` and `flush` on chunk indexes.

This crate is the host's side, and holds to one rule: bytes a sandbox can
influence are payload. They are copied, measured, hashed and stored, and
never decoded, used as a name or branched on. There are no paths, file
names or file metadata here.

- `Disk` is a device over an `ObjectStore`. It stages writes, uploads them
  in the background, reads ahead, and checks what it reads against its
  hash.
- An `ObjectStore` is `MemoryObjects`, `DirObjects` (a directory), or a
  store a plugin reaches (`StorePlugin`, feature `plugin`, on by default):
  a WebAssembly component that exports `eryx:object-store/objects`
  ([`wit/object-store.wit`](wit/object-store.wit)) and moves objects to and
  from its store over `wasi:http`, such as those in `crates/eryx-store-plugins` for S3, Cloud Storage and
  Azure Blob Storage. The
  host decides which objects, checks each one fetched against its hash, and
  decides which hosts a plugin may reach. A plugin runs in a Wasmtime of
  its own, apart from the sandbox and its filesystem: it sees hashes and
  bytes, never a path or a chunk's index.
- A `Layer` is a version in another store that a disk was made from: what
  it names is read from there, and never stored again.
- `Cache` is a bounded local copy of objects, scoped by a key.
- `Manifest` is the format of a version, for whoever deletes the objects no
  version needs.

```rust
use std::sync::Arc;

use bytes::Bytes;
use eryx_disk::{Device, DirObjects, Disk, DiskOptions, Geometry};

let objects = Arc::new(DirObjects::new("/var/lib/disks/tenant-1/home")?);

// A new disk: 64 GiB of 1 MiB chunks. Room it doesn't use costs nothing.
let geometry = Geometry { chunk_max: 1 << 20, chunk_count: 65536 };
let mut disk = Disk::create(objects.clone(), geometry, DiskOptions::default());
disk.put(7, Bytes::from_static(b"opaque to the host")).await?;
disk.flush().await?;
// The version this run made. Which root is current is yours to record.
let root = disk.finish().await?.root.expect("the run changed the disk");

// Later, anywhere that reaches the same objects.
let mut disk = Disk::open(objects, root, DiskOptions::default()).await?;
assert_eq!(disk.get(7).await?.as_deref(), Some(&b"opaque to the host"[..]));
```

[`docs/disks.md`](https://github.com/eryx-org/eryx/blob/main/docs/disks.md)
has the design, the manifest format and how a disk is mounted in a sandbox.
