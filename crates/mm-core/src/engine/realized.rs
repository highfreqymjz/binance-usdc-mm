//! Receipt-relative markouts measure execution risk separately from
//! decision-horizon forecast errors. Each reference uses only its own paired endpoints.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SideQuality {
    pub last_end_ns: u64,
    pub fills: u64,
    pub quantity_atoms: f64,
    pub mean_markout_ticks: f64,
    pub mid_quantity_atoms: f64,
    pub mean_mid_move_ticks: Option<f64>,
    pub fair_quantity_atoms: f64,
    pub mean_fair_edge_ticks: Option<f64>,
    /// Same matched quantity as fair edge. Their sum is matched gross markout.
    pub mean_signed_terminal_minus_fair_ticks: Option<f64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Quality {
    pub matched_windows: u64,
    pub matched_reports: u64,
    pub mean_first_receipt_wait_ns: Option<f64>,
    pub bbo_seconds: f64,
    pub both_best_fraction: Option<f64>,
    pub resting_seconds: [f64; 2],
    pub resting_lot_seconds: [f64; 2],
    pub maker_lots_per_resting_lot_second: [Option<f64>; 2],
    pub mean_distance_ticks: [Option<f64>; 2],
    pub maker_lots_per_resting_second: [Option<f64>; 2],
    pub hold_p95_ns_upper: Option<u64>,
    pub unmatched_maker_reports: u64,
    pub(crate) unmatched_by_reason: BTreeMap<crate::control::risk::FillMiss, u64>,
    pub late_matched_maker_reports: u64,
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
    pub holds_to_flat: u64,
    pub holds_through_zero: u64,
    pub reversed_into_atoms: u128,
    pub hold_p50_ns_upper: Option<u64>,
    pub hold_p99_ns_upper: Option<u64>,
    pub trading_wealth_18: Option<i128>,
}
impl Quality {
    // Empirical stress across the session's actual maker executions.
    // Horizon overlap weights transferability, never a count of independent hits.
    pub(crate) fn receipt_stress(&self, side: usize, horizon: u64, signed_tilt: f64) -> Option<f64> {
        let mut mass = [0.; 2];
        let mut loss = [0.; 2];
        for (&h, pair) in &self.maker_by_horizon_ns {
            let row = &pair[side];
            let relevance = h.min(horizon) as f64 / h.max(horizon) as f64;
            for (i, (atoms, movement)) in [
                (row.fair_quantity_atoms, row.mean_signed_terminal_minus_fair_ticks),
                (row.mid_quantity_atoms, row.mean_mid_move_ticks),
            ].into_iter().enumerate() {
                if let Some(delta) = movement {
                    // Normalize by paired volume, not overlap-weighted volume.
                    // Otherwise a single distant cohort gets full influence.
                    mass[i] += atoms;
                    loss[i] -= atoms * relevance * delta;
                }
            }
        }
        // Require edge relative to each observed anchor. For the mid
        // scenario s(F-P) = s(M-P) + s(F-M). Never assign F to a miss.
        [0., signed_tilt].into_iter().enumerate()
            .filter(|(i, _)| mass[*i] > 0.)
            .map(|(i, tilt)| (loss[i] / mass[i] + tilt).max(0.))
            .reduce(f64::max)
    }
}

