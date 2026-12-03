//! Rust lane: builds a CLI to a **wasip2 component** via `cargo build
//! --target wasm32-wasip2`.
//!
//! The simplest lane: since Rust 1.82 the `wasm32-wasip2` target emits a
//! component directly (no `wasm-tools` step, no wasi-sdk). The spike candidate
//! (ripgrep) built and ran clean with no source patches or special flags —
//! `cargo build --release --target wasm32-wasip2 --bin <bin>` and the artifact
//! is `target/wasm32-wasip2/release/<bin>.wasm`.
//!
//! Every build links `src/exit_code.rs` with `--wrap=__main_void`, so an
//! `ExitCode` returned from `main` survives (#1131).
//!
//! The `wasm32-wasip2` rustup target must be installed
//! (`rustup target add wasm32-wasip2`). cargo comes from PATH.
//!
//! # Threads
//!
//! wasip2 has no threads. A manifest with `[build] threads = true` builds
//! for `wasm32-wasip3` instead, linking wasi-sdk's cooperative-threads
//! wasi-libc (`share/wasi-sysroot/experimental-coop-threads`, in wasi-sdk 34
//! and later) in place of the one Rust ships, which has no `pthread_create`.
//! `std::thread`, and so rayon and tokio's multi-thread runtime, then work
//! on the component model's threading builtins: one thread runs at a time,
//! until it blocks or yields. That needs `WASI_SDK_PATH` and the
//! `wasm32-wasip3` rustup target, and its clang links the component and
//! compiles any C the crates build.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{WASIP2, compile_cwasm, path_str, run, rust_obj};
use crate::manifest::Manifest;

/// What a build with threads targets (see the module docs).
const WASIP3: &str = "wasm32-wasip3";

/// The clang of the wasi-sdk at `sdk` that links for a build with threads.
fn linker(sdk: &Path) -> PathBuf {
    sdk.join("bin/wasm32-wasip3-clang")
}

/// The wasi-sdk at `WASI_SDK_PATH` and its cooperative-threads sysroot, for a
/// build with threads.
fn threads_sdk() -> Result<(PathBuf, PathBuf)> {
    let sdk = PathBuf::from(
        std::env::var_os("WASI_SDK_PATH")
            .context("`[build] threads` needs WASI_SDK_PATH, pointing at wasi-sdk 34 or later")?,
    );
    let sysroot = sdk.join("share/wasi-sysroot/experimental-coop-threads");
    if !sysroot.is_dir() || !linker(&sdk).is_file() {
        bail!(
            "`[build] threads` needs wasi-sdk 34 or later: {} lacks the cooperative-threads \
             sysroot ({}) or {}",
            sdk.display(),
            sysroot.display(),
            linker(&sdk).display()
        );
    }
    Ok((sdk, sysroot))
}

