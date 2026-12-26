//! Map one common residual distribution to the existing nine joint actions.
//! No second decision tree and no loop indexed by the number of lots.
use super::{
    OrderBelief,
    exit::{Command, Order, Policy, Reports, Slot, value_once},
};
use crate::control::quote::ActionAccount;
use crate::control::{
    inventory::ResourceLimitedWork,
    model::{ResidualLaw, Window},
};
use std::sync::Arc;

pub(in crate::control) type Scores = [Option<f64>; 9];

#[derive(Clone)]
pub(in crate::control) struct Leg {
    price: i64,
    lots: i64,
    delay: [u64; 2],
    ahead: [i64; 2],
    opaque: bool,
    ranks: Option<Arc<[(i64, f64)]>>,
}

impl Leg {
    pub(in crate::control) fn resting(order: &OrderBelief, lots: i64) -> Option<Self> {
        let ranks = super::normalized(super::resting_ranks(order)?)?;
        if lots <= 0 || lots > order.remaining_lots {
            return None;
        }
        let mut atoms: Vec<_> = ranks
            .iter()
            .map(|b| (b.ahead.ceil() as i64, b.probability))
            .collect();
        atoms.sort_unstable_by_key(|x| x.0);
        let ahead = [atoms.first()?.0, atoms.last()?.0];
        Some(Self {
            price: order.price_ticks,
            lots,
            delay: [0; 2],
            ahead,
            opaque: false,
            ranks: Some(atoms.into()),
        })
    }

    pub(in crate::control) fn planned(
        delays: &[(f64, f64)],
        ahead: i64,
        price: i64,
        lots: i64,
    ) -> Option<Self> {
        if lots <= 0 || ahead < 0 || price <= 0 {
            return None;
        }
        let delay = [
            super::arrival(delays.first()?.0, u64::MAX)?,
            super::arrival(delays.last()?.0, u64::MAX)?,
        ];
        Some(Self {
            price,
            lots,
            delay,
            ahead: [ahead; 2],
            opaque: false,
            ranks: None,
        })
    }

    pub(in crate::control) fn unserved(lots: i64) -> Option<Self> {
        (lots > 0).then_some(Self {
            price: 0,
            lots,
            delay: [0; 2],
            ahead: [0; 2],
            opaque: true,
            ranks: None,
        })
    }

    pub(in crate::control) fn pending_rank(&mut self, upper: i64) -> Option<()> {
        if upper < self.ahead[1] {
            return None;
        }
        self.ahead = [0, upper];
        self.ranks = None;
        Some(())
    }

    fn order(&self, shift: i64, ahead: i64) -> Option<Order> {
        Some(Order {
            price: self.price.checked_add(shift)?,
            left: self.lots,
            ahead,
            opaque: self.opaque,
        })
    }
}

#[derive(Clone, Default)]
pub(in crate::control) struct Choices {
    pub old: Option<Leg>,
    pub new: Option<Leg>,
    pub cancel_ns: Option<u64>,
}

impl Choices {
    fn accepts(&self, action: usize) -> bool {
        match action {
            0 => self.old.is_none() || self.cancel_ns.is_some(),
            1 => self.old.is_some(),
            _ => self.new.is_some(),
        }
    }

    fn slot(&self, action: usize, shift: i64, ahead: i64, late: usize) -> Option<Slot> {
        let mut slot = Slot::default();
        if let Some(l) = &self.old {
            slot.live = Some(l.order(shift, ahead)?);
        }
        slot.pending = match action {
            0 if self.old.is_some() => Some((self.cancel_ns?, Command::Cancel)),
            2 => {
                let l = self.new.as_ref()?;
                let order = l.order(shift, l.ahead[late])?;
                Some((
                    l.delay[late],
                    Command::Enter {
                        order,
                        amend: self.old.is_some(),
                    },
                ))
            }
            _ => None,
        };
        Some(slot)
    }
}

pub(in crate::control) struct Tape<'a> {
    pub context: Option<(u64, crate::control::model::Spell)>,
    pub law: &'a ResidualLaw,
    pub policy: Policy<'a>,
    pub work: Option<&'a ResourceLimitedWork>,
}

