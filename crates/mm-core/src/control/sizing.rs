//! Background-only quantity proposals. One aligned print serves one
//! side, so the two quadratic columns have disjoint support. Multiple
//! events, queue races and joint constraints stay in the final valuation.
use super::{
    inventory::{SolverWork, reserve_solver_items, with_workspace},
    kernel::market_events::ProductionLaw,
    reward::MakerFee,
    select::ControlInputs,
};
use crate::Result;

#[derive(Clone, Copy)]
struct Sample {
    cap: u64,
    weight: f64,
    a: f64,
    b: f64,
}

fn propose(samples: &mut [Sample], wealth: f64) -> u64 {
    samples.sort_unstable_by_key(|s| s.cap);
    let mut linear = 0.;
    let mut square = 0.;
    let mut fixed = 0.;
    let mut best = (0., 0u64, 0u64, 0u64);
    // Descend through saturation points. Above cap the branch contributes
    // only its constant payoff. Below it C=a+b*n. Ignore the common C(0).
    for s in samples.iter() {
        let x = s.b * s.cap as f64;
        fixed += s.weight * x * (wealth - s.a - x * 0.5);
    }
    for i in (0..samples.len()).rev() {
        let s = samples[i];
        let x = s.b * s.cap as f64;
        fixed -= s.weight * x * (wealth - s.a - x * 0.5);
        linear += s.weight * s.b * (wealth - s.a);
        square += s.weight * s.b * s.b;
        let lo = if i == 0 { 0 } else { samples[i - 1].cap };
        if lo == s.cap {
            continue;
        }
        let vertex = if square > 0. {
            linear / square
        } else if linear > 0. {
            s.cap as f64
        } else {
            lo as f64
        };
        for n in [lo, s.cap, vertex.floor() as u64, vertex.ceil() as u64] {
            if n < lo || n > s.cap {
                continue;
            }
            let v = fixed + n as f64 * (linear - 0.5 * square * n as f64);
            if v.is_finite() && v > best.0 {
                best = (v, n, lo, s.cap);
            }
        }
    }
    if best.1 == 0 {
        return 0;
    }
    // Refine only the leading segment under the actual finite utility.
    // Saturated branches have zero slope throughout its interior.
    let (mut lo, mut hi) = (best.2, best.3);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let mut gain = 0.;
        for s in samples.iter().filter(|s| s.cap >= best.3) {
            let x = (s.a + s.b * mid as f64) / wealth;
            let d = s.b / wealth;
            gain += s.weight
                * if x >= 0. && x + d >= 0. {
                    (d / (1. + x)).ln_1p()
                } else if x <= 0. && x + d <= 0. {
                    d * (1. - x - 0.5 * d)
                } else {
                    let u = |v: f64| if v >= 0. { v.ln_1p() } else { v - 0.5 * v * v };
                    u(x + d) - u(x)
                };
        }
        if !gain.is_finite() {
            return best.1;
        }
        if gain > 0. {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

pub(crate) fn hints(
    cut: &ControlInputs<'_>,
    law: &ProductionLaw<'_>,
    fee: Option<MakerFee>,
    work: &mut dyn SolverWork,
) -> Result<[u64; 2]> {
    let mut hints = [0; 2];
    let (Some(wealth), Some(fee)) = (cut.economic_wealth, fee) else {
        return Ok(hints);
    };
    if wealth.lower <= 0. {
        return Ok(hints);
    }
    let prices = [cut.touch.bid_ticks, cut.touch.ask_ticks];
    let spread = (prices[1] as f64 - prices[0] as f64) * 0.5;
    for side in 0..2 {
        let Some(cost) = fee.split_lot(prices[side]) else {
            continue;
        };
        let sign = if side == 0 { 1. } else { -1. };
        let ahead = cut.touch.depth_lots[side].max(0) as u64;
        let aggressor = if side == 0 { -1 } else { 1 };
        let classes = || {
            law.response
                .joint_classes
                .iter()
                .enumerate()
                .filter(move |(i, _)| law.aggressor.get(*i) == Some(&aggressor))
                .flat_map(|(_, group)| group.iter())
        };
        let n = classes().fold(0usize, |n, c| n.saturating_add(c.aligned_marks.len()));
        if n == 0 {
            continue;
        }
        let visits = n.saturating_mul(n.ilog2() as usize + u64::BITS as usize + 4);
        let bytes = n.saturating_mul(std::mem::size_of::<Sample>());
        if visits > work.remaining() || work.memory_left().is_some_and(|m| m < bytes as u64) {
            continue;
        }
        let before = work.refusals();
        let proposal = with_workspace(
            work,
            |_| 0,
            |work| {
                reserve_solver_items::<Sample>(work, n)?;
                work.charge(visits)?;
                let mut samples = Vec::new();
                if samples.try_reserve_exact(n).is_err() {
                    return Ok(0);
                }
                for (mark, weight) in classes().flat_map(|c| &c.aligned_marks) {
                    if mark.price_offset_ticks != 0 || *weight <= 0. {
                        continue;
                    }
                    let Some(lots) = mark.ordinary_lots.and_then(|l| u64::try_from(l).ok()) else {
                        continue;
                    };
                    let cap = lots.saturating_sub(ahead);
                    if cap == 0 {
                        continue;
                    }
                    let jump = 0.5 * (mark.bid_change_ticks as f64 + mark.ask_change_ticks as f64);
                    let a = cut.inventory_lots as f64 * jump * cut.money_per_lot_tick;
                    let b = (spread + sign * jump) * cut.money_per_lot_tick - cost.midpoint();
                    samples.push(Sample {
                        cap,
                        weight: *weight,
                        a,
                        b,
                    });
                }
                Ok(propose(&mut samples, wealth.midpoint()))
            },
        );
        match proposal {
            Ok(q) => hints[side] = q,
            Err(_) if work.refused_since(before) => {
                work.recovered();
                break;
            }
            Err(reason) => return Err(reason),
        }
    }
    Ok(hints)
}
