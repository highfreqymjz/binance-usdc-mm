//! Legacy runtime emergency adapter plus shared safety interlocks.
use binance_protocol::Result;
pub use mm_core::safety::*;
use serde::{Deserialize, Serialize};
/// No strategy or forecast enters this decision. Unknown exposure is never
/// inferred to be gone just because deadman's deadline elapsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmergencyStep {
    Cancel { client_id: String },
    Reconcile { client_id: String },
    ReduceOnlyMarket { side: i64, quantity: i64 },
    VerifyFlat,
    Blocked(String),
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExitRules {
    pub version: u64,
    pub minimum: i64,
    pub maximum: i64,
    pub lot: i64,
    pub reduce_only_market_verified: bool,
}
pub fn emergency_step(state: &crate::runtime::State, rules: &ExitRules) -> Result<EmergencyStep> {
    use crate::orders::Pending;
    if rules.version != state.config.rule_version
        || rules.minimum <= 0
        || rules.maximum < rules.minimum
        || rules.lot <= 0
    {
        return Err("invalid emergency market rules".into());
    }
    for (id, order) in state.active_orders() {
        if !order.terminal {
            return Ok(if order.pending == Pending::None {
                EmergencyStep::Cancel {
                    client_id: id.clone(),
                }
            } else {
                EmergencyStep::Reconcile {
                    client_id: id.clone(),
                }
            });
        }
    }
    if !position_evidence_consistent(state) {
        return Ok(EmergencyStep::Blocked(
            "unresolved position or external-order evidence".into(),
        ));
    }
    if state.ledger.position == 0 {
        return Ok(EmergencyStep::VerifyFlat);
    }
    if !rules.reduce_only_market_verified {
        return Ok(EmergencyStep::Blocked(
            "reduceOnly MARKET capability not verified".into(),
        ));
    }
    let absolute = state
        .ledger
        .position
        .checked_abs()
        .ok_or("position magnitude overflow")?;
    let quantity = absolute.min(rules.maximum) / rules.lot * rules.lot;
    if quantity < rules.minimum {
        return Ok(EmergencyStep::Blocked(
            "residual inventory below legal market size".into(),
        ));
    }
    Ok(EmergencyStep::ReduceOnlyMarket {
        side: -state.ledger.position.signum(),
        quantity,
    })
}

pub fn position_evidence_consistent(state: &crate::runtime::State) -> bool {
    state
        .evidence
        .issues
        .iter()
        .all(|issue| issue == "recovery_required" || issue == "cash_reconciliation")
}
