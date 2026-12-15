//! Embedded jump-chain potential on a finite homogeneous segment.
//! These columns are measured up to settlement or the first unresolved
//! boundary. They never authorize an exit or substitute for cash.
use super::{
    interval::Interval as I,
    inventory::SolverWork,
    local::{Row, buffer},
};
use crate::{Result, contracts::Contract};

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Absorption {
    pub transient_rows: usize,
    pub inventory_blocks: usize,
    pub reverse_edges: usize,
    pub inverse_norm_upper: f64,
    /// Supremum over transient starting rows at this calendar horizon.
    pub horizon_seconds: [f64; 2],
    pub survival_lower: f64,
    pub survival_upper: f64,
    /// Maxima over transient initial rows. A boundary stops the local
    /// kernel without certifying that the outstanding exposure is gone.
    pub boundary_hit_by_horizon: [f64; 2],
    pub unresolved_at_horizon: [f64; 2],
    pub restricted_seconds: [f64; 2],
    pub restricted_notional_seconds_upper: Option<f64>,
    pub max_expected_seconds_upper: f64,
    pub max_second_seconds_squared_upper: f64,
    pub max_notional_seconds_upper: Option<f64>,
    pub includes_boundary: bool,
}

fn quantity(r: &Row) -> u64 {
    r.price.map_or(0, |(_, q)| q.unsigned_abs())
}

pub(super) fn order(
    rows: &[Row],
    settled: &[bool],
    work: &mut dyn SolverWork,
) -> Result<Vec<usize>> {
    let n = rows.len();
    let mut order = buffer(n, 0usize, work)?;
    for (i, slot) in order.iter_mut().enumerate() {
        *slot = i;
    }
    work.charge(n.saturating_mul(n.max(1).ilog2() as usize))?;
    // Monotone exits read the solved lower layers in the same sweep.
    // Equal-inventory cycles and reverse edges remain in the operator.
    order.sort_unstable_by_key(|&i| (!settled[i], quantity(&rows[i]), i));
    Ok(order)
}

/// Prove a contraction without forming powers of the transition matrix.
/// In each BFS layer bound the chance of taking a step to an earlier
/// layer from below. The product is a uniform probability of exiting
/// within k changes of state. Self events have already been integrated.
pub(super) fn escape(
    rows: &[Row],
    settled: &[bool],
    rates: &[I],
    work: &mut dyn SolverWork,
) -> Result<(usize, I)> {
    let n = rows.len();
    let marks = rows
        .iter()
        .try_fold(0usize, |v, r| v.checked_add(r.marks.len()))
        .ok_or("escape edge count overflow")?;
    let visits = n.saturating_add(marks).saturating_mul(4);
    let words = n.saturating_mul(3).saturating_add(1).saturating_add(marks);
    if work.remaining() < visits.saturating_add(words)
        || work
            .memory_left()
            .is_some_and(|b| b < words.saturating_mul(std::mem::size_of::<usize>()) as u64)
    {
        return Err("Unknown: prefer calendar over escape graph".into());
    }
    work.charge(visits)?;
    let mut start = buffer(n + 1, 0usize, work)?;
    let mut queue = buffer(n, 0usize, work)?;
    let mut layer = buffer(n, usize::MAX, work)?;
    let mut tail = 0;
    for (i, row) in rows.iter().enumerate() {
        if settled[i] {
            layer[i] = 0;
            queue[tail] = i;
            tail += 1;
        }
        for edge in &row.marks {
            if edge.target != i && edge.rate_bounds.lower > 0. {
                start[edge.target] += 1;
            }
        }
    }
    // Cumulative ends become starts as incoming slots are filled.
    for i in 1..=n {
        start[i] = start[i]
            .checked_add(start[i - 1])
            .ok_or("escape offsets overflow")?;
    }
    let mut from = buffer(start[n], 0usize, work)?;
    for (i, row) in rows.iter().enumerate() {
        for edge in &row.marks {
            if edge.target != i && edge.rate_bounds.lower > 0. {
                start[edge.target] -= 1;
                from[start[edge.target]] = i;
            }
        }
    }
    let mut head = 0;
    let mut k = 0;
    let mut exit = I::point(1.);
    while head < tail {
        let end = tail;
        let mut least = 1.0_f64;
        for row in head..end {
            let target = queue[row];
            for &i in &from[start[target]..start[target + 1]] {
                if layer[i] != usize::MAX {
                    continue;
                }
                layer[i] = k + 1;
                queue[tail] = i;
                tail += 1;
                let mut mass = I::point(0.);
                for e in &rows[i].marks {
                    if layer[e.target] <= k {
                        mass = mass.add(e.rate_bounds)?;
                    }
                }
                least = least.min(mass.div_positive(rates[i])?.lower);
            }
        }
        if end == tail {
            break;
        }
        head = end;
        k += 1;
        exit = exit.scale(least)?;
        if exit.lower <= 0. {
            return Err("Unknown: escape bound underflows".into());
        }
    }
    if tail != n || k == 0 {
        return Err("Unknown: closed class or unsupported exit".into());
    }
    Ok((
        k,
        I::from_integer(k as i128).div_positive(I::point(exit.lower))?,
    ))
}

