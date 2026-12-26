//! Closed increments are appended once in exchange order. Reconstruct
//! decision cuts in commit order only when publishing a model.
use crate::control::model::{Book, Change, Cut, ResidualLaw, ServiceEvent};
use std::collections::VecDeque;

#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct Ring {
    events: VecDeque<ServiceEvent>,
    closed: VecDeque<(u64, u64)>,
    run: u64,
    limit: usize,
    pub(super) decay: f64,
    pub(super) evicted: u64,
    pub(super) unchanged: u64,
    pub(super) breaks: u64,
    pub(super) last: Option<Book>,
}

impl Ring {
    fn trim(&mut self, bound: usize) {
        while self.events.len() > bound {
            self.events.pop_front();
            self.evicted += 1;
        }
        while self
            .closed
            .front()
            .is_some_and(|&(run, _)| self.events.front().is_none_or(|e| e.run > run))
        {
            self.closed.pop_front();
        }
    }

    pub(super) fn limit(&mut self, n: usize) {
        self.limit = n;
        self.trim(n);
    }

    pub(super) fn interrupt(&mut self) {
        if self.last.take().is_some() {
            self.run += 1;
            self.breaks += 1;
        }
    }

    pub(super) fn discount(&mut self, rho: f64) {
        if rho > 0. {
            self.decay -= rho.ln();
        }
        if rho <= 0. || !self.decay.is_finite() {
            self.interrupt();
            self.trim(0);
            self.decay = 0.;
        }
    }

    pub(super) fn push(
        &mut self,
        ms: u64,
        received: u64,
        sequence: u64,
        change: Change,
        decay: f64,
    ) {
        if self
            .events
            .back()
            .is_some_and(|e| e.run == self.run && e.ms > ms)
            || self
                .closed
                .back()
                .is_some_and(|&(run, frontier)| run == self.run && ms < frontier)
        {
            self.interrupt();
        }
        // Repeated BBOs are liveness, not new decisions. Preserve the first
        // observation (never move its receipt forward), all prints, the first
        // book after a print and all changes. Watermarks still advance via seal.
        if self.limit > 0
            && decay.is_finite()
            && matches!(change, Change::Book(_))
            && self.events.back().is_some_and(|prev| {
                prev.run == self.run
                    && prev.change == change
                    && prev.sequence < sequence
                    && prev.received <= received
            })
        {
            self.unchanged = self.unchanged.saturating_add(1);
            return;
        }
        if self.limit == 0 || !decay.is_finite() || self.events.try_reserve(1).is_err() {
            self.interrupt();
            return;
        }
        if let Change::Book(book) = change {
            self.last = Some(book);
        }
        if self.last.is_none() {
            return;
        }
        self.trim(self.limit - 1);
        self.events.push_back(ServiceEvent {
            ms,
            received,
            sequence,
            change,
            decay,
            run: self.run,
        });
    }

    // Both native streams have advanced strictly beyond every bucket < frontier.
    pub(super) fn seal(&mut self, frontier: u64) {
        if self.last.is_none() {
            return;
        }
        if let Some((run, ms)) = self.closed.back_mut()
            && *run == self.run
        {
            *ms = (*ms).max(frontier);
        } else {
            self.closed.push_back((self.run, frontier));
        }
    }

