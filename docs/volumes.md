# Volumes: storage the host stores and does not read

Status: experimental. The gRPC server serves volumes
(`ExecuteRequest.volumes`; the [server guide](../book/src/guide/grpc-server.md#volumes)
is the place to start for a client). From Rust a volume is used through
`eryx-vfs` (feature `volume`) and mounted as a storage volume; `eryx`'s
builders and the Python and JavaScript bindings don't have them yet.

## What it is for

Eryx's other storages keep a sandbox's files on the host: `InMemoryStorage`
in a map keyed by path, a host volume in a host directory, the server's
mounts as paths sent to the client. The host resolves the sandbox's paths and
keeps what it wrote. That is a filesystem outside the sandbox, fed with
whatever the sandbox sends it.

A volume keeps none of it on the host. The rule it follows:

> Outside the sandbox, bytes a sandbox can influence are payload. The host
> may copy them, measure their length, hash them and store them. It does not
> decode them, use them as a name, or branch on what they hold.

Two things follow.

- **Storage is a numbered array of opaque chunks.** The host maps each index
  to the SHA-256 of what was last written there and keeps the bytes in an
  object store. A version of a volume is that map. It holds no path, file
  name or file metadata, because the host never has any.
- **The filesystem runs in the sandbox**, as a WebAssembly guest of its own.
  Paths, directories, inodes, the layout on the volume and the encoding of
  each chunk are its business.

The same change makes a store that can hold a repository: a hundred thousand
files are about a thousand objects, a cold worker reads only what it needs,
and an edit uploads a few chunks.

## The pieces

| Crate | Where it runs | What it is |
| --- | --- | --- |
| `eryx-volume` | host | A volume: chunks by index, kept in an object store under their hash. Versions, a local cache, read-ahead, S3 access. No Wasmtime, no paths. |
| `eryx-volfs` | sandbox | The filesystem kept on a volume. Plain Rust, no `unsafe`; tested natively. |
| `eryx-guest-fs` | sandbox | `eryx-volfs` as a component that imports a volume and a clock and exports the filesystem. |
| `eryx-vfs` (feature `volume`) | host | `VolumeStorage`: runs the guest under Wasmtime and serves it as a `VfsStorage`. |
| `eryx-server` (`volumes.rs`) | host | Volumes for a request: opened before its code runs, stored after, with their objects in S3 or on the server's disk, and their layers'. |

```text
 the sandbox's program          the filesystem guest            the host
       |  wasi:filesystem              |                           |
       +----> HybridVfsCtx ---path---> | paths, inodes, layout     |
              VolumeStorage            | ---- get/put(index) ----> | eryx-volume: chunks by index,
                                       |                           | stored under their hash
```

The interface between the two guests' worlds and the host is
[`crates/eryx-vfs/wit-volume/volume.wit`](../crates/eryx-vfs/wit-volume/volume.wit).

## Over gRPC

A request names its volumes, each with where to mount it, the `root` of the
version to open (none for a new volume) and where its objects are. The
server opens them, runs the code, stores what it changed, and the result
names each volume's new root, which the client keeps for the next run. The
[server guide](../book/src/guide/grpc-server.md#volumes) has the protocol.

### Giving the server a part of a bucket

A client with many tenants keeps their volumes side by side in one bucket,
and wants a run to reach its own volume's objects and no others. What it
can hand the server for that:

| | What the server holds | What it can reach | What it costs |
| --- | --- | --- | --- |
| **Scoped credentials** (`s3`) | Temporary credentials | Whatever their policy allows: the volume's prefix, if the client scoped them | A call to the store's token service for each tenant every so often, and a role to assume |
| **The server's disk** (`server`) | The objects | Its own directory | A disk that outlives the server |

**Credentials cost nothing during the run**, and the store enforces the
prefix: a policy that allows `s3:GetObject` and `s3:PutObject` on the
volume's prefix and nothing else keeps the server to that prefix, whatever
it asks for. The server holds them for as long as they live, and the store
can't check that an object is what its name says: a server that was taken
over could overwrite that tenant's objects. What it reads back is still
checked against the hash, so the result is a volume that fails to read, not
one that reads wrong.

Either way the client keeps the pointer: which root is a volume's current
one, and whether to move it.

### Layers

A volume can be made from a version kept in a store of its own, a *layer*
(`Volume.layers`, and `VolumeOptions::layers` in Rust). The volume's first
version is the layer's version itself; what a run changes is stored in the
volume's own store, and every later version names some of the layer's
objects and some of its own:

```text
 the layer's store                 the volume's store
   root L ── pages ── chunks          root V ── pages ── chunks that changed
                         ^                         |
                         +--- the chunks V has of L, read where they are
```

Which store an object is read from is decided by hash alone: one that the
layer's version names (its root, its pages, its chunks) is read from the
layer's store, and anything else from the volume's. A run never stores what
the layer has, so nothing of it is copied, however many volumes are made
from it. The filesystem in the sandbox knows none of this: to it, a version
made from a layer is a volume like any other.

- **A layer is read, never written.** Its credentials need `s3:GetObject`
  alone, and many tenants' volumes can read one: what is shared is a
  version all of them may read.
- **Each layer has a cache key of its own.** Volumes made from one layer
  can share one key for it, so a server that has served one of them has the
  layer's chunks for the next, while what each tenant writes stays under
  its own key.
- **A version is opened with the layers it was made from.** The chunks it
  has of a layer are nowhere else; without the layer they are missing, and
  reading them fails as reading a lost object does.
- **A volume stays on the layer it was made from.** Its versions name that
  layer's chunks by hash, and its filesystem's records describe where they
  are, so it can't be moved onto another version of the layer. A client that
  wants a newer one makes a new volume from it and copies the files it wants
  across, in a run that has both.

## Using it from Rust

```rust
use std::sync::Arc;
use eryx_vfs::{VolumeFs, VolumeMountOptions, VolumeStorage};
use eryx_volume::{DirObjects, Geometry, Volume, VolumeOptions};

// Once per process: the filesystem guest, from `mise run build-fs-guest`.
let fs = VolumeFs::new(&std::fs::read("crates/eryx-runtime/volume-fs.wasm")?)?;

// For each run: the version of the volume the run starts from.
let objects = Arc::new(DirObjects::new("/var/lib/volumes/tenant-1/home")?);
let volume = match current_root {
    Some(root) => Volume::open(objects, root, VolumeOptions::default()).await?,
    None => Volume::create(
        objects,
        // 64 GiB of 1 MiB chunks. The extra byte names a chunk's encoding.
        Geometry { chunk_max: (1 << 20) + 1, chunk_count: 65536 },
        VolumeOptions::default(),
    ),
};
let options = VolumeMountOptions { format: current_root.is_none(), ..Default::default() };
let storage = Arc::new(VolumeStorage::mount(&fs, volume, "/workspace", options).await?);

let sandbox = eryx::Sandbox::embedded()
    .with_volume(eryx::VolumeMount::storage("/workspace", storage.clone()))
    .build()?;
sandbox.execute("open('/workspace/notes.md', 'a').write('hello\n')").await?;
drop(sandbox);

// Land what the run left. `root` is `None` if nothing changed.
let unmounted = storage.unmount().await?;
unmounted.synced?;
let outcome = unmounted.device.finish().await?;
if let Some(root) = outcome.root {
    // Compare-and-swap `current_root` (outcome.base -> root) wherever it is kept.
}
```

Which root is a volume's current one is the caller's to record, and to
compare and swap: this is where a database row or a pointer object goes.
`Outcome::hot` is the list of chunk indexes the run read first; passed as
`VolumeOptions::hot` to the next run, they are fetched in one round as the
volume opens.

## The volume (`eryx-volume`)

`Device` is the whole storage interface a sandbox gets: `get`, `put`,
`discard` and `flush` on chunk indexes. `Volume` is a device over an
`ObjectStore`:

- **Writes** are staged in memory (a chunk written again while staged costs
  no upload), hashed and uploaded in the background, a bounded number at
  once. Bytes the opened version already names are not sent again, nor
  bytes one of its layers has.
- **`flush`** waits for the uploads and marks a consistent state. `finish`
  stores a manifest for the last flushed state and returns its root. A run
  that is dropped leaves no version. An upload that fails makes every later
  `flush` and `finish` fail: a manifest never names an object that was not
  stored.
- **Reads** come from the staged chunks, the local `Cache`, or the store:
  for an object a layer's version names, that layer's cache and store.
  What the store returns is checked against its hash before anything uses
  it, and so is what the cache holds. On a miss the following chunks are
  fetched with it, twice as many each time, by index alone and separately for
  each part of the volume.
- **A run that is given up on** (`Volume::abandon`) stores nothing more and
  makes no version. `Outcome::failure` says what the store first refused or
  failed at, which the sandbox was only told as a failed call.

Objects are reached as `MemoryObjects`, `DirObjects` (a directory), or
`HttpObjects`: plain `GET` and `PUT` of URLs that carry their own
authorization. Two things hand out such URLs through one trait, `UrlSigner`:

- the caller, signing a batch at a time with credentials it keeps to itself
  (S3 calls these presigned URLs);
- `S3Signer`, which signs them here (AWS Signature Version 4) from
  credentials the caller sent. Scope those to the volume's prefix.

A volume asks for a batch's URLs once (`ObjectStore::prepare`), before it
fetches or stores the batch, and not at all for what its cache holds. An
object to store is asked for with its length (`ObjectRef`), so a signer can
sign for it; `S3Config::bind_content` makes `S3Signer` do so, with the
object's hash as `x-amz-checksum-sha256`. A URL signed ahead is used within
a minute, and within half of what its signer gave it if the signer says; if
the store refuses one all the same, it is signed again and the request made
once more.

`S3Signer` does not sign by itself: the signature is `aws-sigv4`'s, the
signer of the AWS SDK for Rust. What is ours is where an object is (the
URL its key makes) and which headers a request for it carries.

The store over signed URLs is ours, and not `object_store` or an S3 client,
because of the first signer: a server that is only ever handed URLs holds
no credentials and can reach nothing that was not signed for it, and
neither of those can work from URLs alone. With that store in place,
credentials are one more way to get the same URLs, so both paths fetch,
retry and check an object the same way.

`Cache` is a directory of objects with a bound, least recently used first
out. `Cache::scope(key)` is a view of it that finds only what the same key
put there: one directory and one bound for a server, and nothing shared
between tenants, not even the fact that two hold the same bytes.

### Manifests

A version is a manifest: pages of 1,024 hashes and a root that lists the
pages, each an object under the SHA-256 of its bytes. A collector reads
them to find what a version needs (`Manifest::objects` does, in Rust), so
the format is fixed. All integers are little-endian.

The root object:

| Bytes | What |
| --- | --- |
| 4 | `GVM1` |
| 4 | most bytes a chunk may hold |
| 4 | chunks in the volume |
| 4 | zero |
| 32 each | the hash of each page, in order; all zero for a page with no chunks |

A page covers 1,024 chunk indexes. A page object is the 32-byte hash of each
of its chunks in order, all zero for an index with no chunk. The last page
holds only the indexes the volume has.

So the objects a version keeps alive are its root, each page whose hash in
the root is not zero, and each chunk whose hash in a page is not zero.
Anything else under a volume's prefix is from a version nobody kept, or a
run that was not finished.

## The filesystem (`eryx-volfs`)

The filesystem is not ext4. ext4's value is the Linux kernel's driver, which
a WebAssembly guest can't use; what is left is a format built for crash
consistency and in-place allocation, which a volume doesn't need (a run's
writes land as one version or not at all), and whose implementations outside
the kernel are C (lwext4, with GPL-2.0 parts) or young Rust crates. Instead:

- **Chunk 0** is a superblock.
- **Names and inodes** are in a [redb](https://www.redb.org) database (pure
  Rust, no dependencies) whose file is laid over the chunks that follow, 64
  KiB a chunk. It holds no file data, so a listing or a `stat` of a whole
  tree reads only these chunks, which sit together at the low indexes.
- **File data** is in *packs*: chunks filled one after another, each with the
  bytes of as many files as fit, in the order they were written. A file is a
  list of extents into packs; a range with none reads as zeros. Packs written
  one after another get rising indexes, so the host's read-ahead is right
  about a sequential read knowing nothing but indexes.
- Each stored chunk is a byte naming its encoding and then LZ4 or the bytes
  as they are. The host sees bytes of some length.

It has regular files, directories, symbolic links, hard links, permission
bits, nanosecond times, sparse files and `rename` that replaces. Paths are
resolved in the guest: `.`, `..`, links. A change that turns out to be none
(`mkdir` of a directory that exists, a file opened with `O_CREAT` that is
there) writes nothing, so that two runs which only do that are not in each
other's way.

`sync` commits the database, closes it, writes what changed and flushes the
volume. Nothing is ordered or journalled: the volume makes it atomic.
`Fs::check` verifies everything that must hold of a filesystem (names lead
to inodes of the kind they say, link counts, directories know their parent,
extents lie in packs, the packs' counts of live bytes add up).

## The storage (`eryx_vfs::VolumeStorage`)

`VolumeStorage` implements `VfsStorage` by calling the guest. The mount point
is taken off the front of a path and the rest is passed on as a string.

- The guest imports `eryx:volume/device` and `eryx:volume/clock` and nothing
  else, which `VolumeFs::new` checks. It has no WASI and no host directory.
- It gets a memory limit and a time limit for each call. A guest that traps
  or runs out of time is not called again: every operation after that fails,
  and the device still has every state flushed before.
- Operations run one at a time, in the order they began. One that has begun
  is finished whatever becomes of its caller: where it was first polled if
  it can finish there, and otherwise on a task of its own. So a caller that
  goes away (a sandbox that is stopped) or leaves its operation unpolled (a
  stream, between a write and the next time its program looks) holds up no
  other. A storage like this can't be asked to start an operation twice,
  which the file streams did for storages whose operations leave nothing
  behind when dropped; `VfsStorage::runs_to_completion` tells them to keep
  the operation and poll it instead.
- Errors name the kind of failure and never the path.

### What the host still does with a path

`VolumeStorage` sits under the hybrid VFS, which still handles the sandbox's
paths for it as for every storage: it normalizes them (`.` and `..`, by
text), keeps a descriptor's path, tracks files unlinked while open by path,
and hashes a path into the inode number the guest sees. None of that names
anything on the host, and a mistake in it can reach only the same volume. It
is path code outside the sandbox all the same, and it is why symbolic and
hard links, which the filesystem has, are not reachable from a program yet:
the storage interface has no operation for them.

The way to remove it is a descriptor of the guest's: the hybrid VFS holds an
inode number the guest handed out and forwards each call's path to it
unread. The guest's interface is made for that (every operation takes a
directory's inode and a path relative to it).

## What was measured

The working tree of a large repository: 84,541 files in 17,389 directories,
776 MiB, loaded through `VolumeStorage` with the filesystem guest under
Wasmtime 51, on a store with 20 ms added to every `GET` and 30 ms to every
`PUT` (`cargo run --release -p eryx-vfs --features volume --example
volume_tree`, on an 8-core arm64 VM).

| | Time | Requests to the store |
| --- | --- | --- |
| Load the tree into a new volume | 5.0 s | 1,028 PUTs, 222 MiB |
| `stat` every entry, on a worker with none of it | 0.54 s | 249 GETs, 5.8 MiB |
| Read one file, cold | 0.23 s | 131 GETs, 3.5 MiB |
| Read one file, cold, with the last run's hot list | 0.07 s | 19 GETs, 0.6 MiB |
| Read every file and compare it with the source, cold | 2.9 s | 1,025 GETs, 222 MiB |
| Read every file, chunks cached on the worker | 1.25 s | none |
| `stat` every entry, cached | 0.15 s | none |
| Edit one file and commit | 0.10 s | 7 PUTs, 0.1 MiB |
| Add a small file and commit, cold | 0.38 s | 178 GETs, 16 PUTs (0.3 MiB) |
| One `stat` or `read` call with everything at hand | 5 µs | |

The volume is 1,022 chunks: 246 hold names and inodes, 776 file data. The
filesystem guest is a 1.3 MiB component and compiles in half a second.

And the whole of it as a client has it: the shipped server binary over gRPC,
the shell's git (eryx-commands' build of C git) cloning
`--depth 1 https://github.com/grafana/grafana.git` into a new volume, and a
second server, with nothing of the volume but its root, grepping the clone.
The store is LocalStack's S3 on the same machine, checking signatures
(`crates/eryx-server/tests/volumes_s3.rs`, a release build on the same VM).

| | Time | Requests to the store |
| --- | --- | --- |
| `git clone`: 25,553 files, 283 MiB | 13.2 s | 365 PUTs, 134 MiB |
| `git status`, `grep -r` and `git grep`, on another server | 13.6 s | 362 GETs, 134 MiB |
| `git grep` again on that server, with a `cache_key` | | none |

The filesystem guest had 74 MiB of memory at most during the clone. Without
a `cache_key`, the same grep fetched 631 objects: without a cache on the
server, what the code reads twice is fetched twice.

## What is not built

- **Links from a program.** See above: the filesystem has them, the storage
  interface doesn't.
- **Giving back the space of overwritten file data.** A pack is freed when
  nothing refers to any of it. One that is partly dead keeps its dead bytes;
  nothing rewrites it yet. `VolumeStorage::usage` reports them.
- **Compacting the database.** Space freed in it is reused, not returned.
- **Merging two runs that overlapped.** Versions are per volume; a caller
  that loses the compare-and-swap has the run's root and nothing to merge it
  with.
- **`eryx` builders, Python and JavaScript.** From Rust a volume is mounted
  as a storage volume, as above; the bindings have none.
- **A guest embedded in `eryx`.** The server embeds the filesystem guest
  (its build script, from `mise run build-fs-guest` or
  `ERYX_VOLUME_FS_WASM`); `VolumeFs::new` is handed the component's bytes.
- **Garbage collection** of objects no version names: the client's, from
  the [manifests](#manifests). A layer's version is needed for as long as
  any version made from it is kept.
- **A limit on what a run may store.** A volume's size bounds what a version
  holds, not what a run uploads on the way: code that keeps rewriting more
  than the server holds in memory stores it each time, and nothing stops
  it.
- **Fetching each object once without a cache.** A server without
  `--volume-cache-dir`, or a volume without a `cache_key`, fetches a chunk
  again each time the filesystem asks for it again.

## Tests

- `eryx-volume`: the volume against a store that counts, fails or lies; a
  volume made from a layer in another store, with a cache of its own; the
  manifest format byte for byte; S3 signing against AWS's published example;
  the HTTP store against a server in the test. `tests/s3.rs` (ignored by
  default) runs against an S3 service that checks signatures.
  One test makes the same calls with the same lengths and different bytes
  twice, and requires the host to do exactly the same both times.
- `eryx-volfs`: each operation, and the filesystem against a model of one
  under random operations, with syncs, remounts and runs cut off at their
  last flush in between (`tests/model.rs`).
- `eryx-vfs` (`tests/volume.rs`): the storage through the guest; a WASI 0.3
  program on a volume; programs appending to one file at once; a volume
  whose storage fails, hangs, or was tampered with.
- `eryx` (`tests/volume_storage.rs`): Python and the shell with its commands
  on a volume, across two runs; git cloning into one (ignored by default).
- `eryx-server` (`tests/volumes.rs`): over gRPC, with the test as the client
  and as an object store that speaks enough of S3. Both stores, across
  runs; volumes made from a layer, for two tenants; a store that fails or
  hands out other bytes; failed, suspended and timed-out runs; the cache and
  the hot list; the shipped binary with its flags. `tests/volumes_s3.rs`
  (ignored by default) is the table above.