pub(super) fn occupation(
    rows: &[Row],
    settled: &[bool],
    order: &[usize],
    rates: &[I],
    gain: I,
    survival: f64,
    horizon: I,
    contract: &Contract,
    boundary: &[Option<super::value::reward_moments::BoundaryCertificate>],
    work: &mut dyn SolverWork,
) -> Result<Absorption> {
    let zero = I::point(0.);
    let mut report = Absorption {
        inverse_norm_upper: gain.upper,
        horizon_seconds: [horizon.lower, horizon.upper],
        survival_upper: survival,

        ..Default::default()
    };
    let mut last = None;
    let mut cost = buffer(rows.len(), zero, work)?;
    let mut marked = true;
    let mut min_exit = f64::INFINITY;
    let mut max_exit = 0_f64;
    let mut slowest = f64::INFINITY;
    let mut max_notional = zero;
    let scale = money_scale(contract)?;
    for &i in order {
        if settled[i] {
            continue;
        }
        let row = &rows[i];
        let q = quantity(row);
        if last != Some(q) {
            report.inventory_blocks += 1;
            last = Some(q);
        }
        report.transient_rows += 1;
        work.charge(row.marks.len())?;
        let mut exit = zero;
        for edge in &row.marks {
            if settled[edge.target] {
                exit = exit.add(edge.rate_bounds)?;
            }
            if !settled[edge.target] && quantity(&rows[edge.target]) > q {
                report.reverse_edges += 1;
            }
        }
        min_exit = min_exit.min(exit.lower);
        max_exit = max_exit.max(exit.upper);
        slowest = slowest.min(rates[i].upper);
        if let Some(amount) = notional(row, contract, scale)? {
            cost[i] = amount;
            max_notional = max_notional.max(amount);
        } else {
            marked = false;
        }
    }
    // Nonnegative partial sums are lower bounds. A posteriori residual
    // times ||(I-P)^-1|| bounds the omitted mass for *any* seed. One
    // triangular pass is exact for acyclic releases, bounded for cycles.
    // The fourth coordinate is the harmonic measure of the unresolved
    // exits. Reuse both sparse passes and the same inverse-norm proof.
    let mut t = buffer(rows.len(), [zero; 4], work)?;
    work.charge(boundary.len())?;
    for (i, certificate) in boundary.iter().enumerate() {
        if certificate.is_some() {
            if !settled[i] {
                return Err("unfixed first exit in release block".into());
            }
            report.includes_boundary = true;
            t[i][3] = I::point(1.);
        }
    }
    let step = |i: usize, x: &[[I; 4]]| -> Result<[I; 4]> {
        let mut rhs = [I::point(1.), zero, cost[i], zero];
        for e in &rows[i].marks {
            if e.target == i {
                continue;
            }
            for j in 0..4 {
                rhs[j] = rhs[j].add(e.rate_bounds.mul(x[e.target][j])?)?;
            }
        }
        let mean = rhs[0].div_positive(rates[i])?;
        Ok([
            mean,
            rhs[1].add(mean.scale(2.)?)?.div_positive(rates[i])?,
            rhs[2].div_positive(rates[i])?,
            rhs[3].div_positive(rates[i])?.probability()?,
        ])
    };
    for &i in order {
        if !settled[i] {
            work.charge(1 + rows[i].marks.len())?;
            let v = step(i, &t)?;
            t[i] = v;
        }
    }
    let mut peak = [zero; 4];
    let mut residual = [zero; 4];
    let mut holding = zero;
    for &i in order {
        if settled[i] {
            continue;
        }
        work.charge(1 + rows[i].marks.len())?;
        let v = step(i, &t)?;
        holding = holding.max(I::point(1.).div_positive(rates[i])?);
        for j in 0..4 {
            peak[j] = peak[j].max(t[i][j]);
            let d = v[j].sub(t[i][j])?;
            residual[j] = residual[j].max(I::point(d.upper.max(-d.lower)));
        }
    }
    let extra = gain.mul(residual[0])?;
    report.max_expected_seconds_upper = peak[0].add(extra)?.upper;
    // For the second column, the forcing uses 2*t/r. Its approximate
    // mean in step is one further P application, a sup-norm contraction.
    report.max_second_seconds_squared_upper = peak[1]
        .add(gain.mul(residual[1].add(holding.mul(extra)?.scale(2.)?)?)?)?
        .upper;
    report.max_notional_seconds_upper = if marked {
        Some(peak[2].add(gain.mul(residual[2])?)?.upper)
    } else {
        None
    };
    // The hazard of absorption at time u is a conditional mixture of
    // direct exit rates. Also, remaining in the slowest state without
    // any jump witnesses survival. Intersect the resulting continuous
    // time bounds with the potential and Markov moment bounds.
    let one = I::point(1.);
    let lower_rate = min_exit.max(0.);
    let upper_rate = max_exit.min(slowest);
    let survival_at = |rate: f64| horizon.scale(-rate)?.exp()?.probability();
    report.survival_lower = survival_at(upper_rate)?.lower;
    let mut upper = survival_at(lower_rate)?.upper.min(survival);
    if horizon.lower > 0. {
        upper = upper
            .min(
                I::point(report.max_expected_seconds_upper)
                    .div_positive(horizon)?
                    .upper,
            )
            .min(
                I::point(report.max_second_seconds_squared_upper)
                    .div_positive(horizon)?
                    .div_positive(horizon)?
                    .upper,
            );
    }
    report.survival_upper = I::new(report.survival_lower, upper)?.upper;
    // For each initial row, the eventual boundary probability H equals
    // boundary hits through T plus the continuation H on survivors.
    // The latter is between zero and S(T). Hence unresolved mass at T
    // dominates both H and S(T). Maxima can occur on different rows.
    let hit = if report.includes_boundary {
        I::new(
            peak[3].lower.max(0.),
            peak[3].add(gain.mul(residual[3])?)?.upper.min(1.),
        )?
    } else {
        zero
    };
    let alive = I::new(report.survival_lower, report.survival_upper)?;
    // max_exit bounds every starting row's absorption hazard. The
    // slowest-state witness for max S would not suffice for this bound.
    let reached = I::new(
        hit.sub(alive)?.lower.max(0.),
        hit.upper.min(one.sub(survival_at(max_exit)?)?.upper),
    )?;
    report.boundary_hit_by_horizon = [reached.lower, reached.upper];
    let unresolved = I::new(
        hit.lower.max(alive.lower),
        alive.add(reached)?.upper.min(1.),
    )?;
    report.unresolved_at_horizon = [unresolved.lower, unresolved.upper];
    let held = I::new(
        truncated_clock(horizon, I::point(upper_rate))?.1.lower,
        truncated_clock(horizon, I::point(lower_rate))?.1.upper
            .min(report.max_expected_seconds_upper),
    )?;
    report.restricted_seconds = [held.lower, held.upper];
    if let Some(full) = report.max_notional_seconds_upper {
        report.restricted_notional_seconds_upper = Some(max_notional.mul(held)?.upper.min(full));
    }
    Ok(report)
}

