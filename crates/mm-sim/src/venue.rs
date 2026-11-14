//! The simulated venue: the true book plus the official reference and mark
//! prices, and the one place exogenous market events and own commands change
//! that state.
//!
//! Only the simulator reads this state. Strategies receive what the feed
//! delivers from it (see `delivery`).

use crate::{
    SimTime,
    book::{Book, CancelLaw, Fill, Owner, Side, Submission},
};
use mm_core::Result;
use mm_core::joint::numeric::Random;
use serde::{Deserialize, Serialize};

/// Ids at or above this value are external; own orders use smaller ids.
pub const EXTERNAL_ID_BASE: u64 = 1 << 48;

/// Counters that show where the venue had to apply venue semantics the
/// generating law does not itself define (reported, never hidden).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostics {
    pub exogenous_events: u64,
    /// Lots requested by exogenous market orders, before any cut: the base
    /// against which the other counters are judged.
    pub market_order_lots: i64,
    /// External limits that crossed on arrival and were matched.
    pub crossing_external_limits: u64,
    /// Market-order lots that found no resting liquidity (IOC remainder).
    pub unfilled_market_lots: i64,
    /// External lots removed because they fell outside the modelled window.
    pub pruned_external_lots: i64,
    /// Lots cut from exogenous events that would have emptied a side of the
    /// book (the simulated world keeps at least one lot per side).
    pub truncated_lots: i64,
    /// External lots added behind own orders that rested behind a side's
    /// last external lot, so that a cut sweep still reaches those own
    /// orders (see `Venue::backstop_behind_own`).
    pub backstop_lots: i64,
}

impl Diagnostics {
    /// Add another run's counters (for totals over paths).
    pub fn add(&mut self, other: &Diagnostics) -> Result<()> {
        self.exogenous_events = self
            .exogenous_events
            .checked_add(other.exogenous_events)
            .ok_or("venue diagnostic event count overflow")?;
        self.market_order_lots = self
            .market_order_lots
            .checked_add(other.market_order_lots)
            .ok_or("venue diagnostic market lots overflow")?;
        self.crossing_external_limits = self
            .crossing_external_limits
            .checked_add(other.crossing_external_limits)
            .ok_or("venue diagnostic crossing count overflow")?;
        self.unfilled_market_lots = self
            .unfilled_market_lots
            .checked_add(other.unfilled_market_lots)
            .ok_or("venue diagnostic unfilled lots overflow")?;
        self.pruned_external_lots = self
            .pruned_external_lots
            .checked_add(other.pruned_external_lots)
            .ok_or("venue diagnostic pruned lots overflow")?;
        self.truncated_lots = self
            .truncated_lots
            .checked_add(other.truncated_lots)
            .ok_or("venue diagnostic truncated lots overflow")?;
        self.backstop_lots = self
            .backstop_lots
            .checked_add(other.backstop_lots)
            .ok_or("venue diagnostic backstop lots overflow")?;
        Ok(())
    }
}

