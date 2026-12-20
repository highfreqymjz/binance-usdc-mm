//! Side order is passive bid, ask. All prices and residuals are in ticks.
use super::{
    execution::OrderBelief, fair::Fair, select::ControlInputs,
};
use crate::{Result, joint::control::OrderKey};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Clone, Default)]
pub(crate) struct Feedback {
    pub(crate) residence: Residence,
    cohort_capacity: usize,
    basis: String,
    samples: Arc<BTreeMap<u64, [Estimate; 2]>>,
    pending: [BTreeMap<(OrderKey, u64), Pending>; 2],
    renewals: [BTreeMap<(OrderKey, u64), Pending>; 2],
    renewal_samples: Arc<BTreeMap<u64, [Estimate; 2]>>,
    races: [Option<Race>; 2],
}
// Session-local inventory time, independent of the fitted Hawkes basis.
// Integrate at ledger transitions only. Do not infer a start for recovered
// positions, sign crossings or a cycle that is still open.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Residence {
    active: Option<(u64, f64, f64)>,
    closed: [(f64, f64); 2],
}

impl Residence {
    pub(crate) fn transition(&mut self, now: u64, before: i64, after: i64) {
        if before == after { return; }
        if before == 0 {
            self.active = Some((now, 0., after.unsigned_abs() as f64));
            return;
        }
        let Some((last, area, opened)) = self.active.take() else { return };
        let Some(dt) = now.checked_sub(last) else { return };
        let quantity = before.unsigned_abs();
        let area = area + quantity as f64 * dt as f64 * 1e-9;
        if after == 0 {
            let pair = &mut self.closed[usize::from(before < 0)];
            pair.0 += area;
            pair.1 += opened;
        } else if before.signum() == after.signum() {
            let added = after.unsigned_abs().saturating_sub(quantity);
            self.active = Some((now, area, opened + added as f64));
        }
    }

    fn seconds(self, side: usize) -> Option<f64> {
        let (area, opened) = self.closed[side];
        (opened > 0.).then(|| area / opened)
    }
}

#[test]
fn residence_uses_atom_seconds_and_only_closed_cycles() {
    let mut r = Residence::default();
    r.transition(1, 8, 0);
    r.transition(2, 0, 4);
    r.transition(1_000_000_002, 4, 2);
    r.transition(2_000_000_002, 2, 4);
    assert_eq!(r.seconds(0), None);
    r.transition(4_000_000_002, 4, 0);
    assert_eq!(r.seconds(0), Some(14. / 6.));
    r.transition(5_000_000_002, 0, -3);
    r.transition(6_000_000_002, -3, 1);
    r.transition(7_000_000_002, 1, 0);
    assert_eq!(r.seconds(1), None);
    assert_eq!(r.seconds(0), Some(14. / 6.));
}

#[derive(Debug, Clone)]
struct Race {
    sequence: u64,
    key: OrderKey,
    start: u64,
    end: u64,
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
    origin_mid: f64,
    exposed: bool,
    settled: bool,
    coverage: Vec<(u64, u64)>,
    unresolved: Vec<u64>,
    ambiguous: bool,
    sequence: u64,
    hit: Option<FillBatch>,
    proposed_excess: f64,
    applied_premium: f64,
    applied_excess: f64,
    retained: bool,
    predicted_variance: f64,
    end: u64,
    horizon: u64,
    expected: f64,
    discount: f64,
    last: f64,
    until: u64,
}
// Weighted least squares of realized incremental loss on the proposal
// frozen before the fill. Score the proposal even when its deployed weight
// is zero. The public variance is the regression baseline.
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
    applied_premium_gain: f64,
    variance_fit: Calibration,
    mean: f64,
    variance: f64,
}
impl Estimate {
    // Each window contributes one price observation, weighted by executed
    // atoms. The squared mass uses exactly the same units and overlap.
    fn fill_share(&mut self, atoms: i128, end: u64,
        horizon: u64, starts: &[u64]) -> f64 {
        let weight = atoms as f64;
        self.mass += weight;
        // Out-of-order settlement can still overlap older windows.
        self.overlap.retain(|(prior, _)| {
            let n = starts.partition_point(|t| t < prior);
            n > 0 && *prior - starts[n - 1] < horizon.saturating_mul(2)
        });
        let mut shared = 0.;
        for (prior, w) in &self.overlap {
            shared += *w * (horizon.saturating_sub(prior.abs_diff(end)) as f64 / horizon as f64);
        }
        self.mass2 += weight * (weight + 2. * shared);
        self.overlap.push_back((end, weight));
        weight / self.mass
    }
}

#[test]
fn filled_atoms_weight_loss_without_counting_lots_as_independent_windows() {
    for unit in [1, 1000] {
        for (end, expected) in [(20, 1.6), (15, 16. / 13.), (10, 1.), (90_000_000_000, 1.6)] {
            let mut v = Estimate::default();
            assert_eq!(v.fill_share(unit, 10, 10, &[0]), 1.);
            let share = v.fill_share(3 * unit, end, 10, &[0, end - 10]);
            assert_eq!(share, 0.75);
            assert_eq!(v.mass * v.mass / v.mass2, expected);
        }
    }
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
    pub variance_gain_ticks4: Option<f64>,
    pub applied_premium_gain_ticks2: Option<f64>,
    pub applied_variance_gain_ticks4: Option<f64>,
    pub premium_information: f64,
    pub mean_adverse_ticks: Option<f64>,
    pub variance_weight: f64,
    pub premium_ticks: f64,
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
    assert!(adverse_premium(loss, 0., 1., 1.) > 0.);
}

// A frozen fair makes one settled loss informative about the mean.
// Use the raw second moment so a singleton never gets unit weight.
fn adverse_premium(mean: f64, variance: f64, public_mse: f64, information: f64) -> f64 {
    let square = mean.max(0.).powi(2);
    let signal = square * information;
    let noise = (variance + square).max(public_mse);
    if signal > 0. { mean / (1. + noise / signal) } else { 0. }
}

#[test]
fn single_frozen_loss_informs_mean_without_claiming_zero_noise() {
    assert_eq!(adverse_premium(1., 0., 0., 0.), 0.);
    assert_eq!(adverse_premium(-1., 0., 1., 2.), 0.);
    assert_eq!(adverse_premium(1., 0., 0., 1.), 0.5);
    assert_eq!(adverse_premium(1., 0., 1., 0.5), 1. / 3.);
    assert_eq!(adverse_premium(1., 2., 1., 1.), 0.25);
    assert_eq!(adverse_premium(1., 0., 3., 1.), 0.25);
    let loss = 1.116484006639439;
    assert_eq!(adverse_premium(loss, 0., 0.7307364466425014, 1.), loss / 2.);
    assert_eq!(adverse_premium(loss, 0., 0., 0.), 0.);
}