fn money_scale(contract: &Contract) -> Result<I> {
    Ok(I::from_integer(
        10i128
            .checked_pow(contract.money_decimals.into())
            .ok_or("money scale overflow")?,
    ))
}

fn notional(row: &Row, contract: &Contract, scale: I) -> Result<Option<I>> {
    let q = quantity(row);
    match row.price {
        Some((_, 0)) => Ok(Some(I::point(0.))),
        Some((Some([b, a]), _)) => Ok(Some(
            I::from_integer(contract.notional(1, contract.units().lot)?)
                .mul(I::from_integer(q.into()))?
                .mul(I::from_integer(i128::from(b) + i128::from(a)))?
                .scale(0.5)?
                .div_positive(scale)?,
        )),
        _ => Ok(None),
    }
}

/// Restricted times only. No eventual settlement or inverse is assumed.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Window {
    pub horizon_seconds: [f64; 2],
    pub survival: [f64; 2],
    pub boundary_hit_by_horizon: [f64; 2],
    pub unresolved_at_horizon: [f64; 2],
    pub restricted_seconds: [f64; 2],
    pub restricted_second_seconds_squared: [f64; 2],
    pub restricted_notional_seconds: Option<[f64; 2]>,
}

/// First physical change at t has density exp(-rt) times each edge
/// rate. After a transient jump bound all remaining outcomes by [0,1].
/// This also covers closed classes, a zero rate and short calendars.
fn first_change(
    rows: &[Row],
    fixed: &[bool],
    horizon: I,
    contract: &Contract,
    boundary: &[Option<super::value::reward_moments::BoundaryCertificate>],
    work: &mut dyn SolverWork,
) -> Result<Window> {
    let visits = rows
        .iter()
        .fold(rows.len(), |v, r| v.saturating_add(r.marks.len()));
    if visits > work.remaining() {
        return Err("release window work unavailable".into());
    }
    let zero = I::point(0.);
    let one = I::point(1.);
    let scale = money_scale(contract)?;
    let mut alive = zero;
    let mut hit = zero;
    let mut unresolved = zero;
    let mut held = zero;
    let mut second = zero;
    let mut held_upper = zero;
    let mut second_upper = zero;
    let mut capital = Some(zero);
    let mut max_cost = zero;
    let mut has_boundary = false;
    for (i, row) in rows.iter().enumerate() {
        work.charge(1 + row.marks.len())?;
        if fixed[i] {
            if !row.marks.is_empty() || row.flow != zero {
                return Err("unproved fixed row for release window".into());
            }
            has_boundary |= boundary[i].is_some();
            continue;
        }
        let mut rate = zero;
        let mut exit = zero;
        let mut stop = zero;
        let mut transient = zero;
        for edge in &row.marks {
            edge.validate(rows.len())?;
            if edge.target == i {
                continue;
            }
            rate = rate.add(edge.rate_bounds)?;
            if fixed[edge.target] {
                if boundary[edge.target].is_some() {
                    stop = stop.add(edge.rate_bounds)?;
                } else {
                    exit = exit.add(edge.rate_bounds)?;
                }
            } else {
                transient = transient.add(edge.rate_bounds)?;
            }
        }
        let (stay, first, first_second) = truncated_clock(horizon, rate)?;
        let square = horizon.square()?;
        let stopped = stop.mul(first)?.probability()?;
        let moved = transient.mul(first)?.probability()?;
        let fixed_mass = exit.add(stop)?.mul(first)?.probability()?;
        let after = one.sub(fixed_mass)?.probability()?;
        alive = alive.max(I::new(stay.lower, after.upper)?);
        hit = hit.max(I::new(stopped.lower, stopped.add(moved)?.upper.min(1.))?);
        unresolved = unresolved.max(I::new(
            stay.add(stopped)?.lower,
            one.sub(exit.mul(first)?)?.upper.min(1.),
        )?);
        held = held.max(first);
        second = second.max(first_second);
        // A transient first jump at u can add at most T-u and
        // T²-u². Its type is independent of u in this homogeneous row.
        // Integrate the residual, never charge the pre-jump time twice.
        let fraction = if transient.upper == 0. {
            zero
        } else if rate.lower > 0. {
            transient.div_positive(rate)?.probability()?
        } else {
            I::new(0., 1.)?
        };
        let extend = |observed: I, cap: I| -> Result<I> {
            let residual = cap.sub(observed)?.max(zero);
            let extra = fraction.mul(residual)?.min(moved.mul(cap)?);
            Ok(observed.add(extra)?.min(cap))
        };
        held_upper = held_upper.max(extend(first, horizon)?);
        second_upper = second_upper.max(extend(first_second, square)?);
        if let Some(amount) = notional(row, contract, scale)? {
            max_cost = max_cost.max(amount);
            if let Some(value) = capital {
                capital = Some(value.max(amount.mul(first)?));
            }
        } else {
            capital = None;
        }
    }
    let (time, time_squared) = restricted_moments(
        horizon, alive,
        I::new(held.lower, held_upper.upper)?,
        I::new(second.lower, second_upper.upper)?,
    )?;
    Ok(Window {
        horizon_seconds: [horizon.lower, horizon.upper],
        survival: [alive.lower, alive.upper],
        boundary_hit_by_horizon: if has_boundary {
            [hit.lower, hit.upper]
        } else {
            [0.; 2]
        },
        unresolved_at_horizon: [unresolved.lower, unresolved.upper],
        restricted_seconds: [time.lower, time.upper],
        restricted_second_seconds_squared: [time_squared.lower, time_squared.upper],
        restricted_notional_seconds: match capital {
            Some(value) => Some([value.lower, max_cost.mul(time)?.upper]),
            None => None,
        },
    })
}