/// One exogenous change, as applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Exogenous {
    Limit {
        side: Side,
        price: i64,
        quantity: i64,
    },
    Remove {
        side: Side,
        price: i64,
        quantity: i64,
    },
    Market {
        side: Side,
        quantity: i64,
    },
    Reference {
        delta: i64,
    },
    Mark {
        delta: i64,
    },
    /// A state change of the generating process with no venue effect
    /// (for example a regime switch).
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Applied {
    pub time: SimTime,
    pub event: Exogenous,
    pub fills: Vec<Fill>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VenueConfig {
    /// Initial official reference (index) price, ticks.
    pub reference: i64,
    /// Initial best bid and ask, ticks.
    pub best_bid: i64,
    pub best_ask: i64,
    /// Seeded levels per side and external lots per level.
    pub levels: usize,
    pub lots_per_level: i64,
    /// External liquidity more than this many ticks behind its side's best
    /// price is outside the modelled window and removed.
    pub window: i64,
    /// Which external lots external cancellations remove (`Uniform` is the
    /// Production model-consistent law; `Tail` is the pessimistic end for resting own orders).
    pub cancel_law: CancelLaw,
}

impl VenueConfig {
    pub fn validate(&self) -> Result<()> {
        let levels = i64::try_from(self.levels).map_err(|_| "venue level count overflow")?;
        let deepest_offset = levels.checked_sub(1).ok_or("invalid venue level count")?;
        if self.best_bid <= 0
            || self.best_ask <= self.best_bid
            || self.reference <= 0
            || self.levels == 0
            || self.lots_per_level <= 0
            || self.window < levels
            || self.best_bid <= deepest_offset
            || self.best_ask.checked_add(deepest_offset).is_none()
        {
            return Err("invalid venue configuration".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Venue {
    pub book: Book,
    pub reference: i64,
    pub mark: i64,
    pub time: SimTime,
    pub window: i64,
    pub cancel_law: CancelLaw,
    next_external_id: u64,
    next_own_id: u64,
    pub diagnostics: Diagnostics,
}

impl Venue {
    pub fn new(config: &VenueConfig) -> Result<Self> {
        config.validate()?;
        let mut venue = Self {
            book: Book::new(),
            reference: config.reference,
            mark: config.reference,
            time: SimTime(0),
            window: config.window,
            cancel_law: config.cancel_law,
            next_external_id: EXTERNAL_ID_BASE,
            next_own_id: 1,
            diagnostics: Diagnostics::default(),
        };
        let levels = i64::try_from(config.levels).map_err(|_| "venue level count overflow")?;
        for i in 0..levels {
            let bid = config
                .best_bid
                .checked_sub(i)
                .ok_or("venue bid price overflow")?;
            let ask = config
                .best_ask
                .checked_add(i)
                .ok_or("venue ask price overflow")?;
            venue.seed(Side::Bid, bid, config.lots_per_level)?;
            venue.seed(Side::Ask, ask, config.lots_per_level)?;
        }
        venue.book.check()?;
        Ok(venue)
    }

    fn seed(&mut self, side: Side, price: i64, quantity: i64) -> Result<()> {
        let id = self.external_id()?;
        self.book
            .submit_limit(id, Owner::External, side, price, quantity, true, SimTime(0))?;
        Ok(())
    }

    fn external_id(&mut self) -> Result<u64> {
        let id = self.next_external_id;
        self.next_external_id = id
            .checked_add(1)
            .ok_or("external venue order ids exhausted")?;
        Ok(id)
    }

    /// A fresh venue order id for an own order.
    pub fn own_id(&mut self) -> Result<u64> {
        let id = self.next_own_id;
        if id >= EXTERNAL_ID_BASE {
            return Err("own order ids exhausted".into());
        }
        self.next_own_id = self
            .next_own_id
            .checked_add(1)
            .ok_or("own order ids exhausted")?;
        Ok(id)
    }

    pub fn mid_twice(&self) -> Result<i64> {
        let (b, a) = self.book.touch()?;
        b.checked_add(a).ok_or_else(|| "venue mid overflow".into())
    }

    pub fn advance(&mut self, time: SimTime) -> Result<()> {
        if time < self.time {
            return Err("venue clock cannot run backwards".into());
        }
        self.time = time;
        Ok(())
    }

    /// Largest quantity an aggressor can take from `makers` (best first,
    /// FIFO) and still leave at least one external lot on that side.
    pub fn max_take(&self, makers: Side) -> Result<i64> {
        let mut cumulative = 0i64;
        let mut last_external_end = 0;
        for (price, _, _) in self.book.levels(makers) {
            for o in self.book.queue(makers, price) {
                cumulative = cumulative
                    .checked_add(o.remaining)
                    .ok_or("venue queue quantity overflow")?;
                if o.owner == crate::book::Owner::External {
                    last_external_end = cumulative;
                }
            }
        }
        last_external_end
            .checked_sub(1)
            .ok_or_else(|| "venue external queue quantity underflow".into())
    }

    /// Before an aggressor of `wanted` lots is cut by the keep-a-lot rule:
    /// if own orders rest behind the last external lot of `makers`, put one
    /// external lot one tick behind the deepest order of that side. The cut
    /// then falls behind those own orders instead of in front of them: in
    /// the uncut world the sweep would have reached them before any deeper
    /// liquidity, so stopping in front of them would hide fills a sniped
    /// quote suffers. The added lot is counted; nothing changes when no own
    /// order rests behind the last external lot.
    fn backstop_behind_own(&mut self, makers: Side, wanted: i64) -> Result<()> {
        if wanted <= self.max_take(makers)? {
            return Ok(());
        }
        let mut cumulative = 0i64;
        let mut last_external_end = 0;
        let mut deepest = None;
        for (price, _, _) in self.book.levels(makers) {
            for o in self.book.queue(makers, price) {
                cumulative = cumulative
                    .checked_add(o.remaining)
                    .ok_or("venue queue quantity overflow")?;
                if o.owner == Owner::External {
                    last_external_end = cumulative;
                }
            }
            deepest = Some(price);
        }
        let Some(deepest) = deepest else {
            return Ok(());
        };
        if cumulative == last_external_end {
            return Ok(());
        }
        let price = match makers {
            Side::Bid => deepest.checked_sub(1),
            Side::Ask => deepest.checked_add(1),
        }
        .ok_or("venue backstop price overflow")?;
        if price <= 0 {
            return Err("no price behind the deepest bid for the backstop lot".into());
        }
        let id = self.external_id()?;
        let time = self.time;
        self.book
            .submit_limit(id, Owner::External, makers, price, 1, true, time)?;
        self.diagnostics.backstop_lots = self
            .diagnostics
            .backstop_lots
            .checked_add(1)
            .ok_or("venue backstop diagnostic overflow")?;
        Ok(())
    }

    /// Market orders get the backstop first (see `backstop_behind_own`);
    /// crossing external limits are only cut, since a backstop behind own
    /// orders beyond the limit price would let the cut order trade past its
    /// limit (crossing adds are counted and stay under 1% of the flow).
    fn keep_both_sides(&mut self, event: Exogenous) -> Result<Exogenous> {
        if let Exogenous::Market { side, quantity } = &event {
            self.backstop_behind_own(side.opposite(), *quantity)?;
        }
        self.cut_to_keep_a_lot(event)
    }

    /// Cut an exogenous event so it cannot remove the last external lot of a
    /// side: the simulated world has no liquidity outside the book to fall
    /// back on, and own orders alone (which the strategy may cancel) must not
    /// be all that defines the touch. Cut lots are counted. This is not a
    /// rare backstop everywhere: in the adversarial stress world snipes sweep whole levels and
    /// the cut is 3-18% of the market-order lots (per-scenario amounts are
    /// reported and bounded, see `scenarios`).
    fn cut_to_keep_a_lot(&mut self, event: Exogenous) -> Result<Exogenous> {
        let cut = |this: &mut Self, wanted: i64, allowed: i64| -> Result<i64> {
            let q = wanted.min(allowed.max(0));
            let truncated = wanted
                .checked_sub(q)
                .ok_or("venue truncated-lot delta overflow")?;
            this.diagnostics.truncated_lots = this
                .diagnostics
                .truncated_lots
                .checked_add(truncated)
                .ok_or("venue truncated-lot diagnostic overflow")?;
            Ok(q)
        };
        Ok(match event {
            Exogenous::Market { side, quantity } => {
                let q = cut(self, quantity, self.max_take(side.opposite())?)?;
                if q == 0 {
                    Exogenous::Internal
                } else {
                    Exogenous::Market { side, quantity: q }
                }
            }
            Exogenous::Remove {
                side,
                price,
                quantity,
            } => {
                let external = self.book.levels(side).iter().try_fold(0i64, |sum, l| {
                    sum.checked_add(l.2).ok_or("venue side depth overflow")
                })?;
                let allowed = external
                    .checked_sub(1)
                    .ok_or("venue removable depth underflow")?;
                let q = cut(self, quantity, allowed)?;
                if q == 0 {
                    Exogenous::Internal
                } else {
                    Exogenous::Remove {
                        side,
                        price,
                        quantity: q,
                    }
                }
            }
            Exogenous::Limit {
                side,
                price,
                quantity,
            } => {
                let opposite = side.opposite();
                let reachable = self
                    .book
                    .levels(opposite)
                    .iter()
                    .filter(|(p, _, _)| match side {
                        Side::Bid => *p <= price,
                        Side::Ask => *p >= price,
                    })
                    .try_fold(0i64, |sum, l| {
                        sum.checked_add(l.1).ok_or("venue crossing depth overflow")
                    })?;
                let allowed = self.max_take(opposite)?;
                if quantity.min(reachable) > allowed {
                    // It would take the last external lot: it takes what is
                    // allowed and nothing of it rests at a crossing price.
                    let q = cut(self, quantity, allowed)?;
                    if q == 0 {
                        Exogenous::Internal
                    } else {
                        Exogenous::Market { side, quantity: q }
                    }
                } else {
                    Exogenous::Limit {
                        side,
                        price,
                        quantity,
                    }
                }
            }
            other => other,
        })
    }

    /// Apply an exogenous event at `time`. `rng` draws which external lots a
    /// removal takes; it belongs to the generating process.
    pub fn apply(&mut self, time: SimTime, event: Exogenous, rng: &mut Random) -> Result<Applied> {
        let (next_reference, next_mark) = match &event {
            Exogenous::Limit {
                price, quantity, ..
            }
            | Exogenous::Remove {
                price, quantity, ..
            } => {
                if *price <= 0 || *quantity <= 0 {
                    return Err("venue limit/removal requires positive price and quantity".into());
                }
                (None, None)
            }
            Exogenous::Market { quantity, .. } => {
                if *quantity <= 0 {
                    return Err("venue market order requires positive quantity".into());
                }
                (None, None)
            }
            Exogenous::Reference { delta } => {
                let price = self
                    .reference
                    .checked_add(*delta)
                    .filter(|price| *price > 0)
                    .ok_or("reference price left its positive support")?;
                (Some(price), None)
            }
            Exogenous::Mark { delta } => {
                let price = self
                    .mark
                    .checked_add(*delta)
                    .filter(|price| *price > 0)
                    .ok_or("mark price left its positive support")?;
                (None, Some(price))
            }
            Exogenous::Internal => (None, None),
        };
        let exogenous_events = self
            .diagnostics
            .exogenous_events
            .checked_add(1)
            .ok_or("venue exogenous event count overflow")?;
        let market_order_lots = match &event {
            Exogenous::Market { quantity, .. } => Some(
                self.diagnostics
                    .market_order_lots
                    .checked_add(*quantity)
                    .ok_or("venue market order lot counter overflow")?,
            ),
            _ => None,
        };
        self.advance(time)?;
        self.diagnostics.exogenous_events = exogenous_events;
        if let Some(market_order_lots) = market_order_lots {
            self.diagnostics.market_order_lots = market_order_lots;
        }
        let event = self.keep_both_sides(event)?;
        let mut fills = Vec::new();
        match &event {
            Exogenous::Limit {
                side,
                price,
                quantity,
            } => {
                let crossing = match side {
                    Side::Bid => self.book.best(Side::Ask).is_some_and(|a| *price >= a),
                    Side::Ask => self.book.best(Side::Bid).is_some_and(|b| *price <= b),
                };
                if crossing {
                    self.diagnostics.crossing_external_limits = self
                        .diagnostics
                        .crossing_external_limits
                        .checked_add(1)
                        .ok_or("venue crossing limit counter overflow")?;
                }
                let id = self.external_id()?;
                if let Submission::Accepted { fills: f, .. } = self.book.submit_limit(
                    id,
                    Owner::External,
                    *side,
                    *price,
                    *quantity,
                    false,
                    time,
                )? {
                    fills = f;
                }
            }
            Exogenous::Remove {
                side,
                price,
                quantity,
            } => {
                self.book
                    .remove_external_with(*side, *price, *quantity, self.cancel_law, rng)?;
            }
            Exogenous::Market { side, quantity } => {
                let e = self.book.market(Owner::External, *side, *quantity, time)?;
                self.diagnostics.unfilled_market_lots = self
                    .diagnostics
                    .unfilled_market_lots
                    .checked_add(e.unfilled)
                    .ok_or("venue unfilled market lot counter overflow")?;
                fills = e.fills;
            }
            Exogenous::Reference { .. } => {
                self.reference = next_reference.ok_or("validated reference update missing")?;
            }
            Exogenous::Mark { .. } => {
                self.mark = next_mark.ok_or("validated mark update missing")?;
            }
            Exogenous::Internal => {}
        }
        for side in [Side::Bid, Side::Ask] {
            self.diagnostics.pruned_external_lots = self
                .diagnostics
                .pruned_external_lots
                .checked_add(self.book.prune_external_beyond(side, self.window))
                .ok_or("venue pruned external lot counter overflow")?;
        }
        // A side that empties leaves the market undefined: stop, do not guess.
        self.book.touch()?;
        Ok(Applied { time, event, fills })
    }

    /// Total quantity (own included) over all levels of a side.
    pub fn side_depth(&self, side: Side) -> Result<i64> {
        Ok(self.book.levels(side).iter().try_fold(0i64, |sum, level| {
            sum.checked_add(level.1).ok_or("venue side depth overflow")
        })?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn venue() -> Venue {
        Venue::new(&VenueConfig {
            reference: 100_000,
            best_bid: 99_999,
            best_ask: 100_001,
            levels: 6,
            lots_per_level: 20,
            window: 12,
            cancel_law: CancelLaw::Uniform,
        })
        .unwrap()
    }

    /// A sweep that the keep-a-lot rule cuts must still reach own orders
    /// resting behind the last external lot: in the uncut world they would
    /// have been hit before any deeper liquidity, so cutting in front of
    /// them would hide exactly the fills a sniped quote suffers.
    #[test]
    fn a_cut_sweep_still_reaches_own_orders_behind_the_last_external_lot() {
        let mut v = venue();
        let id = v.own_id().unwrap();
        v.book
            .submit_limit(id, Owner::Own, Side::Ask, 100_008, 2, true, SimTime(0))
            .unwrap();
        let mut rng = Random::new(1);
        let a = v
            .apply(
                SimTime(1),
                Exogenous::Market {
                    side: Side::Bid,
                    quantity: 200,
                },
                &mut rng,
            )
            .unwrap();
        let own: i64 = a
            .fills
            .iter()
            .filter(|f| f.maker_owner == Owner::Own)
            .map(|f| f.quantity)
            .sum();
        assert_eq!(own, 2, "{:?}", a.fills);
        // Every external lot in front was taken first (price-time order).
        let external: i64 = a
            .fills
            .iter()
            .filter(|f| f.maker_owner == Owner::External)
            .map(|f| f.quantity)
            .sum();
        assert_eq!(external, 120);
        // The side keeps one external lot, placed behind the own order and
        // counted; the rest of the order is cut and counted.
        assert_eq!(v.book.levels(Side::Ask), vec![(100_009, 1, 1)]);
        assert_eq!(v.diagnostics.backstop_lots, 1);
        assert_eq!(v.diagnostics.truncated_lots, 200 - 122);
        v.book.check().unwrap();
    }

    /// Without own orders behind the last external lot the rule is as
    /// before: no backstop, one external lot kept.
    #[test]
    fn without_own_orders_behind_the_cut_is_unchanged() {
        let mut v = venue();
        let mut rng = Random::new(1);
        v.apply(
            SimTime(1),
            Exogenous::Market {
                side: Side::Bid,
                quantity: 200,
            },
            &mut rng,
        )
        .unwrap();
        assert_eq!(v.book.levels(Side::Ask), vec![(100_006, 1, 1)]);
        assert_eq!(v.diagnostics.backstop_lots, 0);
        assert_eq!(v.diagnostics.truncated_lots, 200 - 119);
    }
}
