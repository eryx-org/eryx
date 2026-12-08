//! `eryx_commands_total`: each child command run, by the registered name it
//! ran as and how it ended.
//!
//! Recorded through the [`metrics`] facade, so it costs nothing without a
//! recorder. Labels are closed sets: `command` is a registered command's
//! name, or `not_found` for a name that isn't one (logged at debug, never a
//! label, as a script can make up any number of them). An execution's
//! [`CommandTally`] keeps a name that isn't registered, if it looks like a
//! command's: it's only that execution's, so its names can't pile up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The counter's name.
const COMMANDS_TOTAL: &str = "eryx_commands_total";
/// Each run's wall time, from its spawn to its end, by the same labels. A
/// spawn refused before it ran has no duration.
const COMMAND_DURATION_SECONDS: &str = "eryx_command_duration_seconds";

/// Spawns that waited for room, by what they waited for and how it ended.
const SPAWN_WAITS_TOTAL: &str = "eryx_child_spawn_waits_total";
/// How long each of those waited, by the same labels (none for `over_cap`,
/// refused without waiting).
const SPAWN_WAIT_SECONDS: &str = "eryx_child_spawn_wait_seconds";

/// The `command` label of a spawn whose name isn't registered.
const NOT_FOUND: &str = "not_found";

/// The most distinct (command, outcome) pairs a [`CommandTally`] keeps for
/// names that aren't registered; more count as [`NOT_FOUND`].
const MAX_UNREGISTERED: usize = 32;

