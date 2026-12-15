//! Backward Markov reward moments on physical states.
//!
//! Monetary amounts use the same unit as initial wealth. Each mark must
//! carry its own cash change before marks sharing a successor are merged.

use crate::control::local::{DualRow, SideColumns};
use crate::{Result, control::interval::Interval};

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RewardMoments {
    pub mean: Interval,
    pub second: Interval,
}

impl RewardMoments {
    pub fn deterministic(change: Interval) -> Result<Self> {
        Ok(Self {
            mean: change,
            second: change.square()?,
        })
    }

    /// Apply a cash change conditional on this specific successor mark.
    /// A random jump is integrated after shifting each marked branch.
    pub(crate) fn shifted(self, change: Interval) -> Result<Self> {
        Ok(Self {
            mean: self.mean.add(change)?,
            second: self
                .second
                .add(change.square()?)?
                .add(Interval::point(2.0).mul(change)?.mul(self.mean)?)?,
        })
    }

    pub(crate) fn validate(self) -> Result<()> {
        self.mean.validate()?;
        self.second.validate()?;
        if self.second.upper < self.mean.square()?.lower {
            return Err("Unknown: cumulative moments violate E[C²] ≥ E[C]²".into());
        }
        Ok(())
    }

    /// Enclose E[u(C/W)] for the finite wealth-scaled utility of the
    /// economic contract (FINAL_SYSTEM_DESIGN §2): u(x) = log(1+x) for
    /// x ≥ 0 and u(x) = x − x²/2 for x < 0. W is the current real
    /// economic wealth (strictly positive); C the cumulative net cash with
    /// every cost and terminal responsibility.
    ///
    /// Since u(x)+x²/2 is convex, E[u] ≥ u(E[x])−Var(x)/2.
    /// Evaluate with the same wealth on each side of the variance.
    pub fn utility(self, wealth: Interval) -> Result<Interval> {
        wealth.validate()?;
        if wealth.lower <= 0.0 {
            return Err("Unknown: no strictly positive current economic wealth".into());
        }
        self.validate()?;
        // E[C] lies in the intersection of the propagated mean and
        // [-sqrt(E[C²]), sqrt(E[C²])]. Applying the utility envelope to
        // infeasible endpoints can hide a certified sign after merging.
        let radius = Interval::point(self.second.upper).sqrt()?.upper;
        let feasible = self.mean.clamp(-radius, radius)?;
        // u(mean*r) - variance*r²/2 is concave in r = 1/W.
        // The lower bound increases in mean, including below zero.
        let at = |w: f64| -> Result<f64> {
            let w = Interval::point(w);
            let mean = Interval::point(feasible.lower).div_positive(w)?;
            let second = Interval::point(self.second.upper).div_positive(w)?.div_positive(w)?;
            let quadratic = mean.sub(second.scale(0.5)?)?;
            if mean.lower <= 0.0 { return Ok(quadratic.lower); }
            let variance = second.sub(mean.square()?)?.max(Interval::point(0.0));
            Ok(quadratic.lower.max(finite_utility(mean)?.sub(variance.scale(0.5)?)?.lower))
        };
        let lower = at(wealth.lower)?.min(at(wealth.upper)?);
        let upper = finite_utility(feasible.div_positive(wealth)?)?.upper;
        Interval::new(lower, upper)
    }

    /// Couple a pathwise cash perturbation e with |e| ≤ `path` and
    /// E|e| ≤ `mean` (the Funding settlement-window timing): m₁ moves by
    /// at most `mean`; |E[(C+e)²] − E[C²]| ≤ 2E|eC| + E[e²]
    /// ≤ 2√m₂·√(path·mean) + path·mean by Cauchy–Schwarz, without independence.
    pub(crate) fn perturbed(self, path: f64, mean: f64) -> Result<Self> {
        if !(path.is_finite() && mean.is_finite() && path >= 0.0 && mean >= 0.0) {
            return Err("invalid cash perturbation".into());
        }
        self.validate()?;
        let mean = mean.min(path);
        if mean == 0.0 { return Ok(self); }
        let error = Interval::point(path).mul(Interval::point(mean))?;
        let spread = Interval::point(self.second.upper.sqrt().next_up())
            .mul(Interval::point(error.upper.sqrt().next_up()))?
            .scale(2.0)?.add(error)?.upper;
        Ok(Self {
            mean: self.mean.add(Interval::new(-mean, mean)?)?,
            second: self.second.add(Interval::new(-spread, spread)?)?.max(Interval::point(0.0)),
        })
    }
}

/// The finite utility u(x) = log(1+x) for x ≥ 0, x − x²/2 for x < 0, of
/// an interval: u is increasing, so its endpoints, each rounded outwards.
pub(crate) fn finite_utility(x: Interval) -> Result<Interval> {
    x.validate()?;
    let at = |value: f64| -> Result<Interval> {
        let point = Interval::point(value);
        if value >= 0.0 { point.ln_1p() } else { point.sub(point.square()?.scale(0.5)?) }
    };
    Interval::new(at(x.lower)?.lower, at(x.upper)?.upper)
}

/// ETFSP boundary responsibility of one unbuilt physical state: the
/// remaining cumulative cash moments from that state, for every remaining
/// time in [0, horizon] up to the valuation's end, terminal responsibility
/// included, so it is an envelope of m_{k,B}(T − σ) for every first exit
/// time σ. A certificate holds only for the event model it was derived on
/// (`ProductionLaw::committed_boundary`: a Poisson-dominated event count
/// and an affine cash growth bound).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BoundaryCertificate {
    /// E[C] and E[C²] of the remaining cumulative cash.
    pub moments: RewardMoments,
}

impl BoundaryCertificate {
    pub(crate) fn validate(&self) -> Result<()> {
        self.moments.validate()
    }
}

/// The marks from one physical state to one successor, aggregated as they
/// are generated (nothing per mark is kept): with λ_e, d_e each mark's
/// rate and cash enclosure,
///
/// - `rate` = Σ λ_e;
/// - `first` ⊇ Σ λ_e d_e (D_ij: m₁' = L m₁ + b₁, m₂' gains 2 D m₁);
/// - `second` ⊇ Σ λ_e d_e² (b₂), each square enclosed before summing.
///
/// Every quantity the moment recursion reads is a sum over the marks, so
/// the aggregate gives the same enclosures as the marks themselves.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RewardEdge {
    pub target: usize,
    pub rate: f64,
    /// Outward enclosure of the sum of rate × mark probability.
    pub rate_bounds: Interval,
    pub first: Interval,
    pub second: Interval,
    /// Rate-weighted own Maker execution notional, in settlement money/s.
    pub maker: Interval,
    /// A shared cash enclosure only if every mark has this same
    /// enclosure and the rate sum is exact. Never infer S from D²/R.
    pub common_cash: Option<Interval>,
}

impl RewardEdge {
    pub(crate) fn new(target: usize) -> Self {
        let zero = Interval::point(0.0);
        Self { target, maker: zero, rate: 0.0, rate_bounds: zero, first: zero, second: zero, common_cash: None }
    }

    /// Absorb one mark of positive rate.
    pub(crate) fn absorb(&mut self, rate: f64, change: Interval) -> Result<()> {
        self.absorb_weighted(rate, Interval::point(rate), change)
    }

