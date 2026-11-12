//! Synthetic exchange matching engine.
//!
//! Price-time priority L3 matching, independent of the production `Book`.
//! Own orders carry identity so the simulator knows true queue position; the
//! trading core only sees public L2/private delivery, matching venue semantics.

use crate::{Event, SimTime};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use trading_types::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Side {
    Bid,
    Ask,
}

impl Side {
    pub fn from_i8(s: i8) -> Result<Self> {
        match s {
            1 => Ok(Side::Bid),
            -1 => Ok(Side::Ask),
            _ => Err("invalid side".into()),
        }
    }
    pub fn as_i8(self) -> i8 {
        match self {
            Side::Bid => 1,
            Side::Ask => -1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    pub id: u64,
    pub generation: u64,
    pub side: Side,
    pub price: i64,
    pub quantity: i64,
    pub remaining: i64,
    pub owner: Owner,
    pub posted_at: SimTime,
    pub active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Owner {
    External,
    Own,
}

impl Order {
    pub fn new(
        id: u64,
        generation: u64,
        side: Side,
        price: i64,
        quantity: i64,
        owner: Owner,
        posted_at: SimTime,
    ) -> Result<Self> {
        if quantity <= 0 || price <= 0 {
            return Err("invalid simulated order".into());
        }
        Ok(Self {
            id,
            generation,
            side,
            price,
            quantity,
            remaining: quantity,
            owner,
            posted_at,
            active: true,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fill {
    pub order_id: u64,
    pub owner: Owner,
    pub side: Side,
    pub price: i64,
    pub quantity: i64,
    pub time: SimTime,
}

/// Fill outcome for a consumable quantity walking the book.
pub struct ConsumeOutcome {
    pub fills: Vec<Fill>,
    pub traded: i64,
}

/// Price levels returned by [`MatchingEngine::books`].
type Books<'a> = (&'a BTreeMap<i64, Vec<Order>>, &'a BTreeMap<i64, Vec<Order>>);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatchingEngine {
    /// Price -> FIFO queue of orders at that price.
    bids: BTreeMap<i64, Vec<Order>>,
    asks: BTreeMap<i64, Vec<Order>>,
    /// All live orders keyed by identity for cancellation/lookup.
    live: BTreeSet<(u64, u64)>,
    fills: Vec<Fill>,
    next_fill_seq: u64,
    time: SimTime,
}

impl MatchingEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn time(&self) -> SimTime {
        self.time
    }

    pub fn set_time(&mut self, t: SimTime) {
        self.time = t;
    }

    /// Accept a post-only limit order. Rejects if it would immediately cross
    /// the spread (taking liquidity), per post-only venue semantics.
    pub fn post(&mut self, order: Order) -> Result<()> {
        let key = (order.id, order.generation);
        if self.live.contains(&key) {
            return Err("duplicate order id/generation".into());
        }
        let (best_bid, best_ask) = self.best_bid_ask()?;
        let cross = match order.side {
            Side::Bid => order.price >= best_ask,
            Side::Ask => order.price <= best_bid,
        };
        if cross {
            return Err("post-only order would cross the spread".into());
        }
        let book = match order.side {
            Side::Bid => &mut self.bids,
            Side::Ask => &mut self.asks,
        };
        book.entry(order.price).or_default().push(order);
        self.live.insert(key);
        Ok(())
    }

    /// Seed an order without spread validation (for bootstrap only).
    pub fn seed_order(&mut self, order: Order) -> Result<()> {
        let key = (order.id, order.generation);
        if self.live.contains(&key) {
            return Err("duplicate order id/generation".into());
        }
        let book = match order.side {
            Side::Bid => &mut self.bids,
            Side::Ask => &mut self.asks,
        };
        book.entry(order.price).or_default().push(order);
        self.live.insert(key);
        Ok(())
    }

    /// Cancel an order and return the remaining quantity that was cancelled.
    /// Cancellation that arrives after a fill at the exchange does not undo
    /// the fill.
    pub fn cancel(&mut self, id: u64, generation: u64) -> Result<i64> {
        let key = (id, generation);
        if !self.live.contains(&key) {
            return Err("unknown order".into());
        }
        let mut found_price = None;
        let mut found_idx = None;
        let mut found_side = None;
        for (price, level) in self.bids.iter().chain(self.asks.iter()) {
            if let Some(idx) = level
                .iter()
                .position(|o| o.id == id && o.generation == generation)
            {
                found_price = Some(*price);
                found_idx = Some(idx);
                found_side = Some(Side::Bid);
                break;
            }
        }
        for (price, level) in self.asks.iter() {
            if let Some(idx) = level
                .iter()
                .position(|o| o.id == id && o.generation == generation)
            {
                found_price = Some(*price);
                found_idx = Some(idx);
                found_side = Some(Side::Ask);
                break;
            }
        }
        let price = found_price.ok_or_else(|| "unknown order".to_string())?;
        let idx = found_idx.ok_or_else(|| "unknown order".to_string())?;
        let side = found_side.ok_or_else(|| "unknown order".to_string())?;
        let book = match side {
            Side::Bid => &mut self.bids,
            Side::Ask => &mut self.asks,
        };
        let level = book
            .get_mut(&price)
            .ok_or_else(|| "missing level".to_string())?;
        let remaining = level[idx].remaining;
        level[idx].active = false;
        level.retain(|o| o.active);
        book.retain(|_, l| !l.is_empty());
        self.live.remove(&key);
        Ok(remaining)
    }

    /// Consume quantity against the book at price-time priority. Own fills are
    /// recorded with Owner::Own so the simulator tracks true execution.
    pub fn consume(&mut self, side: Side, quantity: i64, time: SimTime) -> Result<ConsumeOutcome> {
        if quantity <= 0 {
            return Err("nonpositive consumption".into());
        }
        let book = match side {
            Side::Bid => &mut self.asks, // A bid consumes asks (lifts offers)
            Side::Ask => &mut self.bids, // An ask consumes bids (hits bids)
        };
        let mut left = quantity;
        let mut fills = Vec::new();
        let mut traded = 0i64;

        // Walk from the best price outward.
        let prices: Vec<i64> = match side {
            Side::Bid => book.keys().copied().collect(), // ascending asks
            Side::Ask => book.keys().rev().copied().collect(), // descending bids
        };

        for price in prices {
            if left == 0 {
                break;
            }
            let level = book.get_mut(&price).ok_or("missing queue")?;
            for order in level.iter_mut() {
                if !order.active || left == 0 {
                    break;
                }
                let take = left.min(order.remaining);
                order.remaining -= take;
                left -= take;
                traded += take;
                self.next_fill_seq += 1;
                let fill = Fill {
                    order_id: order.id,
                    owner: order.owner,
                    side: order.side,
                    price,
                    quantity: take,
                    time,
                };
                self.fills.push(fill.clone());
                fills.push(fill);
                if order.remaining == 0 {
                    order.active = false;
                }
            }
            level.retain(|o| o.active);
            book.retain(|_, l| !l.is_empty());
        }

        if left > 0 {
            return Err("consumption reaches unknown depth: expand support".into());
        }
        self.time = time;
        Ok(ConsumeOutcome { fills, traded })
    }

    /// Returns true if the book is crossed (invalid state).
    pub fn best_bid_ask(&self) -> Result<(i64, i64)> {
        let bid = *self.bids.last_key_value().ok_or("no bids")?.0;
        let ask = *self.asks.first_key_value().ok_or("no asks")?.0;
        if bid >= ask {
            return Err("crossed book".into());
        }
        Ok((bid, ask))
    }

    pub fn mid(&self) -> Result<f64> {
        let (b, a) = self.best_bid_ask()?;
        Ok(b as f64 * 0.5 + a as f64 * 0.5)
    }

    pub fn depth(&self, side: Side, price: i64) -> Result<i64> {
        let book = match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        };
        Ok(book
            .get(&price)
            .map(|l| l.iter().map(|o| o.remaining).sum())
            .unwrap_or(0))
    }

    /// Aggregate external depth at a price (for queue statistics).
    pub fn external_depth(&self, side: Side, price: i64) -> i64 {
        let book = match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        };
        book.get(&price)
            .map(|l| {
                l.iter()
                    .filter(|o| o.owner == Owner::External)
                    .map(|o| o.remaining)
                    .sum()
            })
            .unwrap_or(0)
    }

    pub fn own_remaining(&self, id: u64, generation: u64) -> Option<i64> {
        for book in [&self.bids, &self.asks] {
            for level in book.values() {
                for o in level {
                    if o.id == id && o.generation == generation && o.active {
                        return Some(o.remaining);
                    }
                }
            }
        }
        None
    }

    pub fn all_fills(&self) -> &[Fill] {
        &self.fills
    }

    pub fn order_count(&self) -> usize {
        self.live.len()
    }

    /// Returns the bid and ask books (price -> orders) for queue statistics.
    pub fn books(&self) -> Books<'_> {
        (&self.bids, &self.asks)
    }

    /// Known order keys for observation consistency (matches `Market.knows`).
    pub fn known_keys(&self) -> BTreeSet<(u64, u64)> {
        self.live.clone()
    }

    /// Compute true queue-ahead external quantity for an own order at its price.
    pub fn queue_ahead(&self, id: u64, generation: u64, side: Side, price: i64) -> Option<i64> {
        let book = match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        };
        let level = book.get(&price)?;
        let mut ahead = 0i64;
        for o in level {
            if o.id == id && o.generation == generation {
                break;
            }
            if o.owner == Owner::External {
                ahead += o.remaining;
            }
        }
        Some(ahead)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchResult {
    pub event: Event,
    pub fills: Vec<Fill>,
    pub traded: i64,
    pub consumed: bool,
}