    pub(super) fn publish(&self) -> ResidualLaw {
        let mut law = ResidualLaw::default();
        let (mut duration, mut mass) = (0., 0.);
        let mut events = self.events.iter().peekable();
        for &(run, frontier) in &self.closed {
            while events.peek().is_some_and(|e| e.run < run) {
                events.next();
            }
            let begin = law.events.len();
            while events
                .peek()
                .is_some_and(|e| e.run == run && e.ms < frontier)
            {
                law.events.push(*events.next().unwrap());
            }
            let until = law.events.len();
            // Trade and book arrivals need not interleave in match order.
            // A suffix minimum keeps delayed, already matched events for
            // old orders, without charging them to the new order.
            let mut indices: Vec<_> = (begin..until).collect();
            indices.sort_by_key(|&i| law.events[i].sequence);
            let mut suffix = vec![until; indices.len() + 1];
            for j in (0..indices.len()).rev() {
                suffix[j] = suffix[j + 1].min(indices[j]);
            }
            let (mut ms, mut changed, mut seen) = (0, 0, None::<Book>);
            let mut spell = crate::control::model::Spell::default();
            let mut left_censored = true;
            for (j, &idx) in indices.iter().enumerate() {
                let e = law.events[idx];
                ms = ms.max(e.ms);
                let mut changed_input = true;
                if let Change::Book(b) = e.change {
                    changed_input = seen != Some(b);
                    if seen.is_none_or(|old| old.best != b.best) {
                        if !left_censored && e.received > changed {
                            let w = (e.decay - self.decay).exp();
                            duration += w * (e.received - changed) as f64;
                            mass += w;
                        }
                        left_censored = seen.is_none();
                        changed = e.received;
                        spell.reset(changed);
                    }
                    spell.sizes(b.shown);
                    seen = Some(b);
                } else if let Change::Print { side, lots, .. } = e.change {
                    spell.print(side, lots, e.received);
                }
                let Some(book) = seen else { continue };
                if !changed_input
                    || indices
                        .get(j + 1)
                        .is_some_and(|&k| law.events[k].sequence == e.sequence)
                {
                    continue;
                }
                law.cuts.push(Cut {
                    spell,
                    ms,
                    received: e.received,
                    sequence: e.sequence,
                    book,
                    age_ns: e.received.saturating_sub(changed),
                    decay: e.decay,
                    from: suffix[j + 1],
                    until,
                    frontier_ms: frontier,
                });
            }
        }
        if mass > 0. && duration > 0. {
            law.mean_life_ns = Some(duration / mass);
        }
        law
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn book(bid: i64, shown: i64) -> Change {
        Change::Book(Book {
            best: [bid, bid + 2],
            shown: [shown, 2],
        })
    }
    fn trade(n: i64) -> Change {
        Change::Print {
            side: 0,
            price: 99,
            lots: n,
        }
    }
    fn tape() -> Ring {
        let mut r = Ring::default();
        r.limit(16);
        r
    }
    #[test]
    fn starts_at_size_and_trade_cuts_without_borrowing_prior_service() {
        let mut r = tape();
        for (ms, c) in [
            (0, book(100, 2)),
            (3, book(99, 2)),
            (5, trade(8)),
            (8, book(99, 4)),
            (10, trade(3)),
            (12, book(98, 7)),
        ] {
            r.push(ms, ms * 1_000_000, ms, c, 0.);
        }
        r.seal(12);
        let law = r.publish();
        let origin = law.cuts[3];
        assert_eq!(origin.age_ns, 5_000_000);
        assert_eq!(origin.spell.served, [8, 0]);
        assert_eq!(origin.spell.replenished, [2, 0]);
        assert_eq!(origin.spell.last_print, [Some(5_000_000), None]);
        assert!(law.window(origin, 4_000_000).is_none());
        r.seal(13);
        let law = r.publish();
        assert!(law.valid());
        assert_eq!(law.cuts[3].spell, origin.spell);
        assert_eq!(law.cuts[4].spell.served, [11, 0]);
        assert_eq!(law.cuts[5].spell.served, [0, 0]);
        let mut corrupted = law.clone();
        corrupted.cuts[3].spell.last_print[0] = Some(10_000_000);
        assert!(!corrupted.valid());
        let w = law.window(law.cuts[3], 4_000_000).unwrap();
        assert_eq!(
            w.future().map(|e| e.change).collect::<Vec<_>>(),
            [trade(3), book(98, 7)]
        );
        assert_eq!(
            law.window(law.cuts[2], 2_999_999).unwrap().future().count(),
            0
        );
        assert_eq!(law.mean_life_ns, Some(9_000_000.));
    }
    #[test]
    fn delayed_print_is_a_prefix_only_and_gaps_never_supply_a_terminal_mark() {
        let mut r = tape();
        r.push(1, 1, 1, book(99, 2), 0.);
        r.push(2, 4, 3, trade(1), 0.);
        r.push(3, 3, 2, book(99, 3), 0.);
        r.seal(5);
        r.interrupt();
        r.push(7, 7, 4, book(98, 9), 0.);
        r.seal(10);
        let law = r.publish();
        let w = law.window(law.cuts[1], 1_000_000).unwrap();
        let e = w.future().next().unwrap();
        assert_eq!((e.change, w.match_ns(e), w.visible_ns(e)), (trade(1), 0, 1));
        assert!(law.window(law.cuts[1], 2_000_000).is_none());
        assert_eq!(
            law.window(law.cuts[2], 1_000_000).unwrap().future().count(),
            0
        );
    }
    #[test]
    fn eviction_and_zero_retention_do_not_bridge_the_old_run() {
        let mut r = tape();
        r.limit(2);
        r.push(1, 1, 1, book(99, 2), 0.);
        r.push(2, 2, 2, trade(1), 0.);
        r.push(3, 3, 3, book(99, 4), 0.);
        r.seal(6);
        assert_eq!(r.evicted, 1);
        assert_eq!(r.publish().cuts.len(), 1);
        r.discount(0.);
        assert!(r.publish().events.is_empty());
    }
    #[test]
    fn repeated_quotes_extend_coverage_without_evicting_the_prefix() {
        let mut r = tape();
        r.limit(4);
        for t in 1..=100 {
            r.push(t, t, t, book(99, 2), 0.);
            r.seal(t + 1);
        }
        r.push(101, 101, 101, trade(2), 0.);
        r.push(102, 102, 102, book(99, 2), 0.);
        r.push(103, 103, 103, book(99, 3), 0.);
        r.seal(104);
        let law = r.publish();
        assert!(law.valid());
        assert_eq!((r.evicted, r.unchanged, law.events.len()), (0, 99, 4));
        assert_eq!(law.cuts[0].received, 1);
        assert_eq!(
            law.window(law.cuts[0], 102_000_000)
                .unwrap()
                .future()
                .count(),
            3
        );
        r.interrupt();
        r.push(104, 104, 104, book(99, 3), 0.);
        r.seal(106);
        assert_eq!(r.publish().events.last().unwrap().sequence, 104);
    }

    #[test]
    fn equal_millisecond_sizes_keep_commit_order_and_empty_windows() {
        let mut r = tape();
        for j in 1..=4 {
            r.push(10, j, j, book(99, j as i64), 0.);
        }
        r.seal(20);
        let law = r.publish();
        assert_eq!(law.cuts.len(), 4);
        for (j, c) in law.cuts.iter().enumerate() {
            let w = law.window(*c, 5_000_000).unwrap();
            assert_eq!(w.future().count(), 3 - j);
        }
    }
}
