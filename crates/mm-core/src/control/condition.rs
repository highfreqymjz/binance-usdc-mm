//! Public market condition chain (final design §3, §4.2; #409 A6 input to
//! the A1 joint generator).
//!
//! The Hawkes memory h (channel × decay basis, 1/s) and the baseline
//! covariates of the installed market law form the public condition. It
//! is not a Cartesian axis: real observed stays (memory at the stay's start,
//! covariates, length, the events that ended it) are grouped into leaves,
//! half-open boxes over the channel intensities λ_e(z) = μ_e(x) + Σ a_ejk h_jk.
//! Between events the memory decays deterministically, so a stay can leave
//! its starting leaf: each stay is cut at the closed-form decay exit times
//! into segments, one per leaf it passes through (§4.2: ω_z is the stay in
//! the leaf). A segment z carries its length ω_z, its exact base compensator
//! B_e(z) = ∫ λ⁰_e ds over it (`calibration::exposure_integral`), and the
//! stay's events only if it is the stay's last segment (where they
//! happened). Every leaf row is the stay-weighted mean of its segments:
//!
//! * a trade on channel e with total quantity q and offset o at the
//!   segment's mean calibrated intensity c_e B_e(z)/ω_z times P(q, o) (so
//!   the leaf's channel rate is c_e Σ_z B_e(z)/W, the condition flow): the
//!   memory at the segment's start jumps to h + β g(q) on row e (the
//!   declared quadrature point of the successor) and the successor is
//!   projected onto the leaf holding its intensities. Finite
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

/// One observed stay: memory at its start, covariates, length, and the
/// events per channel that ended it (empty when not recorded).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ConditionStay {
    pub memory: Vec<Vec<f64>>,
    pub features: Vec<f64>,
    pub seconds: f64,
    pub events: Vec<u64>,
}

