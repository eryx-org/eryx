//! What the two kinds of guest filesystem share: a filesystem guest served
//! as a storage ([`crate::GuestFsStorage`]) and a filesystem plugin whose
//! descriptors are routed to it ([`crate::FsPlugin`]). Both run a guest in a
//! store of its own, with a memory limit, and carry each call into it to its
//! end.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::future::BoxFuture;
use wasmtime::ResourceLimiter;

use crate::error::{VfsError, VfsResult};

/// Bounds the guest's memory, and remembers the most it had.
pub(crate) struct Memory {
    pub(crate) limit: usize,
    pub(crate) peak: usize,
}

impl ResourceLimiter for Memory {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.limit {
            return Ok(false);
        }
        self.peak = self.peak.max(desired);
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        _desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        // A table's entries are a few bytes each, and the guest's own
        // maximum bounds them.
        Ok(true)
    }
}

/// What every call into a guest that stopped fails with.
pub(crate) fn stopped() -> VfsError {
    VfsError::Io("the filesystem has stopped".to_string())
}

/// An operation on the filesystem guest that, once begun, is carried to its
/// end whatever becomes of whoever asked for it.
///
/// It runs where it is first polled, and most operations finish there. One
/// that can't (the guest is busy with another, its storage has to be
/// waited for, it has computed for a while) is handed to a task of its own
/// at that point, and what is awaited from then on is the task. So an
/// operation never depends on its caller to make progress: a caller that
/// stops polling it, as a stream does between a write and the next time
/// its program looks, or one that goes away, holds up nothing and leaves
/// nothing half done. A guest left part-way through a call could not be
/// used again, and a run that was cut short would lose what it had not
/// yet synced.
pub(crate) struct Carried<T: Send + 'static> {
    /// The operation, until it is first polled.
    pub(crate) operation: Option<BoxFuture<'static, VfsResult<T>>>,
    /// The task that took it over, if it did not finish there and then.
    pub(crate) task: Option<tokio::task::JoinHandle<VfsResult<T>>>,
    pub(crate) runtime: tokio::runtime::Handle,
}

impl<T: Send + 'static> Future for Carried<T> {
    type Output = VfsResult<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<VfsResult<T>> {
        if let Some(mut operation) = self.operation.take() {
            if let Poll::Ready(result) = operation.as_mut().poll(cx) {
                return Poll::Ready(result);
            }
            self.task = Some(self.runtime.spawn(operation));
        }
        let Some(task) = self.task.as_mut() else {
            // Polled again after it finished.
            return Poll::Pending;
        };
        let joined = match Pin::new(task).poll(cx) {
            Poll::Ready(joined) => joined,
            Poll::Pending => return Poll::Pending,
        };
        self.task = None;
        Poll::Ready(match joined {
            Ok(result) => result,
            // A bug in the operation is its caller's to hear of, as it
            // would have been had it run there.
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            // The runtime is shutting down, and the guest with it.
            Err(_) => Err(stopped()),
        })
    }
}
