//! Joint order actions on completed public price spells.
//! Bounds over entry timing and queue support require no independence
//! between the two links. No service is carried from a retiring queue to its successor.
use super::{Passage, exit::Exit};
#[cfg(test)]
use crate::control::model::ServicePath;

#[derive(Clone)]
pub(in crate::control) struct Leg {
    distance: i64,
    lots: i64,
    edge: f64,
    delay: [u64; 2],
    ahead: [i64; 2],
    unsettled: bool,
    ranks: Option<std::sync::Arc<[(i64, f64, f64)]>>,
}

impl Passage {
    pub(in crate::control) fn leg(&self, distance: usize, lots: i64, edge: f64) -> Option<Leg> {
        if lots <= 0 || !edge.is_finite() || self.remaining.is_some_and(|n| lots > n) {
            return None;
        }
        let mut delay = [u64::MAX, 0];
        let mut ahead = [i64::MAX, 0];
        for b in self.branches.iter() {
            let a = b.ahead.ceil() as i64;
            delay[0] = delay[0].min(b.delay_ns);
            delay[1] = delay[1].max(b.delay_ns);
            ahead[0] = ahead[0].min(a);
            ahead[1] = ahead[1].max(a);
        }
        // The terminal delay atom may be right-censored.
        if delay[0] >= self.knots.last()?.0 {
            return None;
        }
        if delay[1] >= self.knots.last()?.0 {
            delay[1] = u64::MAX;
        }
        Some(Leg {
            distance: distance.try_into().ok()?,
            lots,
            edge,
            delay,
            ahead,
            unsettled: false,
            ranks: self.remaining.map(|_| {
                let mut mass = 0.;
                let mut moment = 0.;
                // The posterior may arrive in joint (U,A) order. Prefix
                // queries require monotone rank, independent of atom order.
                let mut atoms = self.branches.iter().collect::<Vec<_>>();
                atoms.sort_unstable_by_key(|b| b.ahead.ceil() as i64);
                atoms
                    .into_iter()
                    .map(|b| {
                        let a = b.ahead.ceil() as i64;
                        mass += b.probability;
                        moment += b.probability * a as f64;
                        (a, mass, moment)
                    })
                    .collect::<Vec<_>>()
                    .into()
            }),
        })
    }
}

#[derive(Default, Clone, Copy)]
struct Flow {
    volume: [i64; 2],
    fill: [i64; 2],
}

impl Flow {
    fn observe(&mut self, leg: &Leg, ms: u64, duration: u64, v: i64) -> Option<()> {
        super::accumulate(&mut self.volume, leg.delay, ms, duration, v)?;
        self.fill = [0, 1].map(|k| (self.volume[k] - leg.ahead[1 - k]).clamp(0, leg.lots));
        Some(())
    }
}

// Interval of feasible net inventory. Either end can maximize convex risk.
fn exposure(q: i64, f: [[i64; 2]; 2], rates: [f64; 2]) -> f64 {
    let long_delta = f[0][1] - f[1][0];
    let short_delta = f[1][1] - f[0][0];
    let long = q
        .checked_add(long_delta)
        .map_or_else(
            || (i128::from(q) + i128::from(long_delta)) as f64,
            |x| x as f64,
        )
        .max(0.);
    let short = short_delta
        .checked_sub(q)
        .map_or_else(
            || (i128::from(short_delta) - i128::from(q)) as f64,
            |x| x as f64,
        )
        .max(0.);
    (rates[0] * long * long).max(rates[1] * short * short) * 0.5
}

// E[min(n,(v-A)+)] from the posterior's cumulative mass and first moment.
// No rank/volume Cartesian expansion on the event path.
impl Leg {
    pub(in crate::control) fn pending_rank(&mut self, upper: i64) -> Option<()> {
        if upper < self.ahead[1] {
            return None;
        }
        self.ahead = [0, upper];
        self.unsettled = true;
        Some(())
    }

    // Collapse zero and saturated fills. Interior ranks have distinct
    // inventory liabilities even when the expected cash is identical.
    fn posterior_value(&self, volume: i64, mut value: impl FnMut(i64) -> Option<f64>) -> Option<f64> {
        self.rank_interval([volume;2], |fills|value(fills[0]))
    }

