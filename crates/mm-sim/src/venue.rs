//! The simulated venue: the true book plus the official reference and mark
//! prices, and the one place exogenous market events and own commands change
//! that state.
//!
//! Only the simulator reads this state. Strategies receive what the feed
//! delivers from it (see `delivery`).

use crate::{
    SimTime,
    book::{Book, Fill, Owner, Side, Submission},
};
use mm_core::joint::numeric::Random;
use serde::{Deserialize, Serialize};
use trading_types::Result;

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
}

impl Diagnostics {
    /// Add another run's counters (for totals over paths).
    pub fn add(&mut self, other: &Diagnostics) {
        self.exogenous_events += other.exogenous_events;
        self.market_order_lots += other.market_order_lots;
        self.crossing_external_limits += other.crossing_external_limits;
        self.unfilled_market_lots += other.unfilled_market_lots;
        self.pruned_external_lots += other.pruned_external_lots;
        self.truncated_lots += other.truncated_lots;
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
}

impl VenueConfig {
    pub fn validate(&self) -> Result<()> {
        if self.best_bid <= 0
            || self.best_ask <= self.best_bid
            || self.reference <= 0
            || self.levels == 0
            || self.lots_per_level <= 0
            || self.window < self.levels as i64
            || self.best_bid <= self.levels as i64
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
            next_external_id: EXTERNAL_ID_BASE,
            next_own_id: 1,
            diagnostics: Diagnostics::default(),
        };
        for i in 0..config.levels as i64 {
            venue.seed(Side::Bid, config.best_bid - i, config.lots_per_level)?;
            venue.seed(Side::Ask, config.best_ask + i, config.lots_per_level)?;
        }
        venue.book.check()?;
        Ok(venue)
    }

    fn seed(&mut self, side: Side, price: i64, quantity: i64) -> Result<()> {
        let id = self.external_id();
        self.book
            .submit_limit(id, Owner::External, side, price, quantity, true, SimTime(0))?;
        Ok(())
    }

    fn external_id(&mut self) -> u64 {
        let id = self.next_external_id;
        self.next_external_id += 1;
        id
    }

    /// A fresh venue order id for an own order.
    pub fn own_id(&mut self) -> Result<u64> {
        let id = self.next_own_id;
        if id >= EXTERNAL_ID_BASE {
            return Err("own order ids exhausted".into());
        }
        self.next_own_id += 1;
        Ok(id)
    }

    pub fn mid_twice(&self) -> Result<i64> {
        let (b, a) = self.book.touch()?;
        Ok(b + a)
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
    pub fn max_take(&self, makers: Side) -> i64 {
        let mut cumulative = 0;
        let mut last_external_end = 0;
        for (price, _, _) in self.book.levels(makers) {
            for o in self.book.queue(makers, price) {
                cumulative += o.remaining;
                if o.owner == crate::book::Owner::External {
                    last_external_end = cumulative;
                }
            }
        }
        last_external_end - 1
    }

    /// Cut an exogenous event so it cannot remove the last external lot of a
    /// side: the simulated world has no liquidity outside the book to fall
    /// back on, and own orders alone (which the strategy may cancel) must not
    /// be all that defines the touch. Cut lots are counted. This is not a
    /// rare backstop everywhere: in G3 the snipes sweep whole levels and
    /// the cut is 3-18% of the market-order lots (per-scenario amounts are
    /// reported and bounded, see `scenarios`).
    fn keep_both_sides(&mut self, event: Exogenous) -> Exogenous {
        let cut = |this: &mut Self, wanted: i64, allowed: i64| {
            let q = wanted.min(allowed.max(0));
            this.diagnostics.truncated_lots += wanted - q;
            q
        };
        match event {
            Exogenous::Market { side, quantity } => {
                let q = cut(self, quantity, self.max_take(side.opposite()));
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
                let external: i64 = self.book.levels(side).iter().map(|l| l.2).sum();
                let q = cut(self, quantity, external - 1);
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
                let reachable: i64 = self
                    .book
                    .levels(opposite)
                    .iter()
                    .filter(|(p, _, _)| match side {
                        Side::Bid => *p <= price,
                        Side::Ask => *p >= price,
                    })
                    .map(|l| l.1)
                    .sum();
                let allowed = self.max_take(opposite);
                if quantity.min(reachable) > allowed {
                    // It would take the last external lot: it takes what is
                    // allowed and nothing of it rests at a crossing price.
                    let q = cut(self, quantity, allowed);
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
        }
    }

    /// Apply an exogenous event at `time`. `rng` draws which external lots a
    /// removal takes; it belongs to the generating process.
    pub fn apply(&mut self, time: SimTime, event: Exogenous, rng: &mut Random) -> Result<Applied> {
        self.advance(time)?;
        self.diagnostics.exogenous_events += 1;
        if let Exogenous::Market { quantity, .. } = &event {
            self.diagnostics.market_order_lots += quantity;
        }
        let event = self.keep_both_sides(event);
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
                    self.diagnostics.crossing_external_limits += 1;
                }
                let id = self.external_id();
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
                self.book.remove_external(*side, *price, *quantity, rng)?;
            }
            Exogenous::Market { side, quantity } => {
                let e = self.book.market(Owner::External, *side, *quantity, time)?;
                self.diagnostics.unfilled_market_lots += e.unfilled;
                fills = e.fills;
            }
            Exogenous::Reference { delta } => {
                let r = self.reference + delta;
                if r <= 0 {
                    return Err("reference price left its positive support".into());
                }
                self.reference = r;
            }
            Exogenous::Mark { delta } => {
                let m = self.mark + delta;
                if m <= 0 {
                    return Err("mark price left its positive support".into());
                }
                self.mark = m;
            }
            Exogenous::Internal => {}
        }
        for side in [Side::Bid, Side::Ask] {
            self.diagnostics.pruned_external_lots +=
                self.book.prune_external_beyond(side, self.window);
        }
        // A side that empties leaves the market undefined: stop, do not guess.
        self.book.touch()?;
        Ok(Applied { time, event, fills })
    }

    /// Total quantity (own included) over all levels of a side.
    pub fn side_depth(&self, side: Side) -> i64 {
        self.book.levels(side).iter().map(|l| l.1).sum()
    }
}