/// Whether `name`, which isn't registered, may be reported by name in an
/// execution's tally: it's shaped like a command's name (`bc`, `python3.12`,
/// `mcp.calc.add`), not a path, an assignment, a URL or whatever text a
/// script ran by mistake, such as a variable's value.
fn reportable(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// How a child command run ended: the `outcome` label of
/// `eryx_commands_total`, and [`CommandOutcome::outcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Outcome {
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
    /// Every outcome.
    pub const ALL: [Outcome; 11] = [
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

    /// Its `outcome` label, as `eryx_commands_total` has it.
    #[must_use]
    pub fn label(self) -> &'static str {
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
/// whatever refused it (a limit can, before the name is looked up), but the
/// execution's tally keeps a [`reportable`] one that wasn't found. It never
/// ran, so it has no duration.
pub(super) fn refused(
    name: &str,
    registered: bool,
    error: &super::ProcessError,
    tally: &CommandTally,
) {
    use super::ProcessError;
    let outcome = match error {
        ProcessError::CommandNotFound => Outcome::NotFound,
        ProcessError::LimitExceeded => Outcome::SpawnDenied,
        ProcessError::SpawnFailed | ProcessError::IoError => Outcome::SpawnFailed,
    };
    if registered {
        metrics::counter!(COMMANDS_TOTAL, &labels(name, outcome)).increment(1);
        tally.add(name, outcome);
        return;
    }
    let shown: String = name.chars().take(64).collect();
    tracing::debug!(command = %shown, ?outcome, "spawn of an unregistered command");
    metrics::counter!(COMMANDS_TOTAL, &labels(NOT_FOUND, outcome)).increment(1);
    if outcome == Outcome::NotFound && reportable(name) {
        tally.add_unregistered(name, outcome);
    } else {
        tally.add(NOT_FOUND, outcome);
    }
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
/// It's counted in its execution's `tally` too.
pub(super) struct Run {
    command: String,
    spawned: Instant,
    tally: CommandTally,
    pub(super) outcome: Outcome,
}

impl Run {
    /// The run of `command`, which was `spawned` then, for the execution
    /// that keeps `tally`.
    pub(super) fn new(command: &str, spawned: Instant, tally: CommandTally) -> Self {
        Self {
            command: command.to_owned(),
            spawned,
            tally,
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
        self.tally.add(&self.command, self.outcome);
    }
}

/// How many runs of one command ended one way, in one execution.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CommandOutcome {
    /// The registered command's name: the `command` label of
    /// `eryx_commands_total`. For a name that isn't registered, with
    /// [`Outcome::NotFound`], the name the script ran if it looks like a
    /// command's (letters, digits and `._+-`, at most 32 bytes), else
    /// `not_found`, as the metric has it.
    pub command: String,
    /// How they ended.
    pub outcome: Outcome,
    /// How many did.
    pub count: u32,
}

impl CommandOutcome {
    /// `count` runs of `command` that ended `outcome`.
    #[must_use]
    pub fn new(command: impl Into<String>, outcome: Outcome, count: u32) -> Self {
        Self {
            command: command.into(),
            outcome,
            count,
        }
    }
}

/// Counts one execution's [`CommandOutcome`]s: give it to the execution
/// (see [`SessionExecuteBuilder::with_command_tally`](crate::session::executor::SessionExecuteBuilder::with_command_tally)),
/// then read it once the execution is over. Every child the execution
/// spawns, however deep, is counted in it. Its names are the metric's
/// labels, so it holds at most one entry per registered command and outcome,
/// plus up to 32 names that weren't found (see [`CommandOutcome::command`]).
/// Clones share their counts.
#[derive(Debug, Clone, Default)]
pub struct CommandTally(Arc<Mutex<HashMap<(String, Outcome), u32>>>);

impl CommandTally {
    fn add(&self, command: &str, outcome: Outcome) {
        let mut counts = self.lock();
        let count = counts.entry((command.to_owned(), outcome)).or_default();
        *count = count.saturating_add(1);
    }

    /// Count `command`, which isn't registered, by its name, or as
    /// [`NOT_FOUND`] once [`MAX_UNREGISTERED`] such names are counted.
    fn add_unregistered(&self, command: &str, outcome: Outcome) {
        let mut counts = self.lock();
        let key = (command.to_owned(), outcome);
        let unregistered = counts
            .keys()
            .filter(|(c, o)| *o == Outcome::NotFound && c != NOT_FOUND)
            .count();
        let key = if counts.contains_key(&key) || unregistered < MAX_UNREGISTERED {
            key
        } else {
            (NOT_FOUND.to_owned(), outcome)
        };
        let count = counts.entry(key).or_default();
        *count = count.saturating_add(1);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, Outcome), u32>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What it has counted, most frequent first (then by name and outcome,
    /// so the order is stable).
    #[must_use]
    pub fn outcomes(&self) -> Vec<CommandOutcome> {
        let counts = self.lock();
        let mut outcomes: Vec<_> = counts
            .iter()
            .map(|((command, outcome), &count)| CommandOutcome::new(command, *outcome, count))
            .collect();
        outcomes.sort_by(|a, b| {
            (b.count, &a.command, a.outcome.label()).cmp(&(a.count, &b.command, b.outcome.label()))
        });
        outcomes
    }
}

/// What a spawn waited for: the `reason` label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WaitFor {
    /// A live slot, with 64 commands running.
    Live,
    /// Room in the child memory pool, for its instance metadata or its
    /// initial memories and tables.
    Memory,
}

impl WaitFor {
    const ALL: [WaitFor; 2] = [WaitFor::Live, WaitFor::Memory];

    fn label(self) -> &'static str {
        match self {
            WaitFor::Live => "live",
            WaitFor::Memory => "memory",
        }
    }
}

/// How a spawn's wait for room ended: the `result` label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WaitResult {
    /// It got room and started.
    Ok,
    /// It waited as long as it may and was refused.
    Timeout,
    /// Too many spawns were already waiting, so it was refused at once.
    OverCap,
}

impl WaitResult {
    const ALL: [WaitResult; 3] = [WaitResult::Ok, WaitResult::Timeout, WaitResult::OverCap];

    /// `Ok` if it `got` room, else `Timeout`.
    pub(super) fn of(got: bool) -> Self {
        if got {
            WaitResult::Ok
        } else {
            WaitResult::Timeout
        }
    }

    fn label(self) -> &'static str {
        match self {
            WaitResult::Ok => "ok",
            WaitResult::Timeout => "timeout",
            WaitResult::OverCap => "over_cap",
        }
    }
}

fn wait_labels(reason: WaitFor, result: WaitResult) -> [(&'static str, &'static str); 2] {
    [("reason", reason.label()), ("result", result.label())]
}

/// Count a spawn that waited for `reason` and ended `result`, after
/// `waited` (`None` if it was refused without waiting).
pub(super) fn spawn_wait(reason: WaitFor, result: WaitResult, waited: Option<std::time::Duration>) {
    let labels = wait_labels(reason, result);
    metrics::counter!(SPAWN_WAITS_TOTAL, &labels).increment(1);
    if let Some(waited) = waited {
        metrics::histogram!(SPAWN_WAIT_SECONDS, &labels).record(waited.as_secs_f64());
    }
}

