//! Execution statistics and pending markouts derived from committed Core events.
use crate::{
    engine::{Event, State},
    input::{Fact, PublicStream},
};
use imbl::ordmap::DiffItem;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Horizons (s) of the official-mark maturity after a fill.
pub const MARKOUT_HORIZONS_S: [u64; 4] = [1, 10, 60, 300];
/// Diagnostic BBO horizons in milliseconds. These never set order lifetimes.
pub const BBO_MARKOUT_HORIZONS_MS: [u64; 5] = [10, 50, 100, 500, 1_000];
/// Diagnostic capacity. Overflow emits unavailable observations.
pub const MAX_PENDING_MARKOUTS: usize = 65_536;

/// A fill waiting for its markouts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingMarkout {
    pub order_id: u64,
    pub trade_id: u64,
    pub side: i64,
    pub price: i64,
    /// Latest possible physical execution time. Every horizon is counted
    /// from this bound so the entire fill-time interval precedes the markout.
    pub filled_ns: u64,
    /// Earliest the fill can have happened on the same clock, from the
    /// exchange's own transaction time and the verified clock-offset bounds.
    /// None: the notification's arrival is all that is known of the instant.
    pub filled_lower_ns: Option<u64>,
    /// Horizons not yet matured.
    pub remaining: Vec<u64>,
    /// Pending BBO horizons in milliseconds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    remaining_bbo: Vec<u64>,
}

#[derive(Clone)]
pub struct MarkoutSchedule {
    official_ns: u64,
    bbo_ns: u64,
    expiry_ns: u64,
}

