//! A disk as an eryx filesystem plugin: [`eryx_diskfs`] kept in
//! content-addressed objects, exported as plain `wasi:filesystem`.
//!
//! The component imports the host's object store (`eryx:fs-plugin/objects`)
//! and a clock, and nothing else. Everything that knows what a path, a chunk
//! or a version is lives in here: the host routes descriptors to it, stores
//! and fetches objects by the keys it computes, and passes the mount's
//! config and the commit's outcome on without reading them.
//!
//! - [`disk`]: the chunks, kept as objects, and the manifest that names
//!   them.
//! - [`config`]: what `mount` is given and `commit` returns.
//!
//! Changes become durable at `commit` alone, as one version: `sync` and
//! `sync-data` succeed without doing anything.

pub mod config;
pub mod disk;

// Built for wasm alone: wit-bindgen's export names, such as
// `eryx:fs-plugin/plugin@0.1.0#commit`, are not names a native linker
// takes, and the logic worth testing natively is in the modules above.
#[cfg(target_family = "wasm")]
mod component;
