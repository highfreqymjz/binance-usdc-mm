//! The simulated venue's order book: L3, price-time priority.
//!
//! Prices are integer ticks and quantities integer lots. Every resting order
//! has an identity, an owner and a place in its level's FIFO queue, so the
//! simulator knows the true queue position of its own orders; the strategy
//! never reads this book (it sees only what the feed delivers).
//!
//! Semantics:
//! - a post-only limit that would cross at arrival is rejected (venue GTX);
//! - any other limit that crosses matches against the opposite side at the
//!   resting prices, best first, and rests its remainder;
//! - market (IOC) orders fill what the book holds and report the rest as
//!   unfilled; nothing is mutated before the available depth is known;
//! - external cancellations remove external lots only; own orders are never
//!   touched by them. Under [`CancelLaw::Uniform`] (the default) the lots
//!   are drawn uniformly without replacement among the external lots of the
//!   level (the production cancellation law with zero age/rank odds); under
//!   [`CancelLaw::Tail`] they leave from the back of the queue, the
//!   pessimistic end for a resting own order (its queue advances by a
//!   cancellation only once nothing external is left behind it);
//! - cancelling an order that is no longer live returns `None`; it is a
//!   normal outcome (filled or already cancelled), not an error;
//! - an own aggressor never trades with an own resting order (self-trade
//!   prevention: own makers are skipped).

use crate::SimTime;
use mm_core::Result;
use mm_core::joint::numeric::Random;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Side {
    Bid,
    Ask,
}

impl Side {
    /// +1 for a bid (buy), -1 for an ask (sell).
    pub fn sign(self) -> i8 {
        match self {
            Side::Bid => 1,
            Side::Ask => -1,
        }
    }
    pub fn from_sign(sign: i8) -> Result<Self> {
        match sign {
            1 => Ok(Side::Bid),
            -1 => Ok(Side::Ask),
            _ => Err("side sign must be +1 or -1".into()),
        }
    }
    pub fn opposite(self) -> Self {
        match self {
            Side::Bid => Side::Ask,
            Side::Ask => Side::Bid,
        }
    }
}

/// Which external lots an external cancellation of a level removes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CancelLaw {
    /// Each external lot of the level equally likely.
    #[default]
    Uniform,
    /// From the back of the queue: lots behind own orders first.
    Tail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Owner {
    External,
    Own,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestingOrder {
    pub id: u64,
    pub owner: Owner,
    pub side: Side,
    pub price: i64,
    pub remaining: i64,
    pub born: SimTime,
}

/// One execution against a resting (maker) order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fill {
    /// Book-wide execution sequence, strictly increasing.
    pub seq: u64,
    pub time: SimTime,
    pub maker_id: u64,
    pub maker_owner: Owner,
    pub maker_side: Side,
    pub aggressor_owner: Owner,
    pub price: i64,
    pub quantity: i64,
}

