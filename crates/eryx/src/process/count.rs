//! `eryx_commands_total`: each child command run, by the registered name it
//! ran as and how it ended.
//!
//! Recorded through the [`metrics`] facade, so it costs nothing without a
//! recorder. Labels are closed sets: `command` is a registered command's
//! name, or `not_found` for a name that isn't one (logged at debug, never a
//! label, as a script can make up any number of them).

use std::time::Instant;

/// The counter's name.
const COMMANDS_TOTAL: &str = "eryx_commands_total";
/// Each run's wall time, from its spawn to its end, by the same labels. A
/// spawn refused before it ran has no duration.
const COMMAND_DURATION_SECONDS: &str = "eryx_command_duration_seconds";

/// The `command` label of a spawn whose name isn't registered.
const NOT_FOUND: &str = "not_found";

/// How a child command run ended: the `outcome` label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    /// It exited 0.
    Ok,
    /// It exited with another status.
    NonzeroExit,
    /// No command is registered under its name (the shell's exit 127).
    NotFound,
    /// Refused at a limit: spawns nested too deep, too many running, its
    /// arguments too long, or no room in the child memory pool.
    SpawnDenied,
    /// It couldn't be started: its mounts or proxy failed, or it couldn't
    /// be instantiated.
    SpawnFailed,
    /// It trapped for any other reason than the limits below (`unreachable`,
    /// a panic, an out-of-bounds access): a bug in the command, or in the
    /// toolchain that built it.
    Trap,
    /// A host function it called failed: a bug in eryx, or in what it was
    /// asked to do that it doesn't handle.
    HostError,
    /// It was interrupted at its epoch deadline. Children yield at theirs,
    /// so this is unexpected: an execution's timeout drops its children,
    /// which counts them as [`Killed`](Outcome::Killed).
    Timeout,
    /// It ran out of fuel.
    OutOfFuel,
    /// It trapped after the child memory pool refused it memory.
    MemoryLimit,
    /// It was dropped before it finished: its caller was killed, its
    /// execution ended (a timeout, a cancellation, running out of fuel),
    /// or `kill-children` ended it.
    Killed,
}

impl Outcome {
    const ALL: [Outcome; 11] = [
        Outcome::Ok,
        Outcome::NonzeroExit,
        Outcome::NotFound,
        Outcome::SpawnDenied,
        Outcome::SpawnFailed,
        Outcome::Trap,
        Outcome::HostError,
        Outcome::Timeout,
        Outcome::OutOfFuel,
        Outcome::MemoryLimit,
        Outcome::Killed,
    ];

    fn label(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::NonzeroExit => "nonzero_exit",
            Outcome::NotFound => "not_found",
            Outcome::SpawnDenied => "spawn_denied",
            Outcome::SpawnFailed => "spawn_failed",
            Outcome::Trap => "trap",
            Outcome::HostError => "host_error",
            Outcome::Timeout => "timeout",
            Outcome::OutOfFuel => "out_of_fuel",
            Outcome::MemoryLimit => "memory_limit",
            Outcome::Killed => "killed",
        }
    }

    /// A command that exited with `code`.
    pub(super) fn exited(code: i32) -> Self {
        if code == 0 {
            Outcome::Ok
        } else {
            Outcome::NonzeroExit
        }
    }

    /// A command that failed to instantiate with `error`: a trap in its
    /// start function is classified as one, anything else couldn't start it.
    pub(super) fn instantiate_failed(error: &wasmtime::Error, refused: bool) -> Self {
        match error.downcast_ref::<wasmtime::Trap>() {
            Some(_) => Self::trapped(error, refused),
            None if refused => Outcome::MemoryLimit,
            None => Outcome::SpawnFailed,
        }
    }

    /// A command that stopped with `error` other than by exiting; `refused`
    /// if the child memory pool refused it memory.
    pub(super) fn trapped(error: &wasmtime::Error, refused: bool) -> Self {
        // A refusal is sticky, so it only explains a trap that isn't
        // already a limit's: an allocator's abort after its grow failed.
        match error.downcast_ref::<wasmtime::Trap>() {
            Some(wasmtime::Trap::OutOfFuel) => Outcome::OutOfFuel,
            Some(wasmtime::Trap::Interrupt) => Outcome::Timeout,
            _ if refused => Outcome::MemoryLimit,
            Some(_) => Outcome::Trap,
            None => Outcome::HostError,
        }
    }
}

