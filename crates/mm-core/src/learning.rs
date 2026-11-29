//! Execution statistics and pending markouts derived from committed Core events.
use crate::{
    engine::{Event, State},
    input::Fact,
};
use imbl::ordmap::DiffItem;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Horizons (s) of the official-mark maturity after a fill.
pub const MARKOUT_HORIZONS_S: [u64; 4] = [1, 10, 60, 300];
/// A capacity breach refuses Learner progress at that Core boundary.
pub const MAX_PENDING_MARKOUTS: usize = 65_536;

/// A fill waiting for its markouts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingMarkout {
    pub order_id: u64,
    pub trade_id: u64,
    pub side: i64,
    pub price: i64,
    /// Receive time of the fill's private notification: the latest the fill
    /// can have happened, and the instant every horizon is counted from.
    pub filled_ns: u64,
    /// Earliest the fill can have happened on the same clock, from the
    /// exchange's own transaction time and the verified clock-offset bounds.
    /// None: the notification's arrival is all that is known of the instant.
    pub filled_lower_ns: Option<u64>,
    /// Horizons not yet matured.
    pub remaining: Vec<u64>,
}

/// Where the exchange's transaction time of a fill lies on the local receive
/// clock: its earliest instant, given the verified bounds of the exchange
/// clock's offset to the local wall clock. The notification's receive time
/// is the upper end. Without a current clock proof, or with an exchange time
/// that would follow the receipt, nothing is claimed.
pub fn fill_instant_lower(
    state: &State,
    exchange_time_ns: Option<u64>,
    receive_ns: u64,
) -> Option<u64> {
    const ENDPOINT: &str = "/fapi/v1/time";
    if state.authority_faults.contains_key(ENDPOINT) {
        return None;
    }
    let proof = state.authority_sources.get(ENDPOINT)?;
    if receive_ns < proof.receive_ns || proof.valid_until_ns.is_none_or(|until| receive_ns >= until) {
        return None;
    }
    // offset = exchange clock − local wall clock, within [lower, upper] ms.
    let (_, upper_ms) = proof.clock_offset_ms?;
    let wall_anchor = i128::from(proof.wall_time_ns?);
    let receive_anchor = i128::from(proof.receive_ns);
    // Local wall time of the transaction is at least exchange − upper offset;
    // the exchange stamp is the start of its millisecond.
    let wall = i128::from(exchange_time_ns?) - i128::from(upper_ms) * 1_000_000;
    let lower = u64::try_from(receive_anchor + (wall - wall_anchor)).ok()?;
    (lower <= receive_ns).then_some(lower)
}

