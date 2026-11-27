//! Diagnostic timings and event counts on the decision worker thread.
use serde::{Deserialize, Serialize};
use std::cell::Cell;

/// Where a decision's (or a filter step's) wall time went, by stage: the
/// inclusive nanoseconds and the call count of each instrumented stage on
/// this thread since the last `reset_stages`. Stages nest (a first arrival
/// contains its point rows), so the times are inclusive and do not add up.
/// Diagnostic only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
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
const STAGES: usize = Stage::ALL.len();
impl Stage {
    fn index(self) -> usize {
        self as usize
    }
    const ALL: &'static [Stage] = &[
        Stage::ActionMenu,
        Stage::FirstArrival,
        Stage::ContinuousEndpoint,
        Stage::PointRows,
        Stage::Emissions,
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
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
