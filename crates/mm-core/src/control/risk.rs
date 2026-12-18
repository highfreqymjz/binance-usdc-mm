//! Side order is passive bid, ask. All prices and residuals are in ticks.
use super::{
    execution::OrderBelief, fair::Fair, select::ControlInputs,
};
use crate::{Result, joint::control::OrderKey};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Clone, Default)]
pub(crate) struct Feedback {
    basis: String,
    samples: Arc<BTreeMap<(bool, u64), [Estimate; 2]>>,
    pending: [BTreeMap<OrderKey, Pending>; 2],
    renewals: [BTreeMap<OrderKey, Pending>; 2],
    renewal_samples: Arc<BTreeMap<(bool, u64), [Estimate; 2]>>,
    races: [Option<Race>; 2],
}
#[derive(Debug, Clone)]
struct Race {
    key: OrderKey,
    start: u64,
    end: u64,
    regime: bool,
    predicted: f64,
    last_live: Option<u64>,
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
    lower: f64,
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
    key: OrderKey,
    start: u64,
    bias: f64,
    sequence: u64,
    hit: Option<FillBatch>,
    proposed_premium: f64,
    proposed_excess: f64,
    applied_premium: f64,
    applied_excess: f64,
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
// Weighted least squares of realized incremental loss on the proposal
// frozen before the fill. Score the proposal even when its deployed weight
// is zero. The public estimate is the origin of both regressions.
#[derive(Debug, Clone, Default)]
struct Calibration {
    cross: f64,
    square: f64,
    deployed_gain: f64,
}
impl Calibration {
    fn update(&mut self, proposed: f64, applied: f64, realized: f64, share: f64) {
        self.deployed_gain += (applied * (2. * realized - applied) - self.deployed_gain) * share;
        self.cross += (proposed * realized - self.cross) * share;
        self.square += (proposed * proposed - self.square) * share;
    }
    fn coefficient(&self) -> f64 {
        if self.square > 0. {
            (self.cross / self.square).clamp(0., 1.)
        } else {
            0.
        }
    }
    fn gain(&self) -> Option<f64> {
        (self.square > 0.).then_some(2. * self.cross - self.square)
    }
}
#[derive(Debug, Clone, Default)]
struct Estimate {
    waits: [Wait; 2],
    last: Option<Attribution>,
    predicted_variance: f64,
    end: u64,
    mass: f64,
    mass2: f64,
    overlap: std::collections::VecDeque<(u64, f64)>,
    premium_fit: Calibration,
    variance_fit: Calibration,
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
    pub premium_gain_ticks2: Option<f64>,
    pub variance_gain_ticks4: Option<f64>,
    pub applied_premium_gain_ticks2: Option<f64>,
    pub applied_variance_gain_ticks4: Option<f64>,
    pub mean_adverse_ticks: Option<f64>,
    pub proposed_premium_ticks: f64,
    pub premium_weight: f64,
    pub variance_weight: f64,
    pub premium_ticks: f64,
}
impl Selection {
    fn excess(&self, base: f64) -> f64 {
        match self.variance_ratio {
            Some(k) if self.effective_windows > 1. => {
                base * (k - 1.).max(0.) * self.variance_information / self.effective_windows
            }
            _ => 0.,
        }
    }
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
            self.pending = Default::default();
            self.renewals = Default::default();
            self.races = [None, None];
            return;
        };
        for (s, slot) in self.races.iter_mut().enumerate() {
            let Some(mut r) = slot.take() else { continue };
            if r.until <= now.min(r.end) {
                continue;
            }
            if live[s] == Some(r.key) {
                r.last_live = Some(now.min(r.end));
            }
            if now < r.end {
                r.until = until;
                *slot = Some(r);
                continue;
            }
            // Censor a disappearing generation. No hypothetical replacement fills.
            if r.hit.is_none() && r.last_live.is_none() {
                continue;
            }
            let horizon = r.end - r.start;
            let wait = &mut Arc::make_mut(&mut self.samples)
                .entry((r.regime, horizon))
                .or_default()[s]
                .waits[r.replace];
            let decay = (-r.discount * r.end.saturating_sub(wait.end) as f64 * 1e-9).exp();
            wait.predicted = wait.predicted * decay + r.predicted.min(horizon as f64 * 1e-9);
            wait.lower =
                wait.lower * decay + (r.hit.or(r.last_live).unwrap() - r.start) as f64 * 1e-9;
            wait.actual = wait.actual * decay + (r.hit.unwrap_or(r.end) - r.start) as f64 * 1e-9;
            wait.end = r.end;
            wait.count = wait.count.saturating_add(1);
        }
        for (batch, samples) in [
            (&mut self.pending, &mut self.samples),
            (&mut self.renewals, &mut self.renewal_samples),
        ] {
            for (s, windows) in batch.iter_mut().enumerate() {
                windows.retain(|_, o| o.until > now.min(o.end));
                let mut mature = Vec::new();
                for o in windows.values_mut() {
                    if now <= o.end {
                        o.last = mid;
                        o.until = until;
                    }
                    if now >= o.end {
                        mature.push((o.end, o.key));
                    }
                }
                mature.sort_unstable();
                for (_, key) in mature {
                    let Some(o) = windows.remove(&key) else {
                        continue;
                    };
                    let Some(b) = o.hit else { continue };
                    let quantity_atoms = b.qty;
                    let price_ticks = b.price;
                    let loss = [1., -1.][s] * (o.expected - o.last);
                    let v = &mut Arc::make_mut(samples)
                        .entry((o.regime, o.horizon))
                        .or_default()[s];
                    let decay = (-o.discount * o.end.saturating_sub(v.end) as f64 * 1e-9).exp();
                    let old = v.mass * decay;
                    let weight = quantity_atoms as f64;
                    v.mass = old + weight;
                    let share = weight / v.mass;
                    // Exact overlap fraction of equal-horizon intervals within
                    // the same regime, under a common continuous innovation.
                    while v.overlap.front().is_some_and(|(end, _)| *end <= o.start) {
                        v.overlap.pop_front();
                    }
                    let mut shared = 0.;
                    for (end, w) in &mut v.overlap {
                        *w *= decay;
                        shared += *w * end.saturating_sub(o.start) as f64 / o.horizon as f64;
                    }
                    v.mass2 = v.mass2 * decay * decay + weight * (weight + 2. * shared);
                    v.overlap.push_back((o.end, weight));
                    v.premium_fit
                        .update(o.proposed_premium, o.applied_premium, loss, share);
                    let squared = (loss - o.applied_premium).powi(2);
                    v.variance_fit.update(
                        o.proposed_excess,
                        o.applied_excess,
                        squared - o.predicted_variance,
                        share,
                    );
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
        if t.external_bounds.is_some() {
            return;
        }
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
                && self.races[s].is_none()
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
                    last_live: retained.then_some(now),
                    replace: usize::from(!retained),
                    discount,
                    hit: None,
                    until,
                    after_ms,
                });
            }
            // A replacement must freeze its own fair and exposure clock.
            let bias = f.risk.validation_bias;
            let frozen = Pending {
                key,
                start: d.now_ns,
                bias,
                sequence,
                hit: None,
                retained,
                proposed_premium: t.risk[s].selection.proposed_premium_ticks,
                applied_premium: t.risk[s].selection.premium_ticks,
                applied_excess: t.risk[s].calibrated_variance - t.risk[s].forecast_variance,
                proposed_excess: t.risk[s].selection.excess(t.risk[s].forecast_variance),
                predicted_variance: t.risk[s].forecast_variance,
                end,
                regime: f.excitation_dominant,
                horizon: f.horizon_ns,
                expected: f.price + bias,
                discount,
                last: f.mid,
                until,
            };
            // Latest retention has its own estimator. Never pool a fill twice.
            if retained && self.renewals[s].get(&key).is_none_or(|o| o.hit.is_none()) {
                self.renewals[s].insert(key, frozen.clone());
            }
            if !retained {
                self.pending[s].entry(key).or_insert(frozen);
            }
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
        let record = |o: &mut Pending| {
            // The execution precedes receipt. A late receipt can still
            // identify an in-window execution while the origin is open.
            let (earliest, latest) = execution_bounds?;
            let start = o.start;
            if qty <= 0 || !price.is_finite() || earliest <= start
                || earliest > receipt || latest.min(receipt) > o.end {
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
        };
        let renewal = self.renewals[s].get_mut(&key).and_then(record);
        self.pending[s].get_mut(&key).and_then(record).or(renewal)
    }
    pub(crate) fn wait_ratios(&self, s: usize, f: &Fair) -> Option<[f64; 2]> {
        let waits = &self.samples.get(&(f.excitation_dominant, f.horizon_ns))?[s].waits;
        if waits
            .iter()
            .any(|v| v.count == 0 || v.predicted <= 0. || v.actual <= 0.)
        {
            return None;
        }
        Some([
            waits[0].actual / waits[0].predicted,
            waits[1].lower / waits[1].predicted,
        ])
    }
    fn at(&self, s: usize, now: u64, f: &Fair, entering: bool) -> Selection {
        let samples = if entering {
            &self.samples
        } else {
            &self.renewal_samples
        };
        let Some(rows) = samples.get(&(f.excitation_dominant, f.horizon_ns)) else {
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
            premium_gain_ticks2: v.premium_fit.gain(),
            variance_gain_ticks4: v.variance_fit.gain(),
            applied_premium_gain_ticks2: Some(v.premium_fit.deployed_gain),
            applied_variance_gain_ticks4: Some(v.variance_fit.deployed_gain),
            mean_adverse_ticks: Some(v.mean),
            proposed_premium_ticks: premium,
            premium_weight: v.premium_fit.coefficient(),
            variance_weight: v.variance_fit.coefficient(),
            premium_ticks: premium * v.premium_fit.coefficient(),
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
    rate: f64,
    ahead: f64,
    available: f64,
    distance: usize,
}
fn exit(f: &Fair, s: usize, d: usize, order: Option<&OrderBelief>, planned: bool) -> Option<Exit> {
    let row = f.ladder.get(d)?;
    let ahead = match order {
        Some(o) => o.queue_ahead_lots.as_ref()?.upper,
        None if planned => row.projected_depth[s]?,
        None => row.public_depth[s]?,
    };
    let entering = planned && order.is_none();
    let (flow, ns) = if entering {
        (row.service[s]?, f.entry_ns[s])
    } else {
        (row.public_service[s]?, f.service_ns)
    };
    let rate = flow * 1e9 / ns as f64;
    (rate.is_finite() && rate > 0. && ahead.is_finite() && ahead >= 0.).then_some(Exit {
        rate,
        ahead,
        available: row.exit_volume(s, entering)?,
        distance: d,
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
    s: usize,
    held: i64,
    exit: Option<Exit>,
) -> i64 {
    let [low, high] = i.reachable_inventory_lots;
    let other = if s == 0 { high } else { low.saturating_neg() }.saturating_sub(held);
    let budget = exit.map_or(0, |e| {
        let clear = (e.available - e.ahead).max(0.);
        let room = if other > 0 {
            (clear - other as f64).max(0.)
        } else {
            clear
        };
        room.floor() as i64
    });
    // Trial rule approved by the maintainer on 2026-12-18. The exit budget
    // above subtracts the whole external touch depth from the reverse
    // service of the release window and was zero on every SOLUSDC cut
    // observed (338 of 338 decisions on Tokyo), so nothing was ever
    // quoted and no private fill could be measured. While this side has
    // no other reachable exposure, one minimum legal order at the touch
    // is admitted. A position in this direction admits nothing more.
    let trial = if other <= 0 {
        [i.touch.bid_ticks, i.touch.ask_ticks][s]
            .checked_mul(i.tick_atoms)
            .and_then(|price| i.contract.minimum_post_lots(price).ok())
            .unwrap_or(0)
    } else {
        0
    };
    budget.saturating_add(other.saturating_neg().max(0)).max(trial)
}

// A canceled generation contributes no rank. Charge service consumed
// during the outstanding command, cancellation and subsequent Post.
fn rejoin(
    i: &ControlInputs<'_>, f: &Fair, clock: &super::fair::ServiceClock<'_>, r: usize,
) -> Option<Exit> {
    if !i.entry[r] || !i.cancel_allowed { return None; }
    let release = f.ladder.first()?.release[r].as_ref()?;
    let delay = clock.restart_ns[r]?;
    if delay >= release.through_ns { return None; }
    let mut e = exit(f, r, 0, None, false)?;
    e.ahead = e.ahead.max(i.touch.depth_lots[r] as f64)
        + clock.count(release.channel, delay)? * release.lots_per_mark;
    Some(e)
}

pub(crate) fn withdrawal_limit(
    i: &ControlInputs<'_>, f: &Fair, clock: &super::fair::ServiceClock<'_>,
    s: usize, held: i64, priced_seconds: Option<f64>,
) -> i64 {
    let r = 1 - s;
    let replacement = priced_seconds.and_then(|seconds| {
        let mut e = rejoin(i, f, clock, r)?;
        // A slower release would invalidate the inventory premium already
        // quoted. Only credit volume reachable within that priced time.
        let release = f.ladder.first()?.release[r].as_ref()?;
        let end = ((seconds * 1e9).floor() as u64).min(release.through_ns);
        if end <= clock.restart_ns[r]? { return None; }
        e.available = e.available.min(clock.count(release.channel, end)? * release.lots_per_mark);
        Some(e)
    });
    capacity(i, s, held, replacement)
}

pub(crate) fn planned_limit(
    i: &ControlInputs<'_>,
    f: &Fair,
    s: usize,
    held: i64,
    opposite_price: i64,
    old: Option<&OrderBelief>,
) -> i64 {
    let reverse = 1 - s;
    if !f.entry_clock_supported[reverse] || i.locked[reverse]
        || old.is_some_and(|o| !o.resting || o.command_pending || o.awaiting_rank())
    {
        return capacity(i, s, held, None);
    }
    let service =
        distance(i, reverse, opposite_price).and_then(|d| exit(f, reverse, d, None, true));
    capacity(i, s, held, service)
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
    let cancel_risk_ns=match cancel.source {
        super::model::CommandLawSource::PlanningEnvelope{..} => cancel.last_ns,
        _ => cancel.mean_ns,
    };
    let cancel_var =
        (cancel.expected_qv + cancel.shift_variance).max(rate * cancel_risk_ns as f64 * 1e-9);
    let mut timing_risk = [0.; 2];
    for s in 0..2 {
        if !entering || !f.entry_clock_supported[s] {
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
        let selection = feedback.at(s, now, f, entering);
        let tail_rate = f.downside_mse[s] * 2. / horizon;
        let variance = rate.max(tail_rate);
        let directional = (2. * f.side_lag_qv[s])
            .max(variance * f.side_lag_ns[s] as f64 * 1e-9)
            .sqrt();
        // Both bounds cover impact. Never subtract a marginal deviation
        // from a joint deviation to invent an independent residual.
        let uncertainty = f.uncertainty_ticks.max(
            2. * f.weight.abs() * f.side_impact_se_ticks[s],
        );
        let entry_var = if entering {
            directional.powi(2).max(timing_risk[s])
        } else {
            0.
        };
        let latency_ticks = entry_var.max(cancel_var).sqrt();
        let market_width = 0.5_f64
            .max(uncertainty)
            .max(latency_ticks)
            .max((2. * f.downside_mse[s]).sqrt());
        // Overlapping forecasts describe one price path. Combine the
        // conditional and public variance estimates by earned information.
        // Keep the timing and parameter envelopes even if fills look benign.
        let reference = spread.max(0.5);
        let forecast_variance = (f.horizon_qv * relative_loss).max(2. * f.downside_mse[s]);
        let calibrated_variance =
            forecast_variance + selection.variance_weight * selection.excess(forecast_variance);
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
) -> Result<[(f64, f64, Selection, f64); 2]> {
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
            m[s].selection,
            m[s].calibrated_variance,
        )
    }))
}

pub(crate) fn assess(
    clock: &super::fair::ServiceClock<'_>,
    i: &ControlInputs<'_>,
    f: &Fair,
    old: [Option<&OrderBelief>; 2],
    limits: [i64; 2],
    cash: f64,
    wealth: f64,
) -> Result<(f64, [SideRisk; 2])> {
    let q = i.inventory_lots;
    let [low, high] = i.reachable_inventory_lots;
    if low > q || high < q || !cash.is_finite() {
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
        let restarting = i.locked[r] || old[r].is_some_and(|o| o.command_pending
            || !o.resting || o.awaiting_rank() || super::select::missing_queue(o));
        let reverse = match old[r] {
            _ if restarting => rejoin(i, f, clock, r),
            Some(o) if !i.locked[r] && o.resting && !o.command_pending && !o.awaiting_rank() => {
                distance(i, r, o.price_ticks).and_then(|d| exit(f, r, d, Some(o), false))
            }
            None if !i.locked[r] && i.entry[r] && f.entry_clock_supported[r] => exit(f, r, 0, None, true),
            _ => None,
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
        // Inverse remaining wealth fraction. Margin and reachable position
        // describe overlapping obligations, charge the tighter one only.
        let remaining = (1. - utilization.max(margin_pressure)).max(1. / bound);
        let curvature = cash / (wealth * remaining);
        let reducing = if s == 0 { q < 0 } else { q > 0 };
        let queue_time =
            reverse.and_then(|e| f.ladder[e.distance].passage(clock, r, !restarting && old[r].is_none(), e.ahead));
        let release = reverse.and_then(|e| {
            let time = f.ladder[e.distance].passage(
                clock,
                r,
                !restarting && old[r].is_none(),
                e.ahead + exposed.max(1.),
            )?;
            Some(i.holding_by_side[s].map_or(time, |observed| time.max(observed)))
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
            queue_seconds: queue_time,
            queue_ahead: reverse.map(|e| e.ahead),
            release_seconds: release,
            exit_limit_lots: capacity(i, s, held, reverse.filter(|_| release.is_some())),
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
            entry_supported: f.entry_clock_supported[s],
            size_factor,
        }
    });
    // With an unidentified exit no new exposure can be justified.
    // Keep only the portion that reduces every reachable inventory.
    let mut sides = sides;
    if q != 0 && sides[usize::from(q < 0)].release_seconds.is_none() {
        for s in 0..2 {
            let held = old[s].map_or(0, |o| o.remaining_lots);
            sides[s].exit_limit_lots = capacity(i, s, held, None);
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