    fn rank_interval(&self, volume: [i64;2], mut value: impl FnMut([i64;2])->Option<f64>) -> Option<f64> {
        if volume[0]>volume[1] {return None;}
        let ranks = self.ranks.as_ref()?;
        let full = ranks.partition_point(|r| r.0 <= volume[0] - self.lots);
        let end = ranks.partition_point(|r| r.0 < volume[1]);
        let mut mass = if full == 0 { 0. } else { ranks[full-1].1 };
        let mut sum = if mass > 0. { mass * value([self.lots;2])? } else { 0. };
        for &(ahead, cumulative, _) in &ranks[full..end] {
            sum += (cumulative - mass) * value(volume.map(|v|(v-ahead).clamp(0,self.lots)))?;
            mass = cumulative;
        }
        let total = ranks.last()?.1;
        if total > mass { sum += (total-mass) * value([0;2])?; }
        Some(sum / total)
    }

    fn mean_fill(&self, v: i64) -> Option<f64> {
        let ranks = self.ranks.as_ref()?;
        let positive = |x: i64| {
            let k = ranks.partition_point(|a| a.0 < x);
            if k == 0 {
                0.
            } else {
                let (_, p, m) = ranks[k - 1];
                x as f64 * p - m
            }
        };
        Some((positive(v) - positive(v - self.lots)).clamp(0., self.lots as f64))
    }
}

#[derive(Default, Clone, Copy)]
struct Outcome {
    // Observable service interval before rank truncation for a resting leg.
    service: Option<[i64;2]>,
    fill: [i64; 2],
    // Exact affine lower envelope for new/cancel fills. Settled resting
    // orders integrate the existing rank posterior once in the intercept.
    intercept: f64,
    slope: f64,
}

struct JointCash {
    legs: [Outcome; 2],
    initial: i64,
}
impl JointCash {
    // At fixed terminal inventory, increasing either fill requires
    // increasing the other by the same amount. Choose the adverse end.
    fn at(&self, q:i64)->f64 {
        let [b,a]=self.legs;
        let d=i128::from(q)-i128::from(self.initial);
        let k=usize::from(b.slope+a.slope<0.);
        let x=i128::from(b.fill[k]);
        let y=i128::from(a.fill[k])+d;
        let buy=if k==0 { x.max(y) } else { x.min(y) };
        b.intercept+a.intercept+b.slope*buy as f64+a.slope*(buy-d) as f64
    }
    fn kink(&self)->Option<i64> {
        let [b,a]=self.legs;
        let k=usize::from(b.slope+a.slope<0.);
        self.initial.checked_add(b.fill[k]-a.fill[k])
    }
}

#[derive(Default, Clone, Copy)]
struct Track {
    old: Flow,
    new: Flow,
    retiring: [i64; 2],
}

pub(in crate::control) struct Choices {
    pub old: Option<Leg>,
    pub new: Option<Leg>,
    pub cancel_ns: Option<u64>,
}

impl Track {
    fn update(&mut self, c: &Choices, k: usize, ms: u64, duration: u64, v: i64) -> Option<()> {
        if k == 1 {
            let l = c.old.as_ref()?;
            self.old.observe(l, ms, duration, v)?;
            for (j, until) in [c.cancel_ns, c.new.as_ref().map(|x| x.delay[1])]
                .into_iter()
                .enumerate()
            {
                if until.is_some_and(|d| ms.saturating_mul(1_000_000) <= d) {
                    self.retiring[j] = self.old.fill[1];
                }
            }
        } else {
            self.new.observe(c.new.as_ref()?, ms, duration, v)?;
        }
        Some(())
    }