pub fn build(manifest: &Manifest) -> Result<()> {
    let repo_root = std::env::current_dir().context("getting current dir")?;

    let bin = manifest.build.bin.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "the Rust lane needs `[build] bin = \"...\"` (the cargo binary) for '{}'",
            manifest.name
        )
    })?;

    // Before anything is patched: a build with threads can't start without it.
    let threads = manifest.build.threads.then(threads_sdk).transpose()?;

    let source_dir = repo_root.join(&manifest.source.dir);
    let output_dir = repo_root.join(&manifest.output.dir);
    std::fs::create_dir_all(&output_dir)
        .with_context(|| format!("creating output dir {}", output_dir.display()))?;

    // Optional patch hook (mirrors the other lanes), applied before building.
    if let Some(patch) = &manifest.build.vendor_patch {
        eprintln!("=== [{}] patch source tree ===", manifest.name);
        let patch_abs = repo_root.join(patch);
        if !patch_abs.exists() {
            bail!("vendor_patch script {} not found", patch_abs.display());
        }
        let patch_s = path_str(&patch_abs)?;
        run("bash", &[&patch_s], &source_dir, &[])?;
    }

    let target = if threads.is_some() { WASIP3 } else { WASIP2 };
    let cwd_obj = super::cwd_from_pwd_obj(&output_dir, target)?;
    let exit_obj = rust_obj(
        &output_dir,
        "exit_code",
        include_str!("../exit_code.rs"),
        target,
    )?;
    eprintln!(
        "=== [{}] cargo build → {target} component ===",
        manifest.name
    );
    // `cargo rustc`, to link the start-in-$PWD constructor (#978) and the
    // exit status wrapper (#1131) into the binary alone without replacing
    // the project's own RUSTFLAGS.
    // `cargo rustc` needs the package, which a workspace root (jaq's) doesn't
    // imply.
    // Build exactly the pinned lockfile (after any vendor_patch updates it),
    // except for a local `path` source under development.
    let locked = manifest.source.path.is_none();
    let package = package_of(&source_dir, bin, locked)?;
    let mut args: Vec<String> = vec![
        "rustc".into(),
        "--package".into(),
        package,
        "--release".into(),
        "--target".into(),
        target.into(),
        "--bin".into(),
        bin.to_string(),
    ];
    if locked {
        args.push("--locked".into());
    }
    args.extend(manifest.build.cargo_flags.iter().cloned());
    // A build with threads adds rustflags for every link (see
    // `threads_rustflags`), where cargo would take the build's own: after
    // the `RUSTFLAGS` it's given, which cargo prefers to any in its config,
    // or else as config, which cargo adds to the source tree's.
    let inherited = inherited_rustflags(manifest);
    let mut encoded_rustflags = None;
    if let Some((_, sysroot)) = &threads {
        let flags = threads_rustflags(sysroot)?;
        match inherited {
            Some(mut all) => {
                all.extend(flags);
                // Encoded, so a sysroot path with a space in it stays one flag.
                encoded_rustflags = Some(all.join("\x1f"));
            }
            None => args.extend([
                "--config".into(),
                format!(
                    "target.{WASIP3}.rustflags={}",
                    serde_json::to_string(&flags).context("encoding rustflags")?
                ),
            ]),
        }
    }
    args.extend(["--".into()]);
    args.extend(link_args(&cwd_obj, &exit_obj, threads.is_some()));
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    // Pin the target dir to the source tree: a `.cargo/config.toml` or
    // CARGO_TARGET_DIR inherited from the eryx checkout would otherwise send
    // the build (and the artifact this lane looks for) somewhere else.
    let target_dir = source_dir.join("target");
    let target_dir_s = path_str(&target_dir)?;
    let mut envs: Vec<(&str, &str)> = vec![("CARGO_TARGET_DIR", &target_dir_s)];
    envs.extend(
        manifest
            .build
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str())),
    );
    // After the manifest's env: the SDK's clang as cargo's linker and the
    // `cc` crate's compiler, and the rustflags when they go by env.
    let threads_env = threads
        .as_ref()
        .map(|(sdk, sysroot)| threads_env(sdk, sysroot))
        .transpose()?
        .unwrap_or_default();
    envs.extend(threads_env.iter().map(|(k, v)| (*k, v.as_str())));
    if let Some(flags) = &encoded_rustflags {
        envs.push(("CARGO_ENCODED_RUSTFLAGS", flags));
    }
    run("cargo", &args_ref, &source_dir, &envs)?;

    let artifact = target_dir
        .join(target)
        .join("release")
        .join(format!("{bin}.wasm"));
    if !artifact.exists() {
        bail!(
            "expected cargo artifact {} not found after build",
            artifact.display()
        );
    }
    let component = output_dir.join("component.wasm");
    std::fs::copy(&artifact, &component)
        .with_context(|| format!("copying {} → {}", artifact.display(), component.display()))?;
    eprintln!("  {} → {}", artifact.display(), component.display());

    compile_cwasm(manifest, &component, &output_dir, &repo_root)?;

    eprintln!("=== [{}] done → {} ===", manifest.name, component.display());
    Ok(())
}

/// `rustc` flags linking the start-up objects into the binary. A build with
/// `threads` links through the SDK's clang rather than straight to the
/// linker, so the linker's own flags are spelled for it.
fn link_args(cwd_obj: &str, exit_obj: &str, threads: bool) -> Vec<String> {
    let wrap = if threads {
        "-Wl,--wrap=__main_void"
    } else {
        "--wrap=__main_void"
    };
    [cwd_obj, exit_obj, wrap]
        .into_iter()
        .flat_map(|arg| ["-C".into(), format!("link-arg={arg}")])
        .collect()
}

