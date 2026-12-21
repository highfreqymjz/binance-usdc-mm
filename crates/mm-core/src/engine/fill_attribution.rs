//! Read-only matching of booked fills to frozen decisions. No quote inputs.
use crate::joint::control::OrderKey;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub(crate) struct FillAttribution {
    basis: String,
    pending: [BTreeMap<(OrderKey, u64), Pending>; 2],
    renewals: [BTreeMap<(OrderKey, u64), Pending>; 2],
    pub(crate) last_attribution: [Option<Attribution>; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Attribution {
    pub key: OrderKey,
    pub origin_ns: u64,
    pub receipt_ns: u64,
    pub execution_ms: u64,
    pub fair_ticks: f64,
    pub terminal_ticks: f64,
    pub pre_report_mid_ticks: Option<f64>,
    pub edge_at_origin_ticks: f64,
    pub markout_ticks: f64,
    pub adverse_ticks: f64,
    pub price_ticks: f64,
    pub decision_sequence: u64,
    pub quantity_atoms: i128,
    pub reports: u64,
    pub last_receipt_ns: u64,
    pub last_execution_ms: u64,
    pub last_key: OrderKey,
    pub position_before: i64,
    pub position_after: i64,
    pub retained: bool,
}
#[derive(Debug, Clone)]
struct FillBatch {
    receipt: u64,
    ms: u64,
    price: f64,
    qty: i128,
    mid: Option<f64>,
    last_receipt: u64,
    last_execution: u64,
    last_key: OrderKey,
    count: u64,
    before: i64,
    after: i64,
}
#[derive(Debug, Clone)]
struct Pending {
    key: OrderKey,
    not_before_ns: Option<u64>,
    // Ownership of fills is (after_ns,end]. Forecast origin remains start.
    after_ns: u64,
    start: u64,
    exposed: bool,
    settled: bool,
    coverage: Vec<(u64, u64)>,
    unresolved: Vec<u64>,
    ambiguous: bool,
    sequence: u64,
    hit: Option<FillBatch>,
    retained: bool,
    end: u64,
    horizon: u64,
    expected: f64,
    last: f64,
    until: u64,
}

fn fill_loss(side: usize, fair: f64, terminal: f64) -> f64 {
    [1., -1.][side] * (fair - terminal)
}

#[test]
fn fill_loss_is_frozen_edge_less_same_window_markout() {
    // SOLUSDC decision 7157967, sell at 6092, terminal mid 6092.
    let fair = 6091.492481289193;
    let loss = fill_loss(1, fair, 6092.);
    assert_eq!(loss, 0.5075187108068349);
    assert_eq!(fill_loss(0, fair, 6092.), -loss);

}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum FillMiss {
    MissingIdentity,
    MissingClock,
    NoGenerationWindow,
    OutsideWindow,
    InconsistentClock,
    StraddlesWindow,
    InvalidFill,
    QuantityOverflow,
}

impl FillAttribution {
    // A settled generation proves no further fills for that key. An
    // exhaustive reconciliation proves only its covered exchange interval.
    pub(crate) fn reconcile(&mut self, terminals: &[crate::engine::SettledNativeTerminal],
        covered: Option<(u64, u64)>) {
        for windows in self.pending.iter_mut().chain(self.renewals.iter_mut()) {
            for o in windows.values_mut() {
                if o.settled { continue; }
                if terminals.iter().any(|t| t.order == o.key) {
                    o.settled = true;
                    continue;
                }
                let Some((mut a, mut b)) = covered else { continue };
                if a >= b || b <= o.after_ns || a > o.end { continue; }
                o.coverage.retain(|&(left, right)| {
                    if right < a || left > b { return true; }
                    a = a.min(left);
                    b = b.max(right);
                    false
                });
                o.settled = a <= o.after_ns && o.end < b;
                if !o.settled { o.coverage.push((a, b)); }
            }
        }
    }
    // A terminal confirms cumulative quantity, not maker role, exchange
    // timestamp or generation. Block just the potentially affected windows.
    pub(crate) fn identify(&mut self, t: &crate::ledger::Trade, receipt: u64,
        bounds: Option<(u64, u64)>) {
        let Some(id) = t.managed_order_id else { return };
        let side = usize::from(t.side < 0);
        for pool in [&mut self.pending[side], &mut self.renewals[side]] {
            for o in pool.values_mut().filter(|o| o.key.id == id) {
                o.unresolved.retain(|key| *key != t.id);
                if receipt <= o.after_ns || t.maker == Some(false) || t.forced_close_reason.is_some()
                    || t.managed_order_generation.is_some_and(|g| g != o.key.generation)
                    || bounds.is_some_and(|(a,b)| a > o.end || b <= o.after_ns)
                { continue; }
                if t.maker.is_none() || t.execution_ms.is_none() || t.managed_order_generation.is_none() {
                    o.unresolved.push(t.id);
                }
            }
        }
    }
    // Tighten the causal lower bound at admission and again at socket
    // handoff. Neither event alone proves a venue execution.
    pub(crate) fn exposure_bound(&mut self, action: &crate::joint::control::Action,
        sequence: Option<u64>, at: u64) {
        use crate::joint::control::Action;
        let Some(sequence) = sequence else { return };
        let key = match action {
            Action::Post { key, .. } => *key,
            Action::Amend { key, new_generation, .. } =>
                OrderKey { id: key.id, generation: *new_generation },
            _ => return,
        };
        for pool in &mut self.pending {
            if let Some((_, window)) = pool.range_mut((key, 0)..=(key, at)).next_back()
                && window.sequence == sequence
            {
                window.not_before_ns = Some(window.not_before_ns.map_or(at, |prev| prev.max(at)));
                break;
            }
        }
    }
    // No venue exposure was possible for this proposed generation.
    // Never erase a previous generation or a renewal of its actual order.
    pub(crate) fn abandon_entry(&mut self, key: OrderKey, sequence: u64) {
        for s in 0..2 {
            let row = self.pending[s].range((key, 0)..=(key, u64::MAX))
                .find(|(_, o)| o.sequence == sequence && !o.exposed && o.hit.is_none())
                .map(|(index, _)| *index);
            if let Some(index) = row { self.pending[s].remove(&index); }
        }
    }
    pub(crate) fn acknowledge(&mut self, live: [Option<OrderKey>; 2], now: u64) {
        for (s, key) in live.into_iter().enumerate() {
            let Some(key) = key else { continue };
            for pool in [&mut self.pending[s], &mut self.renewals[s]] {
                if let Some((_, o)) = pool.range_mut((key, 0)..=(key, now)).rev()
                    .find(|(_, o)| o.after_ns <= now)
                    && now < o.end
                {
                    o.exposed = true;
                }
            }
        }
    }
    pub(crate) fn advance(
        &mut self,
        basis: Option<&str>,
        now: u64,
        cut: Option<(f64, u64)>,
    ) {
        let Some(basis) = basis else {
            *self = Self::default();
            return;
        };
        if self.basis != basis {
            *self = Self {
                basis: basis.into(),
                ..Default::default()
            };
        }
        for batch in [&mut self.pending, &mut self.renewals] {
            for (s, windows) in batch.iter_mut().enumerate() {
                let last = &mut self.last_attribution[s];
                windows.retain(|_, o| {
                    // An intermediate book gap invalidates this mark only.
                    // Never use a post-end observation for the frozen label.
                    if now <= o.end {
                        if let Some((mid, until)) = cut {
                            o.last = mid;
                            o.until = until;
                        } else {
                            o.until = now;
                        }
                    }
                    if now >= o.end && o.until <= o.end { return false; }
                    if now < o.end || !o.settled || !o.unresolved.is_empty() { return true; }
                    if o.ambiguous || last.is_some_and(|v| v.origin_ns > o.start) { return false; }
                    let Some(b) = &o.hit else { return false };
                    let quantity_atoms = b.qty;
                    let price_ticks = b.price;
                    let loss = fill_loss(s, o.expected, o.last);
                    *last = Some(Attribution {
                        key: o.key,
                        origin_ns: o.start,
                        receipt_ns: b.receipt,
                        execution_ms: b.ms,
                        reports: b.count,
                        last_receipt_ns: b.last_receipt,
                        last_execution_ms: b.last_execution,
                        last_key: b.last_key,
                        position_before: b.before,
                        position_after: b.after,
                        price_ticks,
                        fair_ticks: o.expected,
                        terminal_ticks: o.last,
                        pre_report_mid_ticks: b.mid,
                        edge_at_origin_ticks: [1., -1.][s] * (o.expected - price_ticks),
                        markout_ticks: [1., -1.][s] * (o.last - price_ticks),
                        adverse_ticks: loss,
                        decision_sequence: o.sequence,
                        quantity_atoms,
                        retained: o.retained,
                    });
                    false
                });
            }
        }
    }
    // Only a committed, admitted decision opens a label. Preview copies
    // cannot create production evidence. Keep the decision's original end.
    pub(crate) fn observe_decision(
        &mut self,
        d: &crate::control::select::Decision,
        sequence: u64,
        now: u64,
        until: u64,
        budget: usize,
        live: [Option<OrderKey>; 2],
    ) {
        let (Some(t), Some(desired)) = (d.target.as_deref(), d.desired_state.as_ref()) else {
            return;
        };
        let f = &t.fair;
        let Some(end) = d.now_ns.checked_add(f.horizon_ns) else {
            return;
        };
        if end <= now || self.basis.is_empty() || until <= now {
            return;
        }
        for s in 0..2 {
            let Some(key) = desired.resting_key(s) else {
                continue;
            };
            let retained = t.eligibility[s] == crate::control::quote::Eligibility::RetainPriority;
            if t.deferred[s].is_some() || (retained && live[s] != Some(key))
                || !(retained || matches!(t.sides[s], crate::control::quote::Side::Quote { .. }))
            {
                continue;
            }
            // The next review need not coincide with expiry. Stage one
            // prospective renewal beyond the active interval. Only a
            // still-future successor can be replaced, never a live label.
            let latest = [&self.pending[s], &self.renewals[s]].into_iter()
                .filter_map(|pool| pool.range((key, 0)..=(key, u64::MAX)).next_back())
                .max_by_key(|(_, o)| o.end);
            // A deferred review cannot claim fills already observed by
            // commit. Preserve its original forecast origin and expiry.
            let mut after_ns = now;
            let mut replace = None;
            if let Some((index, prior)) = latest {
                if prior.start >= d.now_ns { continue; }
                if prior.end > now {
                    if !retained { continue; }
                    if prior.after_ns > now {
                        if !prior.retained || end < prior.end { continue; }
                        after_ns = prior.after_ns;
                        replace = Some(*index);
                    } else {
                        after_ns = prior.end;
                    }
                }
            }
            if end <= after_ns { continue; }
            // A replacement must freeze its own fair and exposure clock.
            let frozen = Pending {
                key,
                not_before_ns: None,
                after_ns,
                start: d.now_ns,
                exposed: retained && now >= after_ns,
                settled: false,
                coverage: Vec::new(),
                unresolved: Vec::new(),
                ambiguous: false,
                sequence,
                hit: None,
                retained,
                end,
                horizon: f.horizon_ns,
                expected: f.price,
                last: f.mid,
                until,
            };
            // Keep zero-fill controls until the same settlement boundary
            // as fills. Repeated reviews cannot continually move their end.
            let pool = if retained { &mut self.renewals } else { &mut self.pending };
            // The same generation can survive multiple disjoint renewals.
            // Delayed settlement must not block observing its next interval.
            // Censor the oldest unresolved observation under index pressure.
            // Never turn a missing private proof into a zero-fill sample.
            let cap = budget / (8 * std::mem::size_of::<Pending>());
            if cap == 0 { continue; }
            if let Some(index) = replace {
                pool[s].remove(&index);
            } else if after_ns > now && pool[s].len() >= cap {
                continue;
            }
            if pool[s].len() >= cap
                && let Some(old) = pool[s].values().min_by_key(|o| o.start).map(|o| (o.key, o.start))
            {
                pool[s].remove(&old);
            }
            pool[s].insert((key, frozen.start), frozen);
        }
    }
    pub(crate) fn fill(
        &mut self,
        s: usize,
        key: OrderKey,
        receipt: u64,
        ms: u64,
        execution_bounds: Option<(u64, u64)>,
        price: f64,
        qty: i64,
        mid: Option<f64>,
        before: i64,
        after: i64,
    ) -> std::result::Result<(f64, Option<u64>, u64), FillMiss> {
        let record = |o: &mut Pending| {
            // The execution precedes receipt. A late receipt can still
            // identify an in-window execution while the origin is open.
            let start = o.after_ns;
            if receipt <= start { return Err(FillMiss::OutsideWindow); }
            let Some((earliest, latest)) = execution_bounds else {
                o.ambiguous = true;
                return Err(FillMiss::MissingClock);
            };
            let earliest = o.not_before_ns.map_or(earliest, |at| earliest.max(at));
            let latest = latest.min(receipt);
            if earliest > latest {
                o.ambiguous = true;
                return Err(FillMiss::InconsistentClock);
            }
            if latest <= start || earliest > o.end { return Err(FillMiss::OutsideWindow); }
            if qty <= 0 || !price.is_finite() {
                o.ambiguous = true;
                return Err(FillMiss::InvalidFill);
            }
            if earliest <= start || latest > o.end {
                o.ambiguous = true;
                return Err(FillMiss::StraddlesWindow);
            }
            let first = if let Some(b) = o.hit.as_mut() {
                let Some(total) = b.qty.checked_add(i128::from(qty)) else {
                    o.ambiguous = true;
                    return Err(FillMiss::QuantityOverflow);
                };
                b.qty = total;
                b.price += (price - b.price) * (qty as f64 / b.qty as f64);
                b.count = b.count.saturating_add(1);
                b.ms = b.ms.min(ms);
                b.last_execution = b.last_execution.max(ms);
                if receipt >= b.last_receipt {
                    b.last_receipt = receipt;
                    b.last_key = key;
                    b.after = after;
                }
                None
            } else {
                o.hit = Some(FillBatch {
                    receipt,
                    ms,
                    price,
                    qty: i128::from(qty),
                    mid,
                    last_receipt: receipt,
                    last_execution: ms,
                    last_key: key,
                    count: 1,
                    before,
                    after,
                });
                Some(receipt - o.start)
            };
            Ok((o.expected, first, o.horizon))
        };
        // Visit all possible origins, including both sides of a clock
        // uncertainty interval. Only a wholly contained fill can match.
        let mut miss = FillMiss::NoGenerationWindow;
        for pool in [&mut self.pending[s], &mut self.renewals[s]] {
            for (_, o) in pool.range_mut((key, 0)..=(key, receipt)) {
                match record(o) {
                    // Same-generation windows are disjoint.
                    Ok(hit) => return Ok(hit),
                    Err(FillMiss::OutsideWindow) if miss != FillMiss::NoGenerationWindow => {}
                    Err(reason) => miss = reason,
                }
            }
        }
        Err(miss)
    }

}
