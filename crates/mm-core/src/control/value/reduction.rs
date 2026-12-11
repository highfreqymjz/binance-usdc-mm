//! Verified fast–slow reduction, the one solver's preprocessing (final
//! design §5.0; #407 A2).
//!
//! A fast transient block F of the available closed subsystem, S the rest,
//! A = −L_FF. F is eliminated state by state without subtraction (GTH
//! form: every pivot is the current sum of exit rates, every update a sum
//! of nonnegative terms) on F's own rows only. Replaying that elimination
//! solves
//!
//!   A X = L_FS,   A y = b_F,   A ℓ = 1
//!
//! with no explicit inverse: X̂ the exit law, ŷ the net reward and ℓ̂ the
//! expected stay accumulated before the exit. The slow chain is built from
//! those computed solutions on one rounding path, L_red = L_SS + L_SF X̂,
//! b_red = b_S + L_SF ŷ, κ_s = Σ_f L_sf ℓ̂_f, and the recovery is
//! Ṽ_F = X̂ Ṽ_S + ŷ. It is a quasi-stationary approximation, not an exact
//! finite-horizon elimination: ℓ is real time the slow chain does not see.
//! The recovered strip is checked against the ORIGINAL L, b, G
//! (e = V − Ṽ, e' = L e + R, R = b + L Ṽ − ∂_s Ṽ, Ṽ centered on one anchor):
//!
//!   span(e(s)) ≤ span(e(0)) + ∫₀ˢ span(R(v)) dv.
//!
//! For the exact reduced solution, with k = L_red G_S + b_red,
//! R_S = c'(v)1 (the anchor's drift) and
//! R_F = −r_X Ṽ_S − r_y − X̂ Ṽ_S'(v) (+ the anchor drift),
//! r_X = A X̂ − L_FS, r_y = A ŷ − b_F the residuals on the original rows.
//! Ṽ_S'(v) = e^{vL_red} k stays in [min k, max k] and a row of X̂ sums to
//! σ_f, so with ρ = sup|r_X|₁·sup|Ṽ_S| + sup|r_y| + max|σ_f − 1|·sup|k|:
//!
//!   (A) span(e(s)) ≤ span(G − Ṽ(0)) + s (max(0, max k) + max(0, −min k)) + 2 s ρ.
//!
//! A second bound removes the quasi-static part: z_S = 0, z_F = A⁻¹R_F
//! (main part), f = e − z, f' = L f + [L_SF z_F; 0] − z', and with
//! κ = max_s Σ_f L_sf ℓ_f (the stay in F per unit of slow time), ℓ_max and
//! h = L_red k:
//!
//!   (B) span(e(s)) ≤ span(e(0) − z(0)) + ℓ_max (max(0, max k) + max(0, −min k))
//!                    + 2 s max(κ sup|k|, ℓ_max sup|h|) + 2 s ρ.
//!
//! The true ℓ is bounded through its own residual r_ℓ = A ℓ̂ − 1:
//! |A⁻¹r_ℓ| ≤ sup|r_ℓ| A⁻¹1, so ℓ ≤ ℓ̂/(1 − sup|r_ℓ|) componentwise (and κ
//! likewise). Every residual is computed with its own rounding bound. The
//! smaller of (A) and (B) is used; the reduced solve's numerical error
//! (tails, rounding, carried terminal error) is added once, then the
//! recovery's rounding and recentering on the unreduced solve's anchor.
//!
//! Resources (§5.0, §7): the work of every attempt — departure scan,
//! candidate scans, elimination, exit laws, slow rows — is accumulated
//! across candidates, each piece admitted (memory reserved, work charged)
//! before it is allocated, and the attempts stop once the work spent plus
//! the cheapest possible reduced solve reaches the unreduced estimate. The
//! reduced solve runs only if the whole reduced cost is below it, and only
//! after the structural bound has left room in the budget. Once it runs,
//! its result is kept even when the resources end first: a partial value
//! with its valid total bound (§5.1), never replaced by an unreduced solve
//! that has no resources left. Otherwise F = ∅.
//!
//! Candidates come from the actual departure rates: on the sorted distinct
//! positive departures, each gap between neighbours separates a faster set,
//! ranked by the ratio of the neighbouring exit times; the set of every
//! transient state (an absorbing state is infinitely slow) is ranked by the
//! horizon in units of its slowest exit time, s·q_min. No fixed rate
//! threshold is used. States that cannot leave the candidate set (a closed
//! class or an absorbing state inside it: A singular) stay slow.

use super::{
    Available, CenteredValues, Checked, EPS, Mixing, NodeValue, Segment, Strip, available, gamma_bound, propagate_compact,
    reserve_solver_items, sup,
};
use crate::control::inventory::{ResourceRefusal, SolverWork};
use crate::Result;
use std::collections::BTreeMap;

/// Measured sparse work per second of earlier pieces on the same rows,
/// available set and strip length (`value::ReductionMemo`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Measured {
    /// A plain unreduced solve's.
    pub unreduced: Option<f64>,
    /// A whole reduced evaluation's.
    pub reduced: Option<f64>,
}

/// What a used reduction did: kept with the published piece.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReductionReport {
    pub fast_rows: usize,
    pub slow_rows: usize,
    pub nonzeros_before: usize,
    pub nonzeros_after: usize,
    /// The largest structural span bound over the nodes (A or B), USDC.
    pub structural_error: f64,
    /// Estimated sparse work of the unreduced solve, and of the reduced
    /// solve plus everything the attempts spent.
    pub unreduced_work: f64,
    pub reduced_work: f64,
    /// Remaining seconds solved with the full generator before the handoff
    /// to the reduced chain (0: no boundary layer was solved apart).
    pub handoff_seconds: f64,
    /// The full part's span error at the handoff, carried once into the
    /// reduced chain as its terminal error (USDC; 0 without a handoff).
    pub handoff_error: f64,
}

impl ReductionReport {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.fast_rows == 0 || self.slow_rows == 0
            || [self.structural_error, self.unreduced_work, self.reduced_work, self.handoff_seconds, self.handoff_error].iter().any(|value| !(value.is_finite() && *value >= 0.0))
            || self.reduced_work >= self.unreduced_work
        {
            return Err("invalid reduction report".into());
        }
        Ok(())
    }
}