/// Count a spawn of `name` refused before it ran; `registered` if a
/// command is registered under it. An unregistered name is never a label,
/// whatever refused it (a limit can, before the name is looked up). It never
/// ran, so it has no duration.
pub(super) fn refused(name: &str, registered: bool, error: &super::ProcessError) {
    use super::ProcessError;
    let outcome = match error {
        ProcessError::CommandNotFound => Outcome::NotFound,
        ProcessError::LimitExceeded => Outcome::SpawnDenied,
        ProcessError::SpawnFailed | ProcessError::IoError => Outcome::SpawnFailed,
    };
    let command = if registered {
        name
    } else {
        let name: String = name.chars().take(64).collect();
        tracing::debug!(command = %name, ?outcome, "spawn of an unregistered command");
        NOT_FOUND
    };
    metrics::counter!(COMMANDS_TOTAL, &labels(command, outcome)).increment(1);
}

fn labels(command: &str, outcome: Outcome) -> [(&'static str, String); 2] {
    [
        ("command", command.to_owned()),
        ("outcome", outcome.label().to_owned()),
    ]
}

/// Counts a run of the registered command `command` when dropped, as
/// [`Killed`](Outcome::Killed) unless its outcome was set, with its wall
/// time since it was spawned.
pub(super) struct Run {
    command: String,
    spawned: Instant,
    pub(super) outcome: Outcome,
}

impl Run {
    /// The run of `command`, which was `spawned` then.
    pub(super) fn new(command: &str, spawned: Instant) -> Self {
        Self {
            command: command.to_owned(),
            spawned,
            outcome: Outcome::Killed,
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let labels = labels(&self.command, self.outcome);
        metrics::counter!(COMMANDS_TOTAL, &labels).increment(1);
        metrics::histogram!(COMMAND_DURATION_SECONDS, &labels)
            .record(self.spawned.elapsed().as_secs_f64());
    }
}

/// Register `eryx_commands_total` at zero for each of `names` (registered
/// commands) and every outcome, and for unregistered names, and
/// `eryx_command_duration_seconds` with no samples for the outcomes a run
/// can end with, so a dashboard can tell zero from absent and `increase()`
/// sees the first of each.
pub fn register_command_metrics<'a>(names: impl IntoIterator<Item = &'a str>) {
    for name in names {
        for outcome in Outcome::ALL {
            if outcome == Outcome::NotFound {
                continue;
            }
            let labels = labels(name, outcome);
            metrics::counter!(COMMANDS_TOTAL, &labels).increment(0);
            // Refused before it ran, it has no duration. Registering a
            // histogram renders its series, with zero counts.
            if outcome != Outcome::SpawnDenied {
                let _ = metrics::histogram!(COMMAND_DURATION_SECONDS, &labels);
            }
        }
    }
    metrics::counter!(COMMANDS_TOTAL, &labels(NOT_FOUND, Outcome::NotFound)).increment(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A limit refuses a spawn before its name is looked up; an unregistered
    /// name still never becomes a label.
    #[test]
    fn unregistered_names_are_never_labels() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            refused(
                "made-up-123",
                false,
                &super::super::ProcessError::LimitExceeded,
            );
            refused("rg", true, &super::super::ProcessError::LimitExceeded);
        });
        let rendered = handle.render();
        assert!(!rendered.contains("made-up-123"), "{rendered}");
        for series in [
            r#"eryx_commands_total{command="not_found",outcome="spawn_denied"} 1"#,
            r#"eryx_commands_total{command="rg",outcome="spawn_denied"} 1"#,
        ] {
            assert!(
                rendered.contains(series),
                "missing {series} in:\n{rendered}"
            );
        }
    }

    #[test]
    fn registered_commands_start_at_zero() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || register_command_metrics(["rg"]));
        let rendered = handle.render();
        for outcome in Outcome::ALL {
            let command = if outcome == Outcome::NotFound {
                NOT_FOUND
            } else {
                "rg"
            };
            let series = format!(
                r#"eryx_commands_total{{command="{command}",outcome="{}"}} 0"#,
                outcome.label()
            );
            assert!(
                rendered.contains(&series),
                "missing {series} in:\n{rendered}"
            );
        }
        assert!(
            rendered
                .contains(r#"eryx_command_duration_seconds_count{command="rg",outcome="trap"} 0"#),
            "{rendered}"
        );
        // Refused before they ran: no durations
        for refused in [r#"outcome="spawn_denied""#, r#"command="not_found""#] {
            assert!(
                !rendered
                    .lines()
                    .any(|l| l.starts_with("eryx_command_duration_seconds") && l.contains(refused)),
                "{rendered}"
            );
        }
        assert!(!rendered.contains(r#"command="rg",outcome="not_found""#));
    }
}
