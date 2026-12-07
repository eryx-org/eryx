//! What each command's runs have held of the child memory pool, learned as
//! they exit, so a spawn reserves what the command will grow to rather than
//! only what it starts with.
//!
//! A spawn waiting for room starts once its reservation fits: the 95th
//! percentile of its last [`WINDOW`] runs' peaks, capped at half the pool so
//! one outlier can't make a command unstartable, but never less than what
//! those runs needed to start. Below that, two children admitted on their
//! reservations could each wait to instantiate on memory the other holds.
//! Until a command has run, it reserves what it needs before it starts (its
//! instance metadata). Process-wide and in memory only, keyed by registered
//! command name, so it holds at most one window per registered command.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex, PoisonError};

/// How many of a command's most recent runs it learns from.
const WINDOW: usize = 50;
/// What a command is reserved, by name: a gauge, for commands that have run.
const RESERVATION_BYTES: &str = "eryx_command_memory_reservation_bytes";
/// Each run's peak, observed on its exit, by command name.
const PEAK_BYTES: &str = "eryx_command_peak_memory_bytes";

/// One run: what it held once instantiated, and the most it held.
#[derive(Debug, Clone, Copy)]
struct Run {
    start: usize,
    peak: usize,
}

static RUNS: LazyLock<Mutex<HashMap<String, VecDeque<Run>>>> = LazyLock::new(Mutex::default);

/// Record that a run of `command` held `start` of the pool once it was
/// instantiated (0 if it never was) and peaked at `peak`.
pub(super) fn record(command: &str, start: usize, peak: usize) {
    metrics::histogram!(PEAK_BYTES, "command" => command.to_owned()).record(peak as f64);
    let mut runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
    let window = runs.entry(command.to_owned()).or_default();
    if window.len() == WINDOW {
        window.pop_front();
    }
    window.push_back(Run { start, peak });
}

/// The 95th percentile of `values`.
fn p95(mut values: Vec<usize>) -> usize {
    values.sort_unstable();
    let rank = (values.len() * 95).div_ceil(100).max(1);
    values.get(rank - 1).copied().unwrap_or(0)
}

/// The 95th percentiles of `command`'s recorded starts and peaks, if it has
/// any runs.
fn learned(command: &str) -> Option<(usize, usize)> {
    let runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
    let window = runs.get(command)?;
    Some((
        p95(window.iter().map(|r| r.start).collect()),
        p95(window.iter().map(|r| r.peak).collect()),
    ))
}

/// What a spawn of `command` reserves of a pool of `limit`: at least
/// `minimum` (what it needs before it starts) and what its runs needed to
/// start, or its learned peak, at most half the pool.
pub(super) fn reservation(command: &str, minimum: usize, limit: usize) -> usize {
    let Some((start, peak)) = learned(command) else {
        return minimum;
    };
    let reserved = minimum.max(start).max(peak.min(limit / 2));
    metrics::gauge!(RESERVATION_BYTES, "command" => command.to_owned()).set(reserved as f64);
    reserved
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command's reservation is what it needs before it starts until it
    /// has run, then rises to its observed peak, at most half the pool but
    /// never below what it needed to start.
    #[test]
    fn the_reservation_rises_to_the_observed_peak_capped_at_half_the_pool() {
        let mib = 1 << 20;
        let name = "footprint-test-rises";
        assert_eq!(reservation(name, mib, 256 * mib), mib);
        for _ in 0..5 {
            record(name, 4 * mib, 60 * mib);
        }
        assert_eq!(reservation(name, mib, 256 * mib), 60 * mib);
        // The minimum wins when it's more.
        assert_eq!(reservation(name, 70 * mib, 256 * mib), 70 * mib);
        // Capped at half the pool.
        assert_eq!(reservation(name, mib, 100 * mib), 50 * mib);
        // But never below what it needs to start.
        assert_eq!(reservation(name, mib, 6 * mib), 4 * mib);
    }

    /// Only the last [`WINDOW`] runs count, and one outlier among them
    /// doesn't move the 95th percentile.
    #[test]
    fn the_reservation_follows_recent_runs_past_outliers() {
        let name = "footprint-test-window";
        record(name, 0, 1000);
        for _ in 0..WINDOW {
            record(name, 0, 10);
        }
        assert_eq!(learned(name), Some((0, 10)), "the old peak left the window");
        record(name, 0, 1000);
        assert_eq!(
            learned(name),
            Some((0, 10)),
            "one outlier in 50 is past p95"
        );
    }
}