/// Emit the increments consumed by the control Learner at this Core cut.
pub fn execution_increments(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
    schedule: &mut Option<MarkoutSchedule>,
    maximum_horizon_error_ns: u64,
) -> Vec<Value> {
    let mut out = Vec::new();
    let seq = after.sequence;
    let clock = after.clock_ns;
    let pending_before = pending.len();
    match event {
        Event::AuthorityObservation(observation)
            if observation.endpoint == "/fapi/v1/time"
                && observation.accounting_time_policy.is_some()
                && before.authority_sources.get(&observation.endpoint) != Some(observation) =>
        {
            if let Some(elapsed_ns) = observation.request_started_ns
                .and_then(|started| observation.receive_ns.checked_sub(started))
            {
                out.push(json!({"kind": "order_channel_round_trip", "elapsed_ns": elapsed_ns}));
            }
        }
        Event::Restart | Event::ClockDiscontinuity { .. } | Event::ModelUnavailable { .. } => {
            let reason = match event {
                Event::Restart => "restart_without_certified_physical_time_and_market_continuity",
                Event::ClockDiscontinuity { .. } => "physical_clock_discontinuity",
                _ => "market_coverage_unavailable",
            };
            for p in pending.drain(..) {
                unavailable_markouts(seq, p.order_id, p.trade_id, p.filled_ns,
                                     p.remaining, "official", reason, &mut out);
                unavailable_markouts(seq, p.order_id, p.trade_id, p.filled_ns,
                                     p.remaining_bbo, "bbo", reason, &mut out);
            }
        }
        Event::Fill { order_id, trade, .. } => {
            fill_records(before, after, *order_id, trade.id, None, false, pending, &mut out)
        }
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
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let interrupted_reference = |stream: PublicStream| {
        let source = stream.source();
        before.public_sources.get(source).is_some_and(|previous| {
            after.public_sources.get(source).is_none_or(|current| {
                current.epoch != previous.epoch
                    || (!previous.identified_gap() && current.identified_gap())
            })
        })
    };
    let official_interrupted = interrupted_reference(PublicStream::Mark);
    let bbo_interrupted = interrupted_reference(PublicStream::BookTicker);
    if official_interrupted || bbo_interrupted {
        for p in pending.iter_mut() {
            for (interrupted, reference, horizons) in [
                (official_interrupted, "official", &mut p.remaining),
                (bbo_interrupted, "bbo", &mut p.remaining_bbo),
            ] {
                if interrupted {
                    unavailable_markouts(seq, p.order_id, p.trade_id, p.filled_ns,
                                         horizons.drain(..), reference, "reference_continuity_interrupted", &mut out);
                }
            }
        }
        pending.retain(|p| !p.remaining.is_empty() || !p.remaining_bbo.is_empty());
    }
    let mut refreshed = pending_before != pending.len() || official_interrupted || bbo_interrupted;
    if refreshed {
        *schedule = None;
    }
    let current = schedule.get_or_insert_with(|| markout_schedule(pending, maximum_horizon_error_ns));
    let applied_reference = |stream: PublicStream, receive_ns| {
        let source = stream.source();
        let frame = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) if frame.source == source => frame,
            _ => return false,
        };
        let has_price = frame.facts.iter().any(|fact| match (stream, fact) {
            (PublicStream::Mark, Fact::OfficialMark(mark)) => mark.receive_ns == receive_ns,
            (PublicStream::BookTicker, Fact::Ticker(ticker)) => ticker.receive_ns == receive_ns,
            _ => false,
        });
        has_price && after.public_sources.get(source).is_some_and(|cursor| {
            !cursor.identified_gap()
                && cursor.last_receive_ns == receive_ns
                && before.public_sources.get(source).is_none_or(|previous| {
                    previous.accepted_sha256 != cursor.accepted_sha256
                })
        })
    };
    if let Some(mark) = after.official_mark.as_ref()
        && current.official_ns <= mark.receive_ns
        && applied_reference(PublicStream::Mark, mark.receive_ns)
    {
        markout_records(after, mark.receive_ns, pending, &mut out, Some(mark.price_atoms), None,
                        maximum_horizon_error_ns);
        refreshed = true;
    }
    if let Some(ticker) = after.last_ticker.as_ref()
        && current.bbo_ns <= ticker.receive_ns
        && applied_reference(PublicStream::BookTicker, ticker.receive_ns)
    {
        markout_records(after, ticker.receive_ns, pending, &mut out, None, Some(ticker),
                        maximum_horizon_error_ns);
        refreshed = true;
    }
    if clock > current.expiry_ns {
        expire_markouts(seq, clock, pending, maximum_horizon_error_ns, &mut out);
        refreshed = true;
    }
    if refreshed {
        *schedule = Some(markout_schedule(pending, maximum_horizon_error_ns));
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
    if !matches!(before.ledger.lookup_trade(trade_id), Ok(None)) {
        return;
    }
    // Use a clock proof already committed before the private notification.
    // The transaction interval's upper end is capped by the actual receipt.
    const CLOCK_ENDPOINT: &str = "/fapi/v1/time";
    let execution_interval = (|| {
        if !notification || before.authority_faults.contains_key(CLOCK_ENDPOINT) {
            return None;
        }
        before.authority_sources.get(CLOCK_ENDPOINT)?
            .exchange_transaction_time_range(confirmed.execution_ms?, receive_ns?)
    })();
    out.push(json!({
        "kind": "fill",
        "order_id": order_id,
        "quantity": confirmed.quantity,
        "reduce_only": after.orders.get(&order_id).or_else(|| before.orders.get(&order_id)).map(|order| order.reduce_only),
    }));
    if after.model_unavailable.is_some() || after.market.as_ref().is_some_and(|market| market.degraded.is_some()) {
        unavailable_fill_markouts(after.sequence, order_id, trade_id, receive_ns.unwrap_or(after.clock_ns),
                                  "market_coverage_unavailable", out);
        return;
    }
    let Some((filled_lower_ns, filled_ns)) = execution_interval else {
        unavailable_fill_markouts(after.sequence, order_id, trade_id, receive_ns.unwrap_or(after.clock_ns),
                                  "fill_time_unqualified", out);
        return;
    };
    if pending.len() >= MAX_PENDING_MARKOUTS {
        unavailable_fill_markouts(after.sequence, order_id, trade_id, filled_ns,
                                  "pending_markout_capacity_exceeded", out);
        return;
    }
    let covered_horizons = |stream: PublicStream, reference: &str, horizons: &[u64], out: &mut Vec<Value>| {
        if after.public_sources.get(stream.source()).is_some_and(|cursor| cursor.identified_gap()) {
            unavailable_markouts(after.sequence, order_id, trade_id, filled_ns,
                                 horizons.iter().copied(), reference, "reference_continuity_interrupted", out);
            Vec::new()
        } else {
            horizons.to_vec()
        }
    };
    let remaining = covered_horizons(PublicStream::Mark, "official", &MARKOUT_HORIZONS_S, out);
    let remaining_bbo = covered_horizons(PublicStream::BookTicker, "bbo", &BBO_MARKOUT_HORIZONS_MS, out);
    if !remaining.is_empty() || !remaining_bbo.is_empty() {
        pending.push(PendingMarkout {
            order_id,
            trade_id,
            side: confirmed.side,
            price: confirmed.price,
            filled_ns,
            filled_lower_ns: Some(filled_lower_ns),
            remaining,
            remaining_bbo,
        });
    }
}

