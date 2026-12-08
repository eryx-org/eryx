# Disks: storage the host stores and does not read

Status: experimental. The gRPC server serves disks
(`ExecuteRequest.disks`; the [server guide](../book/src/guide/grpc-server.md#disks)
is the place to start for a client). From Rust a disk is mounted through
`eryx-vfs`'s `GuestFsMount`, as a volume (`VolumeMount::guest_fs`); the
Python and JavaScript bindings don't have them yet.

## Words

Three things, each with a word of its own:

- A **volume** is what eryx mounts into a sandbox at a path
  (`VolumeMount`): a host directory, a storage, or a filesystem guest's
  mount. That is what the word already meant, and it means nothing else
  here.
- A **disk** is a numbered array of chunks that outlives a run, kept in an
  object store, with versions. It holds nothing a host could serve as
  files.
- A **filesystem guest** is a WebAssembly component that makes files of a
  disk and exports them as `wasi:filesystem`, the interface the sandbox's
  program uses. The sandbox's descriptors on its mount are routed to the
  guest's own.

So a disk reaches a sandbox in two steps: a filesystem guest is started on
it (`GuestFsMount::mount`), and mounted as a volume
(`VolumeMount::guest_fs`).

## What it is for

Eryx's other storages keep a sandbox's files on the host: `InMemoryStorage`
in a map keyed by path, a host volume in a host directory, the server's
mounts as paths sent to the client. The host resolves the sandbox's paths and
keeps what it wrote. That is a filesystem outside the sandbox, fed with
whatever the sandbox sends it.

A disk keeps none of it on the host. The rule it follows:

> Outside the sandbox, bytes a sandbox can influence are payload. The host
> may copy them, measure their length, hash them and store them. It does not
> decode them, use them as a name, or branch on what they hold.

Two things follow.

- **Storage is a numbered array of opaque chunks.** The host maps each index
  to the SHA-256 of what was last written there and keeps the bytes in an
  object store. A version of a disk is that map. It holds no path, file
  name or file metadata, because the host never has any.
- **The filesystem runs in the sandbox**, as a WebAssembly guest of its own.
  Paths, directories, inodes, the layout on the disk and the encoding of
  each chunk are its business.

The same change makes a store that can hold a repository: a hundred thousand
files are about a thousand objects, a cold worker reads only what it needs,
and an edit uploads a few chunks.

## The pieces

| Crate | Where it runs | What it is |
| --- | --- | --- |
| `eryx-disk` | host | A disk: chunks by index, kept in an object store under their hash. Versions, versions made from another store's (layers), a local cache, read-ahead, and store plugins (`StorePlugin`). No paths. |
| `eryx-store-plugins` | its own Wasmtime | Store plugins for S3, Cloud Storage and Azure Blob Storage: components that export `eryx:object-store/objects` and move objects to and from their store over the host's `wasi:http`, on what they share (`eryx-store-http`). |
| `eryx-diskfs` | sandbox | The filesystem kept on a disk. Plain Rust, no `unsafe`; tested natively. |
| `eryx-guest-fs` | sandbox | `eryx-diskfs` as a component that imports a disk and a clock and exports `wasi:filesystem`. |
| `eryx-vfs` | host | `GuestFsMount`: runs a filesystem guest under Wasmtime on a `Device`, and has the hybrid VFS route a mount's descriptors to the guest's. It passes the sandbox's paths on unread, and knows nothing of chunks. |
| `eryx-server` (`disks.rs`) | host | Disks for a request: opened before its code runs, stored after, with their objects in a store plugin's store or in a directory of the server's, and layers in stores of their own. |

```text
 the sandbox's program          the filesystem guest            the host
       |  wasi:filesystem              |                           |
       +---> HybridVfsCtx ---------->  | descriptors, paths,       |
             routes the descriptor,    | inodes, links, layout     |
             passes the path unread    | ---- get/put(index) ----> | eryx-disk: chunks by index,
                                       |                           | stored under their hash
                                                                   |
                                             a store plugin  <-----+ get-many/put-many(hash),
                                             (S3, GCS, Azure):     | checked against the hash
                                             hashes and bytes,     |
                                             over the host's       |
                                             wasi:http             |
```

Each component has a Wasmtime of its own and imports nothing of the
others: what passes between them is the host's. The filesystem guest has
paths and chunk indexes and never a hash or a store; a store plugin has
hashes and bytes and never a path, an index or a manifest.

The interfaces are two packages, as the two halves are two things. What a
filesystem guest is, whatever it is kept in, is
[`eryx:guest-fs`](../crates/eryx-vfs/wit-guest-fs/guest-fs.wit): it exports
`wasi:filesystem/types` and `mount` (mount once, unmount, how full it is,
a check of it), and imports the wall clock and `wasi:io`. What a disk is to
a guest is [`eryx:disk`](../crates/eryx-vfs/wit-disk/disk.wit): `device`,
chunks by index. `eryx-guest-fs` is the guest that puts the first on the
second.

## Over gRPC

A request names its disks, each with where to mount it, the `root` of the
version to open (none for a new disk) and where its objects are. The
server opens them, runs the code, stores what it changed, and the result
names each disk's new root, which the client keeps for the next run. The
[server guide](../book/src/guide/grpc-server.md#disks) has the protocol.

### Giving the server a part of a bucket

A client with many tenants keeps their disks side by side in one bucket,
and wants a run to reach its own disk's objects and no others. What it
hands the server for that:

| | What the server holds | What it can reach | What it costs |
| --- | --- | --- | --- |
| **Scoped credentials** (`plugin`: `s3`, `gcs`, `azure`) | A short-lived credential, in the plugin's config | What the store lets that credential reach: the disk's prefix, if the client narrowed it | One credential for each tenant, from the cloud's own service, reused while it lasts |
| **The server's directory** (`server`) | The objects | Its own directory | Storage that outlives the server |

Each cloud narrows a credential to a prefix in its own way, and each plugin
takes the credential in the form its store issues it:

| Plugin | What the client sends | How it is narrowed to the prefix | What the plugin does with it |
| --- | --- | --- | --- |
| `s3`: AWS, and stores that speak S3 | Temporary credentials (STS) | A session policy that allows `s3:GetObject` and `s3:PutObject` on `arn:aws:s3:::BUCKET/PREFIX*` | Signs each request (Signature Version 4) |
| `gcs`: Google Cloud Storage | An OAuth 2.0 access token, downscoped | A Credential Access Boundary: `roles/storage.objectUser` on the bucket, on the condition `resource.name.startsWith('projects/_/buckets/BUCKET/objects/PREFIX')` | Sends it as `Authorization: Bearer` (the XML API) |
| `azure`: Azure Blob Storage | A user delegation SAS | Its scope: the prefix's directory (`sr=d`, with `sdd` its number of path segments) and the permissions `rw` | Makes it each blob's query |

A directory SAS (`sr=d`) needs an account with a hierarchical namespace
(Data Lake Storage). On a flat account a SAS covers a container or one
blob, so a container's SAS reaches every tenant's disks in it: give each
tenant a container there.

Shorter ways don't keep a tenant to its prefix. Cloud Storage takes S3's
signatures too, made with HMAC keys, but an HMAC key belongs to an account,
lives until it is deleted, and can't be narrowed per tenant. Azure has no
S3 API at all. End a prefix with `/` everywhere: Azure's covers whole path
segments, and on S3 and Cloud Storage `tenant-1` would reach `tenant-10/`
too.

**One URL can't do it.** A presigned URL, S3's or a Cloud Storage signed
URL, is a signature over one method and one key: there is no presigned
prefix, and a URL signed for `tenant-1/` opens nothing under it. (A POST
policy can cover a prefix, but only for uploads.) Access to a part of a
bucket is delegated object by object, which costs a round trip to the
client for every batch of objects a run fetches or stores, or with a
credential that names the prefix. An Azure SAS is the second kind, for all
that it is written as a query string. The plugins take credentials: a run
costs the client nothing while it goes.

**The store enforces the prefix.** The server holds the credentials for as
long as they live, and the store can't check that an object is what its
name says: a server that was taken over could overwrite that tenant's
objects. What it reads back is still checked against the hash, so the
result is a disk that fails to read, not one that reads wrong.

Either way the client keeps the pointer: which root is a disk's current
one, and whether to move it.

### A disk made from another

A disk can start as a copy of a version in another store without that
version's objects being copied: the version is a **layer** of the disk
(`Disk.layers`). One version every tenant's disk starts from, a template or
a toolchain, is kept once in a store of its own, and each tenant's disk
stores only what its runs changed.

- An object a layer's version names is read from that layer's store, with
  that layer's cache. Every other object is the disk's own, and so is
  everything a run stores. A chunk a layer has is never stored again.
- To make such a disk, open the layer's root itself as the disk's root,
  with the layer. Open every later version with the same layers: what it
  has of them is nowhere else. An object is read from the first layer whose
  version names it, so a layer made from another comes after it.
- A layer is only read. Credentials for one need to read its prefix and
  nothing else (`s3:GetObject`, `roles/storage.objectViewer`, a SAS with
  `sp=r`), and every tenant can be given the same ones, and the same
  `cache_key`: what they read of it is the same. A layer can be in another
  store than the disk, in another cloud.

## Using it from Rust

```rust
use std::sync::Arc;
use eryx::vfs::{GuestFs, GuestFsMount, GuestFsOptions};
use eryx_disk::{DirObjects, Geometry, Disk, DiskOptions};
use tokio::sync::Mutex;

// Once per process: the filesystem guest, from `mise run build-fs-guest`.
let fs = GuestFs::new(&std::fs::read("crates/eryx-runtime/disk-fs.wasm")?)?;

// For each run: the version of the disk the run starts from.
let objects = Arc::new(DirObjects::new("/var/lib/disks/tenant-1/home")?);
let disk = match current_root {
    Some(root) => Disk::open(objects, root, DiskOptions::default()).await?,
    None => Disk::create(
        objects,
        // 64 GiB of 1 MiB chunks. The extra byte names a chunk's encoding.
        Geometry { chunk_max: (1 << 20) + 1, chunk_count: 65536 },
        DiskOptions::default(),
    ),
};
let disk = Arc::new(Mutex::new(disk));
let options = GuestFsOptions { format: current_root.is_none(), ..Default::default() };
let mount = GuestFsMount::mount(&fs, disk.clone(), options).await?;

let sandbox = eryx::Sandbox::embedded()
    .with_volume(eryx::VolumeMount::guest_fs("/workspace", mount.clone()))
    .build()?;
sandbox.execute("open('/workspace/notes.md', 'a').write('hello\n')").await?;
drop(sandbox);

// Store what the run left, and land it. `root` is `None` if nothing changed.
mount.unmount().await?.synced?;
drop(mount);
let disk = Arc::into_inner(disk).expect("the mount has let go of it").into_inner();
let outcome = disk.finish().await?;
if let Some(root) = outcome.root {
    // Compare-and-swap `current_root` (outcome.base -> root) wherever it is kept.
}
```

Which root is a disk's current one is the caller's to record, and to
compare and swap: this is where a database row or a pointer object goes.
`Outcome::hot` is the list of chunk indexes the run read first; passed as
`DiskOptions::hot` to the next run, they are fetched in one round as the
disk opens. `DiskOptions::layers` are [the versions a disk is made
from](#a-disk-made-from-another).

## The disk (`eryx-disk`)

`Device` is the whole storage interface a sandbox gets: `get`, `put`,
`discard` and `flush` on chunk indexes. `Disk` is a device over an
`ObjectStore`:

- **Writes** are staged in memory (a chunk written again while staged costs
  no upload), hashed and uploaded in the background, a bounded number at
  once. Bytes the opened version already names are not sent again.
- **`flush`** waits for the uploads and marks a consistent state. `finish`
  stores a manifest for the last flushed state and returns its root. A run
  that is dropped leaves no version. An upload that fails makes every later
  `flush` and `finish` fail: a manifest never names an object that was not
  stored.
- **Reads** come from the staged chunks, the local `Cache`, or the store.
  What the store returns is checked against its hash before anything uses
  it, and so is what the cache holds. On a miss the following chunks are
  fetched with it, twice as many each time, by index alone and separately for
  each part of the disk. A chunk fetched ahead, or from the hot list as the
  disk opens, goes to the cache as it arrives, or without one waits in 64
  MiB of memory that lets the oldest go.
- **A run that is given up on** (`Disk::abandon`) stores nothing more and
  makes no version. `Outcome::failure` says what the store first refused or
  failed at, which the sandbox was only told as a failed call.

- **Layers** (`DiskOptions::layers`, each a `Layer`: a store, a root and
  a cache) are versions in other stores the disk was made from. An object
  a layer's version names is read from that layer; every write is the
  disk's own, and an upload of a chunk a layer has is skipped. See [a disk
  made from another](#a-disk-made-from-another).

Objects are reached as `MemoryObjects`, `DirObjects` (a directory), or a
store plugin's store (`StorePlugin`, `PluginObjects`).

### Store plugins

A store plugin is a WebAssembly component that exports
[`eryx:object-store/objects`](../crates/eryx-disk/wit/object-store.wit): a
`store` opened with the request's config, and `get-many` and `put-many` of
objects by hash. It is what knows a kind of store (S3's URLs and
signatures, `eryx-store-s3`; a token, `eryx-store-gcs`; a SAS,
`eryx-store-azure`), so the host knows none: no cloud's code, SDK
or credentials format is in eryx-disk or eryx-server, and another store is
another plugin, not another release of either.

Each plugin in `crates/eryx-store-plugins` (`s3`, `gcs`, `azure`) is only
what its store adds to what their `http` crate shares: where an object is,
and what goes with a request for it (a `Target`). The crate has the export,
each call's requests made together over `wasi:http` and made again when
the store may have failed by chance (a 5xx, a 429, but not the host's
refusal), and what goes wrong, in words that never quote a request or the
store's answer, as either can carry the credential. Each config is JSON,
and a refusal of one names a missing field and quotes nothing of it.

- **The host decides which objects.** A plugin is only asked for hashes the
  disk chose, and every object it returns is checked against its hash
  before anything uses it, so a plugin, like a store, can lose a disk but
  not alter one.
- **The host decides where it may connect.** A plugin gets no files,
  sockets or environment: only `wasi:http`, whose requests the host sends
  itself, with its own client (no redirects), to the hosts
  `PluginPolicy::allowed_hosts` names and only to the addresses
  `PluginPolicy::addresses` allows (the server's: public ones, as for a
  request's network, checked on what each host resolves to and on a host
  that is an address), and with a bound on what a response may hold. A
  plugin is given a response's status and body, not the store's headers.
  A plugin that imports anything else isn't started.
- **The host bounds it.** Each opened store is one instance, with its
  own memory limit and a timeout per call; one that traps or runs out of
  time isn't called again, and the others on the same plugin never
  notice. A call that computes without yielding is stopped by the engine's
  tick, which traps the instance once a call in it is past its time. Calls into it run at once: the instance runs on
  a task of its own and the plugin's calls are `async`, so a plugin can
  make a call's requests together, and does.
- **The config is the plugin's.** The host passes it on unread and logs
  none of it. What a plugin refuses it says in its own words, which must
  not quote the config: they reach the client, cut to one line of at most
  512 bytes, as does what it says of an object. The server opens each
  store as it checks the request, so a config the plugin refuses is
  `INVALID_ARGUMENT` before the run.

Why a plugin and not a signer the host makes requests for, or
`object_store`: what a store needs (URLs, signatures, a token, a SAS) is
different for each, and whatever the host knows of one, it has to keep up
with. A plugin that moves the bytes itself keeps all of it out: the host
offers HTTP and checks what comes back. A request through the plugin costs
some 60–75 µs more than the same request made by the host (on a local
store, 4 KiB to 1 MiB), which a store's round trip dwarfs.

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
| 4 | `EDM1` |
| 4 | most bytes a chunk may hold |
| 4 | chunks in the disk |
| 4 | zero |
| 32 each | the hash of each page, in order; all zero for a page with no chunks |

A page covers 1,024 chunk indexes. A page object is the 32-byte hash of each
of its chunks in order, all zero for an index with no chunk. The last page
holds only the indexes the disk has.

So the objects a version keeps alive are its root, each page whose hash in
the root is not zero, and each chunk whose hash in a page is not zero.
Anything else under a disk's prefix is from a version nobody kept, or a
run that was not finished.

## The filesystem (`eryx-diskfs`)

The filesystem is not ext4. ext4's value is the Linux kernel's driver, which
a WebAssembly guest can't use; what is left is a format built for crash
consistency and in-place allocation, which a disk doesn't need (a run's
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
resolved in the guest: `.`, `..`, links. A disk is its own namespace: a
link's target that starts with `/` is taken from the disk's root, and the
root is its own parent. A file that is open when its last name goes
(`Fs::hold`) is kept, with no name, until it is closed as often as it was
opened (`Fs::release`), as on any POSIX filesystem; one still open when the
disk unmounts is in no version. A change that turns out to be none (`mkdir`
of a directory that exists, a file opened with `O_CREAT` that is there)
writes nothing, so that two runs which only do that are not in each other's
way.

`sync` commits the database, closes it, writes what changed and flushes the
disk; `unmount` does it once, at the end of a run. Nothing is ordered or
journalled: the disk makes it atomic.
`Fs::check` verifies everything that must hold of a filesystem (names lead
to inodes of the kind they say, link counts, directories know their parent,
extents lie in packs, the packs' counts of live bytes add up).

## The mount (`eryx_vfs::GuestFsMount`)

`GuestFs::new` compiles a filesystem guest: a component that exports
`wasi:filesystem/types` and `eryx:guest-fs/mount`, and imports nothing but
its disk (`eryx:disk/device`), the wall clock and `wasi:io`, for the streams
its files are read and written through. One that imports more is refused
there: it is offered nothing else, no more of WASI and no host directory.
`GuestFsMount::mount` starts one on any `eryx_disk::Device` (a `Disk`, a
`MemoryDevice`, one of the caller's) and mounts it once;
`VolumeMount::guest_fs` (or `HybridVfsCtx::add_guest_fs_preopen`) puts it at
a path in a sandbox.

- **The sandbox's descriptors on the mount are the guest's.** Each WASI call
  on one goes to the guest with the guest's handle and the call's path as
  the program gave it. The host doesn't normalize, keep or hash a path on
  the mount, or follow a link: it checks only what the hybrid VFS checks on
  any of its mounts. A path is relative, and one given to the mount's root
  doesn't climb above it (`EPERM`); the sandbox's absolute paths, and those
  from its working directory, all come to the root. A link or a rename from
  one mount to another is `EXDEV`, as from one filesystem to another.
- **Links are the guest's.** An absolute target is a path in the sandbox, so
  the guest keeps one inside the mount without the mount point, and
  `readlink` puts it back: a disk's links lead where they did wherever it
  is mounted next. One outside the mount, which the guest can't follow, is
  refused (`EPERM`).
- **A run's changes land at its end.** A descriptor's `sync` does nothing.
  `unmount` stores everything as one consistent state, and `abandon` ends
  the mount storing nothing more; either way the device is the caller's
  again, and a `Disk` lands the run with `finish`.
- **Limits.** The guest gets a memory limit and a time limit for each call.
  A guest that traps or runs out of time is not called again: every call
  after that fails, and nothing more is stored. What the host holds for the
  program is bounded too: a read passes on at most 1 MiB, a directory is
  listed 256 entries at a time as the program reads it, and a write stream
  holds what `check-write` permitted, 64 KiB, and traps on more.
- **A listing is not a snapshot.** As on most filesystems, an entry added
  or removed while a directory is being listed may or may not show; the
  guest lists by name, so a directory emptied as it is listed is emptied
  whole.
- **Calls run one at a time, in the order they began.** One that has begun
  is finished whatever becomes of its caller: a sandbox that is stopped in
  the middle of one leaves a filesystem that can still be unmounted.
- Errors the guest answers with reach the program as they are (`EROFS`,
  `ENOSPC`, `ELOOP`, ...), and never name a path. `usage` and `check` are
  the filesystem's own account of itself.

## What was measured

The working tree of a large repository: 84,541 files in 17,389 directories,
776 MiB, with the filesystem guest under Wasmtime 51, on a store with 20 ms
added to every `GET` and 30 ms to every `PUT`, on an 8-core arm64 VM. This
was measured with the host serving the guest as a path-based storage, before
the sandbox's descriptors were routed to it; the disk, its store and the
filesystem are the ones here.

| | Time | Requests to the store |
| --- | --- | --- |
| Load the tree into a new disk | 5.0 s | 1,028 PUTs, 222 MiB |
| `stat` every entry, on a worker with none of it | 0.54 s | 249 GETs, 5.8 MiB |
| Read one file, cold | 0.23 s | 131 GETs, 3.5 MiB |
| Read one file, cold, with the last run's hot list | 0.07 s | 19 GETs, 0.6 MiB |
| Read every file and compare it with the source, cold | 2.9 s | 1,025 GETs, 222 MiB |
| Read every file, chunks cached on the worker | 1.25 s | none |
| `stat` every entry, cached | 0.15 s | none |
| Edit one file and commit | 0.10 s | 7 PUTs, 0.1 MiB |
| Add a small file and commit, cold | 0.38 s | 178 GETs, 16 PUTs (0.3 MiB) |
| One `stat` or `read` call with everything at hand | 5 µs | |

The disk is 1,022 chunks: 246 hold names and inodes, 776 file data. The
filesystem guest is a 1.3 MiB component and compiles in half a second.

pnpm 12 (eryx-recipes' `eryx:pnpm`) installs into a disk with its defaults,
as on a local one: its store on the disk, each package's files hard links to
the store's, each dependency a symbolic link into `node_modules/.pnpm`; the
next run installs again from that store, downloading nothing
(`crates/eryx/tests/disk_storage.rs`, ignored by default).

## What is not built

- **Giving back the space of overwritten file data.** A pack is freed when
  nothing refers to any of it. One that is partly dead keeps its dead bytes;
  nothing rewrites it yet. `GuestFsMount::usage` reports them.
- **Compacting the database.** Space freed in it is reused, not returned.
- **Merging two runs that overlapped.** Versions are per disk; a caller
  that loses the compare-and-swap has the run's root and nothing to merge it
  with.
- **Python and JavaScript.** From Rust a disk is mounted as a volume, as
  above; the bindings have none.
- **A guest embedded in `eryx`.** The server embeds the filesystem guest
  (its build script, from `mise run build-fs-guest` or
  `ERYX_DISK_FS_WASM`); `GuestFs::new` is handed the component's bytes.
- **Garbage collection** of objects no version names: the client's, from
  the [manifests](#manifests).
- **A limit on what a run may store.** A disk's size bounds what a version
  holds, not what a run uploads on the way: code that keeps rewriting more
  than the server holds in memory stores it each time, and nothing outside
  the server sees it as it goes.
- **Fetching each object once without a cache.** A server without
  `--disk-cache-dir`, or a disk without a `cache_key`, fetches a chunk
  again each time the filesystem asks for it again.
- **`..` from a directory below a mount's root** is the guest's to resolve,
  and the root is its own parent: such a path stays on the disk where the
  hybrid VFS's other mounts refuse it. And a directory removed while a
  descriptor has it open reads as gone (`ENOENT`), where POSIX lists it
  empty.

## Tests

- `eryx-disk`: the disk against a store that counts, fails or lies; layers,
  each with its own store and cache; the manifest format byte for byte.
  `tests/plugin.rs` runs the S3 plugin against a store in the test: a
  disk in it, requests at once, a host or an address the policy refuses, a
  store that refuses, a config refused without being quoted; and the
  misbehaving plugin (`crates/eryx-store-plugins/misbehaving`) against the
  host's limits: one that loops, takes memory, traps or refuses at length
  is stopped, cut short, and fails only its own store. Ignored by default,
  it runs each plugin against its service: S3 (which checks signatures),
  Cloud Storage with tokens it has downscoped to a prefix, and Azure Blob
  Storage or Azurite; it checks that the credential reaches nothing beside
  what it was made for. A test of `src/disk.rs` makes the same calls with
  the same lengths and different bytes twice, and requires the host to do exactly
  the same both times.
- `eryx-store-plugins`: each plugin's requests and the configs it refuses,
  natively; S3's signing against AWS's published example.
- `eryx-diskfs`: each operation, open files outliving their names, and the
  filesystem against a model of one under random operations, with syncs,
  remounts and runs cut off at their last flush in between
  (`tests/model.rs`).
- `eryx-vfs` (`tests/disk.rs`): a WASI 0.3 program on a mount, its
  descriptors routed to the guest: files, links as pnpm makes them, paths
  that would leave the disk, versions, a read-only disk, a full one,
  programs at once, a program stopped in the middle of a call; a device of
  the test's own, and one that fails, hangs, or was tampered with.
- `eryx` (`tests/disk_storage.rs`): Python and the shell with its commands
  on a disk, links included, across runs; git cloning into one and pnpm
  installing into one (ignored by default).
- `eryx-server` (`tests/disks.rs`): over gRPC, with the test as the client
  and as an object store that takes only requests signed for it, or that
  carry its Cloud Storage token or Azure SAS, reached through the plugins.
  Each store, across runs; a disk made from a layer, and one in Azure made
  from a layer in Cloud Storage; a config a plugin refuses, refused with
  the request; links across runs and mounts; a
  store that fails or hands out other bytes; failed, suspended and timed-out
  runs; the cache and the hot list; the shipped binary with its flags.
  `tests/disks_s3.rs` (ignored by default) clones a repository into a disk
  in a real S3 service with scoped credentials, through the S3 plugin, and
  greps it from another server.