    pub(crate) fn absorb_weighted(&mut self, rate: f64, weight: Interval, change: Interval) -> Result<()> {
        change.validate()?;
        weight.validate()?;
        if weight.lower <= 0.0 || !weight.contains(rate) {
            return Err("Unknown: invalid marked reward intensity enclosure".into());
        }
        self.rate_bounds = self.rate_bounds.add(weight)?;
        self.common_cash = if self.rate_bounds.lower == self.rate_bounds.upper
            && (self.rate == 0.0 || self.common_cash == Some(change))
        { Some(change) } else { None };
        self.rate += rate;
        self.first = self.first.add(weight.mul(change)?)?;
        self.second = self.second.add(weight.mul(change.square()?)?.max(Interval::point(0.0)))?;
        Ok(())
    }

    pub(crate) fn validate(&self, count: usize) -> Result<()> {
        self.rate_bounds.validate()?;
        if self.target >= count || self.rate_bounds.lower <= 0.0 || !self.rate_bounds.contains(self.rate) {
            return Err("invalid marked reward successor or rate".into());
        }
        self.maker.validate()?;
        if self.maker.lower < 0.0 { return Err("negative Maker notional".into()); }
        self.first.validate()?;
        self.second.validate()
    }
}

#[derive(Clone, Debug)]
pub struct RewardRow {
    /// Policy-final physical row. A zero inventory alone does not
    /// establish this while orders or unreported trades remain.
    pub(crate) settled: bool,
    /// Absolute BBO and signed lots. A change of anchor is never an
    /// invisible jump, even if the current cash happens to be zero.
    pub price: Option<(Option<[i64; 2]>, i64)>,
    pub flow: Interval,
    /// One aggregate per successor, ascending in target.
    pub(crate) marks: Vec<RewardEdge>,
}

fn magnitude(value: Interval) -> f64 {
    value.lower.abs().max(value.upper.abs())
}

/// L excludes self transitions. D and S include every real mark.
/// The diagonal of B = D + diag(flow) multiplies the source mean.
#[derive(Clone, Copy)]
struct RewardRates {
    maker: Interval,
    exit: Interval,
    diagonal: Interval,
    first: Interval,
    second: Interval,
}

impl RewardRates {
    fn collect(index: usize, row: &RewardRow, rows: &[RewardRow]) -> Result<(Self, f64, bool)> {
        row.flow.validate()?;
        let zero = Interval::point(0.0);
        let mut rates = Self { maker: zero, exit: zero, diagonal: row.flow, first: row.flow, second: zero };
        let mut off_diagonal = zero;
        let mut fixed = true;
        for edge in &row.marks {
            edge.validate(rows.len())?;
            if edge.target == index {
                rates.diagonal = rates.diagonal.add(edge.first)?;
            } else {
                let next = &rows[edge.target];
                fixed &= next.marks.is_empty() && next.flow == zero;
                rates.exit = rates.exit.add(edge.rate_bounds)?;
                off_diagonal = off_diagonal.add(Interval::point(magnitude(edge.first)))?;
            }
            rates.maker = rates.maker.add(edge.maker)?;
            rates.first = rates.first.add(edge.first)?;
            rates.second = rates.second.add(edge.second)?;
        }
        let norm = off_diagonal.add(Interval::point(magnitude(rates.diagonal)))?.upper;
        Ok((rates, norm, fixed))
    }

    /// With L = 0 the augmented generator is nilpotent of order three.
    /// The compound Poisson variance adds t S1 even for zero net drift.
    fn stationary(self, end: RewardMoments, seconds: Interval) -> Result<RewardMoments> {
        if seconds.upper == 0.0 { return Ok(end); }
        let mut result = end.shifted(self.first.mul(seconds)?)?;
        result.second = result.second.add(self.second.mul(seconds)?)?.max(Interval::point(0.0));
        Ok(result)
    }
}

impl RewardRates {
    fn dual(self, inverse: Interval) -> Result<DualRow> {
        Ok(DualRow {
            idle: Interval::point(1.0).sub(self.exit.mul(inverse)?)?.probability()?,
            drift: self.first.mul(inverse)?,
            diagonal: self.diagonal,
            square: self.second,
            maker: self.maker.mul(inverse)?,
            fixed_indicator: Interval::point(0.0),
        })
    }
}

pub(crate) fn poisson_weight(tails: &super::PoissonTails, step: u64) -> Result<Interval> {
    pmf_interval(tails.pmf(step))
}

pub(crate) fn pmf_interval((weight, error): (f64, f64)) -> Result<Interval> {
    if !error.is_finite() || error >= 1.0 {
        return Interval::new(0.0, 1.0);
    }
    let error = Interval::point(error);
    let one = Interval::point(1.0);
    let estimate = Interval::point(weight);
    let lower = estimate.div_positive(one.add(error)?)?.lower.next_down();
    // A subnormal (including zero) needs one absolute rounding unit
    // before correcting the relative error of the exponential.
    let numerator = if weight < f64::MIN_POSITIVE { Interval::point(weight.next_up()) } else { estimate };
    let upper = numerator.div_positive(one.sub(error)?)?.upper.next_up();
    Interval::new(lower.max(0.0), upper.min(1.0))
}

/// Absolute error attributable to truncating Poisson terms. Model input
/// intervals and outward arithmetic remain present in the full moments.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PoissonMomentError {
    mean: f64,
    second: f64,
}

impl PoissonMomentError {
    pub(crate) fn with_change(self, e: [f64;4]) -> Result<Self> {
        Ok(Self {
            mean: Interval::point(self.mean).add(Interval::point(e[0]))?.upper,
            second: Interval::point(self.second).add(Interval::point(e[1]))?.upper,
        })
    }

    pub(crate) fn within(self, tolerance: RewardMoments) -> bool {
        self.mean <= tolerance.mean.lower && self.second <= tolerance.second.lower
    }

    pub(crate) fn hull(self, other: Self) -> Self {
        Self { mean: self.mean.max(other.mean), second: self.second.max(other.second) }
    }

    pub(crate) fn shifted(self, cash: Interval) -> Result<Self> {
        let cross = Interval::point(self.mean)
            .scale(magnitude(cash))?
            .scale(2.0)?;
        Ok(Self {
            mean: self.mean,
            second: Interval::point(self.second).add(cross)?.upper,
        })
    }

    pub(crate) fn utility_span(self, wealth: Interval) -> Result<f64> {
        let mean = Interval::point(self.mean).div_positive(wealth)?;
        let second = Interval::point(self.second)
            .div_positive(wealth)?
            .div_positive(wealth)?;
        Ok(mean.scale(2.0)?.add(second)?.upper)
    }
}