#[derive(Clone, Debug)]
struct FillOrigin {
    side: usize,
    price: f64,
    qty: f64,
    mid: Option<f64>,
    fair: Option<f64>,
    horizon: u64,
}
#[derive(Clone, Default, Debug)]
pub(crate) struct Realized {
    pub(super) feedback: crate::control::risk::Feedback,
    pub(super) report: Quality,
    // Ex ante public diagnostic horizon, independent of execution attribution.
    pub(super) diagnostic_clock: Option<(u64, u64, u64)>,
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
        // A markout needs its two endpoints, not a gap-free path.
        // Invalidate the previous mark on a gap without erasing future ends.
        if self.last.is_some_and(|(last, _, _)| now < last) {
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
            let terminal = if end == now {
                cut.filter(|&(_, until)| end < until).map(|(mid, _)| mid)
            } else {
                self.last.filter(|&(at, until, _)| at <= end && end < until)
                    .map(|(_, _, mid)| mid)
            };
            let Some(terminal) = terminal else {
                self.report.censored_endpoints = self
                    .report
                    .censored_endpoints
                    .saturating_add(rows.len() as u64);
                continue;
            };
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
                if let Some(mid) = r.mid {
                    s.mid_quantity_atoms += r.qty;
                    let movement = sign * (terminal - mid);
                    let mean = s.mean_mid_move_ticks.get_or_insert(movement);
                    *mean += (r.qty / s.mid_quantity_atoms) * (movement - *mean);
                }
                if let Some(fair) = r.fair {
                    s.fair_quantity_atoms += r.qty;
                    let weight = r.qty / s.fair_quantity_atoms;
                    for (mean, delta) in [
                        (&mut s.mean_fair_edge_ticks, fair - r.price),
                        (&mut s.mean_signed_terminal_minus_fair_ticks, terminal - fair),
                    ] {
                        let avg = mean.get_or_insert(0.);
                        *avg += weight * (sign * delta - *avg);
                    }
                }
            }
        }
        self.last = cut.map(|(mid, until)| (now, until, mid));
    }
    pub(super) fn interval(
        &mut self,
        from: u64,
        to: u64,
        position: i64,
        after: i64,
        lot: i64,
        resting: [i64; 2],
        bbo: Option<[Option<f64>; 2]>,
    ) {
        if let Some((_, until, _)) = self.last {
            let seconds = until.min(to).saturating_sub(from) as f64 * 1e-9;
            self.report.covered_seconds += seconds;
            for s in 0..2 {
                if resting[s] > 0 {
                    self.report.resting_lot_seconds[s] += seconds * resting[s] as f64;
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
            if resting.iter().all(|&n| n > 0) {
                self.both += seconds;
            }
            if position != 0 && lot > 0 {
                self.report.inventory_seconds += seconds;
                self.inventory += seconds * (position as f64 / lot as f64).abs();
                if resting[usize::from(position > 0)] > 0 {
                    self.reverse += seconds;
                }
            }
        }
        self.feedback.residence.transition(to, position, after);
        if position == 0 && after != 0 {
            self.started = Some(to);
        } else if position != 0 && after == 0 {
            self.report.holds_to_flat = self.report.holds_to_flat.saturating_add(1);
            // A restored position has no observed opening time.
            if let Some(open) = self.started.take()
                && let Some(t) = to.checked_sub(open)
            {
                let bin = t.checked_next_power_of_two().unwrap_or(u64::MAX);
                let n = self.durations.entry(bin).or_default();
                *n = n.saturating_add(1);
                self.report.completed_holds = self.report.completed_holds.saturating_add(1);
            }
        } else if position.signum() != after.signum() {
            self.report.holds_through_zero = self.report.holds_through_zero.saturating_add(1);
            self.report.reversed_into_atoms += u128::from(after.unsigned_abs());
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
                    self.current_exchange_clock(now)?.fill_clock_bounds_ns(ms, origin)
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
                    _ => Err(crate::control::risk::FillMiss::MissingIdentity),
                };
                if !direct {
                    if matched.is_ok() {
                        let late = &mut self.realized.report.late_matched_maker_reports;
                        *late = late.saturating_add(1);
                    }
                    continue;
                }
                if cut.is_some() && lot > 0 && t.quantity > 0 {
                    self.realized.lots[side] += t.quantity as f64 / lot as f64;
                }
                let report = &mut self.realized.report;
                let (fair, wait, horizon) = match matched {
                    Ok((fair, wait, horizon)) => {
                        report.matched_reports = report.matched_reports.saturating_add(1);
                        (Some(fair), wait, horizon)
                    }
                    Err(reason) => {
                        let misses = report.unmatched_by_reason.entry(reason).or_default();
                        *misses = misses.saturating_add(1);
                        report.unmatched_maker_reports = report.unmatched_maker_reports.saturating_add(1);
                        // An unassigned fill can still measure execution quality
                        // on an active pre-receipt clock. Never attach a fair.
                        let Some((_, _, horizon)) = self.realized.diagnostic_clock
                            .filter(|&(start, admitted, h)| admitted < origin && origin - start < h)
                        else {
                            report.censored_endpoints = report.censored_endpoints.saturating_add(1);
                            continue;
                        };
                        (None, None, horizon)
                    }
                };
                if let Some(ns) = wait {
                    report.matched_windows = report.matched_windows.saturating_add(1);
                    report.mean_first_receipt_wait_ns =
                        Some(match report.mean_first_receipt_wait_ns {
                            Some(old) => old + (ns as f64 - old) / report.matched_windows as f64,
                            None => ns as f64,
                        });
                }
                {
                    // Measure from private receipt, not reducer scheduling.
                    // Never let queue delay push a missed endpoint forward.
                    let Some(end) = origin.checked_add(horizon)
                        .filter(|&end| end > now && report.pending_endpoints < cap)
                    else {
                        report.censored_endpoints = report.censored_endpoints.saturating_add(1);
                        continue;
                    };
                    self.realized.pending.entry(end).or_default().push(FillOrigin {
                        side, price, qty: t.quantity as f64, mid: pre_mid, fair, horizon,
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
            if r.resting_lot_seconds[s] > 0. {
                r.maker_lots_per_resting_lot_second[s] = Some(q.lots[s] / r.resting_lot_seconds[s]);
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

#[test]
fn markout_requires_exact_endpoint_coverage_only() {
    let mut r = Realized::default();
    for end in [3, 5, 7, 9] {
        r.pending.insert(end, vec![FillOrigin {
            side: 0, price: 10., qty: 1., mid: Some(10.), fair: Some(11.), horizon: end,
        }]);
    }
    r.report.pending_endpoints = 4;
    r.mark(1, Some((10., 8)), 4);
    r.mark(2, None, 4);
    r.mark(5, Some((12., 8)), 4);
    r.mark(10, Some((20., 12)), 4);
    assert_eq!(r.report.censored_endpoints, 2);
    assert_eq!(r.report.pending_endpoints, 0);
    for h in [5, 7] {
        assert_eq!(r.report.maker_by_horizon_ns[&h][0].mean_markout_ticks, 2.);
    }
}

#[test]
fn unassigned_execution_does_not_dilute_fair_edge() {
    let mut r = Realized::default();
    r.pending.insert(7, [None, Some(11.)].into_iter().map(|fair| FillOrigin {
        side: 0, price: 10., qty: 1., mid: fair.map(|_| 10.), fair, horizon: 5,
    }).collect());
    r.report.pending_endpoints = 2;
    r.mark(7, Some((12., 8)), 1);
    let row = &r.report.maker_by_horizon_ns[&5][0];
    assert_eq!(row.fills, 2);
    assert_eq!(row.quantity_atoms, 2.);
    assert_eq!(row.mid_quantity_atoms, 1.);
    assert_eq!(row.mean_mid_move_ticks, Some(2.));
    assert_eq!(row.fair_quantity_atoms, 1.);
    assert_eq!(row.mean_markout_ticks, 2.);
    assert_eq!(row.mean_fair_edge_ticks, Some(1.));
}

#[test]
fn signed_fair_decomposition_uses_only_paired_quantity_on_each_side() {
    let mut r = Realized::default();
    for side in 0..2 {
        for (price, qty, fair) in [(10., 1., Some(11.)), (12., 3., Some(13.)), (20., 9., None)] {
            r.pending.entry(7).or_default().push(FillOrigin {
                side, price, qty, mid: Some(11.), fair, horizon: 5,
            });
        }
    }
    assert_eq!(r.report.receipt_stress(0, 5, 0.), None);
    r.report.pending_endpoints = 6;
    r.mark(7, Some((12., 8)), 1);
    assert_eq!(r.report.receipt_stress(0, 5, 0.), Some(0.5));
    assert_eq!(r.report.receipt_stress(1, 5, 0.), Some(1.));
    assert_eq!(r.report.receipt_stress(1, 100, 0.), Some(0.05));
    assert_eq!(r.report.receipt_stress(1, 1, 0.), Some(0.2));
    for (row, sign) in r.report.maker_by_horizon_ns[&5].iter().zip([1., -1.]) {
        assert_eq!(row.quantity_atoms, 13.);
        assert_eq!(row.fair_quantity_atoms, 4.);
        assert_eq!(row.mean_fair_edge_ticks, Some(sign));
        assert_eq!(row.mean_signed_terminal_minus_fair_ticks, Some(-0.5 * sign));
        assert_eq!(row.mean_fair_edge_ticks.unwrap()
            + row.mean_signed_terminal_minus_fair_ticks.unwrap(), 0.5 * sign);
    }
}

#[test]
fn reversal_is_not_a_completed_flat_excursion() {
    let mut r = Realized::default();
    r.interval(0, 1, 0, 3, 1, [0; 2], None);
    r.interval(1, 3, 3, -4, 1, [0; 2], None);
    assert_eq!(r.report.holds_through_zero, 1);
    assert_eq!(r.report.completed_holds, 0);
    r.interval(3, 9, -4, 0, 1, [0; 2], None);
    assert_eq!(r.durations.get(&8), Some(&1));
    assert_eq!(r.report.completed_holds, 1);
}

#[test]
fn unmatched_receipt_prices_only_observed_mid_displacement() {
    let mut r = Realized::default();
    r.pending.insert(7, vec![
        FillOrigin { side: 0, price: 5986., qty: 9., mid: Some(5986.5), fair: None, horizon: 5 },
        FillOrigin { side: 0, price: 5986., qty: 90., mid: None, fair: None, horizon: 5 },
    ]);
    r.report.pending_endpoints = 2;
    r.mark(7, Some((5985.5, 8)), 1);
    let row = &r.report.maker_by_horizon_ns[&5][0];
    assert_eq!(row.fair_quantity_atoms, 0.);
    assert_eq!(row.mid_quantity_atoms, 9.);
    assert_eq!(r.report.receipt_stress(0, 5, -0.25), Some(0.75));
    assert_eq!(r.report.receipt_stress(0, 5, 0.25), Some(1.25));
    assert_eq!(r.report.receipt_stress(1, 5, 0.25), None);
}
