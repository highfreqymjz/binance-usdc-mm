//! Proposal-only affine approximations. Packet moments include common
//! direction and mixed-side arrivals without forming a label product.
//! Repeated service at a single queue is nonadditive. Final valuation
//! always replays the full action and applies actual FIFO saturation.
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

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Hints {
    pub single: [u64; 2],
    pub joint: Option<[u64; 2]>,
}

#[derive(Default)]
struct Packet {
    a: f64,
    b: [f64; 2],
    ab: [f64; 2],
    bb: [f64; 2],
    common_ab: [f64; 2],
    common_bb: [f64; 2],
}

impl Packet {
    fn add(&mut self, side: usize, share: f64, [a, b, ab, bb]: [f64; 4]) {
        self.a += share * a;
        self.b[side] += share * b;
        self.ab[side] += share * ab;
        self.bb[side] += share * bb;
        self.common_ab[side] += share * a * b;
        self.common_bb[side] += share * b * b;
    }

    // Divide the quadratic by E[K]. The off-diagonal comes entirely
    // from distinct labels, since a single label serves just one side.
    fn proposal(&self, w: f64, pairs: f64, rho: f64, bounds: [[u64; 2]; 2]) -> Option<[u64; 2]> {
        let independent = pairs * (1. - rho);
        let common = pairs * rho;
        let linear = [0, 1].map(|i| {
            w * self.b[i]
                - self.ab[i]
                - independent * self.a * self.b[i]
                - common * self.common_ab[i]
        });
        let diag = [0, 1]
            .map(|i| self.bb[i] + independent * self.b[i] * self.b[i] + common * self.common_bb[i]);
        let cross = independent * self.b[0] * self.b[1];
        let mut best = (f64::NEG_INFINITY, None);
        let mut check = |point: [f64; 2]| {
            if !point.iter().all(|x| x.is_finite()) {
                return;
            }
            let grid = [0, 1].map(|i| {
                [point[i].floor(), point[i].ceil()]
                    .map(|x| (x as u64).clamp(bounds[i][0], bounds[i][1]))
            });
            for bid in grid[0] {
                for ask in grid[1] {
                    let (x, y) = (bid as f64, ask as f64);
                    let v = x * (linear[0] - 0.5 * diag[0] * x)
                        + y * (linear[1] - 0.5 * diag[1] * y)
                        - cross * x * y;
                    if v.is_finite() && v > best.0 {
                        best = (v, Some([bid, ask]));
                    }
                }
            }
        };
        // A singular concave quadratic has a maximizer on an edge.
        // Also check every corner for flat or numerically singular axes.
        for i in 0..2 {
            let j = 1 - i;
            for endpoint in bounds[i] {
                let mut point = [0.; 2];
                point[i] = endpoint as f64;
                for other in bounds[j] {
                    point[j] = other as f64;
                    check(point);
                }
                if diag[j] > 0. {
                    point[j] = (linear[j] - cross * point[i]) / diag[j];
                    check(point);
                }
            }
        }
        let det = diag[0].mul_add(diag[1], -cross * cross);
        if det > 0. {
            check([0, 1].map(|i| (linear[i] * diag[1 - i] - cross * linear[1 - i]) / det));
        }
        best.1
    }
}

