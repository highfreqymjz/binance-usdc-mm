//! First passage through the conditional Hawkes service curve. Timing or
//! FIFO uncertainty is integrated *after* inversion. Random future flow
//! around its conditional mean is not identified by this projection.
use super::{
    execution::OrderBelief,
    fair::{LevelForecast, ServiceClock},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
struct Branch {
    probability: f64,
    delay_ns: u64,
    ahead: f64,
    consumed: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Passage {
    // Fixed per cut, including actual latency atoms and support end.
    knots: Arc<[(u64, f64)]>,
    branches: Arc<[Branch]>,
    // One resting generation cannot serve more than its remaining size.
    remaining: Option<i64>,
}

pub(super) enum Entry<'a> {
    Resting(&'a OrderBelief),
    Planned,
    Rejoin { delay_ns: u64, ahead: f64 },
}

impl Passage {
    pub(super) fn at(
        clock: &ServiceClock<'_>,
        row: &LevelForecast,
        s: usize,
        entry: Entry<'_>,
    ) -> Option<Self> {
        let release = row.release[s].as_ref()?;
        let mut knots = clock.service_knots(release)?;
        let mut branches = Vec::new();
        let mut remaining = None;
        match entry {
            Entry::Resting(order) => {
                let queue = order.queue_ahead.as_ref()?;
                queue.validate().ok()?;
                let upper = order.queue_ahead_lots.as_ref()?.upper;
                if !upper.is_finite()
                    || order.remaining_lots <= 0
                    || !order.resting
                    || order.command_pending
                    || order.queue_entering
                {
                    return None;
                }
                remaining = Some(order.remaining_lots);
                for (a, unreported, p) in queue.joint_atoms() {
                    if unreported != 0 || a as f64 > upper {
                        return None;
                    }
                    branches.push(Branch {
                        probability: p,
                        delay_ns: 0,
                        ahead: a as f64,
                        consumed: 0.,
                    });
                }
            }
            Entry::Planned => {
                for &(seconds, probability) in clock.delays[s] {
                    if !seconds.is_finite() || seconds < 0. {
                        return None;
                    }
                    let delay_ns = ((seconds * 1e9).ceil() as u64).min(release.through_ns);
                    let ahead = clock.depth_at(row, s, delay_ns)?;
                    let index = knots.binary_search_by_key(&delay_ns, |k| k.0).ok()?;
                    branches.push(Branch {
                        probability,
                        delay_ns,
                        ahead,
                        consumed: knots[index].1,
                    });
                }
            }
            Entry::Rejoin { delay_ns, ahead } => {
                if delay_ns >= release.through_ns {
                    return None;
                }
                let consumed = clock.count(release.channel, delay_ns)? * release.lots_per_mark;
                if let Err(i) = knots.binary_search_by_key(&delay_ns, |k| k.0) {
                    knots.insert(i, (delay_ns, consumed));
                }
                branches.push(Branch {
                    probability: 1.,
                    delay_ns,
                    ahead,
                    consumed,
                });
            }
        }
        Self::new(knots, branches, remaining)
    }

    fn new(
        knots: Vec<(u64, f64)>,
        mut branches: Vec<Branch>,
        remaining: Option<i64>,
    ) -> Option<Self> {
        if knots.first() != Some(&(0, 0.))
            || knots.last()?.1 <= 0.
            || knots
                .windows(2)
                .any(|x| x[0].0 >= x[1].0 || !x[1].1.is_finite() || x[1].1 < x[0].1)
            || branches.iter().any(|b| {
                !b.probability.is_finite()
                    || b.probability <= 0.
                    || !b.ahead.is_finite()
                    || b.ahead < 0.
                    || !b.consumed.is_finite()
                    || b.consumed < 0.
            })
        {
            return None;
        }
        let mass = branches.iter().map(|b| b.probability).sum::<f64>();
        if !mass.is_finite() || mass <= 0. {
            return None;
        }
        for b in &mut branches {
            b.probability /= mass;
        }
        Some(Self {
            knots: knots.into(),
            branches: branches.into(),
            remaining,
        })
    }

    /// Exposure to isolated public prints that pass the initial queue.
    /// This is a local flow score, not a private fill or a cumulative order P&L.
    /// The same mark carries both its volume and mid jump. No multiplication
    /// of a marginal crossing estimate by an unconditional price prediction.
    pub(super) fn marked_flow(
        &self,
        marks: &[(f64, f64, f64)],
        per_mark: f64,
        lots: i64,
        sign: f64,
        net_width: f64,
        current_bound: Option<f64>,
    ) -> Option<MarkedFlow> {
        if lots <= 0
            || self.remaining.is_some_and(|n| n < lots)
            || !(per_mark > 0. && per_mark.is_finite() && net_width.is_finite())
        {
            return None;
        }
        let &(end, volume) = self.knots.last()?;
        let mut flow = MarkedFlow::default();
        // Two prefix sums give integral min((v-a)+,n) dR(a) with two
        // rank searches per mark instead of expanding the rank/mark product.
        let mut ranks = Vec::new();
        ranks.try_reserve_exact(self.branches.len()).ok()?;
        for b in self.branches.iter() {
            let rate = b.probability * (volume - b.consumed) / per_mark / (end as f64 * 1e-9);
            if !rate.is_finite()
                || rate < 0.
                || current_bound.is_some_and(|u| !u.is_finite() || u < b.ahead)
            {
                return None;
            }
            ranks.push((b.ahead, rate, rate * b.ahead));
        }
        ranks.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        for i in 1..ranks.len() {
            ranks[i].1 += ranks[i - 1].1;
            ranks[i].2 += ranks[i - 1].2;
        }
        let prefix = |x: f64| {
            let k = ranks.partition_point(|r| r.0 < x);
            if k == 0 {
                (0., 0.)
            } else {
                (ranks[k - 1].1, ranks[k - 1].2)
            }
        };
        let total = ranks.last()?.1;
        if !total.is_finite() || !ranks.last()?.2.is_finite() {
            return None;
        }
        let cap = lots as f64;
        for &(ordinary, jump, weight) in marks {
            if !ordinary.is_finite()
                || ordinary < 0.
                || !weight.is_finite()
                || weight < 0.
                || !jump.is_finite()
            {
                return None;
            }
            let (full, base) = prefix(ordinary - cap);
            let (cross, first) = prefix(ordinary);
            let partial = (cross - full)
                .mul_add(ordinary, base - first)
                .clamp(0., cap * (cross - full));
            let reach = full * cap + partial;
            let payoff = weight * (net_width + sign * jump);
            let (lo, hi) = match current_bound {
                Some(bound) => (
                    total * (ordinary - bound).clamp(0., cap),
                    total * ordinary.min(cap),
                ),
                None => (reach, reach),
            };
            flow.upper_rate += (payoff * lo).max(payoff * hi);
            flow.lower_rate += (payoff * lo).min(payoff * hi);
            flow.observed_rate += total * weight;
            flow.lot_rate += weight * reach;
            flow.adverse_rate -= weight * reach * sign * jump;
        }
        flow.net_rate = flow.lot_rate * net_width - flow.adverse_rate;
        (flow.observed_rate.is_finite()
            && flow.observed_rate > 0.
            && flow.lot_rate > 0.
            && flow.lower_rate.is_finite()
            && flow.upper_rate.is_finite()
            && flow.net_rate.is_finite())
        .then_some(flow)
    }

    pub(super) fn capped(mut self, lots: i64) -> Option<Self> {
        if lots <= 0 {
            return None;
        }
        self.remaining = Some(self.remaining.map_or(lots, |n| n.min(lots)));
        Some(self)
    }

    pub(super) fn ahead(&self) -> f64 {
        self.branches.iter().map(|b| b.probability * b.ahead).sum()
    }

    pub(super) fn rate(&self) -> Option<f64> {
        let &(end, volume) = self.knots.last()?;
        let active: f64 = self
            .branches
            .iter()
            .map(|b| b.probability * (end - b.delay_ns) as f64)
            .sum();
        let usable: f64 = self
            .branches
            .iter()
            .map(|b| b.probability * (volume - b.consumed))
            .sum();
        (active > 0.).then(|| usable * 1e9 / active)
    }

    // Unknown if any positive-mass branch cannot complete. Do not condition
    // the reported time on the paths that happened to be fast enough.
    pub(super) fn time(&self, lots: f64) -> Option<f64> {
        if !lots.is_finite() || lots < 0. || self.remaining.is_some_and(|n| lots > n as f64) {
            return None;
        }
        let mut total = 0.;
        for b in self.branches.iter() {
            let goal = b.ahead + lots;
            let ns = if goal == 0. {
                b.delay_ns as f64
            } else {
                let i = self.knots.partition_point(|&(_, v)| v - b.consumed < goal);
                let &(t1, v1) = self.knots.get(i)?;
                let (t0, v0) = self.knots[i - 1];
                t0 as f64 + (t1 - t0) as f64 * ((goal - (v0 - b.consumed)) / (v1 - v0))
            };
            total += b.probability * ns;
        }
        Some(total * 1e-9)
    }

    // Integral of [(hi-S(t))_+²-(lo-S(t))_+²]/2. On each Hawkes
    // interpolation segment the integrand is piecewise quadratic.
    pub(super) fn integral(&self, lo: f64, hi: f64) -> f64 {
        let cap = self.remaining.map_or(hi, |n| hi.min(n as f64));
        let charge = |v: f64| {
            let served = v.clamp(0., cap);
            let a = hi - served;
            let b = (lo - served).max(0.);
            (hi - lo.max(served)) * (a + b) * 0.5
        };
        let mut sum = 0.;
        for b in self.branches.iter() {
            let mut area = 0.;
            for pair in self.knots.windows(2) {
                let [(t0, v0), (t1, v1)] = [pair[0], pair[1]];
                let x = (v0 - b.consumed) - b.ahead;
                let y = (v1 - b.consumed) - b.ahead;
                let dt = (t1 - t0) as f64;
                if x == y || y <= 0. || x >= cap {
                    area += dt * charge(x);
                    continue;
                }
                let mut left = x;
                for right in [0., lo.min(cap), cap, y] {
                    let right = right.min(y);
                    if right <= left {
                        continue;
                    }
                    // Simpson is exact for this quadratic piece.
                    area += dt
                        * ((right - left) / (y - x))
                        * (charge(left) + 4. * charge((left + right) * 0.5) + charge(right))
                        / 6.;
                    left = right;
                }
            }
            sum += b.probability * area;
        }
        sum / 1e9
    }
}

#[cfg(test)]
impl Passage {
    pub(super) fn linear(ahead: f64, volume: f64, delay: u64, end: u64) -> Self {
        let mut knots = vec![(0, 0.)];
        if delay > 0 {
            knots.push((delay, 0.));
        }
        knots.push((end, volume));
        Self::new(
            knots,
            vec![Branch {
                probability: 1.,
                delay_ns: delay,
                ahead,
                consumed: 0.,
            }],
            None,
        )
        .unwrap()
    }
}

#[test]
fn delayed_entry_is_conditioned_before_inversion() {
    let branch = |t, v| Branch {
        probability: 0.5,
        delay_ns: t,
        ahead: 0.,
        consumed: v,
    };
    let law = Passage::new(
        vec![(0, 0.), (2, 2.), (10, 10.)],
        vec![branch(2, 2.), branch(10, 10.)],
        None,
    )
    .unwrap();
    // Four usable units on average, but half the paths never enter.
    assert_eq!(law.time(1.), None);
    let fast = Passage::linear(0., 8., 2, 10);
    assert!((law.integral(0., 2.) - (fast.integral(0., 2.) + 20e-9) / 2.).abs() < 1e-20);
}

#[test]
fn posterior_rank_and_partial_service_are_not_a_mean_queue() {
    let branch = |a| Branch {
        probability: 1.,
        delay_ns: 0,
        ahead: a,
        consumed: 0.,
    };
    let law = Passage::new(
        vec![(0, 0.), (1_000_000_000, 4.), (5_000_000_000, 5.)],
        vec![branch(0.), branch(4.)],
        Some(1),
    )
    .unwrap();
    assert_eq!(law.time(1.), Some(2.625));
    assert_eq!(law.time(2.), None);
    // Residual service areas are 4.875 and 2 lot-seconds, respectively.
    assert!((law.integral(1., 2.) - 4.0625).abs() < 1e-12);
    assert!((law.integral(2., 3.) - law.integral(1., 2.) - 5.).abs() < 1e-10);
}

#[derive(Default, Copy, Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MarkedFlow {
    pub observed_rate: f64,
    pub lot_rate: f64,
    pub adverse_rate: f64,
    pub net_rate: f64,
    pub lower_rate: f64,
    pub upper_rate: f64,
}

#[test]
fn same_marginals_opposite_queue_selection() {
    let q = Passage::linear(1., 1., 0, 1_000_000_000);
    let law = [(1., 1., 0.5), (2., -1., 0.5)];
    let x = q.marked_flow(&law, 1., 1, 1., 0.5, None).unwrap();
    let y = q
        .marked_flow(&[(1., -1., 0.5), (2., 1., 0.5)], 1., 1, 1., 0.5, None)
        .unwrap();
    assert_eq!(x.lot_rate, y.lot_rate);
    assert_eq!((x.net_rate, y.net_rate), (-0.25, 0.75));
    assert_eq!(q.marked_flow(&law, 1., 1, -1., 0.5, None), Some(y));
    assert!(
        q.marked_flow(&[(1., 1., 1.)], 1., 1, 1., 0.5, None)
            .is_none()
    );
}

#[test]
fn tail_is_capped_before_weighting_and_missing_mass_stays_missing() {
    let q = Passage::linear(4., 1., 0, 1_000_000_000);
    let x = q
        .marked_flow(&[(10., -1., 0.25)], 1., 2, 1., 0.5, None)
        .unwrap();
    assert_eq!(
        (x.observed_rate, x.lot_rate, x.net_rate),
        (0.25, 0.5, -0.25)
    );
}

#[test]
fn rank_uncertainty_can_reverse_sign() {
    let law = [(1., 1., 0.5), (2., -1., 0.5)];
    let q = Passage::linear(1., 10., 0, 10_000_000_000);
    let x = q.marked_flow(&law, 1., 1, 1., 0.5, Some(1.)).unwrap();
    assert_eq!(
        (x.lower_rate, x.net_rate, x.upper_rate),
        (-0.25, -0.25, 0.5)
    );
    let limited = q.capped(2).unwrap();
    assert_eq!(limited.time(3.), None);
    assert!(limited.integral(2., 3.) >= 5.);
}

#[test]
fn marked_flow_matches_joint_atoms_for_delayed_orders() {
    let branches = vec![
        Branch {
            probability: 0.25,
            delay_ns: 0,
            ahead: 4.,
            consumed: 0.,
        },
        Branch {
            probability: 0.5,
            delay_ns: 500_000_000,
            ahead: 1.,
            consumed: 2.,
        },
        Branch {
            probability: 0.25,
            delay_ns: 1_000_000_000,
            ahead: 0.,
            consumed: 4.,
        },
    ];
    let law = Passage::new(
        vec![(0, 0.), (500_000_000, 2.), (1_000_000_000, 4.)],
        branches,
        None,
    )
    .unwrap();
    let marks = [(2., -1., 0.5), (5., 1., 0.25), (9., -2., 0.25)];
    for n in 1..=10 {
        let mut exact = 0.;
        for b in law.branches.iter() {
            for &(v, j, w) in &marks {
                exact += b.probability
                    * (4. - b.consumed)
                    * w
                    * (v - b.ahead).clamp(0., n as f64)
                    * (0.5 + j);
            }
        }
        assert_eq!(
            law.marked_flow(&marks, 1., n, 1., 0.5, None)
                .unwrap()
                .net_rate,
            exact
        );
    }
}

#[test]
fn larger_block_cannot_certify_smaller_order() {
    let q = Passage::linear(0., 1., 0, 1_000_000_000);
    let marks = [(1., -2., 0.5), (5., 1., 0.5)];
    let score = |n| q.marked_flow(&marks, 1., n, 1., 0., None).unwrap().net_rate;
    assert!(score(5) > 0. && score(1) < 0.);
}
