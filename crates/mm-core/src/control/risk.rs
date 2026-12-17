//! Side order is passive bid, ask. All prices and residuals are in ticks.
use super::{
    execution::OrderBelief, fair::Fair, select::ControlInputs, snapshot::LocalContinuation,
};
use crate::{Result, joint::control::OrderKey};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Clone, Default)]
pub(crate) struct Feedback {
    basis: String,
    samples: Arc<BTreeMap<(bool, u64), [Estimate; 2]>>,
    pending: [Option<Pending>; 2],
    races: [Option<Race>; 2],
}
#[derive(Debug, Clone)]
struct Race {
    key: OrderKey,
    start: u64,
    end: u64,
    regime: bool,
    predicted: f64,
    replace: usize,
    discount: f64,
    hit: Option<u64>,
    until: u64,
    after_ms: u64,
}
#[derive(Debug, Clone, Default)]
struct Wait {
    end: u64,
    predicted: f64,
    actual: f64,
    count: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Attribution {
    pub key: OrderKey,
    pub origin_ns: u64,
    pub receipt_ns: u64,
    pub execution_ms: u64,
    pub fair_ticks: f64,
    pub bias_ticks: f64,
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
    admitted: BTreeMap<OrderKey, (u64, u64)>,
    key: OrderKey,
    start: u64,
    after_ms: u64,
    bias: f64,
    sequence: u64,
    hit: Option<FillBatch>,
    retained: bool,
    predicted_variance: f64,
    end: u64,
    regime: bool,
    horizon: u64,
    expected: f64,
    discount: f64,
    last: f64,
    until: u64,
}
#[derive(Debug, Clone, Default)]
struct Estimate {
    waits: [Wait; 2],
    last: Option<Attribution>,
    predicted_variance: f64,
    end: u64,
    mass: f64,
    mass2: f64,
    mean: f64,
    variance: f64,
    discount: f64,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub last: Option<Attribution>,
    pub variance_ratio: Option<f64>,
    pub variance_information: f64,
    pub effective_windows: f64,
    pub mean_adverse_ticks: Option<f64>,
    pub premium_ticks: f64,
}
impl Feedback {
    pub(crate) fn for_basis(&self, basis: &str) -> Self {
        if self.basis == basis {
            self.clone()
        } else {
            Self::default()
        }
    }
    pub(crate) fn advance(
        &mut self,
        basis: Option<&str>,
        now: u64,
        cut: Option<(f64, u64)>,
        live: [Option<OrderKey>; 2],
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
        let Some((mid, until)) = cut else {
            self.pending = [None, None];
            self.races = [None, None];
            return;
        };
        for (s, slot) in self.races.iter_mut().enumerate() {
            let Some(mut r) = slot.take() else { continue };
            if r.until <= now.min(r.end) {
                continue;
            }
            if now < r.end {
                r.until = until;
                *slot = Some(r);
                continue;
            }
            // Censor a disappearing generation. No hypothetical replacement fills.
            if r.hit.is_none() && live[s] != Some(r.key) {
                continue;
            }
            let horizon = r.end - r.start;
            let wait = &mut Arc::make_mut(&mut self.samples)
                .entry((r.regime, horizon))
                .or_default()[s]
                .waits[r.replace];
            let decay = (-r.discount * r.end.saturating_sub(wait.end) as f64 * 1e-9).exp();
            wait.predicted = wait.predicted * decay + r.predicted.min(horizon as f64 * 1e-9);
            wait.actual = wait.actual * decay + (r.hit.unwrap_or(r.end) - r.start) as f64 * 1e-9;
            wait.end = r.end;
            wait.count = wait.count.saturating_add(1);
        }
        for (s, slot) in self.pending.iter_mut().enumerate() {
            let Some(mut o) = slot.take() else { continue };
            if o.until <= now.min(o.end) {
                continue;
            }
            if now <= o.end {
                o.last = mid;
                o.until = until;
            }
            if now < o.end {
                *slot = Some(o);
                continue;
            }
            let Some(b) = o.hit else { continue };
            let quantity_atoms = b.qty;
            let price_ticks = b.price;
            let loss = [1., -1.][s] * (o.expected - o.last);
            let v = &mut Arc::make_mut(&mut self.samples)
                .entry((o.regime, o.horizon))
                .or_default()[s];
            let decay = (-o.discount * o.end.saturating_sub(v.end) as f64 * 1e-9).exp();
            let old = v.mass * decay;
            let weight = quantity_atoms as f64;
            v.mass = old + weight;
            let share = weight / v.mass;
            v.mass2 = v.mass2 * decay * decay + weight * weight;
            v.last = Some(Attribution {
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
                fair_ticks: o.expected - o.bias,
                bias_ticks: o.bias,
                terminal_ticks: o.last,
                pre_report_mid_ticks: b.mid,
                edge_at_origin_ticks: [1., -1.][s] * (o.expected - o.bias - price_ticks),
                markout_ticks: [1., -1.][s] * (o.last - price_ticks),
                adverse_ticks: loss,
                decision_sequence: o.sequence,
                quantity_atoms,
                retained: o.retained,
            });
            v.predicted_variance += (o.predicted_variance - v.predicted_variance) * share;
            let diff = loss - v.mean;
            v.variance = old / v.mass * (v.variance + diff * diff * share);
            v.mean += diff * share;
            v.end = o.end;
            v.discount = o.discount;
        }
    }
    // Only a committed, admitted decision opens a label. Preview copies
    // cannot create production evidence. Keep the decision's original end.
    pub(crate) fn observe_decision(
        &mut self,
        d: &super::select::Decision,
        sequence: u64,
        now: u64,
        after_ms: u64,
        until: u64,
        discount: f64,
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
            let retained = t.eligibility[s] == super::quote::Eligibility::RetainPriority;
            if t.deferred[s].is_some()
                || !(retained || matches!(t.sides[s], super::quote::Side::Quote { .. }))
            {
                continue;
            }
            if let Some(p) = t.priority[s]
                && self.races[s]
                    .as_ref()
                    .is_none_or(|r| r.key != key && r.hit.is_none())
            {
                let predicted = if retained {
                    p.keep_seconds
                } else {
                    p.replace_seconds
                };
                self.races[s] = Some(Race {
                    key,
                    start: d.now_ns,
                    end,
                    regime: f.excitation_dominant,
                    predicted,
                    replace: usize::from(!retained),
                    discount,
                    hit: None,
                    until,
                    after_ms,
                });
            }
            if let Some(window) = self.pending[s].as_mut() {
                if window.hit.is_some() {
                    // A market window has a single frozen forecast even if a
                    // second generation trades before that forecast matures.
                    window.admitted.entry(key).or_insert((d.now_ns, after_ms));
                    continue;
                }
                if window.key == key {
                    continue;
                }
            }
            let bias = f.risk.validation_bias;
            self.pending[s] = Some(Pending {
                admitted: BTreeMap::from([(key, (d.now_ns, after_ms))]),
                key,
                start: d.now_ns,
                after_ms,
                bias,
                sequence,
                hit: None,
                retained,
                predicted_variance: t.risk[s].forecast_variance,
                end,
                regime: f.excitation_dominant,
                horizon: f.horizon_ns,
                expected: f.price + bias,
                discount,
                last: f.mid,
                until,
            });
        }
    }
    pub(crate) fn fill(
        &mut self,
        s: usize,
        key: OrderKey,
        receipt: u64,
        ms: u64,
        price: f64,
        qty: i64,
        mid: Option<f64>,
        before: i64,
        after: i64,
    ) -> Option<(f64, Option<u64>)> {
        if let Some(r) = self.races[s].as_mut()
            && r.key == key
            && ms > r.after_ms
            && receipt > r.start
            && receipt <= r.end
            && r.hit.is_none()
        {
            r.hit = Some(receipt);
        }
        let Some(o) = self.pending[s].as_mut() else {
            return None;
        };
        let &(start, cut) = o.admitted.get(&key)?;
        if qty <= 0 || !price.is_finite() || ms <= cut || receipt <= start || receipt > o.end {
            return None;
        }
        let first = if let Some(b) = o.hit.as_mut() {
            b.qty = b.qty.checked_add(i128::from(qty))?;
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
        Some((o.expected - o.bias, first))
    }
    pub(crate) fn wait_ratios(&self, s: usize, f: &Fair) -> Option<[f64; 2]> {
        let waits = &self.samples.get(&(f.excitation_dominant, f.horizon_ns))?[s].waits;
        if waits
            .iter()
            .any(|v| v.count == 0 || v.predicted <= 0. || v.actual <= 0.)
        {
            return None;
        }
        Some([0, 1].map(|j| waits[j].actual / waits[j].predicted))
    }
    fn at(&self, s: usize, now: u64, f: &Fair) -> Selection {
        let Some(rows) = self.samples.get(&(f.excitation_dominant, f.horizon_ns)) else {
            return Selection::default();
        };
        let v = &rows[s];
        if v.mass2 <= 0. {
            return Selection::default();
        }
        let n = v.mass * v.mass / v.mass2;
        let age = (-v.discount * now.saturating_sub(v.end) as f64 * 1e-9).exp();
        let information = (n - 1.).max(0.) * age;
        let noise = v.variance.max(f.price_mse);
        let signal = v.mean.max(0.).powi(2) * information;
        let premium = if signal > 0. {
            v.mean * signal / (signal + noise)
        } else {
            0.
        };
        Selection {
            last: v.last,
            variance_information: information,
            variance_ratio: if n > 1. && v.predicted_variance > 0. {
                let ratio = v.variance * n / (n - 1.) / v.predicted_variance;
                ratio.is_finite().then_some(ratio)
            } else {
                None
            },
            effective_windows: n,
            mean_adverse_ticks: Some(v.mean),
            premium_ticks: premium,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct SideRisk {
    pub selection: Selection,
    pub curvature: f64,
    pub reverse_lots_per_second: Option<f64>,
    pub queue_seconds: Option<f64>,
    pub queue_ahead: Option<f64>,
    pub release_seconds: Option<f64>,
    pub exit_limit_lots: i64,
    pub market_width: f64,
    pub uncertainty_ticks: f64,
    pub latency_ticks: f64,
    pub margin_pressure: f64,
    pub reachable_lots: f64,
    pub utilization: f64,
    pub downside_rate: f64,
    pub inventory_width: f64,
    pub half_width: f64,
    pub forecast_variance: f64,
    pub calibrated_variance: f64,
    pub entry_supported: bool,
    pub size_factor: f64,
    pub size_risk_ticks: f64,
    pub cancel_ticks: f64,
    pub relative_loss: f64,
}

#[derive(Clone, Copy)]
struct Exit {
    flow: f64,
    rate: f64,
    ahead: f64,
    lag: u64,
}
fn exit(f: &Fair, s: usize, d: usize, order: Option<&OrderBelief>, planned: bool) -> Option<Exit> {
    let row = f.ladder.get(d)?;
    let ahead = match order {
        Some(o) => o.queue_ahead_lots.as_ref()?.upper,
        None if planned => row.projected_depth[s]?,
        None => row.public_depth[s]?,
    };
    let entering = planned && order.is_none();
    let (flow, ns, lag) = if entering {
        (row.service[s]?, f.entry_ns[s], f.side_lag_ns[s])
    } else {
        (row.public_service[s]?, f.service_ns, 0)
    };
    let rate = flow * 1e9 / ns as f64;
    (rate.is_finite() && rate > 0. && ahead.is_finite() && ahead >= 0.).then_some(Exit {
        flow,
        rate,
        ahead,
        lag,
    })
}
pub(crate) fn distance(i: &ControlInputs<'_>, s: usize, price: i64) -> Option<usize> {
    let d = if s == 0 {
        i.touch.bid_ticks.checked_sub(price)?
    } else {
        price.checked_sub(i.touch.ask_ticks)?
    };
    usize::try_from(d).ok()
}

/// Capacity for the whole passive order. Deduct other reachable same-side
/// exposure, but do not count the order being replaced twice.
fn capacity(
    i: &ControlInputs<'_>,
    c: &LocalContinuation,
    s: usize,
    held: i64,
    exit: Option<Exit>,
) -> i64 {
    let [low, high] = i.reachable_inventory_lots;
    let other = if s == 0 { high } else { low.saturating_neg() }.saturating_sub(held);
    let available = c.operating_end_ns.saturating_sub(c.table_ns(i.now_ns)).min(
        i.earliest_funding_ns
            .saturating_sub(i.now_ns)
            .saturating_sub(1),
    );
    let budget = exit.map_or(0, |e| {
        // One flow interval per replenishment, also bounded by what can
        // actually clear the queue before the operating boundary.
        let clear = (e.rate * (available.saturating_sub(e.lag) as f64 * 1e-9) - e.ahead).max(0.);
        let room = if other > 0 {
            (clear - other as f64).max(0.)
        } else {
            clear
        };
        e.flow.min(room).floor() as i64
    });
    budget.saturating_add(other.saturating_neg().max(0))
}

pub(crate) fn planned_limit(
    i: &ControlInputs<'_>,
    c: &LocalContinuation,
    f: &Fair,
    s: usize,
    held: i64,
    opposite_price: i64,
    old: Option<&OrderBelief>,
) -> i64 {
    let reverse = 1 - s;
    if i.locked[reverse]
        || old.is_some_and(|o| !o.resting || o.command_pending || o.awaiting_rank())
    {
        return capacity(i, c, s, held, exit(f, reverse, 0, None, false));
    }
    if !f.measured_entry[reverse] || old.is_some_and(|o| o.price_ticks == opposite_price) {
        let current = match old {
            Some(o) => distance(i, reverse, o.price_ticks)
                .and_then(|d| exit(f, reverse, d, Some(o), false)),
            None => exit(f, reverse, 0, None, false),
        };
        return capacity(i, c, s, held, current);
    }
    let service =
        distance(i, reverse, opposite_price).and_then(|d| exit(f, reverse, d, None, true));
    capacity(i, c, s, held, service)
}

#[derive(Clone, Copy)]
struct MarketRisk {
    selection: Selection,
    variance: f64,
    tail_rate: f64,
    uncertainty: f64,
    latency_ticks: f64,
    market_width: f64,
    cancel_var: f64,
    relative_loss: f64,
    forecast_variance: f64,
    calibrated_variance: f64,
    scale: f64,
    reference: f64,
}

fn market_risk(
    f: &Fair,
    spread: f64,
    feedback: &Feedback,
    now: u64,
    entering: bool,
) -> Result<[MarketRisk; 2]> {
    let rate = (f.horizon_qv * 1e9 / f.horizon_ns as f64).max(f.error_rate);
    let cancel = f
        .timing
        .iter()
        .find(|t| t.operation == 1)
        .ok_or("missing cancellation timing")?;
    if !(f.mid_mse > 0. && f.mid_mse.is_finite() && f.price_mse.is_finite() && f.price_mse >= 0.) {
        return Err("invalid paired sizing losses".into());
    }
    let relative_loss = f.price_mse / f.mid_mse;
    let cancel_var =
        (cancel.expected_qv + cancel.shift_variance).max(rate * cancel.mean_ns as f64 * 1e-9);
    let mut timing_risk = [0.; 2];
    for s in 0..2 {
        if !entering || !f.measured_entry[s] {
            continue;
        }
        let operation = if f.amend.ok_or("missing execution side")?[s] {
            2
        } else {
            0
        };
        let clock = f
            .timing
            .iter()
            .find(|t| t.operation == operation)
            .ok_or("missing side timing")?;
        let timing_variance = |t: &super::fair::Timing| {
            (t.expected_qv + t.shift_variance).max(rate * t.mean_ns as f64 * 1e-9)
        };
        timing_risk[s] = timing_variance(clock);
    }
    let horizon = f.horizon_ns as f64 * 1e-9;

    Ok([0usize, 1].map(|s| {
        let selection = feedback.at(s, now, f);
        let tail_rate = f.downside_mse[s] * 2. / horizon;
        let variance = rate.max(tail_rate);
        let directional = (2. * f.side_lag_qv[s])
            .max(variance * f.side_lag_ns[s] as f64 * 1e-9)
            .sqrt();
        // Replace the symmetric sampling component by the larger directional
        // estimate. Do not add the same impact uncertainty to itself.
        let shared = (f.uncertainty_ticks - f.weight * f.impact_se_ticks).max(0.);
        let uncertainty =
            (shared + 2. * f.weight * f.side_impact_se_ticks[s]).max(f.uncertainty_ticks);
        let entry_var = if entering {
            directional.powi(2).max(timing_risk[s])
        } else {
            0.
        };
        let latency_ticks = entry_var.max(cancel_var).sqrt();
        let market_width = 0.5_f64
            .max(spread)
            .max(uncertainty)
            .max(latency_ticks)
            .max((2. * f.downside_mse[s]).sqrt());
        // Overlapping forecasts describe one price path. Combine the
        // conditional and public variance estimates by earned information.
        // Keep the timing and parameter envelopes even if fills look benign.
        let reference = spread.max(0.5);
        let forecast_variance = (f.horizon_qv * relative_loss).max(2. * f.downside_mse[s]);
        let mut calibrated_variance = forecast_variance;
        if let Some(ratio) = selection.variance_ratio {
            let public = f.risk.validation_windows;
            let private = selection.variance_information;
            calibrated_variance =
                forecast_variance * (public + private * ratio) / (public + private);
        }
        let exposure_variance = calibrated_variance.max(entry_var).max(cancel_var);

        let scale = (reference.powi(2) + uncertainty.powi(2) + exposure_variance).sqrt();
        MarketRisk {
            selection,
            variance,
            tail_rate,
            uncertainty,
            latency_ticks,
            market_width,
            cancel_var,
            relative_loss,
            forecast_variance,
            calibrated_variance,
            scale,
            reference,
        }
    }))
}

/// Time and market evidence can change after Prepare. Never increase
/// an approved size or reduce a price concession at dispatch.
pub(crate) fn keep_risk(
    i: &ControlInputs<'_>,
    f: &Fair,
    risk: &[SideRisk; 2],
) -> Result<[(f64, f64); 2]> {
    let m = market_risk(
        f,
        (i.touch.ask_ticks - i.touch.bid_ticks) as f64 * 0.5,
        &i.feedback,
        i.now_ns,
        false,
    )?;
    Ok([0, 1].map(|s| {
        let charge = risk[s].inventory_width + m[s].selection.premium_ticks;
        (
            m[s].market_width + charge,
            m[s].reference / (m[s].scale + charge),
        )
    }))
}

pub(crate) fn dispatch_risk(
    f: &Fair,
    spread: f64,
    feedback: &Feedback,
    now: u64,
    s: usize,
    inventory_width: f64,
) -> Result<(f64, f64)> {
    if !f.measured_entry[s] {
        return Err("unsupported maker timing".into());
    }
    let m = market_risk(f, spread, feedback, now, true)?[s];
    let charge = inventory_width + m.selection.premium_ticks;
    let width = m.market_width + charge;
    let factor = m.reference / (m.scale + charge);
    if !width.is_finite() || !factor.is_finite() || !(0. ..=1.).contains(&factor) {
        return Err("invalid dispatch risk".into());
    }
    Ok((width, factor))
}

pub(crate) fn assess(
    i: &ControlInputs<'_>,
    c: &LocalContinuation,
    f: &Fair,
    old: [Option<&OrderBelief>; 2],
    limits: [i64; 2],
    cash: f64,
    wealth: f64,
) -> Result<(f64, [SideRisk; 2])> {
    let q = i.inventory_lots;
    let [low, high] = i.reachable_inventory_lots;
    if low > q || high < q || f.horizon_ns <= f.lag_ns || !cash.is_finite() {
        return Err("invalid risk coordinates".into());
    }
    let gross = q.unsigned_abs() as f64 + high as f64 - low as f64;
    let spare = i.joint_extra_lots.max(0) as f64;
    let margin_pressure = gross / (gross + spare).max(1.);
    let spread = (i.touch.ask_ticks - i.touch.bid_ticks) as f64 * 0.5;
    let market = market_risk(f, spread, &i.feedback, i.now_ns, true)?;
    let mut center = f.price;
    let sides = [0usize, 1].map(|s| {
        let r = 1 - s;
        let held = old[s].map_or(0, |o| o.remaining_lots);
        let reverse = match old[r] {
            Some(o) if !i.locked[r] && o.resting && !o.command_pending && !o.awaiting_rank() => {
                distance(i, r, o.price_ticks).and_then(|d| exit(f, r, d, Some(o), false))
            }
            _ => exit(f, r, 0, None, false),
        };
        let MarketRisk {
            selection,
            variance,
            tail_rate,
            uncertainty,
            latency_ticks,
            market_width,
            cancel_var,
            relative_loss,
            forecast_variance,
            calibrated_variance,
            scale,
            reference,
        } = market[s];
        let exposed = if s == 0 {
            high.max(0)
        } else {
            low.saturating_neg().max(0)
        } as f64;
        let bound = limits[s].max(1) as f64;
        let utilization = (exposed / bound).clamp(0., 1.);
        // One exchange lot regularizes the barrier at exact capacity.
        let barrier = utilization.powi(2) / (1. - utilization + 1. / bound);
        let paired = (high as f64 - q as f64).min(q as f64 - low as f64);
        let pressure = barrier + margin_pressure + paired / bound + (1. - f.weight).max(0.);
        let curvature = cash / wealth * (1. + pressure);
        let reducing = if s == 0 { q < 0 } else { q > 0 };
        let release = reverse.map(|e| {
            // The current FIFO rank is a property of a generation. It
            // constrains the exit budget, not the account holding clock.
            let clearing = exposed.max(1.) / e.rate;
            match i.holding_by_side[s] {
                Some(observed) => clearing.max(observed),
                None => clearing,
            }
        });
        if q != 0
            && !reducing
            && let Some(time) = release
        {
            center -= q as f64 * curvature * variance * time;
        }
        let inventory_width = if let Some(time) = release.filter(|_| !reducing) {
            // Marginal cost of one lot, plus the reachable unbooked tail.
            let unbooked = (exposed - q.unsigned_abs() as f64).max(0.);
            curvature * variance * time * (0.5 + unbooked)
        } else {
            0.
        };
        let half_width = market_width + inventory_width + selection.premium_ticks;
        let size_risk_ticks = scale + inventory_width + selection.premium_ticks;
        let size_factor = reference / size_risk_ticks;
        SideRisk {
            selection,
            curvature,
            reverse_lots_per_second: reverse.map(|e| e.rate),
            queue_seconds: reverse.map(|e| e.ahead / e.rate),
            queue_ahead: reverse.map(|e| e.ahead),
            release_seconds: release,
            exit_limit_lots: capacity(i, c, s, held, reverse),
            market_width,
            uncertainty_ticks: uncertainty,
            latency_ticks,
            cancel_ticks: cancel_var.sqrt(),
            relative_loss,
            size_risk_ticks,
            margin_pressure,
            reachable_lots: exposed,
            utilization,
            downside_rate: tail_rate,
            inventory_width,
            half_width,
            forecast_variance,
            calibrated_variance,
            entry_supported: f.measured_entry[s],
            size_factor,
        }
    });
    // With an unidentified exit no new exposure can be justified.
    // Keep only the portion that reduces every reachable inventory.
    let mut sides = sides;
    if q != 0 && sides[usize::from(q < 0)].release_seconds.is_none() {
        for s in 0..2 {
            let held = old[s].map_or(0, |o| o.remaining_lots);
            sides[s].exit_limit_lots = capacity(i, c, s, held, None);
        }
    }
    if !center.is_finite()
        || sides.iter().any(|s| {
            !s.half_width.is_finite()
                || !s.calibrated_variance.is_finite()
                || !s.size_risk_ticks.is_finite()
                || !s.relative_loss.is_finite()
                || !(0. ..=1.).contains(&s.size_factor)
                || !s.curvature.is_finite()
                || s.release_seconds.is_some_and(|v| !v.is_finite())
        })
    {
        return Err("nonfinite side risk".into());
    }
    Ok((center, sides))
}