/// Emit the increments consumed by the control Learner at this Core cut.
pub fn execution_increments(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
) -> Vec<Value> {
    let mut out = Vec::new();
    let seq = after.sequence;
    let clock = after.clock_ns;
    match event {
        Event::Restart | Event::ClockDiscontinuity { .. } => {
            let reason = match event {
                Event::Restart => "restart_without_certified_physical_time_and_market_continuity",
                _ => "physical_clock_discontinuity",
            };
            for p in pending.drain(..) {
                for horizon in p.remaining {
                    out.push(json!({
                        "kind": "markout_unavailable", "seq": seq,
                        "order_id": p.order_id, "trade_id": p.trade_id,
                        "horizon_s": horizon, "filled_ns": p.filled_ns,
                        "reason": reason,
                    }));
                }
            }
        }
        Event::Fill { order_id, trade, .. } => {
            fill_records(before, after, *order_id, trade.id, None, false, pending, &mut out)
        }
        Event::OfficialMark(mark) => markout_records(seq, mark, pending, &mut out),
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
            if before.source_sequences.get(&frame.source)
                != after.source_sequences.get(&frame.source) =>
        {
            let mut seen_trades = std::collections::BTreeSet::new();
            for fact in &frame.facts {
                match fact {
                    Fact::Fill { order_id, trade, .. } if seen_trades.insert(trade.id) => {
                        fill_records(
                            before,
                            after,
                            *order_id,
                            trade.id,
                            Some(frame.receive_ns),
                            matches!(frame.source.as_str(), "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE"),
                            pending,
                            &mut out,
                        );
                    }
                    Fact::OfficialMark(mark) => markout_records(seq, mark, pending, &mut out),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    // Keep receipt-time revisions separate from command lifecycle transitions.
    for change in before.commands.diff(&after.commands) {
        let (id, intent, command, receipt_revision) = match change {
            DiffItem::Add(id, intent) => (id, intent, Some(&intent.command), false),
            DiffItem::Update { old: (_, old), new: (id, intent) }
                if old.status != intent.status
                    || (old.receipt.as_ref().and_then(|receipt| receipt.effective_ms).is_none()
                        && intent.receipt.as_ref().and_then(|receipt| receipt.effective_ms).is_some()) => {
                    (id, intent, None, old.status == intent.status)
                }
            _ => continue,
        };
        let confirmation_receive_ns = command_result_receive_ns(event, *id);
        let effect_delay_ns = intent.receipt.as_ref()
            .filter(|receipt| receipt.outcome.confirms_command())
            .zip(intent.attempted_ns.zip(confirmation_receive_ns))
            .and_then(|(receipt, (attempt, receive))| {
                command_effect_delay_ns(after, receipt, attempt, receive)
            });
        out.push(json!({
            "kind": if receipt_revision { "command_effect_time" } else { "command" },
            "seq": seq,
            "clock_ns": clock,
            "command_id": id,
            "status": intent.status,
            "command": command,
            "resolved_command": matches!(
                intent.status,
                crate::engine::CommandStatus::Confirmed
                    | crate::engine::CommandStatus::Rejected
                    | crate::engine::CommandStatus::Abandoned
            ).then_some(&intent.command),
            "receipt": intent.receipt,
            "certificate": intent.decision_certificate,
            "attempted_ns": intent.attempted_ns,
            "confirmation_receive_ns": confirmation_receive_ns,
            "effect_delay_ns": effect_delay_ns,
        }));
    }
    // Order records track changes to the order itself. A change confined to
    // managed metadata does not produce a lifecycle record.
    for change in before.orders.diff(&after.orders) {
        let (id, order) = match change {
            DiffItem::Add(id, order) => (id, order),
            DiffItem::Update { old: (_, old), new: (id, order) }
                if old.order != order.order || old.generation != order.generation => (id, order),
            _ => continue,
        };
        out.push(json!({
            "kind": "order",
            "seq": seq,
            "clock_ns": clock,
            "order_id": id,
            "reduce_only": order.reduce_only,
            "total": order.order.total,
            "filled": order.order.filled,
            "terminal": order.order.terminal,
        }));
    }
    out
}

/// The receive clock of a result matched to this command in the event.
pub fn command_result_receive_ns(event: &Event, id: u64) -> Option<u64> {
    match event {
        Event::ReceiptObserved { receipt, receive_ns } if receipt.command_id == id => Some(*receive_ns),
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
            if frame.source == "private/ORDER_TRADE_UPDATE"
                && frame.facts.iter().any(|fact| {
                    matches!(fact, Fact::Receipt(receipt) if receipt.command_id == id)
                        || matches!(fact, Fact::OrderTerminal { receipt: Some(receipt), .. }
                            if receipt.command_id == id)
                }) => Some(frame.receive_ns),
        _ => None,
    }
}

/// Exchange-proven effect time, relative to the durable command attempt.
pub fn command_effect_delay_ns(
    state: &State,
    receipt: &crate::engine::Receipt,
    attempt_ns: u64,
    receive_ns: u64,
) -> Option<[u64; 2]> {
    const ENDPOINT: &str = "/fapi/v1/time";
    if state.authority_faults.contains_key(ENDPOINT) {
        return None;
    }
    let (lower, upper) = state.authority_sources.get(ENDPOINT)?
        .exchange_transaction_time_range(receipt.effective_ms?, receive_ns)?;
    Some([lower.saturating_sub(attempt_ns), upper.checked_sub(attempt_ns)?])
}

/// Compare authoritative ledger identities, including late metadata completion.
/// A standalone Core fill has no receive timestamp in its event. Its Core
/// clock is retained for audit, but cannot establish a physical markout label.
fn fill_records(
    before: &State,
    after: &State,
    order_id: u64,
    trade_id: u64,
    receive_ns: Option<u64>,
    notification: bool,
    pending: &mut Vec<PendingMarkout>,
    out: &mut Vec<Value>,
) {
    let Some(confirmed) = after.ledger.recorded_trade(trade_id) else {
        return;
    };
    if before.ledger.recorded_trade(trade_id).is_some() {
        return;
    }
    // The fill's physical instant is an interval on the receive clock: it
    // ends at the notification's arrival, and starts at the exchange's own
    // transaction time when a current clock proof places that time locally.
    // A markout counted from the arrival alone would book the notification's
    // delay as price impact; the interval states how much of it is unknown.
    let exchange_time_ns = confirmed.execution_ms.and_then(|ms| ms.checked_mul(1_000_000));
    let filled_lower_ns = receive_ns.filter(|_| notification)
        .and_then(|received| fill_instant_lower(after, exchange_time_ns, received));
    out.push(json!({
        "kind": "fill",
        "order_id": order_id,
        "quantity": confirmed.quantity,
        "reduce_only": after.orders.get(&order_id).or_else(|| before.orders.get(&order_id)).map(|order| order.reduce_only),
    }));
    let Some(filled_ns) = receive_ns else {
        for horizon in MARKOUT_HORIZONS_S {
            out.push(json!({
                "kind": "markout_unavailable", "seq": after.sequence,
                "order_id": order_id, "trade_id": trade_id,
                "horizon_s": horizon, "filled_ns": after.clock_ns,
                "reason": "fill_receive_time_unavailable",
            }));
        }
        return;
    };
    if pending.len() >= MAX_PENDING_MARKOUTS {
        out.push(json!({
            "kind": "learning_gap", "seq": after.sequence,
            "trade_id": trade_id, "reason": "pending_markout_capacity_exceeded",
        }));
        return;
    }
    pending.push(PendingMarkout {
        order_id,
        trade_id,
        side: confirmed.side,
        price: confirmed.price,
        filled_ns,
        filled_lower_ns,
        remaining: MARKOUT_HORIZONS_S.to_vec(),
    });
}

fn markout_records(
    seq: u64,
    mark: &crate::facts::OfficialMark,
    pending: &mut Vec<PendingMarkout>,
    out: &mut Vec<Value>,
) {
    for p in pending.iter_mut() {
        p.remaining.retain(|h| {
            let Some(due) = h
                .checked_mul(1_000_000_000)
                .and_then(|delay| p.filled_ns.checked_add(delay))
            else {
                out.push(json!({
                    "kind": "markout_unavailable", "seq": seq,
                    "order_id": p.order_id, "trade_id": p.trade_id,
                    "horizon_s": h, "filled_ns": p.filled_ns,
                    "reason": "markout_clock_overflow",
                }));
                return false;
            };
            if mark.receive_ns < due {
                return true;
            }
            out.push(json!({
                "kind": "markout", "seq": seq,
                "order_id": p.order_id, "trade_id": p.trade_id,
                "horizon_s": h, "due_ns": due,
                "observation_delay_ns": mark.receive_ns - due,
                "sampling": "first_observed_mark_at_or_after_horizon",
                // The horizon is counted from the notification's arrival: the
                // true elapsed time since the fill exceeds it by at most this.
                "fill_time_lower_ns": p.filled_lower_ns,
                "horizon_excess_upper_ns": p.filled_lower_ns.map(|lower| p.filled_ns - lower),
                "mark_receive_ns": mark.receive_ns, "mark_price_atoms": mark.price_atoms,
                "fill_price": p.price, "side": p.side,
            }));
            false
        });
    }
    pending.retain(|p| !p.remaining.is_empty());
}
