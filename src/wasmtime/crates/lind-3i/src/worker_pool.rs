//! Synchronous worker leases for grate execution. No background threads.
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, TryLockError};

// One atomic orders admission, worker returns, and waiter registration.
// Low 32 bits count admitted calls (including waiters), the next 31 count
// sleepers, and the top bit closes admission. Counts are bounded by the
// number of live host stack frames.
const CALLS: u64 = u32::MAX as u64;
const WAITER: u64 = 1 << 32;
const CLOSED: u64 = 1 << 63;

thread_local! {
    // Spread concurrent threads across workers and reuse a warm Store.
    // This is just a hint: it never pins a worker or a handler to a thread.
    static PREFERRED: usize = {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed)
    };
}

/// Each lock leases one worker. Only callers waiting for a worker or
/// draining the pool need to synchronize through the shared mutex.
pub(super) struct WorkerPool<W> {
    workers: Vec<Mutex<W>>,
    state: AtomicU64,
    wait_lock: Mutex<()>,
    available: Condvar,
    idle: Condvar,
}

impl<W> WorkerPool<W> {
    pub(super) fn new(workers: Vec<W>) -> Self {
        assert!(!workers.is_empty());
        Self {
            workers: workers.into_iter().map(Mutex::new).collect(),
            state: AtomicU64::new(0),
            wait_lock: Mutex::new(()),
            available: Condvar::new(),
            idle: Condvar::new(),
        }
    }

    fn try_worker(&self) -> Option<MutexGuard<'_, W>> {
        let start = PREFERRED.with(|id| id % self.workers.len());
        let (before, after) = self.workers.split_at(start);
        after
            .iter()
            .chain(before)
            .find_map(|worker| match worker.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::WouldBlock) => None,
                Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            })
    }

    #[cold]
    fn wait_for_worker(&self) -> MutexGuard<'_, W> {
        let mut lock = self.wait_lock.lock().unwrap();
        // Publish before rechecking. A return either precedes this RMW
        // (we see the unlock), or sees a waiter and takes wait_lock before
        // notifying. Never sleep between a missed unlock and a missed wake.
        self.state.fetch_add(WAITER, Ordering::AcqRel);
        loop {
            if let Some(worker) = self.try_worker() {
                self.state.fetch_sub(WAITER, Ordering::AcqRel);
                return worker;
            }
            lock = self.available.wait(lock).unwrap();
        }
    }

    /// Previously admitted calls, including blocked callers, still drain.
    pub(super) fn begin_shutdown(&self) {
        self.state.fetch_or(CLOSED, Ordering::AcqRel);
    }

    pub(super) fn wait_for_idle(&self) {
        let mut lock = self.wait_lock.lock().unwrap();
        self.state.fetch_add(WAITER, Ordering::AcqRel);
        while self.state.load(Ordering::Acquire) & CALLS != 0 {
            lock = self.idle.wait(lock).unwrap();
        }
        self.state.fetch_sub(WAITER, Ordering::AcqRel);
    }

    /// Return None if shutdown has already closed admission.
    #[inline(always)]
    pub(super) fn with_worker<R>(&self, run: impl FnOnce(&mut W) -> R) -> Option<R> {
        let previous = self.state.fetch_add(1, Ordering::AcqRel);
        let _active = ActiveCallGuard(self);
        if previous & CLOSED != 0 {
            return None;
        }
        // Drop the worker lock before ActiveCallGuard signals availability.
        let mut worker = self.try_worker().unwrap_or_else(|| self.wait_for_worker());
        Some(run(&mut worker))
    }
}

struct ActiveCallGuard<'a, W>(&'a WorkerPool<W>);

impl<W> Drop for ActiveCallGuard<'_, W> {
    fn drop(&mut self) {
        let pool = self.0;
        let previous = pool.state.fetch_sub(1, Ordering::AcqRel);
        if previous & !(CALLS | CLOSED) != 0 {
            let _lock = pool.wait_lock.lock().unwrap();
            pool.available.notify_one();
            if previous & CALLS == 1 {
                pool.idle.notify_all();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn nested_call_leases_a_different_worker() {
        let pool = WorkerPool::new(vec![1, 2]);
        pool.with_worker(|outer| {
            pool.with_worker(|inner| assert_ne!(outer, inner)).unwrap();
        })
        .unwrap();
    }

    #[test]
    fn shutdown_drains_admitted_waiters_and_rejects_new_work() {
        let pool = WorkerPool::new(vec![0]);
        thread::scope(|scope| {
            pool.with_worker(|worker| {
                *worker = 1;
                for _ in 0..4 {
                    scope.spawn(|| pool.with_worker(|w| *w += 1).unwrap());
                }
                while pool.state.load(Ordering::Acquire) / WAITER < 4 {
                    thread::yield_now();
                }
                pool.begin_shutdown();
                assert!(pool.with_worker(|_| ()).is_none());
                scope.spawn(|| {
                    pool.wait_for_idle();
                    assert_eq!(*pool.workers[0].lock().unwrap(), 5);
                });
            })
            .unwrap();
        });
    }

    #[test]
    fn concurrent_callers_reuse_all_capacity() {
        let pool = WorkerPool::new(vec![0, 0]);
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..5000 {
                        pool.with_worker(|w| *w += 1).unwrap();
                    }
                });
            }
        });
        assert_eq!(
            pool.workers
                .iter()
                .map(|w| *w.lock().unwrap())
                .sum::<usize>(),
            40000
        );
    }
}
