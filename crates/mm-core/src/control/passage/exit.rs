//! One self-financing ledger, from the decision through passive runoff.
//! All prices live in the sample's coordinate system. Only venue checks
//! need the translation back to the current contract's price.
use super::super::model::{Book, Change, Window};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug)]
pub(super) struct Order {
    pub price: i64,
    pub left: i64,
    pub ahead: i64,
    // The current BBO alone cannot identify service inside the spread.
    pub opaque: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Command {
    Cancel,
    Enter { order: Order, amend: bool },
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Slot {
    pub live: Option<Order>,
    pub pending: Option<(u64, Command)>,
    generation: u64,
}

#[derive(Default, Clone, Copy, Debug)]
pub(super) struct Outcome {
    pub cash_twice: i128,
    pub terminal_spread: i64,
    pub uncovered: bool,
    pub reached: [bool; 2],
    pub arrived: [bool; 2],
    pub residual_twice: i128,
    pub q: i64,
    pub area: [f64; 2],
    pub risk: f64,
    pub fills: [i64; 2],
    pub first_ns: [Option<u64>; 2],
    pub open: [bool; 2],
    pub pending: [bool; 2],
}

impl Outcome {
    pub fn score(self) -> Option<f64> {
        let v = self.cash_twice.checked_add(self.residual_twice)? as f64 * 0.5 - self.risk;
        v.is_finite().then_some(v)
    }
}

struct Ledger {
    mid2: i128,
    last: u64,
    rates: [f64; 2],
    out: Outcome,
}

fn mid2(book: Book) -> i128 {
    i128::from(book.best[0]) + i128::from(book.best[1])
}

impl Ledger {
    fn advance(&mut self, t: u64) -> Option<()> {
        let q = self.out.q as f64;
        let s = usize::from(q < 0.);
        let area = q * q * (t.checked_sub(self.last)? as f64 * 1e-9);
        self.out.area[s] += area;
        self.out.risk += 0.5 * self.rates[s] * area;
        self.last = t;
        Some(())
    }

    fn fill(&mut self, s: usize, n: i64, price: i64, t: u64) -> Option<()> {
        self.advance(t)?;
        let signed = if s == 0 { n } else { -n };
        let cash = (self.mid2 - 2 * i128::from(price)).checked_mul(i128::from(signed))?;
        self.out.cash_twice = self.out.cash_twice.checked_add(cash)?;
        self.out.q = self.out.q.checked_add(signed)?;
        self.out.fills[s] = self.out.fills[s].checked_add(n)?;
        self.out.first_ns[s].get_or_insert(t);
        Some(())
    }
}

#[derive(Clone, Copy)]
pub(in crate::control) struct Policy<'a> {
    pub switch_ns: u64,
    pub end_ns: u64,
    pub post_ns: Option<u64>,
    pub cancel_ns: Option<u64>,
    pub report_ns: u64,
    pub rates: [f64; 2],
    pub current: Book,
    pub size: &'a dyn Fn(usize, i64, i64) -> Option<i64>,
    pub commands_first: bool,
    pub bucket_end: bool,
    pub through: bool,
}

#[derive(Clone, Copy)]
struct Report {
    // An acknowledgement carries the state at matching, never the state
    // at delivery (which may contain fills still in flight).
    ack: Option<(Option<Order>, bool)>,
    time: u64,
    side: usize,
    generation: u64,
    lots: i64,
}

#[derive(Default)]
pub(super) struct Reports(VecDeque<Report>);

// The cursor is never rewound at the switch. Actual stock and resting
// quantities may lead what the controller has learned from private reports.
struct ExitStart {
    actual: [Slot; 2],
    known: [Option<Order>; 2],
    awaiting: [bool; 2],
    known_generation: [u64; 2],
    known_q: i64,
    venue: Book,
    visible: Book,
    original: Book,
    same: [bool; 2],
}

impl ExitStart {
    fn effect(&mut self, s: usize, cmd: Command, policy: &Policy<'_>) -> Option<()> {
        let slot = &mut self.actual[s];
        slot.pending = None;
        slot.live = match cmd {
            Command::Cancel => None,
            Command::Enter { mut order, amend } => {
                // Post-only rejection leaves an old generation untouched.
                if (s == 0 && order.price >= self.venue.best[1])
                    || (s == 1 && order.price <= self.venue.best[0])
                    || (amend && slot.live.is_none())
                {
                    return Some(());
                }
                if self.venue.best[s] == order.price {
                    order.ahead = if self.same[s] {
                        policy.current.shown[s]
                            .checked_add(self.venue.shown[s] - self.original.shown[s])?
                            .max(0)
                    } else {
                        self.venue.shown[s]
                    };
                }
                (order.left > 0).then_some(order)
            }
        };
        slot.generation = slot.generation.checked_add(1)?;

        Some(())
    }