/// Propagate terminal cash moments through one frozen marked segment.
/// A row with no certified terminal (None) — a Missing law, an unbuilt
/// row without a boundary certificate, a continuation that is not
/// certified — is not given a value: it and every row reaching it come
/// back None. A certified ETFSP boundary row carries no marks here and its
/// terminal is its certificate's envelope over the whole remaining time,
/// held through the segment (absorbing within the projection only).
pub(crate) fn uniformize(
    generator: &crate::control::kernel::generator::JointRows,
    terminal: &[Option<RewardMoments>],
    seconds: Interval,
    tolerance: RewardMoments,
    inherited: PoissonMomentError,
    stages: &mut crate::control::publication::ReleaseStages,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<(Vec<Option<RewardMoments>>, PoissonMomentError)> {
    let (mut nodes, _) = uniformize_grid_with(generator, terminal, &[seconds], tolerance, inherited, None, stages, work)?;
    let result = nodes.pop();
    crate::control::inventory::drop_buffer(work, nodes);
    result.ok_or("missing reward moment result".into())
}

/// Rows that reach (or are) a row whose terminal is None: reverse
/// reachability over the marked edges, O(rows + edges).
pub(crate) fn uncertified(
    rows: &[RewardRow],
    terminal: &[Option<RewardMoments>],
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Vec<bool>> {
    uncertified_with_sources(rows, terminal, work, None, None)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct BoundaryReach {
    pub stopped_print: bool,
    pub unbuilt: bool,
}

impl BoundaryReach {
    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            stopped_print: self.stopped_print || other.stopped_print,
            unbuilt: self.unbuilt || other.unbuilt,
        }
    }
}

/// Carry the original physical row of the missing terminal back through
/// the same reverse pass that excludes its predecessors. Projected row
/// numbers have no meaning in the release diagnostics. Stopped prints
/// use the same adjacency but never turn a certified bound into a refusal.
pub(crate) fn uncertified_with_sources(
    rows: &[RewardRow], terminal: &[Option<RewardMoments>],
    work: &mut dyn crate::control::inventory::SolverWork,
    sources: Option<(&[usize], &mut [usize])>,
    exits: Option<&mut [BoundaryReach]>,
) -> Result<Vec<bool>> {
    crate::control::inventory::with_workspace(work, crate::control::inventory::vec_heap,
        |work| reverse_unknown(rows, terminal, work, sources, exits))
}

fn reverse_unknown(
    rows: &[RewardRow],
    terminal: &[Option<RewardMoments>],
    work: &mut dyn crate::control::inventory::SolverWork,
    mut sources: Option<(&[usize], &mut [usize])>,
    exits: Option<&mut [BoundaryReach]>,
) -> Result<Vec<bool>> {
    use crate::control::inventory::reserve_solver_items;
    let n = rows.len();
    if terminal.len() != n { return Err("invalid terminal coverage".into()); }
    if exits.as_ref().is_some_and(|mask| mask.len() != n) {
        return Err("invalid ordinary boundary projection".into());
    }
    let exits = exits.filter(|mask| mask.iter().any(|&hit| hit != BoundaryReach::default()));
    if exits.is_none() && terminal.iter().all(Option::is_some) {
        work.charge(n)?;
        reserve_solver_items::<bool>(work, n)?;
        return Ok(vec![false; n]);
    }
    let edges = rows
        .iter()
        .try_fold(0usize, |total, row| total.checked_add(row.marks.len()))
        .ok_or("reachability work overflow")?;
    work.charge(n.saturating_mul(2).saturating_add(edges.saturating_mul(2)))?;
    reserve_solver_items::<usize>(
        work,
        n.saturating_mul(3).saturating_add(edges).saturating_add(2),
    )?;
    let mut incoming = vec![0usize; n + 1];
    for row in rows {
        for edge in &row.marks {
            if edge.target >= n {
                return Err("marked edge target outside the rows".into());
            }
            incoming[edge.target + 1] += 1;
        }
    }
    for i in 0..n {
        incoming[i + 1] += incoming[i];
    }
    let mut fill = incoming.clone();
    let mut source = vec![0usize; edges];
    for (i, row) in rows.iter().enumerate() {
        for edge in &row.marks {
            source[fill[edge.target]] = i;
            fill[edge.target] += 1;
        }
    }
    reserve_solver_items::<bool>(work, n)?;
    let mut unknown: Vec<bool> = terminal.iter().map(Option::is_none).collect();
    let mut stack = Vec::with_capacity(n);
    stack.extend((0..n).filter(|&i| unknown[i]));
    if let Some((global, cause)) = &mut sources {
        if global.len() != n || global.iter().any(|&i| i >= cause.len()) {
            return Err("invalid terminal dependency projection".into());
        }
        for &i in &stack { cause[global[i]] = global[i]; }
    }
    while let Some(j) = stack.pop() {
        for &i in &source[incoming[j]..incoming[j + 1]] {
            if !unknown[i] {
                unknown[i] = true;
                if let Some((global, cause)) = &mut sources {
                    cause[global[i]] = cause[global[j]];
                }
                stack.push(i);
            }
        }
    }
    if let Some(exits) = exits {
        // Two monotone flags, each can arrive once per row. Reuse the
        // fill cursor for stack membership to keep at most n entries.
        work.charge(n.saturating_add(edges).saturating_mul(2))?;
        fill.fill(0);
        for (i, reach) in exits.iter().enumerate() {
            if *reach != BoundaryReach::default() {
                stack.push(i);
                fill[i] = 1;
            }
        }
        while let Some(j) = stack.pop() {
            fill[j] = 0;
            for &i in &source[incoming[j]..incoming[j + 1]] {
                let reach = exits[i].union(exits[j]);
                if reach != exits[i] {
                    exits[i] = reach;
                    if fill[i] == 0 {
                        stack.push(i);
                        fill[i] = 1;
                    }
                }
            }
        }
    }
    Ok(unknown)
}

struct GridPoint {
    seconds: Interval,
    time: Interval,
    low: super::PoissonTails,
    high: super::PoissonTails,
    accumulated: Vec<RewardMoments>,
    slopes: Vec<super::price_quotient::Slopes>,
    error: Option<PoissonMomentError>,
}

pub(crate) type MomentGrid = (
    Vec<(Vec<Option<RewardMoments>>, PoissonMomentError)>,
    Option<Vec<Option<SideColumns>>>,
);

pub(crate) fn grid_bytes((nodes, sides): &MomentGrid) -> u64 {
    use crate::control::inventory::vec_heap;
    nodes.iter().fold(vec_heap(nodes).saturating_add(sides.as_ref().map_or(0, vec_heap)),
        |held, (column, _)| held.saturating_add(vec_heap(column)))
}

/// Every node shares P^k applied to the same terminal columns. Its own
/// Poisson weights and tail bounds determine when its accumulation can stop.
/// Rows reaching an uncertified terminal come back None at every node;
/// no other row reads them, so their placeholder never enters a value.
/// The optional column propagates a
/// terminal indicator g (0 ≤ g ≤ 1 per row), r = e^{sL}g at the last time
/// node, sharing the Poisson weights, the CSR sweep and the work
/// admission (dr/ds = Lr: the step carries no cash). None per row where
/// the row is not certified.
pub(crate) fn uniformize_grid_with(
    generator: &crate::control::kernel::generator::JointRows,
    terminal: &[Option<RewardMoments>],
    times: &[Interval],
    tolerance: RewardMoments,
    inherited: PoissonMomentError,
    indicator: Option<&[f64]>,
    stages: &mut crate::control::publication::ReleaseStages,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<MomentGrid> {
    crate::control::inventory::with_workspace(work, grid_bytes, |work| {
        crate::control::inventory::reserve_solver_items::<(Vec<Option<RewardMoments>>, PoissonMomentError)>(work, times.len())?;
        grid_inner(generator, terminal, times, tolerance, inherited, indicator, stages, work)
    })
}

fn grid_inner(
    generator: &crate::control::kernel::generator::JointRows,
    terminal: &[Option<RewardMoments>], times: &[Interval], tolerance: RewardMoments,
    inherited: PoissonMomentError, indicator: Option<&[f64]>,
    stages: &mut crate::control::publication::ReleaseStages,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<MomentGrid> {
    let rows = generator.reward_rows()?;
    if indicator.is_some_and(|g| g.len() != terminal.len() || g.iter().any(|v| !(0.0..=1.0).contains(v))) {
        return Err("invalid unresolved indicator".into());
    }
    if rows.len() != terminal.len() {
        return Err("invalid reward moment segment".into());
    }
    if indicator.is_some() {
        crate::control::inventory::reserve_solver_items::<Option<SideColumns>>(work, rows.len())?;
    }
    let unknown = uncertified(rows, terminal, work)?;
    use crate::control::inventory::reserve_solver_items;
    reserve_solver_items::<Option<RewardMoments>>(work, rows.len().saturating_mul(times.len()))?;
    if !unknown.iter().any(|missing| *missing) {
        reserve_solver_items::<RewardMoments>(work, terminal.len())?;
        let ends = terminal.iter().copied().flatten().collect::<Vec<_>>();
        return uniformize_certified(rows, ends, None, times, tolerance, inherited, indicator, stages, work);
    }
    // The complement of reverse reachability is successor closed. Exclude
    // unknown rows before computing even the uniformization rate.
    reserve_solver_items::<usize>(work, rows.len())?;
    let mut map = vec![usize::MAX; rows.len()];
    let mut count = 0;
    for (i, missing) in unknown.iter().enumerate() {
        if !missing {
            map[i] = count;
            count += 1;
        }
    }
    if count == 0 {
        return Ok((times.iter().map(|_| (vec![None; rows.len()], inherited)).collect(),
            indicator.map(|_| vec![None; rows.len()])));
    }
    reserve_solver_items::<(RewardRow, RewardMoments)>(work, count)?;
    let mut compact = Vec::with_capacity(count);
    let mut ends = Vec::with_capacity(count);
    for (i, row) in rows.iter().enumerate() {
        if unknown[i] { continue; }
        work.charge(1 + row.marks.len())?;
        reserve_solver_items::<RewardEdge>(work, row.marks.len())?;
        let mut kept = row.clone();
        for edge in &mut kept.marks {
            edge.target = map[edge.target];
            if edge.target == usize::MAX { return Err("open certified reward graph".into()); }
        }
        compact.push(kept);
        ends.push(terminal[i].ok_or("missing certified terminal")?);
    }
    if indicator.is_some() { reserve_solver_items::<f64>(work, count)?; }
    let compact_indicator = indicator.map(|g| (0..rows.len()).filter(|&i| !unknown[i]).map(|i| g[i]).collect::<Vec<_>>());
    drop(unknown);
    uniformize_certified(
        &compact, ends, Some(map), times, tolerance, inherited, compact_indicator.as_deref(), stages, work,
    )
}

/// Strong lumpability of the *fixed-policy reward operator*, after
/// all observation, capital and legal decisions. Physical identities,
/// calendar maps and exposure weights remain outside this quotient.
/// The ordered comparison is deliberately sufficient, not necessary.
fn reward_partition(
    rows: &[RewardRow], ends: &[RewardMoments], indicator: Option<&[f64]>,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Option<(Vec<usize>, Vec<usize>)>> {
    use crate::control::inventory::reserve_solver_items;
    use std::hash::{Hash, Hasher};
    let n = rows.len();
    if n < 2 { return Ok(None); }
    reserve_solver_items::<[usize; 5]>(work, n)?;
    reserve_solver_items::<(usize, bool, bool)>(work, n)?;
    let mut child = vec![usize::MAX; n];
    let mut split = vec![false; n];
    let mut dirty = vec![true; n];
    let mut labels = vec![0; n];
    let mut next = vec![0; n];
    let mut representatives = Vec::with_capacity(n);
    let mut links = vec![usize::MAX; n];
    let mut heads = vec![usize::MAX; n];
    let bits = |x: Interval| (x.lower.to_bits(), x.upper.to_bits());
    let mut classes = 0;
    loop {
        heads.fill(usize::MAX);
        representatives.clear();
        child.fill(usize::MAX);
        split.fill(false);
        // Zero-cash moves within a block cancel against its diagonal.
        // A paid internal event keeps D and S, including its cross term.
        let signature = |i: usize| {
            let labels = &labels;
            rows[i].marks.iter().filter_map(move |edge| {
                let target = labels[edge.target];
                if target == labels[i] && edge.first == Interval::point(0.0)
                    && edge.second == Interval::point(0.0) && (indicator.is_none() || edge.maker == Interval::point(0.0)) { return None; }
                Some((target, edge.rate.to_bits(), bits(edge.rate_bounds), bits(edge.first), bits(edge.second),
                    indicator.map(|_| bits(edge.maker)), edge.common_cash.map(bits)))
            })
        };
        for (i, row) in rows.iter().enumerate() {
            work.charge(row.marks.len().saturating_add(1))?;
            if classes == 0 {
                row.flow.validate()?;
                for edge in &row.marks { edge.validate(n)?; }
            }
            let key = |j: usize| (labels[j], rows[j].price, bits(rows[j].flow),
                bits(ends[j].mean), bits(ends[j].second), indicator.map(|g| g[j].to_bits()));
            let parent = labels[i];
            if !dirty[parent] {
                if child[parent] == usize::MAX {
                    child[parent] = representatives.len();
                    representatives.push(i);
                }
                next[i] = child[parent];
                continue;
            }
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            // Parent equality already implies equality of all static fields.
            // Only successor labels and internal-edge cancellation can change.
            if classes == 0 {
                key(i).hash(&mut hash);
            } else {
                parent.hash(&mut hash);
                for edge in signature(i) { edge.0.hash(&mut hash); }
            }
            let head = &mut heads[hash.finish() as usize % n];
            let mut j = *head;
            while j != usize::MAX {
                work.charge(1)?;
                let equivalent = if classes == 0 {
                    key(i) == key(j)
                } else {
                    parent == labels[j] && signature(i).eq(signature(j))
                };
                if equivalent { break; }
                j = links[j];
            }
            if j == usize::MAX {
                next[i] = representatives.len();
                if child[parent] != usize::MAX { split[parent] = true; }
                child[parent] = next[i];
                representatives.push(i);
                links[i] = *head;
                *head = i;
            } else {
                next[i] = next[j];
            }
        }
        if representatives.len() == n { return Ok(None); }
        if representatives.len() == classes { return Ok(Some((next, representatives))); }
        if classes != 0 {
            // An unsplit class with no edges into a split class sees only
            // an injective renaming of its old signature. Include internal
            // zero-cash edges here: a split can make them observable.
            dirty.fill(false);
            for (i, row) in rows.iter().enumerate() {
                if split[labels[i]] || row.marks.iter().any(|e| split[labels[e.target]]) {
                    dirty[next[i]] = true;
                }
            }
        }
        classes = representatives.len();
        std::mem::swap(&mut labels, &mut next);
    }
}

/// Compose the physical → certified and certified → quotient indices
/// before expanding any time column. usize::MAX stays outside the graph.
fn uniformize_certified(
    rows: &[RewardRow], terminal: Vec<RewardMoments>, mut physical: Option<Vec<usize>>, times: &[Interval],
    tolerance: RewardMoments, inherited: PoissonMomentError, indicator: Option<&[f64]>,
    stages: &mut crate::control::publication::ReleaseStages,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<(Vec<(Vec<Option<RewardMoments>>, PoissonMomentError)>, Option<Vec<Option<SideColumns>>>)> {
    use crate::control::inventory::reserve_solver_items;
    stages.certified_rows = stages.certified_rows.saturating_add(rows.len());
    use crate::control::inventory::{vec_heap, with_workspace};
    let partition = with_workspace(work, |partition: &Option<(Vec<usize>, Vec<usize>)>| {
        partition.as_ref().map_or(0, |(map, sources)| vec_heap(map).saturating_add(vec_heap(sources)))
    }, |work| reward_partition(rows, &terminal, indicator, work))?;
    let (grid, probability) = if let Some((map, sources)) = partition {
        work.charge(map.len().saturating_mul(times.len()))?;
        if let Some(index) = &mut physical {
            for row in index {
                if *row != usize::MAX { *row = map[*row]; }
            }
        }
        reserve_solver_items::<(RewardRow, RewardMoments, f64)>(work, sources.len())?;
        let mut compact = Vec::with_capacity(sources.len());
        for &source in &sources {
            let original = &rows[source];
            reserve_solver_items::<RewardEdge>(work, original.marks.len())?;
            work.charge(original.marks.len().saturating_add(1))?;
            let mut row = original.clone();
            row.marks.retain_mut(|edge| {
                edge.target = map[edge.target];
                edge.target != map[source] || edge.first != Interval::point(0.0) || edge.second != Interval::point(0.0)
                    || (indicator.is_some() && edge.maker != Interval::point(0.0))
            });
            compact.push(row);
        }
        let ends = sources.iter().map(|&i| terminal[i]).collect::<Vec<_>>();
        drop(terminal);
        let g = indicator.map(|v| sources.iter().map(|&i| v[i]).collect::<Vec<_>>());
        drop(sources);
        if physical.is_none() { physical = Some(map); } else { drop(map); }
        propagate(&compact, ends, times, tolerance, inherited, g.as_deref(), stages, work)?
    } else {
        propagate(rows, terminal, times, tolerance, inherited, indicator, stages, work)?
    };
    fn expand<T: Copy>(values: Vec<T>, physical: Option<&[usize]>) -> Vec<Option<T>> {
        match physical {
            None => values.into_iter().map(Some).collect(),
            Some(index) => index.iter().map(|&row| values.get(row).copied()).collect(),
        }
    }
    let grid = grid.into_iter().map(|(values, error)| (expand(values, physical.as_deref()), error)).collect();
    Ok((grid, probability.map(|values| expand(values, physical.as_deref()))))
}

fn propagate(
    rows: &[RewardRow],
    terminal: Vec<RewardMoments>,
    times: &[Interval],
    tolerance: RewardMoments,
    inherited: PoissonMomentError,
    indicator: Option<&[f64]>,
    stages: &mut crate::control::publication::ReleaseStages,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<(Vec<(Vec<RewardMoments>, PoissonMomentError)>, Option<Vec<SideColumns>>)> {
    use crate::control::inventory::reserve_solver_items;
    if rows.is_empty()
        || rows.len() != terminal.len()
        || times.is_empty()
        || times
            .iter()
            .any(|seconds| seconds.validate().is_err() || seconds.lower < 0.0)
    {
        return Err("invalid reward moment segment".into());
    }
    tolerance.mean.validate()?;
    tolerance.second.validate()?;
    if tolerance.mean.lower <= 0.0 || tolerance.second.lower <= 0.0 {
        return Err("reward moment tail tolerance must be positive".into());
    }
    let count = rows.len();
    let workspace = times
        .len()
        .checked_add(2)
        .and_then(|n| n.checked_mul(count))
        .ok_or("reward moment workspace overflow")?;
    reserve_solver_items::<RewardMoments>(work, workspace)?;
    reserve_solver_items::<(GridPoint, Vec<RewardMoments>, PoissonMomentError)>(work, times.len())?;
    reserve_solver_items::<RewardRates>(work, count)?;
    // All these payloads have been charged above. Allocation refusal
    // must return through the same budget as the sparse solver.
    fn allocated<T>(n: usize, work: &mut dyn crate::control::inventory::SolverWork) -> Result<Vec<T>> {
        let mut out = Vec::new();
        out.try_reserve_exact(n).map_err(|_| crate::control::inventory::allocation_refused(
            work, "reward moment grid allocation refused",
        ))?;
        Ok(out)
    }
    let mut rates = allocated(count, work)?;
    let mut fixed_successors = true;
    let mut coupling = 0.0_f64;
    let mut variance = 0.0_f64;
    let mut cost = count;
    for (index, (row, end)) in rows.iter().zip(&terminal).enumerate() {
        end.mean.validate()?;
        end.second.validate()?;
        if end.second.upper < 0.0 {
            return Err("negative terminal second moment".into());
        }
        work.charge(1 + row.marks.len())?;
        let (summary, norm, fixed) = RewardRates::collect(index, row, rows)?;
        fixed_successors &= fixed;
        coupling = coupling.max(norm);
        variance = variance.max(magnitude(summary.second));
        rates.push(summary);
        cost = cost
            .checked_add(row.marks.len())
            .ok_or("reward moment work overflow")?;
    }
    let rate = rates.iter().map(|row| row.exit.upper).fold(0.0, f64::max);
    stages.quotient_rows = stages.quotient_rows.saturating_add(count);
    stages.propagation_rate = stages.propagation_rate.max(rate);
    // A zero horizon needs no transitions. Otherwise direct integration
    // is valid only when every distinct successor is a fixed input.
    let immediate = times.iter().all(|time| time.upper == 0.0);
    if fixed_successors || immediate {
        // Aggregate fixed-successor cash once per row, independent of
        // the number of requested calendar points. Keep just one row's
        // forcing on the stack, with no second graph-sized cache.
        let mut grid = allocated(times.len(), work)?;
        for &t in times {
            grid.push((allocated(count, work)?, inherited.shifted(t.scale(coupling)?)?));
        }
        let mut columns = if indicator.is_some() {
            reserve_solver_items::<SideColumns>(work, count)?;
            Some(allocated(count, work)?)
        } else { None };
        for (i, row) in rows.iter().enumerate() {
            let changing = !immediate && rates[i].exit.upper > 0.;
            let edges = if changing { row.marks.len() } else { 0 };
            work.charge(edges.checked_add(times.len()).ok_or("first-exit grid work overflow")?)?;
            let forcing = if !changing {
                None
            } else {
                Some(crate::control::local::exit(i, row, &terminal, indicator)?)
            };
            let g = Interval::point(indicator.map_or(0.0, |values| values[i]));
            for (k, &t) in times.iter().enumerate() {
                let (cash, side) = match &forcing {
                    Some(input) => input.at(terminal[i], g, t)?,
                    None => (rates[i].stationary(terminal[i], t)?, [g, rates[i].maker.mul(t)?]),
                };
                grid[k].0.push(cash);
                if k + 1 == times.len() && let Some(out) = &mut columns { out.push(side); }
            }
        }
        return Ok((grid, columns));
    }

    // Keep the absolute graph norm for Poisson tails. The quotient only
    // removes repeated sparse products; cash support is never projected.
    let mut lifts = super::price_quotient::PriceQuotient::build(rows, &terminal, indicator, work)?;
    for (i, row) in rows.iter().enumerate() {
        if lifts.source(i) != i {
            cost -= row.marks.len();
            stages.affine_aliases = stages.affine_aliases.saturating_add(1);
        }
    }
    let uniform = Interval::point(rate);
    let inverse = Interval::point(1.0).div_positive(uniform)?;
    // Precompute row coefficients once, outside the Poisson loop.
    reserve_solver_items::<DualRow>(work, count)?;
    let mut dual = rates.into_iter().map(|r| r.dual(inverse)).collect::<Result<Vec<_>>>()?;
    let maker_step = dual.iter().map(|r| r.maker.upper).fold(0.0, f64::max);
    // P is stochastic. Each step grows ||u|| by at most ||B||/Λ
    // and ||v|| by (||S1|| + 2||B||·||u||)/Λ. No assumption that
    // real marks are dominated by the physical departure clock.
    let growth = Interval::point(coupling).div_positive(uniform)?;
    let mean_start = Interval::point(
        terminal
            .iter()
            .map(|end| magnitude(end.mean))
            .fold(0.0, f64::max),
    );
    let second_start = Interval::point(
        terminal
            .iter()
            .map(|end| magnitude(end.second))
            .fold(0.0, f64::max),
    );
    let linear_second = Interval::point(variance).div_positive(uniform)?.add(growth.mul(mean_start)?.scale(2.0)?)?;
    let quadratic_second = growth.square()?;
    let zero = RewardMoments {
        mean: Interval::point(0.0),
        second: Interval::point(0.0),
    };
    let mut pending = 0usize;
    let mut grid = Vec::with_capacity(times.len());
    for &seconds in times {
        work.charge(1)?;
        let time = uniform.mul(seconds)?.max(Interval::point(0.0));
        let low = super::PoissonTails::admitted(time.lower, work)?;
        let high = if time.lower == time.upper {
            low.clone()
        } else {
            super::PoissonTails::admitted(time.upper, work)?
        };
        let (accumulated, error) = if seconds.upper == 0.0 {
            (terminal.to_vec(), Some(inherited))
        } else {
            pending += 1;
            (vec![zero; count], None)
        };
        grid.push(GridPoint {
            seconds,
            time,
            low,
            high,
            accumulated,
            slopes: lifts.accumulator(work)?,
            error,
        });
    }
    // Reuse the admitted terminal column for the first Poisson step.
    let mut current = terminal;
    let mut next = vec![zero; count];
    // The unresolved column r: accumulated at the last time node only.
    let last = grid.len() - 1;
    let mut probability_current: Option<Vec<SideColumns>> = match indicator {
        Some(g) => {
            reserve_solver_items::<SideColumns>(work, count.saturating_mul(3))?;
            Some(g.iter().map(|&v| [Interval::point(v), Interval::point(0.0)]).collect())
        }
        None => None,
    };
    let mut probability_next = probability_current.as_ref().map(|_| vec![[Interval::point(0.0); 2]; count]);
    let mut probability_sum = probability_current.as_ref().map(|_| vec![[Interval::point(0.0); 2]; count]);
    if grid[last].error.is_some() {
        // A zero-length last node: r = g.
        probability_sum = probability_current.clone();
    }
    // With no marks and zero flow P acts as the identity on all four
    // columns. Set both buffers once. Every Poisson mixture has mass one,
    // so these rows need neither sparse products nor tail corrections.
    reserve_solver_items::<bool>(work, count)?;
    let mut fixed: Vec<_> = rows.iter().map(|r| r.marks.is_empty() && r.flow == Interval::point(0.0)).collect();
    // An affine family reads the accumulated source before exact terminal
    // restoration. Keep the full recurrence for all members of a family.
    for i in 0..count {
        let source = lifts.source(i);
        if source != i {
            fixed[source] = false;
            fixed[i] = false;
        }
    }
    // Only dynamic off-diagonal edges require a product per step.
    // The full generator above still controls the tail norm and work
    // for constructing the coefficients. Never fold a price alias.
    let active = |i: usize| !fixed[i] && lifts.source(i) == i;
    let edges = rows.iter().enumerate().filter(|(i, _)| active(*i))
        .try_fold(0usize, |n, (i, r)| n.checked_add(r.marks.iter()
            .filter(|e| e.target != i && !fixed[e.target]).count()))
        .ok_or("transition coefficient overflow")?;
    reserve_solver_items::<(&RewardEdge, Interval)>(work, edges)?;
    let sources = (0..count).filter(|&i| active(i)).count();
    let copies = (0..count).filter(|&i| lifts.source(i) != i).count();
    reserve_solver_items::<(usize, usize)>(work, sources + copies)?;
    let mut dynamic = Vec::with_capacity(edges);
    let mut live = Vec::with_capacity(sources);
    let mut aliases = Vec::with_capacity(copies);
    work.charge(cost)?;
    for (i, row) in rows.iter().enumerate() {
        if fixed[i] { continue; }
        if lifts.source(i) != i {
            aliases.push((i, lifts.source(i)));
            continue;
        }
        for edge in &row.marks {
            if edge.target == i { continue; }
            let p = inverse.mul(edge.rate_bounds)?;
            if fixed[edge.target] {
                let g = probability_current.as_ref().map_or(Interval::point(0.0), |x| x[edge.target][0]);
                dual[i].fold(edge, p, current[edge.target], g)?;
            } else {
                dynamic.push((edge, p));
            }
        }
        live.push((i, dynamic.len()));
    }
    cost = (live.len() + aliases.len()).checked_add(dynamic.len()).ok_or("transition work overflow")?;
    for i in 0..count {
        if fixed[i] {
            next[i] = current[i];
            if let (Some(from), Some(to)) = (&probability_current, &mut probability_next) {
                to[i] = from[i];
            }
        }
    }
    let mut k = 0_u64;
    while pending > 0 {
        let steps = Interval::from_integer(i128::from(k));
        for (position, point) in grid.iter_mut().enumerate().filter(|(_, point)| point.error.is_none()) {
            work.charge(live.len())?;
            let GridPoint {
                seconds,
                time,
                low,
                high,
                accumulated,
                slopes,
                error,
            } = point;
            let mut weight = poisson_weight(low, k)?.hull(poisson_weight(high, k)?);
            if steps.lower > time.lower && steps.upper < time.upper {
                let mode = super::PoissonTails::admitted(steps.upper, work)?;
                weight = weight.hull(poisson_weight(&mode, k)?);
            }
            lifts.accumulate(slopes, weight)?;
            let mut sides = probability_sum.as_mut().zip(probability_current.as_ref()).filter(|_| position == last);
            for &(i, _) in &live {
                let sum = &mut accumulated[i];
                sum.mean = sum.mean.weighted(weight, current[i].mean)?;
                sum.second = sum.second.weighted(weight, current[i].second)?;
                if let Some((sums, terms)) = &mut sides {
                    for j in 0..2 { sums[i][j] = sums[i][j].weighted(weight, terms[i][j])?; }
                }
            }

            // On N=k+J>k, |m1(N)|≤a+dN and
            // |m2(N)|≤b+eN+d²N(N−1). Bound each omitted term using
            // the existing survival and excess factorial moments at k.
            let tail = high.at(k);
            let positive = |v: f64, err: f64| -> Result<Interval> {
                Ok(Interval::point(
                    Interval::point(v).add(Interval::point(err))?.upper.max(0.0),
                ))
            };
            let survival = positive(tail.survival, tail.survival_error)?;
            let extra = positive(tail.m1, tail.m1_error)?;
            let first = steps.mul(survival)?.add(extra)?;
            let second = steps
                .mul(steps.sub(Interval::point(1.0))?.max(Interval::point(0.0)))?
                .mul(survival)?
                .add(steps.mul(extra)?.scale(2.0)?)?
                .add(positive(tail.m2, tail.m2_error)?)?;
            let mean_tail = mean_start.mul(survival)?.add(growth.mul(first)?)?.upper;
            let second_tail = second_start
                .mul(survival)?
                .add(linear_second.mul(first)?)?
                .add(quadratic_second.mul(second)?)?
                .upper;
            if mean_tail <= tolerance.mean.lower && second_tail <= tolerance.second.lower {
                lifts.restore(rows, slopes, accumulated)?;
                if position == last && let Some(sums) = probability_sum.as_mut() {
                    for &(i, src) in &aliases { sums[i] = sums[src]; }
                    // 0 ≤ Pⁿg ≤ 1: the omitted Poisson mass bounds the tail.
                    for (i, sum) in sums.iter_mut().enumerate() {
                        if fixed[i] {
                            *sum = [Interval::point(indicator.ok_or("missing side column")?[i]), Interval::point(0.0)];
                            continue;
                        }
                        // V_k <= k * max_i sum_j maker_ij / Lambda.
                        sum[1] = sum[1].add(Interval::new(0.0, first.scale(maker_step)?.upper)?)?.max(Interval::point(0.0));
                        sum[0] = sum[0].add(Interval::new(0.0, survival.upper)?)?
                            .max(Interval::point(0.0)).min(Interval::point(1.0));
                    }
                }
                for (i, sum) in accumulated.iter_mut().enumerate() {
                    // Every Poisson term of a cash-absorbing row is
                    // identical. Keep its full conditional interval once,
                    // without importing a remote row's truncation tail.
                    if rows[i].marks.is_empty() && rows[i].flow == Interval::point(0.0) {
                        *sum = current[i];
                        continue;
                    }
                    sum.mean = sum.mean.add(Interval::new(-mean_tail, mean_tail)?)?;
                    sum.second = sum
                        .second
                        .add(Interval::new(-second_tail, second_tail)?)?
                        .max(Interval::point(0.0));
                }
                // The terminal mean error contracts under P. Each
                // step transfers at most 2||B||/Λ times it to v.
                let cash = Interval::point(coupling).mul(*seconds)?;
                let previous = inherited.shifted(cash)?;
                *error = Some(PoissonMomentError {
                    mean: Interval::point(previous.mean)
                        .add(Interval::point(mean_tail))?
                        .upper,
                    second: Interval::point(previous.second)
                        .add(Interval::point(second_tail))?
                        .upper,
                });
                pending -= 1;
            }
        }
        if pending == 0 {
            break;
        }
        work.charge(cost)?;
        if grid[last].error.is_some() {
            // The observation horizon may be shorter than cash settlement.
            // No later Poisson power is read by either side column.
            probability_current = None;
            probability_next = None;
        }

        let mut begin = 0;
        for &(index, end) in &live {
            let indicator = probability_current.as_deref().zip(probability_next.as_mut())
                .map(|(from, to)| (from, &mut to[index]));
            next[index] = dual[index].step(index, &current, inverse, indicator, &dynamic[begin..end])?;
            begin = end;
        }
        if let Some(to) = &mut probability_next {
            for &(i, src) in &aliases { to[i] = to[src]; }
        }
        lifts.advance(rows, &current, &mut next, uniform, work)?;
        // Test a finite remainder on a geometric schedule. For the
        // current box X, F(X) lies in X plus the outward endpoint defects
        // below. P is stochastic, so j further steps enlarge each mean
        // endpoint by at most j*d. The second moment also receives
        // 2 B/Lambda times each intermediate error, hence j*(j-1).
        // This bounds every finite Poisson power even without absorption.
        if k.saturating_add(1).is_power_of_two() && grid.iter().any(|p| p.error.is_none() && p.time.lower > k as f64) {
            let point = Interval::point;
            let zero = point(0.);
            let mut defect = [0_f64; 4];
            let mut include = |j: usize, x: Interval, y: Interval| -> Result<()> {
                defect[j] = defect[j].max(point(x.lower).sub(point(y.lower))?.upper)
                    .max(point(y.upper).sub(point(x.upper))?.upper);
                Ok(())
            };
            work.charge(count)?;
            for i in 0..count {
                if fixed[i] { continue; }
                let mut cash = next[i];
                let mut side = probability_next.as_ref().map(|col| col[i]);
                if lifts.source(i) != i {
                    // Slopes preserve cross-row correlations. Recheck the
                    // raw row independently before using a box induction.
                    work.charge(rows[i].marks.len())?;
                    let mut row = dual[i];
                    for edge in &rows[i].marks {
                        if edge.target == i { continue; }
                        let p = inverse.mul(edge.rate_bounds)?;
                        let g = probability_current.as_ref().map_or([zero;2], |x| x[edge.target]);
                        row.fold(edge, p, current[edge.target], g[0])?;
                        row.maker = row.maker.weighted(p, g[1])?;
                    }
                    cash = row.step(i, &current, inverse, probability_current.as_deref().zip(side.as_mut()), &[])?;
                }
                include(0, current[i].mean, cash.mean)?;
                include(1, current[i].second, cash.second)?;
                if let (Some(prev), Some(y)) = (&probability_current, side) {
                    for j in 0..2 { include(2+j, prev[i][j], y[j])?; }
                }
            }
            for (position, node) in grid.iter_mut().enumerate() {
                if node.error.is_some() || node.time.lower <= k as f64 { continue; }
                let tail = node.high.at(k);
                let low = node.low.at(k);
                let mass = Interval::new(
                    point(low.survival).sub(point(low.survival_error))?.lower.max(0.),
                    point(tail.survival).add(point(tail.survival_error))?.upper.min(1.),
                )?;
                let j = point(tail.m1).add(point(tail.m1_error))?;
                let jj = point(tail.m2).add(point(tail.m2_error))?;
                let dm = j.scale(defect[0])?.upper;
                let ds = j.scale(defect[1])?.add(jj.mul(growth)?.scale(defect[0])?)?.upper;
                if dm > tolerance.mean.lower || ds > tolerance.second.lower { continue; }
                let side_error = [j.scale(defect[2])?.upper, j.scale(defect[3])?.upper];
                if position == last && side_error.iter().any(|&e| e > f64::EPSILON.sqrt()) { continue; }
                work.charge(count)?;
                lifts.restore(rows, &node.slopes, &mut node.accumulated)?;
                if position == last && let Some(sums) = &mut probability_sum {
                    for &(i, src) in &aliases { sums[i] = sums[src]; }
                }
                let extend = |sum: Interval, x: Interval, err: f64| {
                    sum.weighted(mass, x)?.add(Interval::new(-err, err)?)
                };
                for (i, sum) in node.accumulated.iter_mut().enumerate() {
                    if fixed[i] {
                        *sum = current[i];
                    } else {
                        sum.mean = extend(sum.mean, current[i].mean, dm)?;
                        sum.second = extend(sum.second, current[i].second, ds)?.max(zero);
                    }
                    if position == last && let (Some(sums), Some(x)) = (&mut probability_sum, &probability_current) {
                        for c in 0..2 {
                            sums[i][c] = if fixed[i] { x[i][c] } else {
                                extend(sums[i][c], x[i][c], side_error[c])?.max(zero)
                            };
                        }
                        sums[i][0] = sums[i][0].min(point(1.));
                    }
                }
                let prior = inherited.shifted(point(coupling).mul(node.seconds)?)?;
                node.error = Some(PoissonMomentError {
                    mean: point(prior.mean).add(point(dm))?.upper,
                    second: point(prior.second).add(point(ds))?.upper,
                });
                pending -= 1;
            }
        }
        if let (Some(from), Some(to)) = (probability_current.as_mut(), probability_next.as_mut()) {
            std::mem::swap(from, to);
        }
        std::mem::swap(&mut current, &mut next);
        k = k
            .checked_add(1)
            .ok_or("reward moment Poisson index overflow")?;
    }
    stages.poisson_steps = stages.poisson_steps.saturating_add(k);
    let grid = grid.into_iter()
        .map(|point| {
            Ok((
                point.accumulated,
                point.error.ok_or("unresolved reward moment time node")?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((grid, probability_sum))
}

#[cfg(test)]
#[test]
fn finite_remainder_preserves_transient_cash_and_indicator() {
    let p = Interval::point;
    let row = |marks| RewardRow { settled: false, price: None, flow: p(0.), marks };
    let edge = |target, change, rate| {
        let mut e = RewardEdge::new(target);
        e.absorb(rate, p(change)).unwrap();
        e.maker = p(rate);
        e
    };
    // A -> B -> C, at independent Exp(200) clocks. Cash is
    // 0 before A departs, +3 in B and -2 in C.
    let rows = [row(vec![edge(1,3.,200.)]), row(vec![edge(2,-5.,200.)]), row(vec![])];
    let mut stages = crate::control::publication::ReleaseStages::default();
    let mut budget = usize::MAX;
    let (grid, side) = propagate(&rows, vec![RewardMoments::deterministic(p(0.)).unwrap();3],
        &[p(0.),p(0.01),p(10.)], RewardMoments { mean:p(1e-9), second:p(1e-8) },
        PoissonMomentError::default(), Some(&[1.,1.,0.]), &mut stages, &mut budget).unwrap();
    for ((values,_), t) in grid.iter().zip([0.,0.01,10.]) {
        let z: f64 = 200. * t;
        let a = (-z).exp();
        let b = z * a;
        let c = 1. - a - b;
        assert!(values[0].mean.contains(3.*b - 2.*c));
        assert!(values[0].second.contains(9.*b + 4.*c));
        assert!(values[0].mean.width() < 1e-7);
    }
    let side = side.unwrap();
    assert!(side[0][0].contains(0.) && side[0][1].contains(2.));
    assert!(stages.poisson_steps < 100);
}

#[cfg(test)]
#[test]
fn finite_remainder_preserves_recurrent_chain() {
    let p = Interval::point;
    // A <-> B, end cash -1 in A and 2 in B. At stationarity
    // the mean is 1, the second moment is 3 and P(A)=1/3.
    let row = |target, rate| {
        let mut e = RewardEdge::new(target);
        e.absorb(rate, p(0.)).unwrap();
        RewardRow { settled: false, price: None, flow: p(0.), marks: vec![e] }
    };
    let rows = [row(1,200.), row(0,100.)];
    let end = [-1.,2.].map(|x| RewardMoments::deterministic(p(x)).unwrap()).to_vec();
    let mut stages = crate::control::publication::ReleaseStages::default();
    let mut budget = usize::MAX;
    let (grid, side) = propagate(&rows, end, &[p(0.005),p(10.)],
        RewardMoments { mean:p(1e-9), second:p(1e-8) }, PoissonMomentError::default(),
        Some(&[1.,0.]), &mut stages, &mut budget).unwrap();
    for ((values,_), t) in grid.iter().zip([0.005_f64,10.]) {
        for (i,r) in values.iter().enumerate() {
            let a = 1./3. + (f64::from(i==0) - 1./3.) * (-300.*t).exp();
            assert!(r.mean.contains(2. - 3.*a));
            assert!(r.second.contains(4. - 3.*a));
            assert!(r.second.width() < 1e-6);
        }
    }
    assert!(side.unwrap().iter().all(|s| s[0].contains(1./3.)));
    assert!(stages.poisson_steps < 200);
}

#[test]
fn equal_cash_moments_can_reverse_utility_against_keep() {
    // Both distributions have mean m and variance 1e-4. A two-moment
    // reader must cover both signs, even with exact continuation cash.
    let m = 0.0000497;
    let exact = |a, b, p: f64| {
        finite_utility(Interval::point(m + a)).unwrap().scale(p).unwrap()
            .add(finite_utility(Interval::point(m + b)).unwrap().scale(1. - p).unwrap()).unwrap()
    };
    let left = exact(-0.01, 0.01, 0.5);
    let right = exact(-0.005, 0.02, 0.8);
    assert!(left.upper < 0. && right.lower > 0.);
    let envelope = RewardMoments {
        mean: Interval::point(m),
        second: Interval::point(m*m + 0.0001),
    }.utility(Interval::point(1.)).unwrap();
    assert!(envelope.lower <= left.lower && right.upper <= envelope.upper);
}

#[test]
fn conditional_continuation_preserves_cash_cross_term() {
    let branch = |a, h| RewardMoments::deterministic(Interval::point(h)).unwrap()
        .shifted(Interval::point(a)).unwrap();
    // Identical marginals for stage cash and continuation, different pairing.
    for sign in [-1., 1.] {
        let paired = branch(sign,sign);
        let offset = branch(sign,-sign);
        assert!(paired.second.contains(4.) && offset.second.contains(0.));
        assert!(paired.second.lower > offset.second.upper);
    }
}
