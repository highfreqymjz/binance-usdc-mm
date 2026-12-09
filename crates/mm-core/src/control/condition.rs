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
    /// Open the condition partition from real covered stay-time exposure.
    /// An empty or resource-truncated publication provides no A1 rows.
    pub(crate) fn from_evidence(
        law: &Parameters,
        evidence: &crate::control::model::ConditionalExposureEvidence,
    ) -> Result<Self> {
        if !evidence.complete || evidence.points.is_empty() || evidence.covered_seconds <= 0.0 {
            return Err("Unknown: conditional Hawkes exposure is absent or resource-truncated".into());
        }
        let points = evidence.points.iter().map(|point| ConditionPoint {
            memory: point.memory.clone(),
            features: point.features.clone(),
            weight: point.seconds,
        }).collect();
        Self::coarse(law.channels.len(), points)
    }

    /// One coarse leaf covering every intensity.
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
pub(crate) fn condition_rows(leaves: &ConditionLeaves, law: &Parameters, work: &mut dyn SolverWork) -> Result<Vec<ConditionRow>> {
    let channels = law.channels.len();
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
            for (channel, &rate) in rates.iter().enumerate() {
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
    work: &mut dyn SolverWork,
) -> Result<(ConditionLeaves, Vec<ConditionRow>)> {
    let leaves = ConditionLeaves::from_evidence(law, evidence)?;
    let rows = condition_rows(&leaves, law, work)?;
    Ok((leaves, rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkLaw};

    fn law(excitation: f64) -> Parameters {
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
        ConditionPoint { memory: vec![vec![h]], features: vec![1.0], weight }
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

    /// A tail cut where its successor leaf changes: the pieces' masses
    /// equal the direct sums of the geometric law.
    #[test]
    fn the_geometric_tail_is_cut_at_leaf_boundaries() {
        let law = law(3.0);
        // λ = 0.5 + 3h: points at 0.8, 1.1, 3.5, 5.6; leaves split at 1, 2, 5.3.
        // From h = 0.1, λ' = 0.8 + 6g reaches 5.3 when g ≥ .75, i.e. q ≥ 12.
        let mut leaves = leaves(&law, vec![point(0.1, 1.0), point(0.2, 1.0), point(1.0, 1.0), point(1.7, 1.0)]);
        let top = leaves.project(&[3.5]).unwrap();
        leaves.split(&law, top, 0, 5.3).unwrap();
        let rows = condition_rows(&leaves, &law, &mut usize::MAX.clone()).unwrap();
        let ConditionRow::Built { trades, .. } = &rows[0] else { panic!() };
        let tail: Vec<_> = trades.iter().filter(|t| t.quantity.0 >= 3).collect();
        assert_eq!(tail.len(), 2, "{tail:?}");
        assert_eq!(tail[0].quantity, (3, Some(11)));
        assert_eq!(tail[1].quantity, (12, None));
        let geometric = |q: i64| 0.4 * 0.3 * 0.7f64.powi((q - 3) as i32);
        let first: f64 = (3..=11).map(geometric).sum();
        assert!((tail[0].rate - 0.8 * first).abs() < 1e-12);
        assert!((tail[1].rate - 0.8 * (0.4 - first)).abs() < 1e-12);
        let total: f64 = trades.iter().map(|t| t.rate).sum();
        assert!((total - 0.8).abs() < 1e-12);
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

    #[test]
    fn a_leaf_without_exposure_has_no_row() {
        let law = law(0.5);
        let mut leaves = leaves(&law, vec![point(0.6, 1.0), point(2.4, 1.0), point(4.0, 1.0)]);
        leaves.leaves[1].points.clear();
        let rows = condition_rows(&leaves, &law, &mut usize::MAX.clone()).unwrap();
        assert_eq!(rows[1], ConditionRow::NoExposure);
    }
}
