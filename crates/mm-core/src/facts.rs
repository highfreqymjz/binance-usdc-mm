//! Protocol-independent canonical market facts. Adapter validation supplies
//! venue-specific sequence/checksum evidence; it cannot silently change epochs.
use crate::{Result, Units};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
/// Public market funding forecast, never a settled account cash flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingForecast {
    pub rate_atoms: i128,
    pub rate_scale: u8,
    pub next_funding_ms: u64,
    pub event_ms: u64,
    pub receive_ns: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialMark {
    pub price_atoms: i64,
    pub receive_ns: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicTrade {
    pub trade_id: u64,
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    pub receive_ns: u64,
    /// The venue's individual trade ids the aggregate covers (Binance
    /// aggTrade `f`, `l`). Endpoints identify executions; an interior ID
    /// alone is not positive evidence of membership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trade_ids: Option<(u64, u64)>,
}
impl PublicTrade {
    pub(crate) fn native_range(&self) -> Result<(u64, u64)> {
        self.trade_ids
            .filter(|(first, last)| {
                first <= last && self.price > 0 && self.quantity > 0 && matches!(self.side, -1 | 1)
            })
            .ok_or_else(|| "invalid canonical aggregate trade payload".into())
    }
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
/// Price -> quantity of one side of a book, ascending by price: the subset
/// of the `BTreeMap` API the kernel uses, over a persistent map. Serialized
/// exactly as a `BTreeMap<i64, i64>` (a JSON object in price order).
///
/// `digest` names the content without walking it: the sum, modulo 2^256 by
/// 64-bit limbs without carry, of SHA-256(price, quantity) over the levels.
/// It is maintained on every change and is a function of the content alone
/// (two sides with the same levels have the same digest, whatever their
/// history); it is derived, never serialized.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Levels {
    map: imbl::OrdMap<i64, i64>,
    digest: [u64; 4],
}
impl Serialize for Levels {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.map.serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for Levels {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Ok(imbl::OrdMap::<i64, i64>::deserialize(deserializer)?
            .into_iter()
            .collect())
    }
}
fn level_digest(price: i64, quantity: i64) -> [u64; 4] {
    use sha2::{Digest, Sha256};
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&price.to_le_bytes());
    bytes[8..].copy_from_slice(&quantity.to_le_bytes());
    let hash = Sha256::digest(bytes);
    std::array::from_fn(|limb| {
        u64::from_le_bytes(
            hash[limb * 8..limb * 8 + 8]
                .try_into()
                .expect("eight bytes"),
        )
    })
}
impl Levels {
    pub fn new() -> Self {
        Self::default()
    }
    fn account(&mut self, price: i64, quantity: i64, present: bool) {
        let level = level_digest(price, quantity);
        for (sum, limb) in self.digest.iter_mut().zip(level) {
            *sum = if present {
                sum.wrapping_add(limb)
            } else {
                sum.wrapping_sub(limb)
            };
        }
    }
    /// Content identity of this side (see the type).
    pub fn digest(&self) -> String {
        self.digest
            .iter()
            .map(|limb| format!("{limb:016x}"))
            .collect()
    }
    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
    pub fn get(&self, price: &i64) -> Option<&i64> {
        self.map.get(price)
    }
    pub fn insert(&mut self, price: i64, quantity: i64) -> Option<i64> {
        let old = self.map.insert(price, quantity);
        if let Some(old) = old {
            self.account(price, old, false);
        }
        self.account(price, quantity, true);
        old
    }
    pub fn remove(&mut self, price: &i64) -> Option<i64> {
        let old = self.map.remove(price);
        if let Some(old) = old {
            self.account(*price, old, false);
        }
        old
    }
    pub fn clear(&mut self) {
        self.map.clear();
        self.digest = [0; 4];
    }
    pub fn first_key_value(&self) -> Option<(&i64, &i64)> {
        self.map.get_min().map(|(k, v)| (k, v))
    }
    pub fn last_key_value(&self) -> Option<(&i64, &i64)> {
        self.map.get_max().map(|(k, v)| (k, v))
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&i64, &i64)> {
        self.map.iter()
    }
    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &i64> {
        self.map.keys()
    }
    pub fn values(&self) -> impl DoubleEndedIterator<Item = &i64> {
        self.map.values()
    }
}
impl<'a> IntoIterator for &'a Levels {
    type Item = (&'a i64, &'a i64);
    type IntoIter = imbl::ordmap::Iter<'a, i64, i64, imbl::shared_ptr::DefaultSharedPtr>;
    fn into_iter(self) -> Self::IntoIter {
        self.map.iter()
    }
}
impl std::ops::Index<&i64> for Levels {
    type Output = i64;
    fn index(&self, price: &i64) -> &i64 {
        self.map.get(price).expect("no book level at this price")
    }
}
impl FromIterator<(i64, i64)> for Levels {
    fn from_iter<I: IntoIterator<Item = (i64, i64)>>(iter: I) -> Self {
        let mut levels = Self::default();
        for (price, quantity) in iter {
            levels.insert(price, quantity);
        }
        levels
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Book {
    pub units: Units,
    pub maximum_levels: usize,
    pub epoch: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    /// Persistent maps: a book (and the kernel state holding it) is copied
    /// in O(1) and shares structure with the copy, so rolling back a refused
    /// record never copies thousands of levels. Same order and serialized
    /// form as a `BTreeMap`.
    pub bids: Levels,
    pub asks: Levels,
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
            bids: Levels::new(),
            asks: Levels::new(),
            coverage: None,
            invalid: Some("bootstrap_required".into()),
        })
    }
    fn apply_levels(&self, book: &mut Levels, levels: &[Level]) -> Result<()> {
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
        let mut next = Self::new(self.units, self.maximum_levels)?;
        next.epoch = snapshot.epoch;
        next.sequence = snapshot.sequence;
        next.receive_ns = snapshot.receive_ns;
        next.coverage = Some(snapshot.coverage.clone());
        next.invalid = None;
        let mut bids = Levels::new();
        let mut asks = Levels::new();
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
        // Applied in place, with the previous quantity of every touched
        // level kept to undo a refused delta: a delta touches a few levels of
        // a book of thousands, which copying per record made the dominant
        // cost of a live stream. Outcome identical to applying it to a copy.
        let mut undo = Vec::with_capacity(delta.bids.len() + delta.asks.len());
        let update = (|| {
            Self::apply_levels_logged(&self.units, &mut self.bids, &delta.bids, &mut undo, 1)?;
            Self::apply_levels_logged(&self.units, &mut self.asks, &delta.asks, &mut undo, -1)?;
            self.validate_state()
        })();
        if let Err(error) = update {
            self.undo(undo);
            self.invalid = Some(error.clone());
            return Err(error);
        }
        // Known depth only narrows: deltas that remove the deepest levels
        // tighten the floor/ceiling to what is still held, while a level a
        // delta adds beyond them does not make the unseen gap known. A
        // partial snapshot (Binance REST depth, at most 1000 levels) is
        // therefore never widened by later deltas.
        let old = self.coverage.as_ref().map(|c| (c.bid_floor, c.ask_ceiling));
        let bid_floor = self
            .bids
            .keys()
            .next()
            .copied()
            .map(|b| old.map_or(b, |(floor, _)| b.max(floor)));
        let ask_ceiling = self
            .asks
            .keys()
            .next_back()
            .copied()
            .map(|a| old.map_or(a, |(_, ceiling)| a.min(ceiling)));
        match (bid_floor, ask_ceiling) {
            (Some(bf), Some(ac)) if bf < ac => {
                self.sequence = delta.sequence;
                self.receive_ns = delta.receive_ns;
                self.coverage = Some(Coverage {
                    bid_floor: bf,
                    ask_ceiling: ac,
                });
            }
            _ => {
                self.undo(undo);
                return Err("delta leaves empty or crossed canonical book".into());
            }
        }
        Ok(())
    }
    /// `apply_levels` on one side, logging each level's previous quantity
    /// (side 1: bids, -1: asks) for `undo`.
    fn apply_levels_logged(
        units: &Units,
        book: &mut Levels,
        levels: &[Level],
        undo: &mut Vec<(i8, i64, Option<i64>)>,
        side: i8,
    ) -> Result<()> {
        let mut seen = BTreeSet::new();
        for l in levels {
            if l.price <= 0
                || l.price % units.tick != 0
                || l.quantity < 0
                || l.quantity % units.lot != 0
                || !seen.insert(l.price)
            {
                return Err("invalid/duplicate canonical depth level".into());
            }
            let previous = if l.quantity == 0 {
                book.remove(&l.price)
            } else {
                book.insert(l.price, l.quantity)
            };
            undo.push((side, l.price, previous));
        }
        Ok(())
    }
    /// Restore the levels `undo` logged, newest first.
    fn undo(&mut self, undo: Vec<(i8, i64, Option<i64>)>) {
        for (side, price, previous) in undo.into_iter().rev() {
            let book = if side > 0 {
                &mut self.bids
            } else {
                &mut self.asks
            };
            match previous {
                Some(quantity) => book.insert(price, quantity),
                None => book.remove(&price),
            };
        }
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

#[cfg(test)]
mod delta_equivalence_tests {
    use super::*;

    /// The delta as it was before it was applied in place: on a copy.
    fn reference(book: &mut Book, delta: &Delta) -> Result<()> {
        if book.invalid.is_some()
            || delta.epoch != book.epoch
            || delta.parent_sequence != book.sequence
            || delta.sequence <= book.sequence
            || delta.receive_ns < book.receive_ns
        {
            book.invalid = Some("canonical_depth_discontinuity".into());
            return Err("canonical depth continuity lost".into());
        }
        let mut next = book.clone();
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
            book.invalid = Some(error.clone());
            return Err(error);
        }
        next.sequence = delta.sequence;
        next.receive_ns = delta.receive_ns;
        let old = book.coverage.as_ref().map(|c| (c.bid_floor, c.ask_ceiling));
        let bid_floor = next
            .bids
            .iter()
            .map(|l| *l.0)
            .min()
            .map(|b| old.map_or(b, |(f, _)| b.max(f)));
        let ask_ceiling = next
            .asks
            .iter()
            .map(|l| *l.0)
            .max()
            .map(|a| old.map_or(a, |(_, c)| a.min(c)));
        match (bid_floor, ask_ceiling) {
            (Some(bf), Some(ac)) if bf < ac => {
                next.coverage = Some(Coverage {
                    bid_floor: bf,
                    ask_ceiling: ac,
                });
            }
            _ => {
                next.coverage = None;
                return Err("delta leaves empty or crossed canonical book".into());
            }
        }
        *book = next;
        Ok(())
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn snapshot(book: &mut Book, epoch: u64, rng: &mut Rng) {
        let levels = |rng: &mut Rng, from: i64, step: i64| -> Vec<Level> {
            (0..20 + rng.below(30) as i64)
                .map(|i| Level {
                    price: from + step * i * 5,
                    quantity: 1 + rng.below(9) as i64,
                })
                .collect()
        };
        let bids = levels(rng, 995, -1);
        let asks = levels(rng, 1005, 1);
        let coverage = Coverage {
            bid_floor: bids.last().unwrap().price,
            ask_ceiling: asks.last().unwrap().price,
        };
        book.snapshot(&Snapshot {
            epoch,
            sequence: 1,
            receive_ns: book.receive_ns,
            bids,
            asks,
            coverage,
        })
        .unwrap();
    }

    /// Random deltas, valid and invalid (crossing, off-tick, duplicate,
    /// negative, discontinuous, beyond capacity): the in-place delta leaves
    /// exactly the book, and returns exactly the outcome, of the copy-based
    /// one, record after record, so replay is unchanged.
    #[test]
    fn in_place_deltas_equal_deltas_on_a_copy() {
        let units = Units {
            price_decimals: 0,
            quantity_decimals: 0,
            tick: 5,
            lot: 1,
        };
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut errors = 0;
        for epoch in 1..=40u64 {
            let mut a = Book::new(units, 120).unwrap();
            snapshot(&mut a, epoch, &mut rng);
            let mut b = a.clone();
            for _ in 0..400 {
                let side = |rng: &mut Rng, mid: i64, dir: i64| -> Vec<Level> {
                    (0..rng.below(4))
                        .map(|_| {
                            let mut price = mid + dir * 5 * rng.below(40) as i64;
                            if rng.below(50) == 0 {
                                price += 1; // off tick
                            }
                            if rng.below(60) == 0 {
                                price = mid - dir * 5 * (1 + rng.below(3) as i64); // crossing
                            }
                            let quantity = match rng.below(40) {
                                0 => -1,
                                n if n < 15 => 0,
                                n => n as i64,
                            };
                            Level { price, quantity }
                        })
                        .collect()
                };
                let mut bids = side(&mut rng, 995, -1);
                let asks = side(&mut rng, 1005, 1);
                if rng.below(80) == 0 && !bids.is_empty() {
                    bids.push(bids[0].clone()); // duplicate
                }
                let gap = u64::from(rng.below(200) == 0);
                let delta = Delta {
                    epoch: a.epoch,
                    parent_sequence: a.sequence + gap,
                    sequence: a.sequence + 1 + gap,
                    receive_ns: a.receive_ns + rng.below(3),
                    bids,
                    asks,
                };
                let x = a.delta(&delta);
                let y = reference(&mut b, &delta);
                assert_eq!(x, y);
                errors += usize::from(x.is_err());
                assert_eq!(
                    serde_json::to_value(&a).unwrap(),
                    serde_json::to_value(&b).unwrap()
                );
                if a.invalid.is_some() {
                    break;
                }
            }
        }
        assert!(errors > 10, "invalid deltas exercised: {errors}");
    }
}
