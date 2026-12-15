//! Public market condition chain (final design §3, §4.2; #409 the learner input to
//! the generator joint generator).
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
//! * deterministic crossing times are calendar evidence, never
//!   exponential event intensities. A stationary release merges cells
//!   when it cannot preserve the projected flow until its cutoff.
//!
//! A leaf without exposure points has no row: nothing is invented for a
//! condition the Trader never observed.

pub(crate) mod projection;

use super::inventory::SolverWork;
use crate::Result;
use crate::joint::hawkes::Parameters;

use super::model::ConditionExposurePoint as ConditionStay;

/// One segment of a stay inside one leaf (module doc).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ConditionPoint {
    /// Memory at the segment's start.
    pub memory: Vec<Vec<f64>>,
    pub features: Vec<f64>,
    /// ω_z: seconds spent in the leaf.
    pub weight: f64,
    /// Events per channel that ended the stay, on its last segment; zeros
    /// on the others. The vector covers every channel.
    pub events: Vec<u64>,
    /// B_e(z) = ∫ λ⁰_e ds over the segment, per channel.
    pub exposure: Vec<f64>,
    /// Exit of the uninterrupted decay path, including beyond this stay.
    decay: Option<(f64, usize)>,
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
        /// Earliest deterministic crossing in seconds per destination.
        decay: Vec<(usize, f64)>,
    },
    /// No observed exposure in the leaf.
    NoExposure,
}

