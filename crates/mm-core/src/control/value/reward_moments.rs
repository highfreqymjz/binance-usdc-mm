//! Backward Markov reward moments on physical states.
//!
//! Monetary amounts use the same unit as initial wealth. Each mark must
//! carry its own cash change before marks sharing a successor are merged.

use crate::{Result, control::interval::Interval};

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RewardMoments {
    pub mean: Interval,
    pub second: Interval,
}

impl RewardMoments {
    pub(crate) fn deterministic(change: Interval) -> Result<Self> {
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

    /// Enclose E[log(1 + C/w)] from the cumulative moments and a certified
    /// terminal floor: every path ends with C/w ≥ `floor` > −1, so
    /// Y = 1 + C/w ≥ δ = 1 + floor > 0. No finite gain bound is needed.
    ///
    /// Lower: use log δ and the quadratic minorant on the support.
    /// Its excess over the second-order Taylor coefficient bounds
    /// the negative remainder without subtracting nearly equal terms.
    ///
    /// Upper: Jensen, log(1 + m), always (Y > 0 a.s.). With a certified
    /// gain ceiling g also the pathwise log(1 + g) and the Taylor upper
    /// remainder min(g/3, 1/2)·s; without one, t²/(1+t) ≤ t gives 1/2·s.
    pub(crate) fn log_growth(
        self,
        wealth: Interval,
        floor: f64,
        ceiling: Option<f64>,
    ) -> Result<(Interval, f64)> {
        if !floor.is_finite() || ceiling.is_some_and(|gain| !gain.is_finite() || gain < floor) {
            return Err("invalid normalized cash floor or ceiling".into());
        }
        if floor <= -1.0 {
            return Err(
                "Unknown: no strictly positive terminal wealth floor is certified".into(),
            );
        }
        let normalized_mean = self.mean.div_positive(wealth)?;
        let normalized_second = self.second.div_positive(wealth)?.div_positive(wealth)?;
        if normalized_second.upper < 0.0 {
            return Err("negative cumulative reward second moment".into());
        }
        let normalized_second =
            Interval::new(normalized_second.lower.max(0.0), normalized_second.upper)?;
        let loss = Interval::point((-floor).max(0.0));
        let three = Interval::point(3.0);
        let one = Interval::point(1.0);
        let moment_upper = Interval::point(normalized_second.upper);
        // (x − ln(1+x))/x² decreases on (−1, ∞). At x = −ρ the
        // coefficient is Σ_{k≥2} ρ^{k−2}/k. Bound the tail k≥4 by
        // ρ²/(4(1−ρ)) and keep the quadratic term separate.
        let negative_factor = loss.div_positive(three)?
            .add(loss.square()?.div_positive(Interval::point(4.0).mul(one.sub(loss)?)?)?)?;
        let negative = negative_factor.mul(moment_upper)?.upper;
        let positive_factor = match ceiling {
            Some(gain) => Interval::point(gain.max(0.0)).div_positive(three)?.upper.min(0.5),
            None => 0.5,
        };
        let positive = Interval::point(positive_factor).mul(moment_upper)?.upper;
        let quadratic = normalized_mean.sub(Interval::point(0.5).mul(normalized_second)?)?;
        let taylor = quadratic.add(Interval::new(-negative, positive)?)?;
        let floor_log = Interval::point(floor).ln_1p()?;
        let mut upper = taylor.upper.min(self.jensen_upper(wealth)?);
        if let Some(gain) = ceiling {
            upper = upper.min(Interval::point(gain).ln_1p()?.upper);
        }
        let mut lower = taylor.lower.max(floor_log.lower);
        // A quadratic tangent to log(1+x) at z and interpolating it at h
        // has residual f'''(ξ)(x-z)^2(x-h)/6. Thus h=floor gives a lower
        // bound, h=ceiling an upper. A two-point law on {h,z} matches
        // the first two moments for z=(s-hm)/(m-h). Only the choice of
        // tangent uses midpoints. Any finite z>-1 proves the same sign.
        let contact = |h: f64| -> Result<Option<Interval>> {
            let m = normalized_mean.midpoint();
            if m == h { return Ok(None); }
            let z = (normalized_second.midpoint() - h * m) / (m - h);
            if !z.is_finite() || z <= -1.0 || z == h { return Ok(None); }
            let z = Interval::point(z);
            let h = Interval::point(h);
            let base = z.ln_1p()?;
            let scale = one.add(z)?;
            let gap = h.sub(z)?;
            let denom = gap.square()?;
            if denom.lower <= 0.0 { return Ok(None); }
            let curvature = h.ln_1p()?.sub(base)?.sub(gap.div_positive(scale)?)?.div_positive(denom)?;
            let variance = normalized_second.sub(z.mul(normalized_mean)?.scale(2.0)?)?
                .add(z.square()?)?.max(Interval::point(0.0));
            Ok(Some(base.add(normalized_mean.sub(z)?.div_positive(scale)?)?.add(curvature.mul(variance)?)?))
        };
        // Optional intersections cannot invalidate an already certified
        // enclosure when a nearly coincident contact overflows.
        if let Ok(Some(bound)) = contact(floor) { lower = lower.max(bound.lower); }
        if let Some(h) = ceiling && let Ok(Some(bound)) = contact(h) { upper = upper.min(bound.upper); }
        if lower > upper {
            return Err(
                "Unknown: cumulative moments and the terminal floor have incompatible value bounds"
                    .into(),
            );
        }
        let span = Interval::point(negative)
            .add(Interval::point(positive))?
            .upper;
        Ok((Interval::new(lower, upper)?, span))
    }

    /// Jensen upper bound for the same terminal wealth objective. A mean
    /// cannot certify a finite lower bound or rule out terminal bankruptcy.
    pub(crate) fn jensen_upper(self, wealth: Interval) -> Result<f64> {
        let mean_ratio_upper = self.mean.div_positive(wealth)?.upper;
        Ok(Interval::point(mean_ratio_upper).ln_1p()?.upper)
    }
}

/// ETFSP boundary responsibility of one unbuilt physical state (the
/// learner supplies `moments` from the Hawkes and marked event
/// law's finite-time Lyapunov moment certificates; the reward/terminal supplies the real
/// capital and terminal solvency parts). Every field holds from that
/// state for every remaining time in [0, horizon] up to the valuation's
/// end, terminal responsibility included, so it is an envelope of
/// m_{k,B}(T − σ) for every first exit time σ. A certificate holds only
/// for the event model it was derived on (frozen conditional intensities
/// or the full self-exciting evolution); its producer states which.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BoundaryCertificate {
    /// E[C] and E[C²] of the remaining cumulative cash.
    pub moments: RewardMoments,
    /// Remaining path cash range, if proved: a lower bound, and an
    /// upper bound when one is proved.
    pub support: Option<CashSupport>,
    /// Start wealth funding every remaining opening reaction, if proved.
    pub required_wealth: Option<f64>,
}

impl BoundaryCertificate {
    pub(crate) fn validate(&self) -> Result<()> {
        self.moments.mean.validate()?;
        self.moments.second.validate()?;
        if self.moments.second.upper < 0.0 {
            return Err("boundary certificate has a negative second moment".into());
        }
        if let Some(support) = self.support {
            support.validate()?;
            if !self.moments.mean.lower.is_finite() || support.lower > self.moments.mean.upper
                || support.upper.is_some_and(|upper| upper < self.moments.mean.lower)
            {
                return Err("boundary certificate mean outside its support".into());
            }
        }
        if self.required_wealth.is_some_and(|floor| !floor.is_finite() || floor < 0.0) {
            return Err("invalid boundary certificate funding requirement".into());
        }
        Ok(())
    }
}

