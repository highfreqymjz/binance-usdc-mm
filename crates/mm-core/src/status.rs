//! Inspectable deterministic core status; no remote metrics dependency.
use crate::{
    Result,
    engine::{CommandStatus, State},
};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub model_version: Option<u64>,
    pub calibration_version: Option<String>,
    pub model_fault: Option<String>,
    #[serde(default)]
    pub model_unavailable: Option<String>,
    #[serde(default)]
    pub model_outages: u64,
    pub unknown_model_errors: Vec<String>,
    pub authority_faults: std::collections::BTreeMap<String, String>,
    pub authority_sources: std::collections::BTreeMap<String, crate::input::AuthorityObservation>,
    pub missing_public_sources: Vec<String>,
    pub missing_authority_sources: Vec<String>,
    pub public_sources: std::collections::BTreeMap<String, crate::input::PublicCursor>,
    pub funding_forecast: Option<crate::facts::FundingForecast>,
    pub official_mark: Option<crate::facts::OfficialMark>,
    pub sequence: u64,
    pub clock_ns: u64,
    pub identity: crate::joint::controller::Identity,
    pub position: i64,
    pub equivalent_cash: i128,
    pub marked_wealth: Option<i128>,
    pub missing_fees: usize,
    pub active_orders: usize,
    pub pending_commands: usize,
    pub unknown_commands: usize,
    pub book_epoch: u64,
    pub book_sequence: u64,
    pub book_valid: bool,
    pub public_age_ns: u64,
    pub health_remaining_ns: Option<u64>,
    pub deadman_armed: bool,
    pub consumed_loss: i128,
    pub consumed_experiment: i128,
    pub recovery_issues: Vec<String>,
    pub halt_reasons: Vec<String>,
    pub continuous_model_hash: Option<String>,
    pub continuous_time: Option<f64>,
    pub risk_resources: Vec<f64>,
    pub supported_value_nodes: Option<usize>,
    pub last_action_readiness: Option<crate::joint::qvi_runtime::ReadinessCertificate>,
    pub readiness_disposition: Option<crate::joint::qvi_runtime::ReadinessDisposition>,
}
pub fn snapshot(state: &State, now_ns: u64) -> Result<Status> {
    if now_ns < state.clock_ns {
        return Err("status clock regression".into());
    }
    let mut safety = state.safety.clone();
    safety.tick(now_ns / 1_000_000)?;
    let marked_wealth = state
        .official_mark
        .as_ref()
        .map(|m| {
            state
                .ledger
                .risk_wealth(m.price_atoms, state.config.contract.money_decimals)
        })
        .transpose()?;
    Ok(Status {
        model_version: state
            .continuous
            .as_ref()
            .map(|a| a.model.identity.model_version),
        calibration_version: state
            .continuous
            .as_ref()
            .map(|a| a.model.calibration_version.clone()),
        model_fault: state.model_fault.clone(),
        model_unavailable: state.model_unavailable.clone(),
        model_outages: state.model_outages,
        unknown_model_errors: state.continuous.as_ref().map_or_else(
            || vec!["model_missing".into()],
            |a| {
                a.unknown_value_errors()
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            },
        ),
        authority_faults: state.authority_faults.clone(),
        authority_sources: state.authority_sources.clone(),
        missing_public_sources: [
            "public/depth",
            "public/aggTrade",
            "public/bookTicker",
            "public/markPrice",
        ]
        .into_iter()
        .filter(|source| !state.public_sources.contains_key(*source))
        .map(str::to_owned)
        .collect(),
        missing_authority_sources: ["/fapi/v1/exchangeInfo", "/fapi/v1/time"]
            .into_iter()
            .filter(|source| !state.authority_sources.contains_key(*source))
            .map(str::to_owned)
            .collect(),
        public_sources: state.public_sources.clone(),
        funding_forecast: state.funding_forecast.clone(),
        official_mark: state.official_mark.clone(),
        sequence: state.sequence,
        clock_ns: state.clock_ns,
        identity: state.config.contract.identity.clone(),
        position: state.ledger.position,
        equivalent_cash: state.ledger.cash_product_atoms,
        marked_wealth,
        missing_fees: state.ledger.missing_fees(),
        active_orders: state.orders.values().filter(|o| !o.order.terminal).count(),
        pending_commands: state
            .commands
            .values()
            .filter(|c| {
                matches!(
                    c.status,
                    CommandStatus::Waiting
                        | CommandStatus::Prepared
                        | CommandStatus::Attempted
                        | CommandStatus::Unknown
                )
            })
            .count(),
        unknown_commands: state
            .commands
            .values()
            .filter(|c| c.status == CommandStatus::Unknown)
            .count(),
        book_epoch: state.book.epoch,
        book_sequence: state.book.sequence,
        book_valid: state.book.invalid.is_none()
            && state
                .public_sources
                .get("public/depth")
                .is_none_or(|cursor| cursor.gap.is_none()),
        public_age_ns: now_ns.saturating_sub(state.book.receive_ns),
        health_remaining_ns: state
            .health
            .as_ref()
            .map(|h| h.valid_until_ns.saturating_sub(now_ns)),
        deadman_armed: safety.armed(),
        consumed_loss: safety.consumed_loss,
        consumed_experiment: safety.consumed_experiment,
        recovery_issues: state.recovery.as_ref().map_or_else(
            || vec!["reconciliation_required".into()],
            |r| r.issues.clone(),
        ),
        halt_reasons: state.halted.iter().cloned().collect(),
        continuous_model_hash: state
            .continuous
            .as_ref()
            .map(|a| a.value.model_version.clone()),
        continuous_time: state.continuous_time,
        risk_resources: state.continuous_resources.clone(),
        supported_value_nodes: state
            .continuous
            .as_ref()
            .and_then(|a| a.value.slices.last())
            .map(|s| s.supported.iter().filter(|v| **v).count()),
        last_action_readiness: state
            .last_action_assessment
            .as_ref()
            .map(|proposal| proposal.readiness.clone()),
        readiness_disposition: state
            .last_action_assessment
            .as_ref()
            .map(|proposal| proposal.readiness_disposition()),
    })
}