/// `rustc` flags every link of a build with threads needs, a dependency's
/// `cdylib` as much as the binary: `sysroot`'s wasi-libc in place of the one
/// Rust bundles (`link-self-contained=n`), which has no threads.
fn threads_rustflags(sysroot: &Path) -> Result<Vec<String>> {
    Ok(vec![
        "-Clink-self-contained=n".into(),
        format!("-Clink-arg=--sysroot={}", path_str(sysroot)?),
        // rustc's docs for the target: wasi-libc's `cabi_realloc` isn't
        // exported by this link otherwise.
        "-Clink-arg=-Wl,--export=cabi_realloc".into(),
    ])
}

/// The rustflags a build is given by environment, which cargo takes in
/// place of any in its config: the manifest's `RUSTFLAGS`, else the caller's
/// `CARGO_ENCODED_RUSTFLAGS` or `RUSTFLAGS`. Split as cargo splits them.
fn inherited_rustflags(manifest: &Manifest) -> Option<Vec<String>> {
    let spaced = |flags: &str| flags.split_whitespace().map(str::to_owned).collect();
    if let Some(flags) = manifest.build.env.get("RUSTFLAGS") {
        return Some(spaced(flags));
    }
    if let Ok(flags) = std::env::var("CARGO_ENCODED_RUSTFLAGS") {
        return Some(flags.split('\x1f').map(str::to_owned).collect());
    }
    std::env::var("RUSTFLAGS").ok().map(|flags| spaced(&flags))
}

/// The environment of a build with threads: the SDK's clang as cargo's
/// linker and as the `cc` crate's compiler, against `sysroot`.
fn threads_env(sdk: &Path, sysroot: &Path) -> Result<Vec<(&'static str, String)>> {
    let bin = |name: &str| path_str(&sdk.join("bin").join(name));
    Ok(vec![
        ("CARGO_TARGET_WASM32_WASIP3_LINKER", path_str(&linker(sdk))?),
        ("CC_wasm32_wasip3", bin("clang")?),
        ("AR_wasm32_wasip3", bin("llvm-ar")?),
        (
            "CFLAGS_wasm32_wasip3",
            format!("--target={WASIP3} --sysroot={}", path_str(sysroot)?),
        ),
    ])
}

