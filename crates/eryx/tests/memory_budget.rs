//! The process-wide memory budget ([`eryx::MemoryBudget`]): executions
//! compete for it, and a command that doesn't fit waits for room.
//!
//! The budget is one per process, so this file holds one test: nextest
//! runs it in its own process, and so does `cargo test` (one binary per
//! file).
//!
//! ```sh
//! mise run precompile-runtime-shell
//! cargo nextest run -p eryx --features embedded,shell,coreutils --test memory_budget
//! ```
#![cfg(all(feature = "embedded", feature = "shell", feature = "coreutils"))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::time::Duration;

use eryx::{Command, MemoryBudget, ResourceLimits, Sandbox};

/// The test command (tests/fixtures/test-cmd), as in tests/commands.rs.
fn test_cmd() -> Command {
    let manifest =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test-cmd/Cargo.toml");
    let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("test-cmd");
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "--quiet", "--release", "--locked"])
        .args(["--target", "wasm32-wasip2", "--manifest-path"])
        .arg(&manifest)
        .env("CARGO_TARGET_DIR", &target_dir)
        .status()
        .expect("running cargo");
    assert!(status.success(), "building the test command failed");
    let wasm = std::fs::read(target_dir.join("wasm32-wasip2/release/eryx-test-cmd.wasm")).unwrap();
    Command::from_bytes(&wasm).unwrap()
}

/// A shell sandbox with the test command, whose commands wait up to `wait`
/// for room. Its own child pool fits one 150 MiB child, so it's the budget
/// that makes them wait.
fn sandbox(wait: Duration) -> Sandbox {
    Sandbox::embedded()
        .shell()
        .with_command("tc", test_cmd())
        .with_resource_limits(
            ResourceLimits::default()
                .with_max_child_memory_bytes(512 << 20)
                .with_max_child_spawn_wait(wait),
        )
        .build()
        .unwrap()
}

/// Two executions that each hold 150 MiB in a child don't both fit a 300
/// MiB budget, though each one's own child pool has room: the second's
/// child runs out of memory if it may not wait, and waits for the first's
/// to exit if it may. Everything is given back once they're done.
#[tokio::test]
async fn executions_wait_for_room_in_the_budget() {
    let budget = MemoryBudget::install(300 << 20, Duration::from_secs(20)).unwrap();
    let waits = sandbox(Duration::from_secs(20));
    let hurries = sandbox(Duration::ZERO);

    // A command's first run reserves only what it needs to start (a
    // running one's growth is refused rather than waited for), so run it
    // once alone to learn its footprint.
    let out = waits.execute("echo hi | tc alloc 150").await.unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n", "{out:?}");
    assert!(
        budget.store_start() > 0,
        "it learned what a store starts with"
    );

    let holds = "sleep 1 | tc alloc 150";
    // While one holds its 150 MiB, another that may not wait runs out of
    // memory, though its own pool has room. (A spawn that can't wait
    // reserves only its start, so it's its growth that's refused.)
    let (held, refused) = tokio::join!(waits.execute(holds), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        hurries.execute("echo hi | tc alloc 150; true").await
    });
    assert_eq!(String::from_utf8_lossy(&held.unwrap().stderr), "");
    let refused = refused.unwrap();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("error: OutOfMemory"), "{stderr}");

    // Two that may wait both run, one child after the other.
    let (a, b) = tokio::join!(waits.execute(holds), waits.execute(holds));
    for out in [a.unwrap(), b.unwrap()] {
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{out:?}");
    }
    assert_eq!(
        budget.used(),
        0,
        "every store and child gave its share back"
    );
}
