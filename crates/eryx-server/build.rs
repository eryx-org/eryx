//! Build script for eryx-server: compiles the protobuf definitions, and
//! embeds the volume filesystem guest if it has been built.

use std::path::{Path, PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::configure()
        // Box the large oneof variants so the small variants (e.g.
        // `CallbackResponse`) don't pay the size of the large ones. This is an
        // in-memory representation change only — the protobuf wire format is
        // unchanged — and avoids a `clippy::large_enum_variant` allow.
        // Path is `<fq message>.<oneof name>.<field name>`. Both oneofs are named
        // `message`, so e.g. `ClientMessage.message.execute_request`.
        .boxed(".eryx.v1.ClientMessage.message.execute_request")
        .boxed(".eryx.v1.ServerMessage.message.execute_result")
        // Sorted, so the preamble and the journal binding don't depend on
        // the order a map's entries came in.
        .btree_map(".eryx.v1.ExecuteRequest.env")
        .build_server(true)
        .build_client(true) // For integration tests
        // Box the large `ExecuteRequest` oneof variant so the generated
        // `ClientMessage` message enum doesn't trip clippy::large_enum_variant.
        .boxed(".eryx.v1.ClientMessage.message.execute_request")
        .compile_protos(&["proto/eryx/v1/eryx.proto"], &["proto"])?;
    embed_volume_fs()
}

/// Where `mise run build-fs-guest` leaves the volume filesystem guest.
const WORKSPACE_VOLUME_FS: &str = "../eryx-runtime/volume-fs.wasm";

/// Write the volume filesystem guest (crates/eryx-guest-fs) to
/// `$OUT_DIR/volume-fs.wasm` for the server to embed: the file
/// `ERYX_VOLUME_FS_WASM` names, or the one `mise run build-fs-guest` built.
/// Without either the file is empty, and the server serves volumes only
/// when it is started with `--volume-fs`.
///
/// The file may be the guest's component, or the core module cargo builds
/// (`eryx_guest_fs.wasm`), which is made into the component here, so that
/// building the server with volumes needs nothing but cargo.
fn embed_volume_fs() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo::rerun-if-env-changed=ERYX_VOLUME_FS_WASM");
    println!("cargo::rerun-if-changed={WORKSPACE_VOLUME_FS}");
    let out = PathBuf::from(std::env::var("OUT_DIR")?).join("volume-fs.wasm");

    // A path that is set and doesn't exist is a mistake, not a reason to
    // quietly build a server without volumes.
    let path = match std::env::var("ERYX_VOLUME_FS_WASM") {
        Ok(path) if !path.is_empty() => {
            let path = PathBuf::from(path);
            if !path.is_file() {
                return Err(format!(
                    "ERYX_VOLUME_FS_WASM is set to {}, which is not a file",
                    path.display()
                )
                .into());
            }
            Some(path)
        }
        _ => Some(PathBuf::from(WORKSPACE_VOLUME_FS)).filter(|path| path.is_file()),
    };
    let Some(path) = path else {
        println!(
            "cargo::warning=Not embedding the volume filesystem (volume-fs.wasm): it isn't \
             built. This server serves volumes only when started with --volume-fs. Build the \
             guest with `mise run build-fs-guest`, or set ERYX_VOLUME_FS_WASM."
        );
        std::fs::write(out, b"")?;
        return Ok(());
    };
    println!("cargo::rerun-if-changed={}", path.display());
    std::fs::write(out, component(&path)?)?;
    Ok(())
}

/// The component in the file at `path`: the file itself, or the component
/// its core module encodes as (what `wasm-tools component new` makes of it).
fn component(path: &Path) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let bytes = std::fs::read(path)?;
    if wasmparser::Parser::is_component(&bytes) {
        return Ok(bytes);
    }
    let encoded = wit_component::ComponentEncoder::default()
        .module(&bytes)
        .and_then(|encoder| encoder.validate(true).encode())
        .map_err(|e| {
            format!(
                "{} is neither a component nor a module that makes one: {e:#}",
                path.display()
            )
        })?;
    Ok(encoded)
}
