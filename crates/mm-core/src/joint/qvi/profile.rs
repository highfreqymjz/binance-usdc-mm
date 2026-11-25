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

/// Where a decision's (or a filter step's) wall time went, by stage: the
/// inclusive nanoseconds and the call count of each instrumented stage on
/// this thread since the last `reset_stages`. Stages nest (a first arrival
/// contains its point rows), so the times are inclusive and do not add up.
/// Diagnostic only, like `Counters`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Stage {
    /// `SparseInformationModel` solves (`qvi::solve_sparse`).
    BellmanSolve,
    /// Building and binding the rooted window's action menu.
    ActionMenu,
    /// One wait action's first-arrival law (`wait_action_raw_on_mesh`).
    FirstArrival,
    /// The continuous (diffusion / cubature) endpoint of a propagation step.
    ContinuousEndpoint,
    /// The uniformized point rows of a propagation step.
    PointRows,
    /// Observable emission rates (`predicted_emissions`).
    Emissions,
    /// Order forecasts (`bundle_outcome`).
    Forecast,
    /// Online frontier compilation (`Artifact::extend_frontier`).
    FrontierExtension,
    /// Compiled-row eviction (`Artifact::evict_rows`).
    RowEviction,
    /// The readiness certificate of a candidate.
    Readiness,
    /// One evidence step of the filter (`condition_joint_observation`).
    FilterStep,
    /// One row application of a uniformized step (`visit_joint_point_row_with`).
    PointRowVisit,
    /// Insertions into a posterior measure (`JointBranchMeasure::insert`).
    MeasureInsert,
    /// Counted only: Poisson terms of uniformized steps.
    UniformTerm,
    PhysicalRowGenerated,
    PhysicalRowReused,
    /// Counted only: physical event rows a hidden-jump visit examined.
    EventRowScanned,
    /// Counted only: of those, rows whose guards enabled them.
    EventRowEnabled,
    /// One physical event's successors (`joint_physical_path`).
    PhysicalPath,
    /// The reset of one physical successor (`Reset::apply`).
    ResetApply,
    /// One branch's total jump hazard (`joint_hazard_at`).
    Hazard,
    /// The hidden-jump successors of one source (`joint_hidden_jumps`).
    HiddenJumps,
}
const STAGES: usize = 22;
impl Stage {
    fn index(self) -> usize {
        self as usize
    }
    const ALL: [Stage; STAGES] = [
        Stage::BellmanSolve,
        Stage::ActionMenu,
        Stage::FirstArrival,
        Stage::ContinuousEndpoint,
        Stage::PointRows,
        Stage::Emissions,
        Stage::Forecast,
        Stage::FrontierExtension,
        Stage::RowEviction,
        Stage::Readiness,
        Stage::FilterStep,
        Stage::PointRowVisit,
        Stage::MeasureInsert,
        Stage::UniformTerm,
        Stage::PhysicalRowGenerated,
        Stage::PhysicalRowReused,
        Stage::EventRowScanned,
        Stage::EventRowEnabled,
        Stage::PhysicalPath,
        Stage::ResetApply,
        Stage::Hazard,
        Stage::HiddenJumps,
    ];
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct StageTime {
    pub calls: u64,
    pub nanoseconds: u64,
}
thread_local! {
    static STAGE_TIMES: Cell<[StageTime; STAGES]> = const { Cell::new([StageTime { calls: 0, nanoseconds: 0 }; STAGES]) };
}
/// A running stage: adds its elapsed time when dropped.
pub struct StageTimer {
    stage: Stage,
    started: std::time::Instant,
}
impl Drop for StageTimer {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        STAGE_TIMES.with(|cell| {
            let mut times = cell.get();
            let entry = &mut times[self.stage.index()];
            entry.calls = entry.calls.saturating_add(1);
            entry.nanoseconds = entry.nanoseconds.saturating_add(elapsed);
            cell.set(times);
        });
    }
}
/// Time `stage` until the returned timer is dropped.
pub fn stage(stage: Stage) -> StageTimer {
    StageTimer { stage, started: std::time::Instant::now() }
}
/// Count one occurrence of `stage` with no time.
pub fn tally(stage: Stage) {
    STAGE_TIMES.with(|cell| {
        let mut times = cell.get();
        times[stage.index()].calls = times[stage.index()].calls.saturating_add(1);
        cell.set(times);
    });
}
pub fn reset_stages() {
    STAGE_TIMES.with(|cell| cell.set([StageTime::default(); STAGES]));
}
/// The stage times since the last `reset_stages` on this thread, by stage.
pub fn take_stages() -> Vec<(Stage, StageTime)> {
    let times = STAGE_TIMES.with(|cell| cell.replace([StageTime::default(); STAGES]));
    Stage::ALL.iter().map(|s| (*s, times[s.index()])).filter(|(_, t)| t.calls > 0).collect()
}
