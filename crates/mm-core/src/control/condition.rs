//! Public market condition chain (final design §3, §4.2; #409 A6 input to
//! the A1 joint generator).
//!
//! The Hawkes memory h (channel × decay basis, 1/s) and the baseline
//! covariates of the installed market law form the public condition. It
//! is not a Cartesian axis: real observed memory points z (weight ω_z ≥ 0,
//! the stay time the Trader actually spent there) are grouped into leaves,
//! half-open boxes over the channel intensities λ_e(z) = μ_e(x) + Σ a_ejk h_jk.
//! Every leaf row is the exposure-weighted mean of its points' rows:
//!
//! * a trade on channel e with total quantity q and offset o at rate
//!   λ_e(z) P(q, o): the memory jumps to h + β g(q) on row e and the
//!   successor is projected onto the leaf holding its intensities. Finite
//!   bins are enumerated per quantity; the geometric tail is cut where its
//!   successor leaf changes (λ grows monotonically in q, a box is convex,
//!   so each leaf holds one interval of q) and each piece is integrated in
//!   closed form: no tail mass is dropped;
//! * between events every intensity decays toward its baseline. The
//!   deterministic exit from the leaf box at time τ_z is represented by a
//!   transition at rate 1/τ_z to the leaf of h e^{−βτ_z} (same mean exit
//!   time; the declared clock approximation of §4.3, reported as such).
//!
//! A leaf without exposure points has no row: nothing is invented for a
//! condition the Trader never observed.

use super::inventory::SolverWork;
use crate::Result;
use crate::joint::hawkes::Parameters;

/// One observed public condition and its stay time.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ConditionPoint {
    pub memory: Vec<Vec<f64>>,
    pub features: Vec<f64>,
    pub weight: f64,
    /// Events per channel that ended the stay; empty when not recorded.
    pub events: Vec<u64>,
}

#[derive(Clone, Debug)]
pub(crate) struct ConditionLeaf {
    pub lower: Vec<f64>,
    pub upper: Vec<f64>,
    pub points: Vec<ConditionPoint>,
}