    fn outcomes(&self, c: &Choices, move_signed: f64) -> [Outcome; 3] {
        let mut out = [Outcome::default(); 3];
        let old_edge = c.old.as_ref().map_or(0., |l| l.edge + move_signed);
        if let Some(l) = &c.old {
            out[0] = Outcome {
                service: None,
                fill: [0, self.retiring[0]],
                intercept: 0., slope: old_edge,
            };
            let k = usize::from(old_edge < 0.);
            let expected = if l.unsettled {
                self.old.fill[k] as f64
            } else {
                l.mean_fill(self.old.volume[k]).expect("resting posterior")
            };
            out[1] = Outcome {
                service: (!l.unsettled).then_some(self.old.volume),
                fill: self.old.fill,
                intercept: if l.unsettled {0.} else {expected * old_edge},
                slope: if l.unsettled {old_edge} else {0.},
            };
        }
        if let Some(l) = &c.new {
            let edge = l.edge + move_signed;
            let [lo, hi] = self.new.fill;
            let retired = self.retiring[1];
            // A partial fill before Modify reduces the new executable
            // remainder. Bound all feasible splits of the signed total.
            let mut total = hi.saturating_add(retired).min(l.lots.max(retired));
            if c.old.as_ref().is_some_and(|o| o.distance == l.distance) {
                // Same price, one tape. A tied print belongs to at most
                // one generation even when neither order is saturated.
                total = total.min(self.old.volume[1]);
            }
            let min_fill = if retired > 0 { 0 } else { lo };
            out[2] = Outcome {
                service: None,
                fill: [min_fill, total],
                intercept: 0.,
                slope: if retired == 0 { edge } else { old_edge.min(edge) },
            };
        }
        out
    }
}

pub(in crate::control) type Scores = [Option<f64>; 9];

