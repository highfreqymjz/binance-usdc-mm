//! Joint order actions on completed public price spells.
//! Bounds over entry timing and queue support require no independence
//! between the two links. No service is carried from a retiring queue to its successor.
use super::{Branch, OrderBelief, exit::Exit};
#[cfg(test)]
use super::Passage;
#[cfg(test)]
use crate::control::model::ServicePath;
use std::cmp::Ordering;
use crate::control::lifecycle::{Attribution, JointMoments};

#[derive(Clone)]
pub(in crate::control) struct Leg {
    distance: i64,
    lots: i64,
    edge: f64,
    delay: [u64; 2],
    ahead: [i64; 2],
    unsettled: bool,
    // Inside the external spread. Any fill is possible at any time.
    unserved: bool,
    ranks: Option<std::sync::Arc<[(i64, f64, f64)]>>,
}

impl Leg {
    pub(in crate::control) fn resting(
        order: &OrderBelief, end_ns: u64, distance: usize, lots: i64, edge: f64,
    ) -> Option<Self> {
        let ranks = super::normalized(super::resting_ranks(order)?)?;
        Self::queued(&ranks, Some(order.remaining_lots), end_ns, distance, lots, edge)
    }

    // The queue at each arrival is external. Only the delay law and the
    // recorded paths are needed, never a fitted release curve.
    pub(in crate::control) fn planned(
        delays: &[(f64, f64)], end_ns: u64, ahead: impl Fn(u64) -> Option<f64>,
        distance: usize, lots: i64, edge: f64,
    ) -> Option<Self> {
        let entries = delays.iter().map(|&(seconds, probability)| {
            let delay_ns = super::arrival(seconds, end_ns)?;
            Some(Branch { probability, delay_ns, ahead: ahead(delay_ns)?, consumed: 0. })
        }).collect::<Option<Vec<_>>>()?;
        Self::queued(&super::normalized(entries)?, None, end_ns, distance, lots, edge)
    }

    // An own order inside the external spread. Touch volume does not
    // identify its service, so it has no value of its own and the peer is
    // valued against every fill of it.
    pub(in crate::control) fn unserved(lots: i64) -> Option<Self> {
        (lots > 0).then_some(Self {
            distance: 0, lots, edge: 0., delay: [0; 2], ahead: [0; 2],
            unsettled: true, unserved: true, ranks: None,
        })
    }