pub(super) fn window(
    rows: &[Row],
    fixed: &[bool],
    horizon: I,
    contract: &Contract,
    boundary: &[Option<super::value::reward_moments::BoundaryCertificate>],
    work: &mut dyn SolverWork,
) -> Option<Window> {
    if fixed.len() != rows.len() || boundary.len() != rows.len() || !fixed.contains(&false) {
        return None;
    }
    let before = work.refusals();
    let result = first_change(rows, fixed, horizon, contract, boundary, work).ok();
    if work.refused_since(before) {
        work.recovered();
    }
    result
}

// For 0 <= L <= T, surviving at T witnesses L=T. Jensen and
// L² <= T L bound both moments. Each inequality also holds for their
// separate maxima because the maps are nondecreasing on [0,T].
fn restricted_moments(horizon: I, alive: I, mean: I, second: I) -> Result<(I, I)> {
    let square = horizon.square()?;
    let mut mean = mean.clamp(horizon.mul(alive)?.lower.max(0.), horizon.upper)?;
    let second = second.clamp(
        mean.square()?.lower.max(square.mul(alive)?.lower).max(0.),
        horizon.mul(mean)?.upper.min(square.upper),
    )?;
    let lower = if horizon.lower > 0. {
        second.div_positive(horizon)?.lower
    } else {
        0.
    };
    mean = mean.clamp(lower, second.sqrt()?.upper)?;
    Ok((mean, second))
}