// Index = bid + 3*ask. Each digit is cancel/empty, keep, or new/amend.
// Merge the four distinct streams once per price spell. An amendment
// can touch the same price, but cannot consume the same print twice.
pub(in crate::control) fn values(
    tape: &super::exit::Tape<'_>,
    choices: [Choices; 2],
    initial: i64,
    rates: [f64; 2],
) -> Option<Scores> {
    if rates.iter().any(|r| !r.is_finite() || *r < 0.) {
        return None;
    }
    if choices
        .iter()
        .any(|c| c.old.as_ref().is_some_and(|l| l.ranks.is_none()))
    {
        return None;
    }
    let mut scores = [None; 9];
    let mut active = [(0, 0, 0); 9];
    let mut count = 0;
    for id in 0..9 {
        let pair = [id % 3, id / 3];
        if (0..2).all(|s| match pair[s] {
            0 => choices[s].old.is_none() || choices[s].cancel_ns.is_some(),
            1 => choices[s].old.is_some(),
            _ => choices[s].new.is_some(),
        }) {
            active[count] = (id, pair[0], pair[1]);
            count += 1;
            scores[id] = Some(0.);
        }
    }
    let active = &active[..count];
    let base = exposure(initial, [[0; 2]; 2], rates);
    let mut weight = 0.;
    for (i, spell) in tape.spells().enumerate() {
        let p = &spell[0];
        let movement = (p.jump_twice as f64 + p.continuation_twice as f64) * 0.5;
        let mut prints = [0, 1, 2, 3].map(|j| {
            let s = j / 2;
            let c = &choices[s];
            let leg = if j % 2 == 0 { &c.new } else { &c.old };
            leg.as_ref()
                .and_then(|l| {
                    spell
                        .binary_search_by_key(&(s, l.distance), |r| (r.side, r.distance))
                        .ok()
                })
                .map_or(&[][..], |k| spell[k].prints.as_slice())
        });
        weight += p.weight;
        // Identical inventory and mark on every action. Retain the
        // denominator without evaluating a tail that cancels exactly.
        if prints.iter().all(|x| x.is_empty()) {
            continue;
        }
        let mut track = [Track::default(); 2];
        let mut area = [0.; 9];
        let mut at = 0;
        let mut state = [[Outcome::default(); 3]; 2];
        let mut accrue = |dt: u64, before: &[[Outcome; 3]; 2], after: &[[Outcome; 3]; 2]| {
            if dt == 0 {
                return Some(());
            }
            for &(id, b, a) in active {
                let limits = [
                    [before[0][b].fill[0], after[0][b].fill[1]],
                    [before[1][a].fill[0], after[1][a].fill[1]],
                ];
                let mut risk=exposure(initial,limits,rates);
                // Condition on the same rank at both ends of a print.
                // The peer must have a known fill. Within the millisecond
                // take the worse reachable exposure for each atom.
                for (s,action) in [b,a].into_iter().enumerate() {
                    let peer=limits[1-s];
                    if limits[s][0]==limits[s][1] || peer[0]!=peer[1] { continue; }
                    let Some(volume)=after[s][action].service else {continue};
                    let leg=choices[s].old.as_ref()?;
                    let v0=before[s][action].service.map_or(0,|v|v[0]);
                    risk=leg.rank_interval([v0,volume[1]], |pair| {
                        let mut f=limits;
                        f[s]=pair;
                        Some(exposure(initial,f,rates))
                    })?;
                }
                area[id] += dt as f64 * 1e-3 * (risk - base);
            }
            Some(())
        };
        while let Some(ms) = prints.iter().filter_map(|r| r.first().map(|x| x.0)).min() {
            if at != 0 {
                accrue(ms.checked_sub(at)?, &state, &state)?;
            }
            let prev = state;
            for (j, row) in prints.iter_mut().enumerate() {
                while let Some(&(_, v)) = row.first().filter(|x| x.0 == ms) {
                    track[j / 2].update(&choices[j / 2], j % 2, ms, p.duration_ms, v)?;
                    *row = &row[1..];
                    let c = &choices[j / 2];
                    let t = &track[j / 2];
                    let full = if j % 2 == 0 {
                        c.new.as_ref().is_some_and(|l| t.new.fill[0] == l.lots)
                    } else {
                        c.old.as_ref().is_some_and(|l| {
                            t.old.fill[0] == l.lots
                                && c.new.as_ref().is_none_or(|n| {
                                    n.distance != l.distance || t.old.volume[1] >= n.lots
                                })
                        })
                    };
                    if full {
                        *row = &[];
                        break;
                    }
                }
            }
            state = [0, 1].map(|s| track[s].outcomes(&choices[s], [movement, -movement][s]));
            let dt = u64::from(ms < p.duration_ms);
            accrue(dt, &prev, &state)?;
            at = ms.checked_add(dt)?;
        }
        accrue(
            p.duration_ms
                .checked_sub(at)?
                .checked_add(p.continuation_ms)?,
            &state,
            &state,
        )?;
        // At most two endpoints and one cash kink per action and one unchanged inventory.
        let mut cache = [(0i64, Exit::default()); 3 * 9 + 1];
        let mut used = 0;
        let mut tail = |q: i64| {
            if q == 0 {
                return Some(Exit::default());
            }
            if let Some(x) = cache[..used].iter().find(|x| x.0 == q) {
                return Some(x.1);
            }
            let cost = tape.exposure(i, q)?;
            if cost.residual < 0 || cost.residual > q.checked_abs()? {
                return None;
            }
            debug_assert!(cost.residual!=0 || cost.observed_ns!=0 || cost.area==0.);
            cache[used] = (q, cost);
            used += 1;
            Some(cost)
        };
        let prior = tail(initial)?;
        for &(id, b, a) in active {
            let bid = state[0][b];
            let ask = state[1][a];
            let lo = initial.checked_add(bid.fill[0] - ask.fill[1])?;
            let hi = initial.checked_add(bid.fill[1] - ask.fill[0])?;
            let cash=JointCash {legs:[bid,ask],initial};
            if lo == initial && hi == initial {
                *scores[id].as_mut()? += p.weight * (cash.at(initial) - area[id]);
                continue;
            }
            // With one uncertain resting rank and a known opposite fill,
            // the marginal posterior identifies the full terminal law.
            // Multiple unresolved legs still require joint bounds.
            let exact = [b,a].into_iter().enumerate().find(|&(s,action)| {
                let peer = cash.legs[1-s].fill;
                action == 1 && lo < hi && peer[0] == peer[1]
                    && track[s].old.volume[0] == track[s].old.volume[1]
                    && choices[s].old.as_ref().is_some_and(|l| !l.unsettled)
            });
            if let Some((s,_)) = exact {
                let leg = choices[s].old.as_ref()?;
                let peer = cash.legs[1-s].fill[0];
                let joint = leg.posterior_value(track[s].old.volume[0], |fill| {
                    let delta = if s == 0 {fill-peer} else {peer-fill};
                    let q = initial.checked_add(delta)?;
                    Some(cash.at(q) + tape.exposure(i,q)?.net(q,rates))
                })?;
                *scores[id].as_mut()? += p.weight * (joint-area[id]-prior.net(initial,rates));
                continue;
            }
            let left = tail(lo)?;
            let right = if lo == hi { left } else { tail(hi)? };
            let mut joint=tape.least_net(i,lo,hi,rates,[left,right],|q|cash.at(q))?;
            let kink=cash.kink()?;
            if lo<kink && kink<hi && kink!=0 {
                let e=tail(kink)?;
                joint=joint.min(cash.at(kink)+e.net(kink,rates));
            }
            let net=joint-area[id]-prior.net(initial,rates);
            *scores[id].as_mut()? += p.weight * net;
        }
    }
    if !weight.is_finite() || weight <= 0. {
        return None;
    }
    for v in scores.iter_mut().flatten() {
        *v /= weight;
        if !v.is_finite() {
            return None;
        }
    }
    Some(scores)
}

