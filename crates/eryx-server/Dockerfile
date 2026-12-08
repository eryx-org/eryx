# syntax=docker/dockerfile:1
#
# Build arg: "default" precompiles the runtime-<language>.wasm components in
# crates/eryx-runtime/ (python, javascript and shell), "custom" uses pre-built
# .cwasm files. CI uses RUNTIME_SOURCE=custom with the build-runtime-* artifacts
# on amd64; those cwasms are x86-64 only, so arm64 uses "default".
ARG RUNTIME_SOURCE=default
# The guest languages to build in, comma-separated. Python is always
# included; with only `python` the image is Python-only, without the
# JavaScript and shell runtimes or their code.
ARG ERYX_LANGUAGES=python,javascript,shell

# ---------- Stage 1: Precompile WASM runtime (only when RUNTIME_SOURCE=default) ----------
FROM rust:1.100-bookworm AS precompile

# bash, so that ERYX_LANGUAGES splits without a pipe, and pipefail for any
# pipe added later.
SHELL ["/bin/bash", "-o", "pipefail", "-c"]

RUN apt-get update && apt-get install -y --no-install-recommends \
  protobuf-compiler \
  zstd \
  && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Copy workspace manifests.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./

# Copy every workspace crate: the workspace's `crates/*` members must all be
# present for cargo to load it, and listing them by hand broke this stage
# whenever a crate was added.
COPY crates/ crates/

# Extract Python stdlib for pre-initialization.
RUN mkdir -p crates/eryx-guest-python/tests/python-stdlib && \
  tar -xf crates/eryx/python-stdlib.tar.zst \
  -C crates/eryx-guest-python/tests/ \
  --strip-components=0

# Build eryx-precompile and produce runtime-python.cwasm with preinit.
# ERYX_CPU_FEATURES defaults by target: x86-64-v3 on amd64, and on arm64
# "baseline", which pins the target without enabling optional features
# (the x86-64-vN levels are x86-64 only; aarch64 has no psABI presets).
#
# The target cache mount outlives builds, and COPY keeps the build context's
# mtimes, so sources can look older than cached artifacts built from other
# sources; cargo then reuses those (#876). Touching the copied sources makes
# cargo re-check every workspace crate, as CI does. Each stage gets its own
# cache id: they build different packages with different features. The mount
# is locked so that concurrent builds (e.g. from other worktrees) can't re-link
# a binary between cargo building it and this RUN using it.
ARG ERYX_CPU_FEATURES
ARG TARGETARCH
RUN --mount=type=cache,target=/usr/local/cargo/registry \
  --mount=type=cache,id=eryx-precompile-target,sharing=locked,target=/build/target \
  cpu="${ERYX_CPU_FEATURES:-$([ "$TARGETARCH" = arm64 ] && echo baseline || echo x86-64-v3)}" \
  && find Cargo.toml Cargo.lock crates -type f -exec touch {} + \
  && ERYX_PRECOMPILE_BOOTSTRAP=1 \
  cargo run --release -p eryx-precompile -- compile \
  crates/eryx-runtime/runtime-python.wasm \
  --language python \
  --preinit \
  --stdlib crates/eryx-guest-python/tests/python-stdlib \
  --cpu-features "$cpu" \
  --output crates/eryx-runtime/runtime-python.cwasm \
  --no-verify

