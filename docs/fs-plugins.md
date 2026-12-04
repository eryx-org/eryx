# Filesystem plugins: a component that is a filesystem

Status: experimental, and a proposal beside [disks](disks.md): the same
filesystem (`eryx-diskfs`), packaged so that eryx knows nothing of it.

A filesystem plugin is a WebAssembly component that exports plain
`wasi:filesystem`. eryx mounts it by routing a mount's descriptors to it:
for each descriptor the sandbox holds under the mount, the hybrid VFS keeps
the plugin's own descriptor and forwards every call to it, with the path as
the sandbox gave it. The host never resolves a path on a plugin mount, so
`.`, `..`, symbolic and hard links and the layout are the plugin's
business, and work.

What the plugin keeps is content-addressed objects the host stores without
reading. What a mount starts from (its config) and what it leaves (its
outcome) are bytes the host passes between the plugin and whoever mounted
it, also without reading. So the host side is generic: any component with
the plugin world can be mounted, and its config and outcome mean what the
plugin says they mean.

```text
 the sandbox's program          the host                       the plugin
       |  wasi:filesystem          |                               |
       +--- descriptor, path ----> | the plugin's descriptor ----> | paths, inodes, layout
                                   | <--- put-many / get-many ---- |
                                   |  keys computed and checked    |
                                   |  here; bytes never read       |
```

## The interface

[`crates/eryx-vfs/wit-fs-plugin/fs-plugin.wit`](../crates/eryx-vfs/wit-fs-plugin/fs-plugin.wit):

- A plugin exports `wasi:filesystem/types@0.2.12` and `eryx:fs-plugin/plugin`:
  `mount(config, read-only) -> descriptor` (the root), `commit() -> outcome`,
  and `append`, which `wasi:filesystem`'s append stream needs as one step.
- It imports `eryx:fs-plugin/objects` (`put-many`, `get-many`, `prefetch`),
  the wall clock, and the `wasi:io` types the filesystem interface refers
  to. Nothing else is offered: a plugin that imports more is refused when
  it is compiled.
- The host computes every object's key (SHA-256) when it is stored and
  checks every object against its key when it comes back, so a plugin can't
  store one object under another's name, and a store or cache that returns
  other bytes is found out.

## The host side

- `eryx_vfs::FsPlugin::new(bytes)` compiles a plugin and checks its world.
- `eryx_vfs::PluginMount::mount(&plugin, PluginObjects::new(store), config,
  options)` starts one instance in a store of its own (memory limit, a time
  limit per call) and mounts `config`. `commit()` ends it and returns the
  plugin's outcome; dropping or `abandon()`ing it leaves nothing. A
  read-only mount refuses writes at the router and commits nothing.
- `eryx::VolumeMount::plugin(path, mount)` mounts it in a sandbox.
- Every call into the plugin is carried to its end whatever becomes of its
  caller: it runs where it is first polled, and on a task of its own if it
  can't finish there. A stream owns the call it has in flight, so a dropped
  `ready` holds up nothing and the next one waits for the same call. This
  needs no change to `VfsStorage`.
- Streams are built over the plugin's positional `read`, `write` and
  `append`; WASI 0.3 guests (the shell) get them through the hybrid VFS's
  p3 adapters like any other descriptor.

Objects are kept in `eryx_disk`'s object stores (memory, a directory,
signed URLs, S3), with its cache. Those are generic; the disk logic in
`eryx-disk` is not used.

## The server

`eryx-server --fs-plugin NAME=PATH` (repeatable) offers plugins by name.
A request's `plugin_mounts` each name a plugin, a path, the config, whether
it is read-only, and where its objects are: the same stores as a disk's,
and for signed URLs the same `DiskUrlRequest`s, with the mount's path as
`disk`. The result's `plugin_mounts` carry each mount's outcome, unread.
`CAPABILITY_FS_PLUGINS` says a server has plugins.

## The disk plugin

[`crates/eryx-disk-plugin`](../crates/eryx-disk-plugin) (`mise run
build-disk-plugin`) is `eryx-diskfs` with the disk itself inside the plugin
too: the chunk map, staging, read-ahead and the hot list, and the paged
manifest in the byte format `eryx-disk` documents, so tools that read
manifests (garbage collection) need no change.

Its config is JSON: `{"root": "<hex>" | null, "geometry": {...}, "hot":
[...], ...}` (all optional; `{}` is a new disk), and its outcome is
`{"root": "<hex>" | null, "base": ..., "hot": [...], "stats": {...}}`, a
`null` root meaning nothing changed. See `src/config.rs`.

## Compared with `GuestFsStorage`

| | `GuestFsStorage` + `eryx-disk` | plugin mount + disk plugin |
| --- | --- | --- |
| What the sandbox's calls reach | a `VfsStorage`, by path | the plugin's descriptors |
| Host path handling | normalizes, tracks unlinked files, hashes inode numbers | none |
| Symbolic and hard links | not reachable | work |
| Interface | `eryx:guest-fs/filesystem` | plain `wasi:filesystem` |
| Disk logic (versions, staging, read-ahead) | host, `eryx-disk` | plugin |
| `VfsStorage::runs_to_completion` | needed | not used |
| Server | `ExecuteRequest.disks`, disk-specific | `ExecuteRequest.plugin_mounts`, any plugin |

## What is not built

- Garbage collection, as for disks.
- A cache for plugin mounts in the server (`PluginObjects::with_cache` is
  there; the server doesn't set it yet), and plugin-mount metrics.
- Prefetched objects are bounded by count (64), not bytes.
- Only one plugin instance per mount, behind a lock: operations on a mount
  run one at a time, as they do on a disk.
- Plugins outside this repository. The point is that they can be: the
  disk plugin could move to its own repository, and a plugin can be
  written in any language that builds components.
