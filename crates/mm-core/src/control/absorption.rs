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
    includes_boundary: bool,
    work: &mut dyn SolverWork,
) -> Result<Absorption> {
    let zero = I::point(0.);
    let mut report = Absorption {
        inverse_norm_upper: gain.upper,
        horizon_seconds: [horizon.lower, horizon.upper],
        survival_upper: survival,
        includes_boundary,
        ..Default::default()
    };
    let mut last = None;
    let mut cost = buffer(rows.len(), zero, work)?;
    let mut marked = true;
    let mut min_exit = f64::INFINITY;
    let mut max_exit = 0_f64;
    let mut slowest = f64::INFINITY;
    let mut max_notional = zero;
    let scale = I::from_integer(
        10i128
            .checked_pow(contract.money_decimals.into())
            .ok_or("money scale overflow")?,
    );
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
        match row.price {
            Some((Some([b, a]), _)) if q > 0 => {
                let atoms = contract.notional(1, contract.units().lot)?;
                cost[i] = I::from_integer(atoms)
                    .mul(I::from_integer(q.into()))?
                    .mul(I::from_integer(i128::from(b) + i128::from(a)))?
                    .scale(0.5)?
                    .div_positive(scale)?;
                max_notional = max_notional.max(cost[i]);
            }
            None => marked = false,
            Some((None, q)) if q != 0 => marked = false,
            _ => {}
        }
    }
    // Nonnegative partial sums are lower bounds. A posteriori residual
    // times ||(I-P)^-1|| bounds the omitted mass for *any* seed. One
    // triangular pass is exact for acyclic releases, bounded for cycles.
    let mut t = buffer(rows.len(), [zero; 3], work)?;
    let step = |i: usize, x: &[[I; 3]]| -> Result<[I; 3]> {
        let mut rhs = [I::point(1.), zero, cost[i]];
        for e in &rows[i].marks {
            if e.target == i {
                continue;
            }
            for j in 0..3 {
                rhs[j] = rhs[j].add(e.rate_bounds.mul(x[e.target][j])?)?;
            }
        }
        let mean = rhs[0].div_positive(rates[i])?;
        Ok([
            mean,
            rhs[1].add(mean.scale(2.)?)?.div_positive(rates[i])?,
            rhs[2].div_positive(rates[i])?,
        ])
    };
    for &i in order {
        if !settled[i] {
            work.charge(1 + rows[i].marks.len())?;
            let v = step(i, &t)?;
            t[i] = v;
        }
    }
    let mut peak = [zero; 3];
    let mut residual = [zero; 3];
    let mut holding = zero;
    for &i in order {
        if settled[i] {
            continue;
        }
        work.charge(1 + rows[i].marks.len())?;
        let v = step(i, &t)?;
        holding = holding.max(I::point(1.).div_positive(rates[i])?);
        for j in 0..3 {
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
