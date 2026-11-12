//! Market world generator.
//!
//! Holds the simulated limit order book, trader orders, market state and the
//! matching engine. Generates latent discrete events per the DES contract.

use crate::{
    SimTime,
    matching::{ConsumeOutcome, Fill, MatchingEngine, Order, Owner, Side},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use trading_types::Result;

/// Simulated market state visible to the public feed (aggregated L2).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MarketView {
    pub bids: BTreeMap<i64, i64>, // price -> external quantity
    pub asks: BTreeMap<i64, i64>,
    pub reference: f64,
    pub mark_price: f64,
    pub last_trade_price: Option<i64>,
    pub time: SimTime,
}

/// One simulated order tracked by the world (hidden from public L2 if own).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedOrder {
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

/// The simulated market world: matching engine plus market state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct World {
    pub engine: MatchingEngine,
    pub view: MarketView,
    pub tracked: BTreeMap<(u64, u64), TrackedOrder>,
    pub next_id: u64,
    pub time: SimTime,
    /// Public trade tape (aggregate).
    pub tape: Vec<PublicTrade>,
    /// Cumulative external volume per price/side for queue statistics.
    pub external_volume: BTreeMap<(i64, Side), i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicTrade {
    pub time: SimTime,
    pub side: Side,
    pub price: i64,
    pub quantity: i64,
}

impl World {
    pub fn new(reference: f64, mark_price: f64, time: SimTime) -> Result<Self> {
        if reference <= 0.0 || mark_price <= 0.0 {
            return Err("invalid market prices".into());
        }
        let mut bids = BTreeMap::new();
        let mut asks = BTreeMap::new();
        let mut engine = MatchingEngine::new();
        // Seed a symmetric book around the reference.
        let half_spread: i64 = 1;
        let best_bid = (reference as i64) - half_spread;
        let best_ask = (reference as i64) + half_spread;
        for i in 0..10i64 {
            let bid_price = best_bid - i * 2;
            let ask_price = best_ask + i * 2;
            let bid_order = Order::new(
                (1000 + i) as u64,
                0,
                Side::Bid,
                bid_price,
                100,
                Owner::External,
                time,
            )?;
            let ask_order = Order::new(
                (1010 + i) as u64,
                0,
                Side::Ask,
                ask_price,
                100,
                Owner::External,
                time,
            )?;
            engine.seed_order(bid_order)?;
            engine.seed_order(ask_order)?;
            bids.insert(bid_price, 100);
            asks.insert(ask_price, 100);
        }
        Ok(Self {
            engine,
            view: MarketView {
                bids,
                asks,
                reference,
                mark_price,
                last_trade_price: None,
                time,
            },
            tracked: BTreeMap::new(),
            next_id: 1000 + 20,
            time,
            tape: Vec::new(),
            external_volume: BTreeMap::new(),
        })
    }
    pub fn time(&self) -> SimTime {
        self.time
    }

    pub fn set_time(&mut self, t: SimTime) {
        self.time = t;
        self.engine.set_time(t);
        self.view.time = t;
    }