/// Survival and the first two raw moments of min(J, horizon) for an
/// exponential clock. A zero rate leaves the full waiting horizon.
pub(super) fn truncated_clock(horizon: I, rate: I) -> Result<(I, I, I)> {
    horizon.validate()?;
    rate.validate()?;
    if horizon.lower < 0. || rate.lower < 0. {
        return Err("negative release time or hazard".into());
    }
    let one = I::point(1.);
    let zero = I::point(0.);
    let square = horizon.square()?;
    if rate.upper == 0. || horizon.upper == 0. {
        return Ok((one, horizon, square));
    }
    let hazard = horizon.mul(rate)?.max(zero);
    if hazard.upper <= 0.125 {
        // Integrate exp(-x u), u in [0,1], directly. For term
        // a_k=(-x)^k/k!, the normalized moments have coefficients
        // a_k/(k+1) and 2*a_k/(k+2). All three alternating series
        // decrease in magnitude. The odd and even partial sums bracket
        // their limits even when x is too small to distinguish S from 1.
        let x = zero.sub(hazard)?;
        let mut term = one;
        let mut sum = [one; 3];
        let mut odd = sum;
        for k in 1..=14 {
            term = term.mul(x)?.div_positive(I::point(f64::from(k)))?;
            sum[0] = sum[0].add(term)?;
            sum[1] = sum[1].add(term.div_positive(I::point(f64::from(k + 1)))?)?;
            sum[2] = sum[2].add(term.scale(2.)?.div_positive(I::point(f64::from(k + 2)))?)?;
            if k == 13 { odd = sum; }
        }
        let bound = |k: usize| I::new(odd[k].lower, sum[k].upper)?.probability();
        return Ok((
            bound(0)?,
            horizon.mul(bound(1)?)?.max(zero).min(horizon),
            square.mul(bound(2)?)?.max(zero).min(square),
        ));
    }
    if rate.lower == 0. {
        // Monotone in the rate, with an exact no-jump upper endpoint.
        let (s, a, d) = truncated_clock(horizon, I::point(rate.upper))?;
        return Ok((s.hull(one), a.hull(horizon), d.hull(square)));
    }
    let stay = zero.sub(hazard)?.exp()?.probability()?;
    let first = one.sub(stay)?
        .div_positive(rate)?
        .max(horizon.mul(stay)?)
        .max(zero)
        .min(horizon);
    let second = first.sub(horizon.mul(stay)?)?
        .scale(2.)?
        .div_positive(rate)?
        .max(stay.mul(square)?)
        .max(first.square()?)
        .min(square);
    Ok((stay, first, second))
}

