//! Protocol-independent canonical market facts. Adapter validation supplies
//! venue-specific sequence/checksum evidence; it cannot silently change epochs.
use crate::{Result, Units};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialMark {
    pub price_atoms: i64,
    pub receive_ns: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicTrade {
    pub trade_id: u64,
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    pub receive_ns: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticker {
    pub bid: i64,
    pub bid_quantity: i64,
    pub ask: i64,
    pub ask_quantity: i64,
    pub receive_ns: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Level {
    pub price: i64,
    pub quantity: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Coverage {
    pub bid_floor: i64,
    pub ask_ceiling: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub epoch: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
    pub coverage: Coverage,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delta {
    pub epoch: u64,
    pub parent_sequence: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Book {
    pub units: Units,
    pub maximum_levels: usize,
    pub epoch: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    pub bids: BTreeMap<i64, i64>,
    pub asks: BTreeMap<i64, i64>,
    pub coverage: Option<Coverage>,
    pub invalid: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sweep {
    pub filled: i64,
    pub gross_product_atoms: i128,
    pub uncovered: bool,
}
impl Book {
    pub fn new(units: Units, maximum_levels: usize) -> Result<Self> {
        units.validate()?;
        if maximum_levels == 0 {
            return Err("missing book resource limit".into());
        }
        Ok(Self {
            units,
            maximum_levels,
            epoch: 0,
            sequence: 0,
            receive_ns: 0,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            coverage: None,
            invalid: Some("bootstrap_required".into()),
        })
    }
    fn apply_levels(&self, book: &mut BTreeMap<i64, i64>, levels: &[Level]) -> Result<()> {
        let mut seen = BTreeSet::new();
        for l in levels {
            if l.price <= 0
                || l.price % self.units.tick != 0
                || l.quantity < 0
                || l.quantity % self.units.lot != 0
                || !seen.insert(l.price)
            {
                return Err("invalid/duplicate canonical depth level".into());
            }
            if l.quantity == 0 {
                book.remove(&l.price);
            } else {
                book.insert(l.price, l.quantity);
            }
        }
        Ok(())
    }
    fn validate_state(&self) -> Result<()> {
        if self
            .bids
            .len()
            .checked_add(self.asks.len())
            .ok_or("book size overflow")?
            > self.maximum_levels
        {
            return Err("canonical book capacity exceeded".into());
        }
        let bid = self.bids.last_key_value().ok_or("empty bid coverage")?.0;
        let ask = self.asks.first_key_value().ok_or("empty ask coverage")?.0;
        if bid >= ask {
            return Err("crossed canonical book".into());
        }
        let c = self
            .coverage
            .as_ref()
            .ok_or("missing continuous book coverage")?;
        if c.bid_floor <= 0
            || c.ask_ceiling <= c.bid_floor
            || *bid < c.bid_floor
            || *ask > c.ask_ceiling
        {
            return Err("best prices outside known coverage".into());
        }
        Ok(())
    }
    pub fn snapshot(&mut self, snapshot: &Snapshot) -> Result<()> {
        if snapshot.epoch <= self.epoch
            || snapshot.sequence == 0
            || snapshot.receive_ns < self.receive_ns
        {
            return Err("stale canonical snapshot".into());
        }
        let mut next = Self::new(self.units.clone(), self.maximum_levels)?;
        next.epoch = snapshot.epoch;
        next.sequence = snapshot.sequence;
        next.receive_ns = snapshot.receive_ns;
        next.coverage = Some(snapshot.coverage.clone());
        next.invalid = None;
        let mut bids = BTreeMap::new();
        let mut asks = BTreeMap::new();
        next.apply_levels(&mut bids, &snapshot.bids)?;
        next.apply_levels(&mut asks, &snapshot.asks)?;
        next.bids = bids;
        next.asks = asks;
        next.validate_state()?;
        *self = next;
        Ok(())
    }
    pub fn delta(&mut self, delta: &Delta) -> Result<()> {
        if self.invalid.is_some()
            || delta.epoch != self.epoch
            || delta.parent_sequence != self.sequence
            || delta.sequence <= self.sequence
            || delta.receive_ns < self.receive_ns
        {
            self.invalid = Some("canonical_depth_discontinuity".into());
            return Err("canonical depth continuity lost".into());
        }
        let mut next = self.clone();
        let mut bids = next.bids.clone();
        let mut asks = next.asks.clone();
        let update = (|| {
            next.apply_levels(&mut bids, &delta.bids)?;
            next.apply_levels(&mut asks, &delta.asks)?;
            next.bids = bids;
            next.asks = asks;
            next.validate_state()
        })();
        if let Err(error) = update {
            self.invalid = Some(error.clone());
            return Err(error);
        }
        next.sequence = delta.sequence;
        next.receive_ns = delta.receive_ns;
        // Recalculate coverage from the live book so deltas that remove the
        // best bid/ask tighten the known-depth range instead of leaving a
        // stale floor/ceiling. Delta range is not itself known-depth coverage.
        let bid_floor = next.bids.iter().map(|l| l.0).min();
        let ask_ceiling = next.asks.iter().map(|l| l.0).max();
        match (bid_floor, ask_ceiling) {
            (Some(bf), Some(ac)) if *bf < *ac => {
                next.coverage = Some(Coverage {
                    bid_floor: *bf,
                    ask_ceiling: *ac,
                });
            }
            _ => {
                next.coverage = None;
                return Err("delta leaves empty or crossed canonical book".into());
            }
        }
        *self = next;
        Ok(())
    }
    pub fn sweep(&self, side: i8, quantity: i64) -> Result<Sweep> {
        if self.invalid.is_some() || ![-1, 1].contains(&side) || quantity <= 0 {
            return Err("invalid sweep request/book".into());
        }
        let c = self.coverage.as_ref().ok_or("missing sweep coverage")?;
        let levels: Vec<_> = if side > 0 {
            self.asks.iter().map(|(p, q)| (*p, *q)).collect()
        } else {
            self.bids.iter().rev().map(|(p, q)| (*p, *q)).collect()
        };
        let mut remaining = quantity;
        let mut notional = 0i128;
        for (price, volume) in levels {
            if (side > 0 && price > c.ask_ceiling) || (side < 0 && price < c.bid_floor) {
                break;
            }
            let take = remaining.min(volume);
            notional = notional
                .checked_add(i128::from(price) * i128::from(take))
                .ok_or("sweep overflow")?;
            remaining -= take;
            if remaining == 0 {
                break;
            }
        }
        Ok(Sweep {
            filled: quantity - remaining,
            gross_product_atoms: notional,
            uncovered: remaining != 0,
        })
    }
}