/// The marks from one physical state to one successor, aggregated as they
/// are generated (nothing per mark is kept): with λ_e, d_e each mark's
/// rate and cash enclosure,
///
/// - `rate` = Σ λ_e;
/// - `first` ⊇ Σ λ_e d_e (D_ij: m₁' = L m₁ + b₁, m₂' gains 2 D m₁);
/// - `second` ⊇ Σ λ_e d_e² (b₂), each square enclosed before summing;
/// - `support` = hull d_e (cumulative cash support: hull(d_e + c_j) =
///   hull d_e + c_j);
/// - `release` = max(−d_e.lower) and `capital` = max(K_e.upper − d_e.lower)
///   over marks with an opening requirement K_e (the funded-reaction
///   floor: max_e(max(c_j, K_e) − d_e.lower) = max(c_j + release, capital)).
///
/// Every quantity the moment, support and funding recursions read is a
/// sum or a maximum over the marks, so the aggregate gives the same
/// enclosures as the marks themselves.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RewardEdge {
    pub target: usize,
    pub rate: f64,
    pub first: Interval,
    pub second: Interval,
    pub support: Interval,
    /// Source qX in money, evaluated from integer price and quantity
    /// atoms. Present only when *every* mark is pure inventory repricing.
    pub inventory_potential: Option<Interval>,
    pub release: f64,
    pub capital: Option<f64>,
}

impl RewardEdge {
    pub(crate) fn new(target: usize) -> Self {
        let zero = Interval::point(0.0);
        Self {
            target, rate: 0.0, first: zero, second: zero,
            support: Interval { lower: f64::INFINITY, upper: f64::NEG_INFINITY },
            inventory_potential: None,
            release: f64::NEG_INFINITY, capital: None,
        }
    }

    /// Absorb one mark of positive rate.
    pub(crate) fn absorb(&mut self, rate: f64, change: Interval, required_after: Option<Interval>) -> Result<()> {
        change.validate()?;
        if !(rate.is_finite() && rate > 0.0) {
            return Err("invalid marked reward rate".into());
        }
        let weight = Interval::point(rate);
        self.rate += rate;
        self.first = self.first.add(weight.mul(change)?)?;
        self.second = self.second.add(weight.mul(change.square()?)?)?;
        self.support = Interval {
            lower: self.support.lower.min(change.lower),
            upper: self.support.upper.max(change.upper),
        };
        self.release = self.release.max(Interval::point(0.0).sub(Interval::point(change.lower))?.upper);
        if let Some(capital) = required_after {
            capital.validate()?;
            let needed = Interval::point(capital.upper).sub(Interval::point(change.lower))?.upper;
            self.capital = Some(self.capital.map_or(needed, |held| held.max(needed)));
        }
        Ok(())
    }