/// Uniform bounds, valid for every transient entry row of the first
/// piece. Unlike Window these are not intervals for a maximum.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Calendar {
    pub pieces: usize,
    pub start_ns: u64,
    pub through_ns: u64,
    pub funding_events: usize,
    pub uncertain_funding_epochs: usize,
    pub seconds: I,
    pub survival: I,
    pub first_boundary: I,
    pub unresolved: I,
    pub restricted_seconds: I,
    pub restricted_second_seconds_squared: I,
    pub restricted_notional_seconds: Option<I>,
    pub transient_rows: usize,
    pub boundary_rows: usize,
    pub settled_rows: usize,
}

impl Calendar {
    pub(super) fn end(through_ns: u64) -> Self {
        let one = I::point(1.);
        let zero = I::point(0.);
        Self {
            pieces: 0,
            start_ns: through_ns,
            through_ns,
            funding_events: 0,
            uncertain_funding_epochs: 0,
            seconds: zero,
            survival: one,
            first_boundary: zero,
            unresolved: one,
            restricted_seconds: zero,
            restricted_second_seconds_squared: zero,
            restricted_notional_seconds: Some(zero),
            transient_rows: 0,
            boundary_rows: 0,
            settled_rows: 0,
        }
    }

    /// Only summarize a contiguous suffix reaching the current cut.
    pub(super) fn finish(
        &mut self,
        now_ns: u64,
        events: &[super::publication::FundingSettlement],
    ) -> Result<()> {
        let elapsed = self
            .through_ns
            .checked_sub(now_ns)
            .ok_or("release clock regressed")?;
        let expected = I::from_integer(i128::from(elapsed)).div_positive(I::point(1e9))?;
        if self.seconds.lower > expected.upper || expected.lower > self.seconds.upper {
            return Err("non-contiguous inventory calendar".into());
        }
        self.start_ns = now_ns;
        for event in events
            .iter()
            .filter(|e| e.at_ns > now_ns && e.at_ns <= self.through_ns)
        {
            self.funding_events += 1;
            self.uncertain_funding_epochs += usize::from(event.window_ns != 0);
        }
        Ok(())
    }

