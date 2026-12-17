//! Fixed-clock markouts are diagnostic. Only the separately paired,
//! same-horizon excess error is read by the side risk controller.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SideQuality {
    pub fills: u64,
    pub quantity_atoms: f64,
    pub mean_markout_ticks: f64,
    pub mean_mid_move_ticks: f64,
    pub fair_quantity_atoms: f64,
    pub mean_fair_edge_ticks: Option<f64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Quality {
    pub matched_generation_windows: u64,
    pub unmatched_maker_reports: u64,
    pub maker_by_horizon_ns: BTreeMap<u64, [SideQuality; 2]>,
    pub censored_endpoints: u64,
    pub pending_endpoints: usize,
    pub covered_seconds: f64,
    pub both_resting_fraction: Option<f64>,
    pub inventory_seconds: f64,
    pub reverse_resting_fraction: Option<f64>,
    pub mean_abs_inventory_lots: Option<f64>,
    pub completed_holds: u64,
    pub hold_p50_ns_upper: Option<u64>,
    pub hold_p99_ns_upper: Option<u64>,
    pub trading_wealth_18: Option<i128>,
}
#[derive(Clone, Debug)]
struct FillOrigin {
    side: usize,
    price: f64,
    qty: f64,
    mid: f64,
    fair: Option<f64>,
    horizon: u64,
}
#[derive(Clone, Default, Debug)]
pub(crate) struct Realized {
    pub(super) feedback: crate::control::risk::Feedback,
    report: Quality,
    pending: BTreeMap<u64, Vec<FillOrigin>>,
    last: Option<(u64, u64, f64)>,
    started: Option<u64>,
    durations: BTreeMap<u64, u64>,
    both: f64,
    reverse: f64,
    inventory: f64,
}
impl Realized {
    fn censor(&mut self) {
        self.report.censored_endpoints = self
            .report
            .censored_endpoints
            .saturating_add(self.report.pending_endpoints as u64);
        self.pending.clear();
        self.report.pending_endpoints = 0;
        self.last = None;
    }
    fn mark(&mut self, now: u64, cut: Option<(f64, u64)>) {
        let Some((mid, until)) = cut else {
            self.censor();
            return;
        };
        if let Some((last, expires, previous)) = self.last {
            if now < last {
                self.censor();
            }
            while self
                .pending
                .first_key_value()
                .is_some_and(|(&end, _)| end <= now)
            {
                let Some((end, rows)) = self.pending.pop_first() else {
                    break;
                };
                self.report.pending_endpoints -= rows.len();
                if end >= expires {
                    self.report.censored_endpoints = self
                        .report
                        .censored_endpoints
                        .saturating_add(rows.len() as u64);
                    continue;
                }
                let terminal = if end == now { mid } else { previous };
                for r in rows {
                    let s = &mut self
                        .report
                        .maker_by_horizon_ns
                        .entry(r.horizon)
                        .or_default()[r.side];
                    let sign = if r.side == 0 { 1. } else { -1. };
                    s.fills = s.fills.saturating_add(1);
                    s.quantity_atoms += r.qty;
                    let w = r.qty / s.quantity_atoms;
                    s.mean_markout_ticks +=
                        w * (sign * (terminal - r.price) - s.mean_markout_ticks);
                    s.mean_mid_move_ticks +=
                        w * (sign * (terminal - r.mid) - s.mean_mid_move_ticks);
                    if let Some(f) = r.fair {
                        s.fair_quantity_atoms += r.qty;
                        let avg = s.mean_fair_edge_ticks.get_or_insert(0.);
                        *avg += r.qty / s.fair_quantity_atoms * (sign * (f - r.price) - *avg);
                    }
                }
            }
            if now >= expires {
                self.censor();
            }
        }
        self.last = Some((now, until, mid));
    }
    pub(super) fn interval(
        &mut self,
        from: u64,
        to: u64,
        position: i64,
        after: i64,
        lot: i64,
        resting: [bool; 2],
    ) {
        if let Some((_, until, _)) = self.last {
            let seconds = until.min(to).saturating_sub(from) as f64 * 1e-9;
            self.report.covered_seconds += seconds;
            if resting == [true, true] {
                self.both += seconds;
            }
            if position != 0 && lot > 0 {
                self.report.inventory_seconds += seconds;
                self.inventory += seconds * (position as f64 / lot as f64).abs();
                if resting[usize::from(position > 0)] {
                    self.reverse += seconds;
                }
            }
        }
        if position.signum() != after.signum() {
            if let Some(open) = self.started.take()
                && let Some(t) = to.checked_sub(open)
            {
                let bin = t.checked_next_power_of_two().unwrap_or(u64::MAX);
                let n = self.durations.entry(bin).or_default();
                *n = n.saturating_add(1);
                self.report.completed_holds = self.report.completed_holds.saturating_add(1);
            }
            self.started = (after != 0).then_some(to);
        }
    }
}
impl State {
    pub(super) fn live_quality_keys(&self) -> [Option<crate::joint::control::OrderKey>; 2] {
        let mut keys = [None, None];
        for (&key, o) in self.execution.orders.iter() {
            if o.resting && !o.reduce_only && !o.command_pending && o.remaining_lots > 0 {
                keys[usize::from(o.side < 0)] = Some(key);
            }
        }
        keys
    }
    pub(super) fn observe_quality(
        &mut self,
        before: Option<(Ledger, u64, Option<crate::control::fair::Fair>)>,
    ) {
        let now = self.clock_ns;
        let cut = self.public_mid(now).ok();
        self.realized.mark(now, cut);
        let basis = self
            .model
            .as_ref()
            .and_then(|m| m.market_basis_sha256().ok());
        let tick = self.config.contract.units().tick;
        // Only the first transition to a fully attributed real maker fill
        // qualifies. Role enrichment cannot duplicate a previously scored fill.
        if let Some((ledger, origin, _)) = before.as_ref()
            && tick > 0
            && *origin <= now
        {
            let identified = |t: &crate::ledger::Trade| {
                (t.maker == Some(true)
                    && t.forced_close_reason.is_none()
                    && t.managed_order_id.is_some()
                    && t.managed_order_generation.is_some()
                    && t.execution_ms.is_some())
            };
            for (prev, t) in ledger.trade_changes(&self.ledger) {
                if !identified(t) || prev.is_some_and(identified) {
                    continue;
                }
                let (Some(id), Some(generation), Some(ms)) = (
                    t.managed_order_id,
                    t.managed_order_generation,
                    t.execution_ms,
                ) else {
                    continue;
                };
                let key = crate::joint::control::OrderKey { id, generation };
                let matched = self.realized.feedback.fill(
                    usize::from(t.side < 0),
                    key,
                    *origin,
                    ms,
                    t.price as f64 / tick as f64,
                    t.quantity,
                );
                let n = if matched {
                    &mut self.realized.report.matched_generation_windows
                } else {
                    &mut self.realized.report.unmatched_maker_reports
                };
                *n = n.saturating_add(1);
            }
        }
        let live = self.live_quality_keys();
        self.realized
            .feedback
            .advance(basis.as_deref(), now, cut, live);
        let Some((ledger, _, forecast)) = before else {
            return;
        };
        let fair = forecast.as_ref().map(|f| f.price);
        // Bounded by the existing Core index memory budget. Refused samples
        // count as censored and never affect the ledger.
        let cap =
            self.calibration_index_budget_bytes() as usize / std::mem::size_of::<FillOrigin>();
        for (_, trade) in ledger.trade_changes(&self.ledger).filter(|(prev, t)| {
            prev.is_none() && t.maker == Some(true) && t.forced_close_reason.is_none()
        }) {
            for horizon in [100_000_000, 1_000_000_000] {
                let Some(((mid, _), end)) = cut
                    .zip(now.checked_add(horizon))
                    .filter(|_| tick > 0 && self.realized.report.pending_endpoints < cap)
                else {
                    self.realized.report.censored_endpoints =
                        self.realized.report.censored_endpoints.saturating_add(1);
                    continue;
                };
                self.realized
                    .pending
                    .entry(end)
                    .or_default()
                    .push(FillOrigin {
                        side: usize::from(trade.side < 0),
                        price: trade.price as f64 / tick as f64,
                        qty: trade.quantity as f64,
                        mid,
                        fair,
                        horizon,
                    });
                self.realized.report.pending_endpoints += 1;
            }
        }
    }
    pub(crate) fn quality(&self) -> Quality {
        let q = &self.realized;
        let mut r = q.report.clone();
        let percentile = |pct: u128| {
            let mut sum = 0u128;
            q.durations.iter().find_map(|(&t, &count)| {
                sum += count as u128;
                (sum * 100 >= pct * q.report.completed_holds as u128).then_some(t)
            })
        };
        r.hold_p50_ns_upper = percentile(50);
        r.hold_p99_ns_upper = percentile(99);
        if r.covered_seconds > 0. {
            r.both_resting_fraction = Some(q.both / r.covered_seconds);
            r.mean_abs_inventory_lots = Some(q.inventory / r.covered_seconds);
        }
        if r.inventory_seconds > 0. {
            r.reverse_resting_fraction = Some(q.reverse / r.inventory_seconds);
        }
        r.trading_wealth_18 = (|| {
            if self.ledger.missing_fees() != 0 {
                return None;
            }
            let (cash, scale) = self
                .ledger
                .exact_trading_cash_ratio(self.config.contract.money_decimals)
                .ok()?;
            if self.ledger.position == 0 {
                return Some(cash);
            }
            let mark = self.official_mark.as_ref()?.price_atoms;
            cash.checked_add(self.ledger.marked_position(mark).ok()?.checked_mul(scale)?)
        })();
        r
    }
}