// Bounded distances, computed on prefixes only. A missing history leaves
// depth similarity available. Quiet windows retain their probability mass.
fn similarity(t: &Tape<'_>, c: &crate::control::model::Cut) -> f64 {
    let Some((now, x)) = t.context else { return 1. };
    let y = c.spell;
    let mut distance = 0.;
    let mut count = 0.;
    let mut add = |a: f64, b: f64| {
        distance += (a - b).abs();
        count += 1.;
    };
    let fraction = |v: u64, d: f64| v as f64 / (v as f64 + d);
    for s in 0..2 {
        let a = t.policy.current.shown[s] as f64;
        let b = c.book.shown[s] as f64;
        add(a / (a + b), b / (a + b));
        if x.start.is_some() && y.start.is_some() {
            add(fraction(x.served[s], a), fraction(y.served[s], b));
            add(fraction(x.replenished[s], a), fraction(y.replenished[s], b));
            if let Some(m) = t.law.mean_life_ns {
                let recency = |n: u64, last: Option<u64>| {
                    last.map_or(0., |l| 1. - fraction(n.saturating_sub(l), m))
                };
                add(
                    recency(now, x.last_print[s]),
                    recency(c.received, y.last_print[s]),
                );
            }
        }
    }
    if let (Some(start), Some(_), Some(m)) = (x.start, y.start, t.law.mean_life_ns) {
        add(
            fraction(now.saturating_sub(start), m),
            fraction(c.age_ns, m),
        );
    }
    // Relative size and imbalance are distinct when both sides grow.
    let overlap =
        crate::control::lifecycle::overlap(Some(t.policy.current.shown), Some(c.book.shown));
    add(overlap, 1.);
    1. - distance / count
}

fn hold(q: i64, delta: f64, p: &Policy<'_>) -> f64 {
    let n = q as f64;
    n * delta - 0.5 * p.rates[usize::from(q < 0)] * n * n * (p.end_ns as f64 * 1e-9)
}

pub(in crate::control) fn mark(window: Window<'_>) -> f64 {
    let book = window
        .future()
        .filter_map(|e| match e.change {
            crate::control::model::Change::Book(b) => Some(b),
            _ => None,
        })
        .last()
        .unwrap_or(window.start.book);
    let [a, b] = window.start.book.best;
    ((book.best[0] - a) as f64 + (book.best[1] - b) as f64) * 0.5
}

// The posterior is integrated only when it identifies a joint state.
// Two uncertain marginal ranks are stress-tested at their support corners,
// never multiplied into an invented joint probability.
fn posterior(choices: &[Choices; 2]) -> Option<(usize, &[(i64, f64)])> {
    let mut atoms = None;
    for (s, c) in choices.iter().enumerate() {
        if let Some(l) = &c.old
            && l.ahead[0] != l.ahead[1]
            && let Some(ranks) = &l.ranks
        {
            if atoms.is_some() {
                return None;
            }
            atoms = Some((s, ranks.as_ref()));
        }
    }
    atoms
}

#[cfg(test)]
fn values(tape: &Tape<'_>, choices: [Choices; 2], initial: i64) -> Option<Scores> {
    evaluate(tape, choices, initial).map(|x| x.0)
}