    fn runoff(&mut self, now: u64, policy: &Policy<'_>, retry: bool) -> Option<()> {
        for s in 0..2 {
            let slot = &mut self.actual[s];
            if self.awaiting[s] || slot.pending.is_some() {
                continue;
            }
            let reduce = if s == 0 {
                self.known_q.saturating_neg()
            } else {
                self.known_q
            }
            .max(0);
            let price = self.visible.best[s];
            let (lag, cmd) = if let Some(old) = self.known[s] {
                if old.opaque || (old.price == price && old.left <= reduce) {
                    continue;
                }
                (policy.cancel_ns, Command::Cancel)
            } else {
                if reduce == 0 || !retry {
                    continue;
                }
                let actual_price =
                    price.checked_add(policy.current.best[0] - self.original.best[0])?;
                let Some(n) = (policy.size)(s, actual_price, reduce) else {
                    continue;
                };
                if n <= 0 || n > reduce {
                    return None;
                }
                let order = Order {
                    price,
                    left: n,
                    ahead: self.visible.shown[s],
                    opaque: false,
                };
                (
                    policy.post_ns,
                    Command::Enter {
                        order,
                        amend: false,
                    },
                )
            };
            if let Some(delay) = lag {
                slot.pending = Some((now.checked_add(delay)?, cmd));
            }
        }
        Some(())
    }

