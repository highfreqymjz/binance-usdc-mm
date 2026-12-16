//! A precommitted one-step action after a complete opening fill.
//! The action reads only H facts. Future service and T prices settle it.
//! Neither a realized path nor an individual service node chooses a policy.
use super::*;

#[derive(Clone, Copy)]
pub(in crate::control) struct Refill {
    pub capacity: [i64; 2],
    pub gross: i64,
    pub accept: f64,
    pub second: f64,
    pub protection: Option<u64>,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Policy {
    gain: f64,
    cash: f64,
    capital: f64,
    renewal_removed: f64,
}

// For normalized lots u,v in [0,1], the two chords of a separately
// concave function bound it from below. Only E[u], E[v], E[uv] remain.
// The minimum of the resulting LP occurs at a corner or at an intersection
// with the Fréchet kink. No independence of the two fills is required.
fn lower(c: [f64; 4], [l, h]: [f64; 2], [a, b]: [f64; 2]) -> Option<f64> {
    if !(0. <= l && l <= h && h <= 1. && 0. <= a && a <= b && b <= 1.) {
        return None;
    }
    let cross = (c[3] - c[2]) - (c[1] - c[0]);
    if !cross.is_finite() {
        return None;
    }
    let value = |u: f64, v: f64| {
        let joint = if cross >= 0. {
            (u + v - 1.).max(0.)
        } else {
            u.min(v)
        };
        let bound = c[0] + u * (c[1] - c[0]) + v * (c[2] - c[0]) + joint * cross;
        bound.is_finite().then_some(bound)
    };
    let kink = |x: f64| if cross >= 0. { 1. - x } else { x };
    let mut best = f64::INFINITY;
    for u in [l, h] {
        for v in [a, b, kink(u).clamp(a, b)] {
            best = best.min(value(u, v)?);
        }
    }
    for v in [a, b] {
        best = best.min(value(kink(v).clamp(l, h), v)?);
    }
    Some(best)
}

impl Refill {
    fn service(
        self,
        row: &Sample,
        fees: &Fees,
        flow: f64,
        s: usize,
        n: f64,
        delivery: [f64; 2],
    ) -> Option<[f64; 2]> {
        let l = row.release[s];
        if !l.identified() {
            return None;
        }
        let Some(rank) = l.queue else {
            return Some([0.; 2]);
        };
        let prints = l.late;
        let reached = prints.at + prints.through;
        let capacity = n.min(prints.fill(rank as f64));
        if capacity == 0. {
            return Some([0.; 2]);
        }
        if !(reached > 0. && l.volume[0] >= reached && n > 0.) {
            return None;
        }
        let ahead = prints.consumed().min(rank as f64);
        let cutoff = self
            .protection
            .map_or(row.release_ns, |d| row.lag.saturating_add(d));
        let path = &row.exits[s];
        let early = if cutoff >= row.release_ns {
            capacity
        } else {
            path.steps[..path.len]
                .iter()
                .take_while(|(at, _)| *at < cutoff)
                .last()
                .map_or(0., |&(_, x)| x.min(capacity))
        };
        let nodes = fees
            .service_nodes(0, s, flow * (reached / l.volume[0]))
            .ok()?;
        let (mut low, mut high) = (0., 0.);
        for (lots, p) in nodes.0 {
            if p == 0. {
                break;
            }
            let fill = (lots - ahead).clamp(0., capacity);
            low += p * (lots - rank as f64).clamp(0., early);
            high += p * fill;
        }
        let lo = (low / n + delivery[0] - 1.).max(0.);
        let hi = (high / n).min(delivery[1]);
        (low.is_finite() && high.is_finite() && lo <= hi && hi <= 1.).then_some([lo, hi])
    }