#[cfg(test)]
mod tests {
    use super::super::{Branch, exit::Tape};
    use super::*;
    fn path(side: usize, t: u64, lots: i64) -> ServicePath {
        ServicePath {
            side,
            sizes: Vec::new(),
            start_ms: 100,
            best: [100, 101],
            shown: Some([2, 2]),
            distance: 0,
            duration_ms: 10,
            continuation_ms: 20,
            prints: vec![(t, lots)],
            jump_twice: 2,
            continuation_twice: -2,
            weight: 1.,
        }
    }
    fn new(n: i64) -> Choices {
        Choices {
            old: None,
            new: Passage::linear(0., 1., 0, 100_000_000).leg(0, n, 1.),
            cancel_ns: None,
        }
    }
    fn score(paths: &[ServicePath], legs: [Choices; 2], q: i64, rate: f64) -> Scores {
        let t = Tape::new(paths, [Some(0); 2], 3, 1_000_000_000).unwrap();
        values(&t, legs, q, [rate; 2]).unwrap()
    }
    #[test]
    fn only_same_spell_can_offset_and_replenishment_is_not_assumed() {
        let a = path(0, 1, 50);
        let mut b = path(1, 3, 50);
        let v = score(&[a.clone(), b.clone()], [new(3), new(3)], 0, 2.);
        assert!((v[8].unwrap() - 5.973).abs() < 1e-10);
        b.start_ms = 110;
        let mut empty = b.clone();
        empty.side = 0;
        empty.prints.clear();
        let v = score(&[a, empty, b], [new(3), new(3)], 0, 2.);
        assert!(v[8].unwrap() < 0.);
    }
    #[test]
    fn tied_prints_charge_intramillisecond_risk_and_terminal_print_is_ambiguous() {
        let v = score(&[path(0, 2, 1), path(1, 2, 1)], [new(1), new(1)], 0, 2.);
        assert!((v[8].unwrap() - 1.999).abs() < 1e-12);
        assert!((v[2].unwrap() + 0.028).abs() < 1e-12);
        let v = score(&[path(0, 10, 1)], [new(1), new(1)], 0, 2.);
        // Empty: zero cash and zero tail. Filled: +1 cash, -1 tail.
        // Charging -1 without the corresponding cash is impossible.
        // The ambiguous 20 ms pre-tail risk envelope is still charged.
        assert!((v[2].unwrap() + 0.020).abs() < 1e-12);
        let v = score(&[path(0,10,1)], [new(1),new(1)], 0,4.);
        assert!((v[2].unwrap()+1.040).abs()<1e-12);
    }
    #[test]
    fn partial_exit_charges_only_residual_change_against_same_initial_inventory() {
        let mut empty = path(0, 1, 1);
        empty.prints.clear();
        let v = score(&[empty, path(1, 1, 50)], [new(3), new(3)], 10, 2.);
        assert_eq!(v[0], Some(0.));
        assert!((v[6].unwrap() - (3. + 51. * 1.028)).abs() < 1e-10);
    }
    #[test]
    fn no_print_spells_contribute_time_without_invented_service() {
        let mut empty = path(0, 1, 1);
        empty.start_ms = 110;
        empty.prints.clear();
        assert_eq!(
            score(&[path(0, 1, 1), empty], [new(1), new(1)], 0, 0.)[2],
            Some(0.5)
        );
        assert!(Tape::new(&[], [None; 2], 1, 1).is_none());
    }
    #[test]
    fn interior_service_knot_beats_both_size_endpoints() {
        let mut good = path(0, 1, 3);
        good.continuation_twice = 2;
        let mut bad = path(0, 1, 7);
        bad.start_ms = 200;
        bad.continuation_twice = -6;
        let paths = [good, bad];
        let value = |n| score(&paths, [new(n), new(1)], 0, 0.)[2].unwrap();
        assert!(value(3) > value(1) && value(3) > value(7));
    }

