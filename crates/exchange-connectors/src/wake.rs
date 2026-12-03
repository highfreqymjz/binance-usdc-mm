//! Waking the service thread out of its idle park (#409 K0).
//!
//! The service loop parks when a turn found nothing to do. Stream workers
//! wake it with a record in the ingress queue; everything else that the loop
//! only learns of by looking (a finished decision, a durable order attempt,
//! a venue response) wakes it through a `Waker`, so the next turn starts
//! when the result exists instead of when the park times out.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Debug)]
pub(crate) struct Waker {
    thread: std::thread::Thread,
    pending: Arc<AtomicBool>,
}

impl Waker {
    /// A waker of the calling thread.
    pub(crate) fn current() -> Self {
        Self { thread: std::thread::current(), pending: Arc::default() }
    }
    /// A result is ready: the thread's next `park` returns at once.
    pub(crate) fn wake(&self) {
        self.pending.store(true, Ordering::Release);
        self.thread.unpark();
    }
    /// A record was queued for the thread: only end its park. The queue
    /// itself tells the thread what arrived.
    pub(crate) fn unpark(&self) {
        self.thread.unpark();
    }
    /// Park the owning thread for at most `timeout` unless `queued` reports
    /// work or a wake arrived since the last park. Never loses a wake: the
    /// park token left by wakes the last turn already served is consumed
    /// first, and anything arriving after that sets a new one.
    pub(crate) fn park(&self, timeout: std::time::Duration, queued: impl FnOnce() -> bool) {
        std::thread::park_timeout(std::time::Duration::ZERO);
        if self.pending.swap(false, Ordering::AcqRel) || queued() {
            return;
        }
        std::thread::park_timeout(timeout);
        self.pending.store(false, Ordering::Release);
    }
}
