# gRPC Server

Eryx can run as a standalone **gRPC server** (`eryx-server`) that executes Python in a sandbox on behalf of remote clients. A pool of warm sandboxes is shared across requests, and a single bidirectional streaming RPC carries everything a request needs: [callbacks](./callbacks.md), real-time [output streaming](./output-streaming.md), execution tracing, [secrets](./secrets.md), [networking](./networking.md), [session state](./sessions.md), the structured result value, and [callback replay & suspension](./callback-replay.md).

It's the backend for hosted, multi-tenant deployments where sandbox execution runs as a remote service. If you only need to embed the sandbox in a single process, use the [Rust API](../api/rust.md) directly; if you want a tool for an AI assistant over stdio, see the [MCP Server](./mcp-server.md). The gRPC server is for remote, multi-tenant, networked execution.

> The protobuf service definition is the source of truth for the API: [`crates/eryx-server/proto/eryx/v1/eryx.proto`](https://github.com/eryx-org/eryx/blob/main/crates/eryx-server/proto/eryx/v1/eryx.proto). The fields and messages described below are documented inline there.

## Running the server

The easiest way to run the server is the published Docker image, [`sd2k/eryx-server`](https://hub.docker.com/r/sd2k/eryx-server):

```bash
docker run -p 50051:50051 sd2k/eryx-server
```

The plain tags (`latest`, `X.Y.Z`, `X.Y`) are the image with every guest language: Python, JavaScript and shell. For a smaller Python-only image, add `-python` to any tag (`latest-python`, `X.Y.Z-python`); a request for another language then fails with `INVALID_ARGUMENT`.

The image sets `ENTRYPOINT ["eryx-server"]` and listens on `[::]:50051` (metrics on `9090`); it's built from `crates/eryx-server/Dockerfile`. It runs as the unprivileged user `eryx` (UID/GID `10001`), so it works under Kubernetes' `runAsNonRoot`. The embedded runtime and stdlib are extracted at startup to `$XDG_CACHE_HOME/eryx` or `~/.cache/eryx`, falling back to `$TMPDIR/eryx-<uid>` when those can't be created. With a read-only root filesystem, mount a writable `/tmp` (or set `XDG_CACHE_HOME` to a writable directory).

The image also has the `eryx-precompile` of the same build at `/usr/local/bin/eryx-precompile`. A `.cwasm` only loads in the eryx and wasmtime that compiled it, so an image built `FROM` this one, with packages preinitialized (`eryx-precompile compile --preinit --site-packages ...`) or commands precompiled, can use it and needs no release download. That works for the images built from `main` too (tagged `main` and with the commit's short hash), which have no release.

To build from source instead, the server is the `eryx-server` binary in the `eryx-server` crate. Build it with the `embedded` and `preinit` features so the runtime and stdlib are baked in:

```bash
cargo build --release -p eryx-server --features eryx/embedded,eryx/preinit
./target/release/eryx-server
```

To serve [disks](#disks), the server also needs their filesystem, a small WebAssembly component built from `crates/eryx-guest-fs`. `mise run build-fs-guest` builds it to `crates/eryx-runtime/disk-fs.wasm`, where the server's build finds and embeds it; a server built without it says so in a build warning, and serves disks only when given the component with `--disk-fs`. The published image has it built in.

Every flag also has an environment variable, so the server is easy to configure in a container:

| Flag | Env var | Default | Description |
|------|---------|---------|-------------|
| `--listen-addr` | `ERYX_LISTEN_ADDR` | `[::1]:50051` | Address the gRPC service binds to. |
| `--pool-max-size` | `ERYX_POOL_MAX_SIZE` | `10` | Maximum sandboxes in the pool. |
| `--pool-min-idle` | `ERYX_POOL_MIN_IDLE` | `1` | Idle sandboxes kept warm for low-latency acquisition. |
| `--pool-acquire-timeout-secs` | `ERYX_POOL_ACQUIRE_TIMEOUT_SECS` | `30` | How long a request waits for a free sandbox before failing with `UNAVAILABLE`. |
| `--pool-idle-timeout-secs` | `ERYX_POOL_IDLE_TIMEOUT_SECS` | `300` | How long a sandbox beyond `--pool-min-idle` may sit idle before it is evicted. |
| `--max-total-memory-bytes` | `ERYX_MAX_TOTAL_MEMORY_BYTES` | unset | The most memory every sandbox in the server may hold together. See [Memory budget](#memory-budget). |
| `--max-message-size` | `ERYX_MAX_MESSAGE_SIZE` | `33554432` (32 MiB) | Largest gRPC message accepted or sent, in bytes. Clients must raise their own limits to match. |
| `--max-concurrent-streams` | `ERYX_MAX_CONCURRENT_STREAMS` | `200` | Concurrent RPCs per client connection. Further RPCs on that connection wait for a free stream. |
| `--http2-keepalive-interval-secs` | `ERYX_HTTP2_KEEPALIVE_INTERVAL_SECS` | `60` | Interval between HTTP/2 keepalive pings to each client; `0` disables them. |
| `--http2-keepalive-timeout-secs` | `ERYX_HTTP2_KEEPALIVE_TIMEOUT_SECS` | `20` | How long to wait for a ping acknowledgement before closing the connection. |
| `--max-connection-age-secs` | `ERYX_MAX_CONNECTION_AGE_SECS` | `300` | Seconds a client connection may stay open before the server asks the client to reconnect (HTTP/2 GOAWAY); `0` never does. Calls in flight on it finish as usual, and new ones go to a new connection. Clients that balance across servers, such as gRPC's `round_robin` over a headless Service, then pick up servers started after they connected. |
| `--orca` | `ERYX_ORCA_ENABLED` | `true` | Serve [ORCA load reports](#load-reports-for-client-balancing) so clients can send fewer calls to a server whose pool is full. `--orca=false` turns them off. |
| `--metrics-addr` | `ERYX_METRICS_ADDR` | `0.0.0.0:9090` | Address of the Prometheus `/metrics` endpoint. |
| `--metrics-callback-name` | `ERYX_METRICS_CALLBACK_NAMES` | *(none)* | A callback name the [callback metrics](#observability) label by name; others are counted as `other`, since clients declare callbacks and their names aren't a bounded set. Repeat for more; comma-separated in the environment. |
| `--metrics-native-histograms` | `ERYX_METRICS_NATIVE_HISTOGRAMS` | `false` | Serve the [histograms](#observability) as native Prometheus histograms, for scrapers that ask for protobuf. They replace the classic histograms, which text-format scrapers then no longer get. |
| `--runtime-cwasm` | `ERYX_RUNTIME_CWASM` | *(embedded)* | Path to a [pre-compiled runtime](./precompile.md) (e.g. with numpy/polars baked in). |
| `--stdlib` | `ERYX_STDLIB` | *(embedded)* | Python stdlib directory; only used with `--runtime-cwasm`. |
| `--site-packages` | `ERYX_SITE_PACKAGES` | *(none)* | The site-packages directory `--runtime-cwasm` was pre-initialized with (`eryx-precompile compile --preinit --site-packages DIR`), mounted at `/site-packages` for Python and `--shell-python`. Needed for any module a package imports after pre-initialization (e.g. pandas' `describe()` imports `numpy.rec`); only used with `--runtime-cwasm`. |
| `--environments` | `ERYX_ENVIRONMENTS` | *(none)* | Directory of [environments](#environments), one per subdirectory, that requests mount by name. |
| `--journal-signing-key` | `ERYX_JOURNAL_SIGNING_KEY` | *(random)* | Hex-encoded 32-byte HMAC key for signing replay journals. Prefer the env var, which keeps the key out of the process list. See [Journal signing](#journal-signing-and-the-trust-boundary). |
| `--journal-ttl-secs` | `ERYX_JOURNAL_TTL_SECS` | `604800` (7 days) | How long a signed journal can be replayed. |
| `--max-execution-timeout-ms` | `ERYX_MAX_EXECUTION_TIMEOUT_MS` | `300000` | Ceiling on `resource_limits.execution_timeout_ms`. |
| `--max-callback-timeout-ms` | `ERYX_MAX_CALLBACK_TIMEOUT_MS` | `300000` | Ceiling on `resource_limits.callback_timeout_ms`. |
| `--max-memory-bytes` | `ERYX_MAX_MEMORY_BYTES` | `536870912` (512 MiB) | Ceiling on `resource_limits.max_memory_bytes`. |
| `--max-fuel` | `ERYX_MAX_FUEL` | *(none)* | Optional ceiling on `resource_limits.max_fuel`; when set, also the budget for requests that set none. Without it fuel is unlimited and the execution timeout is the CPU bound. |
| `--max-callback-invocations` | `ERYX_MAX_CALLBACK_INVOCATIONS` | `10000` | Ceiling on `resource_limits.max_callback_invocations`. |
| `--max-connections` | `ERYX_MAX_CONNECTIONS` | `100` | Ceiling on `network_config.max_connections`. |
| `--max-io-timeout-ms` | `ERYX_MAX_IO_TIMEOUT_MS` | `300000` | Ceiling on `network_config.io_timeout_ms` and `connect_timeout_ms`. |
| `--max-output-bytes` | `ERYX_MAX_OUTPUT_BYTES` | `16777216` (16 MiB) | Most stdout plus stderr bytes kept and streamed per execution, at most 16 MiB. See [Output cap](#output-cap). |
| `--max-open-host-files` | `ERYX_MAX_OPEN_HOST_FILES` | `256` | Most host files (stdlib and site-packages) one execution may hold open; opens past it fail with `EDQUOT`. Not settable per request. |
| `--max-open-host-files-total` | `ERYX_MAX_OPEN_HOST_FILES_TOTAL` | *(half the soft `RLIMIT_NOFILE`, at least 256)* | Most host files all executions in the server may hold open together. |
| `--mount-root` | `ERYX_MOUNT_ROOTS` (`,`-separated) | `/mnt/` | Where [mounts](#mounts) may go. A root with a trailing slash, like `/mnt/`, takes mounts below it (`/mnt/repo`, not `/mnt`); one without, like `/workspace`, takes a mount at it too. Repeatable, or `,`-separated in the flag too; empty entries are skipped. Startup fails for `/` and for roots at, inside or around what the sandbox needs: `/eryx`, `/data` (the scratch storage of a request with mounts but no `files`), `/python-stdlib`, `/site-packages` (and `/site-packages-N`), `/tmp` and `/etc/ssl/certs`. |
| `--max-mounts` | `ERYX_MAX_MOUNTS` | `8` | Most [mounts](#mounts) one request may have. |
| `--max-mount-ops` | `ERYX_MAX_MOUNT_OPS` | `1000` | Most `FsRequest`s one execution sends its client; past it, the code's file operations on its mounts fail. |
| `--max-mount-transfer-bytes` | `ERYX_MAX_MOUNT_TRANSFER_BYTES` | `268435456` (256 MiB) | Most bytes of `FsResponse`s a client may send one execution. |
| `--max-mount-cache-bytes` | `ERYX_MAX_MOUNT_CACHE_BYTES` | `16777216` (16 MiB) | Most host memory one execution's cache of mounted file data may hold, evicted oldest first. |
| `--max-mount-listing-bytes` | `ERYX_MAX_MOUNT_LISTING_BYTES` | `16777216` (16 MiB) | Most host memory one execution's directory listings may hold, kept for the execution. |
| `--max-mount-dir-entries` | `ERYX_MAX_MOUNT_DIR_ENTRIES` | `10000` | Most entries one directory's listing may have. |
| `--max-mount-write-bytes` | `ERYX_MAX_MOUNT_WRITE_BYTES` | `67108864` (64 MiB) | Most host memory one execution's changes to its [writable mounts](#writable-mounts) may hold, all together; past it, writes fail with `ENOSPC`. A mount's `max_write_bytes` can lower it for that mount. |
| `--max-mount-access-entries` | `ERYX_MAX_MOUNT_ACCESS_ENTRIES` | `10000` | Most paths one execution [reports as used](#reporting-what-the-code-used) on its mounts, all together; past it, the report is marked truncated. |
| `--disk-fs` | `ERYX_DISK_FS` | *(built in)* | The [disk](#disks) filesystem to serve disks with: the component `mise run build-fs-guest` builds. It replaces the one built into the server (the published image has one). A server with neither refuses requests with disks. |
| `--max-disks` | `ERYX_MAX_DISKS` | `4` | Most [disks](#disks) one request may have; `0` refuses them all. |
| `--max-disk-bytes` | `ERYX_MAX_DISK_BYTES` | `1099511627776` (1 TiB) | The largest disk a request may make or open: what it can hold, not what it does. A disk also has at most 1,048,576 chunks, whatever their size. |
| `--disk-default-bytes` | `ERYX_DISK_DEFAULT_BYTES` | `68719476736` (64 GiB) | The size of a new disk whose request names none. |
| `--max-disk-memory-bytes` | `ERYX_MAX_DISK_MEMORY_BYTES` | `536870912` (512 MiB) | Most host memory the filesystem of one mounted disk may use, on top of the execution's own memory. Its caches hold up to 112 MiB, and a clone of 25,000 files took 71 MiB; one that needs more than it may have stops, and the run's changes to that disk are lost. |
| `--disk-pack-cache-bytes` | `ERYX_DISK_PACK_CACHE_BYTES` | `33554432` (32 MiB) | Most of `--max-disk-memory-bytes` one mounted disk keeps of the file data it decoded, for reads that come back to it; it must be less than `--max-disk-memory-bytes`. A run that reads more of a disk than this in no order decodes the same chunks again: raise it for such runs, at up to that much more memory a mounted disk. |
| `--disk-stage-bytes` | `ERYX_DISK_STAGE_BYTES` | `67108864` (64 MiB) | Most host memory one mounted disk holds of what the code wrote before the oldest of it is stored. |
| `--disk-timeout-ms` | `ERYX_DISK_TIMEOUT_MS` | `300000` | Longest a request's disks may take to open before its code starts, and to store their changes after it finishes: each on top of the execution timeout. |
| `--disk-cache-dir` | `ERYX_DISK_CACHE_DIR` | *(none)* | Directory to keep disks' chunks in between runs, for requests that give a `cache_key`. It holds tenants' file data (compressed, not encrypted), kept apart by key, and can be deleted at any time. Without it nothing of a disk stays on the server once its run ends. |
| `--disk-cache-bytes` | `ERYX_DISK_CACHE_BYTES` | `4294967296` (4 GiB) | Most bytes `--disk-cache-dir` may hold, all disks together; the least recently used chunks go first. |
| `--disk-store-dir` | `ERYX_DISK_STORE_DIR` | *(none)* | Directory to keep disks themselves in, for requests whose disk has a `server` store. For a server that runs alone; without it such requests are refused. |
| `--disk-store-plugin` | `ERYX_DISK_STORE_PLUGIN` | *(none; the image: `s3`, `gcs` and `azure` in `/usr/local/lib/eryx/store-plugins`)* | A [store plugin](#store-plugins), as `KIND=PATH`, for requests whose disk has a `plugin` store of that kind. Repeat for more kinds; in the environment, separate them with commas. |
| `--disk-store-plugin-hosts` | `ERYX_DISK_STORE_PLUGIN_HOSTS` | *(any host; the image: `s3=*.amazonaws.com;gcs=storage.googleapis.com;azure=*.blob.core.windows.net`)* | The hosts a store plugin may reach, as `KIND=HOST[,HOST...]`: a name, or `*.` and a suffix (`s3=*.amazonaws.com`). Repeat for more kinds; in the environment, separate them with semicolons. Set it for a store other than its cloud's, such as one that speaks S3's protocol. |
| `--disk-store-plugin-networks` | `ERYX_DISK_STORE_PLUGIN_NETWORKS` | *(none)* | Networks a store plugin may reach although they aren't public (comma-separated CIDRs), such as a store on a private network. Otherwise its requests go only to public addresses, as a request's network does by default: the server checks every address a store's host resolves to. |
| `--allow-plaintext-secrets` | `ERYX_ALLOW_PLAINTEXT_SECRETS` | *(off)* | Let requests set `network_config.allow_plaintext_secrets`, which sends real secret values over unencrypted connections. Off by default: such requests are rejected with `INVALID_ARGUMENT`, so secrets are only substituted over TLS. See [Plain HTTP](./secrets.md#plain-http). |
| `--egress-proxy` | `ERYX_EGRESS_PROXY` | *(off)* | Send every request's network through this HTTP proxy (`http://host:port` or `https://host:port`), which decides what it may reach: see [Egress through a proxy](#egress-through-a-proxy). Not with `--shell-command-tunnels`. |
| `--egress-proxy-ca` | `ERYX_EGRESS_PROXY_CA` | *(none)* | PEM CA certificates to trust for an `https://` `--egress-proxy`, besides the system roots. |
| `--shell-command` | `ERYX_SHELL_COMMANDS` (`;`-separated) | *(none)* | A shell command, `NAME[,NAME...]=PATH[@sha256:<hex>]`: a `.wasm` or `.cwasm` file, the `.wasm` optionally pinned to its digest. Repeatable; empty entries and an empty variable mean none. See [Commands from a registry](#commands-from-a-registry) and [External Commands](./sandboxes.md#external-commands). |
| `--shell-command-tunnels` | `ERYX_SHELL_COMMAND_TUNNELS` (`,`-separated) | *(none)* | Let a `--shell-command` name open blind `CONNECT` tunnels through the child proxy (no secret substitution, no HTTP rules). A request can turn it off (`commands`), not on. |
| `--shell-command-spawn` | `ERYX_SHELL_COMMAND_SPAWN` (`,`-separated) | *(none)* | Let a `--shell-command` name run commands itself, as git runs `git`. A request can turn it off (`commands`), not on. |
| `--shell-command-mount` | `ERYX_SHELL_COMMAND_MOUNTS` (`;`-separated) | *(none)* | `NAME[,NAME...]=HOST:GUEST[:ro]`: mount host directory `HOST` read-only at `GUEST` for those `--shell-command` names and the commands they spawn, not for the shell or other commands. Refer to [Command mounts](#command-mounts). |
| `--max-child-host-bytes` | `ERYX_MAX_CHILD_HOST_BYTES` | `67108864` (64 MiB) | Ceiling on `resource_limits.max_child_host_bytes`, and the value for requests that set none: the host memory a shell execution's commands' arguments and environments may hold at once. |
| `--max-child-memory-bytes` | `ERYX_MAX_CHILD_MEMORY_BYTES` | `268435456` (256 MiB) | Ceiling on `resource_limits.max_child_memory_bytes`, and the value for requests that set none: the memory a shell execution's running commands may hold together, on top of `--max-memory-bytes`. Raising it raises the host memory one execution can use. |
| `--max-child-spawn-wait-secs` | `ERYX_MAX_CHILD_SPAWN_WAIT_SECS` | `30` | How long a shell execution's command may wait for room, a place among its 64 running commands or memory in its pool, before it's refused, so `&` and `xargs -P` fan-outs slow down rather than fail. `0` refuses at once. |
| `--tls-cert` | `ERYX_TLS_CERT` | *(off)* | PEM certificate chain; enables TLS. Requires `--tls-key`. |
| `--tls-key` | `ERYX_TLS_KEY` | *(off)* | PEM private key for `--tls-cert`. |
| `--tls-client-ca` | `ERYX_TLS_CLIENT_CA` | *(off)* | PEM CA bundle to verify client certs; enables mutual TLS. See [Transport security](#transport-security-tls--mtls). |

### Commands from a registry

eryx-server doesn't fetch commands: it loads `--shell-command` files. To run commands published to an OCI registry (such as `ghcr.io/eryx-org/commands/eryx/rg`), fetch them into a volume first, for example in an init container, and pin each one to its digest:

```yaml
# Kubernetes: fetch the commands into a shared volume before the server starts.
initContainers:
  - name: commands
    image: <an image with wkg or oras>
    command: ["wkg", "oci", "pull", "ghcr.io/eryx-org/commands/eryx/rg:15.1.0-r.2", "-o", "/commands/rg.wasm"]
    volumeMounts: [{ name: commands, mountPath: /commands }]
containers:
  - name: eryx-server
    env:
      - name: ERYX_SHELL_COMMANDS
        value: "rg=/commands/rg.wasm@sha256:<hex>"
    volumeMounts: [{ name: commands, mountPath: /commands, readOnly: true }]
```

- **Fetching:** [Commands from a Registry](./precompile.md#commands-from-a-registry) shows the wkg and oras commands. For a private registry, give the init container credentials the way those tools take them, such as `docker login` or a mounted Docker config. For ghcr.io, that's a token with `read:packages`.
- **The pin:** `@sha256:<hex>` is the digest of the `.wasm` itself. That's the manifest's layer digest, which eryx-recipes' `commands.lock` records. It isn't the manifest digest.
- **At startup:** a pinned file that doesn't match fails startup, naming the flag. The command is then checked (a command importing what the shell doesn't provide is refused) and compiled once into eryx's cache directory (`commands/` under the first usable of `$XDG_CACHE_HOME/eryx`, the platform cache directory (`~/.cache/eryx` on Linux) and `$TMPDIR/eryx-<uid>`), so a later start with the same file skips compiling.
- **The cache directory** should be writable and private to the server's user, so pinned commands compile once; mount it as a volume to keep them across restarts. A read-only root filesystem with a writable `/tmp` still caches, in `$TMPDIR/eryx-<uid>`. Only when none of those directories is usable does the server log a warning and compile each pinned command in memory at every start. A wrong pin or a command the shell can't run still stops startup.
- **Pins and `.cwasm`:** only a `.wasm` can be pinned. A `.cwasm` is native code and is trusted as a whole, like `--runtime-cwasm`.

### Shell requests

A request with `language = LANGUAGE_SHELL` runs a shell script against the server's commands: the embedded coreutils, unless `--no-shell-embedded-commands` is set, any `--shell-command`s, `python`/`python3` with `--shell-python` (from the server's Python runtime: `--runtime-cwasm`, `--stdlib` and `--site-packages`, or the embedded one), and `node`/`js` with `--shell-node` (the embedded JavaScript runtime).
- **Which commands:** `allowed_commands` narrows a request to some of them.
- **Per command:** `commands` narrows what each one gets: a narrower network for its children, or no tunnels or spawning. A server older than this field ignores it, as proto3 does any unknown field, so a client can only count on `no_tunnels`, `no_spawn` or a narrower network being enforced by a server new enough to know `commands`.
- **Network:** commands only reach it through `network_config.child_network`. There's none without it.
- **Limits:** `resource_limits.max_child_host_bytes` bounds their arguments and environments, under `--max-child-host-bytes`, and `resource_limits.max_child_memory_bytes` the memory they hold together, under `--max-child-memory-bytes`. That is one pool per execution, shared by every running command, including those a command spawns; there's no per-command limit, so one command can use all of it. A running command keeps the memory it has grown to until it exits, so a command that spawns another while it runs needs room for both.
- **Results:** `ExecuteResult.exit_code` is the script's exit status. Trace events report each command as `process_start` and `process_end`, with `pid` and `exit_code`; a command spawned by another command carries its spawner's pid as `ppid`.
- **Sessions:** `persist_state` and `state_snapshot` carry the shell's variables and functions across requests, as for the other guests.

### Command mounts

`--shell-command-mount NAME[,NAME...]=HOST:GUEST[:ro]` (`ERYX_SHELL_COMMAND_MOUNTS`, entries separated by `;`) gives some commands a host directory that nothing else in the execution sees, such as a dependency tree baked into the server's image for a build command.
- **Who sees it:** the named commands, and any command they spawn (`--shell-command-spawn`). Name a command too if the shell runs it directly as well as through another. The shell itself and other commands don't see it.
- **Read-only:** always. `:ro` is optional, and any other mode fails startup.
- **At startup:** each name must be a `--shell-command`, `HOST` and `GUEST` must be absolute paths without `.`, `..`, empty parts or a trailing `/`, neither can be `/`, a command can't have two mounts at one `GUEST`, and `HOST` must be a directory. Anything else fails startup, naming the entry.
- **Symlinks:** a relative link inside the directory is followed if it stays inside. An absolute link, even to a file inside, and one that climbs out, are refused. A tree with absolute links, as some package managers make, needs them rewritten to relative ones first.
- **Limits:** the server reads the directory itself, so the `--max-mount-*` limits on a request's client-served `mounts` don't apply to it. `--max-open-host-files` does: it counts the files open at once, not in total.

### Environments

`--environments <dir>` (`ERYX_ENVIRONMENTS`) serves the [environments](./environments.md) in `dir`, one per subdirectory, each packed with `eryx-precompile env pack`. A request mounts one read-only by its manifest name, in `ExecuteRequest.environment`, and imports its packages.

```sh
eryx-precompile env pack ./tools --name tools --out envs/tools
eryx-server --environments envs
```

- **At startup:** each environment is loaded and its content hash checked. One that fails to load, one with an empty name, two with the same name, or one for a language the server doesn't serve (not in `--languages`, or built without its cargo feature) stops the server. Symlinks to environments are followed, and entries starting with `.` are skipped, so a mounted volume works.
- **Requests:** an empty `environment` mounts none. A name the server doesn't have, or an environment for another language than the request's, is `INVALID_ARGUMENT`.
- **Pools:** each environment gets its own sandbox pool, sized by the pool flags like a language's and created on its first request. The pool metrics have an `environment` label, empty for the languages' own pools.
- **Replay:** a callback journal is bound to the environment it was recorded under, by name and content hash, so repacking an environment (even under the same name) invalidates the journals recorded with the old one.

### Request limits

Each request sets its own limits in `resource_limits` (and, for networking, `network_config`). A zero field takes the default documented in the proto (30 s execution timeout, 10 s callback timeout, 128 MiB memory, 1000 callback invocations, unlimited fuel). The `--max-*` flags cap what a request can ask for: **a value above its ceiling is clamped down to it, not rejected**, so clients written for a more generous server keep working. Every ceiling must be greater than zero; the server refuses to start otherwise. The memory limit is enforced on the guest, so an allocation past it raises `MemoryError` inside Python.

Fuel is optional. Without `--max-fuel`, requests that set no `max_fuel` run with unlimited fuel, and the execution timeout (capped by `--max-execution-timeout-ms`) is what bounds CPU use. There is no fuel value that suits every workload, so set `--max-fuel` only if you need instruction-level bounds.

### Health checks

The server implements the standard [`grpc.health.v1.Health`](https://github.com/grpc/grpc/blob/master/doc/health-checking.md) service. Both the overall status (service `""`) and `eryx.v1.Eryx` report `SERVING` once the sandbox pool is warm, so Kubernetes' built-in gRPC probes or `grpc_health_probe` work directly:

```yaml
readinessProbe:
  grpc:
    port: 50051
```

During shutdown the listener closes, so new probes fail to connect.

### Memory budget

Without `--max-total-memory-bytes`, the only bound on a server's memory is `--pool-max-size` times what one execution may hold: `--max-memory-bytes` for its guest, plus `--max-child-memory-bytes` for a shell execution's commands. A pool sized for that worst case is small. Most of the time almost all of it sits unused, and an execution waiting on a `sleep` or a socket still holds one of the few slots.

With a budget set, the server counts what its sandboxes actually hold, and `--pool-max-size` only bounds how many executions run at once:

- **What's counted:** each execution's store from the moment it's instantiated (warm ones included), as a fixed 5 MiB for its stack and instance metadata plus its linear memory and tables, and each command a shell execution runs, as its own child memory pool charges it. Memory is given back when the store or command ends, because linear memory never shrinks.
- **Waiting for room:** a new execution reserves what an execution's store has started with, and waits up to `--pool-acquire-timeout-secs` for room. If none comes, it fails with `FAILURE_KIND_SANDBOX_ERROR`. A command a script spawns reserves what that command's recent runs peaked at (see [Resource limits](resource-limits.md)) and waits up to `--max-child-spawn-wait-secs`, as it does for room in its own pool. A refused command's stderr says how much of the server's memory is in use.
- **No waiting once running:** a guest or command that's already running and can't grow gets an ordinary out-of-memory error at once. It could otherwise wait on memory only its own exit gives back.
- **Limits:** a command's first run after the server starts has no history, so it reserves only what it needs to start. If memory runs short, its growth is refused rather than waited for. Waiting starts aren't served in order: running sandboxes that grow take freed memory first, so under sustained pressure a new execution can time out.

The `eryx_memory_budget_used_bytes`, `eryx_memory_budget_limit_bytes` and `eryx_memory_budget_store_start_bytes` gauges show it, and [load reports](#load-reports-for-client-balancing) include it.

### Load reports for client balancing

Clients that spread calls over several servers with gRPC's `round_robin` can't see how busy each one is. A call that lands on a server whose pool is full waits `--pool-acquire-timeout-secs`, then fails with `UNAVAILABLE`, even while other servers sit idle. To avoid that, the server reports its load over [ORCA](https://github.com/grpc/proposal/blob/master/A51-custom-backend-metrics.md): the out-of-band `xds.service.orca.v3.OpenRcaService/StreamCoreMetrics` stream, on the gRPC port. gRPC's `weighted_round_robin` balancer reads these reports.

Each report carries:

| Field | Value |
|-------|-------|
| `application_utilization` | The busiest pool, as `(in_use + 1) / (max_size + 1)`. `1.0` means a new call to that pool waits for a sandbox. It doesn't go above 1.0 however many calls are already waiting. The `+ 1` keeps an idle server above 0, because grpc-go ignores reports with a utilization of 0: an idle server would otherwise get the average weight, not the highest. With a [memory budget](#memory-budget), the budget counts as a pool too, as `(used + store_start) / limit`, where `store_start` is what a new execution reserves. `1.0` then means a new call waits for memory, and this can go above 1.0. |
| `utilization` | Each pool created so far, as `in_use / max_size`, keyed `python`, `javascript`, `shell` or `env:<name>` for an [environment](#environments)'s pool, and `memory`, the share of the [memory budget](#memory-budget) in use, if there is one. A pool for a language or environment nobody has asked for yet isn't listed. |
| `rps_fractional` | Always `1`, so a server's weight depends only on its free capacity (see below). |
| `eps` | The share of `Execute` calls, over the last 30 s of the stream, that got no sandbox (`UNAVAILABLE`) because the pool timed out or couldn't be created. |
| `named_metrics` | `rps` and `eps`: `Execute` calls per second that asked for a sandbox, and those that got none, over the same window. Requests refused as invalid aren't counted. |

Reports come at the `report_interval` the client asks for, but at most once a second. A stream ends with `UNAVAILABLE` when the server starts draining, so the drain doesn't wait on it, and after `--max-connection-age-secs`. grpc-go opens a new stream right away. The age counts from when the stream opened, so a connection the server has asked the client to leave can stay open for up to one more age while it drains the stream. New calls already go to the new connection.

`weighted_round_robin` weights a server by one number, `application_utilization`, which is why that number is the busiest pool rather than a particular one. `python3` and `node` in a shell script run inside the shell's sandbox, so a shell call only holds a slot in the shell pool. The balancer picks a server before it sees the request, so it can't route by pool. A server whose JavaScript pool is full gets fewer calls of every kind, even for the Python pool. To route by pool, a client needs its own balancer that reads `utilization` (grpc-go: `orca.RegisterOOBListener`), and must say in the call's metadata which pool the call needs.

A grpc-go client turns this on with a service config such as:

```json
{"loadBalancingConfig": [{"weighted_round_robin": {
  "enableOobLoadReport": true,
  "oobReportingPeriod": "2s",
  "blackoutPeriod": "5s",
  "weightExpirationPeriod": "60s",
  "errorUtilizationPenalty": 1.0
}}]}
```

Durations are protobuf JSON, in seconds: grpc-go rejects `"1m"`. The client must also register the balancer, with a blank import of `google.golang.org/grpc/balancer/weightedroundrobin`. `weighted_round_robin` weights a server by `rps_fractional / (utilization + eps / rps_fractional × errorUtilizationPenalty)`. A server takes only a few long `Execute` calls a minute, so a measured call rate would be mostly noise, and grpc-go drops reports whose rate is 0. With `rps_fractional` at 1, the weight is `1 / (application_utilization + error ratio × penalty)`. With `max_size` 2, an idle server gets three times the calls of a full one, and a full server whose calls all fail gets half as many as a full one whose calls don't. A server that sends no reports, because it is older or runs with `--orca=false`, gets the average weight, so mixing versions works.

Reports lag by up to the reporting period, so a call can still land on a full pool. Pair this with a short `--pool-acquire-timeout-secs` for interactive pools. A client can also retry an `Execute` that failed with `UNAVAILABLE` before the server sent anything, since nothing ran.

### Shutdown

On Unix, SIGTERM or SIGINT stops the gRPC listener and drains existing RPCs before the process exits. Active Python execution and callback replies can finish over their existing streams. Ctrl-C also initiates shutdown on other platforms.

Set the container or pod termination grace period to cover the request's execution and callback deadlines, any pre-stop delay, and telemetry shutdown. The server does not impose an additional drain timeout. A forced kill or client disconnection can still interrupt execution; draining does not make an uncommitted result recoverable or permit replaying external actions.

## The Execute RPC

The service exposes a single method:

```protobuf
service Eryx {
  rpc Execute(stream ClientMessage) returns (stream ServerMessage);
}
```

It is **bidirectional streaming**. A `ClientMessage` is an `ExecuteRequest`, a `CallbackResponse` or an `FsResponse`; a `ServerMessage` is a `CallbackRequest`, `OutputEvent`, `TraceEvent`, `FsRequest` or `ExecuteResult`. The protocol for one execution is:

1. The client sends an **`ExecuteRequest`** as the first message. This is the only `ExecuteRequest` on the stream — it configures the entire run.
2. As the script runs, the server streams **`OutputEvent`** messages (stdout/stderr chunks) and, when `enable_tracing` is set, **`TraceEvent`** messages.
3. When the Python code `await`s a declared callback, the server sends a **`CallbackRequest`** carrying a unique `request_id`, the callback `name`, and the JSON-encoded `arguments_json`.
4. The client handles the callback and replies with a **`CallbackResponse`** echoing the same `request_id`. Multiple callbacks can be in flight at once (e.g. from `asyncio.gather`), so responses are matched by `request_id`, not by order.
5. When execution finishes, the server sends a single **`ExecuteResult`** and closes the stream.

With [mounts](#mounts), the server also sends **`FsRequest`** messages as the code uses them, and the client answers each with an **`FsResponse`** carrying its `op_id`.

If the client disconnects, the server cancels the in-flight execution, including CPU-bound code, and returns the sandbox to the pool promptly instead of waiting for timeouts. A client may instead half-close its side of the stream (e.g. grpc-go's `CloseSend()`) and keep reading: execution then runs to completion, but any callback the script awaits after that fails immediately, since no response can arrive, and so does anything that needs the client to answer for a mount or sign a disk's URLs.

### What a server supports

An older server ignores fields it doesn't know without an error, so a client that relies on one checks for it. `GetInfo` returns the server's `version` (for logs) and its `capabilities`: mount access reports (`report_access`), write budgets (`max_write_bytes`), nested listings, header injections, redirect redaction (a credentialed request's redirect elsewhere loses its `Location`), `working_dir`, and [disks](#disks) (which only a server with a disk filesystem reports). A server older than `GetInfo` answers `UNIMPLEMENTED` and supports none of them. `CAPABILITY_EGRESS_PROXY` means it knows `network_config.proxy_authorization` (see [Egress through a proxy](#egress-through-a-proxy)); an older server ignores the field. Every `ExecuteResult` lists the same `capabilities`, from the server that ran the code: behind a load balancer that may not be the one `GetInfo` asked, so check the result before applying a run's changes.

## Configuring a request

`ExecuteRequest` mirrors the sandbox configuration available in the Rust API. Each knob maps to a feature documented elsewhere in this guide:

| Field | Description |
|-------|-------------|
| `code` | The Python source to execute (required). |
| `callbacks` | [Callback](./callbacks.md) declarations (name, description, parameters) that become `async` functions in Python. |
| `resource_limits` | Execution timeout, callback timeout, memory cap, max callback count, [fuel limit](./resource-limits.md), and for the shell `max_child_host_bytes` and `max_child_memory_bytes`. Zero means "use the default". |
| `network_config` | [Networking](./networking.md) policy. **Absent disables networking entirely**; present enables it with the configured host allow/block lists and timeouts. Its `child_network` gives a shell's commands network through a proxy: `MODE_INHERIT` (this policy) or `MODE_NARROW` with `narrow` (only what both allow; `narrow` starts from the defaults, so it must repeat any `allowed_networks`, `internal_hosts` or `blocked_*` overrides children need); absent, they have none. Shell requests only. The request's `max_connections` covers the guest's connections and its children's together. See [External Commands](./sandboxes.md#external-commands). |
| `secrets` | [Secrets](./secrets.md) injected as environment variables with placeholder values; real values are substituted only in HTTP headers to allowed hosts. The shell exports the placeholders to its commands, and only their `child_network` proxy substitutes the real values; commands the server allows tunnels (`--shell-command-tunnels`) send placeholders as they are. With networking on, a secret that has no `allowed_hosts` of its own and no `network_config.allowed_hosts` to fall back on (e.g. under `allow_all_hosts`) is rejected with `INVALID_ARGUMENT`. |
| `network_config.header_injections` | Headers the host adds to every matching request, the guest's own and its commands' (through the child proxy), which the guest never sees: no placeholder, env var or config, code just calls the URL. Each has `headers` (added together, replacing any copy the request had), `http_rules` (the only scope: at least one allow rule; a rule with only `host` covers every request to it; a `deny` rule keeps the headers off what it matches; each allow rule's host an exact name, IP address or `*.` and a name of two labels or more, optionally with `:port`, so not `*` or `*:443`), and optional `strip_headers` (names dropped from every matching request without replacement, such as an identity header the guest mustn't supply); where two set a header in common on one request, the first listed applies and the other doesn't. They go only over TLS the host does, or plain HTTP with `allow_plaintext_secrets`: a request one applies to that can't carry it is refused, as is anything but an HTTP/1.1 request naming its host on a connection to its host and port. Values are masked out of responses and scrubbed from the output. An invalid one (a reserved or repeated header, CR/LF in a value, no allow rule, a bad allow rule host) or one in a narrow `child_network` is `INVALID_ARGUMENT`. See [Credentials](./secrets.md#credentials). |
| `disable_stdout_scrub` / `disable_stderr_scrub` | Turn off placeholder scrubbing on stdout/stderr (scrubbing is **on** by default when secrets or header injections are present). |
| `files` | [Supporting files](./vfs.md) written into the sandbox VFS — `FILE_KIND_MODULE` files go on `sys.path`, `FILE_KIND_DATA` files are readable but not importable. |
| `mounts` | Directories under `/mnt/` that the client serves as the code uses them, read-only unless `writable`. See [Mounts](#mounts). |
| `disks` | Directories under `/mnt/` whose files outlive the run: kept in an object store as chunks the server never reads, and opened again by the next run. See [Disks](#disks). |
| `persist_state` / `state_snapshot` | [Session state](./sessions.md): when `persist_state` is true the server snapshots state into `ExecuteResult.state_snapshot`; supplying `state_snapshot` restores it before execution. |
| `enable_tracing` | Stream `TraceEvent` messages for line/call/return/exception/callback events, and for the shell's child processes (`process_start`/`process_end`, with `pid`, `exit_code`, and `ppid` for a nested child). `context_json` carries a `callback_start`'s arguments and a `process_start`'s `{"args": [...]}`, with secret placeholders replaced by `[REDACTED]`; context counts against the execution's trace budget. |
| `result_variable` / `scrub_result` | Capture a [result variable](./callbacks.md) (default `result`) into `ExecuteResult.result` as JSON. `scrub_result` opts the result into placeholder scrubbing (off by default — the result is a programmatic side channel). |
| `globals` | Data for the script: a JSON object, as a string, whose top-level keys become globals before the code runs (Python and JavaScript; the shell rejects it). See [Globals](#globals). |
| `env` | [Environment variables](./sandboxes.md#environment-variables) for the code, by name: in `os.environ`, `process.env`, or exported in the shell for its commands. See [Environment variables](#environment-variables). |
| `working_dir` | The directory Python or the shell starts in, such as `/mnt/repo`, with `PWD` set to it (empty: `/`). See [Working directory](#working-directory). |
| `callback_journal` | Opt into [callback replay](#callback-replay). See below. |
| `language` / `allowed_commands` | The guest language (unset is Python). For the shell, `allowed_commands` narrows this request to some of the server's commands: unset allows all, set with no names allows none, and other commands exit 127. The shell's `grep` builtin and its nested `sh`/`bash` count as commands; other builtins and callbacks aren't restricted. Setting it for another language is `INVALID_ARGUMENT`. |
| `environment` | The name of one of the server's `--environments` to mount (empty: none). It must be for the request's `language`. |
| `commands` | Shell only: per-command options for this request, by the server's command names (`CommandOptions`). `network` gives that command's children `MODE_NONE`, `MODE_INHERIT` (the request's `child_network`) or `MODE_NARROW` (only what both `narrow` and the request's allow, counted against both's limits); `no_tunnels` and `no_spawn` turn off what the server's `--shell-command-tunnels` and `--shell-command-spawn` grant. A command spawned by another gets its own options, not its caller's, so pair a `MODE_NONE` or `MODE_NARROW` network with `no_spawn` to stop it reaching a command with more network. Options can only take away: a name the server doesn't have, network for a command when `child_network` gives children none, or `commands` on another language is `INVALID_ARGUMENT`. |

### Globals

`globals` hands data to a script without editing its code. Send `{"inputs": [1, 2], "args": {"verbose": true}}` and the script reads `inputs` and `args` as ordinary globals (in JavaScript, properties of `globalThis`). The server parses the JSON in the guest, after its own preamble, so the code is passed through untouched: a Python script can still start with `from __future__ import ...`, leading JavaScript `import`s still work, line numbers in errors match the code, a nested `"__proto__"` key stays data, and big integers keep their exact value in Python.

- Each key must match `[A-Za-z_][A-Za-z0-9_]*`, must not be a keyword of the language, and must not be a name the guest already has (a Python builtin or any `__dunder__`, a JavaScript global such as `fetch` or `process`) or the name a callback is installed under. Those, a value that isn't a JSON object, or `globals` on a shell request are `INVALID_ARGUMENT`. Empty means no globals.
- It isn't scrubbed: printing a global prints its value. Put credentials in `secrets`, not here.
- With `persist_state`, globals are saved in the snapshot like any other variable, and the next request's `globals` overwrite those with the same names. In JavaScript that includes a restored `let`; a restored `const` can't be overwritten, so the execution fails with a `TypeError`.
- It counts towards the server's message size limit like `code`.

### Environment variables

`env` gives the code ordinary configuration, such as `{"GIT_AUTHOR_NAME": "Eryx"}`, in every language: Python's `os.environ`, JavaScript's `process.env`, and exported in the shell, so its commands inherit it.

- Each name must match `[A-Za-z_][A-Za-z0-9_]*` and must not be one the sandbox sets itself (`HOME`, `PATH`, `PWD`, `USER`, `TMPDIR`, `TERM`, `LANG`, `LC_ALL`), one the shell manages (any `BASH*`, `UID`, `RANDOM`, `SHELLOPTS` and the others listed under [Environment variables](./sandboxes.md#environment-variables)) or a secret's name, and a value must not contain a NUL byte; otherwise the request is `INVALID_ARGUMENT`. Quotes and newlines in a value arrive as sent, never as code.
- It isn't scrubbed: printing a variable prints its value. Put credentials in `secrets`, not here.
- With `persist_state`, a request's variables replace restored values of the same names. The shell's snapshot keeps what an earlier request exported, its `env` included, like any other shell variable; Python and JavaScript start each request with only that request's variables.
- A [callback journal](#callback-replay) is bound to the variables it was recorded with.
- It counts towards the server's message size limit like `code`.

### Working directory

`working_dir` starts the code in a directory, so a client that mounts its files at a fixed path doesn't have to begin every script with `cd`: with `working_dir: "/mnt/repo"`, Python's `os.getcwd()` and the shell's `pwd` are `/mnt/repo`, `PWD` is set to it, relative paths such as `open("README.md")` or `mkdir out` resolve there, and the shell's commands start there too. The code is passed through untouched, so line numbers and `from __future__` imports are unaffected.

- It must be absolute with no empty, `.` or `..` components (so no trailing slash, except `/` itself) and no NUL byte; otherwise, or on a JavaScript request, the request is `INVALID_ARGUMENT`. `PWD` still can't be given in `env`: this is the way to set it.
- Whether the directory exists is only known once the run starts, since mounts are served as the code uses them. A directory that doesn't exist, in a mount, a [supporting file](./vfs.md)'s directory or the sandbox's own filesystem, fails the run before the code: `success` is false with `FAILURE_KIND_SCRIPT_FAILED`, and the error or stderr names the directory.
- Empty means `/`, as before. With `persist_state`, the shell otherwise keeps the directory its snapshot was in; a request's `working_dir` replaces it.
- A [callback journal](#callback-replay) is bound to the `working_dir` it was recorded with.
- An older server ignores it, so check for `CAPABILITY_WORKING_DIR` (see [What a server supports](#what-a-server-supports)).

### Mounts

`mounts` gives the code directories the client serves, without uploading them first: `mounts: [{path: "/mnt/repo"}]`. As the code uses one, the server sends `FsRequest`s for it, and the client answers each with an `FsResponse` carrying the request's `op_id`. `mount` is the mount's path, and `path` is relative to it (`""` for the mount itself). The client decides what each path serves, so don't serve files such as `.env` or `.git/config` unless you mean to.

| `FsRequest.op` | Answer with |
|----------------|-------------|
| `stat` | `stat`: an `FsMetadata` (`is_dir`, `size`, `modified` in seconds since the epoch, and an optional opaque `version`, which the server only [reports back](#reporting-what-the-code-used)). |
| `list` | `listing`: the directory's entries, each with its metadata. Put a small file's whole contents in its entry's `content`: the server keeps those up to 64 KiB, so reading a tree of small files costs one round trip per directory, or one in all with [nested listings](#nested-listings). |
| `read` | `data`: up to `len` bytes of the file from `offset`, fewer at its end. |

Any of them can instead be answered with `error`: `FS_ERROR_CODE_NOT_FOUND`, `_NOT_A_DIRECTORY`, `_IS_A_DIRECTORY` and `_PERMISSION_DENIED` reach the code as the matching exception (`FileNotFoundError`, ...), anything else as an `OSError` (EIO). A read's error is always EIO, as the file is already open by then: to refuse a file, refuse its `stat`. Once the code has listed a directory, its listing answers stats of its entries, and a name that isn't in it is not found without asking.

- Mounts are read-only unless `writable` (see below): writing, creating or deleting files in them fails.
- A run reads each thing once: a file changed on the client mid-run may be seen as it was, and reads stop at the size the file had when the code first looked at it. Reads fetch 256 KiB at a time.
- Each mount's path is under one of the server's [`--mount-root`s](#running-the-server), `/mnt/` by default, without `.`, `..`, empty components or a trailing slash. To serve a directory where existing code expects it, such as `/workspace`, start the server with `--mount-root /workspace`.
- Mounts can't overlap, and the [`--max-mount*` flags](#running-the-server) bound each run: how many mounts it may have, how many `FsRequest`s it makes and bytes of `FsResponse`s it's sent (past either, the code's file operations on its mounts fail), and the host memory its file data and listings may hold. Each `FsResponse` must fit in the server's `--max-message-size`.
- They work for every language. They aren't saved with `persist_state`, nor recorded in a [callback journal](#callback-replay): a replayed run asks for them again.
- If the client half-closes or disconnects, file operations waiting for an answer, and any after, fail at once.

### Nested listings

A walk of a mount (`os.walk`, `ls -R`, `cp -r`) lists one directory at a time, and costs a round trip per directory. If listing a subtree is cheap for the client, it can answer a `list` with the subdirectories' listings too: set a directory entry's `listing` to that directory's own complete listing, which can nest again, its entries carrying `content` as at the top. The server keeps every nested listing for the run, so the code's later listing of those directories, and stats and reads of the small files in them, need no request. Leave `listing` unset for a directory you can't send whole: the server asks for it when the code gets there.

- Nested entries count towards `--max-mount-dir-entries` (per directory) and `--max-mount-listing-bytes` (with each nested directory's path and 256 bytes) as if they'd been listed apart, but the whole answer is one request towards `--max-mount-ops`, so a tree with more directories than that can be walked.
- A bad nested listing, such as one with a bad name, one on a file, the same directory nested twice, or one past a limit, fails the whole answer, as a bad top-level listing does.
- A directory the run already has a listing of keeps it: a nested listing of it that comes later, and what's nested in it, is ignored, so the code never sees a directory change mid-run.
- Protobuf decoders limit how deeply messages nest (prost, which the server uses, to 100 messages, two per level), so nest at most 40 levels: the server can't decode a deeper message, and ends the run as if the client had gone.
- A writable mount's changes go over nested listings as over fetched ones.
- Older servers ignore `listing`, and walk as before.
- The server's metrics count what clients nest: `eryx_mount_nested_listing_dirs_total` (`outcome` is `kept`, or `ignored` for a directory the run already had), `eryx_mount_nested_listing_entries_total` (entries in the kept ones), and `eryx_mount_nested_listings_rejected_total` by `reason`: `bad_name`, `bad_content` (inline content that isn't the file's size), `not_a_directory`, `duplicate`, `too_many_entries` or `listing_bytes`.

### Writable mounts

With `writable: true`, the code can change a mount, but the client's files are never written during the run. The server keeps the changes, over the client's files, and once the code finishes it sends them as `FsChange` messages, just before the `ExecuteResult`, whose `fs_changes` counts them. Apply them in the order they come:

| `FsChange.change` | Meaning |
|-------------------|---------|
| `remove` | Remove the file, or the directory (empty by then: removals come deepest first). |
| `mkdir` | Make the directory (parents come first). |
| `write` | Part of the file's whole new contents: chunks of up to 1 MiB in order, the first at `offset` 0, which creates or truncates the file. An empty file is one empty chunk. |

- Changes come for a failed run too, as far as its code got, so check `ExecuteResult.success` before applying them. None come if the run is cancelled or [suspends](#suspension), since a resumed run starts again from the client's files.
- The changes come from the sandboxed code: treat them as untrusted. Resolve each path inside the mount without following symlinks out of it, and think twice before applying writes to files that run code, such as `.git/hooks`, build scripts or `.env`.
- Writing part of a file fetches it whole first; replacing it, or truncating it to nothing (`open(path, 'w')`), doesn't. The changes may hold up to `--max-mount-write-bytes`, all writable mounts together, past which writes fail with `ENOSPC`.
- A mount's `max_write_bytes` gives it a smaller budget, for storage with less room than the server allows, such as a user's remaining quota. Writes past it fail when they're made, as past the server's limit, rather than leaving the client to refuse the changes at the end. It can only lower the server's limit, never raise it, and the run's writable mounts still share `--max-mount-write-bytes`. It's counted the same way: each file's new contents plus its path and 64 bytes for each file and directory made. Reading, deleting a file the client served, and the mount's own directory cost nothing, and deleting what the run wrote gives its space back, so with `max_write_bytes: 0` the code can still read and delete but not write. It's for writable mounts only.
- Renaming a file works. Renaming a directory the client served fails with `EXDEV`, which `shutil.move` and `mv` handle by copying; one the code made itself renames.
- Changes are against what the run saw: a file the client changed mid-run isn't noticed. Times aren't reported. To apply them only if what the code depended on hasn't changed since, have the run report what it used.

### Reporting what the code used

A client that applies a writable mount's changes with optimistic concurrency needs to know what the code depended on, and what it served isn't that: a listing brings every entry's metadata, and often small files' contents, whether the code uses them or not. With `report_access: true` on a mount, the server reports the paths the code used on it, as `FsAccess` messages after the `FsChange`s and before the `ExecuteResult`, whose `fs_accesses` counts them. They come when `FsChange`s would: for a failed run too, not for a cancelled or suspended one. A read-only mount can report too.

Each path comes once, with its strongest use (`path` is relative to `mount`, as in `FsChange`):

| `FsAccess.kind` | The code |
|-----------------|----------|
| `KIND_READ` | Read the file's contents, or part of them. |
| `KIND_LISTED` | Read the directory's entries: their names and kinds. |
| `KIND_STATED` | Used its metadata: a stat or an existence check, including those an open makes, or a program such as `ls` that stats each entry it lists. |
| `KIND_MISSING` | Looked it up and didn't find it, and never saw it exist, or created it (a file, a directory, a rename's target) where the client had nothing, so a run that only creates still reports what it relied on. |

`version` is the `FsMetadata.version` the client sent for the path, as the code saw it: give each file and directory one, such as a content hash or revision, and refuse the changes if any reported path's version is different now, or a `KIND_MISSING` path exists. A directory listed but not stat'd itself, such as the mount, has no version reported.

- Only the code's own use counts, wherever the server answered it from: its cache, a listing's inline `content`, a fetched block. A listing with inline files reports the directory as listed, not its files as read, until the code opens them.
- The server's own lookups don't count: to place the code's writes, copy a file up before a partial write, or check a rename. Nor does what the code reads back from its own writes, or a path after it deleted it: those are in the `FsChange`s.
- Past `--max-mount-access-entries` paths, all mounts together, `ExecuteResult.fs_accesses_truncated` is set and the report is incomplete: treat everything served to the run as used.

### Disks

A mount is a view of the client's files for one run. A disk is a directory of the code's own, which the next run finds as this one left it: a home for an agent, a checkout that stays cloned. `disks: [{path: "/mnt/work", plugin: {kind: "s3", config: ...}}]` makes one; the result's `disks[0].root` names what the run left, and `disks: [{path: "/mnt/work", root: <that root>, plugin: {...}}]` opens it again.

The server keeps a disk as numbered chunks of bytes (1 MiB by default), each an object in a store, named by the SHA-256 of its bytes. It fetches and stores chunks without reading them. The filesystem that makes files of them runs in the sandbox, as a guest of its own beside the code's, and the code's descriptors on a disk are routed to the filesystem's own, so no path or file name from a disk ever reaches the server: everything the server handles is the client's (a mount path, a root, where the objects are) or a hash it computed itself. A version of a disk is the list of its chunks' hashes, stored as objects too, and its `root` is the 32-byte hash that names that list. [`docs/disks.md`](https://github.com/eryx-org/eryx/blob/main/docs/disks.md) has the design.

A run opens one version and may leave another:

- Files are fetched as the code reads them: opening a disk fetches its list of chunks, not its files. The [working tree of an 85,000-file repository](https://github.com/eryx-org/eryx/blob/main/docs/disks.md#what-was-measured) is some 1,000 objects, and a run that reads three files fetches a handful.
- What the code changes is stored as new objects. Objects are written once and never changed, so the version the run opened stays whole, and versions share what they have in common.
- Once the code finishes, the server stores the new version and reports it in `ExecuteResult.disks`, one `DiskResult` for each disk, in the request's order:

| `DiskResult` | Meaning |
|----------------|---------|
| `root` | The version to open next time. With `changed`, the one this run left; otherwise the request's own. |
| `changed` | Whether `root` is a new version. A run that only read, or a `read_only` disk, leaves none. |
| `error` | Why the disk couldn't be opened, or its changes couldn't be stored. The run has then failed, and the disk is as the request's root has it. |
| `hot` | The chunks the run read first. Pass them as `Disk.hot` next time, and that run fetches them together as it opens the disk instead of one after another. |
| `stats` | Objects and bytes fetched and stored, chunks read from the server's cache, and how full the disk is (`used_bytes`, `free_bytes`, `entries`). |

Which root is a disk's current one is the client's to record. Two runs that open the same root each leave a version of their own and neither sees the other's changes, so keep a run's root only if the disk's current root is still the one you sent it (a compare-and-swap on the row that holds it).

- Changes are stored for a failed run too, as far as its code got, so check `ExecuteResult.success` before keeping a root. They're dropped when the run is cancelled or [suspends](#suspension): a resumed run starts again from the root it is given.
- If a disk can't be opened (the store refuses, the root isn't one), the run fails before its code starts, with `FAILURE_KIND_SANDBOX_ERROR`. If its changes can't be stored, the run fails after: `success` is false even if the code worked, since its files are gone.
- A disk's path follows the rules of a mount's: under a [`--mount-root`](#running-the-server), and not at, inside or around a mount or another disk.
- A new disk (no `root`) has `size_bytes` of room, 64 GiB by default: the most it can ever hold. It can't be resized, and room it doesn't use costs nothing, so leave plenty. `chunk_bytes` sets its chunk size (64 KiB to 4 MiB, 1 MiB by default); a disk has at most 1,048,576 chunks.
- Each disk is stored on its own. With several in a request, one can fail while another has a new root: the run has failed, and which roots to keep is the client's call.
- A mounted disk costs the server memory beside the code's own: its filesystem (at most `--max-disk-memory-bytes`), up to `--disk-stage-bytes` of what the code wrote and hasn't been stored yet, and up to 32 chunks each on their way from and to the store.
- Files, directories, renames, appends, truncation, sparse files, modification times, and symbolic and hard links work as in a local filesystem, for the code and for the shell's commands: `git clone`, `grep -r`, a build and a `pnpm install` with pnpm's defaults all run in one. The server resolves no path on a disk. A hard link can't lead from one disk to another or out of a disk (`EXDEV`), a symbolic link to an absolute path outside the disk can't be made (`EPERM`), and a disk's absolute links lead where they did wherever it is mounted next.
- Like mounts, disks work for every language, aren't saved with `persist_state`, and aren't recorded in a [callback journal](#callback-replay).
- With a `cache_key`, a server started with `--disk-cache-dir` keeps the disk's chunks in that directory, and a later run with the same key reads them there. Runs with different keys share nothing in the cache, so use one per tenant or per disk. Without a key, or without the directory, every run fetches what it reads from the store.

A disk's objects are in one of two places, set by the `store` each `Disk` names.

#### Store plugins

With `plugin`, a store plugin of the server's keeps the objects: a WebAssembly component the operator gives the server with `--disk-store-plugin KIND=PATH`, which exports `eryx:object-store/objects` ([`crates/eryx-disk/wit/object-store.wit`](https://github.com/eryx-org/eryx/blob/main/crates/eryx-disk/wit/object-store.wit)). The request names its `kind` and gives its `config`, which the server passes on unread. A plugin only moves objects to and from its store, over HTTP the server makes for it: the server chooses which objects, checks each one fetched against its hash, and lets the plugin reach only the hosts `--disk-store-plugin-hosts` names. It runs apart from the sandbox and its filesystem, and sees hashes and bytes, never a path. A config the plugin refuses is refused with the request, as `INVALID_ARGUMENT` with the plugin's words (cut to one line). Its requests go only to public addresses, unless `--disk-store-plugin-networks` names another network.

The server image has the plugins of [`crates/eryx-store-plugins`](https://github.com/eryx-org/eryx/tree/main/crates/eryx-store-plugins) as three kinds. Each takes a JSON config, and in each an object's name is `prefix` followed by its hash in hex:

| Kind | Store | Config | What it sends |
| --- | --- | --- | --- |
| `s3` | S3, and stores that speak its protocol | `endpoint`, `region`, `bucket`, `prefix`, `access_key_id`, `secret_access_key`, an optional `session_token`, and `path_style` for stores other than AWS's | each request signed with the credentials (SigV4, in the query) |
| `gcs` | Cloud Storage (XML API) | `bucket`, `prefix`, `access_token`, and an optional `endpoint` (a regional or private endpoint's, or an emulator's) | the token as `Authorization: Bearer` |
| `azure` | Azure Blob Storage | `endpoint` (`https://ACCOUNT.blob.core.windows.net`), `container`, `prefix`, `sas_token` (a SAS's query string) | the SAS on each blob's URL, as it was sent |

The credential is all that keeps the plugin to the disk's part of the store, so make it temporary and scope it to the prefix. End a prefix with `/`: Azure's SAS covers whole path segments, and elsewhere `tenant-1` would reach `tenant-10/` too. Credentials minted for a tenant can serve each of its runs while they last.

- **S3:** assume a role with a session policy that allows `s3:GetObject` and `s3:PutObject` on `arn:aws:s3:::BUCKET/PREFIX*` and nothing else. There is no presigned URL for a prefix, only for one object.
- **Cloud Storage:** downscope an OAuth 2.0 access token with a Credential Access Boundary on the bucket whose condition is `resource.name.startsWith('projects/_/buckets/BUCKET/objects/PREFIX')`, with `roles/storage.objectUser` (`roles/storage.objectViewer` for a layer): Cloud Storage counts storing an object again as deleting it, which `roles/storage.objectCreator` doesn't allow. HMAC keys can't be narrowed to a prefix.
- **Azure:** a user delegation SAS for the prefix as a directory (`sr=d`, `sdd` its depth), with `sp=rw` (`r` for a layer). A SAS for a directory covers whole parts of a path, so end the prefix with `/`. They travel in the request like [secrets](./secrets.md) do, in plaintext unless the connection has [TLS](#transport-security-tls--mtls).

#### Layers

A disk can be made from a version kept elsewhere: a `layer`, with its own `root`, `store` and `cache_key`. What the layer's version names is read from the layer's store; every other object is the disk's own, and everything a run stores goes to the disk's store. A chunk the layer has is never stored again. This is how many disks start from one prepared version (an installed toolchain, a checkout) without each copying it:

```text
disks: [{
  path: "/mnt/work",
  root: <the layer's root>,                  # the first run opens the layer's version itself
  plugin: {kind: "s3", config: ...},         # this disk's own objects: "prefix": "tenants/12/work/"
  cache_key: "tenants/12/work",
  layers: [{root: <the layer's root>, plugin: {kind: "s3", config: ...}, cache_key: "shared"}],
}]
```

The result's `root` is a version of the disk's own, which holds only what changed; open it next time with the same `layers`. A version made from a layer needs it: opened without it, what the version has of the layer is missing, and reading it fails as a store that lost it does.

- A layer is only read. Its credentials need to read its prefix and nothing more: `s3:GetObject`, `roles/storage.objectViewer`, or a SAS with `sp=r`. Its store can be of another kind than the disk's.
- Its `cache_key` keeps its chunks in the server's cache apart from the disk's. Disks of many tenants made from one layer can share one key for it: what they read of it is the same, and what each of them writes is under its own key.
- A disk can have up to four layers. An object is read from the first one whose version names it, so a layer that was itself made from another comes after it.
- A new disk (no `root`) can't have layers: open the layer's own root, as above.

#### A store on the server

With `server: {name: "alice"}`, the objects are files in a directory of the server's own, `--disk-store-dir`, one subdirectory for each name (1 to 64 of `[A-Za-z0-9_-]`). It needs no object store, which suits a server that runs alone or in development; a server without the flag refuses it. Disks under one name share their objects, so give each tenant its own.

#### Deleting what no version needs

Nothing deletes objects: a version a client no longer keeps, and what a run stored and didn't keep, stay in the store. To collect them, mark every object of the versions being kept and delete the rest of the disk's prefix, leaving anything newer than a run in flight could be. A version's objects are its root, the pages its root lists, and the chunks they list; the format is short and fixed, and in [`docs/disks.md`](https://github.com/eryx-org/eryx/blob/main/docs/disks.md#manifests).

## Reading the result

`ExecuteResult` is the final message. Its key fields:

| Field | Description |
|-------|-------------|
| `success` | `true` only when the script ran to completion without an uncaught exception or sandbox failure. |
| `stdout` / `stderr` | Complete captured output (scrubbed when scrubbing is on). |
| `error` | Human-readable message for a **sandbox** failure. Empty for a script exception and on success — branch on `failure_kind`, not on this string. |
| `failure_kind` | A `FailureKind` enum classifying *why* a run failed (see below). |
| `result` / `result_error` | The captured result variable (JSON), or why capture failed. |
| `stats` | Duration, callback count, peak memory, fuel consumed, and `replayed_callbacks`. Also filled in for failed runs (fuel is 0 for a suspended run). |
| `state_snapshot` | Post-execution state, when `persist_state` was set. |
| `state_skipped_globals` | Names of the globals `state_snapshot` left out because they could not be serialized. |
| `state_was_reset` | Set when restoring `state_snapshot` was interrupted (e.g. by the execution timeout), so the code ran on a fresh interpreter. The reason is in `state_error`. |
| `callback_journal` | The recorded replay journal, when the request opted in. |
| `suspended` / `suspended_callback` | Set when a callback [suspended](#suspension) execution. |
| `output_truncated` | Set when output was dropped: stdout plus stderr went past the [output cap](#output-cap). |
| `disks` | What the run left of each of the request's [disks](#disks): the `root` to open next time, whether it is a new version (`changed`), and an `error` if its changes couldn't be stored. |

### Output cap

The server keeps and streams at most `--max-output-bytes` (16 MiB by default) of stdout plus stderr per execution. Output past the cap is dropped from both the `OutputEvent` stream and the final `stdout`/`stderr`. The stream that crossed the cap gets a `[output truncated: exceeded N bytes]` marker, and `output_truncated` is set. The script itself keeps running.

The sandbox also limits how much output one execution can stream: 16 MiB, with a small overhead charged per write, so a script making very many tiny writes can reach it before the server's cap. Output past that limit is dropped too and `output_truncated` is set, but without a marker. That limit is why `--max-output-bytes` can't be set above 16 MiB.

### Failure classification

Rather than parsing the `error` string, branch on `failure_kind`:

| `FailureKind` | Meaning |
|---------------|---------|
| `FAILURE_KIND_UNSPECIFIED` | Success — no failure. |
| `FAILURE_KIND_SCRIPT_FAILED` | The script failed: it raised an uncaught exception (`FAILURE_KIND_SCRIPT_EXCEPTION` is a deprecated alias with the same number). The **traceback is in `stderr`** (CPython-style; JavaScript's uncaught error and stack likewise) and `error` is empty. |
| `FAILURE_KIND_TIMEOUT` | Exceeded the configured wall-clock timeout. |
| `FAILURE_KIND_FUEL_EXHAUSTED` | Exceeded the configured fuel (instruction) limit. |
| `FAILURE_KIND_SANDBOX_ERROR` | Infrastructure failure: WASM trap, invalid input (e.g. NUL bytes in the code), session creation failure. Details in `error`. |
| `FAILURE_KIND_CANCELLED` | The client disconnected before completion. |
| `FAILURE_KIND_SUSPENDED` | A callback requested suspension — an expected control outcome, not a failure. See [Suspension](#suspension). |

This is the distinction between a *script* failure (the user's code raised) and a *sandbox* failure (the machinery couldn't run it), so a client can show a traceback to the user versus retrying or alerting.

## Callback replay

The server implements [callback replay](./callback-replay.md) — journaling each callback result during a run and replaying it on a subsequent run, so a re-run after a late failure doesn't re-invoke callbacks that already succeeded. Over gRPC this is controlled entirely through the `callback_journal` field.

### Presence-based opt-in

Journaling is **opt-in by the presence of the `callback_journal` field**, not by a boolean:

- **Field absent** — no journaling, no replay. Execution behaves exactly as if the feature didn't exist (backward-compatible).
- **Field present but empty (`CallbackJournal{}`)** — journaling is on. The server records every callback invocation and returns the recorded journal in `ExecuteResult.callback_journal`. Nothing is replayed (there's nothing to replay yet).
- **Field present with entries** — replay is on. Recorded results are matched against live invocations and served from cache.

So a replay session is: send an empty `CallbackJournal{}` on the first run, persist the journal that comes back, and echo it on the next run.

### The replay loop

On a replay run, callbacks are matched by **name + canonicalized arguments**, consumed FIFO per key. A matched callback returns its cached result instead of dispatching a `CallbackRequest` to the client. `ExecuteStats.replayed_callbacks` reports how many were served from cache.

The first invocation that doesn't match a remaining cached entry — a *miss* — is treated as divergence: that call **and everything after it** run live for the rest of the execution. This divergence guard is what makes replaying a stored journal safe across an edited or non-deterministic script. The matching model, determinism caveats, and concurrency notes are covered in depth in the [Callback Replay & Suspension](./callback-replay.md) guide.

## Suspension

A callback can defer its work instead of returning a value or error. Over gRPC, the client signals this in its `CallbackResponse`:

- Set `outcome = CALLBACK_OUTCOME_SUSPEND`.
- Carry the opaque reason string in the `error` field of the `result` oneof.

When a callback suspends, the server **halts the guest immediately** (no further Python runs, no further callbacks dispatch) and the `ExecuteResult` reflects it:

- `suspended` is `true` and `suspended_callback` carries the callback `name`, `args_json`, and `reason`.
- `failure_kind` is `FAILURE_KIND_SUSPENDED` and `success` is `false`.
- `callback_journal` holds the prefix journal of everything that completed before the suspension.

**Branch on `suspended` first.** Because the guest is halted, `error`/`success` will indicate a non-success — but that is the *expected* consequence of the suspend, not a real failure. To resume once the dependency is ready, send a new `ExecuteRequest` with the **same `code`** and the returned `callback_journal`: the completed prefix replays from cache and the previously-suspended callback re-runs live (it was never journaled), so the script continues past the suspension point.

> Suspension works even without opting into replay (a client can reply `CALLBACK_OUTCOME_SUSPEND` on any run). In that case there's no journal to record the prefix, so `suspended` and the reason are still reported, but there's nothing to resume from.

## Journal signing and the trust boundary

Replayed journal entries are returned to Python **verbatim** — the server does not re-execute the callback to validate them. A journal is therefore a **trusted input**: a crafted journal could inject arbitrary values into a script. Because the server hands a recorded journal back to the client (who echoes it on the next run), it must defend against tampering when that journal round-trips through storage or an intermediary.

The server signs every outgoing journal with **HMAC-SHA256** (`CallbackJournal.signature`). The MAC covers the journal entries, the script `code`, the `state_snapshot` the run started from (when `persist_state` is set), the declared callback names, the `environment`'s name and content hash (when one is set), the request's `globals`, `env` and `working_dir`, and an expiry time (`CallbackJournal.expires_at_unix_secs`, `--journal-ttl-secs` after signing). A signature therefore binds a journal to the exact script, starting state, callback set, environment, globals, environment variables and working directory that produced it. On an incoming replay request the server:

- **Verifies** the signature against the request's `code`, `state_snapshot`, callback names, `environment`, `globals`, `env` and `working_dir` before matching, and checks the journal has not expired.
- **Rejects** an unsigned non-empty, mis-signed, expired, or mismatched journal with `FAILED_PRECONDITION` before executing Python. A rejected replay never becomes a fresh run: completed callbacks may already have produced external effects.
- Accepts an empty, unsigned journal to start a new journaling session. An empty journal that carries a signature must still pass verification.

To run an edited script, explicitly start a new execution without the old journal. To resume a suspended run, send the same `code`, callbacks, `environment`, `globals`, `env`, `working_dir` and `state_snapshot` as the run that suspended, and echo the journal back unchanged (including `expires_at_unix_secs`). Journals signed by servers before this binding was added fail verification and must be discarded.

Configure the signing key explicitly so journals are portable:

```bash
# 32 bytes, hex-encoded (64 hex chars)
export ERYX_JOURNAL_SIGNING_KEY=$(openssl rand -hex 32)
eryx-server
```

All replicas must share the same key for journals to verify across instances. **If no key is configured, the server generates a random ephemeral key and logs a warning** — journals then fail verification after a restart or on another replica, and replay is rejected before execution.

Signing provides **provenance and tamper detection**; it does not (and cannot) stop a callback-answering client from choosing arbitrary values live — it always could. See [Security: journals are a trusted input](./callback-replay.md#security-journals-are-a-trusted-input) for the full discussion.

## Transport security (TLS / mTLS)

By default the server listens over plaintext, which is appropriate for a trusted local network (e.g. a sidecar on the same host). To secure the transport:

- **Server TLS** — provide `--tls-cert` and `--tls-key` (a PEM certificate chain and private key). Clients then connect over TLS.
- **Mutual TLS** — additionally provide `--tls-client-ca` (a PEM CA bundle). The server then **requires** every client to present a certificate signed by one of those CAs and rejects connections that don't.

```bash
# server TLS
eryx-server --tls-cert server.pem --tls-key server.key

# mutual TLS
eryx-server --tls-cert server.pem --tls-key server.key --tls-client-ca clients-ca.pem
```

This matters for [secrets](./secrets.md): a `SecretConfig.value` is transmitted in plaintext within the gRPC message, so the connection must be secured (TLS, mTLS, or a trusted local transport) to protect it in transit. The same goes for a `network_config.proxy_authorization`.

## Egress through a proxy

A server started with `--egress-proxy` sends every request's network through that HTTP proxy instead of to the hosts the code names, and the proxy decides what each request may reach: one policy, shared with whatever else uses the proxy. The code's TLS still ends on the server (the guest's own, and its shell commands' through the child proxy); each HTTP/1.1 request then goes to the proxy in absolute-form (`GET https://api.example.com/path HTTP/1.1`), with the request's `network_config.proxy_authorization` as its `Proxy-Authorization` (e.g. `Bearer <token>`, minted by the client for the proxy). The code never sees it, and any `Proxy-Authorization` the code sends is dropped. See [Egress Through a Proxy](./networking.md#egress-through-a-proxy) for what goes out.

```bash
eryx-server --egress-proxy https://egress.internal:8443 --egress-proxy-ca egress-ca.pem
```

Such a server takes no other network policy: a request's `network_config` may set `max_connections`, `connect_timeout_ms`, `io_timeout_ms`, `child_network` (`MODE_NONE` or `MODE_INHERIT`) and `proxy_authorization`, and anything else (allowed or blocked hosts and networks, `internal_hosts`, `allow_plaintext_secrets`, `http_rules`, `header_injections`), `secrets` (the proxy substitutes its own: pass its placeholders in `env`), and a narrowed network for children or a command are `INVALID_ARGUMENT`. A request without `proxy_authorization` still goes through the proxy, without one. A server without `--egress-proxy` rejects `proxy_authorization` with `INVALID_ARGUMENT`.

## Observability

- **Metrics** — a Prometheus exporter serves `/metrics` on `--metrics-addr`, exposing pool gauges (in-use/available/total/max), acquisition and creation counters, execution counters/histograms, and counters of [nested listings](#nested-listings). Durations and sizes are histograms (`_bucket`, `_sum`, `_count`), so they aggregate across replicas: use `histogram_quantile(0.99, sum by (le) (rate(eryx_execution_duration_seconds_bucket[5m])))`. With `--metrics-native-histograms` they're [native histograms](https://prometheus.io/docs/specs/native_histograms/) instead, with buckets about 9% apart (schema 3; a series that spans more than about a million to one halves its resolution): use `histogram_quantile(0.99, sum(rate(eryx_execution_duration_seconds[5m])))`. Native histograms are served only in the protobuf format, to a scraper that asks for it (Prometheus with native histogram ingestion on, or Grafana Alloy's `prometheus.scrape` with `enable_protobuf_negotiation`), and they replace the classic ones: a text scrape gets every other metric but no histograms, and a scraper that accepts protobuf without ingesting native histograms drops them. Counters whose labels are known up front are registered at zero on startup, so a dashboard can tell zero from absent and `increase()` sees the first event.

  | Metric | Type | Labels | What |
  |--------|------|--------|------|
  | `eryx_executions_total` | counter | `status`: `success`, `error`, `cancelled`, `panic`; `failure_kind`: `none`, `script_failed`, `timeout`, `fuel_exhausted`, `sandbox_error`, `cancelled`, `suspended`, `panic` | Finished executions. `failure_kind` is the result's `FailureKind`; `status="cancelled"` is a client that went away mid-run. |
  | `eryx_execution_duration_seconds` | histogram | | How long an execution that ran to a result took. |
  | `eryx_execution_peak_memory_bytes` | histogram | | An execution's peak guest memory (`ExecuteStats.peak_memory_bytes`). |
  | `eryx_execution_fuel_consumed` | histogram | | An execution's fuel (`ExecuteStats.fuel_consumed`). |
  | `eryx_executions_in_flight` | gauge | | Executions running now. |
  | `eryx_orca_streams` | gauge | | Open [ORCA load-report](#load-reports-for-client-balancing) streams: client connections balancing on this server's load. 0 means its clients balance without it. |
  | `eryx_orca_application_utilization` | gauge | | The `application_utilization` of the last ORCA report built, from any stream. grpc-go's `weighted_round_robin` weights a server by `1 / (eryx_orca_application_utilization + eryx_orca_eps * errorUtilizationPenalty)`, as the report's `rps_fractional` is always 1. Absent until a stream opens. |
  | `eryx_orca_eps` | gauge | | The last report's `eps`: the share of recent `Execute` calls that got no sandbox. |
  | `eryx_orca_utilization` | gauge | `name`: a pool (`python`, `javascript`, `shell`, `env:<name>`) or `memory` | The last report's `utilization` entries. A pool's series appears once a report includes it. |
  | `eryx_shell_executions_total` | counter | `exit_class`: `0`, `1`, `2`, `126`, `127`, `signal` (128+n), `other`, `none` (no exit status: it timed out, ran out of fuel, ...) | Finished shell scripts by exit status. |
  | `eryx_commands_total` | counter | `command`: the registered name it ran as, or `not_found`; `outcome`: `ok`, `nonzero_exit`, `not_found`, `spawn_denied` (a limit: nesting, running commands, arguments, child memory), `spawn_failed`, `trap`, `host_error` (a host function it called failed: an eryx bug), `timeout` (unexpected: an execution's timeout ends its commands as `killed`), `out_of_fuel`, `memory_limit`, `killed` (dropped before it finished: its execution ended, or its caller was killed) | Child commands the shell and other commands ran. `trap` is a wasm trap other than a limit's (`unreachable`, a panic): a bug in the command, never a non-zero exit. `not_found` counts names that aren't commands, whether the shell ran one (its exit 127) or a command spawned one. The `--shell-command` names start at zero; the embedded commands' series appear on first use. |
  | `eryx_command_duration_seconds` | histogram | `command`, `outcome`: as `eryx_commands_total` | A child command's wall time, from its spawn to its end (for `killed`, until it was dropped), including any wait before its caller waits on it. A spawn refused before it ran (`not_found`, `spawn_denied`) has none; one that started and then failed (`spawn_failed`, or `memory_limit` when the child memory pool refused its instance memory) has a short one. It has no zero series: a (`command`, `outcome`) pair's series appear once one has run, and `eryx_commands_total` shows the first. |
  | `eryx_net_connections_total` | counter | `transport`: `tcp`, `tls` | Connections the guest and its children dialled, and TLS handshakes completed on them. |
  | `eryx_net_connect_failures_total` | counter | `reason`: `refused`, `reset`, `timed_out`, `host_not_found`, `io`, `tls_handshake` | Dials and handshakes that failed (refusals by the policy aren't failures: they're `eryx_net_denied_total`). |
  | `eryx_net_denied_total` | counter | `reason`: `host_blocked`, `host_not_allowed`, `blocked_network`, `tls_name_mismatch`, `not_http` (not HTTP/1.1 where only that can be checked, or HTTP/2), `malformed_http`, `host_mismatch` (a request naming another host than its connection's), `http_rule_denied`, `secret_denied`, `upgrade_refused` (`CONNECT` or `Upgrade` that can't be checked, would carry a credential or would go through the [egress proxy](#egress-through-a-proxy), or a TLS upgrade through it after a request), `trace_refused` (`TRACE` through the egress proxy, which may echo it back with its `Proxy-Authorization`), `tunnel_refused` (a child's `CONNECT` tunnel to a host with HTTP rules or a credential, or through the egress proxy), `credential_needs_tls`, `connection_limit`, `byte_limit` | Connections and requests the [network policy](./networking.md) refused, from the guest or its children. |
  | `eryx_net_proxy_requests_total` | counter | `result`: `ok`, `bad_request`, `refused`, `auth_required`, `busy`, `upstream_error`, `io_error` (reading or writing failed, either side), `abandoned` (the child hung up while it waited for a connection slot) | Connections to a child's proxy, by how they ended, counted when they end; `refused` includes a later request on the connection refused, and a byte limit spent mid-stream. |
  | `eryx_net_bytes_total` | counter | `direction`: `sent`, `received` | Bytes executions' guests and children sent and received, as they wrote and read them. |
  | `eryx_callback_invocations_total` | counter | `callback`: a `--metrics-callback-name`, or `other`; `outcome`: `ok`, `error`, `suspend`, `client_closed`, `abandoned` (its execution ended first: timeout, cancellation) | Callback invocations. |
  | `eryx_callback_duration_seconds` | histogram | `callback` | A callback's round trip to the client. |
  | `eryx_sandbox_pool_acquire_duration_seconds` | histogram | `language`, `environment` | Taking a sandbox from its pool, including any wait. |
  | `eryx_sandbox_pool_acquire_failures_total` | counter | `language`, `environment` | Calls that got no sandbox before `--pool-acquire-timeout-secs` and failed with `UNAVAILABLE`. |
  | `eryx_sandbox_pool_min_idle` | gauge | `language`, `environment` | The pool's `--pool-min-idle`. |
  | `eryx_sandbox_pool_evictions_total` | counter | `language`, `environment` | Idle sandboxes evicted after `--pool-idle-timeout-secs`. |
  | `eryx_memory_budget_used_bytes` | gauge | | What the server's sandboxes hold of the [memory budget](#memory-budget). Only with `--max-total-memory-bytes`, as are the next two. |
  | `eryx_memory_budget_limit_bytes` | gauge | | `--max-total-memory-bytes`. |
  | `eryx_memory_budget_store_start_bytes` | gauge | | What a new execution reserves to start: the most an execution's store has held once instantiated. |
  | `eryx_build_info` | gauge | `version` | Always 1; the server's version. |

  For [mounts](#mounts):

  | Metric | Type | Labels | What |
  |--------|------|--------|------|
  | `eryx_mount_request_duration_seconds` | histogram | `op`: `stat`, `list`, `read` | An `FsRequest`'s round trip, from sending it to the client's answer. |
  | `eryx_mount_requests_per_execution` | histogram | | `FsRequest`s each execution with mounts sent. |
  | `eryx_mount_cache_lookups_total` | counter | `op`: `stat`, `list`, `read`; `result`: `hit`, `miss` | Lookups the run's cache answered, or joined a request already made for, and those that needed a new `FsRequest`. A stat answered from its parent's listing is a hit. |
  | `eryx_mount_limit_hits_total` | counter | `limit`: `ops`, `transfer_bytes`, `cache_bytes`, `listing_bytes`, `dir_entries`, `write_bytes` | Operations refused at a [`--max-mount*` limit](#running-the-server). `listing_bytes` and `dir_entries` count a whole answer that's over the limit: if a nested listing in it is what overflowed, that is also counted as a rejected nested listing, by its own reason. |
  | `eryx_mount_accesses_reported` | histogram | | Paths each run [reported as used](#reporting-what-the-code-used), for requests with `report_access`. |
  | `eryx_mount_access_reports_truncated_total` | counter | | Access reports cut short by `--max-mount-access-entries`. |
  For [disks](#disks):

  | Metric | Type | Labels | What |
  |--------|------|--------|------|
  | `eryx_disk_opens_total` | counter | `store`: `server`, or a store plugin's kind (`s3`, `gcs`, `azure`); `result`: `ok`, `error` | Disks opened before a run's code started, and those that couldn't be. |
  | `eryx_disk_open_duration_seconds` | histogram | | How long a request's disks took to open and mount, all together. |
  | `eryx_disk_store_duration_seconds` | histogram | | How long a request's disks took to store their changes after the code finished. |
  | `eryx_disk_store_failures_total` | counter | `store` | Disks whose changes couldn't be stored, which fails their run. |
  | `eryx_disk_objects_total` | counter | `store`; `op`: `get`, `put` | Objects fetched from and sent to disks' stores. |
  | `eryx_disk_object_bytes_total` | counter | `store`; `op`: `get`, `put` | Their bytes. |
  | `eryx_disk_cache_hits_total` | counter | | Chunks read from `--disk-cache-dir` instead of a store. |
  | `eryx_disk_fs_memory_bytes` | histogram | | The most memory a mounted disk's filesystem had, which `--max-disk-memory-bytes` limits. |
- **Logs** — each Execute logs one `execution finished` line when it ends, with its `trace_id` (empty without a trace), `language`, `status` and `failure_kind` (as `eryx_executions_total` has them), `duration_ms`, `exit_code`, `peak_memory_bytes`, `fuel_consumed`, `callback_invocations`, and `failed_commands`: up to five of its child commands that didn't succeed, other failures before `nonzero_exit` and most frequent first within each, as `ls:nonzero_exit=2 cat:killed=1`. Commands are named as `eryx_commands_total` names them, except that one that wasn't found is named as the script ran it (`bc:not_found`) if the name looks like a command's (letters, digits and `._+-`, at most 32 bytes), and is `not_found` otherwise; a command still running when the run returns (a background job it never waited for) isn't in it. It's at `info`, or `error` for a panic. `failed_commands` is empty when none failed.
- **Tracing** — the server reads the W3C `traceparent`/`tracestate` headers from incoming gRPC metadata, so its spans become children of the caller's trace. When a callback is dispatched, `CallbackRequest.trace_context` carries a `traceparent` so the client can link its callback-handling spans back to the server-side span. An `execute` span whose execution fails (anything but success or suspension) has error status, with the `failure_kind` as its description. Each `FsRequest` has a server-side `fs_request` span (with its `op`, and the failure as `error`; error status if the request itself failed rather than the client answering, e.g., not found), and its `trace_context` carries that span's `traceparent` the same way.

## Next Steps

- [Callbacks](./callbacks.md) — defining the callbacks declared in `ExecuteRequest`.
- [Callback Replay & Suspension](./callback-replay.md) — the conceptual model behind replay and suspension.
- [Networking](./networking.md), [Secrets](./secrets.md), [Sessions](./sessions.md) — the features behind the corresponding request fields.
- [Output Streaming](./output-streaming.md) — how streamed `OutputEvent` output is produced.
