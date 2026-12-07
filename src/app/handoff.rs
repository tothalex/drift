//! A background result that reaches exactly one of two takers: the UI
//! thread, which waits a moment for it so that fast work never shows a
//! "loading" state, or — once that wait is over — the event channel.
//! The result changes hands under one lock, so it can't reach both, or
//! neither.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

pub struct Handoff<T> {
    slot: Mutex<Slot<T>>,
    done: Condvar,
}

enum Slot<T> {
    /// Nobody is waiting: the work was never watched, or its waiter
    /// gave up.
    Unwatched,
    Waiting,
    Done(T),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<T> Handoff<T> {
    /// For work somebody is about to [`wait`](Self::wait) on.
    pub fn watched() -> Arc<Handoff<T>> {
        Handoff::new(Slot::Waiting)
    }

    /// For work nobody waits on; its result is the channel's.
    pub fn unwatched() -> Arc<Handoff<T>> {
        Handoff::new(Slot::Unwatched)
    }

    fn new(slot: Slot<T>) -> Arc<Handoff<T>> {
        Arc::new(Handoff {
            slot: Mutex::new(slot),
            done: Condvar::new(),
        })
    }

    /// Start waiting on work that is already under way. Only sound while
    /// the worker can't be settling it — the caller holds whatever lock
    /// the worker settles under.
    pub fn watch(&self) {
        *lock(&self.slot) = Slot::Waiting;
    }

    /// The result, if it comes within `budget`; after that it is no
    /// longer waited for.
    pub fn wait(&self, budget: Duration) -> Option<T> {
        let (mut slot, _) = self
            .done
            .wait_timeout_while(lock(&self.slot), budget, |slot| {
                matches!(slot, Slot::Waiting)
            })
            .unwrap_or_else(PoisonError::into_inner);
        match std::mem::replace(&mut *slot, Slot::Unwatched) {
            Slot::Done(result) => Some(result),
            Slot::Waiting | Slot::Unwatched => None,
        }
    }

    /// Hand the result to the waiter; gives it back when nobody waits.
    pub fn settle(&self, result: T) -> Option<T> {
        let mut slot = lock(&self.slot);
        if !matches!(*slot, Slot::Waiting) {
            return Some(result);
        }
        *slot = Slot::Done(result);
        self.done.notify_one();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_reaches_the_waiter_or_the_channel_never_both() {
        // The waiter gave up first: the worker keeps the result to send.
        let handoff = Handoff::watched();
        assert_eq!(handoff.wait(Duration::ZERO), None);
        assert_eq!(handoff.settle(7), Some(7));

        // The worker finished first: the waiter takes it.
        let handoff = Handoff::watched();
        assert_eq!(handoff.settle(7), None);
        assert_eq!(handoff.wait(Duration::ZERO), Some(7));

        // Work nobody watches is the channel's — until somebody starts
        // watching it while it is still under way.
        let handoff = Handoff::unwatched();
        assert_eq!(handoff.settle(7), Some(7));
        let handoff = Handoff::unwatched();
        handoff.watch();
        assert_eq!(handoff.settle(7), None);
        assert_eq!(handoff.wait(Duration::ZERO), Some(7));
    }

    #[test]
    fn a_wait_ends_as_soon_as_the_result_is_in() {
        let handoff = Handoff::watched();
        let worker = Arc::clone(&handoff);
        let settled = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            worker.settle("done").is_none()
        });
        assert_eq!(handoff.wait(Duration::from_secs(30)), Some("done"));
        assert!(settled.join().unwrap());
    }
}
