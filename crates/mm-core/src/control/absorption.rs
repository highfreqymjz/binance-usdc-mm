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
    pub survival_upper: f64,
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

pub(super) fn occupation(
    rows: &[Row],
    settled: &[bool],
    order: &[usize],
    rates: &[I],
    gain: I,
    survival: f64,
    contract: &Contract,
    includes_boundary: bool,
    work: &mut dyn SolverWork,
) -> Result<Absorption> {
    let zero = I::point(0.);
    let mut report = Absorption {
        inverse_norm_upper: gain.upper,
        survival_upper: survival,
        includes_boundary,
        ..Default::default()
    };
    let mut last = None;
    let mut cost = buffer(rows.len(), zero, work)?;
    let mut marked = true;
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
        for edge in &row.marks {
            if !settled[edge.target] && quantity(&rows[edge.target]) > q {
                report.reverse_edges += 1;
            }
        }
        match row.price {
            Some((Some([b, a]), _)) if q > 0 => {
                let atoms = contract.notional(1, contract.units().lot)?;
                cost[i] = I::from_integer(atoms)
                    .mul(I::from_integer(q.into()))?
                    .mul(I::from_integer(i128::from(b) + i128::from(a)))?
                    .scale(0.5)?
                    .div_positive(scale)?;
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
    Ok(report)
}