    pub(super) fn observe(
        self,
        plan: &mut Policy,
        row: &Sample,
        fees: &Fees,
        flow: [f64; 2],
        e: Economics,
        s: usize,
        n: f64,
        w: f64,
        base: Value,
        original_capital: [f64; 2],
        replace_size: bool,
    ) -> Option<()> {
        let other = 1 - s;
        let (min, max) = fees.fresh_limits[s];
        let room = (self.capacity[s] as f64 - n).min(self.gross as f64 * 0.5 - n);
        // Minimum legal replenishment is one distinct portfolio action.
        // The opposite order is a pure unwind. Never credit releases of
        // principal, hypothetical fills or the future trade tape for room.
        if min <= 0
            || min > max
            || room < min as f64
            || n > self.capacity[other] as f64
            || !fees.can_post(other, n)
            || fees.reverse_unpriced.contains(&true)
            || fees.maker != [0.; 2]
        {
            return Some(());
        }
        // Both policies are fixed before visiting the first future path.
        // The second restores the filled size up to post-fill capacity.
        let refill = if replace_size {
            n.min(room.floor()).min(max as f64).max(min as f64)
        } else {
            min as f64
        };
        let first = [self.accept, self.accept];
        let second = [
            (self.accept + self.second - 1.).max(0.),
            self.accept.min(self.second),
        ];
        let buy = self.service(row, fees, flow[s], s, refill, second)?;
        let sell = self.service(row, fees, flow[other], other, n, first)?;
        // In coordinates oriented with inventory, 0<=n+x-y<=n+refill.
        // The entire residual consumes one ladder. Its marginal cost must
        // be nondecreasing for the chord certificate to apply.
        if fees.nonconvex[s] {
            return None;
        }
        let mut cash = [0.; 4];
        for (i, c) in cash.iter_mut().enumerate() {
            let x = if i & 1 == 0 { 0. } else { refill };
            let y = if i & 2 == 0 { 0. } else { n };
            let left = n + x - y;
            let cost = if left == 0. {
                0.
            } else {
                fees.sweep(s, left)?.0
            };
            let edge = x * (row.end.mid() - row.end.price[s] as f64)
                + y * (row.end.price[other] as f64 - row.end.mid());
            *c = base.anchor.at_hold
                + sign(s) as f64 * e.tick * (edge + left * (row.last.mid() - row.end.mid()))
                - cost;
            if !c.is_finite() {
                return None;
            }
        }
        // Translate each corner before taking expectations. The same
        // constant applies to every joint law, even at a dependence kink.
        let gain = lower(
            cash.map(|c| utility_gain(c, base.anchor.net, 0., e.wealth)),
            buy,
            sell,
        )?;
        plan.gain += w * (gain - base.du);
        plan.cash += w * lower(cash.map(|c| c - base.net), buy, sell)?;
        // An upper bound on the additional charge, without assuming a
        // successful cancellation or a release before T.
        plan.capital += w * 2. * (n + refill) * row.release_ns as f64 * 1e-9 - original_capital[0];
        plan.renewal_removed += original_capital[1];
        Some(())
    }

    pub(super) fn choose(
        plans: [Option<Policy>; 2],
        score: &mut Score,
    ) -> Result<(), &'static str> {
        // The same horizon and paired utility as the outer decision.
        // Unsupported optional continuation cannot invalidate the baseline.
        let winner = plans
            .into_iter()
            .flatten()
            .filter(|v| {
                v.gain > 0.
                    && [v.gain, v.cash, v.capital, v.renewal_removed]
                        .into_iter()
                        .all(f64::is_finite)
            })
            .max_by(|a, b| {
                a.gain
                    .total_cmp(&b.gain)
                    .then_with(|| b.capital.total_cmp(&a.capital))
            });
        if let Some(v) = winner {
            score.add_utility(1., Interval::point(v.gain))?;
            score.gain += v.gain;
            score.release_lot_seconds += v.capital;
            score.renewal_lot_seconds = (score.renewal_lot_seconds - v.renewal_removed).max(0.);
            score.net_cash += v.cash;
            score.release_cost -= v.cash;
            score.bounded = true;
            score.unobserved_service = [true; 2];
        }
        Ok(())
    }
}

#[test]
fn joint_bounds_cover_both_dependence_kinks() {
    for c in [[0., 1., 1., 0.], [1., 0., 0., 1.]] {
        assert!(lower(c, [0.4, 0.7], [0.5, 0.9]).unwrap().abs() < 1e-14);
    }
    assert!((lower([0., 0., 0., 1.], [0.8; 2], [0.7; 2]).unwrap() - 0.5).abs() < 1e-14);
    assert_eq!(lower([-3.; 4], [0., 1.], [0., 1.]), Some(-3.));
}

#[test]
fn replenishment_uses_gain_even_when_capital_efficiency_reverses_ranking() {
    let mut score = Score::default();
    let first = Policy {
        gain: 0.1,
        capital: 1.,
        ..Default::default()
    };
    let second = Policy {
        gain: 0.2,
        capital: 100.,
        ..Default::default()
    };
    Refill::choose([Some(first), Some(second)], &mut score).unwrap();
    assert_eq!(score.gain, 0.2);
    assert_eq!(score.release_lot_seconds, 100.);
    assert!(score.arithmetic.unwrap().contains(score.gain));
}
