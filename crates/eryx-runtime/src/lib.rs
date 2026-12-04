#![cfg_attr(docsrs, feature(doc_cfg))]
//! Eryx Python WASM Runtime
//!
//! Contains the WIT definition and builds the eryx sandbox WASM component.
//! The component uses our custom eryx-guest-python (`liberyx_runtime.so`) for Python
//! execution via CPython FFI.
//!
//! ## Features
//!
//! - `preinit` - Pre-initialization support for capturing Python memory state.
//!   Provides ~25x speedup for sandbox creation. Works with or without native
//!   extensions - can pre-import stdlib modules only.
//!
//! - `native-extensions` - Native Python extension support via late-linking.
//!   Allows adding extensions like numpy at sandbox creation time. Implies `preinit`.
//!
//! ## Contents
//!
//! - `runtime.wit` - WIT interface definition
//! - `linker` - Late-linking support for native extensions (requires `preinit`)
//! - `preinit` - Pre-initialization support (requires `preinit` feature)
//!
//! ## See Also
//!
//! - `eryx-guest-python` - The custom runtime that implements the WIT exports

/// The WIT definition as a string constant.
pub const WIT_DEFINITION: &str = include_str!("../wit/runtime.wit");

/// The ABI native extensions must be built for to link with this runtime:
/// CPython 3.14 on eryx's WASI (wasip2), its libpython and libc built with
/// the wasi-sdk `wasi_sdk_version` in eryx's mise.toml pins. eryx's
/// `package::WHEEL_ABI` is the same.
pub const WHEEL_ABI: &str = "cp314-wasip2-sdk34";

/// Late-linking support for native Python extensions.
#[cfg(feature = "preinit")]
pub mod linker;

#[cfg(feature = "preinit")]
mod link_order;

/// Pre-initialization support for capturing Python memory state.
#[cfg(feature = "preinit")]
pub mod preinit;