    fn trade(&mut self, s: usize, price: i64, v: i64, through: bool) -> Option<(i64, i64)> {
        let slot = &mut self.actual[s];
        let Some(o) = &mut slot.live else {
            return Some((0, 0));
        };
        if o.opaque || (s == 0 && price > o.price) || (s == 1 && price < o.price) {
            return Some((0, 0));
        }
        if price != o.price {
            if !through {
                return Some((0, 0));
            }
            o.ahead = 0;
        }
        let used = v.min(o.ahead);
        o.ahead -= used;
        let n = (v - used).min(o.left);
        o.left -= n;
        let limit = o.price;
        if o.left == 0 {
            slot.live = None;
        }
        if let Some((_, Command::Enter { order, amend: true })) = &mut slot.pending {
            order.left = order.left.saturating_sub(n).max(0);
        }
        Some((n, limit))
    }
}

pub(super) fn value_once(
    window: Window<'_>,
    slots: [Slot; 2],
    q: i64,
    policy: &Policy<'_>,
    scratch: &mut Reports,
) -> Option<Outcome> {
    let book = window.start.book;
    let mut state = ExitStart {
        actual: slots,
        known: slots.map(|s| s.live),
        known_generation: slots.map(|s| s.generation),
        awaiting: [false; 2],
        known_q: q,
        venue: book,
        visible: book,
        original: book,
        same: [true; 2],
    };
    let mut ledger = Ledger {
        mid2: mid2(book),
        last: 0,
        rates: policy.rates,
        out: Outcome {
            q,
            ..Default::default()
        },
    };
    let reports = &mut scratch.0;
    reports.clear();
    // Exchange timestamps identify a bucket, not the position of an
    // arrival inside it. Compare the first and last possible nanosecond
    // on the same side of all commands in the bucket. Late history is
    // already matched, so it has no positive exposure time before zero.
    let matched = |e: &crate::control::model::ServiceEvent| {
        let t = window.match_ns(e);
        if policy.bucket_end && e.ms >= window.start.ms {
            t.saturating_add(1_000_000 - 1).min(policy.end_ns)
        } else {
            t
        }
    };
    let mut changes = window.future().peekable();
    let mut visible = window
        .future()
        .filter_map(|e| match e.change {
            Change::Book(b) => Some((window.visible_ns(e).max(matched(e)), b)),
            _ => None,
        })
        .peekable();
    let mut tail = false;
    let mut switch = policy.switch_ns;
    // With no exposure, orders, commands or outstanding reports, runoff
    // cannot create a new position. Still return the terminal venue spread.
    let settled = |s: &ExitStart, q: i64, empty: bool| {
        q == 0
            && s.known_q == 0
            && empty
            && s.awaiting == [false; 2]
            && s.known.iter().all(Option::is_none)
            && s.actual
                .iter()
                .all(|leg| leg.pending.is_none() && leg.live.is_none())
    };
    let mut check_settled = true;
    loop {
        if check_settled && settled(&state, ledger.out.q, reports.is_empty()) {
            state.venue = window.terminal_book();
            break;
        }
        check_settled = false;
        let next = changes.peek().map_or(u64::MAX, |e| matched(e));
        let command = state
            .actual
            .iter()
            .filter_map(|s| s.pending.map(|p| p.0))
            .min()
            .unwrap_or(u64::MAX);
        let notice = visible.peek().map_or(u64::MAX, |x| x.0);
        let report = reports.front().map_or(u64::MAX, |r| r.time);
        let now = next.min(command).min(notice).min(report).min(switch);
        if now > policy.end_ns || now == u64::MAX {
            break;
        }
        // A late prefix has already matched when the decision is made.
        let prefix = changes.peek().is_some_and(|e| e.ms < window.start.ms);
        let mut retry = false;
        let mut control = false;
        if command == now && (next != now || (policy.commands_first && !prefix)) {
            for s in 0..2 {
                if let Some((t, cmd)) = state.actual[s].pending
                    && t == now
                {
                    state.effect(s, cmd, policy)?;
                    state.awaiting[s] = true;
                    reports.try_reserve(1).ok()?;
                    reports.push_back(Report {
                        time: now.checked_add(policy.report_ns)?,
                        side: s,
                        generation: state.actual[s].generation,
                        lots: 0,
                        ack: Some((state.actual[s].live, matches!(cmd, Command::Cancel))),
                    });
                }
            }
        } else if next == now {
            match changes.next()?.change {
                Change::Book(b) => {
                    for s in 0..2 {
                        state.same[s] &= b.best[s] == book.best[s];
                    }
                    state.venue = b;
                }
                Change::Print { side, price, lots } => {
                    let slot = &state.actual[side];
                    let reaches = |o: Order| {
                        !o.opaque
                            && (price == o.price
                                || policy.through
                                    && if side == 0 {
                                        price < o.price
                                    } else {
                                        price > o.price
                                    })
                    };
                    if slot.live.is_some_and(reaches) {
                        ledger.out.reached[side] = true;
                        ledger.out.arrived[side] = true;
                    }
                    if let Some((_, Command::Enter { order, .. })) = slot.pending {
                        ledger.out.reached[side] |= reaches(order);
                    }
                    let (n, limit) = state.trade(side, price, lots, policy.through)?;
                    if n > 0 {
                        ledger.fill(side, n, limit, now)?;
                        let time = now.checked_add(policy.report_ns)?;
                        if !tail {
                            switch = switch.min(time);
                        }
                        reports.try_reserve(1).ok()?;
                        reports.push_back(Report {
                            time,
                            side,
                            lots: n,
                            generation: state.actual[side].generation,
                            ack: None,
                        });
                    }
                }
            }
        } else {
            while reports.front().is_some_and(|r| r.time == now) {
                check_settled = true;
                let r = reports.pop_front()?;
                if let Some((live, cancel)) = r.ack {
                    state.awaiting[r.side] = false;
                    state.known[r.side] = live;
                    state.known_generation[r.side] = r.generation;
                    retry |= cancel;
                    continue;
                }
                retry = true;
                state.known_q =
                    state
                        .known_q
                        .checked_add(if r.side == 0 { r.lots } else { -r.lots })?;
                if state.known_generation[r.side] == r.generation {
                    let mut old = state.known[r.side]?;
                    old.left = old.left.checked_sub(r.lots)?;
                    if old.left < 0 {
                        return None;
                    }
                    state.known[r.side] = (old.left > 0).then_some(old);
                }
            }
            while visible.peek().is_some_and(|v| v.0 == now) {
                state.visible = visible.next()?.1;
            }
            if now == switch {
                retry = true;
                tail = true;
                switch = u64::MAX;
            }
            control = true;
            retry |= notice == now;
        }
        if tail && control && now < policy.end_ns {
            state.runoff(now, policy, retry)?;
        }
    }
    ledger.advance(policy.end_ns)?;
    ledger.out.terminal_spread = state.venue.spread();
    ledger.out.uncovered =
        ledger.out.q.unsigned_abs() > state.venue.shown[usize::from(ledger.out.q < 0)] as u64;
    ledger.out.residual_twice =
        (mid2(state.venue) - ledger.mid2).checked_mul(i128::from(ledger.out.q))?;
    ledger.out.open = state.actual.map(|s| s.live.is_some());
    ledger.out.pending = [0, 1].map(|s| state.awaiting[s] || state.actual[s].pending.is_some());
    Some(ledger.out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::model::{Cut, ServiceEvent};
    const MS: u64 = 1_000_000;
    const START: Book = Book {
        best: [99, 101],
        shown: [3; 2],
    };

    fn print(side: usize, lots: i64) -> Change {
        Change::Print {
            side,
            price: START.best[side],
            lots,
        }
    }
    fn book(bid: i64, ask: i64) -> Change {
        Change::Book(Book {
            best: [bid, ask],
            ..START
        })
    }
    fn old(s: usize, left: i64, ahead: i64) -> Slot {
        Slot {
            live: Some(Order {
                price: START.best[s],
                left,
                ahead,
                opaque: false,
            }),
            ..Default::default()
        }
    }
    fn policy() -> Policy<'static> {
        Policy {
            switch_ns: MS / 2,
            end_ns: 4 * MS,
            post_ns: Some(MS),
            cancel_ns: Some(MS),
            report_ns: 0,
            rates: [20.; 2],
            current: START,
            size: &|_, _, n| Some(n),
            commands_first: true,
            bucket_end: false,
            through: true,
        }
    }
    fn run(changes: &[(u64, Change)], slots: [Slot; 2], q: i64, p: Policy<'_>) -> Outcome {
        let events: Vec<_> = changes
            .iter()
            .enumerate()
            .map(|(j, &(ms, change))| ServiceEvent {
                ms,
                received: ms * MS,
                sequence: j as u64 + 1,
                change,
                decay: 0.,
                run: 0,
            })
            .collect();
        let start = Cut {
            spell: Default::default(),
            ms: 0,
            received: 0,
            sequence: 0,
            book: START,
            age_ns: 0,
            decay: 0.,
            from: 0,
            until: events.len(),
            frontier_ms: 5,
        };
        value_once(
            Window {
                start,
                events: &events,
            },
            slots,
            q,
            &p,
            &mut Reports::default(),
        )
        .unwrap()
    }

    #[test]
    fn queue_value_changes_sign_on_the_two_hand_ledger_examples() {
        let a = [(1, print(1, 2)), (3, print(1, 1)), (4, book(98, 100))];
        let b = [(1, print(1, 2)), (4, book(102, 104))];
        let score = |x: &[_], ahead| run(x, [Slot::default(), old(1, 2, ahead)], 2, policy());
        for (path, rank, expected, area) in [
            (&a[..], 1, 1.94, 6.),
            (&a, 3, -2.16, 16.),
            (&b, 1, 3.93, 7.),
            (&b, 3, 5.84, 16.),
        ] {
            let out = score(path, rank);
            assert!((out.score().unwrap() - expected).abs() < 1e-12);
            assert!((out.area[0] * 1e3 - area).abs() < 1e-12);
        }
    }

    #[test]
    fn partial_exit_survives_peer_moves_and_the_switch() {
        let mut p = policy();
        p.switch_ns = 4 * MS;
        let out = run(
            &[(1, print(1, 2)), (2, book(98, 101)), (3, print(1, 1))],
            [Slot::default(), old(1, 2, 1)],
            2,
            p,
        );
        assert_eq!((out.q, out.fills, out.cash_twice), (0, [0, 2], 4));
    }

    #[test]
    fn retiring_order_can_cross_zero_and_both_area_rates_apply() {
        let out = run(
            &[(1, print(1, 2))],
            [Slot::default(), old(1, 3, 0)],
            1,
            Policy {
                rates: [20., 40.],
                ..policy()
            },
        );
        assert_eq!(out.q, -1);
        assert!((out.risk - 0.07).abs() < 1e-12);
        assert!(out.open[0] && !out.open[1]);
    }

    #[test]
    fn amendment_never_reuses_a_print_and_debits_old_partial_fills() {
        let mut bid = old(0, 4, 0);
        bid.pending = Some((
            2 * MS,
            Command::Enter {
                order: Order {
                    price: 98,
                    left: 3,
                    ahead: 0,
                    opaque: false,
                },
                amend: true,
            },
        ));
        let deep = Change::Print {
            side: 0,
            price: 98,
            lots: 2,
        };
        for first in [true, false] {
            let out = run(
                &[(1, print(0, 1)), (2, deep), (3, deep)],
                [bid, Slot::default()],
                0,
                Policy {
                    switch_ns: 4 * MS,
                    report_ns: 4 * MS,
                    commands_first: first,
                    ..policy()
                },
            );
            assert_eq!(
                (out.fills, out.cash_twice),
                ([3, 0], if first { 10 } else { 6 })
            );
        }
    }

    #[test]
    fn reject_preserves_rank_and_old_limit_even_when_print_is_deeper() {
        let mut ask = old(1, 2, 100);
        ask.pending = Some((
            MS,
            Command::Enter {
                order: Order {
                    price: 99,
                    left: 1,
                    ahead: 1,
                    opaque: false,
                },
                amend: true,
            },
        ));
        let out = run(
            &[(
                2,
                Change::Print {
                    side: 1,
                    price: 103,
                    lots: 1,
                },
            )],
            [Slot::default(), ask],
            2,
            policy(),
        );
        assert_eq!((out.cash_twice, out.q), (2, 1));
    }

    #[test]
    fn only_visible_reports_trigger_runoff_and_unlanded_orders_remain_pending() {
        let changes = [(1, print(0, 1)), (3, print(1, 10))];
        let slots = [old(0, 1, 0), Slot::default()];
        let early = run(
            &changes,
            slots,
            0,
            Policy {
                switch_ns: 4 * MS,
                ..policy()
            },
        );
        let late = run(
            &changes,
            slots,
            0,
            Policy {
                switch_ns: 4 * MS,
                report_ns: 3 * MS,
                ..policy()
            },
        );
        assert_eq!((early.q, late.q), (0, 1));
        let mut bid = Slot::default();
        bid.pending = Some((
            5 * MS,
            Command::Enter {
                order: old(0, 1, 0).live.unwrap(),
                amend: false,
            },
        ));
        let out = run(&changes, [bid, Slot::default()], 0, policy());
        assert_eq!((out.fills, out.pending), ([0; 2], [true, false]));
    }

    #[test]
    fn cancel_before_new_generation_and_no_requeue_on_other_side_change() {
        let out = run(
            &[
                (1, book(99, 102)),
                (
                    2,
                    Change::Print {
                        side: 1,
                        price: 102,
                        lots: 1,
                    },
                ),
                (
                    3,
                    Change::Print {
                        side: 1,
                        price: 102,
                        lots: 3,
                    },
                ),
                (
                    4,
                    Change::Print {
                        side: 1,
                        price: 102,
                        lots: 1,
                    },
                ),
            ],
            [Slot::default(), old(1, 1, 0)],
            1,
            policy(),
        );
        assert_eq!((out.cash_twice, out.first_ns[1]), (4, Some(4 * MS)));
    }

    #[test]
    fn flat_tail_still_marks_terminal_spread_and_keeps_unconfirmed_risk() {
        let changes = [(1, book(98, 103)), (3, book(96, 104))];
        let out = run(&changes, [Slot::default(); 2], 0, policy());
        assert_eq!(out.terminal_spread, 8);
        assert_eq!(out.score(), Some(0.));
        let mut bid = old(0, 2, 0);
        bid.pending = Some((2 * MS, Command::Cancel));
        let pending = run(
            &changes,
            [bid, Slot::default()],
            0,
            Policy {
                report_ns: 3 * MS,
                ..policy()
            },
        );
        assert_eq!(pending.pending, [true, false]);
        assert_eq!(pending.terminal_spread, 8);
    }
    #[test]
    fn requeue_waits_for_cancel_ack() {
        let mut ask = old(1, 1, 0);
        ask.pending = Some((MS, Command::Cancel));
        let changes = [(3, print(1, 100))];
        let slots = [Slot::default(), ask];
        assert_eq!(run(&changes, slots, 1, policy()).q, 0);
        let delayed = run(
            &changes,
            slots,
            1,
            Policy {
                report_ns: 3 * MS,
                ..policy()
            },
        );
        assert_eq!(delayed.q, 1);
        assert_eq!(delayed.fills, [0, 0]);
    }

    #[test]
    fn centered_book_equals_full_notional_including_half_ticks() {
        for mid in [201, 202, 200000000001i128] {
            for q in -3..=3 {
                for b in 1..=5 {
                    for a in 1..=5 {
                        let mut l = Ledger {
                            mid2: mid,
                            last: 0,
                            rates: [0.; 2],
                            out: Outcome {
                                q,
                                ..Default::default()
                            },
                        };
                        let bid = (mid / 2 - 1) as i64;
                        let ask = bid + 3;
                        l.fill(0, b, bid, 1).unwrap();
                        l.fill(1, a, ask, 2).unwrap();
                        for movement in -5..=5 {
                            let marked = l.out.cash_twice + i128::from(l.out.q) * movement;
                            let direct = 2 * i128::from(ask * a - bid * b)
                                + i128::from(q + b - a) * (mid + movement)
                                - i128::from(q) * mid;
                            assert_eq!(marked, direct);
                        }
                    }
                }
            }
        }
    }
}