fn unavailable_fill_markouts(
    seq: u64, order_id: u64, trade_id: u64, filled_ns: u64, reason: &str, out: &mut Vec<Value>,
) {
    unavailable_markouts(seq, order_id, trade_id, filled_ns, MARKOUT_HORIZONS_S,
                         "official", reason, out);
    unavailable_markouts(seq, order_id, trade_id, filled_ns, BBO_MARKOUT_HORIZONS_MS,
                         "bbo", reason, out);
}

#[allow(clippy::too_many_arguments)]
fn unavailable_markouts(
    seq: u64, order_id: u64, trade_id: u64, filled_ns: u64,
    horizons: impl IntoIterator<Item = u64>, reference: &str, reason: &str, out: &mut Vec<Value>,
) {
    for horizon in horizons {
        out.push(json!({
            "kind": "markout_unavailable", "seq": seq,
            "order_id": order_id, "trade_id": trade_id,
            "horizon_ms": markout_horizon_ms(reference, horizon), "filled_ns": filled_ns,
            "reference": reference, "reason": reason,
        }));
    }
}

fn markout_horizon_ms(reference: &str, horizon: u64) -> u64 {
    if reference == "bbo" { horizon } else { horizon.saturating_mul(1_000) }
}

fn markout_end(filled_ns: u64, filled_lower_ns: Option<u64>, horizon_ns: u64, tolerance_ns: u64) -> u64 {
    if filled_ns.checked_add(horizon_ns).is_none() {
        return 0;
    }
    filled_lower_ns.map_or(0, |lower| {
        lower.saturating_add(horizon_ns).saturating_add(tolerance_ns.min(horizon_ns))
    })
}

fn markout_schedule(pending: &[PendingMarkout], tolerance_ns: u64) -> MarkoutSchedule {
    let mut schedule = MarkoutSchedule { official_ns: u64::MAX, bbo_ns: u64::MAX, expiry_ns: u64::MAX };
    for p in pending {
        for (first, scale, due) in [
            (p.remaining.first(), 1_000_000_000, &mut schedule.official_ns),
            (p.remaining_bbo.first(), 1_000_000, &mut schedule.bbo_ns),
        ] {
            if let Some(horizon) = first {
                let horizon_ns = horizon.saturating_mul(scale);
                *due = (*due).min(p.filled_ns.checked_add(horizon_ns).unwrap_or(0));
                schedule.expiry_ns = schedule.expiry_ns.min(markout_end(
                    p.filled_ns, p.filled_lower_ns, horizon_ns, tolerance_ns,
                ));
            }
        }
    }
    schedule
}

