//! Verified fast–slow reduction, the one solver's preprocessing (final
//! design §5.0; #407 A2).
//!
//! A fast transient block F of the available closed subsystem, S the rest,
//! A = −L_FF. The block is eliminated state by state without subtraction
//! (GTH form: every pivot is the current sum of exit rates, every update a
//! sum of nonnegative terms), which is the sparse solution of
//!
//!   A X = L_FS,   A y = b_F,   A ℓ = 1
//!
//! with no explicit inverse: X is the exit law (X ≥ 0, X1 = 1), y the net
//! reward and ℓ the expected stay accumulated before the exit. The slow
//! chain is L_red = L_SS + L_SF X, b_red = b_S + L_SF y and the recovery
//! Ṽ_F = X Ṽ_S + y. It is a quasi-stationary approximation, not an exact
//! finite-horizon elimination: ℓ is real time the slow chain does not
//! see. The recovered strip is therefore checked against the ORIGINAL
//! L, b, G (e = V − Ṽ, e' = L e + R, R = b + L Ṽ − ∂_s Ṽ):
//!
//!   span(e(s)) ≤ span(e(0)) + ∫₀ˢ span(R(v)) dv.
//!
//! For the exact reduced solution R_S = 0 and, with k = L_red G_S + b_red,
//! R_F = −X Ṽ_S'(v) + (L_FS − A X)Ṽ_S + (b_F − A y), Ṽ_S'(v) = e^{vL_red} k,
//! whose entries stay in [min k, max k] (e^{vL} is stochastic), so
//!
//!   (A) span(e(s)) ≤ span(G − Ṽ(0)) + s (max(0, max k) + max(0, −min k)) + 2 s ρ,
//!
//! ρ the sup of the linear-solve residual terms. A second valid bound
//! removes the quasi-static part: with z_S = 0, z_F = A⁻¹R_F (main part)
//! and f = e − z, f' = L f + [L_SF z_F; 0] − z', so with
//! κ = max_s Σ_f L_sf ℓ_f (the stay in F per unit of slow time),
//! ℓ_max = max ℓ and h = L_red k:
//!
//!   (B) span(e(s)) ≤ span(e(0) − z(0)) + ℓ_max (max(0, max k) + max(0, −min k))
//!                    + 2 s max(κ sup|k|, ℓ_max sup|h|) + 2 s ρ.
//!
//! The smaller is used. The numerical error of the reduced solve (its
//! tails, rounding and the carried terminal error) is added once, then the
//! recovery's rounding. The reduction is used only when (1) the estimated
//! sparse work of the reduced solve, the elimination and the recovery is
//! below that of the unreduced solve, checked before every allocation of
//! the elimination, and (2) every node's total span bound meets the budget.
//! Otherwise F = ∅ and the caller runs the same uniformization unreduced.
//!
//! Candidates come from the actual departure rates: on the sorted distinct
//! positive departures, each gap between neighbours separates a faster set
//! (time-scale evidence: the larger the ratio of neighbouring exit times,
//! the stronger). Candidates are tried from the largest ratio down; no
//! fixed rate threshold is used. States that cannot leave the candidate set
//! (a closed class or an absorbing state inside it: A singular) stay slow.

use super::{
    Available, CenteredValues, Checked, EPS, NodeValue, Segment, Strip, available, gamma_bound, propagate_compact,
    reserve_solver_items, solver_resource_exhausted, sup,
};
use crate::control::inventory::SolverWork;
use crate::Result;
use std::collections::BTreeMap;

/// What a used reduction did: kept for the release's diagnostics.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReductionReport {
    pub fast_rows: usize,
    pub slow_rows: usize,
    pub nonzeros_before: usize,
    pub nonzeros_after: usize,
    /// The largest structural span bound over the nodes (A or B).
    pub structural_error: f64,
    /// Estimated sparse work of the unreduced and reduced solves.
    pub unreduced_work: f64,
    pub reduced_work: f64,
}

/// One eliminated state: its exit rate at elimination time, its exits to
/// states still present then, and its F predecessors then (to replay a
/// right-hand side through the same elimination).
struct Eliminated {
    state: usize,
    exit: f64,
    out: Vec<(usize, f64)>,
    fast_predecessors: Vec<(usize, f64)>,
}