    #[test]
    fn rank_risk_matches_weighted_complete_paths() {
        let value = |atoms: &[(f64,f64)]| {
            let branches=atoms.iter().map(|&(ahead,probability)|Branch {
                ahead, probability, delay_ns:0, consumed:0.,
            }).collect();
            let mut c=new(3);
            c.old=Passage::new(vec![(0,0.),(100_000_000,3.)],branches,Some(3))
                .unwrap().leg(0,3,1.);
            let mut p=path(0,1,1);
            p.prints.push((4,2));
            score(&[p], [c,new(1)], -1, 2.)[1].unwrap()
        };
        let expected=(value(&[(0.,1.)])+value(&[(1.,1.)])+value(&[(5.,1.)]))/3.;
        assert!((value(&[(0.,1./3.),(1.,1./3.),(5.,1./3.)])-expected).abs()<1e-12);
    }
    #[test]
    fn posterior_is_integrated_before_truncation_and_cancellation_keeps_live_prefix() {
        let rank = |a| Branch {
            probability: 0.5,
            delay_ns: 0,
            ahead: a,
            consumed: 0.,
        };
        let old = Passage::new(
            vec![(0, 0.), (100_000_000, 2.)],
            vec![rank(10.), rank(0.)],
            Some(3),
        )
        .unwrap();
        let mut c = new(3);
        c.old = old.leg(0, 3, -1.);
        c.cancel_ns = Some(2_000_000);
        let v = score(&[path(0, 1, 5)], [c, new(1)], 0, 0.);
        assert_eq!(v[1], Some(-1.5));
        assert_eq!(v[0], Some(-3.));
        assert_eq!(v[2], Some(3.));
    }
    #[test]
    fn marginal_exit_risk_cannot_use_the_mean_position() {
        let atoms = [0.,1.,5.,9.].map(|ahead| Branch {
            ahead, probability: 0.25, delay_ns: 0, consumed: 0.,
        });
        let leg = Passage::new(vec![(0,0.),(100_000_000,3.)],atoms.to_vec(),Some(3))
            .unwrap().leg(0,3,1.).unwrap();
        // Service 3 yields [3,2,0,0]. Starting short one lot.
        assert_eq!(leg.posterior_value(3, |n| Some(((n-1)*(n-1)) as f64)),Some(1.75));
        assert_eq!(leg.posterior_value(0, |n| Some(n as f64)),Some(0.));
        assert_eq!(leg.posterior_value(12, |n| Some(n as f64)),Some(3.));
    }
    #[test]
    fn unsealed_depth_does_not_certify_profitable_fifo_service() {
        let mut old = Passage::linear(1., 1., 0, 100_000_000);
        old.remaining = Some(3);
        let mut c = new(3);
        let mut leg = old.leg(0, 3, 1.).unwrap();
        assert_eq!(leg.mean_fill(3), Some(2.));
        leg.pending_rank(4).unwrap();
        c.old = Some(leg);
        let v = score(&[path(0, 1, 3)], [c, new(1)], 0, 0.);
        assert_eq!(v[1], Some(0.));
    }

