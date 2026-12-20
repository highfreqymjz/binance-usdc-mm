//! Evidence-based restart/account reconciliation; never resolves an uncertain
//! command from elapsed time or a generic order-not-found response.
use crate::{
    Result,
    engine::{CommandStatus, Intent, State},
    joint::control::Action,
    orders::Pending,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderFact {
    pub id: u64,
    pub generation: u64,
    pub side: i64,
    pub price_atoms: i64,
    pub total: i64,
    pub filled: i64,
    pub terminal: bool,
    /// The venue's last update to a record already observed terminal.
    /// This bounds the terminal from above in exchange time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_observed_by_ms: Option<u64>,
}
/// Coverage of the native income query and its normalized trading rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CashHistory {
    pub bounds_ms: [u64; 2],
    pub evidence_sha256: String,
    pub trading_rows: usize,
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
    /// Exhaustively paged venue fill history as [start, end) in exchange ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_history_ms: Option<[u64; 2]>,
    pub complete_cash: bool,
    /// Exhaustively paged venue income history as [start, end) in exchange ms.
    #[serde(deserialize_with = "Option::deserialize")]
    pub cash_history: Option<CashHistory>,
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
/// may differ by at most `equivalent_cash_tolerance` atoms plus one atom of
/// venue rounding per own trade. All in integers
/// at `10^-18`; an overflow counts as a difference.
fn cash_agrees(state: &State, snapshot: &Snapshot) -> bool {
    equivalent_cash_agrees(state, snapshot.money_decimals, snapshot.equivalent_cash, snapshot.equivalent_cash_tolerance)
}

pub fn equivalent_cash_agrees(state: &State, money_decimals: u8, cash: i128, tolerance: i128) -> bool {
    if money_decimals != state.config.contract.money_decimals || tolerance < 0 {
        return false;
    }
    let Some(scale) = crate::RESIDUAL_DECIMALS.checked_sub(money_decimals) else {
        return false;
    };
    let factor = 10i128.pow(u32::from(scale));
    let diff = cash
        .checked_sub(state.ledger.cash_product_atoms)
        .and_then(|d| d.checked_mul(factor))
        .and_then(|d| d.checked_add(state.ledger.fee_residual()));
    match (diff, equivalent_cash_allowance_18(state, factor, tolerance)) {
        (Some(d), Some(a)) if a >= 0 => d.checked_abs().is_some_and(|d| d <= a),
        _ => false,
    }
}
/// How far the account's `equivalent_cash` may stray from the ledger's
/// exact cash, in `10^-18` units (`factor` per money atom): the account's
/// `equivalent_cash_tolerance` atoms plus one atom per own trade. The venue
/// settles each own trade's realized PnL in whole money atoms (Binance
/// booked 0.00069999 for an exact 0.0007 on Tokyo, 07:03 UTC). None on
/// overflow.
pub fn equivalent_cash_allowance_18(state: &State, factor: i128, tolerance: i128) -> Option<i128> {
    if tolerance < 0 || factor <= 0 { return None; }
    let rounding = i128::try_from(state.ledger.trade_count()).ok()?;
    tolerance.checked_add(rounding)?.checked_mul(factor)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub snapshot_hash: String,
    pub started_ns: u64,
    pub completed_ns: u64,
    pub issues: Vec<String>,
}
fn never_attempted(intent: &Intent) -> bool {
    matches!(intent.status, CommandStatus::Prepared | CommandStatus::Waiting)
        && intent.request_serial.is_none() && intent.attempted_ns.is_none()
        && intent.sent_ns.is_none() && intent.receipt.is_none() && intent.resolved_evidence.is_none()
}

/// Preparation reserves the larger price of an amendment and marks the
/// target pending before any request exists. In this interval the exchange
/// must still report the old generation, old price and old total.
fn prepared_target_price(state: &State, id: u64) -> Option<i64> {
    let order = state.orders.get(&id)?;
    let mut prepared = state.pending_commands_for_order(id)
        .filter(|(_, intent)| intent.status == CommandStatus::Prepared);
    let (_, intent) = prepared.next()?;
    if prepared.next().is_some() || !never_attempted(intent) || order.order.terminal {
        return None;
    }
    match (&intent.command.action, order.order.pending) {
        (Action::Cancel { key }, Pending::Cancel)
            if key.id == id && key.generation == order.generation => Some(order.price),
        (Action::Amend { key, price, total_lots, .. }, Pending::Amend { new_total })
            if key.id == id && key.generation == order.generation => {
                let units = state.config.contract.units();
                let old = intent.previous_price?;
                (old > 0 && old.max(price.checked_mul(units.tick)?) == order.price
                    && total_lots.checked_mul(units.lot)? == new_total).then_some(old)
            }
        _ => None,
    }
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
    if snapshot.fill_history_ms.is_some_and(|[start, end]| start >= end) {
        issues.push("invalid_fill_history_range".into());
    }
    if !snapshot.complete_cash {
        issues.push("cash_not_complete".into());
    }
    if snapshot.cash_history.as_ref().is_some_and(|history| {
        let [start, end] = history.bounds_ms;
        start >= end || !snapshot.complete_cash
            || !crate::control::model::is_sha256(&history.evidence_sha256)
    }) {
        issues.push("invalid_cash_history_range".into());
    }
    for (source, watermark) in &snapshot.private_watermarks {
        // A snapshot cursor is a requirement, not proof that this writer has
        // received the corresponding private evidence (including fresh starts).
        if !source.starts_with("private/") || source == "private/history" || *watermark == 0 || state
            .source_sequences
            .get(source)
            .is_none_or(|(seen, _)| seen < watermark)
        {
            issues.push(format!("private_overlap:{source}"));
        }
    }
    if !snapshot.private_watermarks.contains_key("private/transport") {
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
        if fact.price_atoms < 0
            || fact.total <= 0
            || fact.filled < 0
            || fact.filled > fact.total
            || ![-1, 1].contains(&fact.side)
            || fact.terminal_observed_by_ms.is_some_and(|ms| ms == 0 || !fact.terminal)
            || seen.insert(fact.id, fact).is_some()
        {
            return Err("invalid or duplicate recovery order fact".into());
        }
        let Some(order) = state.orders.get(&fact.id) else {
            issues.push(format!("external_order:{}", fact.id));
            continue;
        };
        let prepared_price = match order.order.pending {
            Pending::Amend { .. } | Pending::Cancel => prepared_target_price(state, fact.id),
            _ => None,
        };
        let local_price = match prepared_price {
            Some(price) => price,
            None => state.venue_order_price(fact.id)?,
        };
        for (field, differs) in [
            ("generation", order.generation != fact.generation),
            ("side", order.order.side != fact.side),
            ("price", local_price != fact.price_atoms),
            ("total", order.order.total != fact.total),
            ("filled", order.order.filled != fact.filled),
            ("terminal", order.order.terminal != fact.terminal),
        ] {
            if differs {
                issues.push(format!("order_difference:{}:{field}", fact.id));
            }
        }
        if order.order.pending != Pending::None && prepared_price.is_none() {
            issues.push(format!("command_uncertainty:{}", fact.id));
        }
    }
    let missing_orders = state.active_orders().filter(|(id, _)| !seen.contains_key(*id));
    for (&id, order) in missing_orders {
        // All historical placements must agree that no request was admitted.
        // No placement evidence, or any conflicting placement, leaves the order unresolved.
        let unsent = if order.order.pending == Pending::Place && order.order.filled == 0 {
            let posts = state.order_generation_commands(id)
                .filter(|intent| matches!(&intent.command.action, Action::Post { .. }));
            let reduce = state.commands.get(&id)
                .filter(|intent| matches!(&intent.command.action, Action::Reduce { .. }));
            let mut placements = posts.chain(reduce).peekable();
            placements.peek().is_some() && placements.all(never_attempted)
        } else {
            false
        };
        if !unsent {
            issues.push(format!("missing_known_order:{id}"));
        }
    }
    // Closed orders may be absent from the open-order cut. Their durable
    // cumulative reports must still agree before clearing recovery halts.
    for (id, _) in state.unsettled_terminal_reports() {
        issues.push(format!("unsettled_terminal:{id}"));
    }
    for (id, intent) in state.outstanding_attempts() {
        let order_id = State::command_order_id(&intent.command);
        let action = match &intent.command.action {
            Action::Post { .. } => "post",
            Action::Amend { .. } => "amend",
            Action::Cancel { .. } => "cancel",
            Action::Reduce { .. } => "reduce",
        };
        issues.push(format!("unresolved_command:{id}:{action}:order={order_id}:sent_record={}:receipt={}",
            intent.sent_ns.is_some(), intent.receipt.is_some()));

    }
    issues.sort();
    issues.dedup();
    Ok(Report {
        snapshot_hash: crate::joint::controller::fingerprint(snapshot)?,
        started_ns: snapshot.started_ns,
        completed_ns: snapshot.completed_ns,
        issues,
    })
}