    fn validate(&self, count: usize) -> Result<()> {
        if self.target >= count || !(self.rate.is_finite() && self.rate > 0.0)
            || self.support.validate().is_err() || !self.release.is_finite()
            || self.capital.is_some_and(|capital| !capital.is_finite())
        {
            return Err("invalid marked reward successor or rate".into());
        }
        self.first.validate()?;
        self.second.validate()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RewardRow {
    pub flow: Interval,
    /// One aggregate per successor, ascending in target.
    pub marks: Vec<RewardEdge>,
}

fn magnitude(value: Interval) -> f64 {
    value.lower.abs().max(value.upper.abs())
}

/// L excludes self transitions. D and S include every real mark.
/// The diagonal of B = D + diag(flow) multiplies the source mean.
#[derive(Clone, Copy)]
struct RewardRates {
    exit: Interval,
    diagonal: Interval,
    first: Interval,
    second: Interval,
}

impl RewardRates {
    fn collect(index: usize, row: &RewardRow, count: usize) -> Result<(Self, f64)> {
        row.flow.validate()?;
        let zero = Interval::point(0.0);
        let mut rates = Self { exit: zero, diagonal: row.flow, first: row.flow, second: zero };
        let mut off_diagonal = zero;
        for edge in &row.marks {
            edge.validate(count)?;
            if edge.target == index {
                rates.diagonal = rates.diagonal.add(edge.first)?;
            } else {
                rates.exit = rates.exit.add(Interval::point(edge.rate))?;
                off_diagonal = off_diagonal.add(Interval::point(magnitude(edge.first)))?;
            }
            rates.first = rates.first.add(edge.first)?;
            rates.second = rates.second.add(edge.second)?;
        }
        let norm = off_diagonal.add(Interval::point(magnitude(rates.diagonal)))?.upper;
        Ok((rates, norm))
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

/// P = I + L/Λ, u' = Pu + B1/Λ, v' = Pv + (S1 + 2Bu)/Λ.
fn uniform_step(
    index: usize,
    row: &RewardRow,
    rates: RewardRates,
    current: &[RewardMoments],
    uniform: Interval,
    mut indicator: Option<(&[Interval], &mut Interval)>,
) -> Result<RewardMoments> {
    let idle = Interval::point(1.0)
        .sub(rates.exit.div_positive(uniform)?)?
        .max(Interval::point(0.0));
    if let Some((from, to)) = &mut indicator { **to = from[index].mul(idle)?; }
    let source = current[index];
    let mut mean = source.mean.mul(idle)?.add(rates.first.div_positive(uniform)?)?;
    let mut second = source.second.mul(idle)?;
    let mut cross = rates.diagonal.mul(source.mean)?;
    for edge in &row.marks {
        if edge.target == index { continue; }
        let successor = current[edge.target];
        let probability = Interval::point(edge.rate).div_positive(uniform)?;
        if let Some((from, to)) = &mut indicator {
            **to = (**to).add(from[edge.target].mul(probability)?)?;
        }
        mean = mean.add(successor.mean.mul(probability)?)?;
        second = second.add(successor.second.mul(probability)?)?;
        cross = cross.add(edge.first.mul(successor.mean)?)?;
    }
    second = second.add(rates.second.add(cross.scale(2.0)?)?.div_positive(uniform)?)?;
    Ok(RewardMoments { mean, second })
}

fn poisson_weight(tails: &super::PoissonTails, step: u64) -> Result<Interval> {
    let (weight, error) = tails.pmf(step);
    if !error.is_finite() || error >= 1.0 {
        return Interval::new(0.0, 1.0);
    }
    let error = Interval::point(error);
    let one = Interval::point(1.0);
    let estimate = Interval::point(weight);
    let lower = estimate.div_positive(one.add(error)?)?.lower.next_down();
    let upper = estimate.div_positive(one.sub(error)?)?.upper.next_up();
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
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<(Vec<Option<RewardMoments>>, PoissonMomentError)> {
    uniformize_grid(generator, terminal, &[seconds], tolerance, inherited, work)?
        .pop()
        .ok_or("missing reward moment result".into())
}

/// Rows that reach (or are) a row whose terminal is None: reverse
/// reachability over the marked edges, O(rows + edges).
pub(crate) fn uncertified(
    rows: &[RewardRow],
    terminal: &[Option<RewardMoments>],
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Vec<bool>> {
    use crate::control::inventory::reserve_solver_items;
    let n = rows.len();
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
    let mut unknown: Vec<bool> = terminal.iter().map(Option::is_none).collect();
    let mut stack: Vec<usize> = (0..n).filter(|&i| unknown[i]).collect();
    while let Some(j) = stack.pop() {
        for &i in &source[incoming[j]..incoming[j + 1]] {
            if !unknown[i] {
                unknown[i] = true;
                stack.push(i);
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
    error: Option<PoissonMomentError>,
}

/// Every node shares P^k applied to the same terminal columns. Its own
/// Poisson weights and tail bounds determine when its accumulation can stop.
/// Rows reaching an uncertified terminal come back None at every node;
/// no other row reads them, so their placeholder never enters a value.
pub(crate) fn uniformize_grid(
    generator: &crate::control::kernel::generator::JointRows,
    terminal: &[Option<RewardMoments>],
    times: &[Interval],
    tolerance: RewardMoments,
    inherited: PoissonMomentError,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Vec<(Vec<Option<RewardMoments>>, PoissonMomentError)>> {
    uniformize_grid_with(generator, terminal, times, tolerance, inherited, None, work).map(|(grid, _)| grid)
}

/// `uniformize_grid` with one more column in the same propagation: for a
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
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<(Vec<(Vec<Option<RewardMoments>>, PoissonMomentError)>, Option<Vec<Option<Interval>>>)> {
    let rows = generator.reward_rows()?;
    if indicator.is_some_and(|g| g.len() != terminal.len() || g.iter().any(|v| !(0.0..=1.0).contains(v))) {
        return Err("invalid unresolved indicator".into());
    }
    if rows.len() != terminal.len() {
        return Err("invalid reward moment segment".into());
    }
    let unknown = uncertified(rows, terminal, work)?;
    use crate::control::inventory::reserve_solver_items;
    if !unknown.iter().any(|missing| *missing) {
        reserve_solver_items::<RewardMoments>(work, terminal.len())?;
        let ends = terminal.iter().copied().flatten().collect::<Vec<_>>();
        let (grid, probability) = uniformize_certified(rows, &ends, times, tolerance, inherited, indicator, work)?;
        // The compact solver admits dense RewardMoments. Conversion to
        // the published optional layout allocates different buffers even
        // when every row is certified. Admit them as on the sparse path.
        reserve_solver_items::<Option<RewardMoments>>(work, rows.len().saturating_mul(times.len()))?;
        let grid = grid.into_iter().map(|(values, error)| (values.into_iter().map(Some).collect(), error)).collect();
        return Ok((grid, probability.map(|r| r.into_iter().map(Some).collect())));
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
    reserve_solver_items::<Option<RewardMoments>>(work, rows.len().saturating_mul(times.len()))?;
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
    let compact_indicator = indicator.map(|g| (0..rows.len()).filter(|&i| !unknown[i]).map(|i| g[i]).collect::<Vec<_>>());
    let (grid, probability) = uniformize_certified(
        &compact, &ends, times, tolerance, inherited, compact_indicator.as_deref(), work,
    )?;
    let grid = grid.into_iter().map(|(values, error)| {
        (map.iter().map(|&i| values.get(i).copied()).collect(), error)
    }).collect();
    let probability = probability.map(|r| map.iter().map(|&i| r.get(i).copied()).collect());
    Ok((grid, probability))
}

/// A price quotient of the *evaluated* generator. Absolute states, their
/// solvency cuts, calendar jumps and policy observations remain distinct.
/// If each real edge is pure inventory repricing into the identical
/// absolute destination j, its cash is qX_j-qX_i. For a representative r
/// the difference o=qX_r-qX_i is constant over all such marks. The same
/// terminal translation is required for the no-jump path. Virtual jumps
/// retain o and equal continuous flows preserve the translation.
///
/// The five coefficients in this money coordinate are (u,1,v,2u,1):
/// m1=u+o, m2=v+2ou+o². This is a restricted affine family. No equality
/// of observed prices or comparison of endpoints certifies a general
/// translation of fees, liquidation, isolated collateral or rate laws.
#[derive(Clone, Copy)]
struct PriceLift {
    source: usize,
    offset: Interval,
}

fn price_lifts(
    rows: &[RewardRow], terminal: &[RewardMoments], indicator: Option<&[f64]>,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Vec<(usize, PriceLift)>> {
    use crate::control::inventory::{allocation_refused, reserve_solver_items};
    use std::hash::{Hash, Hasher};
    let mut by_law = std::collections::HashMap::<u64, usize>::new();
    let mut lifts = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(anchor) = row.marks.first().and_then(|edge| edge.inventory_potential) else { continue };
        work.charge(row.marks.len().saturating_add(1))?;
        if row.marks.iter().any(|edge| edge.target == i || edge.inventory_potential != Some(anchor)) {
            continue;
        }
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        for edge in &row.marks {
            edge.target.hash(&mut hash);
            edge.rate.to_bits().hash(&mut hash);
        }
        let key = hash.finish();
        let Some(&source) = by_law.get(&key) else {
            if by_law.len() == by_law.capacity() {
                let more = by_law.len().max(1);
                reserve_solver_items::<(u64, usize)>(work, more.saturating_mul(2))?;
                by_law.try_reserve(more).map_err(|_| allocation_refused(work, "price quotient index"))?;
            }
            by_law.insert(key, i);
            continue;
        };
        // Hashes only propose a class. Check every target and rate. A
        // common target has the same inventory, so q is the same as well.
        let reference = &rows[source];
        if reference.flow != row.flow || indicator.is_some_and(|g| g[source] != g[i])
            || reference.marks.len() != row.marks.len()
            || !reference.marks.iter().zip(&row.marks).all(|(a, b)| a.target == b.target && a.rate == b.rate)
        { continue; }
        let Some(base) = reference.marks[0].inventory_potential else { continue };
        let Ok(offset) = base.sub(anchor) else { continue };
        // A translated terminal must be contained in the representative
        // enclosure; overlap alone is insufficient. No widening of the
        // representative or inference from the wealth interval is allowed.
        let Ok(end) = terminal[i].shifted(Interval::point(0.0).sub(offset)?) else { continue };
        let contains = |a: Interval, b: Interval| a.lower <= b.lower && b.upper <= a.upper;
        if !contains(terminal[source].mean, end.mean) || !contains(terminal[source].second, end.second) {
            continue;
        }
        if lifts.len() == lifts.capacity() {
            let more = lifts.len().max(1);
            reserve_solver_items::<(usize, PriceLift)>(work, more)?;
            lifts.try_reserve_exact(more).map_err(|_| allocation_refused(work, "price quotient offsets"))?;
        }
        lifts.push((i, PriceLift { source, offset }));
    }
    Ok(lifts)
}

fn uniformize_certified(
    rows: &[RewardRow],
    terminal: &[RewardMoments],
    times: &[Interval],
    tolerance: RewardMoments,
    inherited: PoissonMomentError,
    indicator: Option<&[f64]>,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<(Vec<(Vec<RewardMoments>, PoissonMomentError)>, Option<Vec<Interval>>)> {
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
        .checked_add(3)
        .and_then(|n| n.checked_mul(count))
        .ok_or("reward moment workspace overflow")?;
    reserve_solver_items::<RewardMoments>(work, workspace)?;
    reserve_solver_items::<(GridPoint, Vec<RewardMoments>, PoissonMomentError)>(work, times.len())?;
    reserve_solver_items::<RewardRates>(work, count)?;
    let mut rates = Vec::with_capacity(count);
    let mut coupling = 0.0_f64;
    let mut variance = 0.0_f64;
    let mut cost = count;
    for (index, (row, end)) in rows.iter().zip(terminal).enumerate() {
        end.mean.validate()?;
        end.second.validate()?;
        if end.second.upper < 0.0 {
            return Err("negative terminal second moment".into());
        }
        let (summary, norm) = RewardRates::collect(index, row, count)?;
        coupling = coupling.max(norm);
        variance = variance.max(magnitude(summary.second));
        rates.push(summary);
        cost = cost
            .checked_add(row.marks.len())
            .ok_or("reward moment work overflow")?;
    }
    work.charge(cost)?;
    let rate = rates.iter().map(|row| row.exit.upper).fold(0.0, f64::max);
    if rate == 0.0 || times.iter().all(|time| time.upper == 0.0) {
        return times
            .iter()
            .map(|&seconds| {
                work.charge(count)?;
                let moments = rates
                    .iter()
                    .zip(terminal)
                    .map(|(row, end)| row.stationary(*end, seconds))
                    .collect::<Result<_>>()?;
                let flow = Interval::point(coupling).mul(seconds)?;
                Ok((moments, inherited.shifted(flow)?))
            })
            .collect::<Result<Vec<_>>>()
            .map(|grid| (grid, indicator.map(|g| g.iter().map(|&v| Interval::point(v)).collect())));
    }

    // Keep the absolute graph norm for Poisson tails. The quotient only
    // removes repeated sparse products; cash support is never projected.
    let lifts = price_lifts(rows, terminal, indicator, work)?;
    for &(row, _) in &lifts { cost -= rows[row].marks.len(); }
    let uniform = Interval::point(rate);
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
            error,
        });
    }
    let mut current = terminal.to_vec();
    let mut next = vec![zero; count];
    // The unresolved column r: accumulated at the last time node only.
    let last = grid.len() - 1;
    let mut probability_current: Option<Vec<Interval>> = match indicator {
        Some(g) => {
            reserve_solver_items::<Interval>(work, count.saturating_mul(3))?;
            Some(g.iter().map(|&v| Interval::point(v)).collect())
        }
        None => None,
    };
    let mut probability_next = probability_current.as_ref().map(|_| vec![Interval::point(0.0); count]);
    let mut probability_sum = probability_current.as_ref().map(|_| vec![Interval::point(0.0); count]);
    if grid[last].error.is_some() {
        // A zero-length last node: r = g.
        probability_sum = probability_current.clone();
    }
    let mut k = 0_u64;
    while pending > 0 {
        let steps = Interval::from_integer(i128::from(k));
        for (position, point) in grid.iter_mut().enumerate().filter(|(_, point)| point.error.is_none()) {
            work.charge(count)?;
            let GridPoint {
                seconds,
                time,
                low,
                high,
                accumulated,
                error,
            } = point;
            let mut weight = poisson_weight(low, k)?.hull(poisson_weight(high, k)?);
            if steps.lower > time.lower && steps.upper < time.upper {
                let mode = super::PoissonTails::admitted(steps.upper, work)?;
                weight = weight.hull(poisson_weight(&mode, k)?);
            }
            for (sum, term) in accumulated.iter_mut().zip(&current) {
                sum.mean = sum.mean.add(weight.mul(term.mean)?)?;
                sum.second = sum.second.add(weight.mul(term.second)?)?;
            }
            if position == last && let (Some(sums), Some(terms)) = (probability_sum.as_mut(), probability_current.as_ref()) {
                for (sum, term) in sums.iter_mut().zip(terms) {
                    *sum = sum.add(weight.mul(*term)?)?;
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
                if position == last && let Some(sums) = probability_sum.as_mut() {
                    // 0 ≤ Pⁿg ≤ 1: the omitted Poisson mass bounds the tail.
                    for sum in sums.iter_mut() {
                        *sum = sum.add(Interval::new(0.0, survival.upper)?)?
                            .max(Interval::point(0.0)).min(Interval::point(1.0));
                    }
                }
                for sum in accumulated.iter_mut() {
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

        let mut aliases = lifts.iter().peekable();
        for (index, (row, &summary)) in rows.iter().zip(&rates).enumerate() {
            if let Some(&&(_, lift)) = aliases.peek().filter(|entry| entry.0 == index) {
                // Representatives were inserted earlier in this same pass.
                next[index] = next[lift.source].shifted(lift.offset)?;
                if let Some(to) = &mut probability_next { to[index] = to[lift.source]; }
                aliases.next();
                continue;
            }
            let indicator = probability_current.as_deref().zip(probability_next.as_mut())
                .map(|(from, to)| (from, &mut to[index]));
            next[index] = uniform_step(index, row, summary, &current, uniform, indicator)?;
        }
        if let (Some(from), Some(to)) = (probability_current.as_mut(), probability_next.as_mut()) {
            std::mem::swap(from, to);
        }
        std::mem::swap(&mut current, &mut next);
        k = k
            .checked_add(1)
            .ok_or("reward moment Poisson index overflow")?;
    }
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

/// Strongly connected components of the marked graph, in reverse
/// topological order (every component after all it reaches): iterative
/// Tarjan, O(rows + edges), work and memory admitted first. Returns the
/// component of each row and the members of each component, flat.
fn components(
    rows: &[RewardRow],
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<(Vec<usize>, Vec<usize>, Vec<usize>)> {
    use crate::control::inventory::reserve_solver_items;
    let n = rows.len();
    let edges = rows
        .iter()
        .try_fold(0usize, |total, row| total.checked_add(row.marks.len()))
        .ok_or("component work overflow")?;
    work.charge(n.checked_add(edges).ok_or("component work overflow")?)?;
    // index, low, component, stack, frames (row, next edge), order, starts.
    reserve_solver_items::<usize>(
        work,
        n.checked_mul(8).and_then(|size| size.checked_add(1)).ok_or("component workspace overflow")?,
    )?;
    reserve_solver_items::<bool>(work, n)?;
    const UNSEEN: usize = usize::MAX;
    let mut index = vec![UNSEEN; n];
    let mut low = vec![0usize; n];
    let mut component = vec![UNSEEN; n];
    let mut on_stack = vec![false; n];
    let mut stack = Vec::with_capacity(n);
    let mut frames: Vec<(usize, usize)> = Vec::with_capacity(n);
    let mut members = Vec::with_capacity(n);
    let mut starts = Vec::with_capacity(n + 1);
    starts.push(0usize);
    let mut counter = 0usize;
    for root in 0..n {
        if index[root] != UNSEEN {
            continue;
        }
        frames.push((root, 0));
        index[root] = counter;
        low[root] = counter;
        counter += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(&(row, next)) = frames.last() {
            if let Some(edge) = rows[row].marks.get(next) {
                if let Some(frame) = frames.last_mut() {
                    frame.1 = next + 1;
                }
                let target = edge.target;
                if target >= n {
                    return Err("marked edge target outside the rows".into());
                }
                if index[target] == UNSEEN {
                    index[target] = counter;
                    low[target] = counter;
                    counter += 1;
                    stack.push(target);
                    on_stack[target] = true;
                    frames.push((target, 0));
                } else if on_stack[target] {
                    low[row] = low[row].min(index[target]);
                }
                continue;
            }
            frames.pop();
            if let Some(&(parent, _)) = frames.last() {
                low[parent] = low[parent].min(low[row]);
            }
            if low[row] == index[row] {
                let id = starts.len() - 1;
                loop {
                    let member = stack.pop().ok_or("component stack underflow")?;
                    on_stack[member] = false;
                    component[member] = id;
                    members.push(member);
                    if member == row {
                        break;
                    }
                }
                starts.push(members.len());
            }
        }
    }
    Ok((component, members, starts))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CashFrame {
    Exact,
    Lower,
    Uncertified,
}

/// Tarjan numbers each SCC when it pops. Every cross-component edge
/// therefore points to a smaller id. Cash support and funding share this
/// order and the same certified potential, independent of terminal data.
#[derive(Clone, Debug)]
pub(crate) struct CashGraph {
    component: Vec<usize>,
    members: Vec<usize>,
    starts: Vec<usize>,
    phi: Vec<Option<Interval>>,
    frames: Vec<CashFrame>,
    flows: Vec<Interval>,
}

impl CashGraph {
    pub(crate) fn build(rows: &[RewardRow], work: &mut dyn crate::control::inventory::SolverWork) -> Result<Self> {
        use crate::control::inventory::reserve_solver_items;
        let (component, members, starts) = components(rows, work)?;
        let count = starts.len() - 1;
        reserve_solver_items::<Option<Interval>>(work, rows.len())?;
        reserve_solver_items::<CashFrame>(work, count)?;
        reserve_solver_items::<usize>(work, rows.len())?;
        let mut phi = vec![None; rows.len()];
        let mut frames = Vec::with_capacity(count);
        reserve_solver_items::<Interval>(work, count)?;
        let mut flows = vec![Interval::point(0.0); count];
        let mut queue = std::collections::VecDeque::with_capacity(rows.len());
        let mut queued = Vec::new();
        for id in 0..count {
            let group = &members[starts[id]..starts[id + 1]];
            let frame = if let Some(frame) = potential(
                rows, &component, id, group, &mut phi, &mut queue, &mut flows, &frames, work,
            )? {
                frame
            } else {
                if queued.is_empty() {
                    reserve_solver_items::<bool>(work, rows.len())?;
                    queued.resize(rows.len(), false);
                }
                lower_frame(rows, &component, id, group, &mut phi, &mut queue, &mut queued, work)?
            };
            frames.push(frame);
        }
        Ok(Self { component, members, starts, phi, frames, flows })
    }

    pub(crate) fn heap_bytes(&self) -> u64 {
        use crate::control::inventory::vec_heap;
        vec_heap(&self.component)
            .saturating_add(vec_heap(&self.members))
            .saturating_add(vec_heap(&self.starts))
            .saturating_add(vec_heap(&self.phi))
            .saturating_add(vec_heap(&self.frames))
            .saturating_add(vec_heap(&self.flows))
    }
}

/// A row's certified cumulative cash range: an exact lower bound, and an
/// upper bound when one is certified. The log value needs only the lower
/// bound (a positive terminal wealth floor); the upper bound tightens the
/// log remainder, certifies ruin and bounds the time slope.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CashSupport {
    pub lower: f64,
    pub upper: Option<f64>,
}

impl CashSupport {
    pub(crate) fn two_sided(range: Interval) -> Result<Self> {
        range.validate()?;
        Ok(Self { lower: range.lower, upper: Some(range.upper) })
    }

    pub(crate) fn validate(self) -> Result<()> {
        if !self.lower.is_finite() || self.upper.is_some_and(|upper| !upper.is_finite() || upper < self.lower) {
            return Err("invalid cash support".into());
        }
        Ok(())
    }

    /// The two-sided range, when the upper bound is certified.
    pub(crate) fn interval(self) -> Option<Interval> {
        self.upper.map(|upper| Interval { lower: self.lower, upper })
    }

    /// Shift by a cash interval, rounding outwards.
    pub(crate) fn add(self, cash: Interval) -> Result<Self> {
        self.validate()?;
        let lower = Interval::point(self.lower).add(Interval::point(cash.lower))?.lower;
        let upper = self
            .upper
            .map(|upper| Interval::point(upper).add(Interval::point(cash.upper)).map(|sum| sum.upper))
            .transpose()?;
        Ok(Self { lower, upper })
    }

    pub(crate) fn hull(self, other: Self) -> Self {
        Self {
            lower: self.lower.min(other.lower),
            upper: self.upper.zip(other.upper).map(|(a, b)| a.max(b)),
        }
    }

    /// Include zero cash (the path that stops at once).
    pub(crate) fn with_zero(self) -> Self {
        Self { lower: self.lower.min(0.0), upper: self.upper.map(|upper| upper.max(0.0)) }
    }
}

/// An exact state potential on one strongly connected component: φ with
/// d_ij = φ(j) − φ(i) for every internal edge, so the cash accumulated
/// on any path inside the component telescopes to φ(end) − φ(start)
/// however often it cycles. It exists only when every internal edge has
/// one deterministic cash change (a point support) and the changes are
/// consistent around every cycle; each φ is computed by exact binary64
/// sums (a sum with a rounding residual is not certified, so the
/// telescoping identity holds exactly). Spanning search plus one check
/// per internal edge: O(members + internal edges). Writes φ for the
/// members into `phi`. None requests the local inequality solve.
fn potential(
    rows: &[RewardRow],
    component: &[usize],
    id: usize,
    members: &[usize],
    phi: &mut [Option<Interval>],
    queue: &mut std::collections::VecDeque<usize>,
    flows: &mut [Interval],
    frames: &[CashFrame],
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Option<CashFrame>> {
    let Some(&root) = members.first() else {
        return Err("empty strongly connected component".into());
    };
    // The inventory coordinate is a state function, not a sum of
    // floating point edge differences. Enclose it once at each endpoint.
    // No tolerance may erase a fee, fill or other irreversible cash.
    // In the same edge scan, bound the flow only over reachable
    // components. Include zero for paths ending before the horizon.
    let mut structural = members.len() > 1;
    let mut blocked = false;
    let mut losing_self = false;
    let mut gains = false;
    let mut losses = false;
    for &row in members {
        rows[row].flow.validate()?;
        flows[id] = flows[id].hull(rows[row].flow);
        work.charge(rows[row].marks.len().saturating_add(1))?;
        for edge in &rows[row].marks {
            let target = component[edge.target];
            if target != id {
                blocked |= frames[target] == CashFrame::Uncertified;
                flows[id] = flows[id].hull(flows[target]);
                continue;
            }
            gains |= edge.support.lower > 0.0;
            losses |= edge.support.lower < 0.0;
            losing_self |= row == edge.target && edge.support.lower < 0.0;
            match edge.inventory_potential {
                Some(value) if phi[row].is_none_or(|prior| prior == value) => phi[row] = Some(value),
                _ => structural = false,
            }
        }
    }
    if blocked { return Ok(Some(CashFrame::Uncertified)); }
    if structural && members.iter().all(|&row| phi[row].is_some()) {
        return Ok(Some(CashFrame::Exact));
    }
    // In an SCC every edge belongs to a cycle. If no other edge can
    // compensate a loss, the lower-endpoint inequalities are infeasible.
    if losing_self || (losses && !gains) {
        return Ok(Some(CashFrame::Uncertified));
    }
    if !losses && gains {
        for &row in members { phi[row] = Some(Interval::point(0.0)); }
        return Ok(Some(CashFrame::Lower));
    }
    for &row in members { phi[row] = None; }
    phi[root] = Some(Interval::point(0.0));
    queue.clear();
    queue.push_back(root);
    let mut visited = 0;
    while let Some(row) = queue.pop_front() {
        visited += 1;
        work.charge(rows[row].marks.len().saturating_add(1))?;
        let here = phi[row].ok_or("potential search reached an unlabelled row")?;
        for edge in &rows[row].marks {
            if component[edge.target] != id {
                continue;
            }
            if edge.support.lower != edge.support.upper {
                return Ok(None);
            }
            let sum = here.add(Interval::point(edge.support.lower))?;
            if sum.lower != sum.upper {
                return Ok(None);
            }
            match phi[edge.target] {
                None => {
                    phi[edge.target] = Some(sum);
                    queue.push_back(edge.target);
                }
                Some(there) if there == sum => {}
                Some(_) => return Ok(None),
            }
        }
    }
    if visited != members.len() {
        return Err("strongly connected component is not connected".into());
    }
    Ok(Some(CashFrame::Exact))
}

/// Find a subpotential π(j) ≤ π(i) + inf d_ij. Summing along a
/// path gives cash ≥ π(end) − π(start), including every intermediate
/// capital obligation. Start from a zero-cost super-source and relax
/// only changed rows of this SCC. A drained queue certifies every edge:
/// each final source label was scanned, and destination labels only fell.
/// Downward rounding strengthens the inequality. An unresolved nth
/// wave is not a proof of loss. Leave this SCC and predecessors
/// uncertified. Worst case O(|V|·|E|) within this component.
fn lower_frame(
    rows: &[RewardRow],
    component: &[usize],
    id: usize,
    members: &[usize],
    phi: &mut [Option<Interval>],
    queue: &mut std::collections::VecDeque<usize>,
    queued: &mut [bool],
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<CashFrame> {
    queue.clear();
    for &row in members {
        phi[row] = Some(Interval::point(0.0));
        queued[row] = true;
        queue.push_back(row);
    }
    for _ in 0..members.len() {
        for _ in 0..queue.len() {
            let row = queue.pop_front().ok_or("empty cash relaxation queue")?;
            queued[row] = false;
            work.charge(rows[row].marks.len().saturating_add(1))?;
            let here = phi[row].ok_or("missing cash source label")?;
            for edge in &rows[row].marks {
                let target = edge.target;
                if component[target] != id { continue; }
                let prior = phi[target].ok_or("missing cash destination label")?.lower;
                let candidate = here.add(Interval::point(edge.support.lower))?.lower;
                if candidate >= prior { continue; }
                phi[target] = Some(Interval::point(candidate));
                if !queued[target] {
                    queued[target] = true;
                    queue.push_back(target);
                }
            }
        }
        if queue.is_empty() { return Ok(CashFrame::Lower); }
    }
    Ok(CashFrame::Uncertified)
}

/// Certify each row's cumulative cash range from its terminal range and
/// the marked edges, side by side, in one pass in reverse topological
/// order after the shared graph is built: O(rows + edges).
///
/// Inside a component a path may cycle an unbounded number of times
/// (the Poisson event count is unbounded), so its cash is bounded only
/// when the cycles cannot drift:
/// - with an exact potential φ (`potential`), the cash from member i to
///   member k is exactly φ(k) − φ(i), so row i's range is
///   −φ(i) + hull_k(φ(k) + terminal(k), φ(k) + d_e + after(e)) over k's
///   terminal and k's edges e leaving the component. This covers
///   inventory marks that move back and forth and cancel.
/// - a subpotential certifies the same lower formula by inequality,
///   including mixed-sign cycles. It makes no claim about the ceiling.
/// - without a lower certificate the component and its predecessors
///   stay unknown. No edge or cycle is discarded.
/// A row without a certified lower side is None. Continuous flow adds
/// H·[min flow, max flow].
pub(crate) fn cash_support(
    generator: &crate::control::kernel::generator::JointRows,
    terminal_cash: &[Option<CashSupport>],
    seconds: f64,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Vec<Option<CashSupport>>> {
    use crate::control::inventory::reserve_solver_items;
    let rows = generator.reward_rows()?;
    if rows.len() != terminal_cash.len() || !seconds.is_finite() || seconds < 0.0 {
        return Err("invalid cash support horizon".into());
    }
    for cash in terminal_cash.iter().flatten() {
        cash.validate()?;
    }
    let CashGraph { component, members, starts, phi, frames, flows } = generator.cash_graph(work)?;
    let n = rows.len();
    let count = frames.len();
    reserve_solver_items::<Option<f64>>(work, count.saturating_mul(2))?;
    reserve_solver_items::<Option<CashSupport>>(work, n)?;
    let mut lower: Vec<Option<f64>> = vec![None; count];
    let mut upper: Vec<Option<f64>> = vec![None; count];
    for id in 0..count {
        let group = &members[starts[id]..starts[id + 1]];
        if frames[id] == CashFrame::Uncertified { continue; }
        let mut low: Option<f64> = Some(f64::INFINITY);
        let mut high = (frames[id] == CashFrame::Exact).then_some(f64::NEG_INFINITY);
        'members: for &row in group {
            work.charge(rows[row].marks.len().saturating_add(1))?;
            let shift = phi[row].ok_or("unlabelled member")?;
            let Some(cash) = terminal_cash[row] else {
                low = None;
                high = None;
                break;
            };
            let shifted = cash.add(shift)?;
            low = low.map(|held| held.min(shifted.lower));
            high = high.zip(shifted.upper).map(|(held, value)| held.max(value));
            for edge in &rows[row].marks {
                let target = component[edge.target];
                if target == id { continue; }
                if lower[target].is_none() {
                    low = None;
                    high = None;
                    break 'members;
                }
                // The target row's own range, recovered from its
                // component's frame: L_j = L_B − φ(j), U_j = U_B − φ(j).
                let back = Interval::point(0.0).sub(phi[edge.target].ok_or("unlabelled target")?)?;
                let reached_low = lower[target]
                    .map(|after| {
                        let own = Interval::point(after).add(back)?.lower;
                        Interval::point(own).add(edge.support).and_then(|sum| sum.add(shift))
                    })
                    .transpose()?;
                let reached_high = upper[target]
                    .map(|after| {
                        let own = Interval::point(after).add(back)?.upper;
                        Interval::point(own).add(edge.support).and_then(|sum| sum.add(shift))
                    })
                    .transpose()?;
                low = low.zip(reached_low).map(|(held, value)| held.min(value.lower));
                high = high.zip(reached_high).map(|(held, value)| held.max(value.upper));
            }
        }
        lower[id] = low;
        upper[id] = high;
    }
    (0..n)
        .map(|row| {
            let id = component[row];
            let Some(low) = lower[id] else { return Ok(None) };
            let shift = phi[row].ok_or("unlabelled member")?;
            let back = Interval::point(0.0).sub(shift)?;
            let flow = flows[id].scale(seconds)?;
            let low = Interval::point(low).add(back)?.add(Interval::point(flow.lower))?.lower;
            let high = upper[id]
                .map(|high| Interval::point(high).add(back)?.add(Interval::point(flow.upper)).map(|sum| sum.upper))
                .transpose()?;
            let support = CashSupport { lower: low, upper: high };
            support.validate()?;
            Ok(Some(support))
        })
        .collect()
}

/// Per row, a start wealth that funds every opening reaction on every
/// supported path and meets the requirement at the next calendar
/// boundary, or None. One pass in reverse topological order over the
/// shared components after graph construction: O(rows + edges). A member k's local
/// requirement is the maximum of its boundary, its marks' opening
/// requirements, and its edges e leaving the component, after(e) +
/// release(e).
/// Wealth at any member k reached from i is at least w + π(k) − π(i).
/// Thus K(i) = π(i) + max_k(local(k) − π(k)) covers every local
/// obligation and satisfies K(i) + d_ij ≥ K(j) on each internal edge.
/// A missing subpotential or boundary propagates only to predecessors.
pub(crate) fn required_start_wealth(
    generator: &crate::control::kernel::generator::JointRows,
    boundary: &[Option<f64>],
    seconds: f64,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Vec<Option<f64>>> {
    use crate::control::inventory::reserve_solver_items;
    let rows = generator.reward_rows()?;
    if rows.len() != boundary.len()
        || !seconds.is_finite()
        || seconds < 0.0
        || boundary
            .iter()
            .flatten()
            .any(|floor| !floor.is_finite() || *floor < 0.0)
    {
        return Err("invalid funding requirement horizon".into());
    }
    let CashGraph { component, members, starts, phi, frames, flows } = generator.cash_graph(work)?;
    let n = rows.len();
    let count = frames.len();
    reserve_solver_items::<Option<f64>>(work, count)?;
    reserve_solver_items::<Option<f64>>(work, n)?;
    let mut shared: Vec<Option<f64>> = vec![None; count];
    for id in 0..count {
        let group = &members[starts[id]..starts[id + 1]];
        if frames[id] == CashFrame::Uncertified { continue; }
        let mut floor = f64::NEG_INFINITY;
        let mut certified = true;
        'members: for &row in group {
            work.charge(rows[row].marks.len().saturating_add(1))?;
            let Some(own) = boundary[row] else {
                certified = false;
                break;
            };
            let mut local = own;
            for edge in &rows[row].marks {
                if let Some(capital) = edge.capital {
                    local = local.max(capital);
                }
                if component[edge.target] == id { continue; }
                let target = component[edge.target];
                let Some(frame) = shared[target] else {
                    certified = false;
                    break 'members;
                };
                // The target row's own requirement: K_j = max(0, K_B + φ(j)).
                let lift = phi[edge.target].ok_or("unlabelled target")?;
                let after = Interval::point(frame).add(lift)?.upper.max(0.0);
                local = local.max(Interval::point(after).add(Interval::point(edge.release))?.upper);
            }
            let shift = phi[row].ok_or("unlabelled member")?;
            floor = floor.max(Interval::point(local).sub(shift)?.upper);
        }
        shared[id] = certified.then_some(floor);
    }
    (0..n)
        .map(|row| {
            let id = component[row];
            shared[id]
                .map(|floor| {
                    let shift = phi[row].ok_or("unlabelled member")?;
                    let own = Interval::point(floor).add(shift)?.upper.max(0.0);
                    let outflow = Interval::point(-flows[id].lower).scale(seconds)?;
                    Ok(Interval::point(own).add(outflow)?.upper)
                })
                .transpose()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-successor aggregate gives the same moment step as the marks
    /// one by one: Σ p_e (c + d_e) and Σ p_e (s + d_e² + 2 d_e c).
    #[test]
    fn aggregated_edge_matches_the_marks() {
        let marks = [(0.7, Interval::point(-2.0)), (1.1, Interval::point(3.0)), (0.2, Interval::point(0.5))];
        let mut edge = RewardEdge::new(0);
        for &(rate, change) in &marks {
            edge.absorb(rate, change, Some(Interval::point(10.0))).unwrap();
        }
        let successor = RewardMoments { mean: Interval::point(1.5), second: Interval::point(4.0) };
        let row = RewardRow { flow: Interval::point(0.0), marks: vec![edge] };
        let uniform = Interval::point(4.0);
        let (rates, _) = RewardRates::collect(0, &row, 1).unwrap();
        let step = uniform_step(0, &row, rates, &[successor], uniform, None).unwrap();
        let idle = 1.0 - 2.0 / 4.0;
        let (mut mean, mut second) = (idle * 1.5, idle * 4.0);
        for &(rate, change) in &marks {
            let (p, d) = (rate / 4.0, change.lower);
            mean += p * (1.5 + d);
            second += p * (4.0 + d * d + 2.0 * d * 1.5);
        }
        assert!(step.mean.contains(mean) && step.mean.width() < 1e-12);
        assert!(step.second.contains(second) && step.second.width() < 1e-12);
        assert_eq!(edge.support, Interval::new(-2.0, 3.0).unwrap());
        // Funding floor: max_e(max(c, K) − d_e) with K = 10: 10 − (−2).
        assert_eq!(edge.capital, Some(12.0));
        assert_eq!(edge.release, 2.0);
    }
    use crate::control::kernel::generator::JointRows;

    fn work() -> usize {
        usize::MAX
    }

    /// Rows from (source, target, rate, cash change) marks; the CSR shares
    /// the pattern off the diagonal.
    fn marked(n: usize, marks: &[(usize, usize, f64, Interval)]) -> JointRows {
        let mut rows: Vec<RewardRow> = (0..n).map(|_| RewardRow { flow: Interval::point(0.0), marks: Vec::new() }).collect();
        for &(source, target, rate, change) in marks {
            let row = &mut rows[source];
            let position = match row.marks.iter().position(|edge| edge.target == target) {
                Some(position) => position,
                None => {
                    row.marks.push(RewardEdge::new(target));
                    row.marks.len() - 1
                }
            };
            row.marks[position].absorb(rate, change, None).unwrap();
        }
        for row in &mut rows {
            row.marks.sort_by_key(|edge| edge.target);
        }
        let mut row_start = vec![0];
        let (mut column, mut rate) = (Vec::new(), Vec::new());
        for (i, row) in rows.iter().enumerate() {
            for edge in &row.marks {
                if edge.target != i {
                    column.push(edge.target);
                    rate.push(edge.rate);
                }
            }
            row_start.push(column.len());
        }
        JointRows::from_csr(row_start, column, rate, vec![Interval::point(0.0); n]).unwrap().with_reward_rows(rows)
    }

    /// Per-row support in one pass: a chain is certified exactly; a signed
    /// self-loop (unbounded event count) leaves it and every row reaching
    /// it None; a zero-cash cycle shares one exact hull; a None terminal
    /// stays local to the rows reaching it.
    #[test]
    fn cash_support_is_certified_per_row_in_one_pass() {
        let p = Interval::point;
        let rows = marked(8, &[
            (0, 1, 1.0, Interval::new(-2.0, 3.0).unwrap()),
            (2, 2, 1.0, p(-1.0)),
            (3, 2, 1.0, p(5.0)),
            (4, 5, 1.0, p(0.0)), (5, 4, 2.0, p(0.0)), (5, 1, 1.0, p(4.0)),
            (6, 7, 1.0, p(1.0)),
        ]);
        let c = |lower: f64, upper: f64| Some(CashSupport { lower, upper: Some(upper) });
        let terminal = [c(0.0, 0.0), c(1.0, 1.0), c(0.0, 0.0), c(0.0, 0.0), c(-1.0, -1.0), c(2.0, 2.0), c(0.0, 0.0), None];
        let support = cash_support(&rows, &terminal, 1.0, &mut work()).unwrap();
        assert_eq!(support[0], c(-1.0, 4.0));
        assert_eq!(support[1], c(1.0, 1.0));
        assert_eq!((support[2], support[3]), (None, None));
        // Hull of terminals −1, 2 and 4 + support(1) = 5.
        assert_eq!(support[4], c(-1.0, 5.0));
        assert_eq!(support[5], support[4]);
        assert_eq!((support[6], support[7]), (None, None));
    }

    /// A cycle whose cash changes cancel (+2 out, −2 back: an inventory
    /// mark moving back and forth) has the exact potential φ = (0, 2):
    /// any number of round trips telescopes, so each row's range is
    /// −φ(i) + hull_k(φ(k) + terminal(k), φ(k) + d_e + after(e)). Row 0:
    /// terminal 0, row 1's terminal 1 at +2, exit 0.5 + 3 at +2 → [0, 5.5];
    /// row 1 is the same shifted by −2. Without a potential, a cycle that
    /// only gains certifies its lower side alone, and one that loses its
    /// upper side alone (so no published floor).
    #[test]
    fn cancelling_cycles_are_certified_by_a_potential() {
        let p = Interval::point;
        let c = |lower: f64, upper: f64| Some(CashSupport { lower, upper: Some(upper) });
        let rows = marked(7, &[
            (0, 1, 1.0, p(2.0)), (1, 0, 3.0, p(-2.0)), (1, 2, 1.0, p(0.5)),
            (3, 4, 1.0, p(1.0)), (4, 3, 1.0, p(0.25)),
            (5, 6, 1.0, p(-1.0)), (6, 5, 1.0, p(-0.5)),
        ]);
        let terminal = [c(0.0, 0.0), c(1.0, 1.0), c(3.0, 3.0), c(0.0, 0.0), c(-1.0, 2.0), c(0.0, 0.0), c(4.0, 4.0)];
        let support = cash_support(&rows, &terminal, 0.0, &mut work()).unwrap();
        assert_eq!(support[0], c(0.0, 5.5));
        assert_eq!(support[1], c(-2.0, 3.5));
        assert_eq!(support[2], c(3.0, 3.0));
        // Gain-only cycle: the members' lowest terminal or exit, no ceiling.
        assert_eq!(support[3], Some(CashSupport { lower: -1.0, upper: None }));
        assert_eq!(support[4], support[3]);
        // Losing cycle: no floor, so not certified at all.
        assert_eq!((support[5], support[6]), (None, None));
        // The +2, −1 cycle gains each lap. Only the lower side is finite.
        let drift = marked(2, &[(0, 1, 1.0, p(2.0)), (1, 0, 1.0, p(-1.0))]);
        let support = cash_support(&drift, &[c(0.0, 0.0), c(0.0, 0.0)], 0.0, &mut work()).unwrap();
        assert_eq!(support, vec![
            Some(CashSupport { lower: 0.0, upper: None }),
            Some(CashSupport { lower: -1.0, upper: None }),
        ]);
    }

    /// With the potential φ = (0, −3) a releasing round trip (−3 out, +3
    /// back) is funded by a finite wealth: row i needs
    /// φ(i) + max_k(local(k) − φ(k)) = max(2 − 0, 1 + 3) − φ(i), i.e. 4 at
    /// row 0 and 1 at row 1. Without the potential no finite wealth funds
    /// a repeated release.
    #[test]
    fn releasing_round_trips_are_funded_through_the_potential() {
        let p = Interval::point;
        let rows = marked(2, &[(0, 1, 1.0, p(-3.0)), (1, 0, 1.0, p(3.0))]);
        let floor = required_start_wealth(&rows, &[Some(2.0), Some(1.0)], 0.0, &mut work()).unwrap();
        assert_eq!(floor, vec![Some(4.0), Some(1.0)]);
        let drift = marked(2, &[(0, 1, 1.0, p(-3.0)), (1, 0, 1.0, p(2.0))]);
        let floor = required_start_wealth(&drift, &[Some(2.0), Some(1.0)], 0.0, &mut work()).unwrap();
        assert_eq!(floor, vec![None, None]);
    }

    /// A cycle that can release cash needs unbounded wealth (None, with the
    /// rows reaching it); a gain-only cycle shares a sufficient floor.
    #[test]
    fn funding_floor_is_certified_per_row() {
        let p = Interval::point;
        let rows = marked(4, &[(0, 0, 1.0, p(-0.5)), (1, 0, 1.0, p(0.0)), (3, 2, 1.0, p(0.5))]);
        // An opening reaction on the gain cycle needs 7 before it.
        let mut rewards = rows.reward_rows().unwrap().to_vec();
        let mut edge = RewardEdge::new(3);
        edge.absorb(1.0, p(0.25), Some(p(7.0))).unwrap();
        rewards[2].marks = vec![edge];
        let rows = JointRows::from_csr(vec![0, 0, 1, 2, 3], vec![0, 3, 2], vec![1.0, 1.0, 1.0], vec![p(0.0); 4])
            .unwrap().with_reward_rows(rewards);
        let floor = required_start_wealth(&rows, &[Some(0.0), Some(0.0), Some(1.0), Some(2.0)], 1.0, &mut work()).unwrap();
        assert_eq!((floor[0], floor[1]), (None, None));
        // max(boundaries 1, 2; capital 7 − 0.25 = 6.75).
        assert_eq!((floor[2], floor[3]), (Some(6.75), Some(6.75)));
    }

    /// An exponential exit at rate λ with cash d into a certified boundary
    /// (absorbing inside the projection) whose envelope is (μ, σ²) gives
    /// E C = (1 − e^{−λt})(d + μ) and E C² = (1 − e^{−λt})(d² + 2dμ + σ²):
    /// the boundary responsibility is held, never zero. A row reaching an
    /// uncertified terminal is None; the others are not.
    #[test]
    fn boundary_responsibility_is_propagated_and_uncertified_rows_stay_local() {
        let p = Interval::point;
        let (lambda, d, mu, sigma) = (2.0, 3.0, -1.0, 5.0);
        let rows = marked(4, &[(0, 1, lambda, p(d)), (2, 3, 1.0, p(1.0))]);
        let boundary = RewardMoments { mean: p(mu), second: p(sigma) };
        let zero = RewardMoments::deterministic(p(0.0)).unwrap();
        let terminal = [Some(zero), Some(boundary), Some(zero), None];
        let tolerance = RewardMoments { mean: p(1e-12), second: p(1e-12) };
        let t = 0.7;
        let (moments, _) = uniformize(&rows, &terminal, p(t), tolerance, PoissonMomentError::default(), &mut work()).unwrap();
        let reach = 1.0 - (-lambda * t).exp();
        let row = moments[0].unwrap();
        assert!(row.mean.contains(reach * (d + mu)) || (row.mean.midpoint() - reach * (d + mu)).abs() < 1e-9, "{row:?}");
        assert!((row.second.midpoint() - reach * (d * d + 2.0 * d * mu + sigma)).abs() < 1e-9, "{row:?}");
        assert!(row.mean.width() < 1e-9 && row.second.width() < 1e-9);
        let held = moments[1].unwrap();
        assert!(held.mean.contains(mu) && held.second.contains(sigma) && held.mean.width() < 1e-9);
        assert_eq!((moments[2], moments[3]), (None, None));
    }

    /// Across a Funding settlement between two time slices (the disposal
    /// walk, `publication::disposal_moments`): the later slice's Unknown row
    /// stays Unknown through the jump map (None is never shifted into a
    /// value) and the earlier slice's reverse closure carries it to every
    /// row that reaches it, while a row that never reaches it keeps its
    /// value, shifted by the settlement cash exactly.
    #[test]
    fn unknown_crosses_funding_jumps_and_time_slices_by_reverse_reachability() {
        let p = Interval::point;
        let zero = RewardMoments::deterministic(p(0.0)).unwrap();
        let tolerance = RewardMoments { mean: p(1e-12), second: p(1e-12) };
        // Later slice: 1 -> 2, row 2 Unknown at the operating end; row 0 isolated.
        let later = marked(3, &[(1, 2, 1.5, p(2.0))]);
        let (after, _) = uniformize(&later, &[Some(zero), Some(zero), None], p(0.4), tolerance, PoissonMomentError::default(), &mut work()).unwrap();
        assert!(after[0].is_some() && after[1].is_none() && after[2].is_none());
        // The settlement maps each earlier row to its post-settlement row
        // with cash c; None stays None.
        let cash = p(-0.25);
        let jumped: Vec<Option<RewardMoments>> = [0usize, 1, 0].iter()
            .map(|&target| after[target].map(|moments| moments.shifted(cash).unwrap())).collect();
        let shifted = jumped[0].unwrap();
        assert!(shifted.mean.contains(-0.25) && shifted.second.contains(0.0625));
        // Earlier slice: 2 -> 1 (reaches the Unknown), 0 isolated.
        let earlier = marked(3, &[(2, 1, 0.8, p(1.0))]);
        let (before, _) = uniformize(&earlier, &jumped, p(0.3), tolerance, PoissonMomentError::default(), &mut work()).unwrap();
        assert!(before[0].is_some_and(|row| row.mean.contains(-0.25)));
        assert_eq!((before[1], before[2]), (None, None));
    }

    /// Only a terminal floor δ is needed: the bound holds for an unbounded
    /// gain law and encloses E log Y; a ceiling only tightens it.
    #[test]
    fn log_value_needs_only_the_terminal_floor() {
        // C/w ∈ {−0.5 w.p. 0.3, 4 w.p. 0.7}: δ = 0.5.
        let wealth = Interval::point(1.0);
        let (a, b, q) = (-0.5_f64, 4.0_f64, 0.3_f64);
        let moments = RewardMoments {
            mean: Interval::point(q * a + (1.0 - q) * b),
            second: Interval::point(q * a * a + (1.0 - q) * b * b),
        };
        let exact = q * (1.0 + a).ln() + (1.0 - q) * (1.0 + b).ln();
        let (open, _) = moments.log_growth(wealth, a, None).unwrap();
        assert!(open.contains(exact), "{open:?} {exact}");
        // The pathwise floor log δ, up to its outward rounding.
        assert!(open.lower >= (1.0 + a).ln() - 1e-12, "{open:?}");
        let (closed, _) = moments.log_growth(wealth, a, Some(b)).unwrap();
        assert!(closed.contains(exact) && closed.upper <= open.upper);
        // No strictly positive floor: no value.
        assert!(moments.log_growth(wealth, -1.0, None).unwrap_err().starts_with("Unknown"));
    }

    /// Components cost exactly rows + edges of work (one Tarjan pass), and
    /// the generator's retained heap counts every aggregated mark.
    #[test]
    fn components_are_linear_and_marks_are_counted() {
        let p = Interval::point;
        let rows = marked(5, &[(0, 1, 1.0, p(1.0)), (1, 0, 1.0, p(-1.0)), (1, 2, 1.0, p(0.0)), (3, 4, 1.0, p(2.0))]);
        let rewards = rows.reward_rows().unwrap();
        let edges: usize = rewards.iter().map(|row| row.marks.len()).sum();
        let mut exact: usize = 5 + edges;
        let (component, _, starts) = components(rewards, &mut exact).unwrap();
        assert_eq!(exact, 0);
        assert_eq!(starts.len() - 1, 4);
        assert_eq!(component[0], component[1]);
        let mut short: usize = 5 + edges - 1;
        assert!(components(rewards, &mut short).is_err());
        assert!(component[2] < component[0]);
        assert!(component[4] < component[3]);
        let mut bare = rewards.to_vec();
        for row in &mut bare {
            row.marks = Vec::with_capacity(0);
        }
        let without = JointRows::from_csr(vec![0, 0, 0, 0, 0, 0], vec![], vec![], vec![p(0.0); 5]).unwrap().with_reward_rows(bare);
        let marks_bytes = rewards.iter().map(|row| row.marks.capacity() * std::mem::size_of::<RewardEdge>()).sum::<usize>() as u64;
        assert!(rows.heap_bytes() >= without.heap_bytes() + marks_bytes);
    }

    /// A cross-component edge reads the target row's own range, not its
    /// component's frame: A → B₁ (cash 0) where B = {B₀, B₁} has the
    /// potential φ(B₀) = 0, φ(B₁) = 10 (B₀ → B₁ gains 10, B₁ → B₀ loses
    /// 10). From B₁ a path loses 10, so A's lower bound is −10, not 0;
    /// funding: B₀ needs 0 and B₁ needs 10 more than the frame, so A
    /// needs the release of B₁'s −10 edge: 10.
    #[test]
    fn cross_component_edges_recover_the_target_row() {
        let p = Interval::point;
        let c = |lower: f64, upper: f64| Some(CashSupport { lower, upper: Some(upper) });
        let rows = marked(3, &[(0, 2, 1.0, p(0.0)), (1, 2, 1.0, p(10.0)), (2, 1, 1.0, p(-10.0))]);
        let support = cash_support(&rows, &[c(0.0, 0.0), c(0.0, 0.0), c(0.0, 0.0)], 0.0, &mut work()).unwrap();
        assert_eq!(support[2], c(-10.0, 0.0));
        assert_eq!(support[1], c(0.0, 10.0));
        assert_eq!(support[0], c(-10.0, 0.0));
        let floor = required_start_wealth(&rows, &[Some(0.0), Some(0.0), Some(0.0)], 0.0, &mut work()).unwrap();
        assert_eq!(floor, vec![Some(10.0), Some(0.0), Some(10.0)]);
    }

}