# The JavaScript and shell runtimes have no preinit. The shell also embeds
# coreutils (the eryx `coreutils` feature), from crates/eryx-runtime/coreutils.wasm
# (`mise run build-coreutils`).
# Same package and features as the step above, so the same (locked) cache,
# with the sources it touched.
ARG ERYX_LANGUAGES
RUN --mount=type=cache,target=/usr/local/cargo/registry \
  --mount=type=cache,id=eryx-precompile-target,sharing=locked,target=/build/target \
  cpu="${ERYX_CPU_FEATURES:-$([ "$TARGETARCH" = arm64 ] && echo baseline || echo x86-64-v3)}"; \
  for lang in ${ERYX_LANGUAGES//,/ }; do \
  [ "$lang" = python ] && continue; \
  ERYX_PRECOMPILE_BOOTSTRAP=1 \
  cargo run --release -p eryx-precompile -- compile \
  "crates/eryx-runtime/runtime-$lang.wasm" \
  --language "$lang" \
  --cpu-features "$cpu" \
  --output "crates/eryx-runtime/runtime-$lang.cwasm" \
  --no-verify || exit 1; \
  done; \
  case ",$ERYX_LANGUAGES," in *,shell,*) \
  ERYX_PRECOMPILE_BOOTSTRAP=1 \
  cargo run --release -p eryx-precompile -- compile \
  crates/eryx-runtime/coreutils.wasm \
  --cpu-features "$cpu" \
  --output crates/eryx-runtime/coreutils.cwasm \
  --no-verify || exit 1;; \
  esac

# Runtime provider: default (from precompile stage output)
FROM precompile AS runtime-default

# Runtime provider: custom (from build context file)
FROM scratch AS runtime-custom
# The JavaScript and shell runtimes come with the source copy below, from
# crates/eryx-runtime/runtime-{javascript,shell}.cwasm in the build context.
ARG RUNTIME_CWASM=runtime-python.cwasm
COPY ${RUNTIME_CWASM} /build/crates/eryx-runtime/runtime-python.cwasm

# Select runtime based on RUNTIME_SOURCE arg
FROM runtime-${RUNTIME_SOURCE} AS runtime

# ---------- Stage 2: Build the server binary ----------
FROM rust:1.100-bookworm AS builder

SHELL ["/bin/bash", "-o", "pipefail", "-c"]

# libprotobuf-dev: the well-known types (google/protobuf/timestamp.proto)
# the Prometheus exporter's protobuf format imports.
RUN apt-get update && apt-get install -y --no-install-recommends \
  libprotobuf-dev \
  protobuf-compiler \
  zstd \
  && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Copy full workspace source.
COPY . .