    fn queued(
        branches: &[Branch], remaining: Option<i64>, end_ns: u64,
        distance: usize, lots: i64, edge: f64,
    ) -> Option<Self> {
        if lots <= 0 || !edge.is_finite() || remaining.is_some_and(|n| lots > n) {
            return None;
        }
        let mut delay = [u64::MAX, 0];
        let mut ahead = [i64::MAX, 0];
        for b in branches {
            let a = b.ahead.ceil() as i64;
            delay[0] = delay[0].min(b.delay_ns);
            delay[1] = delay[1].max(b.delay_ns);
            ahead[0] = ahead[0].min(a);
            ahead[1] = ahead[1].max(a);
        }
        // The terminal delay atom may be right-censored.
        if delay[0] >= end_ns {
            return None;
        }
        if delay[1] >= end_ns {
            delay[1] = u64::MAX;
        }
        Some(Self {
            distance: distance.try_into().ok()?,
            lots,
            edge,
            delay,
            ahead,
            unsettled: false,
            unserved: false,
            ranks: remaining.map(|_| {
                let mut mass = 0.;
                let mut moment = 0.;
                // The posterior may arrive in joint (U,A) order. Prefix
                // queries require monotone rank, independent of atom order.
                let mut atoms = branches.iter().collect::<Vec<_>>();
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

#[cfg(test)]
impl Passage {
    pub(in crate::control) fn leg(&self, distance: usize, lots: i64, edge: f64) -> Option<Leg> {
        Leg::queued(&self.branches, self.remaining, self.knots.last()?.0, distance, lots, edge)
    }
}

// Volume that reached one order's price or passed behind it. A print
// behind proves the queue ahead exhausted, so the queue took no more than
// the volume at our own price before the first such print.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Service {
    volume: i64,
    queue: i64,
}

impl Default for Service {
    fn default() -> Self {
        Self { volume: 0, queue: i64::MAX }
    }
}

impl Service {
    fn fill(self, ahead: i64, lots: i64) -> i64 {
        (self.volume - ahead.min(self.queue)).clamp(0, lots)
    }
}

// Side prints of one spell as (millisecond, distance, lots).
type Print = (u64, i64, i64);

#[derive(Default, Clone, Copy)]
struct Flow {
    service: [Service; 2],
    fill: [i64; 2],
}

impl Flow {
    // All prints of one millisecond. Their order across prices is unknown.
    // The least service takes our own price first, the most the deeper one.
    fn observe(&mut self, leg: &Leg, ms: u64, duration: u64, prints: &[Print]) -> Option<()> {
        let sum = |order| prints.iter().filter(|x| x.1.cmp(&leg.distance) == order)
            .try_fold(0i64, |a, x| a.checked_add(x.2));
        let (own, through) = (sum(Ordering::Equal)?, sum(Ordering::Greater)?);
        for (k, ok) in super::reached(leg.delay, ms, duration)?.into_iter().enumerate() {
            if !ok { continue; }
            let x = &mut self.service[k];
            let after = x.volume.checked_add(own)?;
            if through > 0 {
                x.queue = x.queue.min([after, x.volume][k]);
            }
            x.volume = after.checked_add(through)?;
        }
        self.fill = [0, 1].map(|k| self.service[k].fill(leg.ahead[1 - k], leg.lots));
        Some(())
    }
}

// Added risk over the same inventory without these fills, at the worse end
// of the starting range. Each fill's increment is monotone in that start.
fn added_risk([lo, hi]: [i64; 2], fills: [[i64; 2]; 2], rates: [f64; 2]) -> f64 {
    let at = |q| exposure(q, fills, rates) - exposure(q, [[0; 2]; 2], rates);
    if lo == hi { at(lo) } else { at(lo).max(at(hi)) }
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
    fn posterior_value(&self, service: Service, mut value: impl FnMut(i64) -> Option<f64>) -> Option<f64> {
        self.rank_interval([service;2], |fills|value(fills[0]))
    }

    fn rank_interval(&self, service: [Service;2], mut value: impl FnMut([i64;2])->Option<f64>) -> Option<f64> {
        if service[0].volume>service[1].volume {return None;}
        let fills = |ahead| service.map(|x|x.fill(ahead,self.lots));
        let ranks = self.ranks.as_ref()?;
        // Beyond this rank neither bound depends on the queue any more.
        let last = service.map(|x|x.volume.min(x.queue)).into_iter().max()?;
        let full = ranks.partition_point(|r| fills(r.0)[0] == self.lots);
        let end = ranks.partition_point(|r| r.0 < last).max(full);
        let mut mass = if full == 0 { 0. } else { ranks[full-1].1 };
        let mut sum = if mass > 0. { mass * value([self.lots;2])? } else { 0. };
        for &(ahead, cumulative, _) in &ranks[full..end] {
            sum += (cumulative - mass) * value(fills(ahead))?;
            mass = cumulative;
        }
        let total = ranks.last()?.1;
        if total > mass { sum += (total-mass) * value(fills(last))?; }
        Some(sum / total)
    }

    fn mean_fill(&self, service: Service) -> Option<f64> {
        let ranks = self.ranks.as_ref()?;
        let total = ranks.last()?.1;
        // E[(x-min(A,queue))+]. Ranks past a cleared queue share one value.
        let positive = |x: i64| {
            let k = ranks.partition_point(|a| a.0 < x.min(service.queue));
            let (p, m) = if k == 0 { (0., 0.) } else { (ranks[k - 1].1, ranks[k - 1].2) };
            x as f64 * p - m + (total - p) * x.saturating_sub(service.queue).max(0) as f64
        };
        let v = service.volume;
        Some((positive(v) - positive(v - self.lots)).clamp(0., self.lots as f64))
    }
}

#[derive(Default, Clone, Copy)]
struct Outcome {
    // Observable service interval before rank truncation for a resting leg.
    service: Option<[Service;2]>,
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
    // Volume that can serve either generation, each print counted once.
    shared: i64,
}

pub(in crate::control) struct Choices {
    pub old: Option<Leg>,
    pub new: Option<Leg>,
    pub cancel_ns: Option<u64>,
}

impl Choices {
    // Generations whose service is read from the paths.
    fn served(&self) -> [Option<&Leg>; 2] {
        [&self.old, &self.new].map(|l| l.as_ref().filter(|l| !l.unserved))
    }

    fn nearest(&self) -> Option<i64> {
        self.served().into_iter().flatten().map(|l| l.distance).min()
    }

    // Most lots this action may fill without identified service. An
    // amendment to such a price includes what its old generation fills.
    fn unidentified(&self, action: usize) -> i64 {
        let lots = |l: &Option<Leg>| l.as_ref().map_or(0, |l| l.lots);
        if action == 2 && self.new.as_ref().is_some_and(|l| l.unserved) {
            lots(&self.old).max(lots(&self.new))
        } else if self.old.as_ref().is_some_and(|l| l.unserved) {
            lots(&self.old)
        } else {
            0
        }
    }
}

impl Track {
    // Every print of this side in one millisecond.
    fn update(&mut self, c: &Choices, ms: u64, duration: u64, prints: &[Print]) -> Option<()> {
        let before = |d: u64| ms.saturating_mul(1_000_000) <= d;
        let [old, new] = c.served();
        if let Some(l) = old {
            self.old.observe(l, ms, duration, prints)?;
            for (j, until) in [c.cancel_ns, new.map(|x| x.delay[1])]
                .into_iter()
                .enumerate()
            {
                if until.is_some_and(before) {
                    self.retiring[j] = self.old.fill[1];
                }
            }
        }
        if let Some(l) = new {
            self.new.observe(l, ms, duration, prints)?;
        }
        if let (Some(old), Some(new)) = (old, new) {
            let entered = super::reached(new.delay, ms, duration)?[1];
            for &(_, d, v) in prints {
                if (before(new.delay[1]) && d >= old.distance) || (entered && d >= new.distance) {
                    self.shared = self.shared.checked_add(v)?;
                }
            }
        }
        Some(())
    }

    // Both generations saturate for certain. No later print moves a bound.
    fn full(&self, c: &Choices) -> bool {
        c.served().into_iter().zip([&self.old, &self.new])
            .all(|(l, f)| l.is_none_or(|l| f.fill[0] == l.lots))
    }

    fn outcomes(&self, c: &Choices, move_signed: f64) -> [Outcome; 3] {
        let mut out = [Outcome::default(); 3];
        let [old, new] = c.served();
        let old_edge = old.map_or(0., |l| l.edge + move_signed);
        if let Some(l) = old {
            out[0] = Outcome {
                service: None,
                fill: [0, self.retiring[0]],
                intercept: 0., slope: old_edge,
            };
            let k = usize::from(old_edge < 0.);
            let expected = if l.unsettled {
                self.old.fill[k] as f64
            } else {
                l.mean_fill(self.old.service[k]).expect("resting posterior")
            };
            out[1] = Outcome {
                service: (!l.unsettled).then_some(self.old.service),
                fill: self.old.fill,
                intercept: if l.unsettled {0.} else {expected * old_edge},
                slope: if l.unsettled {old_edge} else {0.},
            };
        }
        if let Some(l) = new {
            let edge = l.edge + move_signed;
            let [lo, hi] = self.new.fill;
            let retired = self.retiring[1];
            // A partial fill before Modify reduces the new executable
            // remainder. Bound all feasible splits of the signed total.
            let mut total = hi.saturating_add(retired).min(l.lots.max(retired));
            if old.is_some() {
                // One tape. A print reaching both prices belongs to at most
                // one generation even when neither order is saturated.
                total = total.min(self.shared);
            }
            // An unidentified fill of the old generation does the same.
            let min_fill = if retired > 0 || (c.old.is_some() && old.is_none()) { 0 } else { lo };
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
// Merge each side's prints at or behind its orders once per price spell.
// Two generations of an amendment cannot consume the same print twice.
// An order without identified service is common to both sides of every
// comparison. Scores are then relative to that order alone, at the worst
// of all its fill histories. Its empty history is one of them, so a
// positive score is also positive without that order.
#[cfg(test)]
pub(in crate::control) fn values(
    tape: &super::exit::Tape<'_>, choices: [Choices; 2], initial: i64, rates: [f64;2],
) -> Option<Scores> {
    evaluate(tape, choices, initial, rates, None).map(|x| x.0)
}

pub(in crate::control) fn evaluate(
    tape: &super::exit::Tape<'_>,
    choices: [Choices; 2],
    initial: i64,
    rates: [f64; 2],
    displayed: Option<[i64; 2]>,
) -> Option<(Scores, Attribution)> {
    if rates.iter().any(|r| !r.is_finite() || *r < 0.) {
        return None;
    }
    if choices
        .iter()
        .any(|c| c.old.as_ref().is_some_and(|l| l.ranks.is_none() && !l.unserved))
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
    // Report the complete proposed pair before projection. Never mix cuts
    // or pair ranks from independently averaged marginals.
    let &(action_index, bid_action, ask_action) = active.last()?;
    let mut moments = JointMoments::default();
    let mut opening = (initial == 0 && choices.iter().all(|c| c.old.is_none()
        && c.new.as_ref().is_none_or(|l| !l.unserved))).then(|| super::super::lifecycle::Opening {
        distance: choices.each_ref().map(|c| c.new.as_ref().map(|l| l.distance)),
        ahead: choices.each_ref().map(|c| c.new.as_ref().map(|l| l.ahead)),
        components: [2,6,8].map(|id| scores[id].map(|_| [0.;7])),
        ..Default::default()
    });
    let identified = choices[0].unidentified(bid_action) == 0
        && choices[1].unidentified(ask_action) == 0;
    let mut start = [[initial; 2]; 9];
    for &(id, b, a) in active {
        start[id] = [
            initial.checked_sub(choices[1].unidentified(a))?,
            initial.checked_add(choices[0].unidentified(b))?,
        ];
    }
    let mut nets = Vec::new();
    let mut weight = 0.;
    let nearest = choices.each_ref().map(Choices::nearest);
    let mut prints = [Vec::<Print>::new(), Vec::new()];
    for (i, spell) in tape.spells().enumerate() {
        let p = &spell[0];
        if let Some(o) = &mut opening {
            o.spells += 1;
            for path in spell.iter().filter(|r| !r.prints.is_empty()) {
                o.furthest_print[path.side] = o.furthest_print[path.side].max(Some(path.distance));
            }
        }
        let movement = (p.jump_twice as f64 + p.continuation_twice as f64) * 0.5;
        for s in 0..2 {
            prints[s].clear();
            let Some(d) = nearest[s] else { continue };
            let from = spell.partition_point(|r| (r.side, r.distance) < (s, d));
            let rows = &spell[from..];
            let rows = &rows[..rows.partition_point(|r| r.side == s)];
            for r in rows {
                prints[s].extend(r.prints.iter().map(|&(t, v)| (t, r.distance, v)));
            }
            if rows.len() > 1 {
                prints[s].sort_unstable_by_key(|x| x.0);
            }
        }
        if let Some(o) = &mut opening {
            for s in 0..2 {
                if let (Some(l), Some(last)) = (&choices[s].new, prints[s].last()) {
                    o.reached_price[s] += 1;
                    o.reached_after_arrival[s] += usize::from(super::reached(l.delay,last.0,p.duration_ms)?[1]);
                }
            }
        }
        // One conditional measure for all seven moments, cash, area
        // and both sides of a replacement. Discounting is upstream.
        let mass = p.weight * crate::control::lifecycle::overlap(displayed, p.shown);
        weight += mass;
        // Identical inventory and mark on every action. Retain the
        // denominator without evaluating a tail that cancels exactly.
        if prints.iter().all(|x| x.is_empty()) {
            continue;
        }
        let drift = [movement, -movement];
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
                let mut risk=added_risk(start[id],limits,rates);
                // Condition on the same rank at both ends of a print.
                // The peer must have a known fill. Within the millisecond
                // take the worse reachable exposure for each atom.
                for (s,action) in [b,a].into_iter().enumerate() {
                    let peer=limits[1-s];
                    if limits[s][0]==limits[s][1] || peer[0]!=peer[1] { continue; }
                    let Some(service)=after[s][action].service else {continue};
                    let leg=choices[s].old.as_ref()?;
                    let v0=before[s][action].service.map_or(Service::default(),|v|v[0]);
                    risk=leg.rank_interval([v0,service[1]], |pair| {
                        let mut f=limits;
                        f[s]=pair;
                        Some(added_risk(start[id],f,rates))
                    })?;
                }
                area[id] += dt as f64 * 1e-3 * risk;
            }
            Some(())
        };
        let mut next = [0; 2];
        while let Some(ms) = (0..2).filter_map(|s| prints[s].get(next[s]).map(|x| x.0)).min() {
            if at != 0 {
                accrue(ms.checked_sub(at)?, &state, &state)?;
            }
            let prev = state;
            for s in 0..2 {
                let rest = &prints[s][next[s]..];
                let tied = rest.partition_point(|x| x.0 == ms);
                if tied == 0 { continue; }
                track[s].update(&choices[s], ms, p.duration_ms, &rest[..tied])?;
                next[s] = if track[s].full(&choices[s]) { prints[s].len() } else { next[s] + tied };
            }
            state = [0, 1].map(|s| track[s].outcomes(&choices[s], drift[s]));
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
        if let Some(o) = &mut opening {
            for s in 0..2 { o.possible_fill[s] += usize::from(state[s][2].fill[1] > 0); }
        }
        if identified {
            moments.observe([state[0][bid_action].fill, state[1][ask_action].fill],
                            movement, mass);
        }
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
        let mut origin = None;
        for &(id, b, a) in active {
            let bid = state[0][b];
            let ask = state[1][a];
            let lo = initial.checked_add(bid.fill[0] - ask.fill[1])?;
            let hi = initial.checked_add(bid.fill[1] - ask.fill[0])?;
            let cash=JointCash {legs:[bid,ask],initial};
            let mut record = |q:i64, exit:Exit| {
                let Some(o) = opening.as_mut() else { return };
                let slot = match id { 2=>0,6=>1,8=>2,_=>return };
                let Some(parts) = o.components[slot].as_mut() else {return};
                let rate = 0.5 * rates[usize::from(q<0)];
                let change = movement * q as f64;
                let terms = [cash.at(q)-change, change, -area[id], exit.proceeds_twice as f64 * 0.5,
                    exit.marked_twice as f64 * 0.5, -rate*exit.area, -rate*exit.excess_area];
                for (sum,x) in parts.iter_mut().zip(terms) { *sum += mass*x; }
            };
            if lo == initial && hi == initial {
                record(initial, Exit::default());
                *scores[id].as_mut()? += mass * (cash.at(initial) - area[id]);
                continue;
            }
            // With one uncertain resting rank and a known opposite fill,
            // the marginal posterior identifies the full terminal law.
            // Multiple unresolved legs still require joint bounds.
            let exact = [b,a].into_iter().enumerate().find(|&(s,action)| {
                let peer = cash.legs[1-s].fill;
                action == 1 && lo < hi && peer[0] == peer[1]
                    && track[s].old.service[0] == track[s].old.service[1]
                    && choices[s].old.as_ref().is_some_and(|l| !l.unsettled)
            });
            let [first, last] = start[id];
            if first != last {
                let from = match origin {
                    Some(q) => q,
                    None => {
                        let mut range = [initial; 2];
                        for &(id, b, a) in active.iter().filter(|x| start[x.0] != [initial; 2]) {
                            let [bid, ask] = [state[0][b].fill, state[1][a].fill];
                            range[0] = range[0].min(start[id][0].checked_add((bid[0] - ask[1]).min(0))?);
                            range[1] = range[1].max(start[id][1].checked_add((bid[1] - ask[0]).max(0))?);
                        }
                        tape.nets(i, range, rates, &mut nets)?;
                        origin = Some(range[0]);
                        range[0]
                    }
                };
                let at = |q: i64| nets[(q - from) as usize];
                // Worst start of this terminal change against no change.
                let net = |q: i64| cash.at(q)
                    + (first..=last).map(|x| at(x + q - initial) - at(x)).fold(f64::INFINITY, f64::min);
                let joint = if let Some((s,_)) = exact {
                    let peer = cash.legs[1-s].fill[0];
                    choices[s].old.as_ref()?.posterior_value(track[s].old.service[0], |fill|
                        Some(net(initial + if s == 0 {fill-peer} else {peer-fill})))?
                } else {
                    (lo..=hi).map(net).fold(f64::INFINITY, f64::min)
                };
                *scores[id].as_mut()? += mass * (joint-area[id]);
                continue;
            }
            if let Some((s,_)) = exact {
                let leg = choices[s].old.as_ref()?;
                let peer = cash.legs[1-s].fill[0];
                let joint = leg.posterior_value(track[s].old.service[0], |fill| {
                    let delta = if s == 0 {fill-peer} else {peer-fill};
                    let q = initial.checked_add(delta)?;
                    Some(cash.at(q) + tape.exposure(i,q)?.net(q,rates))
                })?;
                *scores[id].as_mut()? += mass * (joint-area[id]-prior.net(initial,rates));
                continue;
            }
            let left = tail(lo)?;
            let right = if lo == hi { left } else { tail(hi)? };
            let (mut joint, mut at)=tape.least_net(i,lo,hi,rates,[left,right],|q|cash.at(q))?;
            let kink=cash.kink()?;
            if lo<kink && kink<hi && kink!=0 {
                let e=tail(kink)?;
                let v = cash.at(kink)+e.net(kink,rates);
                if v < joint { at = kink; }
                joint=joint.min(v);
            }
            if initial == 0 && choices.iter().all(|c| c.old.is_none()) {
                record(at, tail(at)?);
            }
            let net=joint-area[id]-prior.net(initial,rates);
            *scores[id].as_mut()? += mass * net;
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
    if let Some(o) = &mut opening {
        for x in o.components.iter_mut().flatten().flatten() { *x /= weight; }
    }
    let attribution = Attribution {
        opening,
        action_index,
        moments: if identified { moments.normalize(weight) } else { None },
        survival: tape.survival,
        ..Attribution::default()
    };
    Some((scores, attribution))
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
    fn seven_moments_match_the_priced_pair_including_empty_spells() {
        let mut bid = path(0, 1, 3);
        bid.continuation_twice = 0;
        let mut ask = bid.clone();
        ask.side = 1;
        ask.prints = vec![(2, 1)];
        let mut empty = bid.clone();
        empty.start_ms += 100;
        empty.prints.clear();
        empty.weight = 3.;
        let paths = [bid, ask, empty];
        let tape = Tape::new(&paths, [Some(0); 2], 3, 1_000_000_000).unwrap();
        let (scores, report) =
            evaluate(&tape, [new(3), new(3)], 0, [0.; 2], Some([2, 2])).unwrap();
        assert_eq!(report.action_index, 8);
        for (id,parts) in [2,6,8].into_iter().zip(report.opening.unwrap().components) {
            assert_eq!(scores[id],Some(parts.unwrap().iter().sum()));
        }
        let k = report.moments.unwrap();
        assert_eq!(k.mean, [[0.75; 2], [0.25; 2]]);
        assert_eq!(k.second, [[2.25; 2], [0.25; 2]]);
        assert_eq!(k.price_cross, k.mean);
        assert_eq!(k.paired, [0.75; 2]);
        let gross = k.mean[0][0] + k.mean[1][0] + k.price_cross[0][0] - k.price_cross[1][0];
        assert_eq!(scores[8], Some(gross));
    }

    #[test]
    fn first_lot_time_excludes_arrival_and_requires_strict_penetration() {
        let mut p = path(1, 1, 99);
        // Arrival at 1 ms. Two lots then deplete the queue, the third fills.
        p.prints.extend([(3, 2), (6, 1), (9, 8)]);
        let paths = [p];
        let tape = Tape::new(&paths, [Some(1_000_000); 2], 5, 4_000_000).unwrap();
        let sell = tape.survival[0].unwrap();
        assert!((sell.observed_excess_seconds - 0.002).abs() < 1e-12);
        assert_eq!(sell.censored_fraction, 0.);
        assert_eq!(tape.survival[1].unwrap().censored_fraction, 1.);
    }

    #[test]
    fn tail_uses_only_linked_observed_wait_and_preserves_cash() {
        let paths: Vec<_> = (0..4).map(|j| {
            let mut p = path(1, 2, 3);
            p.best = [100 + j, 101 + j];
            p.start_ms += 10 * j as u64;
            p.continuation_ms = 10;
            p.continuation_twice = 2;
            if j != 2 { p.prints.clear(); }
            p
        }).collect();
        let tape = Tape::new(&paths, [Some(0); 2], 3, 10_000_000).unwrap();
        // Sell-service waiting times 22, 12, 2, 10(censored) ms.
        let long = tape.survival[0].unwrap();
        assert!((long.observed_excess_seconds - 0.007).abs() < 1e-12);
        assert!((long.events_per_second - 2. / 0.014).abs() < 1e-9);
        assert_eq!(long.censored_fraction, 0.);
        assert_eq!(tape.survival[1].unwrap().censored_fraction, 1.);
        let q = tape.exposure(0, 3).unwrap();
        assert_eq!(q.residual, 2);
        assert!((q.area - 0.09).abs() < 1e-12);
        assert!((q.excess_area - 0.028).abs() < 1e-12);
        assert!((q.net(3, [2., 1.]) - (q.gain() - 0.118)).abs() < 1e-12);
        assert_eq!(tape.exposure(0, 1).unwrap().excess_area, 0.);
        let aged = tape.at_age(3, Some(10_000_000));
        assert!((aged.survival[0].unwrap().observed_excess_seconds - 0.002).abs() < 1e-12);
        assert_eq!(aged.exposure(0, 3).unwrap().gain(), q.gain());
        let missing = Tape::new(&paths, [Some(0), None], 3, 10_000_000).unwrap();
        assert!(missing.survival[0].is_none());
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
        let at = |volume| Service { volume, ..Service::default() };
        assert_eq!(leg.posterior_value(at(3), |n| Some(((n-1)*(n-1)) as f64)),Some(1.75));
        assert_eq!(leg.posterior_value(at(0), |n| Some(n as f64)),Some(0.));
        assert_eq!(leg.posterior_value(at(12), |n| Some(n as f64)),Some(3.));
    }
    #[test]
    fn unsealed_depth_does_not_certify_profitable_fifo_service() {
        let mut old = Passage::linear(1., 1., 0, 100_000_000);
        old.remaining = Some(3);
        let mut c = new(3);
        let mut leg = old.leg(0, 3, 1.).unwrap();
        assert_eq!(leg.mean_fill(Service { volume: 3, ..Service::default() }), Some(2.));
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
    // A print of `lots` at `distance`, on the anchor's spell.
    fn at(distance: i64, t: u64, lots: i64) -> ServicePath {
        ServicePath { distance, ..path(0, t, lots) }
    }
    fn queued(ahead: f64, delay: u64, edge: f64) -> Choices {
        Choices { new: Passage::linear(ahead, 1., delay, 100_000_000).leg(0, 3, edge), ..new(1) }
    }
    fn bid(rows: &[ServicePath], ahead: f64, delay: u64, edge: f64) -> f64 {
        score(rows, [queued(ahead, delay, edge), new(1)], 0, 0.)[2].unwrap()
    }
    #[test]
    fn a_print_behind_clears_the_queue_and_then_fills_at_our_price() {
        // Five ahead. Two lots at our price, then two behind it.
        assert_eq!(bid(&[at(0, 1, 2), at(1, 4, 2)], 5., 0, 1.), 2.);
        // Without the deeper print the same four lots stay in the queue.
        assert_eq!(bid(&[at(0, 1, 4)], 5., 0, 1.), 0.);
        // Unknown order in one millisecond bounds the fill by [2,3].
        let tied = [at(0, 4, 2), at(1, 4, 2)];
        assert_eq!((bid(&tied, 5., 0, 1.), bid(&tied, 5., 0, -1.)), (2., -3.));
        // The boundary millisecond and an uncertain entry are only possible.
        for (t, delay) in [(10, 0), (2, 2_000_000)] {
            let rows = [ServicePath { prints: vec![], ..at(0, 1, 1) }, at(1, t, 9)];
            assert_eq!((bid(&rows, 5., delay, 1.), bid(&rows, 5., delay, -1.)), (0., -3.));
        }
        let early = [ServicePath { prints: vec![], ..at(0, 1, 1) }, at(1, 1, 9)];
        assert_eq!(bid(&early, 5., 2_000_000, -1.), 0.);
    }
    #[test]
    fn fill_bounds_are_the_extremes_over_every_order_within_a_millisecond() {
        // Lots filled at our price by one exact sequence of prints.
        fn exact(prints: &[Print], distance: i64, mut ahead: i64, lots: i64) -> i64 {
            let mut filled = 0;
            for &(_, d, v) in prints {
                let left = if d > distance { ahead = 0; v } else if d == distance {
                    let queued = v.min(ahead);
                    ahead -= queued;
                    v - queued
                } else { 0 };
                filled = (filled + left).min(lots);
            }
            filled
        }
        fn orders(done: &[Print], rest: &[Vec<Print>], out: &mut Vec<Vec<Print>>) {
            let Some((ms, later)) = rest.split_first() else { return out.push(done.to_vec()) };
            for i in 0..ms.len() {
                let mut done = done.to_vec();
                let mut ms = ms.clone();
                done.push(ms.remove(i));
                let mut rest = vec![ms];
                if rest[0].is_empty() { rest.clear(); }
                rest.extend_from_slice(later);
                orders(&done, &rest, out);
            }
        }
        let mut seed = 7u64;
        let mut draw = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) % n) as i64
        };
        let mut cleared = 0;
        for _ in 0..3000 {
            let (ahead, lots) = (draw(12), 1 + draw(5));
            let tape: Vec<Vec<Print>> = (1..=3u64)
                .map(|ms| (0..=draw(3)).map(|_| (ms, draw(3), 1 + draw(6))).collect())
                .collect();
            let leg = Passage::linear(ahead as f64, 1., 0, 100_000_000).leg(1, lots, 1.).unwrap();
            let mut flow = Flow::default();
            for ms in &tape { flow.observe(&leg, ms[0].0, 10, ms).unwrap(); }
            let mut all = Vec::new();
            orders(&[], &tape, &mut all);
            let fills = all.iter().map(|x| exact(x, 1, ahead, lots));
            let bounds = [fills.clone().min().unwrap(), fills.max().unwrap()];
            assert_eq!(flow.fill, bounds, "{tape:?} ahead {ahead} lots {lots}");
            cleared += u32::from(tape.iter().flatten().any(|x| x.1 > 1) && bounds[0] > 0);
        }
        assert!(cleared > 100);
    }
    #[test]
    fn a_cleared_queue_keeps_the_rank_posterior_up_to_that_print() {
        let rank = |ahead| Branch { probability: 0.5, delay_ns: 0, ahead, consumed: 0. };
        let old = Passage::new(vec![(0, 0.), (100_000_000, 2.)], vec![rank(10.), rank(0.)], Some(3)).unwrap();
        let mut c = new(3);
        c.old = old.leg(0, 3, -1.);
        // Rank zero is served twice, rank ten only by the deeper lot.
        assert_eq!(score(&[at(0, 1, 1), at(1, 4, 1)], [c, new(1)], 0, 0.)[1], Some(-1.5));
        let leg = old.leg(0, 3, 1.).unwrap();
        let service = Service { volume: 2, queue: 1 };
        assert_eq!(leg.mean_fill(service), Some(1.5));
        assert_eq!(leg.posterior_value(service, |n| Some((n * n) as f64)), Some(2.5));
    }
    #[test]
    fn one_deep_print_cannot_fill_both_generations_of_an_amendment() {
        let mut c = new(5);
        let mut old = Passage::linear(0., 1., 0, 100_000_000);
        old.remaining = Some(3);
        c.old = old.leg(0, 3, -1.);
        c.cancel_ns = Some(1_000_000);
        c.new = Passage::linear(0., 1., 1_000_000, 100_000_000).leg(1, 5, 1.);
        let rows = [ServicePath { prints: vec![], ..at(0, 1, 1) }, at(2, 1, 4)];
        assert_eq!(score(&rows, [c, new(1)], 0, 0.)[2], Some(-4.));
    }
    #[test]
    fn an_unserved_own_order_bounds_every_fill_without_voiding_the_peer() {
        let choice = || Choices { old: Leg::unserved(3), new: None, cancel_ns: Some(1_000_000) };
        let empty = ServicePath { prints: vec![], ..path(0, 1, 1) };
        let v = score(&[empty.clone(), path(1, 3, 50)], [choice(), new(1)], 0, 0.);
        assert_eq!((v[0], v[1], v[2]), (Some(0.), Some(0.), None));
        assert_eq!((v[6], v[7], v[8]), (Some(1.), Some(1.), None));
        // The common exposure of the possible three lots is not the peer's.
        let v = score(&[empty.clone()], [choice(), new(1)], 0, 2.);
        assert_eq!((v[0], v[1], v[7]), (Some(0.), Some(0.), Some(0.)));
        // The peer still pays its own risk at the worst fill, here none.
        let rows = [empty, path(1, 3, 50)];
        let alone = score(&rows, [new(1), new(1)], 0, 2.)[6];
        assert_eq!(score(&rows, [choice(), new(1)], 0, 2.)[7], alone);
    }
    #[test]
    fn unserved_scores_are_no_better_than_any_constant_fill() {
        let mut rows = Vec::new();
        for j in 0..5u64 {
            for s in 0..2 {
                let mut p = path(s, 2 + j % 3, 2);
                p.start_ms += 10 * j;
                p.continuation_ms = 10;
                p.best = [100 + j as i64, 101 + j as i64];
                p.jump_twice = 2;
                p.continuation_twice = 2;
                rows.push(p);
            }
        }
        for rate in [0., 0.5] {
            let v = score(&rows, [Choices { old: Leg::unserved(4), new: None, cancel_ns: None }, new(2)], -1, rate);
            let least = (0..=4).map(|f| score(&rows, [new(1), new(2)], f - 1, rate)[6].unwrap())
                .fold(f64::INFINITY, f64::min);
            assert!(v[7].unwrap() <= least + 1e-9);
            assert_eq!(v[1], Some(0.));
        }
        let t = Tape::new(&rows, [Some(0); 2], 3, 30_000_000).unwrap();
        let mut nets = Vec::new();
        for lo in -9..=9 {
            for hi in lo..=9 {
                t.nets(0, [lo, hi], [0.3, 0.7], &mut nets).unwrap();
                for (q, x) in (lo..=hi).zip(&nets) {
                    assert!((t.exposure(0, q).unwrap().net(q, [0.3, 0.7]) - x).abs() < 1e-9);
                }
            }
        }
    }
    #[test]
    fn an_entry_needs_its_external_queue_but_no_fitted_level() {
        let plan = |depth: Option<f64>| Leg::planned(&[(0.001, 1.)], 10_000_000, |_| depth, 40, 2, 1.);
        let leg = plan(Some(7.)).unwrap();
        assert_eq!((leg.distance, leg.ahead, leg.delay), (40, [7; 2], [1_000_000; 2]));
        assert!(plan(None).is_none());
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
                    .unwrap().0;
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

#[cfg(test)]
pub(in crate::control) fn observed_leg(ahead:i64,distance:usize,lots:i64,edge:f64)->Option<Leg>{
    Leg::queued(&[Branch{probability:1.,delay_ns:0,ahead:ahead as f64,consumed:0.}],Some(lots),5_000_000_000,distance,lots,edge)
}