/// One aggregated trade transition of a leaf.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TradeTransition {
    pub channel: usize,
    pub offset: i64,
    /// Total quantity lots [lower, upper]; None: unbounded.
    pub quantity: (i64, Option<i64>),
    pub rate: f64,
    pub successor: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ConditionRow {
    Built {
        /// λ̄_e: the leaf's aggregated rate per channel.
        channel_rates: Vec<f64>,
        trades: Vec<TradeTransition>,
        /// Decay exits: (successor leaf, rate).
        decay: Vec<(usize, f64)>,
    },
    /// No observed exposure in the leaf.
    NoExposure,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ConditionLeaves {
    pub leaves: Vec<ConditionLeaf>,
}

/// The leaf boxes of a condition chain over the channel intensities, as a
/// release publishes them (§4 residual refinement): the decisions that read
/// the release project onto the same leaves. A bound of None is unbounded.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionPartition {
    pub boxes: Vec<ConditionBox>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionBox {
    pub lower: Vec<Option<f64>>,
    pub upper: Vec<Option<f64>>,
}

impl ConditionPartition {
    /// One box covering every intensity of `channels` channels.
    pub(crate) fn coarse(channels: usize) -> Self {
        Self { boxes: vec![ConditionBox { lower: vec![None; channels], upper: vec![None; channels] }] }
    }

    pub(crate) fn project(&self, rates: &[f64]) -> Result<usize> {
        let mut matching = self.boxes.iter().enumerate().filter(|(_, leaf)| {
            leaf.lower.len() == rates.len() && leaf.upper.len() == rates.len()
                && rates.iter().enumerate().all(|(axis, rate)| {
                    leaf.lower[axis].is_none_or(|lower| lower <= *rate)
                        && leaf.upper[axis].is_none_or(|upper| *rate < upper)
                })
        });
        let (index, _) = matching.next().ok_or("Unknown: intensity lies outside the released partition")?;
        if matching.next().is_some() {
            return Err("released condition partition overlaps".into());
        }
        Ok(index)
    }

    pub(crate) fn validate(&self, channels: usize) -> Result<()> {
        if self.boxes.is_empty() || self.boxes.iter().any(|leaf| {
            leaf.lower.len() != channels || leaf.upper.len() != channels
                || leaf.lower.iter().chain(&leaf.upper).flatten().any(|bound| !bound.is_finite())
                || leaf.lower.iter().zip(&leaf.upper).any(|(low, high)| matches!((low, high), (Some(l), Some(h)) if l >= h))
        }) {
            return Err("invalid condition partition".into());
        }
        Ok(())
    }
}

pub(crate) fn intensities(law: &Parameters, memory: &[Vec<f64>], features: &[f64]) -> Result<Vec<f64>> {
    if memory.len() != law.channels.len()
        || memory.iter().any(|row| row.len() != law.beta.len() || row.iter().any(|v| !(v.is_finite() && *v >= 0.0)))
    {
        return Err("condition memory does not match the market law".into());
    }
    let mut rates = law.baseline(features)?;
    for (e, rows) in law.excitation.iter().enumerate() {
        for (j, coefficients) in rows.iter().enumerate() {
            for (k, a) in coefficients.iter().enumerate() {
                rates[e] += a * memory[j][k];
            }
        }
    }
    if rates.iter().any(|rate| !(rate.is_finite() && *rate >= 0.0)) {
        return Err("condition intensity overflow".into());
    }
    Ok(rates)
}

impl ConditionLeaf {
    fn contains(&self, rates: &[f64]) -> bool {
        rates.iter().zip(self.lower.iter().zip(&self.upper)).all(|(rate, (low, high))| low <= rate && rate < high)
    }
}

impl ConditionLeaves {
    /// The leaves of `partition` holding real covered stay-time exposure:
    /// each point in the box of its intensities. A box without a point, or
    /// a point outside every box, is refused. An empty or
    /// resource-truncated publication provides no A1 rows.
    pub(crate) fn from_evidence(
        law: &Parameters,
        evidence: &crate::control::model::ConditionalExposureEvidence,
        partition: &ConditionPartition,
    ) -> Result<Self> {
        if !evidence.complete || evidence.points.is_empty() || evidence.covered_seconds <= 0.0 {
            return Err("Unknown: conditional Hawkes exposure is absent or resource-truncated".into());
        }
        partition.validate(law.channels.len())?;
        let mut leaves = Self { leaves: partition.boxes.iter().map(|leaf| ConditionLeaf {
            lower: leaf.lower.iter().map(|bound| bound.unwrap_or(f64::NEG_INFINITY)).collect(),
            upper: leaf.upper.iter().map(|bound| bound.unwrap_or(f64::INFINITY)).collect(),
            points: Vec::new(),
        }).collect() };
        for point in &evidence.points {
            if !(point.seconds.is_finite() && point.seconds > 0.0) {
                return Err("condition point weight must be positive".into());
            }
            let rates = intensities(law, &point.memory, &point.features)?;
            let leaf = leaves.project(&rates)?;
            leaves.leaves[leaf].points.push(ConditionPoint {
                memory: point.memory.clone(), features: point.features.clone(), weight: point.seconds,
                events: point.events.clone(),
            });
        }
        if leaves.leaves.iter().any(|leaf| leaf.points.is_empty()) {
            return Err("condition partition has a leaf without exposure".into());
        }
        Ok(leaves)
    }

    /// The published boxes of these leaves.
    pub(crate) fn partition(&self) -> ConditionPartition {
        let bound = |value: f64| value.is_finite().then_some(value);
        ConditionPartition { boxes: self.leaves.iter().map(|leaf| ConditionBox {
            lower: leaf.lower.iter().copied().map(bound).collect(),
            upper: leaf.upper.iter().copied().map(bound).collect(),
        }).collect() }
    }

    /// The observed-quantile splits of every leaf (§4 step 3: "枚举观测分位
    /// 切分"): for each leaf and channel axis, the exposure-weighted
    /// median of its points' intensities on that axis, when both parts
    /// keep exposure. (leaf, axis, threshold), largest leaf exposure first.
    pub(crate) fn quantile_splits(&self, law: &Parameters) -> Result<Vec<(usize, usize, f64)>> {
        let mut splits = Vec::new();
        for (index, leaf) in self.leaves.iter().enumerate() {
            let rates = leaf.points.iter()
                .map(|point| Ok((intensities(law, &point.memory, &point.features)?, point.weight)))
                .collect::<Result<Vec<_>>>()?;
            let total: f64 = rates.iter().map(|(_, weight)| weight).sum();
            for axis in 0..leaf.lower.len() {
                let mut values: Vec<(f64, f64)> = rates.iter().map(|(rate, weight)| (rate[axis], *weight)).collect();
                values.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mut below = 0.0;
                let threshold = values.iter().find_map(|&(value, weight)| {
                    below += weight;
                    (below >= total / 2.0).then_some(value)
                });
                // Half-open boxes: the split at t puts λ < t below. The
                // median's own value goes above, so take the next distinct
                // value when the median is the smallest.
                let threshold = threshold.and_then(|median| {
                    if values.first().is_some_and(|&(smallest, _)| smallest < median) {
                        Some(median)
                    } else {
                        values.iter().map(|&(value, _)| value).find(|&value| value > median)
                    }
                });
                if let Some(threshold) = threshold
                    && leaf.lower[axis] < threshold && threshold < leaf.upper[axis]
                {
                    splits.push((index, axis, threshold, total));
                }
            }
        }
        splits.sort_by(|a, b| b.3.total_cmp(&a.3));
        Ok(splits.into_iter().map(|(leaf, axis, threshold, _)| (leaf, axis, threshold)).collect())
    }

    /// One coarse leaf covering every intensity.
    #[cfg(test)]
    pub(crate) fn coarse(channels: usize, points: Vec<ConditionPoint>) -> Result<Self> {
        if points.iter().any(|point| !(point.weight.is_finite() && point.weight > 0.0)) {
            return Err("condition point weight must be positive".into());
        }
        Ok(Self { leaves: vec![ConditionLeaf { lower: vec![f64::NEG_INFINITY; channels], upper: vec![f64::INFINITY; channels], points }] })
    }

    pub(crate) fn project(&self, rates: &[f64]) -> Result<usize> {
        let mut found = self.leaves.iter().enumerate().filter(|(_, leaf)| leaf.contains(rates)).map(|(i, _)| i);
        let leaf = found.next().ok_or("condition leaves do not cover an intensity")?;
        if found.next().is_some() {
            return Err("condition leaves overlap".into());
        }
        Ok(leaf)
    }

}

fn excited(law: &Parameters, memory: &[Vec<f64>], channel: usize, gain: f64) -> Vec<Vec<f64>> {
    let mut next = memory.to_vec();
    for (h, beta) in next[channel].iter_mut().zip(&law.beta) {
        *h += beta * gain;
    }
    next
}

fn decayed(law: &Parameters, memory: &[Vec<f64>], seconds: f64) -> Vec<Vec<f64>> {
    memory.iter().map(|row| row.iter().zip(&law.beta).map(|(h, beta)| h * (-beta * seconds).exp()).collect()).collect()
}

/// The quantity intervals of a channel's mark law at one point, each with
/// one successor leaf: (offset, lower, upper, successor).
fn trade_pieces(
    leaves: &ConditionLeaves,
    law: &Parameters,
    point: &ConditionPoint,
    channel: usize,
    work: &mut dyn SolverWork,
) -> Result<Vec<(i64, i64, Option<i64>, usize)>> {
    let channel_law = &law.channels[channel];
    let marks = &channel_law.marks;
    let successor = |lots: i64| -> Result<usize> {
        let gain = channel_law.excitation_strength(lots)?;
        leaves.project(&intensities(law, &excited(law, &point.memory, channel, gain), &point.features)?)
    };
    let mut pieces = Vec::new();
    for bin in marks.bins.iter().filter(|bin| bin.probability > 0.0) {
        work.charge(usize::try_from(bin.upper - bin.lower + 1).map_err(|_| "mark bin width overflow")?)?;
        for lots in bin.lower..=bin.upper {
            pieces.push((bin.offset, lots, Some(lots), successor(lots)?));
        }
    }
    if marks.tail_probability > 0.0 {
        // Successive maximal intervals of q with one successor leaf.
        let limit = leaves.project(&intensities(law, &excited(law, &point.memory, channel, 1.0), &point.features)?)?;
        let mut start = marks.tail_start;
        loop {
            work.charge(1)?;
            let leaf = successor(start)?;
            if leaf == limit {
                // A convex box holding the limit holds every larger q.
                pieces.push((marks.tail_offset, start, None, leaf));
                break;
            }
            // Find the last q in this leaf: double then bisect.
            let mut low = start;
            let mut step: i64 = 1;
            let high = loop {
                work.charge(1)?;
                let probe = low.checked_add(step).ok_or("tail quantity search overflow")?;
                if successor(probe)? != leaf {
                    break probe;
                }
                low = probe;
                step = step.checked_mul(2).ok_or("tail quantity search overflow")?;
            };
            let (mut inside, mut outside) = (low, high);
            while outside - inside > 1 {
                work.charge(1)?;
                let middle = inside + (outside - inside) / 2;
                if successor(middle)? == leaf { inside = middle } else { outside = middle }
            }
            pieces.push((marks.tail_offset, start, Some(inside), leaf));
            start = outside;
        }
    }
    Ok(pieces)
}

/// The decay exit of one point from its leaf: (exit time, successor).
/// None when every intensity's decay limit stays inside the box.
fn decay_exit(leaves: &ConditionLeaves, law: &Parameters, leaf: usize, point: &ConditionPoint) -> Result<Option<(f64, usize)>> {
    let box_ = &leaves.leaves[leaf];
    let limit = intensities(law, &decayed(law, &point.memory, f64::INFINITY), &point.features)?;
    if box_.contains(&limit) {
        return Ok(None);
    }
    let outside = |seconds: f64| -> Result<bool> {
        Ok(!box_.contains(&intensities(law, &decayed(law, &point.memory, seconds), &point.features)?))
    };
    if outside(0.0)? {
        return Err("condition point lies outside its leaf".into());
    }
    let mut high = 1.0 / law.beta.iter().fold(f64::INFINITY, |a, b| a.min(*b));
    while !outside(high)? {
        high *= 2.0;
        if !high.is_finite() {
            return Err("condition decay exit not found".into());
        }
    }
    let mut low = 0.0;
    // Bisect to the rounding of the exit time.
    while high - low > 4.0 * f64::EPSILON * high {
        let middle = 0.5 * (low + high);
        if middle <= low || middle >= high {
            break;
        }
        if outside(middle)? { high = middle } else { low = middle }
    }
    let successor = leaves.project(&intensities(law, &decayed(law, &point.memory, high), &point.features)?)?;
    Ok(Some((high, successor)))
}

/// The aggregated rows of every leaf.
/// ln Γ(β + n) − ln Γ(β), β > 0: the exact log sum for few events, the
/// asymptotic series where β dwarfs n (lgamma would cancel), else lgamma.
fn ln_rising(beta: f64, n: u64) -> f64 {
    let n_f = n as f64;
    if n < 64 {
        (0..n).map(|j| (beta + j as f64).ln()).sum()
    } else if beta > 1e8 * n_f {
        n_f * beta.ln() + n_f * (n_f - 1.0) / (2.0 * beta) - n_f * (n_f - 1.0) * (2.0 * n_f - 1.0) / (12.0 * beta * beta)
    } else {
        libm::lgamma(beta + n_f) - libm::lgamma(beta)
    }
}

/// The Gamma–Poisson marginal log likelihood of event counts N_i over
/// model exposures B_i (expected counts under the base law) with
/// multiplier c_i ~ Gamma(mean 1, shape β), at τ = 1/β (τ = 0: the base
/// law, Poisson), less the terms that do not depend on τ.
fn marginal(counts: &[(u64, f64)], tau: f64) -> f64 {
    counts.iter().map(|&(n, exposure)| {
        let n_f = n as f64;
        if tau == 0.0 {
            return n_f * exposure.ln() - exposure;
        }
        let beta = 1.0 / tau;
        ln_rising(beta, n) - beta * (exposure / beta).ln_1p() + n_f * (exposure.ln() - (beta + exposure).ln())
    }).sum()
}

/// The shared strength β of one channel's leaf multipliers (§4 condition
/// calibration; §8 "τ²/共享强度只在可辨识时用边际似然"): the maximizer of
/// the Gamma–Poisson marginal likelihood over the leaves, with the base
/// law (mean 1) as the prior mean. None when the base law itself (β → ∞,
/// every c = 1) is at least as likely, or fewer than two leaves carry
/// exposure: the public law is kept. The search runs over τ = 1/β on the
/// powers of two 2^−60 … 2^60 and is refined by golden section between
/// the neighbours of the best.
fn shared_strength(counts: &[(u64, f64)]) -> Option<f64> {
    if counts.iter().filter(|(_, exposure)| *exposure > 0.0).count() < 2 {
        return None;
    }
    let base = marginal(counts, 0.0);
    let grid: Vec<(i32, f64)> = (-60..=60).map(|k| (k, marginal(counts, 2f64.powi(k)))).collect();
    let (best, _) = grid.iter().copied().filter(|(_, value)| value.is_finite())
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    let (mut low, mut high) = (2f64.powi(best - 1).ln(), 2f64.powi(best + 1).ln());
    let ratio = (5f64.sqrt() - 1.0) / 2.0;
    let at = |u: f64| marginal(counts, u.exp());
    for _ in 0..100 {
        let (left, right) = (high - ratio * (high - low), low + ratio * (high - low));
        if at(left) >= at(right) { high = right } else { low = left }
    }
    let tau = ((low + high) / 2.0).exp();
    // The gain over the base law must exceed the rounding of both sums
    // (each term's magnitude, a few ulps per operation and lgamma's own).
    let magnitude = |tau: f64| -> f64 {
        counts.iter().map(|&(n, exposure)| {
            let n_f = n as f64;
            let beta = if tau == 0.0 { 0.0 } else { 1.0 / tau };
            let shrink = if beta == 0.0 { 0.0 } else { beta * (exposure / beta).ln_1p() };
            n_f * exposure.ln().abs() + exposure + ln_rising(beta.max(1.0), n).abs()
                + shrink + n_f * (beta + exposure).ln().abs()
        }).sum()
    };
    let rounding = 64.0 * f64::EPSILON * (magnitude(0.0) + magnitude(tau));
    (marginal(counts, tau) - base > rounding).then_some(1.0 / tau)
}

/// The leaf multipliers c_ie = (β_e + N_ie)/(β_e + B_ie) of each channel
/// (§4: the Gamma–Poisson mean under the frozen base law; B_ie the
/// exposure-weighted base intensity integral of the leaf, N_ie its counted
/// events), or 1 where the channel's strength is not identified
/// (`shared_strength`) or a point's counts were not recorded.
fn leaf_multipliers(leaves: &ConditionLeaves, law: &Parameters) -> Result<Vec<Vec<f64>>> {
    let channels = law.channels.len();
    let ones = vec![vec![1.0; channels]; leaves.leaves.len()];
    if leaves.leaves.iter().flat_map(|leaf| &leaf.points).any(|point| point.events.len() != channels) {
        return Ok(ones);
    }
    let mut counts = vec![vec![(0u64, 0.0f64); leaves.leaves.len()]; channels];
    for (index, leaf) in leaves.leaves.iter().enumerate() {
        for point in &leaf.points {
            let rates = intensities(law, &point.memory, &point.features)?;
            for channel in 0..channels {
                let entry = &mut counts[channel][index];
                entry.0 = entry.0.checked_add(point.events[channel]).ok_or("event count overflow")?;
                entry.1 += rates[channel] * point.weight;
            }
        }
    }
    let mut multipliers = ones;
    for (channel, counts) in counts.iter().enumerate() {
        // A leaf without base intensity on the channel has no exposure to
        // calibrate; events there contradict the base law (§4: repair the
        // base law, never a multiplier).
        if counts.iter().any(|&(n, exposure)| exposure == 0.0 && n > 0) {
            return Err("Unknown: events observed where the base intensity is zero".into());
        }
        let Some(beta) = shared_strength(counts) else { continue };
        for (index, &(n, exposure)) in counts.iter().enumerate() {
            if exposure > 0.0 {
                multipliers[index][channel] = (beta + n as f64) / (beta + exposure);
            }
        }
    }
    Ok(multipliers)
}

pub(crate) fn condition_rows(leaves: &ConditionLeaves, law: &Parameters, work: &mut dyn SolverWork) -> Result<Vec<ConditionRow>> {
    let channels = law.channels.len();
    let multipliers = leaf_multipliers(leaves, law)?;
    let mut rows = Vec::with_capacity(leaves.leaves.len());
    for (index, leaf) in leaves.leaves.iter().enumerate() {
        let total: f64 = leaf.points.iter().map(|point| point.weight).sum();
        if leaf.points.is_empty() || !(total > 0.0) {
            rows.push(ConditionRow::NoExposure);
            continue;
        }
        let mut channel_rates = vec![0.0; channels];
        let mut trades: Vec<TradeTransition> = Vec::new();
        let mut decay = std::collections::BTreeMap::<usize, f64>::new();
        for point in &leaf.points {
            let share = point.weight / total;
            let rates = intensities(law, &point.memory, &point.features)?;
            if leaves.project(&rates)? != index {
                return Err("condition point lies outside its leaf".into());
            }
            for (channel, &base) in rates.iter().enumerate() {
                let rate = base * multipliers[index][channel];
                channel_rates[channel] += share * rate;
                if rate == 0.0 {
                    continue;
                }
                for (offset, lower, upper, successor) in trade_pieces(leaves, law, point, channel, work)? {
                    let mass = law.channels[channel].marks.quantity_interval_mass(offset, lower, upper)?;
                    let flux = share * rate * mass;
                    match trades.iter_mut().find(|t| t.channel == channel && t.offset == offset && t.quantity == (lower, upper) && t.successor == successor) {
                        Some(existing) => existing.rate += flux,
                        None => trades.push(TradeTransition { channel, offset, quantity: (lower, upper), rate: flux, successor }),
                    }
                }
            }
            if let Some((seconds, successor)) = decay_exit(leaves, law, index, point)? {
                *decay.entry(successor).or_insert(0.0) += share / seconds;
            }
        }
        trades.sort_by(|a, b| (a.channel, a.offset, a.quantity.0, a.successor).cmp(&(b.channel, b.offset, b.quantity.0, b.successor)));
        rows.push(ConditionRow::Built { channel_rates, trades, decay: decay.into_iter().collect() });
    }
    Ok(rows)
}

/// Build the A6→A1 condition inputs from the model's parameter-bound
/// stay-time evidence. Missing or truncated exposure remains unavailable.
pub(crate) fn build_evidence_rows(
    law: &Parameters,
    evidence: &crate::control::model::ConditionalExposureEvidence,
    partition: &ConditionPartition,
    work: &mut dyn SolverWork,
) -> Result<(ConditionLeaves, Vec<ConditionRow>)> {
    let leaves = ConditionLeaves::from_evidence(law, evidence, partition)?;
    let rows = condition_rows(&leaves, law, work)?;
    Ok((leaves, rows))
}

impl ConditionLeaves {
    /// Split a leaf at `threshold` on channel `axis`; points move with
    /// their intensities, and both parts keep at least one point.
    pub(crate) fn split(&mut self, law: &Parameters, leaf: usize, axis: usize, threshold: f64) -> Result<usize> {
        let parent = self.leaves.get(leaf).ok_or("unknown condition leaf")?.clone();
        if axis >= parent.lower.len() || !threshold.is_finite()
            || !(parent.lower[axis] < threshold && threshold < parent.upper[axis])
        {
            return Err("invalid condition leaf split".into());
        }
        let mut lower = ConditionLeaf { points: Vec::new(), ..parent.clone() };
        lower.upper[axis] = threshold;
        let mut upper = ConditionLeaf { points: Vec::new(), ..parent.clone() };
        upper.lower[axis] = threshold;
        for point in parent.points {
            let rates = intensities(law, &point.memory, &point.features)?;
            if rates[axis] < threshold { lower.points.push(point) } else { upper.points.push(point) }
        }
        if lower.points.is_empty() || upper.points.is_empty() {
            return Err("condition split leaves a part without exposure".into());
        }
        self.leaves[leaf] = lower;
        self.leaves.push(upper);
        Ok(self.leaves.len() - 1)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkLaw};

    pub(crate) fn law(excitation: f64) -> Parameters {
        let marks = MarkLaw {
            bins: vec![MarkBin { lower: 1, upper: 2, offset: 0, probability: 0.6 }],
            tail_start: 3,
            tail_probability: 0.4,
            tail_success: 0.3,
            tail_offset: 0,
        };
        Parameters {
            beta: vec![2.0],
            excitation: vec![vec![vec![excitation]]],
            channels: vec![Channel { kind: EventKind::ConsumeBid, cap: 1.0, weights: vec![0.0], mark_scale: 4.0, marks }],
        }
    }

    fn point(h: f64, weight: f64) -> ConditionPoint {
        ConditionPoint { memory: vec![vec![h]], features: vec![1.0], weight, events: Vec::new() }
    }

    /// Baseline μ = sigmoid(0) = 0.5. Leaves split at λ = 1 and 2.
    fn leaves(law: &Parameters, points: Vec<ConditionPoint>) -> ConditionLeaves {
        let mut leaves = ConditionLeaves::coarse(1, points).unwrap();
        let upper = leaves.split(law, 0, 0, 1.0).unwrap();
        leaves.split(law, upper, 0, 2.0).unwrap();
        leaves
    }

    /// Trade mass sums to the channel rate (no tail mass dropped), each
    /// quantity's successor is the leaf of h + βg(q), and the tail pieces
    /// equal direct geometric sums.
    #[test]
    fn trade_transitions_keep_the_whole_mark_law() {
        let law = law(0.5);
        // λ = 0.5 + 0.5 h: h = 0.6 → 0.8 (leaf 0), h = 2.4 → 1.7 (leaf 1), h = 4 → 2.5 (leaf 2).
        let leaves = leaves(&law, vec![point(0.6, 1.0), point(2.4, 1.0), point(4.0, 1.0)]);
        let rows = condition_rows(&leaves, &law, &mut usize::MAX.clone()).unwrap();
        let ConditionRow::Built { channel_rates, trades, .. } = &rows[0] else { panic!() };
        assert!((channel_rates[0] - 0.8).abs() < 1e-15);
        let total: f64 = trades.iter().map(|t| t.rate).sum();
        assert!((total - 0.8).abs() < 1e-12, "{total}");
        // From h = 0.6, gain g(q) = q/(q+4), Δλ = 0.5·2·g = g: λ' = 0.8 + g.
        for t in trades {
            let lots = t.quantity.0;
            let g = lots as f64 / (lots as f64 + 4.0);
            let expected = leaves.project(&[0.8 + g]).unwrap();
            assert_eq!(t.successor, expected, "{t:?}");
        }
        // λ' = 0.8 + g crosses 1 at g = 0.2 (q > 1) and never reaches 2:
        // q = 1 stays in leaf 0, every q ≥ 2 goes to leaf 1, the tail in one piece.
        let tail: Vec<_> = trades.iter().filter(|t| t.quantity.1.is_none_or(|hi| hi > 2)).collect();
        assert_eq!(tail.len(), 1);
        assert!((tail[0].rate - 0.8 * 0.4).abs() < 1e-12);
        assert_eq!(tail[0].successor, leaves.project(&[1.5]).unwrap());
    }


    /// Decay exit time against λ(t) = μ + a h e^{−βt}: τ = ln(a h/(lower − μ))/β.
    #[test]
    fn decay_exits_at_the_closed_form_time() {
        let law = law(0.5);
        let leaves = leaves(&law, vec![point(0.6, 1.0), point(2.4, 1.0), point(4.0, 1.0)]);
        let rows = condition_rows(&leaves, &law, &mut usize::MAX.clone()).unwrap();
        let top = leaves.project(&[2.5]).unwrap();
        let ConditionRow::Built { decay, .. } = &rows[top] else { panic!() };
        let tau = (0.5f64 * 4.0 / (2.0 - 0.5)).ln() / 2.0;
        assert_eq!(decay.len(), 1);
        assert_eq!(decay[0].0, leaves.project(&[1.9]).unwrap());
        assert!((decay[0].1 - 1.0 / tau).abs() < 1e-9 / tau, "{} {}", decay[0].1, 1.0 / tau);
        // The lowest leaf holds its decay limit μ: no exit.
        let bottom = leaves.project(&[0.8]).unwrap();
        let ConditionRow::Built { decay, .. } = &rows[bottom] else { panic!() };
        assert!(decay.is_empty());
    }

    /// A published partition places each exposure point in the box of its
    /// intensities, round-trips through its boxes, and refuses a box
    /// without exposure; the observed-quantile split is the
    /// exposure-weighted median, and a split leaf yields the refined boxes.
    #[test]
    fn a_partition_places_the_exposure_and_splits_at_the_weighted_median() {
        use crate::control::model::{ConditionExposurePoint, ConditionalExposureEvidence, Watermark};
        let law = law(0.5);
        let mut evidence = ConditionalExposureEvidence::empty("cd".repeat(32), Watermark { sequence: 1, chain_sha256: "ab".repeat(32) });
        // λ = 0.5 + 0.5 h: 0.8 (3 s), 1.7 (1 s), 2.5 (1 s).
        for (h, seconds) in [(0.6, 3.0), (2.4, 1.0), (4.0, 1.0)] {
            evidence.points.push(ConditionExposurePoint { memory: vec![vec![h]], features: vec![1.0], seconds, events: Vec::new() });
        }
        evidence.covered_seconds = 5.0;
        let coarse = ConditionPartition::coarse(1);
        let leaves = ConditionLeaves::from_evidence(&law, &evidence, &coarse).unwrap();
        assert_eq!(leaves.partition(), coarse);
        assert_eq!(leaves.leaves[0].points.len(), 3);
        // Weighted median of {0.8×3, 1.7, 2.5} is 0.8, the smallest: the
        // split goes at the next value so both parts keep exposure.
        let splits = leaves.quantile_splits(&law).unwrap();
        assert_eq!(splits.len(), 1);
        assert_eq!((splits[0].0, splits[0].1), (0, 0));
        assert!((splits[0].2 - 1.7).abs() < 1e-12);
        let mut split = leaves.clone();
        split.split(&law, 0, 0, splits[0].2).unwrap();
        let refined = split.partition();
        assert_eq!(refined.boxes.len(), 2);
        let again = ConditionLeaves::from_evidence(&law, &evidence, &refined).unwrap();
        assert_eq!(again.leaves.iter().map(|leaf| leaf.points.len()).collect::<Vec<_>>(), vec![1, 2]);
        let serialized: ConditionPartition = serde_json::from_str(&serde_json::to_string(&refined).unwrap()).unwrap();
        assert_eq!(serialized, refined);
        // A box no point lies in is refused.
        let mut empty = refined.clone();
        empty.boxes[1].lower[0] = Some(3.0);
        empty.boxes.push(ConditionBox { lower: vec![Some(1.7)], upper: vec![Some(3.0)] });
        assert!(ConditionLeaves::from_evidence(&law, &evidence, &empty).is_err());
    }

    /// Counts no more dispersed than Poisson keep the base law; dispersed
    /// counts give the marginal-likelihood strength (its score vanishes
    /// there) and each leaf's posterior mean (β + N)/(β + B); a chain with
    /// unrecorded counts keeps the base law, and the multiplier scales the
    /// leaf's trade rates.
    #[test]
    fn leaf_multipliers_follow_the_marginal_likelihood_strength() {
        assert_eq!(shared_strength(&[(19, 20.0), (21, 20.0)]), None);
        assert_eq!(shared_strength(&[(5, 20.0)]), None);
        let counts = [(2, 20.0), (40, 20.0), (18, 20.0)];
        let beta = shared_strength(&counts).unwrap();
        // The score in u = ln τ vanishes at the maximum.
        let u = (1.0 / beta).ln();
        let h = 1e-4;
        let slope = (marginal(&counts, (u + h).exp()) - marginal(&counts, (u - h).exp())) / (2.0 * h);
        assert!(slope.abs() < 1e-5, "{slope} at β = {beta}");
        assert!(marginal(&counts, 1.0 / beta) > marginal(&counts, 0.0));
        // Three leaves on λ = 0.5 + 0.5 h.
        let law_excited = law(0.5);
        let mut leaves = leaves(&law_excited, vec![point(0.6, 40.0), point(2.4, 40.0), point(4.0, 40.0)]);
        let rows_public = condition_rows(&leaves, &law_excited, &mut usize::MAX.clone()).unwrap();
        // λ = 0.8, 1.7, 2.5 over 40 s: B = 32, 68, 100; N = 4, 120, 100.
        for (leaf, n) in leaves.leaves.iter_mut().zip([4u64, 120, 100]) {
            leaf.points[0].events = vec![n];
        }
        let multipliers = leaf_multipliers(&leaves, &law_excited).unwrap();
        let beta = shared_strength(&[(4, 32.0), (120, 68.0), (100, 100.0)]).unwrap();
        for ((row, n), b) in multipliers.iter().zip([4.0, 120.0, 100.0]).zip([32.0, 68.0, 100.0]) {
            assert!((row[0] - (beta + n) / (beta + b)).abs() < 1e-12);
        }
        assert!(multipliers[0][0] < 1.0 && multipliers[1][0] > 1.0);
        let rows = condition_rows(&leaves, &law_excited, &mut usize::MAX.clone()).unwrap();
        for ((row, public), c) in rows.iter().zip(&rows_public).zip(&multipliers) {
            let (ConditionRow::Built { channel_rates, trades, decay }, ConditionRow::Built { channel_rates: base, trades: base_trades, decay: base_decay }) = (row, public)
            else { panic!() };
            assert!((channel_rates[0] - c[0] * base[0]).abs() < 1e-12);
            assert!(trades.iter().zip(base_trades).all(|(t, u)| (t.rate - c[0] * u.rate).abs() < 1e-12 && t.successor == u.successor));
            assert_eq!(decay, base_decay);
        }
        // One point without counts: the base law.
        leaves.leaves[2].points[0].events.clear();
        assert!(leaf_multipliers(&leaves, &law_excited).unwrap().iter().all(|row| row == &vec![1.0]));
    }

    #[test]
    fn a_leaf_without_exposure_has_no_row() {
        let law = law(0.5);
        let mut leaves = leaves(&law, vec![point(0.6, 1.0), point(2.4, 1.0), point(4.0, 1.0)]);
        leaves.leaves[1].points.clear();
        let rows = condition_rows(&leaves, &law, &mut usize::MAX.clone()).unwrap();
        assert_eq!(rows[1], ConditionRow::NoExposure);
    }
}
