//! Residual refinement of the generator leaves (final design §4.2 step 3;
//! #407 A1). A sampled aggregation diagnostic that proposes splits and
//! merges; it proves nothing about the fine model (only a complete bounded
//! residual would).
//!
//! The coarse leaf value V_i is extended to its points by the hard
//! projection Ṽ(z) = V_i, so ∂_s Ṽ(z) = ∂_s V_i = b̄_i + (L̄V)_i for every
//! point of the leaf (the leaf's own equation). At an integration point z
//! of leaf i the residual of the extension is
//!
//!   E(z) = b(z) + Σ_{j≠i} L_j(z)(V_j − V_i) − ∂_s V_i = m(z) − m̄_i,
//!
//! m(z) the point drift and m̄_i = W_i⁻¹ Σ ω_z m(z) its ω-mean (E has
//! ω-mean zero: the coarse leaf is exact on average).
//!
//! Which residual matters is decided at the comparison points: each
//! comparison c is an action's staged post-decision law against its
//! baseline's (§2). Its effect reaches a leaf by direct mass (the staged
//! states in it) and by flux: the occupation difference
//! o_c = ∫_0^s (w_a − w_0)ᵀ e^{vL} dv of every leaf k times k's flux into
//! each successor point (per unit occupation, the same ω_z/W_k κ the rows
//! aggregate). These are the entry atoms of a leaf. Splitting leaf i into
//! children L, R with ω-mass W_L, W_R and mean drifts m_L, m_R moves the
//! children's values apart by about h_i(m_L − m_R), h_i = (1 − e^{−q_i s})/q_i
//! the mean stay in the leaf over the remaining time s (q_i its departure
//! rate). The comparison's action difference then moves by
//!
//!   ΔA_c ≈ h_i (m_L − m_R)(e_{c,L} W_R − e_{c,R} W_L)/W_i,
//!
//! e_{c,·} its entry difference into each child: entries in proportion to
//! ω change nothing, only an entry distribution unlike ω does. The
//! estimate is first order (an entry at time u has s − u left, not s); a
//! proposal is accepted only by the caller rebuilding the affected rows
//! and comparing the same comparison points on the new solve.
//!
//! Every observed boundary of every feature is enumerated (no fixed
//! buckets). A split is proposed when Σ_c (|ΔA_c| − noise_c)₊ > 0, the
//! noise being the point drift error (value span error × departure, reward
//! enclosure) and the occupation tail. Proposals are ranked by that
//! improvement per unit of cost: the marks the rebuild enumerates (the leaf
//! and every leaf feeding it) plus the sparse entries one value mat-vec
//! gains. Two sibling leaves of one class whose merge moves no comparison
//! beyond its noise, Σ_c (|V_b − V_a||e_{c,a} W_b − e_{c,b} W_a|/W − noise_c)₊ = 0,
//! are proposed for merging, ranked by the cost it saves. Responsibility
//! classes never mix.
//!
//! Two failure modes of representative-point rows are reported: a leaf
//! whose point nearest its ω-mean features has less cross-leaf exit than
//! the flow aggregate (the centre would freeze it: a centre row keeps the
//! leaf's mass in place), and a significant split on an axis that orders
//! orders economically (distance behind the touch, remaining lots, lots
//! ahead, spread, replacement price and lots): points the leaf declares
//! equal while their drifts differ.

use super::generator::{
    EventLaw, FEATURES, JointRows, ModelState, Projection, ReactivePolicy, Reach, Representatives, RowEconomics,
    RowStatus, features, leaf_row,
};
use crate::Result;
use crate::control::inventory::{SolverWork, reserve_solver_items, solver_resource_exhausted};
use crate::control::value::PoissonTails;

const EPS: f64 = f64::EPSILON;

/// Feature axes that order orders economically (see `features`): distance
/// behind the touch, remaining lots and lots ahead per side, the spread,
/// and the replacement's distance and lots per side.
const ORDERING_AXES: [usize; 11] = [4, 5, 6, 7, 8, 9, 10, 15, 16, 17, 18];

/// One comparison point: an action's staged post-decision law against its
/// baseline's, each a probability law over model states.
#[derive(Clone, Debug)]
pub(crate) struct Comparison {
    pub action: Vec<(ModelState, f64)>,
    pub baseline: Vec<(ModelState, f64)>,
}

