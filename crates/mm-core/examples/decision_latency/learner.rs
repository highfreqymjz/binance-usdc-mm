//! The Learner's structural exit and order evidence builders, included
//! verbatim from the Trader sources.

pub use serde::{Deserialize, Serialize};
pub use std::collections::BTreeMap;
pub use mm_core::{
    Result,
    control::{interval::Interval, model::{Model, Watermark}},
    engine::State,
    joint::controller::fingerprint,
    risk::OperatingAuthorization,
};
// The Learner's own reporting methods have no caller here.
#[allow(dead_code)]
#[path = "../../../exchange-connectors/src/model_lifecycle/learner/exit_value.rs"]
mod exit_value;
#[path = "../../../exchange-connectors/src/model_lifecycle/learner/order_value.rs"]
mod order_value;

/// The exit rows with the public disposal depth law learned from
/// `observations` record by record, after the solve required its funded
/// domain (`require`), on the solve's work budget as the Learner runs it.
/// Returns the rows and the seconds `rows` took.
#[allow(clippy::too_many_arguments)]
pub fn exit_rows(
    observations: &[State], state: &State, model: &Model, through: &Watermark,
    funding: &mm_core::control::snapshot::HorizonFundingEvidence,
    mark_variance_point: Option<f64>, price_response: Option<&mm_core::joint::response::PriceResponse>,
    maximum_solver_work: usize, check: fn(usize) -> Result<()>,
) -> Result<((mm_core::control::terminal::TerminalExitScope, Vec<mm_core::control::terminal::TerminalExitRow>), f64)> {
    let (lattice, _) = state.funded_continuation_domain(state.clock_ns, model.support.maximum_inventory_lots)?;
    let mut depth = exit_value::ExitDepthLaw::default();
    depth.require(lattice.start().unsigned_abs().max(lattice.end().unsigned_abs()) as usize);
    for observed in observations {
        depth.observe(observed);
    }
    let started = std::time::Instant::now();
    let mut work = mm_core::control::inventory::ResourceLimitedWork::new(
        maximum_solver_work, check, started,
        mm_core::control::inventory::ResourceLimitedWork::budget(state.clock_ns, funding.operating_end_ns),
    )?;
    let rows = exit_value::rows(state, model, through, funding, mark_variance_point, price_response, &depth, None, &mut work)?;
    Ok((rows, started.elapsed().as_secs_f64()))
}

pub fn order_evidence(
    state: &State, model: &Model, through: &Watermark,
    funding: &mm_core::control::snapshot::HorizonFundingEvidence,
    rows: &[mm_core::control::terminal::TerminalExitRow], mandate: &OperatingAuthorization,
    mark_variation: Option<f64>,
) -> Result<mm_core::control::snapshot::OrderContinuationEvidence> {
    order_value::structural_evidence(state, model, through, funding, rows, mandate, mark_variation)
}