/// One segment of a stay inside one leaf (module doc).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ConditionPoint {
    /// Memory at the segment's start.
    pub memory: Vec<Vec<f64>>,
    pub features: Vec<f64>,
    /// ω_z: seconds spent in the leaf.
    pub weight: f64,
    /// Events per channel that ended the stay, on its last segment; zeros
    /// on the others; empty when the stay's counts were not recorded.
    pub events: Vec<u64>,
    /// B_e(z) = ∫ λ⁰_e ds over the segment, per channel.
    pub exposure: Vec<f64>,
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
    /// The stays the leaves' segments are cut from.
    pub stays: Vec<ConditionStay>,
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
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        if !evidence.complete || evidence.points.is_empty() || evidence.covered_seconds <= 0.0 {
            return Err("Unknown: conditional Hawkes exposure is absent or resource-truncated".into());
        }
        partition.validate(law.channels.len())?;
        crate::control::inventory::reserve_solver_items::<ConditionStay>(work, evidence.points.len())?;
        let mut leaves = Self {
            leaves: partition.boxes.iter().map(|leaf| ConditionLeaf {
                lower: leaf.lower.iter().map(|bound| bound.unwrap_or(f64::NEG_INFINITY)).collect(),
                upper: leaf.upper.iter().map(|bound| bound.unwrap_or(f64::INFINITY)).collect(),
                points: Vec::new(),
            }).collect(),
            stays: evidence.points.iter().map(|point| ConditionStay {
                memory: point.memory.clone(), features: point.features.clone(), seconds: point.seconds,
                events: point.events.clone(),
            }).collect(),
        };
        leaves.segment(law, work)?;
        if leaves.leaves.iter().any(|leaf| leaf.points.is_empty()) {
            return Err("condition partition has a leaf without exposure".into());
        }
        Ok(leaves)
    }

    /// Cut every stay into its segments in the current leaves (module
    /// doc), replacing the leaves' points. Each segment is charged its
    /// exit search and compensator and its storage reserved first.
    pub(crate) fn segment(&mut self, law: &Parameters, work: &mut dyn SolverWork) -> Result<()> {
        let channels = law.channels.len();
        for leaf in &mut self.leaves {
            leaf.points.clear();
        }
        for stay in &self.stays {
            if !(stay.seconds.is_finite() && stay.seconds > 0.0) {
                return Err("condition stay length must be positive".into());
            }
            if !stay.events.is_empty() && stay.events.len() != channels {
                return Err("condition stay events have the wrong channel count".into());
            }
            let mut memory = stay.memory.clone();
            let mut left = stay.seconds;
            loop {
                // One projection, the exit search (a doubling and a
                // bisection to the rounding of the time, at most the
                // exponent and mantissa widths), one compensator.
                work.charge(self.leaves.len().saturating_add(2 * (f64::MANTISSA_DIGITS as usize + 11)).saturating_mul(channels.max(1)))?;
                crate::control::inventory::reserve_solver_buffers(work, &[
                    (1, std::mem::size_of::<ConditionPoint>()),
                    (stay.memory.iter().map(Vec::len).sum::<usize>() + stay.features.len() + 2 * channels, std::mem::size_of::<f64>()),
                ])?;
                let leaf = self.project(&intensities(law, &memory, &stay.features)?)?;
                let exit = decay_exit(self, law, leaf, &memory, &stay.features)?.map(|(seconds, _)| seconds);
                let last = exit.is_none_or(|seconds| seconds >= left);
                let length = if last { left } else { exit.expect("not last") };
                let exposure = crate::joint::calibration::exposure_integral(law, &memory, &stay.features, length)?;
                if exposure.len() != channels {
                    return Err("base compensator has the wrong channel count".into());
                }
                let events = if stay.events.is_empty() {
                    Vec::new()
                } else if last {
                    stay.events.clone()
                } else {
                    vec![0; channels]
                };
                self.leaves[leaf].points.push(ConditionPoint {
                    memory: memory.clone(), features: stay.features.clone(), weight: length, events, exposure,
                });
                if last {
                    break;
                }
                memory = decayed(law, &memory, length);
                left -= length;
            }
        }
        Ok(())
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
    /// 切分"): for each leaf and channel axis, every observed intensity of
    /// its segments that leaves exposure on both sides (a split at t puts
    /// λ < t below). The stay of the smaller child, min(below, total −
    /// below), is the key: a proxy for what the split can learn from both
    /// sides (it estimates no improvement and divides by no cost). Within
    /// one (leaf, axis) the candidates are ranked by it; across them the
    /// order rotates — every (leaf, axis)'s best first (by key), then every
    /// second best, and so on — so near-duplicate thresholds next to one
    /// median do not take the budget before the other axes' best. A large
    /// leaf's balanced split comes before a small leaf's (a relative balance
    /// |below/total − ½| alone would put a balanced split of a tiny leaf
    /// first). (leaf, axis, threshold).
    pub(crate) fn quantile_splits(&self, law: &Parameters, work: &mut dyn SolverWork) -> Result<Vec<(usize, usize, f64)>> {
        // Per (leaf, axis): its candidates (threshold, key), best first.
        let mut groups: Vec<Vec<(usize, usize, f64, f64)>> = Vec::new();
        let mut count = 0usize;
        for (index, leaf) in self.leaves.iter().enumerate() {
            work.charge(leaf.points.len().saturating_mul(law.channels.len().max(1)))?;
            let rates = leaf.points.iter()
                .map(|point| Ok((intensities(law, &point.memory, &point.features)?, point.weight)))
                .collect::<Result<Vec<_>>>()?;
            let total: f64 = rates.iter().map(|(_, weight)| weight).sum();
            for axis in 0..leaf.lower.len() {
                let points = rates.len().max(1);
                work.charge(points.saturating_mul(points.ilog2() as usize + 1))?;
                crate::control::inventory::reserve_solver_items::<(f64, f64)>(work, rates.len())?;
                let mut values: Vec<(f64, f64)> = rates.iter().map(|(rate, weight)| (rate[axis], *weight)).collect();
                values.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mut below = 0.0;
                let mut group = Vec::new();
                for pair in values.windows(2) {
                    below += pair[0].1;
                    let threshold = pair[1].0;
                    if pair[0].0 < threshold && leaf.lower[axis] < threshold && threshold < leaf.upper[axis] {
                        count = count.checked_add(1).ok_or("split candidate count overflow")?;
                        crate::control::inventory::reserve_solver_items::<(usize, usize, f64, f64)>(work, count)?;
                        group.push((index, axis, threshold, below.min(total - below)));
                    }
                }
                if !group.is_empty() {
                    group.sort_by(|a, b| b.3.total_cmp(&a.3));
                    groups.push(group);
                }
            }
        }
        let mut order = Vec::with_capacity(count);
        let mut rank = 0;
        loop {
            let mut layer: Vec<(usize, usize, f64, f64)> = groups.iter().filter_map(|group| group.get(rank).copied()).collect();
            if layer.is_empty() {
                break;
            }
            work.charge(layer.len().saturating_mul(layer.len().ilog2() as usize + 1))?;
            layer.sort_by(|a, b| b.3.total_cmp(&a.3));
            order.extend(layer.into_iter().map(|(leaf, axis, threshold, _)| (leaf, axis, threshold)));
            rank += 1;
        }
        Ok(order)
    }

    /// The partition after splitting `leaf` at `threshold` on `axis`: only
    /// the boxes, for a caller whose solve cuts the stays itself (each
    /// candidate is cut once, by the solve). The new boundary must lie
    /// strictly inside the leaf's box.
    pub(crate) fn split_partition(&self, leaf: usize, axis: usize, threshold: f64) -> Result<ConditionPartition> {
        let parent = self.leaves.get(leaf).ok_or("unknown condition leaf")?;
        if axis >= parent.lower.len() || !threshold.is_finite()
            || !(parent.lower[axis] < threshold && threshold < parent.upper[axis])
        {
            return Err("invalid condition leaf split".into());
        }
        let mut partition = self.partition();
        let mut upper = partition.boxes[leaf].clone();
        partition.boxes[leaf].upper[axis] = Some(threshold);
        upper.lower[axis] = Some(threshold);
        partition.boxes.push(upper);
        Ok(partition)
    }

    /// The same stays cut into another partition's boxes (test support: a
    /// solve stand-in that refines without the evidence).
    #[cfg(test)]
    pub(crate) fn with_partition(&self, law: &Parameters, partition: &ConditionPartition, work: &mut dyn SolverWork) -> Result<Self> {
        partition.validate(law.channels.len())?;
        let mut leaves = Self {
            leaves: partition.boxes.iter().map(|leaf| ConditionLeaf {
                lower: leaf.lower.iter().map(|bound| bound.unwrap_or(f64::NEG_INFINITY)).collect(),
                upper: leaf.upper.iter().map(|bound| bound.unwrap_or(f64::INFINITY)).collect(),
                points: Vec::new(),
            }).collect(),
            stays: self.stays.clone(),
        };
        leaves.segment(law, work)?;
        Ok(leaves)
    }

    /// One coarse leaf covering every intensity.
    #[cfg(test)]
    pub(crate) fn coarse(law: &Parameters, stays: Vec<ConditionStay>) -> Result<Self> {
        let channels = law.channels.len();
        let mut leaves = Self {
            leaves: vec![ConditionLeaf { lower: vec![f64::NEG_INFINITY; channels], upper: vec![f64::INFINITY; channels], points: Vec::new() }],
            stays,
        };
        leaves.segment(law, &mut usize::MAX.clone())?;
        Ok(leaves)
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
fn decay_exit(
    leaves: &ConditionLeaves, law: &Parameters, leaf: usize, memory: &[Vec<f64>], features: &[f64],
) -> Result<Option<(f64, usize)>> {
    let box_ = &leaves.leaves[leaf];
    let limit = intensities(law, &decayed(law, memory, f64::INFINITY), features)?;
    if box_.contains(&limit) {
        return Ok(None);
    }
    let outside = |seconds: f64| -> Result<bool> {
        Ok(!box_.contains(&intensities(law, &decayed(law, memory, seconds), features)?))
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
    let successor = leaves.project(&intensities(law, &decayed(law, memory, high), features)?)?;
    Ok(Some((high, successor)))
}

/// The leaf multipliers c_ie = (s_e + N_ie)/(s_e + B_ie) of each channel
/// (§3 "公共条件基础", §4: the Gamma–Poisson mean of the multiplier of the
/// frozen base law, with the shared strength s_e of the channel's leaves,
/// `calibration::shared_strength`). B_ie is the exact base compensator of
/// the leaf's segments, N_ie the events that ended stays in it. The prior
/// mean is 1, the frozen base law. That law was fitted to the same public
/// stream, so these events already shaped it: the multiplier calibrates the
/// dispersion between leaves around a global law that used the same data,
/// a declared reuse (empirical Bayes), not an independent prior. 1 where
/// the strength is not identified or a stay's counts were not recorded.
fn leaf_multipliers(leaves: &ConditionLeaves, law: &Parameters) -> Result<Vec<Vec<f64>>> {
    let channels = law.channels.len();
    let ones = vec![vec![1.0; channels]; leaves.leaves.len()];
    if leaves.leaves.iter().flat_map(|leaf| &leaf.points).any(|point| point.events.len() != channels) {
        return Ok(ones);
    }
    let mut counts = vec![vec![(0u64, 0.0f64, 1.0f64); leaves.leaves.len()]; channels];
    for (index, leaf) in leaves.leaves.iter().enumerate() {
        for point in &leaf.points {
            let exposure = &point.exposure;
            if exposure.len() != channels {
                return Err("base compensator has the wrong channel count".into());
            }
            for channel in 0..channels {
                let entry = &mut counts[channel][index];
                entry.0 = entry.0.checked_add(point.events[channel]).ok_or("event count overflow")?;
                entry.1 += exposure[channel];
            }
        }
    }
    let mut multipliers = ones;
    for (channel, counts) in counts.iter().enumerate() {
        // A leaf without base intensity on the channel has no exposure to
        // calibrate; events there contradict the base law (§3: repair the
        // base law, never a multiplier).
        if counts.iter().any(|&(n, exposure, _)| exposure == 0.0 && n > 0) {
            return Err("Unknown: events observed where the base intensity is zero".into());
        }
        let Some(strength) = crate::joint::calibration::shared_strength(counts) else { continue };
        for (index, &(n, exposure, mean)) in counts.iter().enumerate() {
            if exposure > 0.0 {
                multipliers[index][channel] = (strength * mean + n as f64) / (strength + exposure);
            }
        }
    }
    Ok(multipliers)
}

/// The aggregated rows of every leaf (module doc): channel rates
/// c_e Σ_z B_e(z)/W, trade flux by segment, decay exits.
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
            if leaves.project(&rates)? != index || point.exposure.len() != channels {
                return Err("condition point lies outside its leaf".into());
            }
            for channel in 0..channels {
                // The segment's mean calibrated intensity c B(z)/ω_z.
                let rate = multipliers[index][channel] * point.exposure[channel] / point.weight;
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
            if let Some((seconds, successor)) = decay_exit(leaves, law, index, &point.memory, &point.features)? {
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
    let leaves = ConditionLeaves::from_evidence(law, evidence, partition, work)?;
    let rows = condition_rows(&leaves, law, work)?;
    Ok((leaves, rows))
}

#[cfg(test)]
impl ConditionLeaves {
    /// Split a leaf at `threshold` on channel `axis`; every stay is cut
    /// again at the new boundary, and both parts keep at least one segment.
    /// Test support: production refinement passes `split_partition` to the
    /// solve, which cuts the stays once.
    pub(crate) fn split(&mut self, law: &Parameters, leaf: usize, axis: usize, threshold: f64, work: &mut dyn SolverWork) -> Result<usize> {
        let parent = self.leaves.get(leaf).ok_or("unknown condition leaf")?.clone();
        if axis >= parent.lower.len() || !threshold.is_finite()
            || !(parent.lower[axis] < threshold && threshold < parent.upper[axis])
        {
            return Err("invalid condition leaf split".into());
        }
        let mut lower = ConditionLeaf { points: Vec::new(), ..parent.clone() };
        lower.upper[axis] = threshold;
        let mut upper = ConditionLeaf { points: Vec::new(), ..parent };
        upper.lower[axis] = threshold;
        self.leaves[leaf] = lower;
        self.leaves.push(upper);
        // Segments are cut at the new boundary too.
        self.segment(law, work)?;
        let upper = self.leaves.len() - 1;
        if self.leaves[leaf].points.is_empty() || self.leaves[upper].points.is_empty() {
            return Err("condition split leaves a part without exposure".into());
        }
        Ok(upper)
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
            tail_offset: 0, fit_events: 2.0, fit_tail_events: 1.0,
        };
        Parameters {
            beta: vec![2.0],
            excitation: vec![vec![vec![excitation]]],
            channels: vec![Channel { kind: EventKind::ConsumeBid, cap: 1.0, weights: crate::control::model::MarketFeature::test_weights(), mark_scale: 4.0, marks }],
        }
    }

    fn point(h: f64, seconds: f64) -> ConditionStay {
        ConditionStay { memory: vec![vec![h]], features: crate::control::model::MarketFeature::test_values(), seconds, events: Vec::new() }
    }

    /// Baseline μ = sigmoid(0) = 0.5. Leaves split at λ = 1 and 2.
    fn leaves(law: &Parameters, stays: Vec<ConditionStay>) -> ConditionLeaves {
        let mut leaves = ConditionLeaves::coarse(law, stays).unwrap();
        let upper = leaves.split(law, 0, 0, 1.0, &mut usize::MAX.clone()).unwrap();
        leaves.split(law, upper, 0, 2.0, &mut usize::MAX.clone()).unwrap();
        leaves
    }

    /// Trade mass sums to the channel rate (no tail mass dropped), each
    /// quantity's successor is the leaf of h + βg(q), and the tail pieces
    /// equal direct geometric sums.
    #[test]
    fn trade_transitions_keep_the_whole_mark_law() {
        let law = law(0.5);
        // λ = 0.5 + 0.5 h: h = 0.6 → 0.8 (leaf 0), h = 2.4 → 1.7 (leaf 1), h = 4 → 2.5 (leaf 2).
        // Stays of 1 ms decay inside their leaves: one segment each.
        let leaves = leaves(&law, vec![point(0.6, 1e-3), point(2.4, 1e-3), point(4.0, 1e-3)]);
        assert!(leaves.leaves.iter().all(|leaf| leaf.points.len() == 1));
        let rows = condition_rows(&leaves, &law, &mut usize::MAX.clone()).unwrap();
        let ConditionRow::Built { channel_rates, trades, .. } = &rows[0] else { panic!() };
        // The leaf's rate is the condition flow B/ω, just below λ⁰(start) = 0.8.
        let mean = crate::joint::calibration::exposure_integral(&law, &[vec![0.6]], &crate::control::model::MarketFeature::test_values(), 1e-3).unwrap()[0] / 1e-3;
        assert!(mean < 0.8 && mean > 0.799);
        assert!((channel_rates[0] - mean).abs() < 1e-15);
        let total: f64 = trades.iter().map(|t| t.rate).sum();
        assert!((total - mean).abs() < 1e-12, "{total}");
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
        assert!((tail[0].rate - mean * 0.4).abs() < 1e-12);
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
            evidence.points.push(ConditionExposurePoint { memory: vec![vec![h]], features: crate::control::model::MarketFeature::test_values(), seconds, events: Vec::new() });
        }
        evidence.covered_seconds = 5.0;
        let coarse = ConditionPartition::coarse(1);
        let leaves = ConditionLeaves::from_evidence(&law, &evidence, &coarse, &mut usize::MAX.clone()).unwrap();
        assert_eq!(leaves.partition(), coarse);
        assert_eq!(leaves.leaves[0].points.len(), 3);
        // Every observed intensity above the smallest is a candidate (1.7
        // and 2.5); 1.7 leaves 2 s on its smaller side, 2.5 only 1 s.
        let splits = leaves.quantile_splits(&law, &mut usize::MAX.clone()).unwrap();
        assert_eq!(splits.len(), 2);
        assert_eq!((splits[0].0, splits[0].1), (0, 0));
        assert!((splits[0].2 - 1.7).abs() < 1e-12);
        assert!((splits[1].2 - 2.5).abs() < 1e-12);
        let mut split = leaves.clone();
        split.split(&law, 0, 0, splits[0].2, &mut usize::MAX.clone()).unwrap();
        let refined = split.partition();
        assert_eq!(refined.boxes.len(), 2);
        let again = ConditionLeaves::from_evidence(&law, &evidence, &refined, &mut usize::MAX.clone()).unwrap();
        // The stays above 1.7 decay below it within their second: each is
        // cut, its first segment above and the rest below.
        assert_eq!(again.leaves.iter().map(|leaf| leaf.points.len()).collect::<Vec<_>>(), vec![3, 2]);
        let total: f64 = again.leaves.iter().flat_map(|leaf| &leaf.points).map(|point| point.weight).sum();
        assert!((total - 5.0).abs() < 1e-12);
        let serialized: ConditionPartition = serde_json::from_str(&serde_json::to_string(&refined).unwrap()).unwrap();
        assert_eq!(serialized, refined);
        // A box no point lies in is refused.
        let mut empty = refined.clone();
        empty.boxes[1].lower[0] = Some(3.0);
        empty.boxes.push(ConditionBox { lower: vec![Some(1.7)], upper: vec![Some(3.0)] });
        assert!(ConditionLeaves::from_evidence(&law, &evidence, &empty, &mut usize::MAX.clone()).is_err());
    }

    /// Stays are cut at their decay exits (§4.2 stay in the leaf): the
    /// 40 s stay from h = 4 (λ⁰ = 2.5) spends τ = ln(2/1.5)/2 in the top
    /// leaf, ln 2/2 in the middle one and the rest in the bottom one, where
    /// its events happened; the segments' compensators add up to the whole
    /// stay's. Each leaf's multiplier is (s + N)/(s + B) over its segments
    /// (1 when the strength is not identified), and its channel rate is the
    /// condition flow c B/W, so the rate times the leaf's stay is c B — the
    /// events the data put there under a weak prior, not c λ⁰(start) W.
    #[test]
    fn stays_are_cut_at_decay_exits_and_rates_follow_the_compensator() {
        let law_excited = law(0.5);
        let mut stays = vec![point(0.6, 40.0), point(2.4, 40.0), point(4.0, 40.0)];
        for (stay, n) in stays.iter_mut().zip([4u64, 120, 100]) {
            stay.events = vec![n];
        }
        let leaves = leaves(&law_excited, stays.clone());
        let (bottom, middle, top) = (
            leaves.project(&[0.8]).unwrap(), leaves.project(&[1.5]).unwrap(), leaves.project(&[2.5]).unwrap(),
        );
        let top_stay: Vec<f64> = leaves.leaves[top].points.iter().map(|point| point.weight).collect();
        assert_eq!(top_stay.len(), 1);
        assert!((top_stay[0] - (2.0f64 / 1.5).ln() / 2.0).abs() < 1e-12, "{top_stay:?}");
        // Every event happened in the bottom leaf, where every stay ends.
        let events = |leaf: usize| -> u64 { leaves.leaves[leaf].points.iter().map(|point| point.events[0]).sum() };
        assert_eq!((events(bottom), events(middle), events(top)), (224, 0, 0));
        for stay in &stays {
            let whole = crate::joint::calibration::exposure_integral(&law_excited, &stay.memory, &stay.features, stay.seconds).unwrap()[0];
            let start = stay.memory[0][0];
            assert!(whole > 20.0 && whole < (0.5 + 0.5 * start) * 40.0);
        }
        let total_b: f64 = leaves.leaves.iter().flat_map(|leaf| &leaf.points).map(|point| point.exposure[0]).sum();
        let whole_b: f64 = stays.iter().map(|stay| {
            crate::joint::calibration::exposure_integral(&law_excited, &stay.memory, &stay.features, stay.seconds).unwrap()[0]
        }).sum();
        assert!((total_b - whole_b).abs() < 1e-9 * whole_b, "{total_b} {whole_b}");
        let multipliers = leaf_multipliers(&leaves, &law_excited).unwrap();
        let sums: Vec<(u64, f64, f64)> = leaves.leaves.iter().map(|leaf| (
            leaf.points.iter().map(|point| point.events[0]).sum::<u64>(),
            leaf.points.iter().map(|point| point.exposure[0]).sum::<f64>(),
            leaf.points.iter().map(|point| point.weight).sum::<f64>(),
        )).collect();
        let siblings: Vec<(u64, f64, f64)> = sums.iter().map(|&(n, b, _)| (n, b, 1.0)).collect();
        let strength = crate::joint::calibration::shared_strength(&siblings);
        let rows = condition_rows(&leaves, &law_excited, &mut usize::MAX.clone()).unwrap();
        for ((row, &(n, b, w)), c) in rows.iter().zip(&sums).zip(&multipliers) {
            let expected = strength.map_or(1.0, |s| (s + n as f64) / (s + b));
            assert!((c[0] - expected).abs() < 1e-12);
            let ConditionRow::Built { channel_rates, trades, .. } = row else { panic!() };
            assert!((channel_rates[0] * w - c[0] * b).abs() < 1e-9 * (c[0] * b).max(1.0), "{} {}", channel_rates[0] * w, c[0] * b);
            let flux: f64 = trades.iter().map(|t| t.rate).sum();
            assert!((flux - channel_rates[0]).abs() < 1e-9 * channel_rates[0].max(1.0));
        }
        // A stay without counts: the base law.
        let mut unrecorded = stays;
        unrecorded[2].events.clear();
        let leaves = self::leaves(&law_excited, unrecorded);
        assert!(leaf_multipliers(&leaves, &law_excited).unwrap().iter().all(|row| row == &vec![1.0]));
    }

    /// Candidates rotate across (leaf, axis): a large top leaf (two
    /// thresholds of key 10 ms) and a small bottom leaf (four thresholds of
    /// keys 2, 2, 1, 1 ms) interleave — each leaf's best, then each one's
    /// second — instead of the large leaf's near-duplicates first. A
    /// candidate's partition equals the boxes of the full split.
    #[test]
    fn split_candidates_rotate_across_leaf_axes() {
        let law = law(0.5);
        // λ = 0.5 + 0.5 h: bottom 0.55 … 0.75 (1 ms each), top 1.1, 1.3, 1.5 (10 ms each).
        let mut stays: Vec<ConditionStay> = [0.1, 0.2, 0.3, 0.4, 0.5].into_iter().map(|h| point(h, 1e-3)).collect();
        stays.extend([1.2, 1.6, 2.0].into_iter().map(|h| point(h, 1e-2)));
        let mut leaves = ConditionLeaves::coarse(&law, stays).unwrap();
        leaves.split(&law, 0, 0, 1.0, &mut usize::MAX.clone()).unwrap();
        let candidates = leaves.quantile_splits(&law, &mut usize::MAX.clone()).unwrap();
        let order: Vec<usize> = candidates.iter().map(|(leaf, _, _)| *leaf).collect();
        assert_eq!(order, vec![1, 0, 1, 0, 0, 0]);
        let (leaf, axis, threshold) = candidates[0];
        let mut full = leaves.clone();
        full.split(&law, leaf, axis, threshold, &mut usize::MAX.clone()).unwrap();
        assert_eq!(leaves.split_partition(leaf, axis, threshold).unwrap(), full.partition());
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