// Smooth only the conditional loss, never the frozen Fair label or
// variance calibration. The triangle inequality bounds the weight norm
// when overlap between different horizon cohorts is unobserved.
fn loss_selection(samples: &BTreeMap<u64, [Estimate; 2]>, side: usize,
    horizon: u64, mse: f64) -> Selection {
    let (mut total, mut mean, mut variance, mut norm) = (0., 0., 0., 0.);
    for (&h, pair) in samples {
        let v = &pair[side];
        if v.mass2 <= 0. { continue; }
        let relevance = h.min(horizon) as f64 / h.max(horizon) as f64;
        let weight = relevance * v.mass;
        if weight <= 0. { continue; }
        total += weight;
        let share = weight / total;
        let delta = v.mean - mean;
        variance = (1. - share) * (variance + share * delta * delta) + share * v.variance;
        mean += share * delta;
        norm += v.mass2.sqrt() * relevance.sqrt();
    }
    if norm == 0. { return Selection::default(); }
    let information = (total / norm).powi(2);
    Selection {
        premium_information: information,
        mean_adverse_ticks: Some(mean),
        premium_ticks: adverse_premium(mean, variance, mse, information),
        ..Selection::default()
    }
}

#[test]
fn premium_information_is_continuous_without_double_counting_neighbors() {
    let mut samples = BTreeMap::new();
    let row = || [Estimate { mass: 9., mass2: 81., mean: 1., end: 1,
        ..Default::default() }, Estimate::default()];
    samples.insert(100, row());
    assert_eq!(loss_selection(&samples, 1, 100, 0.).mean_adverse_ticks, None);
    assert_eq!(loss_selection(&samples, 0, 100, 0.).premium_ticks, 0.5);
    let nearby = loss_selection(&samples, 0, 101, 0.).premium_ticks;
    assert!(nearby < 0.5 && nearby > 0.49);
    assert!(loss_selection(&samples, 0, 200, 0.).premium_ticks < nearby);
    samples.insert(101, row());
    assert!(loss_selection(&samples, 0, 101, 0.).premium_information <= 1.);
    samples.get_mut(&101).unwrap()[0].mean = -1.;
    assert_eq!(loss_selection(&samples, 0, 101, 0.).premium_ticks, 0.);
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

impl Feedback {
    pub(crate) fn for_basis(&self, basis: &str) -> Self {
        if self.basis == basis {
            // Pricing only reads completed statistics.
            Self {
                residence: self.residence,
                basis: self.basis.clone(),
                samples: Arc::clone(&self.samples),
                renewal_samples: Arc::clone(&self.renewal_samples),
                ..Self::default()
            }
        } else {
            Self { residence: self.residence, ..Self::default() }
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
            if self.races[s].as_ref().is_some_and(|r|
                r.key == key && r.replace == 1 && r.sequence == sequence && r.hit.is_none())
            {
                self.races[s] = None;
            }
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
        live: [Option<OrderKey>; 2],
    ) {
        let Some(basis) = basis else {
            *self = Self { residence: self.residence, ..Self::default() };
            return;
        };
        if self.basis != basis {
            *self = Self {
                residence: self.residence,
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
                .entry(horizon)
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
                    if now >= o.end && o.settled && o.unresolved.is_empty() {
                        mature.push((o.end, (o.key, o.start)));
                    }
                    true
                });
                if mature.is_empty() { continue; }
                mature.sort_unstable();
                let mut starts = BTreeMap::new();
                for o in windows.values() {
                    starts.entry(o.horizon).or_insert_with(Vec::new).push(o.start);
                }
                for times in starts.values_mut() { times.sort_unstable(); }
                for (_, key) in mature {
                    let Some(o) = windows.remove(&key) else {
                        continue;
                    };
                    if o.ambiguous || !(o.exposed || o.hit.is_some()) { continue; }
                    let v = &mut Arc::make_mut(samples)
                        .entry(o.horizon)
                        .or_default()[s];
                    // Exposure bias includes zero-fill windows. Never use
                    // future executed size to select the baseline.
                    let stamp = v.exposure_end.max(o.end);
                    let decay = |dt: u64| (-o.discount * dt as f64 * 1e-9).exp();
                    let w = decay(stamp - o.end);
                    if w > 0. {
                        v.exposure_mass = v.exposure_mass * decay(stamp - v.exposure_end) + w;
                        let fraction = w / v.exposure_mass;
                        let residual = o.last - o.expected;
                        v.exposure_bias += (residual - v.exposure_bias) * fraction;
                        v.mid_mse += ((o.last - o.origin_mid).powi(2) - v.mid_mse) * fraction;
                        v.fair_mse += (residual.powi(2) - v.fair_mse) * fraction;
                        v.exposure_end = stamp;
                    }
                    // A missing trade is not an observation of zero loss.
                    // Public response decay only applies to the exposure diagnostic.
                    let Some(b) = o.hit else { continue };
                    let quantity_atoms = b.qty;
                    let price_ticks = b.price;
                    // Score the actual quoted fair. Exposure bias is diagnostic:
                    // adding it here would score a price never used to quote.
                    let loss = fill_loss(s, o.expected, o.last);
                    let stamp = v.end.max(o.end);
                    let share = v.fill_share(quantity_atoms, o.end, o.horizon, &starts[&o.horizon]);
                    let gain = o.applied_premium * (2. * loss - o.applied_premium);
                    v.applied_premium_gain += (gain - v.applied_premium_gain) * share;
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
                    v.variance = (1. - share) * (v.variance + diff * diff * share);
                    v.mean += diff * share;
                    v.end = stamp;
                }
            }
        }
        // Exact horizons can recur. Retire completed cohorts by evidence
        // time under the index budget, never by the next model's clock.
        for pool in [&mut self.samples, &mut self.renewal_samples] {
            while pool.len() > self.cohort_capacity {
                let Some((&key, _)) = pool.iter().min_by_key(|(_, pair)| {
                    pair.iter().map(|v| v.exposure_end.max(v.end)
                        .max(v.waits[0].end).max(v.waits[1].end)).max()
                }) else { break };
                Arc::make_mut(pool).remove(&key);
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
        live: [Option<OrderKey>; 2],
    ) {
        self.cohort_capacity = budget / (4 * std::mem::size_of::<[Estimate; 2]>());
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
            if t.deferred[s].is_some() || (retained && live[s] != Some(key))
                || !(retained || matches!(t.sides[s], super::quote::Side::Quote { .. }))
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
            if let Some(p) = t.priority[s]
                && self.races[s].is_none()
            {
                let predicted = if retained {
                    p.keep_seconds
                } else {
                    p.replace_seconds
                };
                self.races[s] = Some(Race {
                    sequence,
                    key,
                    start: d.now_ns,
                    end,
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
            let frozen = Pending {
                key,
                not_before_ns: None,
                after_ns,
                start: d.now_ns,
                origin_mid: f.mid,
                exposed: retained && now >= after_ns,
                settled: false,
                coverage: Vec::new(),
                unresolved: Vec::new(),
                ambiguous: false,
                sequence,
                hit: None,
                retained,
                applied_premium: t.risk[s].selection.premium_ticks,
                applied_excess: t.risk[s].calibrated_variance - t.risk[s].forecast_variance,
                proposed_excess: t.risk[s].selection.excess(t.risk[s].forecast_variance),
                predicted_variance: t.risk[s].forecast_variance,
                end,
                horizon: f.horizon_ns,
                expected: f.price,
                discount,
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
        realtime: bool,
        price: f64,
        qty: i64,
        mid: Option<f64>,
        before: i64,
        after: i64,
    ) -> std::result::Result<(f64, Option<u64>, u64), FillMiss> {
        if realtime && let Some(r) = self.races[s].as_mut()
            && r.key == key
            && ms > r.after_ms
            && execution_bounds.is_some_and(|(lo, hi)| lo > r.start && lo <= hi.min(receipt))
            && receipt > r.start
            && receipt <= r.end
            && r.hit.is_none()
        {
            r.hit = Some(receipt);
        }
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
    pub(crate) fn wait_ratios(&self, s: usize, f: &Fair) -> Option<[f64; 2]> {
        let waits = &self.samples.get(&f.horizon_ns)?[s].waits;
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
    fn at(&self, s: usize, f: &Fair, entering: bool) -> Selection {
        let samples = if entering {
            &self.samples
        } else {
            &self.renewal_samples
        };
        let loss = loss_selection(samples, s, f.horizon_ns, f.price_mse);
        let Some(rows) = samples.get(&f.horizon_ns) else {
            return loss;
        };
        let v = &rows[s];
        let exposure_fair_skill = (v.mid_mse > 0.).then(|| 1. - v.fair_mse / v.mid_mse)
            .filter(|value| value.is_finite());
        let exposure_bias_ticks = (v.exposure_mass > 0.).then_some(v.exposure_bias);
        if v.mass2 <= 0. {
            return Selection { exposure_fair_skill, exposure_bias_ticks, exposure_mass: v.exposure_mass, ..loss };
        }
        let n = v.mass * v.mass / v.mass2;
        let information = (n - 1.).max(0.);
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
            variance_gain_ticks4: v.variance_fit.gain(),
            applied_premium_gain_ticks2: Some(v.applied_premium_gain),
            applied_variance_gain_ticks4: Some(v.variance_fit.deployed_gain),
            variance_weight: v.variance_fit.coefficient(),
            ..loss
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct SideRisk {
    pub touch_ticks: i64,
    pub selection: Selection,
    pub curvature: f64,
    pub capital_lots: f64,
    pub opening_stress_ticks: f64,
    pub inventory_qv: f64,
    pub observed_hold_seconds: Option<f64>,
    release_curve: Option<Exit>,
    pub reverse_lots_per_second: Option<f64>,
    pub queue_seconds: Option<f64>,
    pub queue_ahead: Option<f64>,
    pub release_seconds: Option<f64>,
    pub risk_limit_lots: i64,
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
    pub cancel_ticks: f64,
    pub resting_uncertainty_ticks: f64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
struct Exit {
    ahead: f64,
    available: f64,
    delay_ns: u64,
    through_ns: u64,
}

impl Exit {
    // Restricted first passage of the linear interpolation of measured
    // cumulative volume. At support end we still carry all actual inventory.
    fn duration(self, lots: f64) -> f64 {
        if lots >= self.available {
            return self.through_ns as f64 * 1e-9;
        }
        (self.delay_ns as f64
            + (self.through_ns - self.delay_ns) as f64 * (lots / self.available)) * 1e-9
    }

    // Exact integral of z * duration(A+z) over [lo, hi]. The curve is
    // affine between the entry delay and the support endpoint.
    fn integral(self, lo: f64, hi: f64) -> f64 {
        let end = self.through_ns as f64 * 1e-9;
        let a = lo;
        let b = (self.available - self.ahead).clamp(lo, hi);
        let ta = self.duration(self.ahead + a);
        let tb = self.duration(self.ahead + b);
        (b-a) * ((2.*a+b)*ta + (a+2.*b)*tb) / 6.
            + end * (hi-b) * (hi+b) * 0.5
    }

    fn rate(self) -> f64 {
        self.available * 1e9 / (self.through_ns - self.delay_ns) as f64
    }
}
fn exit(f: &Fair, s: usize, d: usize, order: Option<&OrderBelief>, planned: bool) -> Option<Exit> {
    let row = f.ladder.get(d)?;
    let ahead = match order {
        Some(o) => o.queue_ahead_lots.as_ref()?.upper,
        None if planned => row.projected_depth[s]?,
        None => row.public_depth[s]?,
    };
    let entering = planned && order.is_none();
    let through_ns = row.release[s].as_ref()?.through_ns;
    let delay_ns = if entering { f.side_lag_ns[s] } else { 0 };
    let available = row.exit_volume(s, entering)?;
    (through_ns > delay_ns && available > 0. && ahead.is_finite() && ahead >= 0.)
        .then_some(Exit { ahead, available, delay_ns, through_ns })
}
pub(crate) fn distance(i: &ControlInputs<'_>, s: usize, price: i64) -> Option<usize> {
    let d = if s == 0 {
        i.touch.bid_ticks.checked_sub(price)?
    } else {
        price.checked_sub(i.touch.ask_ticks)?
    };
    usize::try_from(d).ok()
}

// Carry the entire lot through the supported risk horizon unless an
// observed exit curve shortens exposure. No implied fill or synthetic rate.
fn exposure_integral(curve: Option<Exit>, horizon: f64, lo: f64, hi: f64) -> f64 {
    match curve {
        Some(e) => e.integral(lo, hi),
        None => horizon * (hi-lo) * (hi+lo) * 0.5,
    }
}

// A canceled generation contributes no rank. Charge service consumed
// during the outstanding command, cancellation and subsequent Post.
fn rejoin(
    i: &ControlInputs<'_>, f: &Fair, clock: &super::fair::ServiceClock<'_>, r: usize,
) -> Option<Exit> {
    if !i.exit_supported[r] || !i.cancel_allowed || !i.depth.sweep_touch(r) { return None; }
    let release = f.ladder.first()?.release[r].as_ref()?;
    let delay = clock.restart_ns[r]?;
    if delay >= release.through_ns { return None; }
    let mut e = exit(f, r, 0, None, false)?;
    let consumed = clock.count(release.channel, delay)? * release.lots_per_mark;
    e.available = (e.available - consumed).max(0.);
    e.ahead = e.ahead.max(i.touch.depth_lots[r] as f64);
    e.delay_ns = delay;
    (e.available > 0.).then_some(e)
}

// Reprice only the affected inventory direction against an actual
// changed exit. The original cap still applies until the peer is confirmed.
pub(super) fn peer_limit(
    i: &ControlInputs<'_>, f: &Fair, clock: &super::fair::ServiceClock<'_>,
    risk: &[SideRisk; 2], s: usize, held: i64, price: i64, minimum: Option<i64>, peer: super::quote::Side,
) -> i64 {
    let r = 1 - s;
    let reverse = match peer {
        super::quote::Side::Withdraw => rejoin(i, f, clock, r),
        super::quote::Side::Quote { price, .. } if f.entry_clock_supported[r] && !i.locked[r] =>
            distance(i, r, price).and_then(|d| exit(f, r, d, None, true)),
        super::quote::Side::Hold => return risk[s].risk_limit_lots,
        _ => None,
    };
    if reverse == risk[s].release_curve { return risk[s].risk_limit_lots; }
    let mut projected = *risk;
    projected[s].release_curve = reverse;
    let [low, high] = i.reachable_inventory_lots;
    let x = if s == 0 { high } else { low.saturating_neg() }.saturating_sub(held);
    match minimum {
        Some(m) => priced_lots(&projected, s, x, price, m, f),
        None => renewal_capacity(&projected, s, x, price, held, f),
    }
}

#[derive(Clone, Copy)]
struct MarketRisk {
    selection: Selection,
    tail_rate: f64,
    uncertainty: f64,
    latency_ticks: f64,
    market_width: f64,
    cancel_var: f64,
    resting_uncertainty_ticks: f64,
    forecast_variance: f64,
    calibrated_variance: f64,
}

// Only an unwind can release existing exposure. Charge uncertainty in
// the estimator and allow the entire favorable tilt to disappear up to
// the measured validation error. Future market movement remains in the
// latency and inventory clocks, even with a flat point forecast.
fn center_charge(reducing: bool, validation: f64, estimator: f64, signed_tilt: f64) -> f64 {
    let empirical = if reducing { validation.min(signed_tilt.max(0.)) } else { validation };
    estimator.max(empirical)
}

#[test]
fn opening_does_not_scale_on_tilt_inside_estimator_uncertainty() {
    // e8236945: the first 83-lot SOLUSDC Ask, 24.390 s after startup.
    let tilt = 6128.5 - 6124.974989970233;
    let validation = 0.483153807836719;
    let estimator = 5.247452128275052;
    for sign in [1., -1.] {
        let charge = center_charge(false, validation, estimator, sign * tilt);
        assert_eq!(charge, estimator);
        assert!(sign * tilt - charge < 0.);
        assert_eq!(center_charge(false, estimator, validation, sign * tilt), estimator);
    }
    let width = estimator + 0.057672264041690804;
    assert_eq!(super::quote::strict_passive(1, 6124.974989970233 + width, 6129).unwrap(), 6131);
}

#[test]
fn short_cover_keeps_estimator_risk_without_recharging_the_future_return() {
    let fair = 5993.500580210702;
    let validation = (1.9677488181809863_f64.powi(2)
        + (3.93538023693285 - 1.9677488181809863_f64.powi(2)) / 1.0319161694267796).sqrt();
    let estimator = 0.3225975297095712;
    let width = |reducing| center_charge(reducing, validation, estimator, fair - 5993.5)
        .max(0.151) - 0.2708;
    assert_eq!(super::quote::strict_passive(0, fair - width(false), 5993).unwrap(), 5991);
    assert_eq!(super::quote::strict_passive(0, fair - width(true), 5993).unwrap(), 5993);
    assert_eq!(center_charge(true, validation, estimator, -1.), estimator);
    assert_eq!(center_charge(true, validation, estimator, 1.), 1.);
    assert_eq!(center_charge(true, validation, estimator, 3.), validation);
    assert_eq!(center_charge(true, validation, 3., 0.), 3.);
}

fn market_risk(
    f: &Fair,
    reducing: [bool; 2],
    feedback: &Feedback,
) -> Result<[MarketRisk; 2]> {
    let rate = (f.horizon_qv * 1e9 / f.horizon_ns as f64).max(f.error_rate);
    let cancel = f
        .timing
        .iter()
        .find(|t| t.operation == 1)
        .ok_or("missing cancellation timing")?;
    let timing_variance = |t: &super::fair::Timing| {
        (t.expected_qv + t.shift_variance).max(rate * t.mean_ns as f64 * 1e-9)
    };
    let cancel_variance = timing_variance(cancel);
    // A persistent error in the selected fair moves the center even for
    // instantaneous execution. Use the paired mean-error second moment.
    let bias2 = f.risk.validation_bias.powi(2);
    let center_error = (bias2 + (f.price_mse-bias2).max(0.) / f.effective_windows).sqrt();
    let mut uncertainty_by_side = cancel.uncertainty_ticks;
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
        uncertainty_by_side[s] = uncertainty_by_side[s].max(clock.uncertainty_ticks[s]);
    }
    let horizon = f.horizon_ns as f64 * 1e-9;

    Ok([0usize, 1].map(|s| {
        let selection = feedback.at(s, f, true);
        let tail_rate = f.downside_mse[s] * 2. / horizon;
        let variance = rate.max(tail_rate);
        // Compare variances in tick² before the single conversion to ticks.
        let directional_var = (2. * f.side_lag_qv[s])
            .max(variance * f.side_lag_ns[s] as f64 * 1e-9);
        let center_error = center_charge(reducing[s], center_error, f.uncertainty_ticks,
            [1., -1.][s] * (f.price - f.mid));
        let resting_uncertainty_ticks = cancel.uncertainty_ticks[s].max(center_error);
        let uncertainty = uncertainty_by_side[s].max(center_error);
        let entry_var = directional_var.max(timing_risk[s]);
        let cancel_var = cancel_variance.max(variance * cancel.mean_ns as f64 * 1e-9);
        let latency_ticks = entry_var.max(cancel_var).sqrt();
        let market_width = uncertainty.max(latency_ticks);
        // Overlapping forecasts describe one price path. Combine the
        // conditional and public variance estimates by earned information.
        // Keep the timing and parameter envelopes even if fills look benign.
        let forecast_variance = f.horizon_qv.max(f.price_mse).max(2. * f.downside_mse[s]);
        let calibrated_variance =
            forecast_variance + selection.variance_weight * selection.excess(forecast_variance);
        MarketRisk {
            selection,
            tail_rate,
            uncertainty,
            latency_ticks,
            market_width,
            cancel_var,
            resting_uncertainty_ticks,
            forecast_variance,
            calibrated_variance,
        }
    }))
}

// A capped unwind ends exposure on the filled lots. Require the edge to
// cover both measured hurdles on that path, without summing them. An
// opening fill leaves inventory at risk after execution.
fn execution_width(unwind: bool, market: f64, premium: f64, stress: f64) -> f64 {
    let hurdle = if unwind { market.max(premium) } else { market + premium };
    hurdle.max(stress)
}

#[test]
fn capped_unwind_covers_each_hurdle_without_spending_opening_capacity() {
    let (market, premium) = (0.29044063, 0.48376362);
    assert_eq!(execution_width(true, market, premium, 0.), premium);
    assert_eq!(execution_width(true, premium, market, 0.), premium);
    assert_eq!(execution_width(false, market, premium, 0.), market + premium);
    assert_eq!(execution_width(false, market, premium, 1.), 1.);
    assert_eq!(unwind_capacity(-2, 9), 2);
}

// Stress a new exposure with one adverse same-side trade, net of
// the expected count already priced in Fair. This is a scenario, not
// a conditional fill probability or a claim of observed queue service.
fn opening_stress(side: usize, expected: f64, jump: f64, second: Option<f64>, reducing: bool) -> f64 {
    if reducing || expected >= 1. { return 0.; }
    let Some(moment) = second else { return 0. };
    // E[X+] = (E[X] + E[|X|])/2, with E[|X|] <= sqrt(E[X²]).
    // Only for the identified projection, not a bound on all future fills.
    let adverse = [-1., 1.][side] * jump;
    (1. - expected) * (0.5 * (adverse + moment.sqrt())).max(0.)
}

// Without a signed response on the exposed side the opposite flow
// cannot finance an entry through mid. No synthetic jump or fill rate.
fn response_stress(tilt: f64, diversity: f64, reducing: bool) -> f64 {
    if !reducing && diversity == 0. { tilt.max(0.) } else { 0. }
}

#[test]
fn one_sided_forecast_cannot_spend_the_missing_sides_tilt() {
    let tilt = 6005.695132582111 - 6005.5;
    assert_eq!(response_stress(tilt, 0., false), tilt);
    assert_eq!(response_stress(-tilt, 0., false), 0.);
    assert_eq!(response_stress(tilt, 0., true), 0.);
    assert_eq!(response_stress(tilt, 0.499397783972206, false), 0.);
}

// A flat sample supplies no curvature for scaling an opening position.
// Keep the smallest legal exposure as a total, not a fresh allowance per fill.
fn identified_room(room: i64, before: i64, minimum: i64, short: f64, long: f64) -> i64 {
    if before >= 0 && short == 0. && long == 0. {
        room.min((minimum - before).max(0))
    } else {
        room
    }
}

#[test]
fn flat_sample_does_not_maximize_or_replenish_opening_exposure() {
    assert_eq!(identified_room(119, 0, 9, 0., 0.), 9);
    assert_eq!(identified_room(119, 4, 9, 0., 0.), 5);
    assert_eq!(identified_room(119, 9, 9, 0., 0.), 0);
    assert_eq!(identified_room(119, -119, 9, 0., 0.), 119);
    assert_eq!(identified_room(3, 0, 9, 0., 0.), 3);
    assert_eq!(identified_room(119, 0, 9, 0., 0.01), 119);
    assert_eq!(identified_room(119, 0, 9, 0.01, 0.), 119);
}

// The first legal block is priced on its own merits. Timestamp
// diversity allocates only the quadratic budget beyond that block.
fn response_room(room: i64, before: i64, minimum: i64, diversity: f64) -> i64 {
    if before < 0 { return room; }
    if !diversity.is_finite() || diversity < 0. { return 0; }
    if diversity == 0. { return room.min((minimum - before).max(0)); }
    let limit = before.saturating_add(room);
    if limit <= minimum || diversity >= 1. { return room; }
    let base = (minimum as f64).powi(2);
    let funded = (base + diversity * ((limit as f64).powi(2) - base)).sqrt().floor() as i64;
    (funded - before).clamp(0, room)
}

#[test]
fn diversity_prices_expansion_without_refreshing_the_minimum() {
    // 650a6ace: low but positive timestamp diversity, 170 lots available.
    assert_eq!(response_room(170, 0, 9, 3e-10), 9);
    assert_eq!(response_room(166, 4, 9, 3e-10), 5);
    assert_eq!(response_room(161, 9, 9, 3e-10), 0);
    assert_eq!(response_room(3, 0, 9, 3e-10), 3);
    assert_eq!(response_room(100, 0, 9, 0.), 9);
    assert_eq!(response_room(100, 4, 9, 0.), 5);
    assert_eq!(response_room(100, 9, 9, 0.), 0);
    assert_eq!(response_room(4, 0, 9, 0.), 4);
    assert_eq!(response_room(100, 0, 9, -0.1), 0);
    assert_eq!(response_room(100, 0, 9, f64::NAN), 0);
    assert_eq!(response_room(175, -175, 1, 0.), 175);
    assert_eq!(response_room(60, 40, 9, 0.25), 10);
    assert_eq!(response_room(60, 40, 9, 1.), 60);
    assert_eq!(response_room(131, 46, 9, 0.000034637), 0);
}

impl SideRisk {
    pub(super) fn sizing_room(&self, before: i64, minimum: i64, diversity: f64) -> i64 {
        identified_room(response_room(self.risk_limit_lots, before, minimum, diversity),
            before, minimum, self.calibrated_variance, self.inventory_qv)
    }

    pub(super) fn required_width(&self, before: i64) -> f64 {
        execution_width(before < 0, self.market_width, self.selection.premium_ticks, self.opening_stress_ticks)
    }
}

#[test]
fn adverse_mark_stress_only_charges_unpriced_opening_exposure() {
    assert_eq!(opening_stress(1, 0., 0., Some(1.), false), 0.5);
    assert_eq!(opening_stress(0, 0., 0., None, false), 0.);
    let jump = 0.40069016770956306;
    let n = 0.007969967265540324;
    let ask = opening_stress(1, n, jump, Some(jump), false);
    assert!(ask > 0.5);
    assert_eq!(ask, opening_stress(0, n, -jump, Some(jump), false));
    assert_eq!(opening_stress(0, 0.25, -1., Some(1.), false), 0.75);
    assert_eq!(opening_stress(1, 0.25, 1., Some(1.), false), 0.75);
    assert_eq!(opening_stress(0, 0.25, 1., Some(1.), false), 0.);
    assert_eq!(opening_stress(1, 1.25, 1., Some(1.), false), 0.);
    assert_eq!(opening_stress(0, 0.25, -1., Some(1.), true), 0.);
}

/// Renewal only changes timing and the decision-conditioned feedback.
pub(crate) fn keep_risk(
    i: &ControlInputs<'_>, f: &Fair, risk: &[SideRisk; 2], before: [i64; 2],
) -> [SideRisk; 2] {
    [0, 1].map(|s| {
        let base = risk[s];
        let selection = i.feedback.at(s, f, false);
        let calibrated_variance = base.forecast_variance
            + selection.variance_weight * selection.excess(base.forecast_variance);
        let latency_ticks = base.cancel_ticks;
        let market_width = base.resting_uncertainty_ticks.max(latency_ticks);
        SideRisk {
            selection, market_width, latency_ticks, calibrated_variance,
            uncertainty_ticks: base.resting_uncertainty_ticks,
            half_width: execution_width(before[s] < 0, market_width, selection.premium_ticks, base.opening_stress_ticks) + base.inventory_width,
            ..base
        }
    })
}

// Cost is a difference of potentials, independent of whether the block
// is proposed or already resting. One lot is the inventory lattice step.
// Beyond the funded boundary continue the multiplier on its tangent,
// so a forced reduction still releases positive marginal cost.
fn capital_cost(curve: Option<Exit>, horizon: f64, observed: Option<f64>, bound: f64, lo: f64, hi: f64) -> f64 {
    let a = (bound - lo).max(0.) + 1.;
    let b = (bound - hi).max(0.) + 1.;
    let scale = (bound + 1.) * (1. / b + (hi - bound).max(0.));
    let change = (bound + 1.) * ((hi.min(bound) - lo.min(bound)) / (a*b)
        + (hi - lo.max(bound)).max(0.));
    let integral = |a, b| holding_integral(curve, horizon, observed, a, b);
    integral(lo, hi) * scale + integral(0., lo) * change
}

// Integrate z * max(observed, service(z)) without adding two estimates
// of the same risk. The affine service curve crosses the floor at most once.
fn holding_integral(curve: Option<Exit>, horizon: f64, observed: Option<f64>, lo: f64, hi: f64) -> f64 {
    let Some(t) = observed else { return exposure_integral(curve, horizon, lo, hi) };
    let Some(e) = curve else { return exposure_integral(None, horizon.max(t), lo, hi) };
    if t >= e.through_ns as f64 * 1e-9 {
        return exposure_integral(None, t, lo, hi);
    }
    let split = ((t - e.delay_ns as f64 * 1e-9) * e.rate() - e.ahead).clamp(lo, hi);
    exposure_integral(None, t, lo, split) + e.integral(split, hi)
}

#[test]
fn measured_holding_cost_respects_service_crossing_and_tail() {
    let curve = Some(Exit { ahead: 0., available: 4., delay_ns: 0, through_ns: 4_000_000_000 });
    let cost = |t| holding_integral(curve, 4., t, 0., 4.);
    assert_eq!(cost(None), 64. / 3.);
    assert_eq!(cost(Some(2.)), 4. + 56. / 3.);
    assert_eq!(cost(Some(7.)), 56.);
    assert_eq!(holding_integral(None, 4., Some(7.), 0., 4.), 56.);
}

fn inventory_rate(short_variance: f64, short_ns: u64, inventory_qv: f64, inventory_ns: u64) -> f64 {
    (short_variance / short_ns as f64).max(inventory_qv / inventory_ns as f64) * 1e9
}

// Both terms are ticks / (lot * second). At full service duration
// the capacity term gives a marginal cost of one RMS move at D lots
// before the capital multiplier. Never discount the wealth charge.
fn inventory_coefficient(rate: f64, wealth_curvature: f64, capacity: f64, seconds: f64) -> f64 {
    (wealth_curvature * rate).max((rate / seconds).sqrt() / capacity.max(1.))
}

fn coefficient(row: &SideRisk, fair: &Fair) -> f64 {
    let rate = inventory_rate(row.calibrated_variance, fair.horizon_ns,
        row.inventory_qv, fair.inventory_horizon_ns);
    let support = fair.inventory_horizon_ns as f64 * 1e-9;
    let seconds = row.observed_hold_seconds.map_or(support, |t| support.max(t));
    inventory_coefficient(rate, row.curvature, row.capital_lots, seconds)
}

#[test]
fn opening_block_prices_capacity_before_first_completed_hold() {
    // Frozen 7dfbfa24 Bid decision. No private duration history.
    let horizon = 7.106502774;
    let rate = inventory_rate(0.459347562995716, 339097437, 5.910308169712287, 7106502774);
    let curve = Some(Exit { ahead: 3912.154290751887, available: 6228.220255936429,
        delay_ns: 2455730, through_ns: 7106502774 });
    let k = inventory_coefficient(rate, 2.381012611500928e-6, 175., horizon);
    let value = |n: i64| n as f64 * (0.488067520946 - 0.11541959715293695)
        - k * capital_cost(curve, horizon, None, 175., 0., n as f64);
    let best = integer_block(9, 151, value);
    assert_eq!(best, 26);
    assert!((0..=151).all(|n| value(n) <= value(best)));
    assert!(value(151) < 0.);
    assert_eq!(inventory_coefficient(0., 1., 0., horizon), 0.);
    assert_eq!(inventory_coefficient(2., 3., 175., horizon), 6.);
}

#[test]
fn inventory_and_quote_clocks_are_compared_in_ticks_squared_per_second() {
    let rate = |short, long| inventory_rate(short, 250_000_000, long, 10_000_000_000);
    assert_eq!(rate(0.25, 10.), 1.);
    assert_eq!(rate(0.25, 20.), 2.);
    assert_eq!(rate(0.5, 1.), 2.);
}

fn block_cost(risk: &[SideRisk; 2], s: usize, x: i64, n: i64, f: &Fair) -> f64 {
    let cost = |j: usize, lo: i64, hi: i64| {
        if lo == hi { return 0.; }
        let row = &risk[j];
        coefficient(row, f) * capital_cost(row.release_curve, f.inventory_horizon_ns as f64 * 1e-9, row.observed_hold_seconds, row.capital_lots,
            lo as f64, hi as f64)
    };
    let closing = x.saturating_neg().max(0);
    let filled = x.saturating_add(n);
    cost(s, x.max(0), filled.max(0)) - cost(1-s, filled.saturating_neg().max(0), closing)
}

// Price only the reachable closing prefix. A new ordinary order still
// has to meet the actual venue minimum after passive rounding.
pub(super) fn reservation_cost(
    risk: &[SideRisk; 2], s: usize, x: i64, n: i64, f: &Fair,
) -> f64 {
    let block = unwind_capacity(x, n);
    block_cost(risk, s, x, block, f) / block as f64
}

// A safe outstanding block need not be the optimizer for a fresh order.
// For concave U with U(0)=0, U(held)>0 also covers each shorter prefix.
pub(super) fn renewal_capacity(
    risk: &[SideRisk; 2], s: usize, x: i64, price: i64, held: i64, f: &Fair,
) -> i64 {
    let cap = unwind_capacity(x, risk[s].risk_limit_lots);
    if held > 0 && held <= cap {
        let net = edge(risk,s,x,price,held,f);
        if net.is_finite() && net > 0. { return held; }
    }
    priced_lots(risk,s,x,price,1,f)
}

fn gross_edge(risk: &[SideRisk; 2], s: usize, x: i64, price: i64, f: &Fair) -> f64 {
    [1., -1.][s] * (f.price - price as f64)
        - risk[s].required_width(x)
}

pub(super) fn edge(risk: &[SideRisk; 2], s: usize, x: i64, price: i64, n: i64, f: &Fair) -> f64 {
    let b = gross_edge(risk, s, x, price, f);
    b * n as f64 - block_cost(risk, s, x, n, f)
}

// Concavity leaves only the two integers adjacent to the projected optimum.
// If the venue minimum binds, compare its whole block with zero.
pub(super) fn priced_lots(
    risk: &[SideRisk; 2], s: usize, x: i64, price: i64, minimum: i64, f: &Fair,
) -> i64 {
    let cap = unwind_capacity(x, risk[s].risk_limit_lots);
    let b = gross_edge(risk, s, x, price, f);
    if cap < minimum { return 0; }
    // An opening block with nonpositive gross edge cannot pay its
    // nonnegative cost. On a pure unwind with nonnegative gross edge,
    // both the spread contribution and released cost increase up to cap.
    if x >= 0 && b <= 0. { return 0; }
    let reserve = exit_reserve(s, x, f.mid, price);
    let net = |n| sizing_credit(b, reserve, x, minimum, n) - block_cost(risk, s, x, n, f);
    if cap == minimum || (x < 0 && b >= 0.) {
        let value = net(cap);
        return if value.is_finite() && value > 0. { cap } else { 0 };
    }
    integer_block(minimum, cap, net)
}

fn exit_reserve(s: usize, x: i64, mid: f64, price: i64) -> f64 {
    if x < 0 { return 0.; }
    ([1., -1.][s] * (mid - price as f64)).max(0.)
}

fn sizing_credit(edge: f64, reserve: f64, x: i64, minimum: i64, n: i64) -> f64 {
    let first = (minimum - x.max(0)).clamp(0, n);
    edge * first as f64 + (edge - reserve) * (n - first) as f64
}

#[test]
fn reentry_cannot_renew_the_first_blocks_depth_credit() {
    // cd90a2ef SOLUSDC, sell 9 at 6113 with 25 lots already short.
    let b = 6113. - 6111.5010032719065 - 0.3938909038685057 - 0.4580228404104436;
    let rate = inventory_rate(0.6196568644242143, 347668799, 1., 1788362071);
    let hold = 3.599907065734177;
    let k = inventory_coefficient(rate, 2.3924500017909528e-6, 170., hold);
    let cost = k * capital_cost(None, 1.788362071, Some(hold), 170., 25., 34.);
    assert!(9. * b > cost);
    assert!(sizing_credit(b, 1., 25, 9, 9) < cost);
    for x in 1..=25 {
        let split = sizing_credit(b, 1., 0, 9, x) + sizing_credit(b, 1., x, 9, 9);
        assert!((split - sizing_credit(b, 1., 0, 9, x + 9)).abs() < 1e-12);
    }
    assert_eq!(sizing_credit(b, 0., -25, 9, 9), 9. * b);
    assert_eq!(sizing_credit(b, 0., 25, 9, 9), 9. * b);
}

#[test]
fn touch_spread_cannot_scale_inventory_on_a_quiet_book() {
    // 42f88fed, 40085 ms: 10 held, 56 proposed at the best bid.
    let width = 0.1204;
    for (s, price, fair) in [(0, 6143, 6143.5046), (1, 6144, 6143.4954)] {
        let edge = [1., -1.][s] * (fair - price as f64) - width;
        let value = |x, n| sizing_credit(edge, exit_reserve(s, x, 6143.5, price), x, 9, n);
        assert_eq!(integer_block(9, 100, |n| value(0, n)), 9);
        assert_eq!(integer_block(9, 100, |n| value(10, n)), 0);
        assert!(value(10, 56) < 0.);
        assert!(value(-56, 56) > 0.);
        assert!(sizing_credit(edge + width, 0.5, 10, 9, 56) > 0.);
    }
}

#[test]
fn passive_rounding_cannot_fund_incremental_opening_size() {
    // fbeaf3e8, first real Post. The ask mirror must have identical economics.
    let horizon = 21.27585278;
    let rate = inventory_rate(8.899761058820551e-5, 51066735, 0.03791407094609239, 21275852780);
    let k = inventory_coefficient(rate, 2.3872169640220922e-6, 174., horizon);
    let cost = |n| k * capital_cost(None, horizon, None, 174., 0., n as f64);
    let b = 5989.499911002389 - 5988. - 0.4999110023894118;
    assert_eq!(integer_block(9, 123, |n| b * n as f64 - cost(n)), 123);
    for (s, touch, price) in [(0,5989,5988),(1,5990,5991)] {
        for d in 1..=3 {
            let p = touch + d * (price - touch);
            let depth = exit_reserve(s, 0, 5989.5, p);
            let value = |n| sizing_credit(b + (d-1) as f64, depth, 0, 9, n) - cost(n);
            assert_eq!(integer_block(9, 123, value), 9);
            assert!((10..=123).all(|n| value(n) < value(9)));
            assert_eq!(exit_reserve(s, -20, 5989.5, p), 0.);
        }
        assert_eq!(exit_reserve(s, 10, 5989.5, touch), 0.5);
    }
}

fn unwind_capacity(x: i64, cap: i64) -> i64 {
    if x < 0 { cap.min(x.saturating_neg()) } else { cap }
}

#[test]
fn ordinary_order_never_rounds_a_close_through_flat() {
    for close in [1, 8, 9, 20] {
        assert_eq!(unwind_capacity(-close, 150), close);
    }
    assert_eq!(unwind_capacity(-20, 10), 10);
    assert_eq!(unwind_capacity(0, 150), 150);
}

fn integer_block(mut lo: i64, mut hi: i64, value: impl Fn(i64) -> f64) -> i64 {
    // Discrete concavity gives a monotone marginal. Prefer less exposure
    // on a tie and compare the winning legal block against no order.
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (a, b) = (value(mid), value(mid+1));
        if !a.is_finite() || !b.is_finite() { return 0; }
        if b > a { lo = mid+1; } else { hi = mid; }
    }
    let best = value(lo);
    if best.is_finite() && best > 0. { lo } else { 0 }
}

fn reachable_room(limit: i64, before: i64, reducing: bool) -> i64 {
    let room = limit.saturating_sub(before).max(0);
    if reducing { room.min(before.saturating_neg().max(0)) } else { room }
}

#[test]
fn capacity_depends_on_current_exposure_only() {
    for turnover in [10, 100_000] {
        let mut position = 40;
        for _ in 0..turnover { position -= 1; position += 1; }
        assert_eq!(reachable_room(100, position, false), 60);
        position -= 15;
        assert_eq!(reachable_room(100, position, false), 75);
        assert_eq!(reachable_room(100, -position + 7, true), 18);
        assert_eq!(reachable_room(100, 0, true), 0);
    }
}

#[test]
fn mirrored_finite_blocks_are_monotone() {
    let curve = Some(Exit { ahead: 2., available: 15., delay_ns: 200_000_000,
        through_ns: 4_000_000_000 });
    let mut last = 0.;
    for q in 0..100 {
        let x = q as f64;
        let charge = exposure_integral(curve, 4., x, x + 3.) / 3.;
        assert!(charge >= last);
        let bid = super::quote::strict_passive(0, 1000. - charge, 999).unwrap();
        let ask = super::quote::strict_passive(1, 1000. + charge, 1001).unwrap();
        assert_eq!(bid + ask, 2000);
        last = charge;
    }
}

pub(crate) fn assess(
    clock: &super::fair::ServiceClock<'_>,
    i: &ControlInputs<'_>,
    f: &Fair,
    old: [Option<&OrderBelief>; 2],
    limits: [i64; 2],
    cash: f64,
    wealth: f64,
) -> Result<[SideRisk; 2]> {
    let q = i.inventory_lots;
    let [low, high] = i.reachable_inventory_lots;
    if low > q || high < q || !cash.is_finite() {
        return Err("invalid risk coordinates".into());
    }
    let gross = q.unsigned_abs() as f64 + high as f64 - low as f64;
    let spare = i.joint_extra_lots.max(0) as f64;
    let margin_pressure = gross / (gross + spare).max(1.);
    // The same mask selects the no-crossing capacity and the price charge.
    let unwinds = [q < 0, q > 0];
    let market = market_risk(f, unwinds, &i.feedback)?;
    let inventory_qv = f.inventory_qv.ok_or("execution forecast missing release counts")?;
    let sides = [0usize, 1].map(|s| {
        let r = 1 - s;
        let held = old[s].map_or(0, |o| o.remaining_lots);
        let restarting = i.locked[r] || old[r].is_some_and(|o| o.command_pending
            || !o.resting);
        let reverse = match old[r] {
            _ if restarting => rejoin(i, f, clock, r),
            Some(o) if o.queue_ahead.as_ref().is_none_or(|q| q.validate().is_err()) => None,
            Some(o) => {
                distance(i, r, o.price_ticks)
                    .filter(|&d| i.depth.ladder(r) || (d == 0 && i.depth.touch()[r]))
                    .and_then(|d| exit(f, r, d, Some(o), false))
            }
            None if i.exit_supported[r] && f.entry_clock_supported[r] => exit(f, r, 0, None, true),
            _ => None,
        };
        let MarketRisk {
            selection,
            tail_rate,
            uncertainty,
            latency_ticks,
            market_width,
            cancel_var,
            resting_uncertainty_ticks,
            forecast_variance,
            calibrated_variance,
        } = market[s];
        let exposed = if s == 0 {
            high.max(0)
        } else {
            low.saturating_neg().max(0)
        } as f64;
        let bound = limits[s].max(1) as f64;
        let utilization = (exposed / bound).clamp(0., 1.);
        // G + J restores total capacity. Utilization of the current
        // working set is diagnostic only, never a second inventory charge.
        let capital_lots = bound.min(gross + spare);
        let curvature = cash / wealth;
        let reducing = unwinds[s];
        let queue_time = reverse.map(|e| e.duration(e.ahead));
        let before = (if s == 0 { high } else { low.saturating_neg() }).saturating_sub(held);
        let mut opening_stress_ticks = opening_stress(s, f.marks[s], f.jump_ticks[s],
            f.jump_second_moment[s].filter(|_| f.distinct_time_mass[s] > 0.), reducing)
            .max(response_stress([1., -1.][s] * (f.price - f.mid), f.distinct_time_mass[s], reducing));
        // A late fill can leave almost no exposure in the decision window.
        // Compare the scenarios in current fair coordinates, never sum them.
        if !reducing && let Some(loss) = i.quality.receipt_stress(s, f.horizon_ns, [1., -1.][s] * (f.price - f.mid)) {
            opening_stress_ticks = opening_stress_ticks.max(loss);
        }
        let half_width = execution_width(before < 0, market_width, selection.premium_ticks, opening_stress_ticks);
        let risk_limit_lots = if reducing || f.distinct_time_mass.iter().any(|&d| d > 0.) {
            reachable_room(limits[s], before, reducing)
        } else { 0 };
        SideRisk {
            touch_ticks: [i.touch.bid_ticks, i.touch.ask_ticks][s],
            selection,
            curvature,
            capital_lots,
            opening_stress_ticks,
            inventory_qv,
            observed_hold_seconds: i.feedback.residence.seconds(s),
            release_curve: reverse,
            reverse_lots_per_second: reverse.map(Exit::rate),
            queue_seconds: queue_time,
            queue_ahead: reverse.map(|e| e.ahead),
            release_seconds: reverse.map(|e| e.duration(e.ahead + q.unsigned_abs() as f64)),
            risk_limit_lots,
            market_width,
            uncertainty_ticks: uncertainty,
            latency_ticks,
            cancel_ticks: cancel_var.sqrt(),
            resting_uncertainty_ticks,
            margin_pressure,
            reachable_lots: exposed,
            utilization,
            downside_rate: tail_rate,
            inventory_width: 0.,
            half_width,
            forecast_variance,
            calibrated_variance,
            entry_supported: f.entry_clock_supported[s],
        }
    });
    if sides.iter().any(|s| {
            !s.half_width.is_finite()
                || !s.calibrated_variance.is_finite()
                || !s.curvature.is_finite()
                || s.release_seconds.is_some_and(|v| !v.is_finite())
        })
    {
        return Err("nonfinite side risk".into());
    }
    Ok(sides)
}


#[test]
fn liquidation_information_changes_cost_without_setting_a_volume_quota() {
    let quick = Exit { ahead: 0., available: 100., delay_ns: 0, through_ns: 10_000_000_000 };
    let busy = Exit { ahead: 1000., ..quick };
    let cost = |curve| exposure_integral(curve, 10., 0., 20.);
    assert!(cost(Some(quick)) < cost(Some(busy)));
    assert_eq!(cost(None), 2000.);
    assert_eq!(cost(Some(busy)), cost(None));
    assert_eq!(exposure_integral(None, 10., 3., 5.), 80.);
}

#[test]
fn inventory_charge_is_additive_across_queue_saturation() {
    let exit = Exit { ahead: 2., available: 10., delay_ns: 1_000_000_000, through_ns: 11_000_000_000 };
    for curve in [None, Some(exit)] {
        let charge = |a, b| exposure_integral(curve, 11., a, b);
        let parts = charge(0., 2.) + charge(2., 8.) + charge(8., 15.);
        assert!((charge(0., 15.) - parts).abs() < 1e-9);
        assert!(charge(7., 8.) <= charge(8., 9.));
    }
}

#[test]
fn exposure_matches_marginal_across_release_segments() {
    let curve = Exit { ahead: 1., available: 10., delay_ns: 1_000_000_000, through_ns: 11_000_000_000 };
    for e in [None, Some(curve), Some(Exit { ahead: 20., ..curve })] {
        {
            for z in [0., 1., 3., 4., 9., 11.] {
                let y = z * e.map_or(11., |v| v.duration(v.ahead + z));
                let delta = 1e-5;
                let derivative = exposure_integral(e, 11., z, z+delta) / delta;
                assert!((derivative - y).abs() < 0.001);
            }
        }
    }
}

#[test]
fn integer_projection_compares_block_with_zero_and_respects_capacity() {
    // Quadratic C(z) = z²/2. When b < 0 and X < 0, releasing the
    // inventory remains worthwhile up to a finite negative terminal X.
    for (x, b, min, cap, want) in [
        (-19., -0.25, 10, 50, 19), (-19., 1.75, 10, 50, 21),
        (0., 5., 10, 50, 0), (0., 5.25, 10, 50, 10),
        (2., 30., 10, 17, 17), (4., 16.5, 10, 50, 12),
    ] {
        let best = integer_block(min, cap, |n| {
            let n = n as f64;
            n * (b-x-n/2.)
        });
        assert_eq!(best, want);
    }
}

#[test]
fn capital_reservation_is_additive_and_convex_at_full_capacity() {
    let curve = Exit { ahead: 2., available: 10., delay_ns: 1_000_000_000, through_ns: 11_000_000_000 };
    for exit in [None, Some(curve)] {
        let cost = |a, b| capital_cost(exit, 11., None, 180., a, b);
        let mut last = 0.;
        for n in 1..=185 {
            let z = n as f64;
            let marginal = cost(z-1., z);
            assert!(marginal > last);
            assert!((cost(0., z-1.) + marginal - cost(0., z)).abs() < 1e-6);
            last = marginal;
        }
        let net = |n: i64| 5000. * n as f64 - cost(0., n as f64);
        let best = integer_block(9, 180, net);
        assert!((9..180).contains(&best));
        assert!((9..=180).all(|n| net(n) <= net(best)));
    }
}
