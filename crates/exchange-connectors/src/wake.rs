//! Waking the service thread out of its idle park (#409 K0).
//!
//! The service loop parks when a turn found nothing to do. Stream workers
//! wake it with a record in the ingress queue; everything else that the loop
//! only learns of by looking (a finished decision, a durable order attempt,
//! a venue response) wakes it through a `Waker`, so the next turn starts
//! when the result exists instead of when the park times out.
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

const ACTIVE: u8 = 0;
const ARMED: u8 = 1;
const PENDING: u8 = 2;

#[derive(Clone, Debug)]
pub(crate) struct Waker {
    thread: std::thread::Thread,
    state: Arc<AtomicU8>,
}

impl Waker {
    /// A waker of the calling thread.
    pub(crate) fn current() -> Self {
        Self {
            thread: std::thread::current(),
            state: Arc::default(),
        }
    }
    /// A result is ready: the thread's next `park` returns at once.
    pub(crate) fn wake(&self) {
        // Only the first arrival after arming needs an OS wake. A release
        // on every arrival publishes the work even when signals coalesce.
        if self.state.swap(PENDING, Ordering::AcqRel) == ARMED {
            self.thread.unpark();
        }
    }

    /// Arm before checking both queues. Work published before arming
    /// cancels sleep, and work published afterwards leaves a park token.
    pub(crate) fn park(&self, timeout: std::time::Duration, queued: impl FnOnce() -> bool) {
        let pending = self.state.swap(ARMED, Ordering::AcqRel) == PENDING;
        if !queued() && !pending && !timeout.is_zero() {
            std::thread::park_timeout(timeout);
        }
        // A racing notification must survive into the next turn.
        let _ = self
            .state
            .compare_exchange(ARMED, ACTIVE, Ordering::AcqRel, Ordering::Acquire);
    }
}
