//! `ExecutionBelief::condition` (final design §5, §14.2): the low-dimensional
//! conditional execution state of each own passive order — its actual
//! remaining quantity and generation, the enclosure of the external
//! quantity ahead of it in the same-price FIFO, and whether a command is
//! unresolved. Queue position is never an exchange fact: the enclosure
//! tightens only from committed aggregate trades, committed depth and the
//! identified service fraction.
use super::interval::Interval;
use super::model::ExecutionLaw;
use crate::Result;
use crate::facts::{Book, PublicTrade};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One own order as the kernel sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderBelief {
    pub order_id: u64,
    pub generation: u64,
    /// +1 a bid, −1 an ask.
    pub side: i8,
    pub price_ticks: i64,
    pub remaining_lots: i64,
    /// External lots ahead of the order at its price: an enclosure.
    pub queue_ahead_lots: Interval,
    /// The order is confirmed resting at the venue (a placement that is
    /// still pending or unknown is reachable exposure, not a resting quote).
    pub resting: bool,
    /// A cancel or amendment of this order is unresolved.
    pub command_pending: bool,
    pub reduce_only: bool,
}

/// The execution belief over all own active orders.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionBelief {
    pub orders: BTreeMap<u64, OrderBelief>,
    pub updated_ns: u64,
}

/// The authoritative order facts the belief is conditioned on, read from
/// the Core's order and command tables by the engine.
pub struct OrderFact {
    pub order_id: u64,
    pub generation: u64,
    pub side: i8,
    pub price_atoms: i64,
    pub remaining_atoms: i64,
    pub resting: bool,
    pub command_pending: bool,
    pub reduce_only: bool,
}

impl ExecutionBelief {
    /// Bring the belief in step with the authoritative orders: orders that
    /// left (terminal) are dropped, new resting orders start with the
    /// displayed external depth at their price as the quantity ahead, and
    /// every order's upper bound is capped by the external depth now
    /// displayed at its price (what is behind cannot be ahead).
    pub fn condition(
        &mut self,
        facts: impl IntoIterator<Item = OrderFact>,
        book: &Book,
        own_displayed: &BTreeMap<(i64, i64), i128>,
        tick: i64,
        lot: i64,
        now_ns: u64,
    ) -> Result<()> {
        if tick <= 0 || lot <= 0 {
            return Err("invalid units".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for fact in facts {
            if fact.price_atoms <= 0
                || fact.price_atoms % tick != 0
                || fact.remaining_atoms < 0
                || fact.remaining_atoms % lot != 0
                || ![-1, 1].contains(&fact.side)
            {
                return Err("order fact off tick or lot".into());
            }
            seen.insert(fact.order_id);
            let price_ticks = fact.price_atoms / tick;
            let remaining_lots = fact.remaining_atoms / lot;
            let external = external_depth_lots(book, own_displayed, fact.side, fact.price_atoms, lot);
            match self.orders.get_mut(&fact.order_id) {
                Some(belief) if belief.generation == fact.generation => {
                    belief.remaining_lots = remaining_lots;
                    belief.resting = fact.resting;
                    belief.command_pending = fact.command_pending;
                    belief.price_ticks = price_ticks;
                    if let Some(external) = external {
                        belief.queue_ahead_lots = cap_ahead(belief.queue_ahead_lots, external)?;
                    }
                }
                _ => {
                    // A new order or a new generation (an amendment loses
                    // priority): everything displayed at the price is ahead.
                    let ahead = match external {
                        Some(external) => Interval::point(external as f64),
                        None => Interval::point(0.0),
                    };
                    self.orders.insert(
                        fact.order_id,
                        OrderBelief {
                            order_id: fact.order_id,
                            generation: fact.generation,
                            side: fact.side,
                            price_ticks,
                            remaining_lots,
                            queue_ahead_lots: ahead,
                            resting: fact.resting,
                            command_pending: fact.command_pending,
                            reduce_only: fact.reduce_only,
                        },
                    );
                }
            }
        }
        self.orders.retain(|id, _| seen.contains(id));
        self.updated_ns = now_ns;
        Ok(())
    }
    /// A committed aggregate trade serves the FIFO at its price on the
    /// passive side it consumed: an own order at that price has at most
    /// `service_fraction × nq` fewer external lots ahead (the identified
    /// share), at least none; an own order at a better price than the trade
    /// was reachable before it and keeps its enclosure (its own fills are
    /// private facts, never inferred here).
    pub fn observe_trade(&mut self, trade: &PublicTrade, law: &ExecutionLaw, tick: i64, lot: i64) -> Result<()> {
        if tick <= 0 || lot <= 0 || trade.price <= 0 || trade.price % tick != 0 {
            return Err("aggregate trade off tick".into());
        }
        let served_lots = trade
            .normal_quantity
            .unwrap_or(trade.quantity)
            .max(0)
            / lot;
        let passive_side: i8 = -trade.side;
        let price_ticks = trade.price / tick;
        for belief in self.orders.values_mut() {
            if belief.side != passive_side || !belief.resting || belief.price_ticks != price_ticks {
                continue;
            }
            let served = Interval::point(served_lots as f64).mul(law.service_fraction)?;
            let ahead = belief.queue_ahead_lots.sub(served)?;
            belief.queue_ahead_lots = Interval::new(ahead.lower.max(0.0), ahead.upper.max(0.0))?;
        }
        Ok(())
    }
    pub fn on_side(&self, side: i8) -> impl Iterator<Item = &OrderBelief> + '_ {
        self.orders.values().filter(move |o| o.side == side && o.remaining_lots > 0)
    }
}

fn cap_ahead(ahead: Interval, external_lots: i64) -> Result<Interval> {
    let cap = external_lots.max(0) as f64;
    Interval::new(ahead.lower.min(cap).max(0.0), ahead.upper.min(cap).max(0.0))
}

/// Displayed external lots at `price` on `side` (+1 bids, −1 asks): the
/// canonical level less own displayed quantity. None outside coverage.
pub fn external_depth_lots(
    book: &Book,
    own_displayed: &BTreeMap<(i64, i64), i128>,
    side: i8,
    price_atoms: i64,
    lot: i64,
) -> Option<i64> {
    if book.invalid.is_some() {
        return None;
    }
    let coverage = book.coverage.as_ref()?;
    let level = if side > 0 {
        if price_atoms < coverage.bid_floor {
            return None;
        }
        book.bids.get(&price_atoms).copied().unwrap_or(0)
    } else {
        if price_atoms > coverage.ask_ceiling {
            return None;
        }
        book.asks.get(&price_atoms).copied().unwrap_or(0)
    };
    let own = own_displayed
        .get(&(i64::from(side), price_atoms))
        .copied()
        .unwrap_or(0);
    Some(((i128::from(level) - own).max(0) / i128::from(lot)) as i64)
}
