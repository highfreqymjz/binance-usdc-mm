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
    let integral = |rate: f64| -> Result<I> {
        if rate == 0. {
            return Ok(horizon);
        }
        one.sub(survival_at(rate)?)?
            .div_positive(I::point(rate))?
            .max(zero)
            .min(horizon)
    };
    let held = I::new(
        integral(upper_rate)?.lower,
        integral(lower_rate)?
            .upper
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
        let stay = horizon.mul(rate)?.scale(-1.)?.exp()?.probability()?;
        let first = if rate.upper == 0. {
            horizon
        } else {
            one.sub(stay)?.div_positive(rate)?.max(zero).min(horizon)
        };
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
        // E[min(J,T)^2] = 2 (E[min(J,T)] - T exp(-rT)) / r.
        // Intersect with Jensen and the no-change witness at tiny rT.
        let square = horizon.square()?;
        let first_second = if rate.upper == 0. {
            square
        } else {
            first
                .sub(horizon.mul(stay)?)?
                .scale(2.)?
                .div_positive(rate)?
                .max(stay.mul(square)?)
                .max(first.square()?)
                .min(square)
        };
        held = held.max(first);
        second = second.max(first_second);
        // Only a transient change can add time beyond the first jump.
        held_upper = held_upper.max(first.add(moved.mul(horizon)?)?.min(horizon));
        second_upper = second_upper.max(first_second.add(moved.mul(square)?)?.min(square));
        if let Some(amount) = notional(row, contract, scale)? {
            max_cost = max_cost.max(amount);
            if let Some(value) = capital {
                capital = Some(value.max(amount.mul(first)?));
            }
        } else {
            capital = None;
        }
    }
    Ok(Window {
        horizon_seconds: [horizon.lower, horizon.upper],
        survival: [alive.lower, alive.upper],
        boundary_hit_by_horizon: if has_boundary {
            [hit.lower, hit.upper]
        } else {
            [0.; 2]
        },
        unresolved_at_horizon: [unresolved.lower, unresolved.upper],
        restricted_seconds: [held.lower, held_upper.upper],
        restricted_second_seconds_squared: [second.lower, second_upper.upper],
        restricted_notional_seconds: match capital {
            Some(value) => Some([value.lower, max_cost.mul(held_upper)?.upper]),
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
