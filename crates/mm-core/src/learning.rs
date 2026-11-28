//! Own-order learning evidence (final design §5, §10): for every decision
//! and every submitted order, the records the Learner's execution
//! calibration needs — the decision record with the execution belief it
//! was taken on, each command's lifecycle, each order's lifecycle, every
//! fill with its fee, every cash event, and the official mark at fixed
//! horizons after each fill (markouts). Derived from committed events only,
//! kept outside the kernel state (no WAL growth) and drained by the
//! connector into its own durable store.
use crate::{
    engine::{Event, State},
    input::Fact,
};
use imbl::ordmap::DiffItem;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Horizons (s) of the official-mark maturity after a fill.
pub const MARKOUT_HORIZONS_S: [u64; 4] = [1, 10, 60, 300];
/// A capacity breach is explicit evidence loss and freezes new risk.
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

/// Whether replaying a duplicate mark under the former derivation would
/// have emitted or invalidated a pending horizon.
pub(crate) fn duplicate_mark_changes_labels(
    pending: &[PendingMarkout],
    mark: &crate::facts::OfficialMark,
) -> bool {
    pending.iter().any(|entry| {
        entry.remaining.iter().any(|horizon| {
            horizon
                .checked_mul(1_000_000_000)
                .and_then(|delay| entry.filled_ns.checked_add(delay))
                .is_none_or(|due| mark.receive_ns >= due)
        })
    })
}

/// The records of one committed event. Decision records carry the WAL
/// sequence because the Core state sequence can advance within one event.
pub fn records_remembering(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
    wal_sequence: u64,
) -> Vec<Value> {
    let mut out = records_with(before, event, after, pending);
    for record in &mut out {
        if record["kind"] == "decision"
            && let Some(object) = record.as_object_mut()
        {
            object.insert("wal_seq".into(), json!(wal_sequence));
        }
    }
    out
}

