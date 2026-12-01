//! `ExecutionBelief::condition` (final design §5, §14.2): the low-dimensional
//! conditional execution state of each own passive order — its actual
//! remaining quantity and generation, the enclosure of the external
//! quantity ahead of it in the same-price FIFO, and whether a command is
//! unresolved. Queue position is never an exchange fact: the enclosure
//! uses committed depth coverage. Public fills and depth can describe
//! the same underlying event, so the observed depth is never decremented again.
use super::interval::Interval;
use crate::Result;
use crate::facts::Book;
use crate::joint::control::OrderKey;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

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
    /// External lots ahead of the order: an enclosure.
    pub queue_ahead_lots: Option<Interval>,
    /// Upper bound on the external lots ahead of this generation at its own
    /// price. Later arrivals at the price join behind it under price-time
    /// priority, so the bound only falls: the running minimum of the level.
    #[serde(default)]
    pub same_level_ahead_lots: Option<i64>,
    pub filled_lots: i64,
    /// The order is confirmed resting at the venue (a placement that is
    /// still pending or unknown is reachable exposure, not a resting quote).
    pub resting: bool,
    /// First local confirmation of this resting generation.
    #[serde(deserialize_with = "Option::deserialize")]
    pub confirmed_resting_since_ns: Option<u64>,
    /// A cancel or amendment of this order is unresolved.
    pub command_pending: bool,
    pub reduce_only: bool,
}

/// The execution belief over all own active orders.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionBelief {
    #[serde(with = "order_beliefs")]
    pub orders: Arc<BTreeMap<OrderKey, OrderBelief>>,
    pub updated_ns: u64,
}

mod order_beliefs {
    use super::{Arc, OrderBelief, OrderKey};
    use serde::{Deserialize, Deserializer, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S>(orders: &BTreeMap<OrderKey, OrderBelief>, serializer: S) -> Result<S::Ok, S::Error>
    where S: Serializer {
        serializer.collect_seq(orders.values())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Arc<BTreeMap<OrderKey, OrderBelief>>, D::Error>
    where D: Deserializer<'de> {
        let values = Vec::<OrderBelief>::deserialize(deserializer)?;
        let mut orders = BTreeMap::new();
        for order in values {
            let key = OrderKey { id: order.order_id, generation: order.generation };
            if orders.insert(key, order).is_some() {
                return Err(serde::de::Error::custom("duplicate execution order generation"));
            }
        }
        Ok(Arc::new(orders))
    }
}

/// The authoritative order facts the belief is conditioned on, read from
/// the Core's order and command tables by the engine.
pub struct OrderFact {
    pub order_id: u64,
    pub generation: u64,
    pub side: i8,
    pub price_atoms: i64,
    pub remaining_atoms: i64,
    pub filled_atoms: i64,
    pub resting: bool,
    pub command_pending: bool,
    pub reduce_only: bool,
}

impl ExecutionBelief {
    /// Bring the belief in step with the authoritative orders: orders that
    /// left (terminal) are dropped. Covered depth bounds the displayed queue
    /// without asserting exact priority. Uncovered depth remains unknown.
    pub fn condition(
        &mut self,
        facts: impl IntoIterator<Item = OrderFact>,
        book: &Book,
        tick: i64,
        lot: i64,
        now_ns: u64,
    ) -> Result<()> {
        if tick <= 0 || lot <= 0 {
            return Err("invalid units".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut unresolved_ids = std::collections::BTreeSet::new();
        for fact in facts {
            if fact.price_atoms <= 0
                || fact.price_atoms % tick != 0
                || fact.remaining_atoms < 0
                || fact.remaining_atoms % lot != 0
                || fact.filled_atoms < 0
                || fact.filled_atoms % lot != 0
                || ![-1, 1].contains(&fact.side)
            {
                return Err("order fact off tick or lot".into());
            }
            let key = OrderKey { id: fact.order_id, generation: fact.generation };
            seen.insert(key.clone());
            if fact.command_pending {
                unresolved_ids.insert(fact.order_id);
            }
            let price_ticks = fact.price_atoms / tick;
            let remaining_lots = fact.remaining_atoms / lot;
            let displayed = covered_depth_lots(book, fact.side, fact.price_atoms, lot);
            let level = displayed.map(|_| {
                let levels = if fact.side > 0 { &book.bids } else { &book.asks };
                levels.get(&fact.price_atoms).copied().unwrap_or(0) / lot
            });
            // Better levels are wholly ahead and read from the book. At the
            // order's own price the level bounds the external queue ahead
            // from above, and that bound never rises for one generation:
            // trades and cancellations are already in the level, so they are
            // not deducted again. Cancellations cannot be attributed to the
            // front or the back of the queue, so the lower end stays 0.
            let prior_same = self.orders.get(&key).and_then(|prior| prior.same_level_ahead_lots);
            let same_level_ahead_lots = match (prior_same, level) {
                (Some(prior), Some(level)) => Some(prior.min(level)),
                (prior, level) => prior.or(level),
            };
            let ahead = displayed.zip(level).zip(same_level_ahead_lots).map(|((total, level), same)| {
                let better = total - level;
                Interval::point(0.0).hull(Interval::from_integer(i128::from(better + same)))
            });
            let confirmed_resting_since_ns = if fact.resting {
                Some(self.orders.get(&key)
                    .and_then(|prior| prior.confirmed_resting_since_ns)
                    .unwrap_or(now_ns))
            } else {
                None
            };
            Arc::make_mut(&mut self.orders).insert(
                key,
                OrderBelief {
                    order_id: fact.order_id,
                    generation: fact.generation,
                    side: fact.side,
                    price_ticks,
                    remaining_lots,
                    queue_ahead_lots: ahead,
                    same_level_ahead_lots,
                    filled_lots: fact.filled_atoms / lot,
                    resting: fact.resting,
                    confirmed_resting_since_ns,
                    command_pending: fact.command_pending,
                    reduce_only: fact.reduce_only,
                },
            );
        }
        if !self.orders.is_empty() {
            Arc::make_mut(&mut self.orders)
                .retain(|key, _| seen.contains(key) || unresolved_ids.contains(&key.id));
        }
        self.updated_ns = now_ns;
        Ok(())
    }
}

/// Displayed size a passive order at `price_atoms` waits behind: every
/// covered level at an equal or better price. A same-price aggregate trade
/// reaches a deeper level only after the takers consume the better levels,
/// so a level behind the touch is not served by touch trades alone. The
/// public levels bound displayed external size from above. The private
/// resting quantity is an upper bound on our visible size, and its presence
/// in this particular public update is not established.
pub fn covered_depth_lots(
    book: &Book,
    side: i8,
    price_atoms: i64,
    lot: i64,
) -> Option<i64> {
    if book.invalid.is_some() {
        return None;
    }
    let coverage = book.coverage.as_ref()?;
    let depth = if side > 0 {
        if price_atoms < coverage.bid_floor {
            return None;
        }
        book.bids.range(price_atoms..).try_fold(0i64, |sum, (_, size)| sum.checked_add(*size))?
    } else {
        if price_atoms > coverage.ask_ceiling {
            return None;
        }
        book.asks.range(..=price_atoms).try_fold(0i64, |sum, (_, size)| sum.checked_add(*size))?
    };
    Some(depth / lot)
}
