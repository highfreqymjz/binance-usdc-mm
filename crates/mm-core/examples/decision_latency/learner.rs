//! The Learner's structural exit and order evidence builders, included
//! verbatim from the Trader sources.

pub use mm_core::{
    Result,
    control::{interval::Interval, model::{Model, Watermark}},
    engine::State,
    joint::controller::fingerprint,
    risk::OperatingAuthorization,
};
#[path = "../../../exchange-connectors/src/model_lifecycle/learner/exit_value.rs"]
mod exit_value;
#[path = "../../../exchange-connectors/src/model_lifecycle/learner/order_value.rs"]
mod order_value;

pub fn exit_rows(
    state: &State, model: &Model, through: &Watermark,
    funding: &mm_core::control::snapshot::HorizonFundingEvidence, mandate: &OperatingAuthorization,
    mark_variation: Option<f64>, price_response: Option<&mm_core::joint::response::PriceResponse>,
) -> Result<(mm_core::control::terminal::TerminalExitScope, Vec<mm_core::control::terminal::TerminalExitRow>)> {
    exit_value::rows(state, model, through, funding, mandate, mark_variation, price_response)
}

pub fn order_evidence(
    state: &State, model: &Model, through: &Watermark,
    funding: &mm_core::control::snapshot::HorizonFundingEvidence,
    rows: &[mm_core::control::terminal::TerminalExitRow], mandate: &OperatingAuthorization,
    mark_variation: Option<f64>,
) -> Result<mm_core::control::snapshot::OrderContinuationEvidence> {
    order_value::structural_evidence(state, model, through, funding, rows, mandate, mark_variation)
}
