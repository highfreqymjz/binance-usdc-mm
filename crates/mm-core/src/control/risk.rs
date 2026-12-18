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
    bias: Option<f64>,
    origin_mid: f64,
    exposed: bool,
    settled: bool,
    coverage: Vec<(u64, u64)>,
    unresolved: Vec<u64>,
    ambiguous: bool,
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
    exposure_mass: f64,
    exposure_bias: f64,
    mid_mse: f64,
    fair_mse: f64,
    exposure_end: u64,
    waits: [Wait; 2],
    last: Option<Attribution>,
    predicted_variance: f64,
    applied_mse: f64,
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
    pub exposure_fair_skill: Option<f64>,
    pub exposure_bias_ticks: Option<f64>,
    pub exposure_mass: f64,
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
    pub(crate) fn retain_horizons(&mut self, active: &[u64]) {
        let supported = |h: u64| active.binary_search(&h).is_ok();
        for pool in [&mut self.samples, &mut self.renewal_samples] {
            if pool.keys().any(|&(_, h)| !supported(h)) {
                Arc::make_mut(pool).retain(|&(_, h), _| supported(h));
            }
        }
        for pool in self.pending.iter_mut().chain(self.renewals.iter_mut()) {
            pool.retain(|_, o| supported(o.horizon));
        }
        for race in &mut self.races {
            if race.as_ref().is_some_and(|r| !supported(r.end - r.start)) { *race = None; }
        }
    }

    pub(crate) fn for_basis(&self, basis: &str) -> Self {
        if self.basis == basis {
            // Pricing only reads completed statistics.
            Self {
                basis: self.basis.clone(),
                samples: Arc::clone(&self.samples),
                renewal_samples: Arc::clone(&self.renewal_samples),
                ..Self::default()
            }
        } else {
            Self::default()
        }
    }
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
                if a >= b || b <= o.start || a > o.end { continue; }
                o.coverage.retain(|&(left, right)| {
                    if right < a || left > b { return true; }
                    a = a.min(left);
                    b = b.max(right);
                    false
                });
                o.settled = a <= o.start && o.end < b;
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
                if receipt <= o.start || t.maker == Some(false) || t.forced_close_reason.is_some()
                    || t.managed_order_generation.is_some_and(|g| g != o.key.generation)
                    || bounds.is_some_and(|(a,b)| a > o.end || b <= o.start)
                { continue; }
                if t.maker.is_none() || t.execution_ms.is_none() || t.managed_order_generation.is_none() {
                    o.unresolved.push(t.id);
                }
            }
        }
    }

    pub(crate) fn acknowledge(&mut self, live: [Option<OrderKey>; 2], now: u64) {
        for (s, key) in live.into_iter().enumerate() {
            let Some(key) = key else { continue };
            for pool in [&mut self.pending[s], &mut self.renewals[s]] {
                if let Some(o) = pool.get_mut(&key) && o.start <= now && now < o.end {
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
        for (s, slot) in self.races.iter_mut().enumerate() {
            let Some(mut r) = slot.take() else { continue };
            let Some((_, until)) = cut else { continue };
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
                let mut mature = Vec::new();
                windows.retain(|_, o| {
                    if o.until <= now.min(o.end) { return false; }
                    if now <= o.end {
                        let Some((mid, until)) = cut else { return false };
                        o.last = mid;
                        o.until = until;
                    }
                    if now >= o.end && o.settled && o.unresolved.is_empty() {
                        mature.push((o.end, o.key));
                    }
                    true
                });
                if mature.is_empty() { continue; }
                mature.sort_unstable();
                let mut starts = BTreeMap::new();
                for o in windows.values() {
                    starts.entry((o.regime, o.horizon)).or_insert_with(Vec::new).push(o.start);
                }
                for times in starts.values_mut() { times.sort_unstable(); }
                for (_, key) in mature {
                    let Some(o) = windows.remove(&key) else {
                        continue;
                    };
                    if o.ambiguous || !(o.exposed || o.hit.is_some()) { continue; }
                    let v = &mut Arc::make_mut(samples)
                        .entry((o.regime, o.horizon))
                        .or_default()[s];
                    // Same sampling unit on both populations: one exposed
                    // generation-window, regardless of partial-fill count.
                    let stamp = v.exposure_end.max(o.end);
                    let decay = |dt: u64| (-o.discount * dt as f64 * 1e-9).exp();
                    let w = decay(stamp - o.end);
                    if w == 0. { continue; }
                    v.exposure_mass = v.exposure_mass * decay(stamp - v.exposure_end) + w;
                    let fraction = w / v.exposure_mass;
                    let residual = o.last - o.expected;
                    v.exposure_bias += (residual - v.exposure_bias) * fraction;
                    v.mid_mse += ((o.last - o.origin_mid).powi(2) - v.mid_mse) * fraction;
                    v.fair_mse += (residual.powi(2) - v.fair_mse) * fraction;
                    v.exposure_end = stamp;
                    let (Some(b), Some(bias)) = (o.hit, o.bias) else { continue };
                    let quantity_atoms = b.qty;
                    let price_ticks = b.price;
                    let loss = [1., -1.][s] * (o.expected + bias - o.last);
                    let stamp = v.end.max(o.end);
                    let weight = decay(stamp - o.end);
                    let decay = decay(stamp - v.end);
                    let old = v.mass * decay;
                    v.mass = old + weight;
                    let share = weight / v.mass;
                    // Exact overlap fraction of equal-horizon intervals within
                    // the same regime, under a common continuous innovation.
                    // Settlement may be out of order. Keep any endpoint
                    // still overlapping an unresolved window in this cohort.
                    let times = &starts[&(o.regime, o.horizon)];
                    v.overlap.retain(|(end, _)| {
                        let n = times.partition_point(|t| t < end);
                        n > 0 && *end - times[n - 1] < o.horizon.saturating_mul(2)
                    });
                    let mut shared = 0.;
                    for (end, w) in &mut v.overlap {
                        *w *= decay;
                        shared += *w * o.horizon.saturating_sub(end.abs_diff(o.end)) as f64 / o.horizon as f64;
                    }
                    v.mass2 = v.mass2 * decay * decay + weight * (weight + 2. * shared);
                    v.overlap.push_back((o.end, weight));
                    v.premium_fit
                        .update(o.proposed_premium, o.applied_premium, loss, share);
                    let squared = (loss - o.applied_premium).powi(2);
                    v.applied_mse += (squared - v.applied_mse) * share;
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
                        fair_ticks: o.expected,
                        bias_ticks: bias,
                        terminal_ticks: o.last,
                        pre_report_mid_ticks: b.mid,
                        edge_at_origin_ticks: [1., -1.][s] * (o.expected - price_ticks),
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
                    v.end = stamp;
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
        budget: usize,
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
            // Use disjoint (start,end] intervals for each actual generation.
            // Private settlement may trail the public endpoint.
            if self.pending[s].get(&key).is_some_and(|o| o.end > d.now_ns)
                || self.renewals[s].get(&key).is_some_and(|o| o.end > d.now_ns)
            { continue; }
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
            let bias = t.risk[s].selection.exposure_bias_ticks;
            let frozen = Pending {
                key,
                start: d.now_ns,
                bias,
                origin_mid: f.mid,
                exposed: retained,
                settled: false,
                coverage: Vec::new(),
                unresolved: Vec::new(),
                ambiguous: false,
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
                expected: f.price,
                discount,
                last: f.mid,
                until,
            };
            // Keep zero-fill controls until the same settlement boundary
            // as fills. Repeated reviews cannot continually move their end.
            let pool = if retained { &mut self.renewals } else { &mut self.pending };
            if pool[s].contains_key(&key) { continue; }
            // Censor the oldest unresolved observation under index pressure.
            // Never turn a missing private proof into a zero-fill sample.
            let cap = budget / (4 * std::mem::size_of::<Pending>());
            if cap == 0 { continue; }
            if pool[s].len() >= cap
                && let Some(old) = pool[s].values().min_by_key(|o| o.start).map(|o| o.key)
            {
                pool[s].remove(&old);
            }
            pool[s].insert(key, frozen);
        }
    }
    pub(crate) fn fill(
        &mut self,
        s: usize,
        key: OrderKey,
        receipt: u64,
        ms: u64,
        execution_bounds: Option<(u64, u64)>,
        realtime: bool,
        price: f64,
        qty: i64,
        mid: Option<f64>,
        before: i64,
        after: i64,
    ) -> Option<(f64, Option<u64>)> {
        if realtime && let Some(r) = self.races[s].as_mut()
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
            let start = o.start;
            if receipt <= start { return None; }
            let Some((earliest, latest)) = execution_bounds else {
                o.ambiguous = true;
                return None;
            };
            if latest <= start || earliest > o.end { return None; }
            if qty <= 0 || !price.is_finite() || earliest <= start
                || earliest > receipt || latest.min(receipt) > o.end {
                o.ambiguous = true;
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
            Some((o.expected, first))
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
        let exposure_fair_skill = (v.mid_mse > 0.).then(|| 1. - v.fair_mse / v.mid_mse)
            .filter(|value| value.is_finite());
        let exposure_bias_ticks = (v.exposure_mass > 0.).then_some(v.exposure_bias);
        if v.mass2 <= 0. {
            return Selection { exposure_fair_skill, exposure_bias_ticks, exposure_mass: v.exposure_mass, ..Default::default() };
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
        let premium_weight = v.premium_fit.coefficient();
        Selection {
            exposure_fair_skill,
            exposure_bias_ticks,
            exposure_mass: v.exposure_mass,
            last: v.last,
            variance_information: information,
            variance_ratio: if n > 1. && v.predicted_variance > 0. {
                let ratio = v.applied_mse / v.predicted_variance;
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
            premium_weight,
            variance_weight: v.variance_fit.coefficient(),
            premium_ticks: premium * premium_weight,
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
    budget.saturating_add(other.saturating_neg().max(0))
}

// A canceled generation contributes no rank. Charge service consumed
// during the outstanding command, cancellation and subsequent Post.
fn rejoin(
    i: &ControlInputs<'_>, f: &Fair, clock: &super::fair::ServiceClock<'_>, r: usize,
) -> Option<Exit> {
    if !i.exit_supported[r] || !i.cancel_allowed { return None; }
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
    let timing_variance = |t: &super::fair::Timing| {
        (t.expected_qv + t.shift_variance).max(rate * t.mean_ns as f64 * 1e-9)
    };
    let cancel_var = timing_variance(cancel);
    let mut timing_risk = [0.; 2];
    for s in 0..2 {
        if !f.entry_clock_supported[s] {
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
        timing_risk[s] = timing_variance(clock);
    }
    let horizon = f.horizon_ns as f64 * 1e-9;

    Ok([0usize, 1].map(|s| {
        let selection = feedback.at(s, now, f, true);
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
        let entry_var = directional.powi(2).max(timing_risk[s]);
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

/// Renewal only changes timing and the decision-conditioned feedback.
pub(crate) fn keep_risk(
    i: &ControlInputs<'_>, f: &Fair, risk: &[SideRisk; 2],
) -> [SideRisk; 2] {
    let reference = ((i.touch.ask_ticks - i.touch.bid_ticks) as f64 * 0.5).max(0.5);
    [0, 1].map(|s| {
        let base = risk[s];
        let selection = i.feedback.at(s, i.now_ns, f, false);
        let calibrated_variance = base.forecast_variance
            + selection.variance_weight * selection.excess(base.forecast_variance);
        let latency_ticks = base.cancel_ticks;
        let market_width = 0.5_f64.max(base.uncertainty_ticks)
            .max(latency_ticks).max((2. * f.downside_mse[s]).sqrt());
        let size_risk_ticks = (reference.powi(2) + base.uncertainty_ticks.powi(2)
            + calibrated_variance.max(latency_ticks.powi(2))).sqrt();
        SideRisk {
            selection, market_width, latency_ticks, calibrated_variance, size_risk_ticks,
            half_width: market_width + base.inventory_width + selection.premium_ticks,
            size_factor: reference / size_risk_ticks,
            ..base
        }
    })
}

/// Invert R(x+n) - R(x) <= n*b for the largest whole remaining order.
/// R(x) = (k_s x_+² + k_peer x_-²)/2. x excludes the order replaced.
/// Convexity preserves the bound under partial fills and later downsizing.
pub(crate) fn priced_lots(
    risk: &[SideRisk; 2], s: usize, x: i64, price: i64, fair: &Fair,
) -> i64 {
    let b = [1., -1.][s] * (fair.price - price as f64)
        - risk[s].market_width - risk[s].selection.premium_ticks;
    let cost = |j: usize| {
        let row = risk[j];
        let rate = (fair.horizon_qv * 1e9 / fair.horizon_ns as f64)
            .max(fair.error_rate).max(row.downside_rate);
        row.release_seconds.map(|time| row.curvature * rate * time)
    };
    let k = cost(s);
    let max = risk[s].exit_limit_lots;
    let x = x as f64;
    if x >= 0. {
        return match k {
            Some(v) if v > 0. => max.min(((2. * (b / v - x)).floor() as i64).max(0)),
            Some(_) if b >= 0. => max,
            _ => 0,
        };
    }
    let a = -x;
    // Without a measured release, no liquidation credit or crossing.
    let Some(peer) = cost(1 - s) else {
        return if b >= 0. { max.min(a as i64) } else { 0 };
    };
    let credit = b + peer * a * 0.5;
    if credit < 0. {
        return if peer > 0. {
            max.min(((2. * (a + b / peer)).floor() as i64).max(0))
        } else { 0 };
    }
    let Some(v) = k else { return max.min(a as i64) };
    // Remaining opening quantity y = n - a satisfies v*y²/2 <= b*y + a*credit.
    let root = (b*b + 2.*v*a*credit).sqrt();
    let y = if b < 0. {
        2.*a*credit / (root - b)
    } else if v > 0. {
        (root + b) / v
    } else {
        return max;
    };
    max.min((a + y).floor() as i64)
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
    let market = market_risk(f, spread, &i.feedback, i.now_ns)?;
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
            None if !i.locked[r] && i.exit_supported[r] && f.entry_clock_supported[r] => exit(f, r, 0, None, true),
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
            // The working generation is replaced, not added to the new order.
            // It still consumes funded capacity until confirmed.
            let unbooked = (exposed - held as f64 - q.unsigned_abs() as f64).max(0.);
            curvature * variance * time * (0.5 + unbooked)
        } else {
            0.
        };
        let half_width = market_width + inventory_width + selection.premium_ticks;
        let size_risk_ticks = scale;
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
