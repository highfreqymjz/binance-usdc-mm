//! First passage through the conditional Hawkes service curve. Timing or
//! FIFO uncertainty is integrated *after* inversion. Random future flow
//! around its conditional mean is not identified by this projection.
pub(super) mod paired;
pub(super) mod exit;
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

// Both the posterior and the joint envelope use the same native cuts.
fn accumulate(volume: &mut [i64;2], delay: [u64;2], ms:u64, duration:u64, v:i64) -> Option<()> {
    let t=ms.checked_mul(1_000_000)?;
    let eligible=[t>delay[1] && ms<duration, t.checked_add(1_000_000)?>delay[0]];
    for (k,ok) in eligible.into_iter().enumerate() {
        if ok {volume[k]=volume[k].checked_add(v)?;}
    }
    Some(())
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
    pub(super) fn resting_fixture(end:u64)->Self {
        let mut p=Self::linear(0.,1.,0,end);
        p.remaining=Some(1);
        p
    }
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