    /// Post a simulated external limit order into the matching engine.
    pub fn post_external(
        &mut self,
        side: Side,
        price: i64,
        quantity: i64,
        posted_at: SimTime,
    ) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let key = (id, 0);
        let order = Order::new(id, 0, side, price, quantity, Owner::External, posted_at)?;
        self.engine.post(order)?;
        self.tracked.insert(
            key,
            TrackedOrder {
                id,
                generation: 0,
                side,
                price,
                quantity,
                remaining: quantity,
                owner: Owner::External,
                posted_at,
                active: true,
            },
        );
        *self.view.level_mut(side)?.entry(price).or_insert(0) += quantity;
        Ok(id)
    }

    /// Post a simulated own order. Known to the simulator (hidden queue position)
    /// but delivered to the core only via private ACK/fill.
    pub fn post_own(
        &mut self,
        side: Side,
        price: i64,
        quantity: i64,
        generation: u64,
        posted_at: SimTime,
    ) -> Result<(u64, u64)> {
        let id = self.next_id;
        self.next_id += 1;
        let key = (id, generation);
        let order = Order::new(id, generation, side, price, quantity, Owner::Own, posted_at)?;
        self.engine.post(order)?;
        self.tracked.insert(
            key,
            TrackedOrder {
                id,
                generation,
                side,
                price,
                quantity,
                remaining: quantity,
                owner: Owner::Own,
                posted_at,
                active: true,
            },
        );
        // Own orders do NOT appear in the public L2 view.
        Ok((id, generation))
    }

    /// Cancel a tracked order at the exchange. Returns remaining quantity that
    /// was cancelled (not yet filled).
    pub fn cancel(&mut self, id: u64, generation: u64) -> Result<i64> {
        let remaining = self.engine.cancel(id, generation)?;
        if let Some(t) = self.tracked.get_mut(&(id, generation)) {
            t.active = false;
        }
        // Remove cancelled quantity from public depth if it was external.
        if let Some(t) = self.tracked.get(&(id, generation))
            && t.owner == Owner::External
        {
            let level = self.view.level_mut(t.side)?;
            let q = level.get(&t.price).copied().unwrap_or(0);
            let new_q = q.saturating_sub(remaining);
            if new_q == 0 {
                level.remove(&t.price);
            } else {
                level.insert(t.price, new_q);
            }
        }
        self.time = self.engine.time();
        Ok(remaining)
    }

    /// Consume quantity against the book (aggressive external flow or own
    /// marketable order). Returns fills including owner so the world can track
    /// own execution.
    pub fn consume(&mut self, side: Side, quantity: i64, time: SimTime) -> Result<ConsumeOutcome> {
        let outcome = self.engine.consume(side, quantity, time)?;
        self.apply_fills(&outcome.fills, time);
        self.time = time;
        Ok(outcome)
    }

    fn apply_fills(&mut self, fills: &[Fill], time: SimTime) {
        for f in fills {
            // Update public depth: reduce external remaining at the fill price.
            if f.owner == Owner::External {
                if let Ok(level) = self.view.level_mut(f.side) {
                    let q = level.get(&f.price).copied().unwrap_or(0);
                    let new_q = q.saturating_sub(f.quantity);
                    if new_q == 0 {
                        level.remove(&f.price);
                    } else {
                        level.insert(f.price, new_q);
                    }
                }
                *self.external_volume.entry((f.price, f.side)).or_default() += f.quantity;
            }
            // Update tracked own order remaining.
            if f.owner == Owner::Own
                && let Some(t) = self.tracked.get_mut(&(f.order_id, 0))
            {
                t.remaining = t.remaining.saturating_sub(f.quantity);
                if t.remaining == 0 {
                    t.active = false;
                }
            }
            self.view.last_trade_price = Some(f.price);
            self.tape.push(PublicTrade {
                time,
                side: f.side,
                price: f.price,
                quantity: f.quantity,
            });
        }
        self.view.time = time;
    }

    /// Aggregate public L2 view (external quantity only).
    pub fn public_view(&self) -> &MarketView {
        &self.view
    }

    /// True queue-ahead quantity for an own order at its price (external
    /// orders ahead in FIFO). Hidden information used by the simulator to
    /// compute realistic fill probabilities.
    pub fn queue_ahead(&self, id: u64, generation: u64) -> Option<i64> {
        let t = self.tracked.get(&(id, generation))?;
        self.engine.queue_ahead(id, generation, t.side, t.price)
    }

    /// Reference/mid price for the world.
    pub fn mid(&self) -> Result<f64> {
        self.engine.mid()
    }

    pub fn best_bid_ask(&self) -> Result<(i64, i64)> {
        self.engine.best_bid_ask()
    }

    pub fn own_remaining(&self, id: u64, generation: u64) -> Option<i64> {
        self.tracked.get(&(id, generation)).map(|t| t.remaining)
    }

    pub fn all_orders(&self) -> &BTreeMap<(u64, u64), TrackedOrder> {
        &self.tracked
    }

    pub fn engine_fills(&self) -> &[Fill] {
        self.engine.all_fills()
    }

    /// Apply a generated event to the world (market moves). This is the single
    /// point where latent DES events become simulated matching-engine state.
    pub fn apply(&mut self, event: &crate::Event) -> Result<()> {
        use crate::EventKind;
        let side = Side::from_i8(event.side)?;
        match event.kind {
            EventKind::Add => {
                self.post_external(side, event.price, event.quantity, event.t)?;
            }
            EventKind::Cancel => {
                // Cancel any tracked external order at the best level on that side.
                let (bid, ask) = self.best_bid_ask()?;
                let price = if event.side == 1 { bid } else { ask };
                if let Some(((id, r#gen), _)) = self.all_orders().iter().find(|((_, _), o)| {
                    o.owner == Owner::External && o.side == side && o.price == price
                }) {
                    self.cancel(*id, *r#gen)?;
                }
            }
            EventKind::Trade => {
                self.consume(side, event.quantity, event.t)?;
            }
            EventKind::Amend
            | EventKind::LevelExhausted
            | EventKind::TraderArrival
            | EventKind::TraderEffective => {}
        }
        Ok(())
    }
}

impl MarketView {
    fn level_mut(&mut self, side: Side) -> Result<&mut BTreeMap<i64, i64>> {
        match side {
            Side::Bid => Ok(&mut self.bids),
            Side::Ask => Ok(&mut self.asks),
        }
    }
}
