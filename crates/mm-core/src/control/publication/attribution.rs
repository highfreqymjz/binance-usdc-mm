//! Offline attribution on the actual projected generator. Only compiled
//! for fixtures. No diagnostic value is read by a production decision.
use super::*;
use crate::control::local::{self, Cash, Precision};
use crate::control::value::reward_moments::BoundaryCertificate;
use std::collections::BTreeMap;

#[derive(Default, serde::Serialize)]
struct Bucket {
    mass: f64,
    prefix_cash: f64,
    maker: f64,
    remaining_cash_width: f64,
    second_cross_width: f64,
    remaining_second_width: f64,
}

pub(super) fn audit(inputs: &ReleaseInputs<'_>, funded: &Representatives, kept: &[usize],
    rows: &JointRows, boundary: &[Option<BoundaryCertificate>], terminal: &[Option<Cash>], start: &[Option<Cash>],
) -> Result<()> {
    let end = terminal.iter().copied().collect::<Option<Vec<_>>>().ok_or("uncovered terminal")?;
    let classify = |i: usize| {
        let s = funded.nodes[kept[i]].state().core;
        let time = if boundary[i].is_some() { "exit" } else { "T" };
        let position = match s.inventory.cmp(&0) {
            std::cmp::Ordering::Less => "short", std::cmp::Ordering::Greater => "long",
            _ => "flat",
        };
        let kind = if s.unreported.iter().any(Option::is_some) { "unreported" }
            else if s.pending.iter().any(Option::is_some) || s.deferred.iter().any(Option::is_some)
                || s.reduce.is_some() { "pending" }
            else if s.orders.iter().any(Option::is_some) { "resting" } else { "idle" };
        format!("{time}/{position}/{kind}")
    };
    let labels = (0..kept.len()).map(classify).collect::<Vec<_>>();
    let duration = (inputs.operating_end_ns - inputs.now_ns) as f64 / 1e9;
    let w = inputs.wealth.lower;
    let eps = f64::EPSILON;
    let precision = Precision { cash: eps*w, square: eps*w*w, notional: eps*w };
    for (index, support) in std::iter::once(&inputs.baseline)
        .copied().chain(inputs.candidates.iter().map(Vec::as_slice)).enumerate() {
        for (cut, stage) in support.iter().enumerate() {
            let mut groups = BTreeMap::<&str, Bucket>::new();
            let roots = stage.states.iter().filter(|b| b.mass > 0.0).map(|b| {
                let row = funded.index(&b.state).and_then(|i| kept.binary_search(&i).ok())
                    .ok_or("uncovered audit support")?;
                Ok((row, b.mass, b.cash))
            }).collect::<Result<Vec<_>>>()?;
            let mut backward = Cash::deterministic(Interval::point(0.0))?;
            for &(row, mass, cash) in &roots {
                let v = start[row].ok_or("missing backward audit root")?.shifted(cash)?;
                backward.mean = backward.mean.add(v.mean.scale(mass)?)?;
                backward.second = backward.second.add(v.second.scale(mass)?)?;
            }
            let mut work = usize::MAX;
            let price = local::price_observed(rows.reward_rows()?, roots, duration, &end, precision, &mut work,
                |i, src, weight| {
                    let group = groups.entry(&labels[i]).or_default();
                    let p = weight * src.probability.midpoint();
                    let a = weight * src.first.midpoint();
                    group.mass += p;
                    group.prefix_cash += a;
                    group.maker += weight * src.maker.midpoint();
                    group.remaining_cash_width += p * end[i].mean.width();
                    group.second_cross_width += 2.0 * a.abs() * end[i].mean.width();
                    group.remaining_second_width += p * end[i].second.width();
                })?;
            let data = serde_json::json!({
                "backward_cash": [backward.mean.lower, backward.mean.upper],
                "backward_second": [backward.second.lower, backward.second.upper],
                "plan": index, "cut": cut, "wealth": w, "tv": stage.error, "seconds": duration,
                "cash": [price.cash.mean.lower,price.cash.mean.upper],
                "second": [price.cash.second.lower,price.cash.second.upper],
                "maker_to_stop": [price.maker.lower,price.maker.upper],
                "omitted": price.omitted_probability, "groups": groups,
            });
            eprintln!("cash_path={data}");
        }
    }
    Ok(())
}