/// The package in the workspace at `source_dir` that has the binary `bin`,
/// read with `--locked` when `locked`.
fn package_of(source_dir: &std::path::Path, bin: &str, locked: bool) -> Result<String> {
    let output = std::process::Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .args(locked.then_some("--locked"))
        .current_dir(source_dir)
        .output()
        .context("running cargo metadata")?;
    if !output.status.success() {
        bail!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("parsing cargo metadata")?;
    let packages = metadata["packages"].as_array().into_iter().flatten();
    for package in packages {
        let has_bin = package["targets"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| {
                t["name"] == bin
                    && t["kind"]
                        .as_array()
                        .is_some_and(|k| k.iter().any(|k| k == "bin"))
            });
        if has_bin && let Some(name) = package["name"].as_str() {
            return Ok(name.to_owned());
        }
    }
    bail!(
        "no package in {} has a binary named '{bin}'",
        source_dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `ExitCode` returned from `main` survives, as does
    /// `process::exit`'s. Opt-in: it needs the `wasm32-wasip2` Rust target,
    /// and `wasmtime` on PATH (`mise exec --` provides it).
    #[test]
    #[ignore = "needs the wasm32-wasip2 target and wasmtime"]
    fn exit_statuses_survive() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("eryx-build-rust-exit-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("t.rs"),
            "fn main() -> std::process::ExitCode {\n\
                 let args: Vec<String> = std::env::args().collect();\n\
                 if let Some(n) = args.get(2) { std::process::exit(n.parse().unwrap_or(99)); }\n\
                 std::process::ExitCode::from(args[1].parse::<u8>().unwrap_or(99))\n\
             }\n",
        )?;
        let cwd_obj = crate::lanes::cwd_from_pwd_obj(&dir, WASIP2)?;
        let exit_obj = rust_obj(&dir, "exit_code", include_str!("../exit_code.rs"), WASIP2)?;
        let component = dir.join("t.wasm");
        let status = std::process::Command::new("rustc")
            .args(["--edition", "2024", "--target", "wasm32-wasip2", "-O", "-o"])
            .arg(&component)
            .arg(dir.join("t.rs"))
            .args(link_args(&cwd_obj, &exit_obj, false))
            .status()?;
        anyhow::ensure!(status.success(), "rustc exited with {status}");
        let cases: [(&[&str], i32); 5] = [
            (&["0"], 0),
            (&["3"], 3),
            (&["255"], 255),
            (&["0", "7"], 7),
            (&["0", "255"], 255),
        ];
        for (args, want) in cases {
            let status = std::process::Command::new("wasmtime")
                .arg("run")
                .arg(&component)
                .args(args)
                .status()?;
            assert_eq!(status.code(), Some(want), "t {args:?}");
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// A build with threads spells the linker's flag for clang, and its
    /// rustflags name the sysroot as one flag whatever its path.
    #[test]
    fn threads_link_through_clang() -> Result<()> {
        assert_eq!(
            link_args("cwd.o", "exit.o", false).join(" "),
            "-C link-arg=cwd.o -C link-arg=exit.o -C link-arg=--wrap=__main_void"
        );
        assert_eq!(
            link_args("cwd.o", "exit.o", true).join(" "),
            "-C link-arg=cwd.o -C link-arg=exit.o -C link-arg=-Wl,--wrap=__main_void"
        );
        assert_eq!(
            threads_rustflags(Path::new("/sdk/my root"))?,
            [
                "-Clink-self-contained=n",
                "-Clink-arg=--sysroot=/sdk/my root",
                "-Clink-arg=-Wl,--export=cabi_realloc"
            ]
        );
        Ok(())
    }

    /// A build with threads runs them, starts in `$PWD` and keeps its exit
    /// status. Opt-in: it needs `WASI_SDK_PATH` at wasi-sdk 34 or later, the
    /// `wasm32-wasip3` Rust target, and `wasmtime` on PATH.
    #[test]
    #[ignore = "needs WASI_SDK_PATH (wasi-sdk 34+), the wasm32-wasip3 target and wasmtime"]
    fn threads_run() -> Result<()> {
        let (sdk, sysroot) = threads_sdk()?;
        let dir =
            std::env::temp_dir().join(format!("eryx-build-rust-threads-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("data"))?;
        std::fs::write(
            dir.join("t.rs"),
            "fn main() -> std::process::ExitCode {\n\
                 let (tx, rx) = std::sync::mpsc::channel();\n\
                 let workers: Vec<_> = (1..=4u8)\n\
                     .map(|n| { let tx = tx.clone(); std::thread::spawn(move || tx.send(n).unwrap()) })\n\
                     .collect();\n\
                 drop(tx);\n\
                 for worker in workers { worker.join().unwrap(); }\n\
                 println!(\"{}\", std::env::current_dir().unwrap().display());\n\
                 std::process::ExitCode::from(rx.iter().sum::<u8>())\n\
             }\n",
        )?;
        let cwd_obj = crate::lanes::cwd_from_pwd_obj(&dir, WASIP3)?;
        let exit_obj = rust_obj(&dir, "exit_code", include_str!("../exit_code.rs"), WASIP3)?;
        let component = dir.join("t.wasm");
        let status = std::process::Command::new("rustc")
            .args(["--edition", "2024", "--target", WASIP3, "-O", "-o"])
            .arg(&component)
            .arg(dir.join("t.rs"))
            .arg("-C")
            .arg(format!("linker={}", linker(&sdk).display()))
            .args(threads_rustflags(&sysroot)?)
            .args(link_args(&cwd_obj, &exit_obj, true))
            .status()?;
        anyhow::ensure!(status.success(), "rustc exited with {status}");
        let output = std::process::Command::new("wasmtime")
            .args(["run", "-W", "component-model-threading", "-S", "p3"])
            .args(["--env", "PWD=/data", "--dir"])
            .arg(format!("{}::/data", dir.join("data").display()))
            .arg(&component)
            .output()?;
        assert_eq!(String::from_utf8_lossy(&output.stdout), "/data\n");
        assert_eq!(output.status.code(), Some(10), "{output:?}");
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