/// Register `eryx_commands_total` at zero for each of `names` (registered
/// commands) and every outcome, and for unregistered names, so a dashboard
/// can tell zero from absent and `increase()` sees the first of each.
/// `eryx_command_duration_seconds` has no zero series: a pair's ~21 series
/// appear only once one has run, and the counter already shows the first.
/// `eryx_child_spawn_waits_total` starts at zero for each reason and result.
pub fn register_command_metrics<'a>(names: impl IntoIterator<Item = &'a str>) {
    for name in names {
        for outcome in Outcome::ALL {
            if outcome == Outcome::NotFound {
                continue;
            }
            metrics::counter!(COMMANDS_TOTAL, &labels(name, outcome)).increment(0);
        }
    }
    metrics::counter!(COMMANDS_TOTAL, &labels(NOT_FOUND, Outcome::NotFound)).increment(0);
    for reason in WaitFor::ALL {
        for result in WaitResult::ALL {
            metrics::counter!(SPAWN_WAITS_TOTAL, &wait_labels(reason, result)).increment(0);
        }
    }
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
            let tally = CommandTally::default();
            refused(
                "made-up-123",
                false,
                &super::super::ProcessError::LimitExceeded,
                &tally,
            );
            refused(
                "rg",
                true,
                &super::super::ProcessError::LimitExceeded,
                &tally,
            );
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

    /// Every run and refusal is counted in its execution's tally, under the
    /// metric's labels, most frequent first.
    #[test]
    fn an_execution_tallies_its_outcomes() {
        let tally = CommandTally::default();
        for outcome in [Outcome::NonzeroExit, Outcome::Ok, Outcome::NonzeroExit] {
            let mut run = Run::new("rg", Instant::now(), tally.clone());
            run.outcome = outcome;
        }
        drop(Run::new("jq", Instant::now(), tally.clone()));
        for name in ["bc", "$(oops)", "https://x.test/a", "bc"] {
            refused(
                name,
                false,
                &super::super::ProcessError::CommandNotFound,
                &tally,
            );
        }
        let counted: Vec<_> = tally
            .outcomes()
            .into_iter()
            .map(|o| (o.command, o.outcome, o.count))
            .collect();
        assert_eq!(
            counted,
            [
                ("bc".to_owned(), Outcome::NotFound, 2),
                (NOT_FOUND.to_owned(), Outcome::NotFound, 2),
                ("rg".to_owned(), Outcome::NonzeroExit, 2),
                ("jq".to_owned(), Outcome::Killed, 1),
                ("rg".to_owned(), Outcome::Ok, 1),
            ]
        );
        // Another execution's tally is its own.
        assert!(CommandTally::default().outcomes().is_empty());
    }

    /// Names shaped like a command's are reported; anything else a script
    /// could run (a path, an assignment, a URL, a long token) isn't.
    #[test]
    fn only_command_shaped_names_are_reportable() {
        for name in ["bc", "python3.12", "g++", "mcp.calc.add", "apt-get", "x_y"] {
            assert!(reportable(name), "{name}");
        }
        let long = "a".repeat(33);
        for name in [
            "",
            "./run",
            "/bin/bc",
            "A=1",
            "a b",
            "https://x.test",
            "-x",
            ".hidden",
            "café",
            &long,
        ] {
            assert!(!reportable(name), "{name}");
        }
    }

    /// A script can't make an execution's tally grow without bound: past
    /// the cap, new names count as `not_found`, and known ones still count.
    #[test]
    fn unregistered_names_are_capped() {
        let tally = CommandTally::default();
        let refuse = |name: &str| {
            refused(
                name,
                false,
                &super::super::ProcessError::CommandNotFound,
                &tally,
            )
        };
        for i in 0..MAX_UNREGISTERED + 5 {
            refuse(&format!("cmd{i}"));
        }
        refuse("cmd0");
        let outcomes = tally.outcomes();
        assert_eq!(outcomes.len(), MAX_UNREGISTERED + 1, "{outcomes:?}");
        assert!(outcomes.contains(&CommandOutcome::new("cmd0", Outcome::NotFound, 2)));
        assert!(outcomes.contains(&CommandOutcome::new(NOT_FOUND, Outcome::NotFound, 5)));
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
        // The histogram has no zero series.
        assert!(
            !rendered.contains("eryx_command_duration_seconds"),
            "{rendered}"
        );
        for reason in WaitFor::ALL {
            for result in WaitResult::ALL {
                let series = format!(
                    r#"eryx_child_spawn_waits_total{{reason="{}",result="{}"}} 0"#,
                    reason.label(),
                    result.label()
                );
                assert!(
                    rendered.contains(&series),
                    "missing {series} in:\n{rendered}"
                );
            }
        }
        assert!(
            !rendered.contains("eryx_child_spawn_wait_seconds"),
            "{rendered}"
        );
        assert!(!rendered.contains(r#"command="rg",outcome="not_found""#));
    }
}