    /// Deferred switch seeds have a certified cash continuation but
    /// no represented time path. Stop their local clock at the switch.
    pub(super) fn defer(&mut self, n: usize) {
        self.boundary_rows = self.boundary_rows.saturating_add(n);
    }

    fn entry(mut self, switch: bool) -> Self {
        let zero = I::point(0.);
        let one = I::point(1.);
        // A Funding jump shifts cash, never order identity or quantity.
        // Switching policies can abandon an unsent opening obligation.
        let may_settle = switch && (self.settled_rows != 0 || self.pieces == 0);
        if self.boundary_rows != 0 {
            self.first_boundary = self.first_boundary.hull(one);
            self.unresolved = self.unresolved.hull(one);
        }
        if may_settle {
            self.first_boundary = self.first_boundary.hull(zero);
            self.unresolved = self.unresolved.hull(zero);
        }
        if may_settle || self.boundary_rows != 0 {
            self.survival = self.survival.hull(zero);
            self.restricted_seconds = self.restricted_seconds.hull(zero);
            self.restricted_second_seconds_squared =
                self.restricted_second_seconds_squared.hull(zero);
            self.restricted_notional_seconds =
                self.restricted_notional_seconds.map(|h| h.hull(zero));
        }
        self
    }

    /// Conditional on no exit at u, the instantaneous exit hazard
    /// is a convex mixture of the corresponding row rates. No assumption
    /// of independence between the delivery state and the next band.
    fn prepend(
        self,
        rows: &[Row],
        boundary: impl Fn(usize) -> bool,
        time: I,
        switch: bool,
        contract: &Contract,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        let suffix = self.entry(switch);
        let mut out = Self::end(self.through_ns);
        out.seconds = time.add(self.seconds)?;
        out.pieces = self
            .pieces
            .checked_add(1)
            .ok_or("release piece count overflow")?;
        let money = money_scale(contract)?;
        let zero = I::point(0.);
        let one = I::point(1.);
        let mut rates: Option<[I; 3]> = None;
        let mut costs: Option<I> = None;
        let mut priced = true;
        for (i, row) in rows.iter().enumerate() {
            work.charge(row.marks.len().saturating_add(1))?;
            if boundary(i) {
                out.boundary_rows += 1;
                continue;
            }
            if row.settled {
                if !row.marks.is_empty() || row.flow != zero {
                    return Err("nonabsorbing settlement in calendar".into());
                }
                out.settled_rows += 1;
                continue;
            }
            out.transient_rows += 1;
            let mut hit = zero;
            let mut done = zero;
            for edge in &row.marks {
                edge.validate(rows.len())?;
                if boundary(edge.target) {
                    hit = hit.add(edge.rate_bounds)?;
                } else if rows[edge.target].settled {
                    done = done.add(edge.rate_bounds)?;
                }
            }
            let here = [done.add(hit)?, hit, done];
            rates = Some(match rates {
                None => here,
                Some(old) => std::array::from_fn(|j| old[j].hull(here[j])),
            });
            if let Some(cost) = notional(row, contract, money)? {
                costs = Some(costs.map_or(cost, |prior| prior.hull(cost)));
            } else {
                priced = false;
            }
        }
        let Some([exit, hit, done]) = rates else {
            // No transient row can be started in this piece. Preserve
            // any certified boundary as unresolved at entry.
            out.survival = zero;
            out.first_boundary = match (out.boundary_rows, out.settled_rows) {
                (0, 0) => return Err("empty release calendar".into()),
                (0, _) => zero,
                (_, 0) => one,
                _ => I::new(0., 1.)?,
            };
            out.unresolved = out.first_boundary;
            return Ok(out);
        };
        let lo = truncated_clock(time, I::point(exit.upper))?;
        let hi = truncated_clock(time, I::point(exit.lower.max(0.)))?;
        let stay = I::new(lo.0.lower, hi.0.upper)?;
        let held = I::new(lo.1.lower, hi.1.upper)?;
        let second = I::new(lo.2.lower, hi.2.upper)?;
        let stopped = hit.mul(held)?.probability()?;
        let settled = done.mul(held)?.probability()?;
        out.survival = stay.mul(suffix.survival)?.probability()?;
        out.first_boundary = stopped
            .add(stay.mul(suffix.first_boundary)?)?
            .probability()?;
        let open = stopped.add(stay.mul(suffix.unresolved)?)?.probability()?;
        let complement = one
            .sub(settled)?
            .sub(stay.mul(one.sub(suffix.unresolved)?)?)?
            .probability()?;
        // These bands enclose every entry, not separate row maxima.
        // On each path an unresolved exit and survival are disjoint.
        let total = out.survival.add(out.first_boundary)?;
        out.unresolved = open.clamp(complement.lower, complement.upper)?
            .clamp(total.lower, total.upper)?;
        let alive = out.unresolved.sub(out.first_boundary)?;
        out.survival = out.survival.clamp(alive.lower, alive.upper)?;
        let boundary_mass = out.unresolved.sub(out.survival)?;
        out.first_boundary = out.first_boundary.clamp(boundary_mass.lower, boundary_mass.upper)?;
        out.restricted_seconds = held
            .add(stay.mul(suffix.restricted_seconds)?)?
            .min(out.seconds);
        let cross = time.mul(suffix.restricted_seconds)?.scale(2.)?;
        out.restricted_second_seconds_squared = second
            .add(stay.mul(suffix.restricted_second_seconds_squared.add(cross)?)?)?
            .min(out.seconds.square()?);
        (out.restricted_seconds, out.restricted_second_seconds_squared) = restricted_moments(
            out.seconds, out.survival, out.restricted_seconds, out.restricted_second_seconds_squared,
        )?;
        out.restricted_notional_seconds = match (costs, suffix.restricted_notional_seconds) {
            (Some(cost), Some(later)) if priced => Some(cost.mul(held)?.add(stay.mul(later)?)?),
            _ => None,
        };
        Ok(out)
    }
}

