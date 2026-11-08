use binance_protocol::{DepthDelta, DepthSnapshot, Result, Units};
use std::collections::BTreeMap;
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Book {
    pub symbol: String,
    pub units: Units,
    pub epoch: u64,
    pub last: u64,
    pub generation: u64,
    #[serde(default)]
    maximum_levels: Option<usize>,
    pub bids: BTreeMap<i64, i64>,
    pub asks: BTreeMap<i64, i64>,
    pub ready: bool,
    bridged: bool,
    halted: bool,
    bid_coverage_floor: Option<i64>,
    ask_coverage_ceiling: Option<i64>,
}
impl Book {
    pub fn new(symbol: String, units: Units) -> Result<Self> {
        units.validate()?;
        if symbol.is_empty() {
            return Err("empty symbol".into());
        }
        Ok(Self {
            symbol,
            units,
            epoch: 0,
            last: 0,
            generation: 0,
            maximum_levels: None,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            ready: false,
            bridged: false,
            halted: true,
            bid_coverage_floor: None,
            ask_coverage_ceiling: None,
        })
    }
    pub fn set_level_capacity(&mut self, capacity: usize) -> Result<()> {
        if capacity == 0 || !self.bids.is_empty() || !self.asks.is_empty() || self.ready {
            return Err("book capacity must be set before bootstrap".into());
        }
        self.maximum_levels = Some(capacity);
        Ok(())
    }
    pub fn snapshot(&mut self, epoch: u64, s: DepthSnapshot) -> Result<()> {
        if epoch <= self.epoch {
            return Err("snapshot requires new epoch".into());
        }
        self.ready = false;
        self.halted = true;
        let generation = self
            .generation
            .checked_add(1)
            .ok_or("book generation overflow")?;
        let bids = self.levels(&s.bids)?;
        let asks = self.levels(&s.asks)?;
        Self::uncrossed(&bids, &asks)?;
        if self
            .maximum_levels
            .is_some_and(|cap| bids.len().saturating_add(asks.len()) > cap)
        {
            return Err("snapshot exceeds book memory capacity".into());
        }
        self.bid_coverage_floor = bids.first_key_value().map(|(p, _)| *p);
        self.ask_coverage_ceiling = asks.last_key_value().map(|(p, _)| *p);
        self.bids = bids;
        self.asks = asks;
        self.epoch = epoch;
        self.last = s.last_update_id;
        self.bridged = false;
        self.halted = false;
        self.generation = generation;
        Ok(())
    }
    fn levels(&self, rows: &[[String; 2]]) -> Result<BTreeMap<i64, i64>> {
        let mut out = BTreeMap::new();
        for row in rows {
            let (p, q) = self.units.level(row)?;
            if q == 0 || out.insert(p, q).is_some() {
                return Err("snapshot contains empty or duplicate level".into());
            }
        }
        Ok(out)
    }
    fn uncrossed(b: &BTreeMap<i64, i64>, a: &BTreeMap<i64, i64>) -> Result<()> {
        if let (Some((bid, _)), Some((ask, _))) = (b.last_key_value(), a.first_key_value())
            && bid >= ask
        {
            return Err("crossed book".into());
        }
        Ok(())
    }
    /// Sequence alignment alone does not establish usable best quotes after a finite snapshot.
    pub fn tradable(&self) -> bool {
        self.ready
            && self
                .bids
                .last_key_value()
                .is_some_and(|(p, _)| self.bid_coverage_floor.is_some_and(|floor| *p >= floor))
            && self.asks.first_key_value().is_some_and(|(p, _)| {
                self.ask_coverage_ceiling
                    .is_some_and(|ceiling| *p <= ceiling)
            })
    }
    /// None means unknown, not zero. New outer levels never enlarge contiguous snapshot coverage.
    pub fn quantity_at(&self, side: i64, price: i64) -> Result<Option<i64>> {
        if ![-1, 1].contains(&side) || price <= 0 || price % self.units.tick != 0 {
            return Err("invalid book query".into());
        }
        if !self.ready {
            return Ok(None);
        }
        let (levels, covered) = if side == 1 {
            (
                &self.bids,
                self.bid_coverage_floor.is_some_and(|floor| price >= floor),
            )
        } else {
            (
                &self.asks,
                self.ask_coverage_ceiling
                    .is_some_and(|ceiling| price <= ceiling),
            )
        };
        Ok(levels
            .get(&price)
            .copied()
            .or(if covered { Some(0) } else { None }))
    }
    pub fn invalidate(&mut self) {
        self.ready = false;
        self.halted = true;
    }
    pub fn knowledge(&self, side: i64, price: i64) -> Result<LevelKnowledge> {
        Ok(match self.quantity_at(side, price)? {
            None => LevelKnowledge::Unknown,
            Some(0) => LevelKnowledge::KnownZero,
            Some(q) => LevelKnowledge::KnownPositive(q),
        })
    }
    /// side=+1 consumes bids (sell liquidation), side=-1 consumes asks.
    /// Gross observed liquidity only: latency, fees and removal of own visible
    /// orders must be handled by the exit evaluator. Unknown islands never bridge
    /// the continuous coverage boundary.
    pub fn observed_sweep(&self, side: i64, quantity: i64) -> Result<ObservedSweep> {
        if ![-1, 1].contains(&side) || quantity <= 0 {
            return Err("invalid depth demand".into());
        }
        let mut result = ObservedSweep {
            epoch: self.epoch,
            generation: self.generation,
            levels: vec![],
            requested: quantity,
            covered: 0,
            uncovered: quantity,
            notional_product_atoms: 0,
        };
        if !self.tradable() {
            return Ok(result);
        }
        let iterator: Box<dyn Iterator<Item = (&i64, &i64)> + '_> = if side == 1 {
            Box::new(
                self.bids
                    .iter()
                    .rev()
                    .take_while(|(p, _)| self.bid_coverage_floor.is_some_and(|f| **p >= f)),
            )
        } else {
            Box::new(
                self.asks
                    .iter()
                    .take_while(|(p, _)| self.ask_coverage_ceiling.is_some_and(|c| **p <= c)),
            )
        };
        for (price, available) in iterator {
            let used = result.uncovered.min(*available);
            result.notional_product_atoms = result
                .notional_product_atoms
                .checked_add(i128::from(*price) * i128::from(used))
                .ok_or("sweep notional overflow")?;
            result.levels.push((*price, used));
            result.covered += used;
            result.uncovered -= used;
            if result.uncovered == 0 {
                break;
            }
        }
        Ok(result)
    }
    pub fn apply(&mut self, epoch: u64, d: &DepthDelta) -> Result<bool> {
        if epoch != self.epoch {
            return Err("stale epoch".into());
        }
        if self.halted {
            return Err("resnapshot required".into());
        }
        if d.s != self.symbol || d.e != "depthUpdate" || d.first > d.u {
            self.ready = false;
            self.halted = true;
            return Err("invalid depth identity".into());
        }
        if (!self.bridged && d.u < self.last) || (self.bridged && d.u <= self.last) {
            return Ok(false);
        }
        let link = if self.bridged {
            d.pu == self.last
        } else {
            d.first <= self.last && self.last <= d.u
        };
        if !link {
            self.ready = false;
            self.halted = true;
            return Err("depth gap: resnapshot required".into());
        }
        if self.bridged && !self.ready {
            return Err("book invalidated".into());
        }
        let update = || -> Result<_> {
            let generation = self
                .generation
                .checked_add(1)
                .ok_or("book generation overflow")?;
            let parse = |rows: &[[String; 2]]| -> Result<BTreeMap<i64, i64>> {
                let mut changes = BTreeMap::new();
                for row in rows {
                    let (p, q) = self.units.level(row)?;
                    if changes.insert(p, q).is_some() {
                        return Err("duplicate depth level".into());
                    }
                }
                Ok(changes)
            };
            let b = parse(&d.b)?;
            let a = parse(&d.a)?;
            let mut levels = self
                .bids
                .len()
                .checked_add(self.asks.len())
                .ok_or("book capacity overflow")?;
            for (changes, original) in [(&b, &self.bids), (&a, &self.asks)] {
                for (p, q) in changes {
                    if *q == 0 && original.contains_key(p) {
                        levels -= 1;
                    } else if *q > 0 && !original.contains_key(p) {
                        levels = levels.checked_add(1).ok_or("book capacity overflow")?;
                    }
                }
            }
            if self.maximum_levels.is_some_and(|cap| levels > cap) {
                return Err("book memory capacity exceeded; resync required".into());
            }
            // Compute the prospective top before mutating either side. Work scales with changed
            // levels and removed top levels rather than cloning the full book on every event.
            let bid = self
                .bids
                .keys()
                .rev()
                .find(|p| !b.contains_key(p))
                .copied()
                .into_iter()
                .chain(b.iter().filter(|(_, q)| **q > 0).map(|(p, _)| *p))
                .max();
            let ask = self
                .asks
                .keys()
                .find(|p| !a.contains_key(p))
                .copied()
                .into_iter()
                .chain(a.iter().filter(|(_, q)| **q > 0).map(|(p, _)| *p))
                .min();
            if let (Some(bid), Some(ask)) = (bid, ask)
                && bid >= ask
            {
                return Err("crossed book".into());
            }
            Ok((b, a, generation))
        };
        match update() {
            Ok((b, a, generation)) => {
                for (changes, levels) in [(b, &mut self.bids), (a, &mut self.asks)] {
                    for (p, q) in changes {
                        if q == 0 {
                            levels.remove(&p);
                        } else {
                            levels.insert(p, q);
                        }
                    }
                }
                self.last = d.u;
                self.generation = generation;
                self.bridged = true;
                self.ready = true;
                Ok(true)
            }
            Err(e) => {
                self.ready = false;
                self.halted = true;
                Err(e)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LevelKnowledge {
    KnownPositive(i64),
    KnownZero,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedSweep {
    pub epoch: u64,
    pub generation: u64,
    pub levels: Vec<(i64, i64)>,
    pub requested: i64,
    pub covered: i64,
    pub uncovered: i64,
    pub notional_product_atoms: i128,
}