# Copy the runtimes from the selected runtime stage AFTER the source copy so
# they aren't overwritten by any that exist in the source tree.
COPY --from=runtime /build/crates/eryx-runtime/*.cwasm crates/eryx-runtime/

# Build the server with preinit support using BuildKit cache mounts.
# - cargo registry cache: avoids re-downloading crates
# - target dir cache: enables incremental compilation across builds
# We copy the final binary out of the cache mount since it disappears after RUN.
# Only the languages in ERYX_LANGUAGES are compiled in (cargo features
# `javascript` and `shell`), so a Python-only image embeds no other runtime.
# The sources are touched first, and the mount locked, as in the precompile
# stage (#876).
# On arm64, jemalloc (when the server uses it) gets 64 KiB pages: it fixes
# its page size at build time, and 64 KiB runs on 4K, 16K and 64K-page
# kernels alike, where the 4K default fails on the larger ones.
#
# The disk filesystem guest (crates/eryx-guest-fs, which serves
# ExecuteRequest.disks) is built first, from source: it is plain Rust for
# wasm32-unknown-unknown, with a lock of its own. The server's build script
# embeds what ERYX_DISK_FS_WASM names, and fails if it isn't there. So is
# the store plugins (crates/eryx-store-plugins, wasm32-wasip3, a lock of
# their own), which the image ships beside the server as store kinds "s3",
# "gcs" and "azure" (ERYX_DISK_STORE_PLUGIN below).
#
# eryx-precompile is built last, on its own as its releases are (cargo-dist's
# precise builds: the server's features mustn't leak into it), so that it is
# the same eryx and wasmtime as the server.
ARG ERYX_LANGUAGES
ARG TARGETARCH
RUN --mount=type=cache,target=/usr/local/cargo/registry \
  --mount=type=cache,id=eryx-server-target,sharing=locked,target=/build/target \
  if [ "$TARGETARCH" = arm64 ]; then export JEMALLOC_SYS_WITH_LG_PAGE=16; fi \
  && find Cargo.toml Cargo.lock crates -type f -exec touch {} + \
  && rustup target add wasm32-unknown-unknown wasm32-wasip3 \
  && cargo build --release --locked --target wasm32-unknown-unknown \
  --manifest-path crates/eryx-guest-fs/Cargo.toml --target-dir target/disk-fs \
  && cargo build --release --locked --target wasm32-wasip3 \
  --manifest-path crates/eryx-store-plugins/Cargo.toml \
  -p eryx-store-s3 -p eryx-store-gcs -p eryx-store-azure \
  --target-dir target/store-plugins \
  && mkdir -p /usr/local/lib/eryx/store-plugins \
  && for kind in s3 gcs azure; do \
  cp target/store-plugins/wasm32-wasip3/release/eryx_store_$kind.wasm \
  /usr/local/lib/eryx/store-plugins/$kind.wasm || exit 1; done \
  && features= && for lang in ${ERYX_LANGUAGES//,/ }; do \
  [ "$lang" = python ] || features+=",eryx-server/$lang"; \
  done \
  && ERYX_DISK_FS_WASM=/build/target/disk-fs/wasm32-unknown-unknown/release/eryx_guest_fs.wasm \
  cargo build --release -p eryx-server --no-default-features \
  --features "eryx/embedded,eryx/preinit$features" \
  && cp target/release/eryx-server /usr/local/bin/eryx-server \
  && cargo build --release --locked -p eryx-precompile \
  && cp target/release/eryx-precompile /usr/local/bin/eryx-precompile

# ---------- Stage 3: Runtime image ----------
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
  ca-certificates \
  && rm -rf /var/lib/apt/lists/*

# Run as a dedicated unprivileged user. The numeric UID lets Kubernetes'
# `runAsNonRoot` verify it without looking up the name. Both ports are above
# 1024, so no capabilities are needed. The embedded runtime is extracted to
# the system temp dir, which stays writable for this user.
RUN groupadd --system --gid 10001 eryx \
  && useradd --system --uid 10001 --gid eryx --no-create-home --shell /usr/sbin/nologin eryx

COPY --from=builder /usr/local/bin/eryx-server /usr/local/bin/eryx-server
# The eryx-precompile of the same build, for images built FROM this one: a
# .cwasm only loads in the eryx and wasmtime that compiled it, so they
# precompile their runtime and commands with this rather than a release's
# download, and a build from main has one too.
COPY --from=builder /usr/local/bin/eryx-precompile /usr/local/bin/eryx-precompile
# Store plugins for ExecuteRequest.disks: S3, Cloud Storage and Azure Blob
# Storage as store kinds "s3", "gcs" and "azure". Set
# ERYX_DISK_STORE_PLUGIN (KIND=PATH, comma-separated) to add or replace them.
# Each is kept to its cloud's hosts by ERYX_DISK_STORE_PLUGIN_HOSTS
# (KIND=HOSTS, semicolon-separated), which may name only kinds that are
# loaded: set it too when you drop one, or for another store, such as one
# that speaks S3's protocol. ERYX_DISK_STORE_PLUGIN_NETWORKS is for one at
# an address that isn't public.
COPY --from=builder /usr/local/lib/eryx/store-plugins /usr/local/lib/eryx/store-plugins
ENV ERYX_DISK_STORE_PLUGIN="s3=/usr/local/lib/eryx/store-plugins/s3.wasm,gcs=/usr/local/lib/eryx/store-plugins/gcs.wasm,azure=/usr/local/lib/eryx/store-plugins/azure.wasm" \
  ERYX_DISK_STORE_PLUGIN_HOSTS="s3=*.amazonaws.com;gcs=storage.googleapis.com;azure=*.blob.core.windows.net"

ENV ERYX_LISTEN_ADDR="[::]:50051"

EXPOSE 50051 9090

USER 10001:10001

ENTRYPOINT ["eryx-server"]
