# Disks: storage the host stores and does not read

Status: experimental. The gRPC server serves disks
(`ExecuteRequest.disks`; the [server guide](../book/src/guide/grpc-server.md#disks)
is the place to start for a client). From Rust a disk is used through
`eryx-vfs` (feature `disk`) and mounted as a storage volume; `eryx`'s
builders and the Python and JavaScript bindings don't have them yet.

## Words

Three things, each with a word of its own:

- A **volume** is what eryx mounts into a sandbox at a path
  (`VolumeMount`): a host directory, or a storage. That is what the word
  already meant, and it means nothing else here.
- A **disk** is a numbered array of chunks that outlives a run, kept in an
  object store, with versions. It holds nothing a host could serve as
  files.
- A **filesystem guest** is a WebAssembly component that makes files of
  whatever it is kept in, and that the host serves as a storage. The one
  here is kept on a disk; the storage would serve one kept in anything.

So a disk reaches a sandbox in three steps: a filesystem guest is started
on it, served as a storage (`GuestFsStorage`), and mounted as a volume
(`VolumeMount::storage`).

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
| `eryx-disk` | host | A disk: chunks by index, kept in an object store under their hash. Versions, a local cache, read-ahead, S3 access. No Wasmtime, no paths. |
| `eryx-diskfs` | sandbox | The filesystem kept on a disk. Plain Rust, no `unsafe`; tested natively. |
| `eryx-guest-fs` | sandbox | `eryx-diskfs` as a component that imports a disk and a clock and exports the filesystem. |
| `eryx-vfs` (feature `guest-fs`) | host | `GuestFsStorage`: runs a filesystem guest under Wasmtime and serves it as a `VfsStorage`. It knows nothing of chunks: what the guest keeps its files in is a `GuestFsBacking`. |
| `eryx-vfs` (feature `disk`) | host | A disk's `Device` as a `GuestFsBacking`: the guest's `eryx:disk/device` import. |
| `eryx-server` (`disks.rs`) | host | Disks for a request: opened before its code runs, stored after, with their objects behind URLs the client signs, in S3, or in a directory of the server's. |

```text
 the sandbox's program          the filesystem guest            the host
       |  wasi:filesystem              |                           |
       +----> HybridVfsCtx ---path---> | paths, inodes, layout     |
              GuestFsStorage           | ---- get/put(index) ----> | eryx-disk: chunks by index,
                                       |                           | stored under their hash
```

The interfaces are two packages, as the two halves are two things. What a
filesystem guest is, whatever it is kept in, is
[`eryx:guest-fs`](../crates/eryx-vfs/wit-guest-fs/guest-fs.wit): it exports
`filesystem` and may import `clock`. What a disk is to a guest is
[`eryx:disk`](../crates/eryx-vfs/wit-disk/disk.wit): `device`, chunks
by index. `eryx-guest-fs` is the guest that puts the first on the second.

## Over gRPC

A request names its disks, each with where to mount it, the `root` of the
version to open (none for a new disk) and where its objects are. The
server opens them, runs the code, stores what it changed, and the result
names each disk's new root, which the client keeps for the next run. The
[server guide](../book/src/guide/grpc-server.md#disks) has the protocol.

### Giving the server a part of a bucket

A client with many tenants keeps their disks side by side in one bucket,
and wants a run to reach its own disk's objects and no others. What it
can hand the server for that depends on what the store can express:

| | What the server holds | What it can reach | What it costs |
| --- | --- | --- | --- |
| **Signed URLs** (`signed_urls`) | URLs for the objects it asked for, each good for one request for a few minutes | Exactly the objects the client signed for | A round trip to the client for each batch of objects: 12 for a clone of 25,000 files |
| **Scoped credentials** (`s3`) | Temporary credentials | Whatever their policy allows: the disk's prefix, if the client scoped them | A call to the store's token service for each run or tenant, and a role to assume |
| **The server's directory** (`server`) | The objects | Its own directory | Storage that outlives the server |

**One URL can't do it.** An S3 presigned URL is a signature over one method
and one key: there is no presigned prefix, and a URL signed for `tenant-1/`
opens nothing under it. (A POST policy can cover a prefix, but only for
uploads.) Access to a part of a bucket is delegated either object by object
or with credentials whose policy names the prefix.

**Signed URLs are the default to reach for.** The server asks for a batch of
objects by hash; the client puts its own prefix in front of each and signs.
The server never learns a key it could vary: there is nothing in its request
but hashes. It needs no role or token service, and works with any store that
takes a signed URL. It also lets the client decide more than where: an
object to store comes with its size and is named by its SHA-256, so a
client that signs for both (S3: the `Content-Length` and
`x-amz-checksum-sha256` headers) has the store itself refuse any other
bytes under that name, and knows the most a run can add. Even a server that
was taken over could then put nothing in the bucket but objects that are
what their names say, under that one prefix, up to the sizes signed for.

**Credentials cost nothing during the run**, and the store enforces the
prefix. The server holds them for as long as they live, and the store can't
check that an object is what its name says: a server that was taken over
could overwrite that tenant's objects. What it reads back is still checked
against the hash, so the result is a disk that fails to read, not one
that reads wrong.

Either way the client keeps the pointer: which root is a disk's current
one, and whether to move it.

## Using it from Rust

```rust
use std::sync::Arc;
use eryx_vfs::{GuestFs, GuestFsOptions, GuestFsStorage};
use eryx_disk::{DirObjects, Geometry, Disk, DiskOptions};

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
let options = GuestFsOptions { format: current_root.is_none(), ..Default::default() };
let storage = Arc::new(GuestFsStorage::mount(&fs, disk, "/workspace", options).await?);

let sandbox = eryx::Sandbox::embedded()
    .with_volume(eryx::VolumeMount::storage("/workspace", storage.clone()))
    .build()?;
sandbox.execute("open('/workspace/notes.md', 'a').write('hello\n')").await?;
drop(sandbox);

// Land what the run left. `root` is `None` if nothing changed.
let unmounted = storage.unmount().await?;
unmounted.synced?;
let outcome = unmounted.backing.finish().await?;
if let Some(root) = outcome.root {
    // Compare-and-swap `current_root` (outcome.base -> root) wherever it is kept.
}
```

Which root is a disk's current one is the caller's to record, and to
compare and swap: this is where a database row or a pointer object goes.
`Outcome::hot` is the list of chunk indexes the run read first; passed as
`DiskOptions::hot` to the next run, they are fetched in one round as the
disk opens.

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
  each part of the disk.
- **A run that is given up on** (`Disk::abandon`) stores nothing more and
  makes no version. `Outcome::failure` says what the store first refused or
  failed at, which the sandbox was only told as a failed call.

Objects are reached as `MemoryObjects`, `DirObjects` (a directory), or
`HttpObjects`: plain `GET` and `PUT` of URLs that carry their own
authorization. Two things hand out such URLs through one trait, `UrlSigner`:

- the caller, signing a batch at a time with credentials it keeps to itself
  (S3 calls these presigned URLs);
- `S3Signer`, which signs them here (AWS Signature Version 4) from
  credentials the caller sent. Scope those to the disk's prefix.

A disk asks for a batch's URLs once (`ObjectStore::prepare`), before it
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
resolved in the guest: `.`, `..`, links. A change that turns out to be none
(`mkdir` of a directory that exists, a file opened with `O_CREAT` that is
there) writes nothing, so that two runs which only do that are not in each
other's way.

`sync` commits the database, closes it, writes what changed and flushes the
disk. Nothing is ordered or journalled: the disk makes it atomic.
`Fs::check` verifies everything that must hold of a filesystem (names lead
to inodes of the kind they say, link counts, directories know their parent,
extents lie in packs, the packs' counts of live bytes add up).

## The storage (`eryx_vfs::GuestFsStorage`)

`GuestFsStorage` implements `VfsStorage` by calling a filesystem guest. The
mount point is taken off the front of a path and the rest is passed on as a
string. It is the same for any guest that exports `eryx:guest-fs/filesystem`,
and knows nothing of chunks or disks.

- What the guest keeps its files in is its **backing** (`GuestFsBacking`):
  the host's side of the guest's other imports. A backing defines them in
  the guest's linker, and gets itself back when the filesystem is
  unmounted. Any `eryx_disk::Device` is one (feature `disk`), offering
  `eryx:disk/device`; a filesystem kept in something else brings its own.
- The guest is offered the time and what its backing defines, and nothing
  else: no WASI and no host directory. One that imports more is not
  started. `GuestFs::runs_on` checks that before there is anything to
  mount, as the server does when it starts.
- It gets a memory limit and a time limit for each call. A guest that traps
  or runs out of time is not called again: every operation after that fails,
  and the backing still has every state synced before.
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

`GuestFsStorage` sits under the hybrid VFS, which still handles the sandbox's
paths for it as for every storage: it normalizes them (`.` and `..`, by
text), keeps a descriptor's path, tracks files unlinked while open by path,
and hashes a path into the inode number the guest sees. None of that names
anything on the host, and a mistake in it can reach only the same disk. It
is path code outside the sandbox all the same, and it is why symbolic and
hard links, which the filesystem has, are not reachable from a program yet:
the storage interface has no operation for them.

The way to remove it is a descriptor of the guest's: the hybrid VFS holds an
inode number the guest handed out and forwards each call's path to it
unread. The guest's interface is made for that (every operation takes a
directory's inode and a path relative to it).

## What was measured

The working tree of a large repository: 84,541 files in 17,389 directories,
776 MiB, loaded through `GuestFsStorage` with the filesystem guest under
Wasmtime 51, on a store with 20 ms added to every `GET` and 30 ms to every
`PUT` (`cargo run --release -p eryx-vfs --features disk --example
disk_tree`, on an 8-core arm64 VM).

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

And the whole of it as a client has it: the shipped server binary over gRPC,
the shell's git (eryx-commands' build of C git) cloning
`--depth 1 https://github.com/grafana/grafana.git` into a new disk, and a
second server, with nothing of the disk but its root, grepping the clone.
The store is LocalStack's S3 on the same machine, checking signatures; the
client signs every URL, each `PUT` for its bytes
(`crates/eryx-server/tests/disks_s3.rs`, a release build on the same VM).

| | Time | Requests |
| --- | --- | --- |
| `git clone`: 25,570 files, 283 MiB | 11.5 s | 365 PUTs, 135 MiB; 12 requests to the client for URLs |
| `git status`, `grep -r` and `git grep`, on another server | 13.4 s | 362 GETs, 135 MiB; 23 requests to the client |
| `git grep` again on that server, with a `cache_key` | | none |

The filesystem guest had 71 MiB of memory at most during the clone. With
credentials instead of signed URLs, and no `cache_key`, the same grep
fetched 620 objects: without a cache on the server, what the code reads
twice is fetched twice.

## What is not built

- **Links from a program.** See above: the filesystem has them, the storage
  interface doesn't.
- **Giving back the space of overwritten file data.** A pack is freed when
  nothing refers to any of it. One that is partly dead keeps its dead bytes;
  nothing rewrites it yet. `GuestFsStorage::usage` reports them.
- **Compacting the database.** Space freed in it is reused, not returned.
- **Merging two runs that overlapped.** Versions are per disk; a caller
  that loses the compare-and-swap has the run's root and nothing to merge it
  with.
- **`eryx` builders, Python and JavaScript.** From Rust a disk is mounted
  as a storage volume, as above; the bindings have none.
- **A guest embedded in `eryx`.** The server embeds the filesystem guest
  (its build script, from `mise run build-fs-guest` or
  `ERYX_DISK_FS_WASM`); `GuestFs::new` is handed the component's bytes.
- **Garbage collection** of objects no version names: the client's, from
  the [manifests](#manifests).
- **A limit on what a run may store.** A disk's size bounds what a version
  holds, not what a run uploads on the way: code that keeps rewriting more
  than the server holds in memory stores it each time. A client that signs
  URLs sees every object's size and can stop signing; with credentials
  nothing does.
- **Fetching each object once without a cache.** A server without
  `--disk-cache-dir`, or a disk without a `cache_key`, fetches a chunk
  again each time the filesystem asks for it again.

## Tests

- `eryx-disk`: the disk against a store that counts, fails or lies; the
  manifest format byte for byte; S3 signing against AWS's published example;
  the HTTP store against a server in the test. `tests/s3.rs` (ignored by
  default) runs against an S3 service that checks signatures.
  One test makes the same calls with the same lengths and different bytes
  twice, and requires the host to do exactly the same both times.
- `eryx-diskfs`: each operation, and the filesystem against a model of one
  under random operations, with syncs, remounts and runs cut off at their
  last flush in between (`tests/model.rs`).
- `eryx-vfs` (`tests/disk.rs`): the storage through the guest; a WASI 0.3
  program on a disk; programs appending to one file at once; a disk
  whose storage fails, hangs, or was tampered with.
- `eryx` (`tests/disk_storage.rs`): Python and the shell with its commands
  on a disk, across two runs; git cloning into one (ignored by default).
- `eryx-server` (`tests/disks.rs`): over gRPC, with the test as the client
  and as an object store that takes only requests signed for it. Each of
  the three stores, across runs; a client that won't sign, or signs
  nonsense; a store that fails or hands out other bytes; failed, suspended
  and timed-out runs; the cache and the hot list; the shipped binary with
  its flags. `tests/disks_s3.rs` (ignored by default) is the table above.