/// The exact sparse elimination of F with its by-products.
pub(super) struct Elimination {
    fast: Vec<bool>,
    order: Vec<Eliminated>,
    /// Reduced rows of every compact state that changed (S rows with an
    /// edge into F); other S rows keep their original row.
    changed: BTreeMap<usize, BTreeMap<usize, f64>>,
    /// Folded reward rates (S rows: b_red) and folded time rates
    /// (S rows: 1 + Σ_f L_sf ℓ_f).
    reward: Vec<f64>,
    time: Vec<f64>,
    work: f64,
}

impl Elimination {
    /// Replay the forward elimination on a right-hand side r over F and
    /// back-substitute: w = A⁻¹ r on F (zero elsewhere).
    pub(super) fn solve(&self, rhs: &[f64]) -> Vec<f64> {
        let mut r = rhs.to_vec();
        for step in &self.order {
            let carried = r[step.state] / step.exit;
            for &(predecessor, rate) in &step.fast_predecessors {
                r[predecessor] += rate * carried;
            }
        }
        let mut w = vec![0.0; rhs.len()];
        for step in self.order.iter().rev() {
            let mut value = r[step.state] / step.exit;
            for &(target, rate) in &step.out {
                if self.fast[target] {
                    value += rate / step.exit * w[target];
                }
            }
            w[step.state] = value;
        }
        w
    }

    /// The exit law X (sparse rows over S) of every F state.
    fn exit_law(&self, d: usize) -> Vec<Vec<(usize, f64)>> {
        let mut law: Vec<Vec<(usize, f64)>> = vec![Vec::new(); d];
        for step in self.order.iter().rev() {
            let mut row: BTreeMap<usize, f64> = BTreeMap::new();
            for &(target, rate) in &step.out {
                let share = rate / step.exit;
                if self.fast[target] {
                    for &(slow, mass) in &law[target] {
                        *row.entry(slow).or_insert(0.0) += share * mass;
                    }
                } else {
                    *row.entry(target).or_insert(0.0) += share;
                }
            }
            law[step.state] = row.into_iter().collect();
        }
        law
    }
}

/// The fast candidates: one per gap of the sorted distinct positive
/// departures, the largest neighbour ratio first.
fn candidates(departure: &[f64]) -> Vec<f64> {
    let mut rates: Vec<f64> = departure.iter().copied().filter(|rate| *rate > 0.0).collect();
    rates.sort_by(|a, b| b.total_cmp(a));
    rates.dedup();
    let mut gaps: Vec<(f64, f64)> = rates.windows(2).map(|pair| (pair[0] / pair[1], pair[0])).collect();
    // An absorbing state is infinitely slower than every transient one.
    if let Some(&slowest) = rates.last()
        && departure.contains(&0.0)
    {
        gaps.push((f64::INFINITY, slowest));
    }
    gaps.sort_by(|a, b| b.0.total_cmp(&a.0));
    gaps.into_iter().map(|(_, threshold)| threshold).collect()
}

/// The transient part of {i: departure ≥ threshold}: the states that reach
/// a slow state through the candidate set.
fn transient_block(sub: &Available, departure: &[f64], threshold: f64) -> Vec<bool> {
    let d = sub.index.len();
    let candidate: Vec<bool> = departure.iter().map(|rate| *rate >= threshold).collect();
    let mut predecessors: Vec<Vec<usize>> = vec![Vec::new(); d];
    let mut fast = vec![false; d];
    let mut stack = Vec::new();
    for i in 0..d {
        for entry in sub.row_start[i]..sub.row_start[i + 1] {
            let j = sub.column[entry];
            if sub.rate[entry] > 0.0 {
                predecessors[j].push(i);
                if candidate[i] && !candidate[j] && !fast[i] {
                    fast[i] = true;
                    stack.push(i);
                }
            }
        }
    }
    while let Some(j) = stack.pop() {
        for &i in &predecessors[j] {
            if candidate[i] && !fast[i] {
                fast[i] = true;
                stack.push(i);
            }
        }
    }
    fast
}