/// A missing suffix invalidates the whole report for this horizon.
/// Never change a certified monetary value on a diagnostic failure.
pub(super) fn calendar(
    suffix: Option<Calendar>,
    rows: &[Row],
    boundary: impl Fn(usize) -> bool,
    time: I,
    switch: bool,
    contract: &Contract,
    work: &mut dyn SolverWork,
) -> Option<Calendar> {
    let suffix = suffix?;
    let visits = rows
        .iter()
        .fold(rows.len(), |n, r| n.saturating_add(r.marks.len()));
    if work.remaining() < visits {
        return None;
    }
    let before = work.refusals();
    let report = suffix
        .prepend(rows, boundary, time, switch, contract, work)
        .ok();
    if work.refused_since(before) {
        work.recovered();
    }
    report
}

#[cfg(test)]
mod clock_tests {
    use super::*;
    #[test]
    fn restricted_exponential_moments() {
        let (s, m, d) = truncated_clock(I::point(2.), I::point(0.)).unwrap();
        assert_eq!(s, I::point(1.));
        assert_eq!(m, I::point(2.));
        assert!(d.lower <= 4. && d.upper >= 4.);
        for hazard in [1e-12, 0.125, 0.126, 1., 50.] {
            let (s, m, d) = truncated_clock(I::point(1.), I::point(hazard)).unwrap();
            let survival = (-hazard).exp();
            assert!(s.lower <= survival && survival <= s.upper);
            let mean = -(-hazard).exp_m1() / hazard;
            assert!(m.lower <= mean && mean <= m.upper);
            assert!(d.lower >= 0. && d.upper <= 1. && d.upper >= mean * mean);
            if hazard == 1. {
                let second = 2. - 4. * survival;
                assert!(d.lower <= second && second <= d.upper);
            }
        }
    }
}
