//! Process-local cumulative wall times, enabled only by the isolated research CLI.
use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    time::Instant,
};

static ENABLED: AtomicBool = AtomicBool::new(false);
pub fn enable() {
    ENABLED.store(true, Relaxed);
}

pub(super) struct Cost {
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
    pub(super) fn start(&'static self) -> Option<Span> {
        ENABLED.load(Relaxed).then(|| Span(self, Instant::now()))
    }
    fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({"calls":self.calls.load(Relaxed), "total_ns":self.total.load(Relaxed),
            "max_ns":self.peak.load(Relaxed)})
    }
}
pub(super) struct Span(&'static Cost, Instant);
impl Drop for Span {
    fn drop(&mut self) {
        let dt = self.1.elapsed().as_nanos() as u64;
        self.0.total.fetch_add(dt, Relaxed);
        self.0.peak.fetch_max(dt, Relaxed);
        self.0.calls.fetch_add(1, Relaxed);
    }
}
pub(super) static FISHER: Cost = Cost::new();
pub(super) static BACKTRACK: Cost = Cost::new();
pub(super) static DIRECTION: Cost = Cost::new();
pub(super) static FACE: Cost = Cost::new();
pub(super) static SHAPE: Cost = Cost::new();
pub(super) static FIT: Cost = Cost::new();
pub(super) static UPDATE: Cost = Cost::new();
pub(super) static CROSS: Cost = Cost::new();
pub(super) static PROPAGATE: Cost = Cost::new();
pub(super) static CONTRACT: Cost = Cost::new();

pub fn snapshot() -> serde_json::Value {
    serde_json::json!({"fit":FIT.snapshot(),
        "fisher_pass":FISHER.snapshot(), "backtrack_likelihood":BACKTRACK.snapshot(),
        "fisher_direction":DIRECTION.snapshot(), "face_in_direction":FACE.snapshot(),
        "shape_covariance":SHAPE.snapshot(), "update":UPDATE.snapshot(),
        "cross_in_update":CROSS.snapshot(), "propagate":PROPAGATE.snapshot(),
        "contract_in_propagate":CONTRACT.snapshot()})
}