/// Sparse work of one uncontracted uniformization: Λs steps of the step
/// charge (nonzeros + rows·(1 + nodes)).
fn solve_work(rate: f64, seconds: f64, nonzeros: usize, rows: usize, nodes: usize) -> f64 {
    rate * seconds * (nonzeros as f64 + rows as f64 * (1.0 + nodes as f64))
}

/// Eliminate `fast`, stopping (None) once its own work, plus the cheapest
/// possible reduced solve, reaches the unreduced estimate.
fn eliminate(
    sub: &Available, fast: &[bool], reward: &[f64], allowance: f64, work: &mut dyn SolverWork,
) -> Result<Option<Elimination>> {
    let d = sub.index.len();
    let mut rows: Vec<Option<BTreeMap<usize, f64>>> = vec![None; d];
    let mut predecessors: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new(); d];
    let mut touched = 0usize;
    for i in 0..d {
        let into_fast = (sub.row_start[i]..sub.row_start[i + 1]).any(|entry| fast[sub.column[entry]]);
        if fast[i] || into_fast {
            let row: BTreeMap<usize, f64> = (sub.row_start[i]..sub.row_start[i + 1])
                .filter(|&entry| sub.rate[entry] > 0.0)
                .map(|entry| (sub.column[entry], sub.rate[entry])).collect();
            for (&j, &rate) in &row {
                if fast[j] {
                    predecessors[j].insert(i, rate);
                }
            }
            touched += row.len();
            rows[i] = Some(row);
        }
    }
    reserve_solver_items::<(usize, f64)>(work, touched.saturating_mul(2))?;
    // Static Markowitz order: fewest in × out products first.
    let mut order: Vec<usize> = (0..d).filter(|&i| fast[i]).collect();
    order.sort_by_key(|&f| (predecessors[f].len() * rows[f].as_ref().map_or(0, BTreeMap::len), f));
    let mut reward = reward.to_vec();
    let mut time = vec![1.0; d];
    let mut out = Elimination { fast: fast.to_vec(), order: Vec::with_capacity(order.len()), changed: BTreeMap::new(), reward: Vec::new(), time: Vec::new(), work: 0.0 };
    for f in order {
        let row = rows[f].take().ok_or("reduction state eliminated twice")?;
        // Subtraction-free pivot: the current exits of f.
        let exit: f64 = row.values().sum();
        if !(exit.is_finite() && exit > 0.0) {
            return Ok(None);
        }
        let incoming = std::mem::take(&mut predecessors[f]);
        let step = incoming.len().saturating_mul(row.len()).saturating_add(incoming.len() + row.len());
        out.work += step as f64;
        if out.work >= allowance {
            return Ok(None);
        }
        work.charge(step)?;
        reserve_solver_items::<(usize, f64)>(work, step)?;
        let (carried_reward, carried_time) = (reward[f] / exit, time[f] / exit);
        let mut fast_predecessors = Vec::new();
        for (&i, &rate_in) in &incoming {
            let target = rows[i].as_mut().ok_or("reduction predecessor row is missing")?;
            target.remove(&f);
            for (&j, &rate_out) in &row {
                if j == i {
                    // i → f → i returns: no transition of the reduced chain.
                    continue;
                }
                let added = rate_in * rate_out / exit;
                let entry = target.entry(j).or_insert(0.0);
                *entry += added;
                if fast[j] {
                    predecessors[j].insert(i, *entry);
                }
            }
            reward[i] += rate_in * carried_reward;
            time[i] += rate_in * carried_time;
            if fast[i] {
                fast_predecessors.push((i, rate_in));
            }
        }
        for &j in row.keys() {
            if fast[j] {
                predecessors[j].remove(&f);
            }
        }
        out.order.push(Eliminated { state: f, exit, out: row.into_iter().collect(), fast_predecessors });
    }
    for (i, row) in rows.into_iter().enumerate() {
        if let Some(row) = row
            && !fast[i]
        {
            out.changed.insert(i, row);
        }
    }
    out.reward = reward;
    out.time = time;
    Ok(Some(out))
}

