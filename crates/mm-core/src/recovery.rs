//! Evidence-based restart/account reconciliation; never resolves an uncertain
//! command from elapsed time or a generic order-not-found response.
use crate::{
    Result,
    engine::{CommandStatus, State},
    joint::control::Action,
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
    /// Bound, in money atoms, on how far `equivalent_cash` may be from the
    /// exact value because the venue reports amounts the money unit cannot
    /// hold exactly (rounded wallet fields, an average entry price); see
    /// the account adapter. Zero when exact; left out when zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub equivalent_cash_tolerance: i128,
    pub money_decimals: u8,
    pub orders: Vec<OrderFact>,
    pub evidence_hash: String,
}
fn is_zero(v: &i128) -> bool {
    *v == 0
}
/// Whether the account's `equivalent_cash` agrees with the ledger: the
/// ledger's exact cash is its booked atoms minus the accumulated fee
/// rounding residual (`Ledger::fee_residual`, `10^-18` units), and the two
/// may differ by at most `equivalent_cash_tolerance` atoms. All in integers
/// at `10^-18`; an overflow counts as a difference.
fn cash_agrees(state: &State, snapshot: &Snapshot) -> bool {
    equivalent_cash_agrees(state, snapshot.money_decimals, snapshot.equivalent_cash, snapshot.equivalent_cash_tolerance)
}

pub fn equivalent_cash_agrees(state: &State, money_decimals: u8, cash: i128, tolerance: i128) -> bool {
    let Some(scale) = crate::RESIDUAL_DECIMALS.checked_sub(money_decimals) else {
        return false;
    };
    let factor = 10i128.pow(u32::from(scale));
    let diff = cash
        .checked_sub(state.ledger.cash_product_atoms)
        .and_then(|d| d.checked_mul(factor))
        .and_then(|d| d.checked_add(state.ledger.fee_residual()));
    let allowed = tolerance.checked_mul(factor);
    match (diff, allowed) {
        (Some(d), Some(a)) if a >= 0 => d.checked_abs().is_some_and(|d| d <= a),
        _ => false,
    }
}
/// Whether the order is a placement no send was ever attempted for: still
/// pending placement, and every command placing it (a post of its key, or
/// the reduce that is it) prepared or waiting, with no request admitted.
/// Such an order cannot be at the venue, so a listing without it is no
/// difference. Once an attempt is durable (`Attempted`, `Unknown` or later,
/// or an admitted request) the order may have reached the venue and must be
/// found there; an unknown outcome is never taken as absence.
fn never_sent(state: &State, order_id: u64) -> bool {
    let Some(order) = state.orders.get(&order_id) else {
        return false;
    };
    if order.order.pending != Pending::Place || order.order.filled != 0 {
        return false;
    }
    let mut placing = state
        .commands
        .iter()
        .filter(|(id, intent)| match &intent.command.action {
            Action::Post { key, .. } => key.id == order_id,
            Action::Reduce { .. } => **id == order_id,
            Action::Cancel { .. } | Action::Amend { .. } => false,
        })
        .peekable();
    placing.peek().is_some()
        && placing.all(|(_, intent)| {
            matches!(
                intent.status,
                CommandStatus::Prepared | CommandStatus::Waiting
            ) && intent.request_serial.is_none()
        })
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
    if !cash_agrees(state, snapshot) {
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
        if !order.order.terminal && !seen.contains_key(id) && !never_sent(state, *id) {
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
