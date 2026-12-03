//! Own command, order and fill increments derived from committed Core events.
use crate::{
    engine::{Event, State},
    input::Fact,
};
use imbl::ordmap::DiffItem;
use serde_json::{Value, json};

/// Horizons (s) of the public trade markouts of the Official Mark risk
/// evidence (`control::mark_risk`).
pub const MARKOUT_HORIZONS_S: [u64; 4] = [1, 10, 60, 300];
/// Capacity of the public trade markouts still waiting for their horizon.
pub const MAX_PENDING_MARKOUTS: usize = 65_536;

/// Emit the increments consumed by the control Learner at this Core cut.
pub fn execution_increments(before: &State, event: &Event, after: &State) -> Vec<Value> {
    let mut out = Vec::new();
    let seq = after.sequence;
    let clock = after.clock_ns;
    match event {
        Event::Fill { order_id, trade, .. } => fill_records(before, after, *order_id, trade.id, &mut out),
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
            if before.source_sequences.get(&frame.source)
                != after.source_sequences.get(&frame.source) =>
        {
            let mut seen_trades = std::collections::BTreeSet::new();
            for fact in &frame.facts {
                match fact {
                    Fact::Fill { order_id, trade, .. } if seen_trades.insert(trade.id) => {
                        fill_records(before, after, *order_id, trade.id, &mut out);
                    }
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
        let direct_response_receive_ns = match event {
            Event::ReceiptObserved { receipt, receive_ns } if receipt.command_id == *id => Some(*receive_ns),
            _ => None,
        };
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
            "direct_response_receive_ns": direct_response_receive_ns,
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

/// One record per own fill newly booked in the ledger at this cut.
fn fill_records(before: &State, after: &State, order_id: u64, trade_id: u64, out: &mut Vec<Value>) {
    let Some(confirmed) = after.ledger.recorded_trade(trade_id) else {
        return;
    };
    if !matches!(before.ledger.lookup_trade(trade_id), Ok(None)) {
        return;
    }
    out.push(json!({
        "kind": "fill",
        "order_id": order_id,
        "quantity": confirmed.quantity,
        "reduce_only": after.orders.get(&order_id).or_else(|| before.orders.get(&order_id)).map(|order| order.reduce_only),
    }));
}