    #[test]
    fn amend_cannot_double_spend_a_tied_print() {
        let mut c = new(3);
        let mut old = Passage::linear(0., 1., 0, 100_000_000);
        old.remaining = Some(3);
        c.old = old.leg(0, 3, -1.);
        c.cancel_ns = Some(2_000_000);
        c.new = Passage::linear(0., 1., 1_000_000, 100_000_000).leg(0, 3, 1.);
        let small = score(
            &[path(0, 1, 1)],
            [
                Choices {
                    old: c.old.clone(),
                    new: c.new.clone(),
                    cancel_ns: c.cancel_ns,
                },
                new(1),
            ],
            0,
            0.,
        );
        assert_eq!(small[2], Some(-1.));
        let v = score(&[path(0, 1, 50)], [c, new(1)], 0, 0.);
        assert_eq!(v[2], Some(-3.));
    }
    #[test]
    fn delayed_entry_never_borrows_pre_entry_or_censored_service() {
        let mut c = new(9);
        c.new = Passage::linear(2., 3., 2_000_000, 10_000_000).leg(0, 9, 1.);
        let mut p = path(0, 1, 30);
        p.prints.extend([(2, 4), (3, 3)]);
        assert_eq!(score(&[p], [c, new(9)], 0, 0.)[2], Some(1.));
        let q = Passage::new(
            vec![(0, 0.), (1_000_000, 1.)],
            vec![Branch {
                probability: 1.,
                delay_ns: 1_000_000,
                ahead: 0.,
                consumed: 0.,
            }],
            None,
        )
        .unwrap();
        assert!(q.leg(0, 1, 1.).is_none());
    }
    #[test]
    fn cumulative_marks_can_clear_a_large_queue_once() {
        let mut c = new(100);
        c.new = Passage::linear(100., 1., 0, 10_000_000).leg(0, 100, 1.);
        let mut p = path(0, 1, 30);
        p.prints.extend([(2, 30), (3, 30), (4, 30)]);
        assert_eq!(score(&[p], [c, new(1)], 0, 0.)[2], Some(20.));
    }
    #[test]
    fn dense_joint_book_keeps_all_nine_actions_finite() {
        let mut paths = Vec::new();
        for j in 0..10_000u64 {
            for s in 0..2 {
                let mut p = path(s, 3, 12);
                let offset = (j % 2) as i64;
                p.best = [100 + offset, 101 + offset];
                p.jump_twice = 2 - 4 * offset;
                p.continuation_twice = -p.jump_twice;
                p.start_ms += j * 10;
                p.continuation_ms = 10;
                p.prints.extend([(4, 2), (7, 3), (10, 7)]);
                paths.push(p);
            }
        }
        let choices = [0, 1].map(|_| {
            let mut old = Passage::linear(2., 1., 0, 100_000_000);
            old.remaining = Some(5);
            Choices {
                old: old.leg(0, 5, 1.),
                new: new(4).new,
                cancel_ns: Some(4_000_000),
            }
        });
        let start = std::time::Instant::now();
        let tape = Tape::new(&paths, [Some(2_000_000); 2], 3, 1_000_000_000).unwrap();
        let built = start.elapsed();
        let start = std::time::Instant::now();
        let table = values(&tape, choices, 10, [0.01; 2]).unwrap();
        let elapsed = start.elapsed();
        assert!(table.into_iter().all(|v| v.is_some_and(f64::is_finite)));
        eprintln!(
            "joint fixture 10000 spells, 80000 prints, nine actions: index={built:?} evaluate={elapsed:?}"
        );
    }

    #[test]
    fn terminal_gap_does_not_transfer_a_replacement_queue() {
        let mut paths = Vec::new();
        for j in 0..4 {
            let mut p = path(0, 5, 20);
            p.start_ms += 10 * j;
            p.best = [100 + j as i64, 101 + j as i64];
            p.continuation_ms = 10;
            p.continuation_twice = 2;
            paths.push(p);
        }
        let run = |rows: &[ServicePath]| {
            Tape::new(rows, [Some(0); 2], 3, 40_000_000)
                .unwrap()
                .exposure(0, -5)
                .unwrap()
        };
        let result = run(&paths);
        assert_eq!(result.residual, 0);
        assert_eq!(result.gain(), 0.5);
        paths[3].start_ms += 1;
        let cut = run(&paths);
        assert_eq!(cut.residual, 2);
        assert_eq!(cut.gain(), -0.5);
        assert!(cut.area > result.area);
    }

    #[test]
    fn own_price_survives_peer_moves_and_restarts_only_once() {
        let mut rows = Vec::new();
        for j in 0..5 {
            let mut p = path(0, 6, 2);
            p.best = [100, 101 + j];
            p.start_ms += j as u64 * 10;
            p.continuation_ms = 10;
            p.jump_twice = 1;
            p.continuation_twice = 1;
            rows.push(p);
        }
        let check = |rows: &[ServicePath], delay, cap, ns| {
            Tape::new(rows, [Some(delay); 2], cap, ns)
                .unwrap()
                .exposure(0, -5)
                .unwrap()
                .residual
        };
        // Six lots behind two, not three independent empty fills.
        assert_eq!(check(&rows, 0, 10, 30_000_000), 1);
        assert_eq!(check(&rows, 0, 3, 30_000_000), 2);
        assert_eq!(check(&rows, 0, 10, 29_000_000), 5);
        rows[2].sizes = vec![(1, [5, 2]), (2, [1, 2]), (2, [2, 2])];
        assert_eq!(check(&rows, 2_000_000, 10, 30_000_000), 4);
        assert_eq!(check(&rows, 3_000_000, 10, 30_000_000), 1);
        assert_eq!(check(&rows, 6_000_000, 10, 30_000_000), 3);
    }

