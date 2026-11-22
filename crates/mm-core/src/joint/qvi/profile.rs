//! What one decision's Bellman work consisted of, counted on the thread
//! that ran it. Diagnostic only: nothing here is journaled, compared or
//! read by the solver, so a decision and its replay are the same with or
//! without a reader. The service resets the counters before a decision and
//! takes them after it.
use serde::Serialize;
use std::cell::Cell;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Counters {
    /// Sparse Bellman graphs solved (root comparisons, prefixes,
    /// continuation cuts, disposal problems alike).
    pub solves: u64,
    /// Graph slots reserved: distinct (time, state) keys expanded or stored
    /// as leaves, summed over the solves.
    pub nodes: u64,
    /// Lookups answered by a slot the same solve had already reserved.
    pub memo_hits: u64,
    /// Solves that ended at a state, action, outcome or depth capacity.
    pub compute_deadlines: u64,
    /// Cuts answered from a decision-local, release, or cross-event entry.
    pub continuation_reuses: u64,
    pub continuation_release_hits: u64,
    pub continuation_cross_event_hits: u64,
    pub continuation_local_hits: u64,
    pub continuation_solve_budget_misses: u64,
    pub continuation_solves: u64,
}

thread_local! {
    static COUNTERS: Cell<Counters> = const { Cell::new(Counters {
        solves: 0,
        nodes: 0,
        memo_hits: 0,
        compute_deadlines: 0,
        continuation_reuses: 0,
        continuation_release_hits: 0,
        continuation_cross_event_hits: 0,
        continuation_local_hits: 0,
        continuation_solve_budget_misses: 0,
        continuation_solves: 0,
    }) };
}

pub fn reset() {
    COUNTERS.with(|counters| counters.set(Counters::default()));
}
/// The counts since the last `reset` on this thread.
pub fn take() -> Counters {
    COUNTERS.with(|counters| counters.replace(Counters::default()))
}
pub(crate) fn count(update: impl FnOnce(&mut Counters)) {
    COUNTERS.with(|counters| {
        let mut value = counters.get();
        update(&mut value);
        counters.set(value);
    });
}
