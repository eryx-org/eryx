//! A memory budget for the whole process: what every sandbox's stores and
//! child commands may hold together.
//!
//! Without one, a server has to size its sandbox pool for every execution
//! hitting its worst case at once (its guest's memory limit plus its whole
//! child memory pool), though most executions hold a fraction of that and
//! an execution waiting on a sleep or a socket holds only what its guest
//! started with. With one, [`MemoryBudget::install`] caps the total and the
//! pool size only has to bound the number of executions.
//!
//! What's charged:
//!
//! - every execution's store, warm ones and sessions' included: a fixed
//!   5 MiB for its fiber stack and instance metadata, then its linear memory
//!   and tables as they're created and grow. Before a store is instantiated it reserves
//!   what stores have started with, waiting up to the installed wait for
//!   room, so a busy server queues new executions rather than failing them
//!   halfway through instantiation.
//! - every child command, through its execution's child memory pool, which
//!   takes each charge from this budget too. A spawn that doesn't fit waits
//!   for room as it does for room in its own pool.
//!
//! A store that's already running is refused growth at once when there's no
//! room, as its guest's memory limit refuses it: it could otherwise wait on
//! memory only its own exit gives back. Memory is given back when the store
//! is dropped, since linear memory never shrinks.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

/// What a store is charged before its memories and tables: its fiber
/// stack and a conservative guess at its instances' metadata (`VMContext`s,
/// which live on the host heap outside linear memory).
pub(crate) const STORE_OVERHEAD: u64 = (1 << 20) + (4 << 20);

/// The process's budget, once installed.
static BUDGET: OnceLock<MemoryBudget> = OnceLock::new();

/// The memory every sandbox in the process may hold together. See the
/// [module docs](self).
#[derive(Debug)]
pub struct MemoryBudget {
    limit: u64,
    used: AtomicU64,
    /// The most a store has held once instantiated: what a new one reserves.
    started: AtomicU64,
    /// How long a store waits for room to be instantiated in.
    wait: Duration,
    /// Signalled whenever memory is given back.
    released: Notify,
}

/// [`MemoryBudget::install`] was called twice.
#[derive(Debug, thiserror::Error)]
#[error("a memory budget is already installed")]
#[non_exhaustive]
pub struct AlreadyInstalled;

impl MemoryBudget {
    /// Cap what this process's sandboxes hold together at `limit` bytes. A
    /// store waits up to `wait` for room to be instantiated in.
    ///
    /// Install it before creating any sandbox: memory held before is never
    /// charged to it.
    ///
    /// # Errors
    ///
    /// If a budget was installed already: there's one per process.
    pub fn install(limit: u64, wait: Duration) -> Result<&'static Self, AlreadyInstalled> {
        let mut installed = false;
        let budget = BUDGET.get_or_init(|| {
            installed = true;
            Self {
                limit,
                used: AtomicU64::new(0),
                started: AtomicU64::new(0),
                wait,
                released: Notify::new(),
            }
        });
        installed.then_some(budget).ok_or(AlreadyInstalled)
    }

    /// The process's budget, if one is installed.
    #[must_use]
    pub fn global() -> Option<&'static Self> {
        BUDGET.get()
    }

    /// The most the process's sandboxes may hold together.
    #[must_use]
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// What they hold now.
    #[must_use]
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// What a new execution's store reserves: the most one has held once
    /// instantiated (0 until one has been).
    #[must_use]
    pub fn store_start(&self) -> u64 {
        self.started.load(Ordering::Relaxed)
    }

    fn try_take(&self, bytes: u64) -> bool {
        bytes == 0
            || self
                .used
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(bytes).filter(|&u| u <= self.limit)
                })
                .is_ok()
    }

    fn give(&self, bytes: u64) {
        if bytes > 0 {
            // Saturating: a child pool installed before the budget gives back
            // what it never took from it.
            let _ = self
                .used
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    Some(used.saturating_sub(bytes))
                });
            self.released.notify_waiters();
        }
    }

    /// Wait until `bytes` fit, up to the installed wait.
    async fn take_or_wait(&self, bytes: u64) -> bool {
        if bytes > self.limit {
            return false;
        }
        let until = tokio::time::Instant::now() + self.wait;
        loop {
            let mut released = std::pin::pin!(self.released.notified());
            released.as_mut().enable();
            if self.try_take(bytes) {
                return true;
            }
            if tokio::time::timeout_at(until, released).await.is_err() {
                return self.try_take(bytes);
            }
        }
    }
}

