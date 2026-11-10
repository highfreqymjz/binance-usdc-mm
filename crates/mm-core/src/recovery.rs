//! Evidence-based restart/account reconciliation; never resolves an uncertain
//! command from elapsed time or a generic order-not-found response.
use crate::{
    Result,
    engine::{CommandStatus, State},
    orders::Pending,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderFact {
    pub id: u64,
    pub generation: u64,
    pub side: i64,
    pub total: i64,
    pub filled: i64,
    pub terminal: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub identity: crate::joint::controller::Identity,
    pub started_ns: u64,
    pub completed_ns: u64,
    /// Every normalized private source must be overlapped through this cursor.
    pub private_watermarks: BTreeMap<String, u64>,
    pub complete_orders: bool,
    pub complete_fills: bool,
    pub complete_cash: bool,
    pub position: i64,
    /// Account-adapter derived self-financing equivalent cash, with explicit
    /// contract units. This is not the raw derivatives wallet balance.
    pub equivalent_cash: i128,
    pub money_decimals: u8,
    pub orders: Vec<OrderFact>,
    pub evidence_hash: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub snapshot_hash: String,
    pub completed_ns: u64,
    pub issues: Vec<String>,
}
pub fn reconcile(state: &State, snapshot: &Snapshot) -> Result<Report> {
    if snapshot.identity != state.config.contract.identity
        || snapshot.completed_ns < snapshot.started_ns
        || snapshot.completed_ns < state.clock_ns
        || snapshot.money_decimals != state.config.contract.money_decimals
        || snapshot.evidence_hash.len() != 64
        || !snapshot
            .evidence_hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    {
        return Err("invalid account recovery identity, time or units".into());
    }
    let mut issues = Vec::new();
    if !snapshot.complete_orders {
        issues.push("orders_not_complete".into());
    }
    if !snapshot.complete_fills {
        issues.push("fills_not_complete".into());
    }
    if !snapshot.complete_cash {
        issues.push("cash_not_complete".into());
    }
    for (source, watermark) in &snapshot.private_watermarks {
        // A snapshot cursor is a requirement, not proof that this writer has
        // received the corresponding private evidence (including fresh starts).
        if state
            .source_sequences
            .get(source)
            .is_none_or(|(seen, _)| seen < watermark)
        {
            issues.push(format!("private_overlap:{source}"));
        }
    }
    if snapshot.private_watermarks.is_empty() {
        issues.push("missing_private_overlap".into());
    }
    if snapshot.position != state.ledger.position {
        issues.push("position_difference".into());
    }
    if snapshot.equivalent_cash != state.ledger.cash_product_atoms {
        issues.push("equivalent_cash_difference".into());
    }
    if state.ledger.missing_fees() != 0 {
        issues.push("unresolved_fees".into());
    }
    let mut seen = BTreeMap::new();
    for fact in &snapshot.orders {
        if fact.total <= 0
            || fact.filled < 0
            || fact.filled > fact.total
            || ![-1, 1].contains(&fact.side)
            || seen.insert(fact.id, fact).is_some()
        {
            return Err("invalid or duplicate recovery order fact".into());
        }
        let Some(order) = state.orders.get(&fact.id) else {
            issues.push(format!("external_order:{}", fact.id));
            continue;
        };
        if order.generation != fact.generation
            || order.order.side != fact.side
            || order.order.total != fact.total
            || order.order.filled != fact.filled
            || order.order.terminal != fact.terminal
        {
            issues.push(format!("order_difference:{}", fact.id));
        }
        if order.order.pending != Pending::None {
            issues.push(format!("command_uncertainty:{}", fact.id));
        }
    }
    for (id, order) in &state.orders {
        if !order.order.terminal && !seen.contains_key(id) {
            issues.push(format!("missing_known_order:{id}"));
        }
    }
    for (id, command) in &state.commands {
        if matches!(
            command.status,
            CommandStatus::Attempted | CommandStatus::Unknown
        ) {
            issues.push(format!("unresolved_command:{id}"));
        }
    }
    issues.sort();
    issues.dedup();
    Ok(Report {
        snapshot_hash: crate::joint::controller::fingerprint(snapshot)?,
        completed_ns: snapshot.completed_ns,
        issues,
    })
}