pub(in crate::control) fn evaluate(
    tape: &Tape<'_>,
    choices: [Choices; 2],
    initial: i64,
) -> Option<(Scores, [Option<ActionAccount>; 9])> {
    let p = &tape.policy;
    if p.switch_ns == 0
        || p.switch_ns > p.end_ns
        || p.rates.iter().any(|r| !r.is_finite() || *r < 0.)
    {
        return None;
    }
    let active: [bool; 9] =
        std::array::from_fn(|id| choices[0].accepts(id % 3) && choices[1].accepts(id / 3));
    let mut scores = active.map(|ok| ok.then_some(f64::INFINITY));
    let mut accounts = [None; 9];
    let mut max_decay = f64::NEG_INFINITY;
    let (mut mass, mut local, mut squared) = (0., 0., 0.);
    for cut in &tape.law.cuts {
        if tape.work.is_some_and(ResourceLimitedWork::expired) {
            return None;
        }
        if cut.book.spread() != p.current.spread() || tape.law.window(*cut, p.end_ns).is_none() {
            continue;
        }
        if cut.decay > max_decay {
            let scale = (max_decay - cut.decay).exp();
            mass *= scale;
            local *= scale;
            squared *= scale * scale;
            max_decay = cut.decay;
        }
        let w = (cut.decay - max_decay).exp();
        let k = w * similarity(tape, cut);
        mass += w;
        local += k;
        squared += k * k;
    }
    if mass <= 0. || !mass.is_finite() {
        return None;
    }
    // One base-law equivalent observation. ESS measures weight concentration,
    // not independent trials (adjacent windows overlap).
    let ess = if squared > 0. {
        local * local / squared
    } else {
        0.
    };
    let blend = ess / (1. + ess);
    let mut floors = [[None::<f64>; 9]; 9];
    let mut reached = [false; 2];
    let mut arrived = [false; 2];
    let mut penetrated = [false; 2];
    let ranks = posterior(&choices);
    let ambiguous = [0, 1].map(|s| {
        let c = &choices[s];
        c.new
            .as_ref()
            .is_some_and(|l| l.opaque || l.delay[0] != l.delay[1])
            || c.old.as_ref().is_some_and(|l| {
                l.opaque || (l.ahead[0] != l.ahead[1] && !ranks.is_some_and(|r| r.0 == s))
            })
    });
    let mut scratch = Reports::default();
    // The two tie orders bracket arrival at the same exchange timestamp.
    // Delayed private feedback uses the post-clock proxy. Neither case is
    // asserted to be an identified matching-engine latency distribution.
    for z in 0..(if ambiguous[0] { 2 } else { 1 }) {
        for y in 0..(if ambiguous[1] { 2 } else { 1 }) {
            let late = [z, y];
            let support = [0, 1].map(|s| choices[s].old.as_ref().map_or(0, |l| l.ahead[late[s]]));
            for first in [false, true] {
                let policy = Policy {
                    commands_first: first,
                    bucket_end: first,
                    ..*p
                };
                let mut totals = [0.; 9];
                let mut details = [ActionAccount {
                    late_support: late.map(|v| v != 0),
                    commands_first: first,
                    ..Default::default()
                }; 9];
                let mut stressed = [0.; 9];
                for cut in &tape.law.cuts {
                    if tape.work.is_some_and(ResourceLimitedWork::expired) {
                        return None;
                    }
                    if cut.book.spread() != policy.current.spread() {
                        continue;
                    }
                    let Some(w) = tape.law.window(*cut, policy.end_ns) else {
                        continue;
                    };
                    let k = if local > 0. {
                        similarity(tape, cut) / local
                    } else {
                        0.
                    };
                    let weight = (cut.decay - max_decay).exp() * ((1. - blend) / mass + blend * k);
                    if weight == 0. {
                        continue;
                    }
                    let shift = cut.book.best[0] - policy.current.best[0];
                    let delta = mark(w);
                    for &(rank, prob) in ranks.map_or(&[(0, 1.)][..], |r| r.1) {
                        if tape.work.is_some_and(ResourceLimitedWork::expired) {
                            return None;
                        }
                        let mut ahead = support;
                        if let Some((s, _)) = ranks {
                            ahead[s] = rank;
                        }
                        for (id, &on) in active.iter().enumerate() {
                            if !on {
                                continue;
                            }
                            let mut slots = [
                                choices[0].slot(id % 3, shift, ahead[0], z)?,
                                choices[1].slot(id / 3, shift, ahead[1], y)?,
                            ];
                            let mut q = initial;
                            // Unidentified inside-spread cash gives no edge.
                            // Compare the peer at both endpoint inventories.
                            for s in 0..2 {
                                if late[s] == 0 {
                                    continue;
                                }
                                let slot = &mut slots[s];
                                let opaque = slot.live.filter(|o| o.opaque).or_else(|| match slot
                                    .pending
                                {
                                    Some((_, Command::Enter { order, .. })) if order.opaque => {
                                        Some(order)
                                    }
                                    _ => None,
                                });
                                if let Some(o) = opaque {
                                    q = if s == 0 {
                                        q.checked_add(o.left)?
                                    } else {
                                        q.checked_sub(o.left)?
                                    };
                                    *slot = Slot::default();
                                }
                            }
                            let out = value_once(w, slots, q, &policy, &mut scratch)?;
                            let alpha = weight * prob;
                            let h = hold(q, delta, &policy);
                            totals[id] += alpha * (out.score()? - h);
                            let a = &mut details[id];
                            let half = 0.5 * out.terminal_spread as f64;
                            let cost = half * out.q.unsigned_abs() as f64;
                            a.joint.observe(out.fills.map(|n| [n, n]), delta, alpha);
                            a.effective_windows = ess;
                            a.liquidation_spread_cost += alpha * cost;
                            a.unsupported_exit_probability += alpha * f64::from(out.uncovered);
                            stressed[id] +=
                                alpha * (out.score()? - h - cost + half * q.unsigned_abs() as f64);
                            if let Some(s) = match id {
                                2 => Some(0),
                                6 => Some(1),
                                _ => None,
                            } {
                                reached[s] |= out.reached[s];
                                arrived[s] |= out.arrived[s];
                                penetrated[s] |= out.fills[s] > 0;
                            }
                            a.centered_cash += alpha * out.cash_twice as f64 * 0.5;
                            a.terminal_mark += alpha * out.residual_twice as f64 * 0.5;
                            a.risk += alpha * out.risk;
                            a.hold_score += alpha * h;
                            a.absolute_residual_lots += alpha * out.q.unsigned_abs() as f64;
                            a.inventory_squared_seconds += alpha * (out.area[0] + out.area[1]);
                            for s in 0..2 {
                                a.fills[s] += alpha * out.fills[s] as f64;
                                a.fill_mid_move[s] += alpha * out.fills[s] as f64 * delta;
                                if out.open[s] {
                                    a.open_probability[s] += alpha;
                                }
                                if out.pending[s] {
                                    a.pending_probability[s] += alpha;
                                }
                            }
                        }
                    }
                }
                for (id, on) in active.iter().enumerate() {
                    if !on {
                        continue;
                    }
                    for (j, other) in active.iter().enumerate() {
                        if !other {
                            continue;
                        }
                        let d = (totals[id] - totals[j]).min(stressed[id] - stressed[j]);
                        if !d.is_finite() {
                            return None;
                        }
                        floors[id][j] = Some(floors[id][j].map_or(d, |old| old.min(d)));
                    }
                }
                for (id, ev) in totals.into_iter().enumerate() {
                    if !ev.is_finite() {
                        return None;
                    }
                    if let Some(v) = &mut scores[id]
                        && ev < *v
                    {
                        *v = ev;
                        accounts[id] = Some(details[id]);
                    }
                }
            }
        }
    }
    for (id, a) in accounts.iter_mut().enumerate() {
        if let Some(a) = a {
            a.joint = a.joint.normalize(1.)?;
            a.paired_floor = floors[id];
            a.reached = reached;
            a.after_arrival = arrived;
            a.penetrated = penetrated;
        }
    }
    Some((scores, accounts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::model::{Book, Change, Cut, ServiceEvent};
    const MS: u64 = 1_000_000;
    const BOOK: Book = Book {
        best: [99, 101],
        shown: [2; 2],
    };
    fn market() -> ResidualLaw {
        let mut law = ResidualLaw::default();
        for j in 0..2 {
            let from = law.events.len();
            if j == 0 {
                law.events.push(ServiceEvent {
                    ms: 1,
                    received: MS,
                    sequence: 1,
                    run: j,
                    decay: 0.,
                    change: Change::Print {
                        side: 0,
                        price: 99,
                        lots: 3,
                    },
                });
            }
            law.cuts.push(Cut {
                spell: Default::default(),
                book: BOOK,
                age_ns: 0,
                received: 0,
                sequence: j * 2,
                decay: 0.,
                ms: j * 10,
                frontier_ms: j * 10 + 5,
                from,
                until: law.events.len(),
            });
        }
        law
    }
    fn tape(law: &ResidualLaw) -> Tape<'_> {
        Tape {
            context: None,
            law,
            work: None,
            policy: Policy {
                current: BOOK,
                switch_ns: 4 * MS,
                end_ns: 4 * MS,
                post_ns: None,
                cancel_ns: None,
                report_ns: 4 * MS,
                rates: [0.; 2],
                size: &|_, _, _| None,
                commands_first: false,
                bucket_end: false,
                through: true,
            },
        }
    }
    fn buy() -> Choices {
        Choices {
            new: Leg::planned(&[(0., 1.)], 2, 99, 3),
            ..Default::default()
        }
    }
    #[test]
    fn similarity_uses_only_the_observed_prefix_and_shrinks_to_base() {
        let mut law = market();
        let mut spell = crate::control::model::Spell::default();
        spell.reset(0);
        spell.sizes(BOOK.shown);
        law.cuts[0].spell = spell;
        spell.print(0, 100, 0);
        law.cuts[1].spell = spell;
        let mut t = tape(&law);
        t.context = Some((0, spell));
        assert_eq!(similarity(&t, &law.cuts[1]), 1.);
        let (v, a) = evaluate(&t, [buy(), Choices::default()], 0).unwrap();
        assert!(v[2].is_some_and(|x| x > 0. && x < 0.5));
        let a = a[2].unwrap();
        assert!(a.effective_windows > 1. && a.effective_windows < 2.);
        assert_eq!(a.paired_floor[0], Some(0.));
        assert!(a.reached[0] && a.after_arrival[0] && a.penetrated[0]);
    }
    #[test]
    fn quiet_cuts_share_the_denominator_and_spread_mismatch_is_unknown() {
        let mut law = market();
        let score = |l: &ResidualLaw| values(&tape(l), [buy(), Choices::default()], 0);
        assert_eq!(score(&law).unwrap()[2], Some(0.5));
        law.cuts[1].decay = 3f64.ln();
        assert!((score(&law).unwrap()[2].unwrap() - 0.25).abs() < 1e-12);
        law.cuts.iter_mut().for_each(|c| c.book.best[1] += 1);
        assert!(score(&law).is_none());
    }
    #[test]
    fn submillisecond_arrival_can_take_an_adverse_trade_in_its_own_bucket() {
        let mut law = market();
        law.cuts.truncate(1);
        law.cuts[0].until = 2;
        law.events.push(ServiceEvent {
            ms: 3,
            sequence: 2,
            received: 3 * MS,
            run: 0,
            decay: 0.,
            change: Change::Book(Book {
                best: [96, 98],
                ..BOOK
            }),
        });
        let mut bid = buy();
        bid.new.as_mut().unwrap().delay = [MS + MS / 2; 2];
        let (v, accounts) = evaluate(&tape(&law), [bid, Choices::default()], 0).unwrap();
        let a = accounts[2].unwrap();
        assert_eq!(v[2], Some(-2.));
        assert_eq!(
            a.centered_cash + a.terminal_mark - a.risk - a.hold_score,
            -2.
        );
        assert_eq!(a.fill_mid_move, [-3., 0.]);
    }
    #[test]
    fn opaque_peer_does_not_erase_a_positive_identified_action() {
        let law = market();
        let peer = Choices {
            old: Leg::unserved(3),
            cancel_ns: Some(0),
            new: None,
        };
        let v = values(&tape(&law), [buy(), peer], 0).unwrap();
        assert_eq!(
            (v[0], v[2], v[3], v[5]),
            (Some(0.), Some(0.5), Some(0.), Some(0.5))
        );
    }
    #[test]
    fn integrate_nonlinear_risk_after_whole_posterior_paths() {
        let law = market();
        let mut t = tape(&law);
        t.policy.rates = [100.; 2];
        let mut bid = buy();
        bid.old = Some(Leg {
            price: 99,
            lots: 3,
            delay: [0; 2],
            ahead: [0, 4],
            opaque: false,
            ranks: Some(Arc::from([(0, 0.5), (4, 0.5)])),
        });
        bid.cancel_ns = Some(2 * MS);
        let v = values(&t, [bid, Choices::default()], 0).unwrap();
        assert!((v[1].unwrap() - 0.25 * (3. - 1.35)).abs() < 1e-12);
        assert_eq!(v[0], v[1]);
    }
    #[test]
    fn already_matched_late_print_serves_only_the_original_generation() {
        let mut law = market();
        law.cuts.truncate(1);
        law.cuts[0].ms = 2;
        law.cuts[0].frontier_ms = 7;
        let mut bid = buy();
        bid.old = bid.new.clone();
        bid.cancel_ns = Some(0);
        let v = values(&tape(&law), [bid, Choices::default()], 0).unwrap();
        assert_eq!((v[0], v[1], v[2]), (Some(1.), Some(1.), Some(1.)));
        assert_eq!(
            values(&tape(&law), [buy(), Choices::default()], 0).unwrap()[2],
            Some(0.)
        );
    }
    #[test]
    fn all_nine_actions_share_one_large_quantity_tape() {
        let law = market();
        let legs = [0, 1].map(|s| {
            let leg = Leg::planned(&[(0., 1.)], 2, BOOK.best[s], i64::MAX / 4);
            Choices {
                old: leg.clone(),
                new: leg,
                cancel_ns: Some(0),
            }
        });
        assert!(
            values(&tape(&law), legs, 0)
                .unwrap()
                .iter()
                .all(|v| v.is_some_and(f64::is_finite))
        );
    }
}