fn expire_markouts(seq: u64, clock: u64, pending: &mut Vec<PendingMarkout>, tolerance_ns: u64, out: &mut Vec<Value>) {
    for p in pending.iter_mut() {
        let PendingMarkout { order_id, trade_id, filled_ns, filled_lower_ns, .. } = *p;
        for (reference, horizons) in [("official", &mut p.remaining), ("bbo", &mut p.remaining_bbo)] {
            horizons.retain(|&horizon| {
                let horizon_ns = markout_horizon_ms(reference, horizon).saturating_mul(1_000_000);
                if clock <= markout_end(filled_ns, filled_lower_ns, horizon_ns, tolerance_ns) {
                    return true;
                }
                unavailable_markouts(seq, order_id, trade_id, filled_ns,
                                     [horizon], reference, "markout_cut_expired", out);
                false
            });
        }
    }
    pending.retain(|p| !p.remaining.is_empty() || !p.remaining_bbo.is_empty());
}

fn markout_records(
    state: &State,
    observed_ns: u64,
    pending: &mut Vec<PendingMarkout>,
    out: &mut Vec<Value>,
    official_mark: Option<i64>,
    ticker: Option<&crate::facts::Ticker>,
    maximum_horizon_error_ns: u64,
) {
    let reference = if ticker.is_some() { "bbo" } else { "official" };
    let own_display = ticker.and_then(|_| state.own_displayed_bounds().ok());
    for p in pending.iter_mut() {
        let PendingMarkout { order_id, trade_id, side, price, filled_ns, filled_lower_ns, .. } = *p;
        let horizons = if ticker.is_some() { &mut p.remaining_bbo } else { &mut p.remaining };
        horizons.retain(|&horizon| {
            let horizon_ms = markout_horizon_ms(reference, horizon);
            let horizon_ns = horizon_ms.saturating_mul(1_000_000);
            let Some(due) = filled_ns.checked_add(horizon_ns) else {
                unavailable_markouts(state.sequence, order_id, trade_id, filled_ns,
                                     [horizon], reference, "markout_clock_overflow", out);
                return false;
            };
            let Some(observation_delay_ns) = observed_ns.checked_sub(due) else { return true };
            let horizon_excess_upper_ns = filled_lower_ns
                .and_then(|lower| filled_ns.checked_sub(lower))
                .and_then(|delay| delay.checked_add(observation_delay_ns));
            let Some(trade) = state.ledger.recorded_trade(trade_id) else {
                unavailable_markouts(state.sequence, order_id, trade_id, filled_ns,
                                     [horizon], reference, "trade_identity_unavailable", out);
                return false;
            };
            if !horizon_excess_upper_ns.is_some_and(|delay| delay <= maximum_horizon_error_ns.min(horizon_ns)) {
                unavailable_markouts(state.sequence, order_id, trade_id, filled_ns,
                                     [horizon], reference, "horizon_timing_unqualified", out);
                return false;
            }
            let (mid, exit) = ticker.filter(|t| t.bid > 0 && t.ask >= t.bid)
                .map_or((None, None), |t| {
                    let (price, quantity) = if side > 0 { (t.bid, t.bid_quantity) } else { (t.ask, t.ask_quantity) };
                    let exit = own_display.and_then(|own| {
                        let own_at_touch = own.get(&(side, price)).copied().unwrap_or(0);
                        let external = i128::from(quantity).checked_sub(own_at_touch)?;
                        (external >= i128::from(trade.quantity)).then_some(price)
                    });
                    (Some(0.5 * t.bid as f64 + 0.5 * t.ask as f64), exit)
                });
            out.push(json!({
                "kind": "markout", "seq": state.sequence,
                "order_id": order_id, "trade_id": trade_id,
                "horizon_ms": horizon_ms, "due_ns": due, "reference": reference,
                "observation_delay_ns": observation_delay_ns,
                "sampling": "first_eligible_reference_after_fill_commit_and_physical_horizon",
                "fill_time_lower_ns": filled_lower_ns, "fill_time_upper_ns": filled_ns,
                "horizon_excess_upper_ns": horizon_excess_upper_ns,
                "reference_receive_ns": observed_ns, "mark_price_atoms": official_mark,
                "mid_price_atoms": mid, "exit_bbo_price_atoms": exit,
                "fill_price": price, "side": side,
            }));
            false
        });
    }
    pending.retain(|p| !p.remaining.is_empty() || !p.remaining_bbo.is_empty());
}