/// The rows and values a refinement reads.
pub(crate) struct ResidualInputs<'a> {
    pub law: &'a dyn EventLaw,
    pub policy: &'a dyn ReactivePolicy,
    pub economics: &'a RowEconomics<'a>,
    /// The rows of the representation under `policy`.
    pub rows: &'a JointRows,
    /// Centered V at the comparison node, per leaf.
    pub values: &'a [f64],
    pub available: &'a [bool],
    /// Span bound on the error of `values`.
    pub value_span_error: f64,
    /// Remaining time at the comparison node (seconds).
    pub seconds: f64,
    pub comparisons: &'a [Comparison],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Refinement {
    /// Split `leaf` at `boundary` on `axis` (below goes to the kept index).
    Split { leaf: usize, axis: usize, boundary: f64 },
    /// Merge the sibling `absorbed` into `kept`.
    Merge { kept: usize, absorbed: usize },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Proposal {
    pub refinement: Refinement,
    /// Predicted action-difference change beyond noise (USDC): the gain of
    /// a split; for a merge 0 (it moves no comparison beyond its noise).
    pub improvement: f64,
    /// Work units: marks enumerated by the rebuild plus sparse entries per
    /// mat-vec; for a merge the units it saves.
    pub cost: usize,
    /// The split separates points that differ on an ordering axis.
    pub ordering: bool,
}

/// A leaf a representative centre would freeze.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CenterFreeze {
    pub leaf: usize,
    /// Cross-leaf exit rate of the point nearest the ω-mean features.
    pub center_exit: f64,
    /// Cross-leaf exit rate of the flow-aggregated row.
    pub flow_exit: f64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RefinementReport {
    /// Splits with positive predicted gain, best gain per cost first.
    pub splits: Vec<Proposal>,
    /// Harmless sibling merges, largest saving first.
    pub merges: Vec<Proposal>,
    pub center_freezes: Vec<CenterFreeze>,
    /// Leaves whose residual could not be read (Unknown point law or a
    /// successor without value), with the reason: no proposal for them.
    pub unresolved: Vec<(usize, String)>,
    /// Comparisons that reach no available leaf: they weigh nothing.
    pub unplaced_comparisons: usize,
}

struct Sample {
    features: [f64; FEATURES],
    weight: f64,
    drift: f64,
    error: f64,
}

/// An entry atom: where it lands and its mass per comparison.
struct Atom {
    features: [f64; FEATURES],
    mass: Vec<f64>,
}

struct LeafResidual {
    samples: Vec<Sample>,
    total: f64,
    cost: usize,
}

/// ∫_0^s xᵀ e^{vL} dv over the available rows (closed: unavailable rows
/// are never reached from available ones), by uniformization:
/// (1/Λ) Σ_n Pr(N > n) xᵀPⁿ, N ~ Poisson(Λs). ‖yP‖₁ ≤ ‖y‖₁ bounds the
/// remainder after m terms by M1(m)‖x‖₁/Λ, M1(m) = E[(N − m)₊]. Summation
/// stops where the remainder is below the rounding of the sum, or where
/// the work ends; the bound reached is returned with the rounding.
pub(crate) fn occupation(
    rows: &JointRows, available: &[bool], start: &[f64], seconds: f64, work: &mut dyn SolverWork,
) -> Result<(Vec<f64>, f64)> {
    let n = rows.len();
    if start.len() != n || available.len() != n || !(seconds.is_finite() && seconds >= 0.0)
        || start.iter().enumerate().any(|(i, x)| !x.is_finite() || (*x != 0.0 && !available[i]))
    {
        return Err("invalid occupation input".into());
    }
    let norm: f64 = start.iter().map(|x| x.abs()).sum();
    let lambda = (0..n).filter(|&i| available[i]).map(|i| -rows.diagonal[i]).fold(0.0, f64::max);
    if lambda == 0.0 || seconds == 0.0 || norm == 0.0 {
        return Ok((start.iter().map(|x| x * seconds).collect(), norm * seconds * EPS));
    }
    reserve_solver_items::<f64>(work, n.checked_mul(3).ok_or("occupation size overflow")?)?;
    let mut tails = PoissonTails::new(lambda * seconds)?;
    let mut y = start.to_vec();
    let mut next = vec![0.0; n];
    let mut out = vec![0.0_f64; n];
    let mut rounding = 0.0;
    let row_len = (0..n).map(|i| rows.row_start[i + 1] - rows.row_start[i]).max().unwrap_or(0) as f64;
    loop {
        let tail = tails.advance()?;
        let remainder = tail.m1_upper() * norm / lambda;
        let size: f64 = out.iter().map(|x| x.abs()).sum();
        if remainder <= EPS * size {
            return Ok((out, (remainder + rounding) * (1.0 + 4.0 * EPS)));
        }
        if let Err(reason) = work.charge(rows.column.len() + n) {
            if solver_resource_exhausted(&reason) {
                return Ok((out, (remainder + rounding) * (1.0 + 4.0 * EPS)));
            }
            return Err(reason);
        }
        let weight = tail.survival / lambda;
        for (o, x) in out.iter_mut().zip(&y) {
            *o += weight * x;
        }
        rounding += (tail.survival_error / lambda + 2.0 * EPS * weight) * norm;
        next.iter_mut().for_each(|x| *x = 0.0);
        for i in (0..n).filter(|&i| available[i] && y[i] != 0.0) {
            next[i] += y[i] * (1.0 + rows.diagonal[i] / lambda);
            for entry in rows.row_start[i]..rows.row_start[i + 1] {
                next[rows.column[entry]] += y[i] * rows.rate[entry] / lambda;
            }
        }
        // Each step rounds every product and sum: at most (row length + 2)
        // relative errors on the mass it moves; the error is then carried
        // by the non-expansive steps after it, weighted by ≤ M1/Λ.
        rounding += (row_len + 2.0) * EPS * norm * tail.m1_upper() / lambda;
        std::mem::swap(&mut y, &mut next);
    }
}