/// Why a segment was solved unreduced (F = ∅): the furthest stage an
/// attempt reached, in the order of the stages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) enum ReductionRefusal {
    /// Nothing to reduce: no remaining time, no transition, fewer than two
    /// rows, or a moment column (never reduced, §5.4).
    NotApplicable,
    /// The unreduced solve costs less than one scan of the rows.
    CheaperUnreduced,
    /// No departure gap gives time-scale evidence for a fast set.
    NoTimeScaleEvidence,
    /// No candidate set is a proper transient block.
    NoTransientBlock,
    /// The estimated reduced work is not below the unreduced estimate.
    NotEconomic,
    /// A check on X, ℓ or the residuals failed.
    ChecksFailed,
    /// The structural bound leaves no room in the span budget.
    BoundOverBudget,
    /// The memory admission refused a buffer only the attempt needs
    /// (elimination fill, the prepared blocks, the slow chain) while work
    /// and time remain: the unreduced solve, whose rows were admitted at
    /// the attempt's start, runs instead.
    AttemptMemory,
    /// A row or value the attempt read was Unknown (a numerically
    /// unresolved or unsupported input), apart from the resources.
    Unknown,
}

/// The reduction outcome of one solve.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum ReductionOutcome {
    Used(ReductionReport),
    Refused(ReductionRefusal),
}

impl ReductionOutcome {
    #[cfg(test)]
    pub(crate) fn is_used(&self) -> bool {
        matches!(self, Self::Used(_))
    }

    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Used(report) => report.validate(),
            Self::Refused(_) => Ok(()),
        }
    }
}

/// One eliminated state: its exit rate at elimination time, its exits to
/// states still present then, and its F predecessors then.
struct Eliminated {
    state: usize,
    exit: f64,
    out: Vec<(usize, f64)>,
    fast_predecessors: Vec<(usize, f64)>,
}

/// The elimination of F on F's rows.
struct Elimination {
    fast: Vec<bool>,
    order: Vec<Eliminated>,
}

