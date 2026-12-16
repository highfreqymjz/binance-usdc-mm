//! Cold reconciliation only. Venue milliseconds never mix with local receipt times.
use super::{CommandRow, ExecutionChange};
use crate::Result;
use mm_core::{
    engine::{CommandOrigin, ReceiptOutcome, State},
    joint::control::{Action, OrderKey},
};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Default, Serialize)]
pub struct Continuity {
    pub closed_intervals: usize,
    pub missing_intervals: usize,
    pub proven_dual_ms: u64,
    pub proven_dual_inventory_ms: Option<u64>,
    pub proven_dual_flat_ms: Option<u64>,
    pub full_fill_to_same_side_effect_ms: Vec<u64>,
    pub unmatched_full_fills: usize,
    pub cancel_handoffs: BTreeMap<String, usize>,
}

#[derive(Default)]
struct Change {
    active: [i64; 2],
    inventory: i128,
}

fn integrate(events: BTreeMap<u64, Change>, opening: i64) -> (u64, u64) {
    let mut previous = 0;
    let mut live = [0; 2];
    let mut q = i128::from(opening);
    let mut dual = 0;
    let mut held = 0;
    for (at, change) in events {
        if live.iter().all(|&n| n > 0) {
            dual += at - previous;
            if q != 0 {
                held += at - previous;
            }
        }
        for (n, delta) in live.iter_mut().zip(change.active) {
            *n += delta;
        }
        q += change.inventory;
        previous = at;
    }
    (dual, held)
}

pub(super) fn measure(
    state: &State,
    rows: &[CommandRow],
    changes: &[ExecutionChange],
    opening: i64,
) -> Result<Continuity> {
    let mut report = Continuity::default();
    let mut events = BTreeMap::<u64, Change>::new();
    let mut inventory_known = true;
    for fill in changes.iter().filter(|f| f.newly_booked) {
        if let Some(at) = fill.execution_ms_at_close {
            events.entry(at).or_default().inventory +=
                i128::from(fill.side) * i128::from(fill.quantity);
        } else {
            inventory_known = false;
        }
    }
    let mut refill = [None; 2];
    for row in rows {
        if matches!(row.action, Action::Cancel { .. }) && row.sent_ns.is_some() {
            let reason = row
                .protection_reason
                .as_deref()
                .unwrap_or(match row.origin {
                    CommandOrigin::Economic => "economic",
                    CommandOrigin::CrossedBook => "crossed_book",
                    CommandOrigin::Protective => "protection_unspecified",
                    CommandOrigin::SafeExit => "safe_exit",
                });
            *report.cancel_handoffs.entry(reason.to_owned()).or_default() += 1;
        }
        let Action::Post { side, .. } = row.action else {
            continue;
        };
        if row.attempted_ns.is_none()
            || row.status == mm_core::engine::CommandStatus::Rejected
            || row
                .receipt
                .as_ref()
                .is_some_and(|r| r.outcome == ReceiptOutcome::Rejected)
        {
            continue;
        }
        let s = usize::from(side < 0);
        let start = row
            .receipt
            .as_ref()
            .filter(|r| r.outcome == ReceiptOutcome::Accepted)
            .and_then(|r| r.effective_ms.or(r.placed_ms));
        if let Some(end) = refill[s].take() {
            if let Some(delay) = start.and_then(|at| at.checked_sub(end)) {
                report.full_fill_to_same_side_effect_ms.push(delay);
            } else {
                report.unmatched_full_fills += 1;
            }
        }
        // Amend preserves the order id. A local Cancel attempt is never an end.
        let terminal = match state.orders.get(&row.order_id) {
            Some(order) if order.order.terminal => state.settled_native_terminal(&OrderKey {
                id: row.order_id,
                generation: order.generation,
            })?,
            _ => None,
        };
        let full = row.order_terminal == Some(true)
            && row.order_total.is_some()
            && row.order_filled == row.order_total;
        let last_fill = full
            .then(|| {
                row.fills
                    .iter()
                    .map(|f| f.execution_ms)
                    .collect::<Option<Vec<_>>>()?
                    .into_iter()
                    .max()
            })
            .flatten();
        let end = last_fill.or_else(|| terminal.map(|t| t.transaction_ms));
        if full {
            refill[s] = end;
            report.unmatched_full_fills += usize::from(end.is_none());
        }
        if let Some((lo, hi)) = start.zip(end).filter(|(lo, hi)| lo <= hi) {
            events.entry(lo).or_default().active[s] += 1;
            events.entry(hi).or_default().active[s] -= 1;
            report.closed_intervals += 1;
        } else {
            report.missing_intervals += 1;
        }
    }
    report.unmatched_full_fills += refill.iter().flatten().count();
    let (dual, held) = integrate(events, opening);
    report.proven_dual_ms = dual;
    report.proven_dual_inventory_ms = inventory_known.then_some(held);
    report.proven_dual_flat_ms = inventory_known.then_some(dual - held);
    Ok(report)
}

#[test]
fn exchange_overlap_partitions_at_fill_and_excludes_unmatched_orders() {
    let events = [
        (10, [1, 0], 0),
        (12, [0, 1], 0),
        (15, [0, 0], 1),
        (19, [-1, 0], 0),
        (22, [0, -1], -1),
    ]
    .map(|(t, active, inventory)| (t, Change { active, inventory }));
    assert_eq!(integrate(events.into(), 0), (7, 4));
}