    #[test]
    fn multigeneration_net_minimum_matches_all_integer_inventories() {
        let mut paths = Vec::new();
        let prices = [100, 101, 110, 95, 111, 112];
        for j in 0..4 {
            let mut p = path(1, 2, 3);
            p.start_ms += 10 * j as u64;
            p.best = [prices[j], prices[j] + 1];
            p.jump_twice = 2 * (prices[j + 1] - prices[j]);
            p.continuation_twice = 2 * (prices[j + 2] - prices[j + 1]);
            p.continuation_ms = 10;
            paths.push(p);
        }
        // From 110.5, a first sale at 111 earns 0.5 then 96 loses 14.5.
        let tape = Tape::new(&paths, [Some(0); 2], 3, 100_000_000).unwrap();
        for lo in -3..=3 {
            for hi in lo..=3 {
                let net = |q| tape.exposure(0,q).unwrap();
                let actual = tape
                    .least_net(0, lo, hi, [1.; 2], [net(lo), net(hi)], |_|0.)
                    .unwrap();
                let expected = (lo..=hi)
                    .map(|q| {
                        let x = net(q);
                        x.gain() - x.area*0.5
                    })
                    .fold(f64::INFINITY, f64::min);
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn accelerated_multigeneration_matches_direct_integration_on_all_suffixes() {
        let mut paths = Vec::new();
        for j in 0..37 {
            let mut p = path(0, 1, 100);
            p.best = [100 + j, 101 + j];
            p.start_ms = 100 + j as u64 * 10;
            p.continuation_ms = 10;
            p.continuation_twice = 2;
            p.prints.extend([(3, 2 + j % 6), (10, 999)]);
            if j == 17 {
                p.shown = None;
            }
            paths.push(p);
        }
        let tape = Tape::new(&paths, [Some(2_000_000); 2], 3, 97_500_000).unwrap();
        for i in 0..paths.len() {
            for n in 1..=28 {
                let mut remaining = n;
                let mut area = 0.;
                let mut ms = 97.5;
                let mut direct = 0.;
                let mut mark = 0.;
                let mut previous = 0;
                for j in i..paths.len() {
                    if remaining==0 || paths[j].shown.is_none() {
                        break;
                    }
                    if j < i + 2 {
                        continue;
                    }
                    if ms < 10. {
                        break;
                    }
                    area += 10. * (remaining * remaining) as f64;
                    ms -= 10.;
                    let z = (j as i64 % 6).min(3).min(remaining);
                    let edge = 0.5 - (j - i - 2) as f64;
                    if z > 0 {
                        previous = n - remaining;
                    }
                    direct += z as f64 * edge;
                    remaining -= z;
                    mark = -((j - i - 1) as f64);
                }
                area += ms * (remaining * remaining) as f64;
                let atom=tape.exposure(i,-n).unwrap();
                let Exit {area:cost,residual,previous_knot,..}=atom;
                let gain=atom.gain();
                assert_eq!(atom.proceeds_twice as f64*0.5,direct);
                assert_eq!(atom.observed_ns,((97.5-ms)*1e6) as u64);
                if remaining > 0 {
                    previous = n - remaining;
                }
                assert_eq!(gain, direct + mark * remaining as f64);
                assert_eq!(previous_knot, previous);
                assert_eq!(residual, remaining);
                assert!((cost - area * 1e-3).abs() < 1e-10);
                assert_eq!(tape.exposure(i, n).unwrap().residual, n);
            }
        }
    }
}

#[test]
fn joint_cash_keeps_both_leg_quantities_consistent_with_inventory() {
    for b in [-3.,0.,2.] {
        for a in [-2.,0.,4.] {
            for initial in -3..=3 {
                let cash=JointCash{initial,legs:[
                    Outcome{service:None,fill:[1,5],intercept:0.,slope:b},
                    Outcome{service:None,fill:[2,4],intercept:0.,slope:a},
                ]};
                for q in initial-3..=initial+3 {
                    let mut expected=f64::INFINITY;
                    for x in 1..=5 {
                        for y in 2..=4 {
                            if initial+x-y==q {expected=expected.min(b*x as f64+a*y as f64);}
                        }
                    }
                    assert_eq!(cash.at(q),expected);
                }
            }
        }
    }
}
