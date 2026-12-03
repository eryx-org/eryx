#!/usr/bin/env bash
# Rebuild threads.wasm from threads.c with wasi-sdk 34 or later (its
# cooperative-threads sysroot). CI has no WASI SDK, so the component is
# committed.
#   WASI_SDK_PATH=/path/to/wasi-sdk-34.0 ./regen.sh
set -euo pipefail
cd "$(dirname "$0")"
sdk="${WASI_SDK_PATH:?set WASI_SDK_PATH to wasi-sdk 34 or later}"
"$sdk/bin/wasm32-wasip3-clang" --sysroot="$sdk/share/wasi-sysroot/experimental-coop-threads" \
    -O2 -pthread -Wl,--strip-all -o threads.wasm threads.c