pub(crate) fn hints(
    cut: &ControlInputs<'_>,
    law: &ProductionLaw<'_>,
    condition: usize,
    fee: Option<MakerFee>,
    work: &mut dyn SolverWork,
) -> Result<Hints> {
    let mut hints = Hints::default();
    let (
        Some(wealth),
        Some(fee),
        Some(super::condition::ConditionRow::Built { channel_rates, .. }),
    ) = (cut.economic_wealth, fee, law.condition.get(condition))
    else {
        return Ok(hints);
    };
    let total: f64 = channel_rates.iter().sum();
    if wealth.lower <= 0. || !(total > 0. && total.is_finite()) {
        return Ok(hints);
    }
    let prices = [cut.touch.bid_ticks, cut.touch.ask_ticks];
    let spread = (i128::from(prices[1]) - i128::from(prices[0])) as f64 * 0.5;
    let mut packet = Packet::default();
    let mut bounds = [[0, u64::MAX]; 2];
    let mut supported = channel_rates.iter().enumerate().all(|(i, &rate)| {
        rate == 0.
            || (law
                .response
                .joint_classes
                .get(i)
                .is_some_and(|group| !group.is_empty())
                && matches!(law.aggressor.get(i), Some(1 | -1)))
    });
    for side in 0..2 {
        let Some(cost) = fee.split_lot(prices[side]) else {
            supported = false;
            continue;
        };
        let sign = if side == 0 { 1. } else { -1. };
        let ahead = cut.touch.depth_lots[side].max(0) as u64;
        let aggressor = if side == 0 { -1 } else { 1 };
        let channels = || {
            law.response
                .joint_classes
                .iter()
                .enumerate()
                .filter(move |(i, _)| {
                    law.aggressor.get(*i) == Some(&aggressor)
                        && channel_rates.get(*i).is_some_and(|r| *r > 0.)
                })
        };
        let cash = |mark: &crate::joint::response::AlignedTradeMark| {
            let jump = 0.5 * (mark.bid_change_ticks as f64 + mark.ask_change_ticks as f64);
            let a = cut.inventory_lots as f64 * jump * cut.money_per_lot_tick;
            let b = (spread + sign * jump) * cut.money_per_lot_tick - cost.midpoint();
            let cap = if mark.price_offset_ticks == 0 {
                mark.ordinary_lots
                    .and_then(|l| u64::try_from(l).ok())
                    .unwrap_or(0)
                    .saturating_sub(ahead)
            } else {
                0
            };
            (cap, a, b)
        };
        let n = channels()
            .flat_map(|(_, g)| g.iter())
            .fold(0usize, |n, c| n.saturating_add(c.aligned_marks.len()));
        if n == 0 {
            supported = false;
            continue;
        }
        let visits = n.saturating_mul(n.ilog2() as usize + u64::BITS as usize + 8);
        let bytes = n.saturating_mul(std::mem::size_of::<Sample>());
        if visits > work.remaining() || work.memory_left().is_some_and(|m| m < bytes as u64) {
            supported = false;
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
                    supported = false;
                    return Ok(0);
                }
                for (idx, group) in channels() {
                    let marks = || group.iter().flat_map(|c| &c.aligned_marks);
                    let mass: f64 = marks().map(|(_, p)| *p).sum();
                    if !(mass > 0. && mass.is_finite()) {
                        supported = false;
                        continue;
                    }
                    for (mark, weight) in marks() {
                        if *weight <= 0. {
                            continue;
                        }
                        let (cap, a, b) = cash(mark);
                        if cap > 0 {
                            samples.push(Sample {
                                cap,
                                weight: (*weight / mass) * (channel_rates[idx] / total),
                                a,
                                b,
                            });
                        }
                    }
                }
                let hint = propose(&mut samples, wealth.midpoint());
                if hint == 0 {
                    supported = false;
                    return Ok(0);
                }
                // Affine segment containing the one-sided optimum. At a
                // saturation knot use its left slope. Endpoints are legal
                // proposals only after the current domain check.
                for (idx, group) in channels() {
                    let mut col = [0.; 4];
                    let mut mass = 0_f64;
                    for (mark, weight) in group.iter().flat_map(|c| &c.aligned_marks) {
                        if *weight <= 0. {
                            continue;
                        }
                        let (cap, mut a, mut b) = cash(mark);
                        if cap < hint {
                            bounds[side][0] = bounds[side][0].max(cap);
                            a += cap as f64 * b;
                            b = 0.;
                        } else {
                            bounds[side][1] = bounds[side][1].min(cap);
                        }
                        mass += *weight;
                        for (v, x) in col.iter_mut().zip([a, b, a * b, b * b]) {
                            *v += *weight * x;
                        }
                    }
                    if mass > 0. {
                        packet.add(side, channel_rates[idx] / total, col.map(|v| v / mass));
                    }
                }
                Ok(hint)
            },
        );
        match proposal {
            Ok(q) => hints.single[side] = q,
            Err(_) if work.refused_since(before) => {
                work.recovered();
                return Ok(hints);
            }
            Err(reason) => return Err(reason),
        }
    }
    if supported
        && bounds.iter().all(|b| b[1] != u64::MAX && b[0] <= b[1])
        && law.market.packet_sizes.last().is_some_and(|&(k, _)| k > 1)
        && law.market.packet_sizes.len() <= work.remaining()
    {
        work.charge(law.market.packet_sizes.len())?;
        let (_, labels) = law.market.packet_totals()?;
        let pairs = law
            .market
            .packet_sizes
            .iter()
            .map(|&(k, n)| k as f64 * (k - 1) as f64 * n as f64)
            .sum::<f64>()
            / labels as f64;
        hints.joint = packet.proposal(
            wealth.midpoint(),
            pairs,
            law.market.shared_direction,
            bounds,
        );
    }
    Ok(hints)
}