/// The reduced slow chain as a compact CSR over the slow states.
fn reduced_rows(sub: &Available, elimination: &Elimination, rows: usize) -> (Available, Vec<usize>) {
    let d = sub.index.len();
    let mut slow_position = vec![usize::MAX; d];
    let slow: Vec<usize> = (0..d).filter(|&i| !elimination.fast[i]).collect();
    for (position, &i) in slow.iter().enumerate() {
        slow_position[i] = position;
    }
    let mut out = Available {
        index: slow.iter().map(|&i| sub.index[i]).collect(),
        position: vec![None; rows],
        row_start: vec![0],
        column: Vec::new(),
        rate: Vec::new(),
        diagonal: Vec::new(),
        longest_row: 0,
    };
    for (position, &i) in slow.iter().enumerate() {
        out.position[sub.index[i]] = Some(position);
        let start = out.column.len();
        let mut departure = 0.0;
        let mut entries: Vec<(usize, f64)> = match elimination.changed.get(&i) {
            Some(row) => row.iter().map(|(&j, &rate)| (j, rate)).collect(),
            None => (sub.row_start[i]..sub.row_start[i + 1]).map(|entry| (sub.column[entry], sub.rate[entry])).collect(),
        };
        entries.retain(|&(j, rate)| j != i && rate > 0.0);
        for (j, rate) in entries {
            out.column.push(slow_position[j]);
            out.rate.push(rate);
            departure += rate;
        }
        // Columns ascending (slow positions follow compact order).
        let mut pairs: Vec<(usize, f64)> = out.column[start..].iter().copied().zip(out.rate[start..].iter().copied()).collect();
        pairs.sort_by_key(|pair| pair.0);
        for (offset, (column, rate)) in pairs.into_iter().enumerate() {
            out.column[start + offset] = column;
            out.rate[start + offset] = rate;
        }
        out.longest_row = out.longest_row.max(out.column.len() - start);
        out.row_start.push(out.column.len());
        out.diagonal.push(-departure);
    }
    (out, slow)
}

/// (L v)_i = Σ_j L_ij (v_j − v_i) on a compact CSR, with its rounding.
fn generator_apply(sub: &Available, v: &[f64]) -> (Vec<f64>, f64) {
    let mut out = vec![0.0; v.len()];
    let mut error = 0.0_f64;
    for i in 0..v.len() {
        let mut sum = 0.0;
        let mut magnitude = 0.0;
        for entry in sub.row_start[i]..sub.row_start[i + 1] {
            let term = sub.rate[entry] * (v[sub.column[entry]] - v[i]);
            sum += term;
            magnitude += term.abs();
        }
        out[i] = sum;
        error = error.max(gamma_bound(sub.row_start[i + 1] - sub.row_start[i] + 2) * magnitude);
    }
    (out, error)
}

/// The fast–slow reduction of one segment, or None (F = ∅).
pub(super) fn evaluate_reduced(segment: &Segment<'_>, checked: &Checked, work: &mut dyn SolverWork) -> Result<Option<CenteredValues>> {
    match try_reduce(segment, checked, work) {
        Ok(found) => Ok(found.map(|(values, _)| values)),
        Err(reason) if solver_resource_exhausted(&reason) || reason.starts_with("Unknown") => Ok(None),
        Err(reason) => Err(reason),
    }
}