fn place(
    representatives: &Representatives, available: &[bool], state: &ModelState, tick: i64,
) -> Result<Option<usize>> {
    Ok(match representatives.project(state, tick)? {
        Projection::Leaf(leaf) if available[leaf] => Some(leaf),
        _ => None,
    })
}

/// The refinement report of one representation (module doc).
pub(crate) fn propose(
    representatives: &mut Representatives, inputs: &ResidualInputs<'_>, work: &mut dyn SolverWork,
) -> Result<RefinementReport> {
    let rows = inputs.rows;
    rows.validate()?;
    let n = rows.len();
    let tick = inputs.economics.tick_atoms;
    if representatives.leaves.len() != n || inputs.values.len() != n || inputs.available.len() != n
        || !(inputs.value_span_error.is_finite() && inputs.value_span_error >= 0.0)
        || !(inputs.seconds.is_finite() && inputs.seconds >= 0.0)
        || (0..n).any(|i| inputs.available[i] && (!inputs.values[i].is_finite() || rows.status[i] != RowStatus::Built))
    {
        return Err("invalid refinement input".into());
    }
    let comparisons = inputs.comparisons.len();
    let mut report = RefinementReport::default();
    // Direct atoms and occupation differences per comparison.
    let mut atoms: Vec<Vec<Atom>> = (0..n).map(|_| Vec::new()).collect();
    let mut occupations: Vec<Vec<f64>> = Vec::with_capacity(comparisons);
    let mut occupation_error = vec![0.0; comparisons];
    for (c, comparison) in inputs.comparisons.iter().enumerate() {
        let mut start = vec![0.0; n];
        let mut placed = true;
        for (law, sign) in [(&comparison.action, 1.0), (&comparison.baseline, -1.0)] {
            for (state, mass) in law {
                if !(mass.is_finite() && *mass >= 0.0) {
                    return Err("invalid comparison mass".into());
                }
                match place(representatives, inputs.available, state, tick)? {
                    Some(leaf) => {
                        start[leaf] += sign * mass;
                        reserve_solver_items::<f64>(work, comparisons + FEATURES)?;
                        let mut atom = Atom { features: features(state, tick)?, mass: vec![0.0; comparisons] };
                        atom.mass[c] = sign * mass;
                        atoms[leaf].push(atom);
                    }
                    None => placed = false,
                }
            }
        }
        if !placed {
            // A staged state without an available row: this comparison's
            // action difference is not valued on these rows.
            report.unplaced_comparisons += 1;
            for leaf_atoms in &mut atoms {
                leaf_atoms.retain(|atom| atom.mass[c] == 0.0);
            }
            occupations.push(vec![0.0; n]);
            continue;
        }
        let (occupation, error) = occupation(rows, inputs.available, &start, inputs.seconds, work)?;
        occupations.push(occupation);
        occupation_error[c] = error;
    }
    // Pointwise residuals and flux atoms.
    let mut residuals: Vec<Option<LeafResidual>> = (0..n).map(|_| None).collect();
    let mut costs = vec![0usize; n];
    let mut feeds: Vec<std::collections::BTreeSet<usize>> = (0..n).map(|_| Default::default()).collect();
    // The largest flux out of a leaf per unit occupation: an occupation
    // error δ moves an entry by at most δ times it.
    let mut largest_outflux = 0.0_f64;
    for i in 0..n {
        if !inputs.available[i] {
            continue;
        }
        let points = representatives.leaves[i].points();
        let total: f64 = points.iter().map(|(_, weight)| weight).sum();
        if points.is_empty() || !(total.is_finite() && total > 0.0) {
            continue;
        }
        let mut samples = Vec::with_capacity(points.len());
        let mut cost = 0usize;
        let mut failed = None;
        let mut leaf_outflux = 0.0;
        for (state, weight) in &points {
            let row = match leaf_row(
                representatives, i, &[(*state, 1.0)], inputs.law, inputs.policy, inputs.economics, None, work, Reach::Record,
            ) {
                Ok(row) => row,
                Err(reason) if reason.starts_with("Unknown") && !solver_resource_exhausted(&reason) => {
                    failed = Some(reason);
                    break;
                }
                Err(reason) => return Err(reason),
            };
            cost = cost.saturating_add(row.marks());
            let share = weight / total;
            let (mut drift, mut magnitude, mut departure) = (row.reward().midpoint(), 0.0, 0.0);
            for (target, rate) in row.rates() {
                if !inputs.available[target] {
                    failed = Some(format!("Unknown: a point of leaf {i} reaches leaf {target}, which has no value"));
                    break;
                }
                let term = rate * (inputs.values[target] - inputs.values[i]);
                drift += term;
                magnitude += term.abs();
                departure += rate;
            }
            if failed.is_some() {
                break;
            }
            let error = row.reward().width() / 2.0 + departure * inputs.value_span_error
                + (row.rates().count() as f64 + 2.0) * EPS * (magnitude + drift.abs());
            for (&target, successors) in row.outflow() {
                if target != i {
                    feeds[target].insert(i);
                }
                for (successor, flux) in successors {
                    leaf_outflux += share * flux;
                    let mass: Vec<f64> = occupations.iter().map(|occupation| occupation[i] * share * flux).collect();
                    if mass.iter().any(|m| *m != 0.0) {
                        reserve_solver_items::<f64>(work, comparisons + FEATURES)?;
                        atoms[target].push(Atom { features: features(successor, tick)?, mass });
                    }
                }
            }
            samples.push(Sample { features: features(state, tick)?, weight: *weight, drift, error });
        }
        largest_outflux = largest_outflux.max(leaf_outflux);
        costs[i] = cost;
        match failed {
            Some(reason) => report.unresolved.push((i, reason)),
            None => residuals[i] = Some(LeafResidual { samples, total, cost }),
        }
    }
    let entry_error: Vec<f64> = occupation_error.iter().map(|error| error * largest_outflux).collect();
    // Centre freezing.
    for i in 0..n {
        let Some(residual) = &residuals[i] else { continue };
        let mut mean = [0.0; FEATURES];
        for sample in &residual.samples {
            for (axis, value) in mean.iter_mut().enumerate() {
                *value += sample.weight / residual.total * sample.features[axis];
            }
        }
        let distance = |sample: &Sample| -> f64 {
            sample.features.iter().zip(&mean).map(|(a, b)| (a - b).abs()).sum()
        };
        let Some(center) = residual.samples.iter().min_by(|a, b| distance(a).total_cmp(&distance(b))) else { continue };
        let center_state = representatives.leaves[i].points().into_iter()
            .find(|(state, _)| features(state, tick).is_ok_and(|f| f == center.features)).map(|(state, _)| state);
        let Some(center_state) = center_state else { continue };
        let center_row = leaf_row(
            representatives, i, &[(center_state, 1.0)], inputs.law, inputs.policy, inputs.economics, None, work, Reach::Closed,
        )?;
        let center_exit: f64 = center_row.rates().map(|(_, rate)| rate).sum();
        let flow_exit = -rows.diagonal[i];
        let rounding = 4.0 * EPS * flow_exit.max(center_exit) * (rows.row_start[i + 1] - rows.row_start[i] + 2) as f64;
        if center_exit + rounding < flow_exit {
            report.center_freezes.push(CenterFreeze { leaf: i, center_exit, flow_exit });
        }
    }
    // Splits.
    let mut splits = Vec::new();
    for i in 0..n {
        let Some(residual) = &residuals[i] else { continue };
        if residual.samples.len() < 2 {
            continue;
        }
        let leaf = &representatives.leaves[i];
        let departure = -rows.diagonal[i];
        let stay = if departure > 0.0 { -(-departure * inputs.seconds).exp_m1() / departure } else { inputs.seconds };
        let entries = rows.row_start[i + 1] - rows.row_start[i];
        let cost = residual.cost.saturating_add(feeds[i].iter().map(|&k| costs[k]).sum::<usize>())
            .saturating_add(entries).saturating_add(feeds[i].len()).max(1);
        let leaf_atoms = &atoms[i];
        let total_drift: f64 = residual.samples.iter().map(|s| s.weight * s.drift).sum();
        let total_entry: Vec<f64> = (0..comparisons).map(|c| leaf_atoms.iter().map(|a| a.mass[c]).sum()).collect();
        for axis in 0..FEATURES {
            work.charge((residual.samples.len() + leaf_atoms.len()).max(1))?;
            let mut order: Vec<usize> = (0..residual.samples.len()).collect();
            order.sort_unstable_by(|&a, &b| residual.samples[a].features[axis].total_cmp(&residual.samples[b].features[axis]));
            let mut atom_order: Vec<usize> = (0..leaf_atoms.len()).collect();
            atom_order.sort_unstable_by(|&a, &b| leaf_atoms[a].features[axis].total_cmp(&leaf_atoms[b].features[axis]));
            // Suffix maxima of the point errors.
            let mut suffix_error = vec![0.0_f64; order.len() + 1];
            for k in (0..order.len()).rev() {
                suffix_error[k] = suffix_error[k + 1].max(residual.samples[order[k]].error);
            }
            let (mut left_weight, mut left_drift, mut left_error) = (0.0, 0.0, 0.0_f64);
            let mut left_entry = vec![0.0; comparisons];
            let mut next_atom = 0;
            let mut best: Option<(f64, f64)> = None;
            for k in 1..order.len() {
                let previous = &residual.samples[order[k - 1]];
                left_weight += previous.weight;
                left_drift += previous.weight * previous.drift;
                left_error = left_error.max(previous.error);
                let boundary = residual.samples[order[k]].features[axis];
                if !(previous.features[axis] < boundary && leaf.lower[axis] < boundary && boundary < leaf.upper[axis]) {
                    continue;
                }
                while next_atom < atom_order.len() && leaf_atoms[atom_order[next_atom]].features[axis] < boundary {
                    for (c, entry) in left_entry.iter_mut().enumerate() {
                        *entry += leaf_atoms[atom_order[next_atom]].mass[c];
                    }
                    next_atom += 1;
                }
                let right_weight = residual.total - left_weight;
                if !(right_weight > 0.0) {
                    continue;
                }
                let gap = left_drift / left_weight - (total_drift - left_drift) / right_weight;
                let shift = stay * gap;
                let shift_error = stay * (left_error + suffix_error[k]);
                let mut gain = 0.0;
                for c in 0..comparisons {
                    let right_entry = total_entry[c] - left_entry[c];
                    let lever = (left_entry[c] * right_weight - right_entry * left_weight) / residual.total;
                    let change = (shift * lever).abs();
                    let noise = shift_error * lever.abs() + shift.abs() * entry_error[c]
                        + 4.0 * EPS * (shift * lever).abs();
                    gain += (change - noise).max(0.0);
                }
                if gain > 0.0 && best.is_none_or(|(previous, _)| gain > previous) {
                    best = Some((gain, boundary));
                }
            }
            if let Some((gain, boundary)) = best {
                splits.push(Proposal {
                    refinement: Refinement::Split { leaf: i, axis, boundary },
                    improvement: gain,
                    cost,
                    ordering: ORDERING_AXES.contains(&axis),
                });
            }
        }
    }
    splits.sort_by(|a, b| (b.improvement / b.cost as f64).total_cmp(&(a.improvement / a.cost as f64)));
    report.splits = splits;
    // Merges of siblings.
    let mut merges = Vec::new();
    for a in 0..n {
        let Some(first) = &residuals[a] else { continue };
        let class = representatives.leaves[a].class;
        for &b in representatives.class_leaves(&class).iter().filter(|&&b| b > a) {
            let Some(second) = &residuals[b] else { continue };
            if representatives.sibling_axis(a, b).is_none()
                || representatives.leaves[a].exposure.is_empty() != representatives.leaves[b].exposure.is_empty()
            {
                continue;
            }
            work.charge(comparisons.max(1))?;
            let (wa, wb) = (first.total, second.total);
            let gap = inputs.values[b] - inputs.values[a];
            let mut harm = 0.0;
            for c in 0..comparisons {
                let ea: f64 = atoms[a].iter().map(|atom| atom.mass[c]).sum();
                let eb: f64 = atoms[b].iter().map(|atom| atom.mass[c]).sum();
                let lever = (ea * wb - eb * wa) / (wa + wb);
                let change = (gap * lever).abs();
                let noise = inputs.value_span_error * lever.abs() + gap.abs() * entry_error[c] + 4.0 * EPS * change;
                harm += (change - noise).max(0.0);
            }
            if harm == 0.0 {
                let saved = first.cost.min(second.cost)
                    .saturating_add((rows.row_start[a + 1] - rows.row_start[a]).min(rows.row_start[b + 1] - rows.row_start[b]));
                merges.push(Proposal { refinement: Refinement::Merge { kept: a, absorbed: b }, improvement: 0.0, cost: saved, ordering: false });
            }
        }
    }
    merges.sort_by(|a, b| b.cost.cmp(&a.cost));
    report.merges = merges;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::generator::tests::{Law, Wait, base, constraints, economics, mark};
    use super::super::generator::{PredictedEvent, build_rows};
    use super::super::joint_fill::{Change, tests::test_contract};

    /// A walk on the economic BBO: bid 100 + i, i = 0..=20, one tick up and
    /// down at rate 1 (reflecting at the ends).
    fn walk() -> Law {
        Law(Box::new(|state: &ModelState| {
            let [bid, ask] = state.core.economic_bbo_atoms.unwrap();
            let mut events = Vec::new();
            if bid < 120 {
                events.push(PredictedEvent { rate: 1.0, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([bid + 1, ask + 1]))], true)] });
            }
            if bid > 100 {
                events.push(PredictedEvent { rate: 1.0, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([bid - 1, ask - 1]))], true)] });
            }
            Ok(events)
        }))
    }

    /// §8: the 21-state adjacent walk aggregated to 7 leaves of 3 states.
    /// Every leaf centre moves only inside its leaf (a centre row would
    /// freeze the walk); the flow rows keep all 12 directed crossing edges
    /// at rate 1/3 (the boundary point's weight times its rate), and the
    /// refinement reports every centre as frozen.
    #[test]
    fn flow_aggregation_keeps_the_twelve_crossing_edges_a_centre_freezes() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let law = walk();
        let mut representatives = Representatives::default();
        for i in 0..=20 {
            let mut state = base();
            state.core.economic_bbo_atoms = Some([100 + i, 101 + i]);
            representatives.add_exposure(state, 1.0, 1).unwrap();
        }
        // X = 100.5 + i ticks: boundaries 103, 106, …, 118 put i = 3k..3k+2 in leaf k.
        for k in 1..=6_usize {
            representatives.split(k - 1, 0, 100.0 + 3.0 * k as f64, 1).unwrap();
        }
        assert_eq!(representatives.leaves.len(), 7);
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
        assert_eq!(rows.column.len(), 12);
        for i in 0..7 {
            let targets: Vec<usize> = rows.column[rows.row_start[i]..rows.row_start[i + 1]].to_vec();
            let expected: Vec<usize> = [i.checked_sub(1), (i < 6).then_some(i + 1)].into_iter().flatten().collect();
            assert_eq!(targets, expected);
        }
        assert!(rows.rate.iter().all(|&rate| (rate - 1.0 / 3.0).abs() < 1e-15));
        let values = vec![0.0; 7];
        let available = vec![true; 7];
        let report = propose(&mut representatives, &ResidualInputs {
            law: &law, policy: &Wait, economics: &economics, rows: &rows, values: &values, available: &available,
            value_span_error: 0.0, seconds: 1.0, comparisons: &[],
        }, &mut usize::MAX.clone()).unwrap();
        assert_eq!(report.center_freezes.len(), 7);
        assert!(report.center_freezes.iter().all(|freeze| freeze.center_exit == 0.0 && freeze.flow_exit > 0.0));
        assert!(report.splits.is_empty() && report.unresolved.is_empty());
    }

    /// Two points of one leaf: one exits to a leaf worth 1 at rate 2, the
    /// other never moves. A comparison whose action lands on the first and
    /// whose baseline lands on the second sees the drift gap 2 for the
    /// mean stay h = (1 − e^{−s})/1: the split predicts ΔA = 2h. After the
    /// split, siblings of equal value that no comparison tells apart are
    /// proposed for merging, and merge back to one leaf.
    #[test]
    fn a_split_that_moves_an_action_difference_is_proposed_and_a_useless_one_merges() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let law = Law(Box::new(|state: &ModelState| {
            let bid = state.core.economic_bbo_atoms.unwrap()[0];
            Ok(if state.core.market == 0 && bid == 100 {
                vec![PredictedEvent { rate: 2.0, marks: vec![JointMarkOf::exit()] }]
            } else {
                Vec::new()
            })
        }));
        let mut exits = base();
        exits.core.economic_bbo_atoms = Some([100, 101]);
        let mut stays = base();
        stays.core.economic_bbo_atoms = Some([102, 103]);
        let mut representatives = Representatives::default();
        representatives.add_exposure(exits, 1.0, 1).unwrap();
        representatives.add_exposure(stays, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
        assert_eq!(representatives.leaves.len(), 2);
        let values = vec![0.0, 1.0];
        let available = vec![true; 2];
        let seconds = 0.7;
        let comparison = Comparison { action: vec![(exits, 1.0)], baseline: vec![(stays, 1.0)] };
        let report = propose(&mut representatives, &ResidualInputs {
            law: &law, policy: &Wait, economics: &economics, rows: &rows, values: &values, available: &available,
            value_span_error: 0.0, seconds, comparisons: std::slice::from_ref(&comparison),
        }, &mut usize::MAX.clone()).unwrap();
        let stay = -(-seconds).exp_m1();
        // X (axis 0) and the basis M − X (axis 1) both separate the points
        // with the same gain.
        let best = report.splits.iter().find(|proposal| matches!(proposal.refinement, Refinement::Split { axis: 0, .. })).unwrap();
        assert!(matches!(best.refinement, Refinement::Split { leaf: 0, boundary, .. } if boundary > 100.5));
        assert!(report.splits.iter().all(|proposal| (proposal.improvement - best.improvement).abs() < 1e-12));
        assert!((best.improvement - 2.0 * stay).abs() < 1e-12, "{best:?}");
        assert!(report.merges.is_empty());
        // Split it, and give both children the same value: nothing tells
        // them apart, so they merge.
        let Refinement::Split { leaf, axis, boundary } = best.refinement else { unreachable!() };
        representatives.split(leaf, axis, boundary, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
        let values = vec![0.0, 1.0, 0.0];
        let available = vec![true; 3];
        let report = propose(&mut representatives, &ResidualInputs {
            law: &law, policy: &Wait, economics: &economics, rows: &rows, values: &values, available: &available,
            value_span_error: 0.0, seconds, comparisons: &[],
        }, &mut usize::MAX.clone()).unwrap();
        let merge = report.merges.iter().find(|proposal| proposal.refinement == Refinement::Merge { kept: 0, absorbed: 2 }).unwrap();
        let Refinement::Merge { kept, absorbed } = merge.refinement else { unreachable!() };
        representatives.merge(kept, absorbed).unwrap();
        assert_eq!(representatives.leaves.len(), 2);
        assert_eq!(representatives.leaves[0].exposure.len(), 2);
    }

    struct JointMarkOf;
    impl JointMarkOf {
        /// A move to the public condition leaf 1: another class.
        fn exit() -> super::super::generator::JointMark {
            super::super::generator::JointMark { probability: 1.0, changes: Vec::new(), condition: 1, phase: None, observed: true }
        }
    }
}