impl ConditionRow {
    /// Absolute difference in first-packet survival at a fixed horizon,
    /// holding covariates constant until the packet. This compares the
    /// continuous base law with the calibrated, projected row. It does
    /// not bound cash after a jump or replace moment certification.
    pub(crate) fn survival_gap(
        &self, law: &Parameters, h: &[Vec<f64>], x: &[f64], seconds: f64,
    ) -> Option<f64> {
        let Self::Built { channel_rates, .. } = self else { return None };
        if channel_rates.len() != law.channels.len() || !seconds.is_finite() || seconds <= 0. {
            return None;
        }
        let exact = crate::joint::calibration::exposure_integral(law, h, x, seconds)
            .ok()?.into_iter().sum::<f64>();
        let frozen = channel_rates.iter().sum::<f64>() * seconds;
        if !(exact.is_finite() && frozen.is_finite() && exact >= 0. && frozen >= 0.) {
            return None;
        }
        // exp(-min) * (1 - exp(-distance)), stable near equal rates.
        let distance = (exact - frozen).abs();
        Some((-exact.min(frozen)).exp() * (-distance).exp_m1().abs())
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ConditionLeaves {
    pub leaves: Vec<ConditionLeaf>,
    /// The stays the leaves' segments are cut from.
    pub stays: std::sync::Arc<Vec<ConditionStay>>,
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

    pub(crate) fn unconditional(&self, channels: usize) -> bool {
        matches!(self.boxes.as_slice(), [leaf] if leaf.lower.len() == channels
            && leaf.upper.len() == channels && leaf.lower.iter().chain(&leaf.upper).all(Option::is_none))
    }

    pub(crate) fn project_cut(
        &self, law: &Parameters, h: &[Vec<f64>], features: Option<&[f64]>,
    ) -> Result<usize> {
        if self.unconditional(law.channels.len()) { return Ok(0); }
        let x = features.ok_or("Unknown: own display does not identify a condition leaf")?;
        self.project(&intensities(law, h, x)?)
    }

    /// Projection at both ends suffices: every coordinate is monotone
    /// during uninterrupted decay and each box is convex in that order.
    pub(crate) fn projection_risks(
        &self, law: &Parameters, h: &[Vec<f64>], x: &[f64], seconds: f64,
    ) -> Result<(bool, bool)> {
        use super::interval::Interval;
        if self.boxes.len() == 1 { return Ok((false, false)); }
        let rates = intensities(law, h, x)?;
        let start = self.project(&rates)?;
        let crosses = start != self.project(&intensities(law, &decayed(law, h, seconds), x)?)?;
        let Some(&(k, _)) = law.packet_sizes.last().filter(|p| p.0 > 1) else {
            return Ok((crosses, false));
        };
        // One compound arrival drawn at a quadrature point can add at
        // most K max_j sum_r A_ijr beta_r to coordinate i. If the box
        // contains this corner, every order-free joint successor projects
        // to that same cell. Otherwise recompute on an aggregate cell.
        for ((row, &rate), upper) in law.excitation.iter().zip(&rates).zip(&self.boxes[start].upper) {
            let Some(upper) = upper else { continue };
            let mut peak = 0_f64;
            for source in row {
                let mut gain = Interval::point(0.);
                for (&a, &beta) in source.iter().zip(&law.beta) {
                    gain = gain.add(Interval::point(a).scale(beta)?)?;
                }
                peak = peak.max(gain.upper);
            }
            if Interval::point(rate).add(Interval::from_integer(k.into()).scale(peak)?)?.upper >= *upper {
                return Ok((crosses, true));
            }
        }
        Ok((crosses, false))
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
    /// resource-truncated publication provides no the generator rows.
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
        crate::control::inventory::reserve_solver_buffers(work, &[
            (partition.boxes.len(), std::mem::size_of::<ConditionLeaf>()),
            (partition.boxes.len().saturating_mul(law.channels.len()), 2 * std::mem::size_of::<f64>()),
        ])?;
        let mut leaves = Self {
            leaves: partition.boxes.iter().map(|leaf| ConditionLeaf {
                lower: leaf.lower.iter().map(|bound| bound.unwrap_or(f64::NEG_INFINITY)).collect(),
                upper: leaf.upper.iter().map(|bound| bound.unwrap_or(f64::INFINITY)).collect(),
                points: Vec::new(),
            }).collect(),
            stays: evidence.points.clone(),
        };
        leaves.segment(law, work)?;
        // Keep indices stable. condition_rows marks holes as NoExposure;
        // predict_state and closed_conditions reject dependent paths.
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
        for stay in self.stays.iter() {
            if !(stay.seconds.is_finite() && stay.seconds > 0.0) {
                return Err("condition stay length must be positive".into());
            }
            if stay.events.len() != channels {
                return Err("condition stay events have the wrong channel count".into());
            }
            let mut previous: Option<&ConditionPoint> = None;
            let mut left = stay.seconds;
            loop {
                // One projection, the exit search (a doubling and a
                // bisection to the rounding of the time, at most the
                // exponent and mantissa widths), one compensator.
                work.charge(self.leaves.len().saturating_add(2 * (f64::MANTISSA_DIGITS as usize + 11)).saturating_mul(channels.max(1)))?;
                crate::control::inventory::reserve_solver_buffers(work, &[
                    (1, std::mem::size_of::<ConditionPoint>()),
                    (stay.memory.len(), std::mem::size_of::<Vec<f64>>()),
                    (stay.memory.iter().map(Vec::len).sum::<usize>() + stay.features.len() + 2 * channels, std::mem::size_of::<f64>()),
                ])?;
                let current = match previous {
                    Some(point) => decayed(law, &point.memory, point.weight),
                    None => stay.memory.clone(),
                };
                let leaf = self.project(&intensities(law, &current, &stay.features)?)?;
                let decay = decay_exit(self, law, leaf, &current, &stay.features)?;
                let exit = decay.map(|(seconds, _)| seconds);
                let last = exit.is_none_or(|seconds| seconds >= left);
                let length = if last { left } else { exit.expect("not last") };
                let exposure = crate::joint::calibration::exposure_integral(law, &current, &stay.features, length)?;
                if exposure.len() != channels {
                    return Err("base compensator has the wrong channel count".into());
                }
                let events = if last {
                    stay.events.clone()
                } else {
                    vec![0; channels]
                };
                self.leaves[leaf].points.push(ConditionPoint {
                    memory: current, features: stay.features.clone(), weight: length, events, exposure, decay,
                });
                if last { break; }
                previous = self.leaves[leaf].points.last();
                left -= length;
            }
        }
        Ok(())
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

/// The maximal quantity runs of one successor leaf in [lower, upper]
/// (upper None: unbounded) after a trade on `channel` at one point, as
/// (start, leaf): each run ends where the next starts, the last at `upper`
/// (or never).
///
/// Exact, not a sampling: the excited memory is h + β g(q) along one
/// direction, the intensities are affine in the memory, so the intensity
/// vector is affine in g; g(q) = q/(q + scale) is strictly increasing in q;
/// the leaves are disjoint convex boxes. Each leaf's preimage on the
/// quantity axis is therefore one interval, found by doubling then
/// bisection, and the leaf holding the g → 1 limit holds every larger q.
fn successor_runs(
    leaves: &ConditionLeaves,
    law: &Parameters,
    point: &ConditionPoint,
    channel: usize,
    lower: i64,
    upper: Option<i64>,
    work: &mut dyn SolverWork,
) -> Result<Vec<(i64, usize)>> {
    let channel_law = &law.channels[channel];
    let successor = |lots: i64| -> Result<usize> {
        let gain = channel_law.excitation_strength(lots)?;
        leaves.project(&intensities(law, &excited(law, &point.memory, channel, gain), &point.features)?)
    };
    let limit = match upper {
        Some(_) => None,
        None => Some(leaves.project(&intensities(law, &excited(law, &point.memory, channel, 1.0), &point.features)?)?),
    };
    let mut runs = Vec::new();
    let mut start = lower;
    loop {
        work.charge(1)?;
        crate::control::inventory::reserve_solver_items::<(i64, usize)>(work, runs.len().saturating_add(1))?;
        let leaf = successor(start)?;
        runs.push((start, leaf));
        match upper {
            None if Some(leaf) == limit => break,
            Some(last) => {
                work.charge(1)?;
                if last == start || successor(last)? == leaf {
                    break;
                }
            }
            None => {}
        }
        // The first quantity past this run: double (capped at a bounded
        // range's end, which lies outside the run), then bisect.
        let mut low = start;
        let mut step: i64 = 1;
        let high = loop {
            work.charge(1)?;
            let mut probe = low.checked_add(step).ok_or("trade quantity search overflow")?;
            if let Some(last) = upper {
                probe = probe.min(last);
            }
            if successor(probe)? != leaf {
                break probe;
            }
            low = probe;
            step = step.checked_mul(2).ok_or("trade quantity search overflow")?;
        };
        let (mut inside, mut outside) = (low, high);
        while outside - inside > 1 {
            work.charge(1)?;
            let middle = inside + (outside - inside) / 2;
            if successor(middle)? == leaf { inside = middle } else { outside = middle }
        }
        start = outside;
    }
    Ok(runs)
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
    let high = first_outside(law, outside)?;
    let successor = leaves.project(&intensities(law, &decayed(law, memory, high), features)?)?;
    Ok(Some((high, successor)))
}

/// Nonnegative excitation makes each rate non-increasing within a stay.
/// Use the same crossing rule for partition fitting and row construction.
fn first_outside(law: &Parameters, outside: impl Fn(f64) -> Result<bool>) -> Result<f64> {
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
    Ok(high)
}

/// Time spent above or on a proposed threshold. Evaluate just the
/// candidate axis without allocating a memory matrix at each probe.
pub(super) fn high_seconds(
    law: &Parameters, stay: &ConditionStay, axis: usize, baseline: f64, threshold: f64,
) -> Result<f64> {
    if baseline >= threshold { return Ok(stay.seconds); }
    let below = |t: f64| {
        let mut rate = baseline;
        for (coefficients, memory) in law.excitation[axis].iter().zip(&stay.memory) {
            for ((a, h), beta) in coefficients.iter().zip(memory).zip(&law.beta) {
                rate += a * (h * (-beta * t).exp());
            }
        }
        Ok(rate < threshold)
    };
    if below(0.0)? { return Ok(0.0); }
    if !below(stay.seconds)? { return Ok(stay.seconds); }
    Ok(first_outside(law, below)?.min(stay.seconds))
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
/// the strength is not identified.
fn leaf_multipliers(leaves: &ConditionLeaves, law: &Parameters, work: &mut dyn SolverWork) -> Result<Vec<Vec<f64>>> {
    let channels = law.channels.len();
    let cells = channels.saturating_mul(leaves.leaves.len());
    crate::control::inventory::reserve_solver_buffers(work, &[
        (leaves.leaves.len(), std::mem::size_of::<Vec<f64>>()),
        (cells, std::mem::size_of::<f64>()),
    ])?;
    let ones = vec![vec![1.0; channels]; leaves.leaves.len()];
    if leaves.leaves.iter().flat_map(|leaf| &leaf.points).any(|point| point.events.len() != channels) {
        return Err("condition exposure requires all channel counts".into());
    }
    // A compound receipt is one arrival with several labels. Fit a
    // common clock multiplier against the sum of marked compensators.
    // This preserves the conditional label probabilities and packet law.
    let compound = law.packet_sizes.last().is_some_and(|p| p.0 > 1);
    let clocks = if compound { 1 } else { channels };
    crate::control::inventory::reserve_solver_buffers(work, &[
        (clocks, std::mem::size_of::<Vec<(u64, f64, f64)>>()),
        (clocks.saturating_mul(leaves.leaves.len()), std::mem::size_of::<(u64, f64, f64)>()),
    ])?;
    let mut counts = vec![vec![(0u64, 0.0f64, 1.0f64); leaves.leaves.len()]; clocks];
    for (index, leaf) in leaves.leaves.iter().enumerate() {
        for point in &leaf.points {
            work.charge(channels)?;
            if point.exposure.len() != channels {
                return Err("base compensator has the wrong channel count".into());
            }
            for (channel, &exposure) in point.exposure.iter().enumerate() {
                let observed = point.events[channel];
                if observed > 0 && exposure == 0.0 {
                    return Err("Unknown: event observed outside channel support".into());
                }
                let entry = &mut counts[if compound { 0 } else { channel }][index];
                entry.1 += exposure;
                if !exposure.is_finite() || exposure < 0.0 || !entry.1.is_finite() {
                    return Err("Unknown: invalid cumulative channel exposure".into());
                }
                if !compound {
                    entry.0 = entry.0.checked_add(observed).ok_or("event count overflow")?;
                }
            }
            if compound && point.events.iter().any(|&n| n > 0) {
                let entry = &mut counts[0][index];
                entry.0 = entry.0.checked_add(1).ok_or("packet count overflow")?;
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
                let factor = (strength * mean + n as f64) / (strength + exposure);
                if !(factor > 0.0 && factor.is_finite()) {
                    return Err("Unknown: unrepresentable condition intensity multiplier".into());
                }
                if compound {
                    multipliers[index].fill(factor);
                } else {
                    multipliers[index][channel] = factor;
                }
            }
        }
    }
    Ok(multipliers)
}

/// The aggregated rows of every leaf (module doc): channel rates
/// c_e Σ_z B_e(z)/W, trade flux by segment, decay exits.
pub(crate) fn condition_rows(leaves: &ConditionLeaves, law: &Parameters, work: &mut dyn SolverWork) -> Result<Vec<ConditionRow>> {
    let channels = law.channels.len();
    let multipliers = leaf_multipliers(leaves, law, work)?;
    let mut rows = Vec::with_capacity(leaves.leaves.len());
    for (index, leaf) in leaves.leaves.iter().enumerate() {
        let total: f64 = leaf.points.iter().map(|point| point.weight).sum();
        if leaf.points.is_empty() {
            rows.push(ConditionRow::NoExposure);
            continue;
        }
        if !total.is_finite() || total <= 0.0 {
            return Err("Unknown: invalid total condition duration".into());
        }
        crate::control::inventory::reserve_solver_buffers(work, &[
            (channels, std::mem::size_of::<Vec<f64>>() + std::mem::size_of::<f64>()),
            (leaf.points.len().saturating_mul(channels), std::mem::size_of::<f64>()),
        ])?;
        let mut channel_rates = vec![0.0; channels];
        let mut decay = std::collections::BTreeMap::<usize, f64>::new();
        let mut weights: Vec<_> = (0..channels).map(|_| Vec::with_capacity(leaf.points.len())).collect();
        for point in &leaf.points {
            if !point.weight.is_finite() || point.weight <= 0.0 {
                return Err("Unknown: invalid condition segment duration".into());
            }
            let rates = intensities(law, &point.memory, &point.features)?;
            if leaves.project(&rates)? != index || point.exposure.len() != channels {
                return Err("condition point lies outside its leaf".into());
            }
            for channel in 0..channels {
                // Cancel the segment duration before dividing, even for tiny segments.
                let exposure = point.exposure[channel];
                let weight = multipliers[index][channel] * (exposure / total);
                channel_rates[channel] += weight;
                if !channel_rates[channel].is_finite() || weight < 0.0 || (exposure > 0.0 && weight == 0.0) {
                    return Err("Unknown: unrepresentable condition flux".into());
                }
                weights[channel].push(weight);
            }
            if let Some((seconds, successor)) = point.decay {
                let first = decay.entry(successor).or_insert(seconds);
                *first = first.min(seconds);
            }
        }
        let mut trades: Vec<TradeTransition> = Vec::new();
        for (channel, weights) in weights.iter().enumerate() {
            trade_transitions(leaves, law, &leaf.points, weights, channel, &mut trades, work)?;
        }
        trades.sort_by(|a, b| (a.channel, a.offset, a.quantity.0, a.successor).cmp(&(b.channel, b.offset, b.quantity.0, b.successor)));
        rows.push(ConditionRow::Built { channel_rates, trades, decay: decay.into_iter().collect() });
    }
    Ok(rows)
}

/// The trade transitions of one leaf on one channel: the flux into each
/// successor of each quantity interval of the mark law's support (its
/// positive-probability bins and tail), Σ_z w_z · P(q ∈ interval) over the
/// points whose trade on that interval lands in the successor.
///
/// Every point's successor runs (`successor_runs`) cut the support; the
/// common refinement of all cuts and the bin boundaries gives elementary
/// intervals on each of which every point has one successor. The flux of
/// (interval, successor) is the mark mass of the interval times the
/// summed weights of those points, in point order: per quantity, the same
/// law as one transition per lot, with each interval charged once instead
/// of once per lot.
fn trade_transitions(
    leaves: &ConditionLeaves,
    law: &Parameters,
    points: &[ConditionPoint],
    weights: &[f64],
    channel: usize,
    trades: &mut Vec<TradeTransition>,
    work: &mut dyn SolverWork,
) -> Result<()> {
    let marks = &law.channels[channel].marks;
    let mut segments: Vec<(i64, i64, Option<i64>)> = marks.bins.iter()
        .filter(|bin| bin.probability > 0.0)
        .map(|bin| (bin.offset, bin.lower, Some(bin.upper)))
        .collect();
    if marks.tail_probability > 0.0 {
        segments.push((marks.tail_offset, marks.tail_start, None));
    }
    let active: Vec<usize> = (0..points.len()).filter(|&z| weights[z] != 0.0).collect();
    if active.is_empty() {
        return Ok(());
    }
    for (offset, lower, upper) in segments {
        // Each active point's runs on this segment.
        let mut runs = Vec::new();
        crate::control::inventory::reserve_solver_items::<Vec<(i64, usize)>>(work, active.len())?;
        for &z in &active {
            runs.push(successor_runs(leaves, law, &points[z], channel, lower, upper, work)?);
        }
        let mut starts: Vec<i64> = runs.iter().flatten().map(|&(start, _)| start).collect();
        starts.sort_unstable();
        starts.dedup();
        // Elementary interval e is [starts[e], starts[e + 1] − 1], the last
        // one ending at `upper`.
        let elementary = starts.len();
        crate::control::inventory::reserve_solver_items::<Vec<(usize, f64)>>(work, elementary)?;
        let mut flux: Vec<Vec<(usize, f64)>> = vec![Vec::new(); elementary];
        for (point_runs, &z) in runs.iter().zip(&active) {
            let weight = weights[z];
            for (r, &(start, leaf)) in point_runs.iter().enumerate() {
                let first = starts.binary_search(&start).map_err(|_| "trade run start outside the refinement")?;
                let end = match point_runs.get(r + 1) {
                    Some(&(next, _)) => starts.binary_search(&next).map_err(|_| "trade run start outside the refinement")?,
                    None => elementary,
                };
                work.charge(end - first)?;
                for entry in &mut flux[first..end] {
                    match entry.iter_mut().find(|(successor, _)| *successor == leaf) {
                        Some((_, sum)) => *sum += weight,
                        None => {
                            crate::control::inventory::reserve_solver_items::<(usize, f64)>(work, entry.len().saturating_add(1))?;
                            entry.push((leaf, weight));
                        }
                    }
                }
            }
        }
        for (e, successors) in flux.into_iter().enumerate() {
            let from = starts[e];
            let to = match starts.get(e + 1) {
                Some(next) => Some(next - 1),
                None => upper,
            };
            let mass = marks.quantity_interval_mass(offset, from, to)?;
            crate::control::inventory::reserve_solver_items::<TradeTransition>(work, trades.len().saturating_add(successors.len()))?;
            for (successor, sum) in successors {
                let rate = sum * mass;
                if !rate.is_finite() || rate < 0. || (sum > 0. && mass > 0. && rate == 0.) {
                    return Err("Unknown: unrepresentable marked channel intensity".into());
                }
                trades.push(TradeTransition { channel, offset, quantity: (from, to), rate, successor });
            }
        }
    }
    Ok(())
}

/// Build the learner→the generator condition inputs from the model's parameter-bound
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