pub(super) fn try_reduce(
    segment: &Segment<'_>, checked: &Checked, work: &mut dyn SolverWork,
) -> Result<Option<(CenteredValues, ReductionReport)>> {
    let rows = segment.rows;
    let n = rows.len();
    let seconds = segment.nodes[segment.nodes.len() - 1];
    if seconds == 0.0 || checked.columns != 1 {
        return Ok(None);
    }
    reserve_solver_items::<f64>(work, checked.items)?;
    let sub = available(rows, segment.terminal_available)?;
    let d = sub.index.len();
    if d < 2 {
        return Ok(None);
    }
    work.charge(sub.column.len() + d)?;
    let departure: Vec<f64> = sub.diagonal.iter().map(|value| -value).collect();
    let largest = departure.iter().copied().fold(0.0_f64, f64::max);
    if largest == 0.0 {
        return Ok(None);
    }
    let nodes = segment.nodes.len();
    let unreduced = solve_work(super::minimal_safe_rate(largest)?, seconds, sub.column.len(), d, nodes);
    let reward: Vec<f64> = sub.index.iter().map(|&i| rows.reward[i].midpoint()).collect();
    let half = sub.index.iter().map(|&i| rows.reward[i].width() / 2.0).fold(0.0_f64, f64::max) * (1.0 + 2.0 * EPS);
    let terminal: Vec<f64> = sub.index.iter().map(|&i| segment.terminal[i]).collect();
    for threshold in candidates(&departure) {
        let fast = transient_block(&sub, &departure, threshold);
        let fast_count = fast.iter().filter(|&&f| f).count();
        if fast_count == 0 || fast_count == d {
            continue;
        }
        // The cheapest reduced solve: slow-to-slow nonzeros only, at the
        // largest slow departure (reduced departures are never larger).
        let slow_departure = (0..d).filter(|&i| !fast[i]).map(|i| departure[i]).fold(0.0_f64, f64::max);
        let slow_nonzeros = (0..d).filter(|&i| !fast[i])
            .map(|i| (sub.row_start[i]..sub.row_start[i + 1]).filter(|&entry| !fast[sub.column[entry]]).count())
            .sum::<usize>();
        let cheapest = if slow_departure == 0.0 { 0.0 } else {
            solve_work(super::minimal_safe_rate(slow_departure)?, seconds, slow_nonzeros, d - fast_count, nodes)
        };
        // Recovery: every node reads each F state's exit law once.
        let allowance = unreduced - cheapest;
        if !(allowance > 0.0) {
            continue;
        }
        let Some(elimination) = eliminate(&sub, &fast, &reward, allowance, work)? else { continue };
        let (reduced, slow) = reduced_rows(&sub, &elimination, n);
        let reduced_departure = reduced.diagonal.iter().map(|value| -value).fold(0.0_f64, f64::max);
        let exit_law = elimination.exit_law(d);
        let recovery = exit_law.iter().map(Vec::len).sum::<usize>() as f64 * nodes as f64;
        let reduced_work = if reduced_departure == 0.0 { 0.0 } else {
            solve_work(super::minimal_safe_rate(reduced_departure)?, seconds, reduced.column.len(), slow.len(), nodes)
        } + elimination.work + recovery;
        if !(reduced_work < unreduced) {
            continue;
        }
        work.charge(recovery as usize)?;
        if let Some(found) = verified(segment, &sub, &elimination, &exit_law, &reduced, &slow, &reward, half, &terminal, checked, work)? {
            let (values, structural) = found;
            let report = ReductionReport {
                fast_rows: fast_count, slow_rows: slow.len(), nonzeros_before: sub.column.len(), nonzeros_after: reduced.column.len(),
                structural_error: structural, unreduced_work: unreduced, reduced_work,
            };
            return Ok(Some((values, report)));
        }
    }
    Ok(None)
}

