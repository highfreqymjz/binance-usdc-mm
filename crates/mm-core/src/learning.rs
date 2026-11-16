//! Own-order learning evidence (final design §6.3, §9.2, §15.5): for every
//! decision and every submitted order, the records a later prediction-
//! before-outcome evaluation needs — the decision-time state and frozen
//! proposal (model/posterior/value identity, chosen action, candidate
//! values, readiness), each command's lifecycle, every fill with its fee,
//! and the official mark at fixed horizons after each fill (markouts).
//! Derived from committed events only, kept outside the kernel state (no
//! WAL growth) and drained by the connector into its own durable store,
//! separate from the 60 s debug ring and the recovery WAL.
use crate::{
    engine::{Event, State},
    input::Fact,
};
use serde_json::{Value, json};

/// Horizons (s) of the official-mark maturity after a fill.
pub const MARKOUT_HORIZONS_S: [u64; 4] = [1, 10, 60, 300];

/// A fill waiting for its markouts.
#[derive(Debug, Clone)]
pub struct PendingMarkout {
    pub order_id: u64,
    pub trade_id: u64,
    pub side: i64,
    pub price: i64,
    pub filled_ns: u64,
    /// Horizons not yet matured.
    pub remaining: Vec<u64>,
}

/// The records of one committed event (`before` → `after`).
pub fn records(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
) -> Vec<Value> {
    let mut out = Vec::new();
    let seq = after.sequence;
    let clock = after.clock_ns;
    match event {
        Event::ContinuousDecision {
            proposal,
            delivered,
        } => out.push(json!({
            "kind": "decision",
            "seq": seq,
            "clock_ns": clock,
            // Frozen before any outcome: the whole proposal (artifact and
            // version identity, choice, values, advantage, readiness).
            "proposal": proposal,
            "delivered": delivered,
            "belief": after.continuous_state,
            "model_time": after.continuous_time,
        })),
        Event::ContinuousAssessment {
            proposal,
            delivered,
        } => out.push(json!({
            "kind": "assessment",
            "seq": seq,
            "clock_ns": clock,
            "proposal": proposal,
            "delivered": delivered,
        })),
        Event::EvidenceApplied { frame, .. } => {
            for fact in &frame.facts {
                match fact {
                    Fact::Fill { order_id, trade } => {
                        out.push(json!({
                            "kind": "fill",
                            "seq": seq,
                            "receive_ns": frame.receive_ns,
                            "order_id": order_id,
                            "trade": trade,
                            "order": after.orders.get(order_id),
                        }));
                        pending.push(PendingMarkout {
                            order_id: *order_id,
                            trade_id: trade.id,
                            side: trade.side,
                            price: trade.price,
                            filled_ns: frame.receive_ns,
                            remaining: MARKOUT_HORIZONS_S.to_vec(),
                        });
                    }
                    Fact::OfficialMark(mark) => {
                        for p in pending.iter_mut() {
                            p.remaining.retain(|h| {
                                let due = p.filled_ns.saturating_add(h * 1_000_000_000);
                                if mark.receive_ns < due {
                                    return true;
                                }
                                out.push(json!({
                                    "kind": "markout",
                                    "seq": seq,
                                    "order_id": p.order_id,
                                    "trade_id": p.trade_id,
                                    "horizon_s": h,
                                    "mark_receive_ns": mark.receive_ns,
                                    "mark_price_atoms": mark.price_atoms,
                                    "fill_price": p.price,
                                    "side": p.side,
                                }));
                                false
                            });
                        }
                        pending.retain(|p| !p.remaining.is_empty());
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    // Command lifecycle: every status change (prepared, attempted, unknown,
    // confirmed, rejected, expired...), with the command itself once.
    // Persistent maps: unchanged ones are skipped without a scan.
    let commands_changed = !before.commands.ptr_eq(&after.commands);
    let orders_changed = !before.orders.ptr_eq(&after.orders);
    for (id, intent) in after.commands.iter().filter(|_| commands_changed) {
        let old = before.commands.get(id);
        if old.is_none_or(|o| o.status != intent.status) {
            out.push(json!({
                "kind": "command",
                "seq": seq,
                "clock_ns": clock,
                "command_id": id,
                "status": intent.status,
                "command": if old.is_none() { Some(&intent.command) } else { None },
            }));
        }
    }
    // Order lifecycle: fills, terminal state, cancel races.
    for (id, order) in after.orders.iter().filter(|_| orders_changed) {
        let old = before.orders.get(id);
        let same = old.is_some_and(|o| {
            serde_json::to_value(&o.order).ok() == serde_json::to_value(&order.order).ok()
        });
        if !same {
            out.push(json!({
                "kind": "order",
                "seq": seq,
                "clock_ns": clock,
                "order_id": id,
                "order": order,
            }));
        }
    }
    out
}
