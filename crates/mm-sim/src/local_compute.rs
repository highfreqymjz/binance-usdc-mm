//! Local Core-output consumer for wiring checks only.
//!
//! This module accepts a production Core Proposal and validates its released
//! output contract. It does not model a market, fill orders, or estimate PnL.
use exchange_connectors::Result;
use mm_core::joint::qvi_runtime::Proposal;

/// Consume a Core proposal through the same output Adapter boundary used by
/// Shadow. The report is an interface/state viability record, never strategy
/// or execution evidence.
pub fn consume_proposal(proposal: &Proposal) -> Result<serde_json::Value> {
    if proposal.artifact_hash.is_empty()
        || proposal.expires_ns <= proposal.now_ns
        || !proposal.decision.value.is_finite()
        || !proposal.decision.continuation_value.is_finite()
        || proposal
            .decision
            .advantage
            .is_some_and(|value| !value.is_finite())
        || proposal
            .decision
            .epsilon_a
            .is_some_and(|value| !value.is_finite() || value < 0.0)
        || proposal
            .decision
            .residual
            .is_some_and(|value| !value.is_finite())
    {
        return Err("Core proposal violates the local output contract".into());
    }
    proposal.plan.validate()?;
    let plan = serde_json::to_vec(&proposal.plan).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "consumer": "local_compute",
        "scope": "system_wiring_only",
        "artifact_hash": proposal.artifact_hash,
        "engine_sequence": proposal.engine_sequence,
        "information_sequence": proposal.information_sequence,
        "account_version": proposal.account_version,
        "evaluated_ns": proposal.now_ns,
        "expires_ns": proposal.expires_ns,
        "choice": format!("{:?}", proposal.decision.choice),
        "value": proposal.decision.value,
        "continuation_value": proposal.decision.continuation_value,
        "advantage": proposal.decision.advantage,
        "epsilon_a": proposal.decision.epsilon_a,
        "residual": proposal.decision.residual,
        "candidate_plan_commands": proposal.plan.commands.len(),
        "candidate_plan_hash": exchange_connectors::hash(&plan),
        "accepted_for_local_calculation": true,
        "send_authorized": false,
    }))
}