/// Whether `bytes` are more than the process's whole budget: no release can
/// make room for them.
pub(crate) fn never_fits(bytes: u64) -> bool {
    MemoryBudget::global().is_some_and(|budget| bytes > budget.limit)
}

/// Take `bytes` from the process's budget, if one is installed and they fit.
pub(crate) fn take(bytes: u64) -> bool {
    MemoryBudget::global().is_none_or(|budget| budget.try_take(bytes))
}

/// Give `bytes` back to the process's budget.
pub(crate) fn give(bytes: u64) {
    if let Some(budget) = MemoryBudget::global() {
        budget.give(bytes);
    }
}

/// Resolves the next time memory is given back to the process's budget,
/// registered as soon as it's made; never, if there's no budget.
pub(crate) async fn released() {
    match MemoryBudget::global() {
        Some(budget) => budget.released.notified().await,
        None => std::future::pending().await,
    }
}

/// A store's share of the process's budget, given back when it's dropped.
/// Inert when no budget is installed.
#[derive(Debug, Default)]
pub(crate) struct Share {
    /// What it holds: its reservation, or what it uses once that's more.
    held: u64,
    /// What it uses.
    used: u64,
}

impl Share {
    /// Before instantiation: charge [`STORE_OVERHEAD`] and reserve what
    /// stores have started with, waiting for room. `false` if there was
    /// none in time.
    pub(crate) async fn reserve_start(&mut self) -> bool {
        let Some(budget) = MemoryBudget::global() else {
            return true;
        };
        let bytes = STORE_OVERHEAD.max(budget.store_start());
        if !budget.take_or_wait(bytes).await {
            return false;
        }
        self.held += bytes;
        self.used += STORE_OVERHEAD;
        true
    }

    /// After instantiation: teach the budget what this store started with,
    /// and give back what its reservation held beyond that.
    pub(crate) fn started(&mut self) {
        if let Some(budget) = MemoryBudget::global() {
            budget.started.fetch_max(self.used, Ordering::Relaxed);
            budget.give(self.held.saturating_sub(self.used));
            self.held = self.held.min(self.used);
        }
    }

    /// Use `bytes` more, taking what its reservation doesn't cover, if
    /// that fits.
    pub(crate) fn grow(&mut self, bytes: u64) -> bool {
        let Some(budget) = MemoryBudget::global() else {
            return true;
        };
        let used = self.used.saturating_add(bytes);
        let extra = used.saturating_sub(self.held);
        if !budget.try_take(extra) {
            return false;
        }
        self.held += extra;
        self.used = used;
        true
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        give(self.held);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// nextest runs each test in its own process, so each may install the
    /// process's one budget.
    #[tokio::test]
    async fn shares_wait_for_room_and_give_it_back() {
        let budget = MemoryBudget::install(STORE_OVERHEAD * 2, Duration::from_millis(200))
            .expect("first install");
        assert!(MemoryBudget::install(1, Duration::ZERO).is_err());

        let mut a = Share::default();
        assert!(a.reserve_start().await);
        assert!(a.grow(STORE_OVERHEAD / 2));
        a.started();
        assert_eq!(budget.store_start(), STORE_OVERHEAD * 3 / 2);
        assert_eq!(budget.used(), STORE_OVERHEAD * 3 / 2);

        // A second store reserves what the first started with: no room,
        // until the first is dropped.
        let mut b = Share::default();
        let start = tokio::time::Instant::now();
        assert!(!b.reserve_start().await, "no room");
        assert!(start.elapsed() >= Duration::from_millis(200), "it waited");
        assert!(
            !a.grow(STORE_OVERHEAD),
            "a running store is refused at once"
        );

        let waiting = tokio::spawn(async move {
            let mut b = Share::default();
            b.reserve_start().await.then_some(b)
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(a);
        let b = waiting.await.unwrap().expect("room once a was dropped");
        assert_eq!(budget.used(), STORE_OVERHEAD * 3 / 2);
        drop(b);
        assert_eq!(budget.used(), 0);
    }
}