impl Elimination {
    /// Replay the forward elimination on a right-hand side r over F and
    /// back-substitute: w = A⁻¹ r on F (zero elsewhere).
    fn solve(&self, rhs: &[f64]) -> Vec<f64> {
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

    /// The exit law X̂ (sparse rows over S) of every F state, each row
    /// admitted before it is built; adds its work to `spent`.
    fn exit_law(&self, d: usize, spent: &mut f64, work: &mut dyn SolverWork) -> Result<Vec<Vec<(usize, f64)>>> {
        let mut law: Vec<Vec<(usize, f64)>> = vec![Vec::new(); d];
        for step in self.order.iter().rev() {
            let size: usize = step.out.iter().map(|&(target, _)| if self.fast[target] { law[target].len() } else { 1 }).sum();
            reserve_solver_items::<(usize, f64)>(work, size.saturating_mul(2))?;
            work.charge(size + 1)?;
            *spent += (size + 1) as f64;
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
        Ok(law)
    }
}

/// The fast candidates, strongest time-scale evidence first (module doc).
fn candidates(departure: &[f64], seconds: f64) -> Vec<f64> {
    let mut rates: Vec<f64> = departure.iter().copied().filter(|rate| *rate > 0.0).collect();
    rates.sort_by(|a, b| b.total_cmp(a));
    rates.dedup();
    let mut gaps: Vec<(f64, f64)> = rates.windows(2).map(|pair| (pair[0] / pair[1], pair[0])).collect();
    if let Some(&slowest) = rates.last()
        && departure.contains(&0.0)
        && slowest * seconds > 1.0
    {
        gaps.push((slowest * seconds, slowest));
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

/// Eliminate F on F's rows, admitting each step before it allocates.
/// None once its work reaches `allowance`.
fn eliminate(sub: &Available, fast: &[bool], allowance: f64, spent: &mut f64, work: &mut dyn SolverWork) -> Result<Option<Elimination>> {
    let d = sub.index.len();
    let entries: usize = (0..d).filter(|&i| fast[i]).map(|i| sub.row_start[i + 1] - sub.row_start[i]).sum();
    let count = fast.iter().filter(|&&f| f).count();
    reserve_solver_items::<(usize, f64)>(work, entries.saturating_mul(2).saturating_add(d))?;
    work.charge(entries + count)?;
    *spent += (entries + count) as f64;
    let mut rows: Vec<Option<BTreeMap<usize, f64>>> = vec![None; d];
    let mut predecessors: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new(); d];
    for i in (0..d).filter(|&i| fast[i]) {
        let row: BTreeMap<usize, f64> = (sub.row_start[i]..sub.row_start[i + 1])
            .filter(|&entry| sub.rate[entry] > 0.0)
            .map(|entry| (sub.column[entry], sub.rate[entry])).collect();
        for (&j, &rate) in &row {
            if fast[j] {
                predecessors[j].insert(i, rate);
            }
        }
        rows[i] = Some(row);
    }
    // Static Markowitz order: fewest in × out products first.
    let mut order: Vec<usize> = (0..d).filter(|&i| fast[i]).collect();
    order.sort_by_key(|&f| (predecessors[f].len() * rows[f].as_ref().map_or(0, BTreeMap::len), f));
    let mut out = Elimination { fast: fast.to_vec(), order: Vec::with_capacity(order.len()) };
    for f in order {
        let row = rows[f].take().ok_or("reduction state eliminated twice")?;
        // Subtraction-free pivot: the current exits of f.
        let exit: f64 = row.values().sum();
        if !(exit.is_finite() && exit > 0.0) {
            return Ok(None);
        }
        let incoming = std::mem::take(&mut predecessors[f]);
        let step = incoming.len().saturating_mul(row.len()).saturating_add(incoming.len() + row.len());
        if *spent + step as f64 >= allowance {
            return Ok(None);
        }
        reserve_solver_items::<(usize, f64)>(work, step)?;
        work.charge(step)?;
        *spent += step as f64;
        let mut fast_predecessors = Vec::with_capacity(incoming.len());
        for (&i, &rate_in) in &incoming {
            let target = rows[i].as_mut().ok_or("reduction predecessor row is missing")?;
            target.remove(&f);
            for (&j, &rate_out) in &row {
                if j == i {
                    // i → f → i returns: no transition of the reduced chain.
                    continue;
                }
                let entry = target.entry(j).or_insert(0.0);
                *entry += rate_in * rate_out / exit;
                if fast[j] {
                    predecessors[j].insert(i, *entry);
                }
            }
            fast_predecessors.push((i, rate_in));
        }
        for &j in row.keys() {
            if fast[j] {
                predecessors[j].remove(&f);
            }
        }
        out.order.push(Eliminated { state: f, exit, out: row.into_iter().collect(), fast_predecessors });
    }
    Ok(Some(out))
}

/// The slow chain from the computed solutions (one rounding path):
/// L_red = L_SS + L_SF X̂ (a return s → F → s is no transition),
/// b_red = b_S + L_SF ŷ, κ̂_s = Σ_f L_sf ℓ̂_f.
struct Slow {
    rows: Available,
    states: Vec<usize>,
    reward: Vec<f64>,
    kappa: f64,
}

fn slow_chain(
    sub: &Available, fast: &[bool], exit_law: &[Vec<(usize, f64)>], accrued: &[f64], stay: &[f64], reward: &[f64],
    total_rows: usize, spent: &mut f64, work: &mut dyn SolverWork,
) -> Result<Slow> {
    let d = sub.index.len();
    let states: Vec<usize> = (0..d).filter(|&i| !fast[i]).collect();
    let mut position = vec![usize::MAX; d];
    for (slot, &i) in states.iter().enumerate() {
        position[i] = slot;
    }
    let size: usize = states.iter().map(|&i| (sub.row_start[i]..sub.row_start[i + 1])
        .map(|entry| if fast[sub.column[entry]] { exit_law[sub.column[entry]].len() } else { 1 }).sum::<usize>()).sum();
    reserve_solver_items::<(usize, f64)>(work, size.saturating_mul(2).saturating_add(total_rows + 4 * states.len()))?;
    work.charge(size + states.len())?;
    *spent += (size + states.len()) as f64;
    let mut out = Available {
        index: states.iter().map(|&i| sub.index[i]).collect(),
        position: vec![None; total_rows],
        row_start: vec![0],
        column: Vec::new(),
        rate: Vec::new(),
        diagonal: Vec::new(),
        longest_row: 0,
    };
    let mut slow_reward = Vec::with_capacity(states.len());
    let mut kappa = 0.0_f64;
    for (slot, &s) in states.iter().enumerate() {
        out.position[sub.index[s]] = Some(slot);
        let mut row: BTreeMap<usize, f64> = BTreeMap::new();
        let (mut b, mut k) = (reward[s], 0.0);
        for entry in sub.row_start[s]..sub.row_start[s + 1] {
            let (j, rate) = (sub.column[entry], sub.rate[entry]);
            if !fast[j] {
                *row.entry(position[j]).or_insert(0.0) += rate;
                continue;
            }
            b += rate * accrued[j];
            k += rate * stay[j];
            for &(target, mass) in &exit_law[j] {
                if target != s {
                    *row.entry(position[target]).or_insert(0.0) += rate * mass;
                }
            }
        }
        let departure: f64 = row.values().sum();
        for (column, rate) in row {
            out.column.push(column);
            out.rate.push(rate);
        }
        out.longest_row = out.longest_row.max(out.column.len() - out.row_start[slot]);
        out.row_start.push(out.column.len());
        out.diagonal.push(-departure);
        slow_reward.push(b);
        kappa = kappa.max(k);
    }
    Ok(Slow { rows: out, states, reward: slow_reward, kappa })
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
/// A refusal; whether it is settled for these rows on this available set
/// and strip length (every candidate was tried and each failed on the rows
/// alone, or there was none); and the unreduced values when the attempt
/// already solved the whole segment with the full generator (a boundary
/// layer whose handoff never found room: that solve is the unreduced one,
/// and such a refusal depends on the terminal, so it is never settled).
pub(super) struct Refused {
    pub refusal: ReductionRefusal,
    pub settled: bool,
    pub unreduced: Option<CenteredValues>,
}

pub(super) fn evaluate_reduced(
    segment: &Segment<'_>, checked: &Checked, measured: Measured, work: &mut dyn SolverWork,
) -> Result<std::result::Result<CenteredValues, Refused>> {
    let mut refusal = ReductionRefusal::NotApplicable;
    let mut settled = false;
    let mut unreduced = None;
    let refused = work.refusals();
    match attempt(segment, checked, measured, &mut refusal, &mut settled, &mut unreduced, work) {
        Ok(Some((mut values, report))) => {
            values.reduction = ReductionOutcome::Used(report);
            Ok(Ok(values))
        }
        Ok(None) => Ok(Err(Refused { refusal, settled: settled && unreduced.is_none(), unreduced })),
        // Work or time exhausted ends the segment's solve (the unreduced
        // solve shares that budget; the release keeps its last complete
        // result). A memory refusal with work and time left refused a
        // buffer only the attempt needs: the unreduced solve runs.
        Err(reason) if work.refused_since(refused) => {
            if work.refusals().since(refused) == Some(ResourceRefusal::Memory)
                && work.remaining() > 0 && work.time_left().is_none_or(|left| !left.is_zero())
            {
                // The unreduced solve runs: this refusal is dealt with.
                work.recovered();
                Ok(Err(Refused { refusal: ReductionRefusal::AttemptMemory, settled: false, unreduced: None }))
            } else {
                Err(reason)
            }
        }
        Err(reason) if reason.starts_with("Unknown") => {
            Ok(Err(Refused { refusal: ReductionRefusal::Unknown, settled: false, unreduced: None }))
        }
        Err(reason) => Err(reason),
    }
}

#[cfg(test)]
pub(super) fn try_reduce(
    segment: &Segment<'_>, checked: &Checked, work: &mut dyn SolverWork,
) -> Result<Option<(CenteredValues, ReductionReport)>> {
    attempt(segment, checked, Measured::default(), &mut ReductionRefusal::NotApplicable, &mut false, &mut None, work)
}

/// `measured`: the sparse work per second earlier pieces of these rows on
/// the same available set and strip length actually took
/// (`value::ReductionMemo`): an unreduced solve's makes the unreduced
/// estimate the smaller of the uncontracted Λs·(…) and it (a reduction
/// must save against what the solve really costs); a whole reduced
/// evaluation's (attempt, elimination, checks, reduced solve, recovery)
/// that already reached the unreduced cost means no attempt.
///
/// `settled` is set when every candidate was tried and each failed on the
/// rows alone (or there was none): the refusal then holds for the same
/// rows, available set and strip length.
fn attempt(
    segment: &Segment<'_>, checked: &Checked, measured: Measured, refusal: &mut ReductionRefusal,
    settled: &mut bool, unreduced_values: &mut Option<CenteredValues>, work: &mut dyn SolverWork,
) -> Result<Option<(CenteredValues, ReductionReport)>> {
    *settled = false;
    let rows = segment.rows;
    let n = rows.len();
    let seconds = segment.nodes[segment.nodes.len() - 1];
    if seconds == 0.0 || checked.columns != 1 || rows.boundary_value.iter().any(Option::is_some) {
        return Ok(None);
    }
    let nonzeros = rows.column.len();
    // The departures alone, before any allocation: an unreduced solve
    // cheaper than one scan of the rows is never worth an attempt.
    let largest = (0..n).filter(|&i| rows.status[i] == super::RowStatus::Built).map(|i| -rows.diagonal[i]).fold(0.0_f64, f64::max);
    if largest == 0.0 {
        return Ok(None);
    }
    let nodes = segment.nodes.len();
    let estimate = solve_work(super::minimal_safe_rate(largest)?, seconds, nonzeros, n, nodes);
    let unreduced = measured.unreduced.map_or(estimate, |rate| estimate.min(rate * seconds));
    if measured.reduced.is_some_and(|rate| rate * seconds >= unreduced) {
        *refusal = ReductionRefusal::NotEconomic;
        return Ok(None);
    }
    let mut spent = (nonzeros + n) as f64;
    if spent >= unreduced {
        *refusal = ReductionRefusal::CheaperUnreduced;
        return Ok(None);
    }
    reserve_solver_items::<f64>(work, checked.items)?;
    work.charge(nonzeros + n)?;
    let sub = available(rows, segment.terminal_available)?;
    let d = sub.index.len();
    if d < 2 {
        return Ok(None);
    }
    let departure: Vec<f64> = sub.diagonal.iter().map(|value| -value).collect();
    let reward: Vec<f64> = sub.index.iter().map(|&i| rows.reward[i].midpoint()).collect();
    let half = sub.index.iter().map(|&i| rows.reward[i].width() / 2.0).fold(0.0_f64, f64::max) * (1.0 + 2.0 * EPS);
    let terminal: Vec<f64> = sub.index.iter().map(|&i| segment.terminal[i]).collect();
    *refusal = ReductionRefusal::NoTimeScaleEvidence;
    let stage = |at: ReductionRefusal, refusal: &mut ReductionRefusal| *refusal = (*refusal).max(at);
    // Every candidate tried, each refused on the rows alone, so far.
    let mut rows_only = true;
    for threshold in candidates(&departure, seconds) {
        let scan = sub.column.len() + 3 * d;
        if spent + scan as f64 >= unreduced {
            stage(ReductionRefusal::NotEconomic, refusal);
            return Ok(None);
        }
        reserve_solver_items::<usize>(work, scan)?;
        work.charge(scan)?;
        spent += scan as f64;
        let fast = transient_block(&sub, &departure, threshold);
        let fast_count = fast.iter().filter(|&&f| f).count();
        if fast_count == 0 || fast_count == d {
            stage(ReductionRefusal::NoTransientBlock, refusal);
            continue;
        }
        stage(ReductionRefusal::NotEconomic, refusal);
        // The cheapest reduced solve: slow-to-slow nonzeros only, at the
        // largest slow departure (reduced departures are never larger).
        let slow_departure = (0..d).filter(|&i| !fast[i]).map(|i| departure[i]).fold(0.0_f64, f64::max);
        let slow_nonzeros = (0..d).filter(|&i| !fast[i])
            .map(|i| (sub.row_start[i]..sub.row_start[i + 1]).filter(|&entry| !fast[sub.column[entry]]).count())
            .sum::<usize>();
        // The same measured basis as the unreduced side: a whole reduced
        // evaluation of these rows already measured caps the formula.
        let cheapest = if slow_departure == 0.0 { 0.0 } else {
            let formula = solve_work(super::minimal_safe_rate(slow_departure)?, seconds, slow_nonzeros, d - fast_count, nodes);
            measured.reduced.map_or(formula, |rate| formula.min(rate * seconds))
        };
        if spent + cheapest >= unreduced {
            rows_only = false;
            continue;
        }
        let Some(elimination) = eliminate(&sub, &fast, unreduced - cheapest, &mut spent, work)? else {
            rows_only = false;
            continue;
        };
        if spent + cheapest >= unreduced {
            rows_only = false;
            continue;
        }
        let exit_law = elimination.exit_law(d, &mut spent, work)?;
        let mut this = ReductionRefusal::NotApplicable;
        let Some(prepared) = prepare(&sub, &elimination, &exit_law, &reward, n, &mut spent, work)? else {
            // A failed check of X̂, ℓ̂ or the residuals: the rows' refusal.
            stage(ReductionRefusal::ChecksFailed, refusal);
            continue;
        };
        if let Some(found) = verified(
            segment, &sub, &elimination, &exit_law, &prepared, half, &terminal, checked, unreduced, measured.reduced, &mut spent,
            &mut this, work,
        )? {
            return Ok(Some(found));
        }
        stage(this, refusal);
        // `verified` refused on economy or the bound, which depend on the
        // strip and its terminal, not on the rows alone.
        rows_only = false;
        // Only this candidate's own bound, at the terminal, calls for the
        // boundary layer (not a stage another candidate reached).
        if this == ReductionRefusal::BoundOverBudget {
            match handoff(
                segment, &sub, &elimination, &exit_law, &prepared, &reward, half, threshold, checked, unreduced, measured.reduced,
                &mut spent, work,
            )? {
                Handoff::Handed(values, report) => return Ok(Some((values, report))),
                Handoff::Unreduced(values) => {
                    *unreduced_values = Some(values);
                    return Ok(None);
                }
                Handoff::None => {}
            }
        }
        if spent >= unreduced {
            return Ok(None);
        }
    }
    *settled = rows_only;
    Ok(None)
}

/// The residuals of one F row against the original rows: (|r_X|₁, |r_y|,
/// |r_ℓ|, |σ − 1|), each with its own rounding bound.
fn residuals(sub: &Available, fast: &[bool], exit_law: &[Vec<(usize, f64)>], accrued: &[f64], stay: &[f64], reward: &[f64], i: usize) -> [f64; 4] {
    let exit = -sub.diagonal[i];
    let mut row: BTreeMap<usize, (f64, f64)> = BTreeMap::new();
    let mut add = |slow: usize, value: f64| {
        let slot = row.entry(slow).or_insert((0.0, 0.0));
        slot.0 += value;
        slot.1 += value.abs();
    };
    for &(slow, mass) in &exit_law[i] {
        add(slow, exit * mass);
    }
    let (mut y, mut y_magnitude) = (exit * accrued[i] - reward[i], (exit * accrued[i]).abs() + reward[i].abs());
    let (mut l, mut l_magnitude) = (exit * stay[i] - 1.0, (exit * stay[i]).abs() + 1.0);
    for entry in sub.row_start[i]..sub.row_start[i + 1] {
        let (j, rate) = (sub.column[entry], sub.rate[entry]);
        if fast[j] {
            for &(slow, mass) in &exit_law[j] {
                add(slow, -rate * mass);
            }
            y -= rate * accrued[j];
            y_magnitude += (rate * accrued[j]).abs();
            l -= rate * stay[j];
            l_magnitude += (rate * stay[j]).abs();
        } else {
            add(j, -rate);
        }
    }
    let terms = sub.row_start[i + 1] - sub.row_start[i] + exit_law[i].len() + 3;
    let gamma = gamma_bound(terms.saturating_mul(2));
    let r_x: f64 = row.values().map(|(value, magnitude)| value.abs() + gamma * magnitude).sum();
    let sigma: f64 = exit_law[i].iter().map(|(_, mass)| mass).sum();
    [
        r_x * (1.0 + gamma),
        y.abs() + gamma * y_magnitude,
        l.abs() + gamma * l_magnitude,
        (sigma - 1.0).abs() + gamma_bound(exit_law[i].len() + 1) * sigma,
    ]
}

/// The checks of §5.0 on one elimination, the structural bounds, the
/// economy check, the reduced solve and the recovery. None: the bound or
/// the work leaves no room.
#[allow(clippy::too_many_arguments)]
/// What a candidate's checks give independently of any terminal or strip:
/// ℓ̂ and ŷ, the residual bounds and the slow chain. Computed once per
/// candidate and read by every handoff time (`handoff`).
struct Prepared {
    stay: Vec<f64>,
    accrued: Vec<f64>,
    residual_x: f64,
    residual_y: f64,
    mass_defect: f64,
    stay_scale: f64,
    slow: Slow,
    replay: usize,
}

/// The candidate's terminal-free checks (X̂ ≥ 0, ℓ̂ ≥ 0, residuals) and its
/// slow chain; None when a check fails (a refusal of the rows).
fn prepare(
    sub: &Available, elimination: &Elimination, exit_law: &[Vec<(usize, f64)>], reward: &[f64], rows: usize,
    spent: &mut f64, work: &mut dyn SolverWork,
) -> Result<Option<Prepared>> {
    let d = sub.index.len();
    let fast = &elimination.fast;
    let ones: Vec<f64> = (0..d).map(|i| if fast[i] { 1.0 } else { 0.0 }).collect();
    let b_fast: Vec<f64> = (0..d).map(|i| if fast[i] { reward[i] } else { 0.0 }).collect();
    let replay = elimination.order.iter().map(|step| step.out.len() + step.fast_predecessors.len()).sum::<usize>();
    reserve_solver_items::<f64>(work, 3 * d)?;
    work.charge(3 * replay)?;
    *spent += (3 * replay) as f64;
    let stay = elimination.solve(&ones);
    let accrued = elimination.solve(&b_fast);
    let (mut residual_x, mut residual_y, mut residual_l, mut mass_defect) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    for i in (0..d).filter(|&i| fast[i]) {
        if exit_law[i].iter().any(|&(_, mass)| !(mass.is_finite() && mass >= 0.0)) || !(stay[i].is_finite() && stay[i] >= 0.0)
            || !accrued[i].is_finite()
        {
            return Ok(None);
        }
        let cost = sub.row_start[i + 1] - sub.row_start[i] + exit_law[i].len() + 1;
        work.charge(cost)?;
        *spent += cost as f64;
        let [x, y, l, sigma] = residuals(sub, fast, exit_law, &accrued, &stay, reward, i);
        residual_x = residual_x.max(x);
        residual_y = residual_y.max(y);
        residual_l = residual_l.max(l);
        mass_defect = mass_defect.max(sigma);
    }
    if !(residual_l < 1.0 && mass_defect < 1.0) {
        return Ok(None);
    }
    // ℓ ≤ ℓ̂/(1 − sup|r_ℓ|) componentwise (module doc).
    let stay_scale = 1.0 / (1.0 - residual_l) * (1.0 + 4.0 * EPS);
    let slow = slow_chain(sub, fast, exit_law, &accrued, &stay, reward, rows, spent, work)?;
    Ok(Some(Prepared { stay, accrued, residual_x, residual_y, mass_defect, stay_scale, slow, replay }))
}

/// The terminal-dependent part of §5.0 on one prepared candidate: the
/// economy, the structural bounds, the reduced solve and the recovery.
/// None: the work or the bound leaves no room.
#[allow(clippy::too_many_arguments)]
fn verified(
    segment: &Segment<'_>, sub: &Available, elimination: &Elimination, exit_law: &[Vec<(usize, f64)>],
    prepared: &Prepared, half: f64, terminal: &[f64], checked: &Checked, unreduced: f64, measured_reduced: Option<f64>,
    spent: &mut f64, refusal: &mut ReductionRefusal, work: &mut dyn SolverWork,
) -> Result<Option<(CenteredValues, ReductionReport)>> {
    let mut stage = |at: ReductionRefusal| *refusal = (*refusal).max(at);
    let d = sub.index.len();
    let fast = &elimination.fast;
    let Prepared { stay, accrued, residual_x, residual_y, mass_defect, stay_scale, slow, replay } = prepared;
    let (residual_x, residual_y, mass_defect, stay_scale, replay) = (*residual_x, *residual_y, *mass_defect, *stay_scale, *replay);
    let nodes_count = segment.nodes.len();
    let seconds = segment.nodes[nodes_count - 1];
    let reduced_departure = slow.rows.diagonal.iter().map(|value| -value).fold(0.0_f64, f64::max);
    let recovery = exit_law.iter().map(Vec::len).sum::<usize>() as f64 * nodes_count as f64;
    let reduced_solve = if reduced_departure == 0.0 { 0.0 } else {
        solve_work(super::minimal_safe_rate(reduced_departure)?, seconds, slow.rows.column.len(), slow.states.len(), nodes_count)
    };
    // Every remaining step of the reduced path is counted before the
    // decision (the z(0) replay below included), and the report carries
    // the same quantity the decision used. The measured basis of the
    // unreduced side, here too: a whole reduced evaluation of these rows
    // already measured caps the formula.
    let reduced_total = *spent + replay as f64 + reduced_solve + recovery;
    let reduced_total = measured_reduced.map_or(reduced_total, |rate| reduced_total.min(rate * seconds));
    if !(reduced_total < unreduced) {
        return Ok(None);
    }
    stage(ReductionRefusal::ChecksFailed);
    let slow_terminal: Vec<f64> = slow.states.iter().map(|&i| terminal[i]).collect();
    let (lg, lg_error) = generator_apply(&slow.rows, &slow_terminal);
    let k: Vec<f64> = lg.iter().zip(&slow.reward).map(|(a, b)| a + b).collect();
    let (h, h_error) = generator_apply(&slow.rows, &k);
    let k_rounding = lg_error + 2.0 * EPS * sup(&k);
    let k_up = k.iter().copied().fold(0.0_f64, f64::max) + k_rounding;
    let k_down = k.iter().map(|value| -value).fold(0.0_f64, f64::max) + k_rounding;
    let k_sup = k_up.max(k_down);
    let h_sup = sup(&h) + h_error + 2.0 * EPS * sup(&h);
    let stay_max = (0..d).filter(|&i| fast[i]).map(|i| stay[i]).fold(0.0_f64, f64::max) * stay_scale;
    let kappa = slow.kappa * stay_scale * (1.0 + gamma_bound(sub.longest_row + 2));
    // A priori sup of the centered slow values: span(G_S) + s·span(b_red).
    let value_sup = super::span(&slow_terminal) + seconds * super::span(&slow.reward);
    let rho = (residual_x * value_sup + residual_y + mass_defect * k_sup) * (1.0 + 4.0 * EPS);
    // e(0): G − Ṽ(0), zero on S; z(0)_F = −A⁻¹(X̂ k).
    let recovered_terminal = recover(exit_law, &slow_terminal, &slow.states, &accrued, fast, d);
    let mut slow_position = vec![usize::MAX; d];
    for (slot, &i) in slow.states.iter().enumerate() {
        slow_position[i] = slot;
    }
    let mut x_k = vec![0.0; d];
    for i in (0..d).filter(|&i| fast[i]) {
        x_k[i] = exit_law[i].iter().map(|&(j, mass)| mass * k[slow_position[j]]).sum();
    }
    work.charge(replay)?;
    *spent += replay as f64;
    let w = elimination.solve(&x_k);
    let (mut e0_low, mut e0_high, mut f0_low, mut f0_high) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    for i in (0..d).filter(|&i| fast[i]) {
        let e0 = terminal[i] - recovered_terminal[i];
        let f0 = e0 + w[i];
        (e0_low, e0_high) = (e0_low.min(e0), e0_high.max(e0));
        (f0_low, f0_high) = (f0_low.min(f0), f0_high.max(f0));
    }
    let depth = elimination.order.len() + sub.longest_row + 4;
    let bound_rounding = |value: f64| value * (1.0 + gamma_bound(depth + 8))
        + 8.0 * EPS * (sup(terminal) + sup(&accrued) + seconds * k_sup);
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
    // The reduced solve's nodes carry the terminal's error and the reward
    // enclosure 2·s·half(1 + κ) whatever the steps (`Propagation::
    // unreachable`): a numeric budget not above that floor at the last
    // node can never be met, so the reduction is refused here and the full
    // generator is solved instead.
    let floor = (segment.terminal_span_error + 2.0 * seconds * half * (1.0 + kappa)) * (1.0 + 4.0 * EPS);
    if !(numeric_budget > floor) {
        stage(ReductionRefusal::BoundOverBudget);
        return Ok(None);
    }
    let strip = Strip {
        nodes: segment.nodes, budget: numeric_budget, terminal_span_error: segment.terminal_span_error, rows: segment.rows.len(),
        to_rounding: false,
    };
    // From here the reduced solve runs: its result is kept, complete or
    // partial with its valid bound (module doc), whatever the resources.
    let mut solved = propagate_compact(&slow.rows, &strip, &slow_terminal, vec![(slow.reward.clone(), half * (1.0 + kappa))], checked.items, work)?;
    let solved = solved.pop().ok_or("missing reduced value column")?;
    let mixing = solved.mixing;
    let mut nodes = Vec::with_capacity(solved.nodes.len());
    for node in solved.nodes {
        let slow_values: Vec<f64> = slow.states.iter().map(|&i| node.values[sub.index[i]]).collect();
        let mut full = recover(exit_law, &slow_values, &slow.states, &accrued, fast, d);
        // The unreduced solve's anchor: compact row 0.
        let anchor = full[0];
        for value in &mut full {
            *value -= anchor;
        }
        let mut values = vec![0.0; segment.rows.len()];
        for (compact, &row) in sub.index.iter().enumerate() {
            values[row] = full[compact];
        }
        let span_error = (node.span_error + structural(node.seconds) + enclosure_recovery + recovery_rounding
            + 2.0 * EPS * (sup(&full) + anchor.abs())) * (1.0 + 4.0 * EPS);
        nodes.push(NodeValue { seconds: node.seconds, values, span_error });
    }
    let mut mask = vec![false; segment.rows.len()];
    for &row in &sub.index {
        mask[row] = true;
    }
    let report = ReductionReport {
        fast_rows: d - slow.states.len(), slow_rows: slow.states.len(), nonzeros_before: sub.column.len(),
        nonzeros_after: slow.rows.column.len(), structural_error: worst, unreduced_work: unreduced,
        reduced_work: reduced_total,
        handoff_seconds: 0.0,
        handoff_error: 0.0,
    };
    Ok(Some((CenteredValues { available: mask, nodes, reduction: ReductionOutcome::Refused(ReductionRefusal::NotApplicable), mixing }, report)))
}

enum Handoff {
    Handed(CenteredValues, ReductionReport),
    /// No candidate found room: the full solve went on to the segment's
    /// end and is the unreduced solve.
    Unreduced(CenteredValues),
    None,
}

/// The boundary layer of §5.0 ("在实际边界附近用完整生成元同一算法
/// 传播，兼容交接需计入误差"): at a terminal (T, T_g, a Funding jump) the
/// static recovery's e(0) = G_F − X̂G_S − ŷ does not decay in the bound,
/// so the reduction fails. The full generator is solved forward from the
/// terminal (the same uniformization), one candidate handoff time at a
/// time, t_j = 2^j/q_F (q_F the slowest exit rate of the fast set: its own
/// time unit; doubling keeps the candidates to the logarithm of the
/// horizon), each piece to the arithmetic's own level (`Strip::to_rounding`)
/// so its error leaves the budget to the reduced chain, the error carried
/// from piece to piece. At each t_j the reduced chain is tried from the
/// solved V(t_j) — its e(t_j) computed from that data, the full part's
/// error carried once as its terminal error inside the same budget. The
/// handoff time is the first t_j that fits: no decay rate is assumed. The
/// full part's work is counted once (in `spent`, which the reduced report
/// includes). When no candidate fits, or the full part would no longer
/// leave work to save, the full solve is carried on to the segment's end
/// to the budget: that is the unreduced solve, returned as such (no work
/// is repeated).
#[allow(clippy::too_many_arguments)]
fn handoff(
    segment: &Segment<'_>, sub: &Available, elimination: &Elimination, exit_law: &[Vec<(usize, f64)>],
    prepared: &Prepared, reward: &[f64], half: f64, threshold: f64, checked: &Checked, unreduced: f64,
    measured_reduced: Option<f64>, spent: &mut f64, work: &mut dyn SolverWork,
) -> Result<Handoff> {
    let d = sub.index.len();
    let rows = segment.rows.len();
    let seconds = segment.nodes[segment.nodes.len() - 1];
    if !(threshold > 0.0) {
        return Ok(Handoff::None);
    }
    let unit = 1.0 / threshold;
    let departure = sub.diagonal.iter().map(|value| -value).fold(0.0_f64, f64::max);
    let rate = super::minimal_safe_rate(departure)?;
    let mask: Vec<bool> = (0..rows).map(|row| sub.position.get(row).is_some_and(Option::is_some)).collect();
    // The full solve so far: its nodes at the segment's original times,
    // the time reached, the compact values there and their error.
    let mut collected: Vec<NodeValue> = Vec::new();
    let mut at = 0.0_f64;
    let mut current: Vec<f64> = sub.index.iter().map(|&i| segment.terminal[i]).collect();
    let mut carried = segment.terminal_span_error;
    // The full part's propagations, one after the other.
    let mut mixing = Mixing { complete: true, ..Mixing::default() };
    let advance = |until: f64, to_rounding: bool, collected: &mut Vec<NodeValue>, at: &mut f64, current: &mut Vec<f64>,
                       carried: &mut f64, spent: &mut f64, mixing: &mut Mixing, work: &mut dyn SolverWork| -> Result<Option<NodeValue>> {
        let original: Vec<usize> = (0..segment.nodes.len()).filter(|&k| segment.nodes[k] > *at && segment.nodes[k] <= until).collect();
        let mut local: Vec<f64> = original.iter().map(|&k| segment.nodes[k] - *at).collect();
        if local.last().is_none_or(|&last| last < until - *at) {
            local.push(until - *at);
        }
        if *at == 0.0 && segment.nodes[0] == 0.0 {
            local.insert(0, 0.0);
        }
        reserve_solver_items::<f64>(work, local.len().saturating_mul(rows))?;
        let strip = Strip { nodes: &local, budget: segment.budget, terminal_span_error: *carried, rows, to_rounding };
        let mut solved = propagate_compact(sub, &strip, current, vec![(reward.to_vec(), half)], checked.items, work)?;
        let solved = solved.pop().ok_or("missing boundary-layer column")?;
        *mixing = mixing.then(solved.mixing);
        *spent += solve_work(rate, until - *at, sub.column.len(), d, local.len());
        let start = usize::from(*at == 0.0 && segment.nodes[0] == 0.0);
        if start == 1 {
            collected.push(solved.nodes[0].clone());
        }
        for (node, &k) in solved.nodes.iter().skip(start).zip(&original) {
            collected.push(NodeValue { seconds: segment.nodes[k], ..node.clone() });
        }
        let last = solved.nodes.last().ok_or("missing boundary node")?.clone();
        *current = sub.index.iter().map(|&row| last.values[row]).collect();
        *carried = last.span_error;
        *at = until;
        Ok(Some(last))
    };
    let mut j = 1.0;
    while j * unit < seconds {
        let t = j * unit;
        j *= 2.0;
        // Stop trying once the full part alone would leave no work to save:
        // its nodes are the original ones in (at, t] and t itself.
        let increment_nodes = segment.nodes.iter().filter(|&&s| s > at && s <= t).count() + 1
            + usize::from(at == 0.0 && segment.nodes[0] == 0.0);
        if !(*spent + solve_work(rate, t - at, sub.column.len(), d, increment_nodes) < unreduced) {
            break;
        }
        let Some(boundary) = advance(t, true, &mut collected, &mut at, &mut current, &mut carried, spent, &mut mixing, work)? else { break };
        if !(boundary.span_error < segment.budget) {
            break;
        }
        let later_index: Vec<usize> = (0..segment.nodes.len()).filter(|&k| segment.nodes[k] > t).collect();
        let later: Vec<f64> = later_index.iter().map(|&k| segment.nodes[k] - t).collect();
        if later.is_empty() {
            break;
        }
        let reduced_segment = Segment {
            rows: segment.rows, terminal: &boundary.values, terminal_span_error: boundary.span_error,
            terminal_available: Some(&mask), nodes: &later, budget: segment.budget,
        };
        let mut this = ReductionRefusal::NotApplicable;
        // A work stop inside the check keeps the full solve advanced so far:
        // it is carried on below as the unreduced solve.
        let refused = work.refusals();
        let found = match verified(
            &reduced_segment, sub, elimination, exit_law, prepared, half, &current, checked, unreduced, measured_reduced, spent,
            &mut this, work,
        ) {
            Ok(found) => found,
            Err(_) if work.refused_since(refused) => { work.recovered(); break },
            Err(reason) => return Err(reason),
        };
        if let Some((tail, mut report)) = found {
            let mut nodes = collected;
            for (node, &k) in tail.nodes.into_iter().zip(&later_index) {
                nodes.push(NodeValue { seconds: segment.nodes[k], ..node });
            }
            report.handoff_seconds = t;
            report.handoff_error = boundary.span_error;
            return Ok(Handoff::Handed(
                CenteredValues { available: tail.available, nodes, reduction: tail.reduction, mixing: mixing.then(tail.mixing) },
                report,
            ));
        }
    }
    if at == 0.0 {
        return Ok(Handoff::None);
    }
    // No handoff: carry the full solve on to the end, to the budget. When
    // the resources refuse that, the solve advanced so far is kept as a
    // partial value: from V(at), span(V(s) − V(at)) ≤ (s − at)·span(b + L V(at))
    // (V' = b + LV and e^{uL} is span non-expansive), so each later node
    // reads V(at) with that drift added to its error.
    if at < seconds {
        let refused = work.refusals();
        match advance(seconds, false, &mut collected, &mut at, &mut current, &mut carried, spent, &mut mixing, work) {
            Ok(_) => {}
            Err(_) if work.refused_since(refused) => {
                work.recovered();
                mixing.complete = false;
                let later: Vec<f64> = segment.nodes.iter().copied().filter(|&s| s > at).collect();
                collected.extend(held_partial(sub, &current, reward, half, at, carried, &later, rows, work)?);
            }
            Err(reason) => return Err(reason),
        }
    }
    Ok(Handoff::Unreduced(CenteredValues {
        available: mask, nodes: collected, reduction: ReductionOutcome::Refused(ReductionRefusal::BoundOverBudget), mixing,
    }))
}

/// A partial value past the time a full solve reached: from V(at) with
/// span error `carried`, D = V − V(at) obeys D' = L D + (b + L V(at)),
/// D(0) = 0, and e^{uL} is span non-expansive, so
/// span(V(s) − V(at)) ≤ (s − at)·span(b + L V(at)); each later node reads
/// V(at) with that drift (its span, each row's rounding, the reward
/// enclosure) added to the carried error. The drift is read row by row
/// without a buffer; its O(nnz) work is charged (after the deadline the
/// charge is refused but the work is still this one read); the later
/// nodes' values are admitted as memory (no deadline: they are computed).
#[allow(clippy::too_many_arguments)]
fn held_partial(
    sub: &Available, current: &[f64], reward: &[f64], half: f64, at: f64, carried: f64, later: &[f64], rows: usize,
    work: &mut dyn SolverWork,
) -> Result<Vec<NodeValue>> {
    let d = sub.index.len();
    let _ = work.charge(sub.column.len() + d);
    let (mut low, mut high, mut rounding) = (f64::INFINITY, f64::NEG_INFINITY, 0.0_f64);
    for i in 0..d {
        let mut sum = reward[i];
        let mut magnitude = reward[i].abs();
        for entry in sub.row_start[i]..sub.row_start[i + 1] {
            let term = sub.rate[entry] * (current[sub.column[entry]] - current[i]);
            sum += term;
            magnitude += term.abs();
        }
        low = low.min(sum);
        high = high.max(sum);
        rounding = rounding.max(gamma_bound(sub.row_start[i + 1] - sub.row_start[i] + 3) * magnitude);
    }
    let drift_span = (high - low).max(0.0) + 2.0 * rounding + 2.0 * half;
    // The later nodes' values and the one held vector they are copied from.
    work.reserve_memory(later.len().saturating_add(1).saturating_mul(rows).saturating_mul(std::mem::size_of::<f64>()))?;
    let mut held = vec![0.0; rows];
    for (compact, &row) in sub.index.iter().enumerate() {
        held[row] = current[compact];
    }
    Ok(later.iter().map(|&seconds| NodeValue {
        seconds, values: held.clone(),
        span_error: (carried + (seconds - at) * drift_span) * (1.0 + 4.0 * EPS),
    }).collect())
}

/// Ṽ_F = X̂ Ṽ_S + ŷ, Ṽ_S kept, in compact order.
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

#[cfg(test)]
mod tests {
    use super::super::tests::chain;
    use super::*;

    /// §5.0/§8, forcing F = {pending}: a command takes effect at 1000/s
    /// with 1 ms left, G_F = 0, G_S = 1. The truth is V_F = 1 − e^{−1}; the
    /// static recovery gives V_F = V_S = 1, an error of e^{−1} = 0.367879,
    /// and the structural bound (span(G − Ṽ(0)) = 1) covers it.
    #[test]
    fn static_recovery_error_is_within_its_bound() {
        let rows = chain(2, &[(0, 1, 1000.0)], &[0.0, 0.0]);
        let terminal = [0.0, 1.0];
        let nodes = [0.0, 0.001];
        let segment = Segment { rows: &rows, terminal: &terminal, terminal_span_error: 0.0, terminal_available: None, nodes: &nodes, budget: 10.0 };
        let checked = super::super::check_segment(&segment, None).unwrap();
        let sub = available(&rows, None).unwrap();
        let departure: Vec<f64> = sub.diagonal.iter().map(|value| -value).collect();
        let fast = transient_block(&sub, &departure, 1000.0);
        assert_eq!(fast, vec![true, false]);
        let mut spent = 0.0;
        let mut work = usize::MAX;
        let elimination = eliminate(&sub, &fast, f64::INFINITY, &mut spent, &mut work).unwrap().unwrap();
        let exit_law = elimination.exit_law(2, &mut spent, &mut work).unwrap();
        let prepared = prepare(&sub, &elimination, &exit_law, &[0.0, 0.0], 2, &mut spent, &mut work).unwrap().unwrap();
        let (values, report) = verified(
            &segment, &sub, &elimination, &exit_law, &prepared, 0.0, &terminal, &checked, f64::INFINITY, None, &mut spent, &mut ReductionRefusal::NotApplicable, &mut work,
        ).unwrap().unwrap();
        let node = &values.nodes[1];
        let static_difference = node.values[0] - node.values[1];
        assert!(static_difference.abs() < 1e-15);
        let truth_difference = -(-1.0_f64).exp();
        assert!(((static_difference - truth_difference).abs() - 0.367_879).abs() < 1e-6);
        assert!(report.structural_error >= 0.367_879 && node.span_error >= 0.367_879);
    }

    /// The partial value past a refused continuation: V(at) held, with the
    /// drift bound (s − at)·span(b + L V(at)) added, covers the true value
    /// differences at later times (against RK4 on a three-state chain).
    #[test]
    fn a_held_partial_value_covers_the_truth() {
        let rows = chain(3, &[(0, 1, 2.0), (1, 2, 1.0), (2, 0, 3.0), (0, 2, 0.5)], &[1.0, -0.5, 0.2]);
        let terminal = [0.0, 1.0, -1.0];
        let sub = available(&rows, None).unwrap();
        let reward: Vec<f64> = (0..3).map(|i| rows.reward[i].midpoint()).collect();
        let rk4 = |v0: &[f64], seconds: f64| -> Vec<f64> {
            let drift = |v: &[f64]| -> Vec<f64> {
                (0..3).map(|i| reward[i] + rows.diagonal[i] * v[i]
                    + (rows.row_start[i]..rows.row_start[i + 1]).map(|e| rows.rate[e] * v[rows.column[e]]).sum::<f64>()).collect()
            };
            let steps = 200_000;
            let h = seconds / steps as f64;
            let mut v = v0.to_vec();
            for _ in 0..steps {
                let k1 = drift(&v);
                let k2 = drift(&v.iter().zip(&k1).map(|(x, k)| x + h / 2.0 * k).collect::<Vec<_>>());
                let k3 = drift(&v.iter().zip(&k2).map(|(x, k)| x + h / 2.0 * k).collect::<Vec<_>>());
                let k4 = drift(&v.iter().zip(&k3).map(|(x, k)| x + h * k).collect::<Vec<_>>());
                for i in 0..3 {
                    v[i] += h / 6.0 * (k1[i] + 2.0 * k2[i] + 2.0 * k3[i] + k4[i]);
                }
            }
            v
        };
        let at = 0.5;
        let current = rk4(&terminal, at);
        let later = [0.75, 1.5, 4.0];
        let held = held_partial(&sub, &current, &reward, 0.0, at, 0.0, &later, 3, &mut usize::MAX.clone()).unwrap();
        for node in &held {
            let truth = rk4(&terminal, node.seconds);
            for i in 0..3 {
                let gap = (node.values[i] - node.values[0]) - (truth[i] - truth[0]);
                assert!(gap.abs() <= node.span_error + 1e-9, "row {i} at {}: {gap} > {}", node.seconds, node.span_error);
            }
        }
    }
}
