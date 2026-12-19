//! Decision-horizon markouts are diagnostic. Only the separately paired,
//! same-horizon excess error is read by the side risk controller.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SideQuality {
    pub last_end_ns: u64,
    pub fills: u64,
    pub quantity_atoms: f64,
    pub mean_markout_ticks: f64,
    pub mean_mid_move_ticks: f64,
    pub mean_fair_edge_ticks: Option<f64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Quality {
    pub matched_windows: u64,
    pub matched_reports: u64,
    pub mean_first_receipt_wait_ns: Option<f64>,
    pub bbo_seconds: f64,
    pub both_best_fraction: Option<f64>,
    pub resting_seconds: [f64; 2],
    pub mean_distance_ticks: [Option<f64>; 2],
    pub maker_lots_per_resting_second: [Option<f64>; 2],
    pub hold_p95_ns_upper: Option<u64>,
    pub unmatched_maker_reports: u64,
    pub maker_by_horizon_ns: BTreeMap<u64, [SideQuality; 2]>,
    pub retired_markout_horizons: u64,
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
    fair: f64,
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
    best: f64,
    dist: [f64; 2],
    dist_seconds: [f64; 2],
    lots: [f64; 2],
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
    fn mark(&mut self, now: u64, cut: Option<(f64, u64)>, capacity: usize) {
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
                    if capacity == 0 {
                        self.report.censored_endpoints = self.report.censored_endpoints.saturating_add(1);
                        continue;
                    }
                    let cohorts = &mut self.report.maker_by_horizon_ns;
                    if !cohorts.contains_key(&r.horizon) && cohorts.len() >= capacity
                        && let Some((&old, _)) = cohorts.iter()
                            .min_by_key(|(_, sides)| sides[0].last_end_ns.max(sides[1].last_end_ns))
                    {
                        cohorts.remove(&old);
                        self.report.retired_markout_horizons =
                            self.report.retired_markout_horizons.saturating_add(1);
                    }
                    let s = &mut cohorts.entry(r.horizon).or_default()[r.side];
                    s.last_end_ns = end;
                    let sign = if r.side == 0 { 1. } else { -1. };
                    s.fills = s.fills.saturating_add(1);
                    s.quantity_atoms += r.qty;
                    let w = r.qty / s.quantity_atoms;
                    s.mean_markout_ticks +=
                        w * (sign * (terminal - r.price) - s.mean_markout_ticks);
                    s.mean_mid_move_ticks +=
                        w * (sign * (terminal - r.mid) - s.mean_mid_move_ticks);
                    let avg = s.mean_fair_edge_ticks.get_or_insert(0.);
                    *avg += w * (sign * (r.fair - r.price) - *avg);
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
        bbo: Option<[Option<f64>; 2]>,
    ) {
        if let Some((_, until, _)) = self.last {
            let seconds = until.min(to).saturating_sub(from) as f64 * 1e-9;
            self.report.covered_seconds += seconds;
            for s in 0..2 {
                if resting[s] {
                    self.report.resting_seconds[s] += seconds;
                }
            }
            if let Some(dist) = bbo {
                self.report.bbo_seconds += seconds;
                if dist == [Some(0.), Some(0.)] {
                    self.best += seconds;
                }
                for s in 0..2 {
                    if let Some(d) = dist[s] {
                        self.dist[s] += seconds * d;
                        self.dist_seconds[s] += seconds;
                    }
                }
            }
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
            if o.resting && !o.reduce_only && o.remaining_lots > 0 {
                keys[usize::from(o.side < 0)] = Some(key);
            }
        }
        keys
    }
    pub(super) fn observe_quality(&mut self, before: Option<(Ledger, u64, Option<f64>, bool)>) {
        let now = self.clock_ns;
        let cut = self.public_mid(now).ok();
        let budget = self.calibration_index_budget_bytes() as usize;
        self.realized.mark(now, cut, budget / std::mem::size_of::<(u64, [SideQuality; 2])>());
        let basis = self
            .model
            .as_ref()
            .and_then(|m| m.market_basis_sha256().ok());
        let tick = self.config.contract.units().tick;
        if let Some((ledger, origin, pre_mid, realtime)) = before {
            let lot = self.config.contract.units().lot;
            let cap = budget
                / std::mem::size_of::<FillOrigin>();
            let identified = |t: &crate::ledger::Trade| {
                t.maker == Some(true)
                    && t.forced_close_reason.is_none()
                    && t.managed_order_id.is_some()
                    && t.managed_order_generation.is_some()
                    && t.execution_ms.is_some()
            };
            for (prev, t) in ledger.trade_changes(&self.ledger) {
                let bounds = t.execution_ms.and_then(|ms| {
                    self.current_exchange_clock(now)?.exchange_clock_bounds_ns(ms)
                });
                // A terminal quantity may arrive before attribution. Resolve
                // each identity before settling any window from this frame.
                self.realized.feedback.identify(t, origin, bounds);
                if t.maker != Some(true) || t.forced_close_reason.is_some()
                    || prev.is_some_and(identified) || tick <= 0 || origin > now
                {
                    continue;
                }
                let side = usize::from(t.side < 0);
                let price = t.price as f64 / tick as f64;
                // Later metadata can supply a label but cannot reconstruct
                // a first private receipt or its contemporaneous mid.
                let direct = realtime && prev.is_none();
                let matched = match (t.managed_order_id, t.managed_order_generation, t.execution_ms) {
                    (Some(id), Some(generation), Some(ms)) => self.realized.feedback.fill(
                        side,
                        crate::joint::control::OrderKey { id, generation },
                        origin,
                        ms,
                        bounds,
                        direct,
                        price,
                        t.quantity,
                        if direct { pre_mid } else { None },
                        ledger.position,
                        self.ledger.position,
                    ),
                    _ => None,
                };
                if !direct { continue; }
                if cut.is_some() && lot > 0 && t.quantity > 0 {
                    self.realized.lots[side] += t.quantity as f64 / lot as f64;
                }
                let report = &mut self.realized.report;
                let (fair, horizon) = if let Some((forecast, wait, horizon)) = matched {
                    report.matched_reports = report.matched_reports.saturating_add(1);
                    if let Some(ns) = wait {
                        report.matched_windows = report.matched_windows.saturating_add(1);
                        report.mean_first_receipt_wait_ns =
                            Some(match report.mean_first_receipt_wait_ns {
                                Some(old) => old + (ns as f64 - old) / report.matched_windows as f64,
                                None => ns as f64,
                            });
                    }
                    (forecast, horizon)
                } else {
                    report.unmatched_maker_reports = report.unmatched_maker_reports.saturating_add(1);
                    continue;
                };
                {
                    // Measure from private receipt, not reducer scheduling.
                    // Never let queue delay push a missed endpoint forward.
                    let Some((mid, end)) = pre_mid.zip(origin.checked_add(horizon))
                        .filter(|&(_, end)| cut.is_some() && end > now && report.pending_endpoints < cap)
                    else {
                        report.censored_endpoints = report.censored_endpoints.saturating_add(1);
                        continue;
                    };
                    self.realized.pending.entry(end).or_default().push(FillOrigin {
                        side, price, qty: t.quantity as f64, mid, fair, horizon,
                    });
                    report.pending_endpoints += 1;
                }
            }
        }
        let live = self.live_quality_keys();
        self.realized.feedback.advance(basis.as_deref(), now, cut, live);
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
        r.hold_p95_ns_upper = percentile(95);
        if r.bbo_seconds > 0. {
            r.both_best_fraction = Some(q.best / r.bbo_seconds);
        }
        for s in 0..2 {
            if q.dist_seconds[s] > 0. {
                r.mean_distance_ticks[s] = Some(q.dist[s] / q.dist_seconds[s]);
            }
            if r.resting_seconds[s] > 0. {
                r.maker_lots_per_resting_second[s] = Some(q.lots[s] / r.resting_seconds[s]);
            }
        }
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