/// The checks of §5.0 on one elimination, the structural bounds, the
/// reduced solve and the recovery. None: the bound misses the budget.
#[allow(clippy::too_many_arguments)]
fn verified(
    segment: &Segment<'_>, sub: &Available, elimination: &Elimination, exit_law: &[Vec<(usize, f64)>],
    reduced: &Available, slow: &[usize], reward: &[f64], half: f64, terminal: &[f64], checked: &Checked,
    work: &mut dyn SolverWork,
) -> Result<Option<(CenteredValues, f64)>> {
    let d = sub.index.len();
    let fast = &elimination.fast;
    let ones: Vec<f64> = (0..d).map(|i| if fast[i] { 1.0 } else { 0.0 }).collect();
    let b_fast: Vec<f64> = (0..d).map(|i| if fast[i] { reward[i] } else { 0.0 }).collect();
    let stay = elimination.solve(&ones);
    let accrued = elimination.solve(&b_fast);
    // X ≥ 0, ℓ ≥ 0 and X1 = 1 up to the elimination's rounding.
    let depth = elimination.order.len() + sub.longest_row + 4;
    let row_rounding = gamma_bound(depth.saturating_mul(sub.longest_row.max(1)));
    let mut mass_defect = 0.0_f64;
    for i in (0..d).filter(|&i| fast[i]) {
        if exit_law[i].iter().any(|&(_, mass)| !(mass.is_finite() && mass >= 0.0)) || !(stay[i].is_finite() && stay[i] >= 0.0)
            || !accrued[i].is_finite()
        {
            return Ok(None);
        }
        let total: f64 = exit_law[i].iter().map(|(_, mass)| mass).sum();
        mass_defect = mass_defect.max((total - 1.0).abs());
    }
    if mass_defect > row_rounding * 4.0 {
        return Ok(None);
    }
    // Linear residuals against the original rows: r_X = A X − L_FS,
    // r_y = A y − b_F (the A ℓ = 1 residual enters only through ℓ's use in
    // a bound that is itself an upper estimate, so it is folded in by the
    // outward factor below).
    let mut residual_x = 0.0_f64;
    let mut residual_y = 0.0_f64;
    for i in (0..d).filter(|&i| fast[i]) {
        let mut row: BTreeMap<usize, f64> = BTreeMap::new();
        let mut accrued_row = departure_of(sub, i) * accrued[i] - reward[i];
        for &(slow_state, mass) in &exit_law[i] {
            *row.entry(slow_state).or_insert(0.0) += departure_of(sub, i) * mass;
        }
        for entry in sub.row_start[i]..sub.row_start[i + 1] {
            let (j, rate) = (sub.column[entry], sub.rate[entry]);
            if fast[j] {
                for &(slow_state, mass) in &exit_law[j] {
                    *row.entry(slow_state).or_insert(0.0) -= rate * mass;
                }
                accrued_row -= rate * accrued[j];
            } else {
                *row.entry(j).or_insert(0.0) -= rate;
            }
        }
        work.charge(row.len() + 1)?;
        residual_x = residual_x.max(row.values().map(|value| value.abs()).sum());
        residual_y = residual_y.max(accrued_row.abs());
    }
    let seconds = segment.nodes[segment.nodes.len() - 1];
    // Reduced reward b_red = b_S + L_SF y (folded) and k = L_red G_S + b_red.
    let slow_terminal: Vec<f64> = slow.iter().map(|&i| terminal[i]).collect();
    let slow_reward: Vec<f64> = slow.iter().map(|&i| elimination.reward[i]).collect();
    let (lg, lg_error) = generator_apply(reduced, &slow_terminal);
    let k: Vec<f64> = lg.iter().zip(&slow_reward).map(|(a, b)| a + b).collect();
    let (h, h_error) = generator_apply(reduced, &k);
    let k_up = k.iter().copied().fold(0.0_f64, f64::max) + lg_error + 2.0 * EPS * sup(&k);
    let k_down = k.iter().map(|value| -value).fold(0.0_f64, f64::max) + lg_error + 2.0 * EPS * sup(&k);
    let k_sup = k_up.max(k_down);
    let h_sup = sup(&h) + h_error + 2.0 * EPS * sup(&h);
    let stay_max = (0..d).filter(|&i| fast[i]).map(|i| stay[i]).fold(0.0_f64, f64::max) * (1.0 + row_rounding);
    let kappa = slow.iter().map(|&i| elimination.time[i] - 1.0).fold(0.0_f64, f64::max).max(0.0) * (1.0 + row_rounding);
    // A priori sup of the centered slow values: span(G_S) + s·span(b_red).
    let value_sup = span_of(&slow_terminal) + seconds * span_of(&slow_reward);
    let rho = (residual_x * value_sup + residual_y + mass_defect * value_sup) * (1.0 + 4.0 * EPS);
    // e(0): G − Ṽ(0), zero on S; z(0)_F = −A⁻¹(X k).
    let recovered_terminal = recover(exit_law, &slow_terminal, slow, &accrued, fast, d);
    let mut x_k = vec![0.0; d];
    let slow_position: BTreeMap<usize, usize> = slow.iter().enumerate().map(|(position, &i)| (i, position)).collect();
    for i in (0..d).filter(|&i| fast[i]) {
        x_k[i] = exit_law[i].iter().map(|&(j, mass)| mass * k[slow_position[&j]]).sum();
    }
    let w = elimination.solve(&x_k);
    let (mut e0_low, mut e0_high, mut f0_low, mut f0_high) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    for i in (0..d).filter(|&i| fast[i]) {
        let e0 = terminal[i] - recovered_terminal[i];
        let f0 = e0 + w[i];
        (e0_low, e0_high) = (e0_low.min(e0), e0_high.max(e0));
        (f0_low, f0_high) = (f0_low.min(f0), f0_high.max(f0));
    }
    let bound_rounding = |value: f64| value * (1.0 + gamma_bound(depth + 8)) + 8.0 * EPS * (sup(terminal) + sup(&accrued) + seconds * k_sup);
    let structural = |s: f64| -> f64 {
        let a = (e0_high - e0_low) + s * (k_up + k_down) + 2.0 * s * rho;
        let b = (f0_high - f0_low) + stay_max * (k_up + k_down)
            + 2.0 * s * (kappa * k_sup).max(stay_max * h_sup) + 2.0 * s * rho;
        bound_rounding(a.min(b))
    };
    // The reward enclosure: b_red moves by at most (1 + κ)·half, a
    // recovered F value by at most ℓ_max·half more.
    let enclosure_recovery = 2.0 * stay_max * half;
    let recovery_rounding = gamma_bound(sub.longest_row.max(1) * depth + 4) * 2.0 * (value_sup + sup(&accrued));
    let worst = segment.nodes.iter().map(|&s| structural(s)).fold(0.0_f64, f64::max);
    let numeric_budget = (segment.budget - worst - enclosure_recovery - recovery_rounding) * (1.0 - 8.0 * EPS);
    if !(numeric_budget > 0.0) {
        return Ok(None);
    }
    let strip = Strip {
        nodes: segment.nodes, budget: numeric_budget, terminal_span_error: segment.terminal_span_error, rows: segment.rows.len(),
    };
    let mut solved = propagate_compact(reduced, &strip, &slow_terminal, vec![(slow_reward, half * (1.0 + kappa))], checked.items, work)?;
    let solved = solved.pop().ok_or("missing reduced value column")?;
    let mut nodes = Vec::with_capacity(solved.nodes.len());
    for node in solved.nodes {
        let slow_values: Vec<f64> = slow.iter().map(|&i| node.values[sub.index[i]]).collect();
        let full = recover(exit_law, &slow_values, slow, &accrued, fast, d);
        let mut values = vec![0.0; segment.rows.len()];
        for (compact, &row) in sub.index.iter().enumerate() {
            values[row] = full[compact];
        }
        let span_error = (node.span_error + structural(node.seconds) + enclosure_recovery + recovery_rounding) * (1.0 + 4.0 * EPS);
        if !(span_error <= segment.budget) {
            return Ok(None);
        }
        nodes.push(NodeValue { seconds: node.seconds, values, span_error });
    }
    let mut mask = vec![false; segment.rows.len()];
    for &row in &sub.index {
        mask[row] = true;
    }
    Ok(Some((CenteredValues { available: mask, nodes }, worst)))
}

fn departure_of(sub: &Available, i: usize) -> f64 {
    -sub.diagonal[i]
}

fn span_of(values: &[f64]) -> f64 {
    super::span(values)
}

/// Ṽ_F = X Ṽ_S + y, Ṽ_S kept, in compact order.
fn recover(exit_law: &[Vec<(usize, f64)>], slow_values: &[f64], slow: &[usize], accrued: &[f64], fast: &[bool], d: usize) -> Vec<f64> {
    let mut full = vec![0.0; d];
    for (position, &i) in slow.iter().enumerate() {
        full[i] = slow_values[position];
    }
    for i in (0..d).filter(|&i| fast[i]) {
        full[i] = exit_law[i].iter().map(|&(j, mass)| mass * full[j]).sum::<f64>() + accrued[i];
    }
    full
}