fn records_with(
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
        // Frozen before any outcome: the whole decision (model and snapshot
        // identity, evaluated active set, choice, plan, certificate) with
        // the execution belief and market coordinates it was taken on.
        Event::Decision { record, now_ns } => out.push(json!({
            "kind": "decision",
            "schema": 2,
            "seq": seq,
            "clock_ns": clock,
            "now_ns": now_ns,
            "record": record,
            "execution": after.execution,
            "market": after.market.as_ref().map(|market| json!({
                "model_sha256": market.model_sha256,
                "memory": market.memory,
                "features": market.features,
                "degraded": market.degraded,
                "trades": market.trades,
            })),
            "position": after.ledger.position,
            "mark": after.official_mark,
            "book_sequence": after.book.sequence,
        })),
        Event::InstallModel { model, now_ns } => out.push(json!({
            "kind": "model_installed", "seq": seq, "clock_ns": clock, "now_ns": now_ns,
            "model_sha256": model.sha256().ok(), "model": model,
        })),
        Event::InstallControl { now_ns, .. } | Event::SwitchModel { now_ns, .. } => {
            if let Event::SwitchModel { model, .. } = event {
                out.push(json!({
                    "kind": "model_installed", "seq": seq, "clock_ns": clock, "now_ns": now_ns,
                    "model_sha256": model.sha256().ok(), "model": model,
                }));
            }
            if let Some(snapshot) = &after.control {
                out.push(json!({
                    "kind": "control_installed", "seq": seq, "clock_ns": clock, "now_ns": now_ns,
                    "snapshot_sha256": snapshot.sha256().ok(), "model_sha256": snapshot.model_sha256,
                    "evidence_through": snapshot.evidence_through, "constraints": snapshot.constraints,
                    "eligibility": snapshot.eligibility, "gain": snapshot.gain,
                }));
            }
        }
        Event::RetireModel { reason, now_ns } => out.push(json!({
            "kind": "model_retired", "seq": seq, "clock_ns": clock, "now_ns": now_ns,
            "reason": reason,
        })),
        Event::ModelUnavailable { reason, now_ns } => out.push(json!({
            "kind": "market_degraded", "seq": seq, "clock_ns": clock, "now_ns": now_ns,
            "reason": reason,
        })),
        Event::MarketRecovered { now_ns } => out.push(json!({
            "kind": "market_recovered", "seq": seq, "clock_ns": clock, "now_ns": now_ns,
        })),
        Event::Fill { order_id, trade } => {
            fill_records(before, after, *order_id, trade.id, None, false, pending, &mut out)
        }
        Event::Cash { id, .. } => cash_record(before, after, id, None, None, &mut out),
        Event::OfficialMark(mark) => markout_records(seq, mark, pending, &mut out),
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
            if before.source_sequences.get(&frame.source)
                != after.source_sequences.get(&frame.source) =>
        {
            let mut seen_trades = std::collections::BTreeSet::new();
            let mut seen_cash = std::collections::BTreeSet::new();
            for fact in &frame.facts {
                match fact {
                    Fact::Fill { order_id, trade } if seen_trades.insert(trade.id) => {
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
                    Fact::Cash { id, reported_income_ms, .. } if seen_cash.insert(id) => {
                        cash_record(
                            before,
                            after,
                            id,
                            Some(frame.receive_ns),
                            *reported_income_ms,
                            &mut out,
                        );
                    }
                    Fact::OfficialMark(mark) => markout_records(seq, mark, pending, &mut out),
                    // The public aggregate trade as the execution belief saw
                    // it: the queue-ahead enclosures before and after it are
                    // the Learner's service-fraction evidence.
                    Fact::PublicTrade(trade) if !before.execution.orders.is_empty() => {
                        out.push(json!({
                            "kind": "public_trade_service", "seq": seq, "clock_ns": clock,
                            "receive_ns": frame.receive_ns, "trade": trade,
                            "orders_before": before.execution.orders,
                            "orders_after": after.execution.orders,
                        }));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    // The persistent-map diff skips shared subtrees. Keep the learning
    // stream keyed to status changes and emit the command body on creation.
    for change in before.commands.diff(&after.commands) {
        let (id, intent, command) = match change {
            DiffItem::Add(id, intent) => (id, intent, Some(&intent.command)),
            DiffItem::Update { old: (_, old), new: (id, intent) }
                if old.status != intent.status => (id, intent, None),
            _ => continue,
        };
        let confirmation_receive_ns = command_result_receive_ns(event, *id);
        // A matched result bounds an effect by the observation time. The
        // durable attempt precedes the wire write and bounds it from below.
        let effect_delay_ns = intent.receipt.as_ref()
            .filter(|receipt| receipt.outcome.confirms_command())
            .zip(intent.attempted_ns.zip(confirmation_receive_ns))
            .and_then(|(_, (attempt, receive))| receive.checked_sub(attempt))
            .map(|upper| [0, upper]);
        out.push(json!({
            "kind": "command",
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
            "order": order,
            "belief": after.execution.orders.get(id),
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
    let previous = before.ledger.recorded_trade(trade_id);
    if previous == Some(confirmed) {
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
    let kind = match previous {
        None => "fill",
        Some(prior) if prior.fee != confirmed.fee => "fill_fee",
        Some(_) => "fill_metadata",
    };
    out.push(json!({
        "kind": kind,
        "seq": after.sequence,
        "receive_ns": receive_ns.unwrap_or(after.clock_ns),
        "receive_time_basis": if receive_ns.is_some() { "canonical_frame_receive_ns" }
            else { "unknown_event_time_core_clock_for_audit_only" },
        "exchange_time_ns": exchange_time_ns,
        "fill_time_lower_ns": filled_lower_ns,
        "fill_time_basis": if filled_lower_ns.is_some() {
            "exchange_transaction_time_within_verified_clock_offset"
        } else {
            "notification_receive_time_upper_bound_only"
        },
        "order_id": order_id,
        "trade": confirmed,
        "order": after.orders.get(&order_id).or_else(|| before.orders.get(&order_id)),
        "order_before": before.orders.get(&order_id),
        "mark_before": before.official_mark,
        // The queue-ahead enclosure the belief held just before the fill:
        // the Learner's evidence for the FIFO service model.
        "belief_before": before.execution.orders.get(&order_id),
    }));
    if previous.is_some() {
        return;
    }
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

fn cash_record(
    before: &State,
    after: &State,
    id: &str,
    receive_ns: Option<u64>,
    reported_income_ms: Option<u64>,
    out: &mut Vec<Value>,
) {
    let Some((delta, residual, capital)) = after.ledger.recorded_cash(id) else {
        return;
    };
    if before.ledger.recorded_cash(id).is_some() {
        return;
    }
    out.push(json!({
        "kind": "cash", "seq": after.sequence, "id": id,
        "receive_ns": receive_ns.unwrap_or(after.clock_ns),
        "receive_time_basis": if receive_ns.is_some() { "canonical_frame_receive_ns" }
            else { "unknown_event_time_core_clock_for_audit_only" },
        "delta": delta, "residual": residual, "capital": capital,
        "reported_income_ms": reported_income_ms,
    }));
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
