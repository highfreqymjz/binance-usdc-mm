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

    /// Integrate cash and continuation jointly over one calendar jump.
    /// Each probability is an enclosure of its branch's normalized weight.
    #[allow(dead_code, reason = "moment primitive kept for the joint calendar and ODE paths")]
    pub(crate) fn calendar_jump(
        marks: impl IntoIterator<Item = (Interval, Interval, Self)>,
    ) -> Result<Self> {
        let zero = Interval::point(0.0);
        let mut total = zero;
        let mut mean = zero;
        let mut second = zero;
        for (probability, change, successor) in marks {
            probability.validate()?;
            if probability.lower < 0.0 || probability.upper > 1.0 {
                return Err("invalid calendar reward probability".into());
            }
            total = total.add(probability)?;
            if probability.upper == 0.0 {
                continue;
            }
            let shifted = successor.shifted(change)?;
            mean = mean.add(probability.mul(shifted.mean)?)?;
            second = second.add(probability.mul(shifted.second)?)?;
        }
        if !total.contains(1.0) || second.upper < 0.0 {
            return Err("invalid calendar reward law".into());
        }
        Ok(Self {
            mean,
            second: second.max(zero),
        })
    }

    /// Backward generator action on the two moment columns. A real mark
    /// returning to the source can still earn cash and must be included.
    #[allow(dead_code, reason = "moment primitive kept for the joint calendar and ODE paths")]
    pub(crate) fn derivative(
        self,
        flow: Interval,
        marks: impl IntoIterator<Item = (f64, Interval, Self)>,
    ) -> Result<Self> {
        let mut mean = flow;
        let mut second = Interval::point(2.0).mul(flow)?.mul(self.mean)?;
        for (rate, change, successor) in marks {
            if !rate.is_finite() || rate < 0.0 {
                return Err("invalid reward mark rate".into());
            }
            let shifted = successor.shifted(change)?;
            let rate = Interval::point(rate);
            mean = mean.add(rate.mul(shifted.mean.sub(self.mean)?)?)?;
            second = second.add(rate.mul(shifted.second.sub(self.second)?)?)?;
        }
        Ok(Self { mean, second })
    }

    /// Enclose expected log wealth growth on independently proved
    /// whole-path support for C/w. The exact remainder is the integral of
    /// t²/(1+t) from 0 to C/w. Its sign agrees with C/w, and dividing its
    /// magnitude by (C/w)² gives a bound needing only the second moment.
    pub(crate) fn log_growth(
        self,
        wealth: Interval,
        normalized_support: Interval,
    ) -> Result<(Interval, f64)> {
        normalized_support.validate()?;
        if normalized_support.lower <= -1.0 {
            return Err(
                "Unknown: cumulative reward lacks a strictly positive Taylor domain".into(),
            );
        }
        let normalized_mean = self.mean.div_positive(wealth)?;
        let normalized_second = self.second.div_positive(wealth)?.div_positive(wealth)?;
        if normalized_second.upper < 0.0 {
            return Err("negative cumulative reward second moment".into());
        }
        let normalized_second =
            Interval::new(normalized_second.lower.max(0.0), normalized_second.upper)?;
        let loss = Interval::point((-normalized_support.lower).max(0.0));
        let gain = Interval::point(normalized_support.upper.max(0.0));
        let three = Interval::point(3.0);
        let one = Interval::point(1.0);
        let moment_upper = Interval::point(normalized_second.upper);
        // On losses, 1+t ≥ 1-loss. On gains, 1+t ≥ 1 and
        // t²/(1+t) ≤ t, giving a second, global upper remainder.
        let negative = loss
            .mul(moment_upper)?
            .div_positive(three.mul(one.sub(loss)?)?)?
            .upper;
        let positive_factor = gain.div_positive(three)?.upper.min(0.5);
        let positive = Interval::point(positive_factor).mul(moment_upper)?.upper;
        let quadratic = normalized_mean.sub(Interval::point(0.5).mul(normalized_second)?)?;
        let taylor = quadratic.add(Interval::new(-negative, positive)?)?;
        let pathwise = normalized_support.ln_1p()?;
        let upper = taylor
            .upper
            .min(pathwise.upper)
            .min(self.jensen_upper(wealth)?);
        let lower = taylor.lower.max(pathwise.lower);
        if lower > upper {
            return Err(
                "Unknown: cumulative moments and path support have incompatible value bounds"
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

/// The marks from one physical state to one successor, aggregated as they
/// are generated (nothing per mark is kept): with λ_e, d_e each mark's
/// rate and cash enclosure,
///
/// - `rate` = Σ λ_e;
/// - `first` ⊇ Σ λ_e d_e (D_ij: m₁' = L m₁ + b₁, m₂' gains 2 D m₁);
/// - `second` ⊇ Σ λ_e d_e² (b₂), each square enclosed before summing;
/// - `support` = hull d_e (cumulative cash support: hull(d_e + c_j) =
///   hull d_e + c_j);
/// - `magnitude` = max |d_e| (the Poisson tail growth);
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
    pub magnitude: f64,
    pub release: f64,
    pub capital: Option<f64>,
}

impl RewardEdge {
    pub(crate) fn new(target: usize) -> Self {
        let zero = Interval::point(0.0);
        Self {
            target, rate: 0.0, first: zero, second: zero,
            support: Interval { lower: f64::INFINITY, upper: f64::NEG_INFINITY },
            magnitude: 0.0, release: f64::NEG_INFINITY, capital: None,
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
        self.magnitude = self.magnitude.max(magnitude(change));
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
            || self.support.validate().is_err() || !self.magnitude.is_finite() || !self.release.is_finite()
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

/// Apply I+A/Λ to the augmented reward-moment generator. The virtual
/// self-loop carries no jump reward. Real marks, including real self-loops,
/// retain their own reward and destination.
fn uniform_step(
    row: &RewardRow,
    exit: Interval,
    source: RewardMoments,
    current: &[RewardMoments],
    uniform: Interval,
) -> Result<RewardMoments> {
    let idle = Interval::point(1.0)
        .sub(exit.div_positive(uniform)?)?
        .max(Interval::point(0.0));
    let flow = row.flow.div_positive(uniform)?;
    let mut mean = source.mean.mul(idle)?.add(flow)?;
    let mut second = source
        .second
        .mul(idle)?
        .add(Interval::point(2.0).mul(flow)?.mul(source.mean)?)?;
    for edge in &row.marks {
        // Σ_e p_e (c + d_e) and Σ_e p_e (s + d_e² + 2 d_e c) over the marks
        // into one successor (c, s its moments): (R c + D)/Λ and
        // (R s + Q + 2 D c)/Λ.
        let successor = current[edge.target];
        let probability = Interval::point(edge.rate).div_positive(uniform)?;
        let first = edge.first.div_positive(uniform)?;
        mean = mean.add(successor.mean.mul(probability)?)?.add(first)?;
        second = second.add(successor.second.mul(probability)?)?
            .add(edge.second.div_positive(uniform)?)?
            .add(Interval::point(2.0).mul(first)?.mul(successor.mean)?)?;
    }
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

/// Propagate terminal cash moments through one frozen, fully specified
/// marked segment. Any FSP leaf supplied as a row must have its own valid
/// continuation model. Missing continuation cannot be represented by zero.
pub(crate) fn uniformize(
    generator: &crate::control::kernel::generator::JointRows,
    terminal: &[RewardMoments],
    seconds: Interval,
    tolerance: RewardMoments,
    inherited: PoissonMomentError,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<(Vec<RewardMoments>, PoissonMomentError)> {
    uniformize_grid(generator, terminal, &[seconds], tolerance, inherited, work)?
        .pop()
        .ok_or("missing reward moment result".into())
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
pub(crate) fn uniformize_grid(
    generator: &crate::control::kernel::generator::JointRows,
    terminal: &[RewardMoments],
    times: &[Interval],
    tolerance: RewardMoments,
    inherited: PoissonMomentError,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Vec<(Vec<RewardMoments>, PoissonMomentError)>> {
    use crate::control::inventory::reserve_solver_items;
    let rows = generator.reward_rows()?;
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
    let mut exits = Vec::with_capacity(count);
    let mut largest_flow = 0.0_f64;
    let mut largest_change = 0.0_f64;
    let mut cost = count;
    for (row, end) in rows.iter().zip(terminal) {
        row.flow.validate()?;
        end.mean.validate()?;
        end.second.validate()?;
        if end.second.upper < 0.0 {
            return Err("negative terminal second moment".into());
        }
        largest_flow = largest_flow.max(magnitude(row.flow));
        let mut exit = Interval::point(0.0);
        for edge in &row.marks {
            edge.validate(count)?;
            largest_change = largest_change.max(edge.magnitude);
            exit = exit.add(Interval::point(edge.rate))?;
        }
        exits.push(exit);
        cost = cost
            .checked_add(row.marks.len())
            .ok_or("reward moment work overflow")?;
    }
    work.charge(cost)?;
    let rate = exits.iter().map(|exit| exit.upper).fold(0.0, f64::max);
    if rate == 0.0 || times.iter().all(|time| time.upper == 0.0) {
        return times
            .iter()
            .map(|&seconds| {
                work.charge(count)?;
                let moments = rows
                    .iter()
                    .zip(terminal)
                    .map(|(row, end)| end.shifted(row.flow.mul(seconds)?))
                    .collect::<Result<_>>()?;
                let flow = Interval::point(largest_flow).mul(seconds)?;
                Ok((moments, inherited.shifted(flow)?))
            })
            .collect();
    }

    let uniform = Interval::point(rate);
    let flow_step = Interval::point(largest_flow).div_positive(uniform)?;
    let jump = Interval::point(largest_change);
    let growth = flow_step.add(jump)?;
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
    let linear_second = jump.square()?.add(growth.mul(mean_start)?.scale(2.0)?)?;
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
    let mut k = 0_u64;
    while pending > 0 {
        let steps = Interval::from_integer(i128::from(k));
        for point in grid.iter_mut().filter(|point| point.error.is_none()) {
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
                for sum in accumulated.iter_mut() {
                    sum.mean = sum.mean.add(Interval::new(-mean_tail, mean_tail)?)?;
                    sum.second = sum
                        .second
                        .add(Interval::new(-second_tail, second_tail)?)?
                        .max(Interval::point(0.0));
                }
                // Terminal uncertainty in m1 couples to the segment's accrued
                // cash in m2. Bound the expected absolute cash by flow plus
                // jump magnitude times the expected dominating Poisson count.
                let cash = Interval::point(largest_flow)
                    .mul(*seconds)?
                    .add(Interval::point(largest_change).mul(*time)?)?;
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

        for ((result, source), (row, &exit)) in
            next.iter_mut().zip(&current).zip(rows.iter().zip(&exits))
        {
            *result = uniform_step(row, exit, *source, &current, uniform)?;
        }
        std::mem::swap(&mut current, &mut next);
        k = k
            .checked_add(1)
            .ok_or("reward moment Poisson index overflow")?;
    }
    grid.into_iter()
        .map(|point| {
            Ok((
                point.accumulated,
                point.error.ok_or("unresolved reward moment time node")?,
            ))
        })
        .collect()
}

/// Certify cumulative cash support from terminal cash and marked edges.
/// An additional improving pass means a signed reward cycle could escape
/// the claimed support under the unbounded Poisson event count. A finite
/// sample of event counts or reward magnitudes supplies no substitute.
pub(crate) fn cash_support(
    generator: &crate::control::kernel::generator::JointRows,
    terminal_cash: &[Interval],
    seconds: f64,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Vec<Interval>> {
    use crate::control::inventory::reserve_solver_items;
    let rows = generator.reward_rows()?;
    if rows.len() != terminal_cash.len() || !seconds.is_finite() || seconds < 0.0 {
        return Err("invalid cash support horizon".into());
    }
    for cash in terminal_cash {
        cash.validate()?;
    }
    let count = rows.len();
    let buffers = count
        .checked_mul(2)
        .ok_or("cash support workspace overflow")?;
    reserve_solver_items::<Interval>(work, buffers)?;
    let mut current = terminal_cash.to_vec();
    if seconds == 0.0 {
        return Ok(current);
    }
    let zero = Interval::point(0.0);
    let flow = rows
        .iter()
        .try_fold(zero, |range, row| {
            row.flow.validate()?;
            Ok::<_, String>(range.hull(row.flow))
        })?
        .scale(seconds)?;
    let mut next = current.clone();
    let cost = rows
        .iter()
        .try_fold(count, |cost, row| cost.checked_add(row.marks.len()))
        .ok_or("cash support work overflow")?;
    for _ in 0..count {
        work.charge(cost)?;
        for (index, row) in rows.iter().enumerate() {
            let mut range = current[index];
            for edge in &row.marks {
                range = range.hull(edge.support.add(current[edge.target])?);
            }
            next[index] = range;
        }
        if next == current {
            // A postfixed interval on every row encloses all finite marked
            // paths, by induction. Continuous flow adds at most H·flow.
            return current.into_iter().map(|cash| cash.add(flow)).collect();
        }
        std::mem::swap(&mut current, &mut next);
    }
    Err("Unknown: no finite cumulative cash support certified on this marked graph".into())
}

/// Enclose the wealth a seed needs to fund all opening reactions on every
/// supported path and meet the requirements at the next calendar boundary.
/// Backward relaxation subtracts the same edge's cash before comparing
/// requirements. Taking a postfixed point proves the bound for arbitrary
/// finite event counts, including real self-loops.
pub(crate) fn required_start_wealth(
    generator: &crate::control::kernel::generator::JointRows,
    boundary: &[f64],
    seconds: f64,
    work: &mut dyn crate::control::inventory::SolverWork,
) -> Result<Vec<f64>> {
    use crate::control::inventory::reserve_solver_items;
    let rows = generator.reward_rows()?;
    if rows.len() != boundary.len()
        || !seconds.is_finite()
        || seconds < 0.0
        || boundary
            .iter()
            .any(|floor| !floor.is_finite() || *floor < 0.0)
    {
        return Err("invalid funding requirement horizon".into());
    }
    let count = rows.len();
    reserve_solver_items::<f64>(
        work,
        count
            .checked_mul(2)
            .ok_or("funding proof workspace overflow")?,
    )?;
    let mut current = boundary.to_vec();
    if seconds == 0.0 {
        return Ok(current);
    }
    let mut next = current.clone();
    let cost = rows
        .iter()
        .try_fold(count, |cost, row| cost.checked_add(row.marks.len()))
        .ok_or("funding proof work overflow")?;
    let mut maximum_outflow = 0.0_f64;
    for row in rows {
        row.flow.validate()?;
        maximum_outflow = maximum_outflow.max(-row.flow.lower);
    }
    let outflow = Interval::point(maximum_outflow).scale(seconds)?;
    for _ in 0..count {
        work.charge(cost)?;
        for (index, row) in rows.iter().enumerate() {
            let mut floor = current[index];
            for edge in &row.marks {
                let mut before = Interval::point(current[edge.target]).add(Interval::point(edge.release))?.upper;
                if let Some(capital) = edge.capital {
                    before = before.max(capital);
                }
                floor = floor.max(before);
            }
            next[index] = floor;
        }
        if current == next {
            return current
                .into_iter()
                .map(|floor| Ok(Interval::point(floor).add(outflow)?.upper))
                .collect();
        }
        std::mem::swap(&mut next, &mut current);
    }
    Err("Unknown: cannot certify funded reactions on all physical paths".into())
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
        let exit = Interval::point(2.0);
        let step = uniform_step(&row, exit, successor, &[successor], uniform).unwrap();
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
        assert_eq!(edge.magnitude, 3.0);
        // Funding floor: max_e(max(c, K) − d_e) with K = 10: 10 − (−2).
        assert_eq!(edge.capital, Some(12.0));
        assert_eq!(edge.release, 2.0);
    }
}