impl Fill {
    /// The side of the order that took liquidity (buy aggressor = Bid).
    pub fn aggressor_side(&self) -> Side {
        self.maker_side.opposite()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reject {
    PostOnlyWouldCross,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Submission {
    Rejected(Reject),
    /// `rested` is the quantity left in the book after matching.
    Accepted {
        fills: Vec<Fill>,
        rested: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Execution {
    pub fills: Vec<Fill>,
    pub unfilled: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Book {
    bids: BTreeMap<i64, VecDeque<RestingOrder>>,
    asks: BTreeMap<i64, VecDeque<RestingOrder>>,
    /// Live order id -> (side, price).
    index: BTreeMap<u64, (Side, i64)>,
    next_fill_seq: u64,
}

impl Book {
    pub fn new() -> Self {
        Self::default()
    }

    fn side_mut(&mut self, side: Side) -> &mut BTreeMap<i64, VecDeque<RestingOrder>> {
        match side {
            Side::Bid => &mut self.bids,
            Side::Ask => &mut self.asks,
        }
    }

    fn side_ref(&self, side: Side) -> &BTreeMap<i64, VecDeque<RestingOrder>> {
        match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        }
    }

    pub fn best(&self, side: Side) -> Option<i64> {
        match side {
            Side::Bid => self.bids.last_key_value().map(|(p, _)| *p),
            Side::Ask => self.asks.first_key_value().map(|(p, _)| *p),
        }
    }

    /// Best price of a side with an external lot resting at it.
    pub fn best_external(&self, side: Side) -> Option<i64> {
        let has = |(p, l): (&i64, &VecDeque<RestingOrder>)| {
            l.iter().any(|o| o.owner == Owner::External).then_some(*p)
        };
        match side {
            Side::Bid => self.bids.iter().rev().find_map(has),
            Side::Ask => self.asks.iter().find_map(has),
        }
    }

    /// Best bid and ask; an error when a side is empty (the market is then
    /// undefined and the path must stop, not continue on a guess).
    pub fn touch(&self) -> Result<(i64, i64)> {
        let bid = self.best(Side::Bid).ok_or("simulated bid side exhausted")?;
        let ask = self.best(Side::Ask).ok_or("simulated ask side exhausted")?;
        if bid >= ask {
            return Err("simulated book crossed".into());
        }
        Ok((bid, ask))
    }

    pub fn is_live(&self, id: u64) -> bool {
        self.index.contains_key(&id)
    }

    pub fn order(&self, id: u64) -> Option<&RestingOrder> {
        let (side, price) = self.index.get(&id)?;
        self.side_ref(*side).get(price)?.iter().find(|o| o.id == id)
    }

    /// Total resting quantity (own and external) at a price.
    pub fn depth(&self, side: Side, price: i64) -> i64 {
        self.side_ref(side)
            .get(&price)
            .map_or(0, |l| l.iter().map(|o| o.remaining).sum())
    }

    pub fn external_depth(&self, side: Side, price: i64) -> i64 {
        self.side_ref(side).get(&price).map_or(0, |l| {
            l.iter()
                .filter(|o| o.owner == Owner::External)
                .map(|o| o.remaining)
                .sum()
        })
    }

    /// Levels best first as (price, total quantity, external quantity).
    pub fn levels(&self, side: Side) -> Vec<(i64, i64, i64)> {
        let summarize = |(p, l): (&i64, &VecDeque<RestingOrder>)| {
            let total = l.iter().map(|o| o.remaining).sum();
            let external = l
                .iter()
                .filter(|o| o.owner == Owner::External)
                .map(|o| o.remaining)
                .sum();
            (*p, total, external)
        };
        match side {
            Side::Bid => self.bids.iter().rev().map(summarize).collect(),
            Side::Ask => self.asks.iter().map(summarize).collect(),
        }
    }

    /// The orders of a level in queue order (front first).
    pub fn queue(&self, side: Side, price: i64) -> Vec<RestingOrder> {
        self.side_ref(side)
            .get(&price)
            .map_or_else(Vec::new, |l| l.iter().cloned().collect())
    }

    /// Quantity ahead of a live order in its level's FIFO queue.
    pub fn queue_ahead(&self, id: u64) -> Option<i64> {
        let (side, price) = self.index.get(&id)?;
        let level = self.side_ref(*side).get(price)?;
        let mut ahead = 0;
        for o in level {
            if o.id == id {
                return Some(ahead);
            }
            ahead += o.remaining;
        }
        None
    }

    fn crosses(&self, side: Side, price: i64) -> bool {
        match side {
            Side::Bid => self.best(Side::Ask).is_some_and(|a| price >= a),
            Side::Ask => self.best(Side::Bid).is_some_and(|b| price <= b),
        }
    }

    /// Submit a limit order. Invalid input (nonpositive price or quantity,
    /// a reused id) is an error; a post-only cross is a normal rejection.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_limit(
        &mut self,
        id: u64,
        owner: Owner,
        side: Side,
        price: i64,
        quantity: i64,
        post_only: bool,
        time: SimTime,
    ) -> Result<Submission> {
        if price <= 0 || quantity <= 0 {
            return Err("limit order needs positive price and quantity".into());
        }
        if self.index.contains_key(&id) {
            return Err("order id already live".into());
        }
        let mut fills = Vec::new();
        let mut left = quantity;
        if self.crosses(side, price) {
            if post_only {
                return Ok(Submission::Rejected(Reject::PostOnlyWouldCross));
            }
            let (f, unfilled) = self.take(owner, side, left, Some(price), time)?;
            fills = f;
            left = unfilled;
        }
        if left > 0 {
            self.side_mut(side)
                .entry(price)
                .or_default()
                .push_back(RestingOrder {
                    id,
                    owner,
                    side,
                    price,
                    remaining: left,
                    born: time,
                });
            self.index.insert(id, (side, price));
        }
        Ok(Submission::Accepted {
            fills,
            rested: left,
        })
    }

    /// Immediate-or-cancel aggression of `quantity` lots by a `side`
    /// aggressor (Bid lifts asks, Ask hits bids).
    pub fn market(
        &mut self,
        owner: Owner,
        side: Side,
        quantity: i64,
        time: SimTime,
    ) -> Result<Execution> {
        if quantity <= 0 {
            return Err("market order needs a positive quantity".into());
        }
        let (fills, unfilled) = self.take(owner, side, quantity, None, time)?;
        Ok(Execution { fills, unfilled })
    }

    /// Immediate-or-cancel limit aggression. Any quantity that cannot trade
    /// at `limit` or better expires instead of resting in the book.
    pub fn limit_ioc(
        &mut self,
        owner: Owner,
        side: Side,
        limit: i64,
        quantity: i64,
        time: SimTime,
    ) -> Result<Execution> {
        if limit <= 0 || quantity <= 0 {
            return Err("limit IOC needs a positive price and quantity".into());
        }
        let (fills, unfilled) = self.take(owner, side, quantity, Some(limit), time)?;
        Ok(Execution { fills, unfilled })
    }

    /// Match an aggressor against the opposite side, best price first and
    /// FIFO within a level, up to an optional limit price.
    fn take(
        &mut self,
        owner: Owner,
        side: Side,
        quantity: i64,
        limit: Option<i64>,
        time: SimTime,
    ) -> Result<(Vec<Fill>, i64)> {
        let maker_side = side.opposite();
        let prices: Vec<i64> = match maker_side {
            Side::Ask => self.asks.keys().copied().collect(),
            Side::Bid => self.bids.keys().rev().copied().collect(),
        };
        let mut left = quantity;
        let mut fills = Vec::new();
        let mut done = Vec::new();
        for price in prices {
            if left == 0 {
                break;
            }
            if let Some(l) = limit {
                let acceptable = match side {
                    Side::Bid => price <= l,
                    Side::Ask => price >= l,
                };
                if !acceptable {
                    break;
                }
            }
            let mut seq = self.next_fill_seq;
            let level = self
                .side_mut(maker_side)
                .get_mut(&price)
                .ok_or("missing level")?;
            for order in level.iter_mut() {
                if left == 0 {
                    break;
                }
                if owner == Owner::Own && order.owner == Owner::Own {
                    continue;
                }
                let n = left.min(order.remaining);
                order.remaining -= n;
                left -= n;
                seq = seq.checked_add(1).ok_or("book fill sequence overflow")?;
                fills.push(Fill {
                    seq,
                    time,
                    maker_id: order.id,
                    maker_owner: order.owner,
                    maker_side,
                    aggressor_owner: owner,
                    price,
                    quantity: n,
                });
                if order.remaining == 0 {
                    done.push(order.id);
                }
            }
            level.retain(|o| o.remaining > 0);
            if level.is_empty() {
                self.side_mut(maker_side).remove(&price);
            }
            self.next_fill_seq = seq;
        }
        for id in done {
            self.index.remove(&id);
        }
        Ok((fills, left))
    }

    /// Cancel a live order; `None` when it is no longer live.
    pub fn cancel(&mut self, id: u64) -> Option<i64> {
        let (side, price) = self.index.remove(&id)?;
        let book = self.side_mut(side);
        let level = book.get_mut(&price)?;
        let at = level.iter().position(|o| o.id == id)?;
        let order = level.remove(at)?;
        if level.is_empty() {
            book.remove(&price);
        }
        Some(order.remaining)
    }

    /// Remove `lots` external lots from one level, each removable lot equally
    /// likely (sampling without replacement). Own orders keep their quantity
    /// and their place in the queue. Asking for more than the level's external
    /// quantity is an error: the generator's mark law must be bounded by it.
    pub fn remove_external(
        &mut self,
        side: Side,
        price: i64,
        lots: i64,
        rng: &mut Random,
    ) -> Result<i64> {
        self.remove_external_with(side, price, lots, CancelLaw::Uniform, rng)
    }

    /// As [`Book::remove_external`] under the given law. `Tail` needs no
    /// randomness but draws (and discards) the same uniforms as `Uniform`,
    /// so the generating process's stream stays aligned across laws and
    /// the two ends are compared on the same market seeds.
    pub fn remove_external_with(
        &mut self,
        side: Side,
        price: i64,
        lots: i64,
        law: CancelLaw,
        rng: &mut Random,
    ) -> Result<i64> {
        if lots <= 0 {
            return Err("external removal needs a positive quantity".into());
        }
        let available = self.external_depth(side, price);
        if lots > available {
            return Err("external removal exceeds the level's external quantity".into());
        }
        let book = self.side_mut(side);
        let level = book.get_mut(&price).ok_or("missing level")?;
        match law {
            CancelLaw::Uniform => {
                let mut pool = available;
                for _ in 0..lots {
                    let mut u = ((rng.uniform() * pool as f64).floor() as i64).min(pool - 1);
                    for order in level.iter_mut().filter(|o| o.owner == Owner::External) {
                        if u < order.remaining {
                            order.remaining -= 1;
                            break;
                        }
                        u -= order.remaining;
                    }
                    pool -= 1;
                }
            }
            CancelLaw::Tail => {
                for _ in 0..lots {
                    rng.uniform();
                }
                let mut left = lots;
                for order in level
                    .iter_mut()
                    .rev()
                    .filter(|o| o.owner == Owner::External)
                {
                    let n = left.min(order.remaining);
                    order.remaining -= n;
                    left -= n;
                    if left == 0 {
                        break;
                    }
                }
            }
        }
        let mut gone = Vec::new();
        level.retain(|o| {
            if o.remaining == 0 {
                gone.push(o.id);
                false
            } else {
                true
            }
        });
        if level.is_empty() {
            book.remove(&price);
        }
        for id in gone {
            self.index.remove(&id);
        }
        Ok(lots)
    }

    /// Remove every external order of `side` priced more than `window` ticks
    /// behind that side's best price; returns the removed quantity. Own
    /// orders are kept.
    pub fn prune_external_beyond(&mut self, side: Side, window: i64) -> i64 {
        let Some(best) = self.best(side) else {
            return 0;
        };
        let far: Vec<i64> = self
            .side_ref(side)
            .keys()
            .copied()
            .filter(|p| match side {
                Side::Bid => *p < best - window,
                Side::Ask => *p > best + window,
            })
            .collect();
        let mut removed = 0;
        let mut gone = Vec::new();
        let book = self.side_mut(side);
        for p in far {
            if let Some(level) = book.get_mut(&p) {
                level.retain(|o| {
                    if o.owner == Owner::External {
                        removed += o.remaining;
                        gone.push(o.id);
                        false
                    } else {
                        true
                    }
                });
                if level.is_empty() {
                    book.remove(&p);
                }
            }
        }
        for id in gone {
            self.index.remove(&id);
        }
        removed
    }

    /// Live own orders.
    pub fn own_orders(&self) -> Vec<RestingOrder> {
        self.bids
            .values()
            .chain(self.asks.values())
            .flatten()
            .filter(|o| o.owner == Owner::Own)
            .cloned()
            .collect()
    }

    pub fn live_orders(&self) -> usize {
        self.index.len()
    }

    /// Internal consistency: index matches the levels, no empty levels or
    /// orders, the book is not crossed.
    pub fn check(&self) -> Result<()> {
        let mut seen = 0usize;
        for (side, book) in [(Side::Bid, &self.bids), (Side::Ask, &self.asks)] {
            for (p, l) in book {
                if l.is_empty() {
                    return Err("empty level kept".into());
                }
                for o in l {
                    if o.remaining <= 0 || o.price != *p || o.side != side {
                        return Err("inconsistent resting order".into());
                    }
                    if self.index.get(&o.id) != Some(&(side, *p)) {
                        return Err("order index out of step".into());
                    }
                    seen += 1;
                }
            }
        }
        if seen != self.index.len() {
            return Err("order index has dead entries".into());
        }
        if let (Some(b), Some(a)) = (self.best(Side::Bid), self.best(Side::Ask))
            && b >= a
        {
            return Err("book crossed".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book() -> Book {
        let mut b = Book::new();
        let t = SimTime(0);
        let mut id = 1;
        for i in 0..3 {
            for side in [Side::Bid, Side::Ask] {
                let price = if side == Side::Bid { 99 - i } else { 101 + i };
                b.submit_limit(id, Owner::External, side, price, 10, true, t)
                    .unwrap();
                id += 1;
            }
        }
        b
    }

    #[test]
    fn cancelling_a_dead_order_is_reported_not_an_error() {
        let mut b = book();
        assert_eq!(b.cancel(1), Some(10));
        assert_eq!(b.cancel(1), None);
        // A filled order is not live either.
        let e = b
            .market(Owner::External, Side::Bid, 10, SimTime(1))
            .unwrap();
        assert_eq!(e.unfilled, 0);
        assert_eq!(b.cancel(e.fills[0].maker_id), None);
        b.check().unwrap();
    }

    #[test]
    fn crossing_external_limit_matches_then_rests() {
        let mut b = book();
        // Sell 15 at 98: takes 10 at 99 and 5 at 98, rests nothing.
        let s = b
            .submit_limit(100, Owner::External, Side::Ask, 98, 15, false, SimTime(1))
            .unwrap();
        let Submission::Accepted { fills, rested } = s else {
            panic!("rejected")
        };
        assert_eq!(rested, 0);
        assert_eq!(
            fills
                .iter()
                .map(|f| (f.price, f.quantity))
                .collect::<Vec<_>>(),
            vec![(99, 10), (98, 5)]
        );
        assert_eq!(fills[0].aggressor_side(), Side::Ask);
        // Sell 30 at 98 now: 5 left at 98, then rests 25 at 98.
        let s = b
            .submit_limit(101, Owner::External, Side::Ask, 98, 30, false, SimTime(2))
            .unwrap();
        assert!(matches!(s, Submission::Accepted { rested: 25, .. }));
        assert_eq!(b.touch().unwrap(), (97, 98));
        b.check().unwrap();
    }

    #[test]
    fn post_only_cross_is_rejected_without_change() {
        let mut b = book();
        let before = b.levels(Side::Ask);
        let s = b
            .submit_limit(100, Owner::Own, Side::Bid, 101, 1, true, SimTime(1))
            .unwrap();
        assert_eq!(s, Submission::Rejected(Reject::PostOnlyWouldCross));
        assert_eq!(b.levels(Side::Ask), before);
        assert!(!b.is_live(100));
    }

    #[test]
    fn own_order_joins_the_back_and_is_served_in_fifo_order() {
        let mut b = book();
        b.submit_limit(50, Owner::Own, Side::Ask, 101, 4, true, SimTime(1))
            .unwrap();
        b.submit_limit(51, Owner::External, Side::Ask, 101, 3, true, SimTime(2))
            .unwrap();
        assert_eq!(b.queue_ahead(50), Some(10));
        let e = b
            .market(Owner::External, Side::Bid, 12, SimTime(3))
            .unwrap();
        let own: i64 = e
            .fills
            .iter()
            .filter(|f| f.maker_owner == Owner::Own)
            .map(|f| f.quantity)
            .sum();
        assert_eq!(own, 2);
        assert_eq!(b.order(50).unwrap().remaining, 2);
        assert_eq!(b.queue_ahead(50), Some(0));
        assert!(e.fills.windows(2).all(|w| w[0].seq < w[1].seq));
    }

    #[test]
    fn external_removal_never_touches_own_orders() {
        let mut b = book();
        b.submit_limit(50, Owner::Own, Side::Bid, 99, 7, true, SimTime(1))
            .unwrap();
        b.submit_limit(51, Owner::External, Side::Bid, 99, 5, true, SimTime(2))
            .unwrap();
        let mut rng = Random::new(7);
        assert!(b.remove_external(Side::Bid, 99, 16, &mut rng).is_err());
        b.remove_external(Side::Bid, 99, 15, &mut rng).unwrap();
        assert_eq!(b.depth(Side::Bid, 99), 7);
        assert_eq!(b.order(50).unwrap().remaining, 7);
        assert_eq!(b.queue_ahead(50), Some(0));
        b.check().unwrap();
    }

    /// Removal draws lots uniformly: with two external orders of 1 and 3 lots,
    /// one removed lot comes from the first with probability 1/4.
    #[test]
    fn external_removal_is_uniform_over_lots() {
        let mut rng = Random::new(11);
        let mut first = 0;
        let n = 20_000;
        for _ in 0..n {
            let mut b = Book::new();
            b.submit_limit(1, Owner::External, Side::Bid, 10, 1, true, SimTime(0))
                .unwrap();
            b.submit_limit(2, Owner::External, Side::Bid, 10, 3, true, SimTime(0))
                .unwrap();
            b.remove_external(Side::Bid, 10, 1, &mut rng).unwrap();
            if !b.is_live(1) {
                first += 1;
            }
        }
        let p = first as f64 / n as f64;
        // Binomial sd = sqrt(0.25 * 0.75 / n) ~ 0.003.
        assert!((p - 0.25).abs() < 0.015, "{p}");
    }

    /// The pessimistic end of the cancellation law: external lots leave
    /// from the back of the queue, so the quantity ahead of an own order
    /// shrinks only once everything behind it has gone.
    #[test]
    fn tail_cancellation_removes_lots_behind_own_orders_first() {
        let mut b = Book::new();
        let t = SimTime(0);
        b.submit_limit(1, Owner::External, Side::Bid, 10, 10, true, t)
            .unwrap();
        b.submit_limit(50, Owner::Own, Side::Bid, 10, 1, true, t)
            .unwrap();
        b.submit_limit(2, Owner::External, Side::Bid, 10, 3, true, t)
            .unwrap();
        b.submit_limit(3, Owner::External, Side::Bid, 10, 2, true, t)
            .unwrap();
        let mut rng = Random::new(5);
        b.remove_external_with(Side::Bid, 10, 5, CancelLaw::Tail, &mut rng)
            .unwrap();
        assert_eq!(b.queue_ahead(50), Some(10));
        assert!(!b.is_live(2) && !b.is_live(3));
        b.remove_external_with(Side::Bid, 10, 2, CancelLaw::Tail, &mut rng)
            .unwrap();
        assert_eq!(b.queue_ahead(50), Some(8));
        assert_eq!(b.order(50).unwrap().remaining, 1);
        b.check().unwrap();
        // The uniform law is the default and is what `remove_external` does.
        assert_eq!(CancelLaw::default(), CancelLaw::Uniform);
    }

    #[test]
    fn market_order_beyond_depth_fills_what_exists_and_reports_the_rest() {
        let mut b = book();
        let e = b
            .market(Owner::External, Side::Bid, 45, SimTime(1))
            .unwrap();
        assert_eq!(e.unfilled, 15);
        assert_eq!(e.fills.iter().map(|f| f.quantity).sum::<i64>(), 30);
        assert!(b.best(Side::Ask).is_none());
        assert!(b.touch().is_err());
        b.check().unwrap();
    }

    #[test]
    fn own_aggressor_skips_own_resting_orders() {
        let mut b = book();
        b.submit_limit(50, Owner::Own, Side::Ask, 101, 5, true, SimTime(1))
            .unwrap();
        let e = b.market(Owner::Own, Side::Bid, 12, SimTime(2)).unwrap();
        assert!(e.fills.iter().all(|f| f.maker_owner == Owner::External));
        assert_eq!(b.order(50).unwrap().remaining, 5);
    }

    #[test]
    fn pruning_keeps_own_orders() {
        let mut b = book();
        b.submit_limit(50, Owner::Own, Side::Bid, 90, 1, true, SimTime(1))
            .unwrap();
        b.submit_limit(51, Owner::External, Side::Bid, 90, 1, true, SimTime(1))
            .unwrap();
        assert_eq!(b.prune_external_beyond(Side::Bid, 2), 1);
        assert!(b.is_live(50));
        assert!(!b.is_live(51));
        b.check().unwrap();
    }
}
