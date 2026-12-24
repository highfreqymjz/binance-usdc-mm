//! Process-local cumulative wall times, enabled only by the isolated research CLI.
use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    time::{Duration, Instant},
};

static ENABLED: AtomicBool = AtomicBool::new(false);
pub fn enable() {
    ENABLED.store(true, Relaxed);
}

thread_local! {
    static MUTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Work repeated on another thread is not counted twice while this lives.
pub(crate) struct Mute(bool);
pub(crate) fn mute() -> Mute {
    Mute(MUTED.replace(true))
}
impl Drop for Mute {
    fn drop(&mut self) { MUTED.set(self.0); }
}

pub(crate) struct Cost {
    calls: AtomicU64,
    total: AtomicU64,
    peak: AtomicU64,
}

impl Cost {
    const fn new() -> Self {
        Self {
            calls: AtomicU64::new(0),
            total: AtomicU64::new(0),
            peak: AtomicU64::new(0),
        }
    }
    pub(crate) fn start(&'static self) -> Option<Span> {
        (ENABLED.load(Relaxed) && !MUTED.get()).then(|| Span(self, Instant::now()))
    }
    pub(crate) fn add(&self, elapsed: Duration) {
        if ENABLED.load(Relaxed) && !MUTED.get() { self.note(elapsed); }
    }
    fn note(&self, elapsed: Duration) {
        let dt = elapsed.as_nanos() as u64;
        self.total.fetch_add(dt, Relaxed);
        self.peak.fetch_max(dt, Relaxed);
        self.calls.fetch_add(1, Relaxed);
    }
    fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({"calls":self.calls.load(Relaxed), "total_ns":self.total.load(Relaxed),
            "max_ns":self.peak.load(Relaxed)})
    }
}
pub(crate) struct Span(&'static Cost, Instant);
impl Drop for Span {
    fn drop(&mut self) {
        self.0.note(self.1.elapsed());
    }
}
pub(crate) static FISHER: Cost = Cost::new();
pub(crate) static BACKTRACK: Cost = Cost::new();
pub(crate) static DIRECTION: Cost = Cost::new();
pub(crate) static SWEEP: Cost = Cost::new();
pub(crate) static SHAPE: Cost = Cost::new();
pub(crate) static FIT: Cost = Cost::new();
pub(crate) static UPDATE: Cost = Cost::new();
pub(crate) static CROSS: Cost = Cost::new();
pub(crate) static PROPAGATE: Cost = Cost::new();
pub(crate) static CONTRACT: Cost = Cost::new();

pub(crate) static REDUCE: Cost = Cost::new();
pub(crate) static DERIVE: Cost = Cost::new();
pub(crate) static FAIR: Cost = Cost::new();
pub(crate) static COPY: Cost = Cost::new();
pub(crate) static COMMIT: Cost = Cost::new();
pub fn snapshot() -> serde_json::Value {
    serde_json::json!({"core_commit":COMMIT.snapshot(),"core_copy":COPY.snapshot(),"core_reduce":REDUCE.snapshot(),"core_derive":DERIVE.snapshot(),"core_fair":FAIR.snapshot(),"fit":FIT.snapshot(),
        "fisher_pass":FISHER.snapshot(), "backtrack_likelihood":BACKTRACK.snapshot(),
        "fisher_direction":DIRECTION.snapshot(), "projection_sweep":SWEEP.snapshot(),
        "shape_covariance":SHAPE.snapshot(), "update":UPDATE.snapshot(),
        "cross_in_update":CROSS.snapshot(), "propagate":PROPAGATE.snapshot(),
        "contract_in_propagate":CONTRACT.snapshot()})
}
