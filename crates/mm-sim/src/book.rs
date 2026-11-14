//! Small external-depth fixture used by offline fee and wealth oracles.
//!
//! This is a passive depth snapshot only. It has no orders, queue positions,
//! matching rules, fills, or independent production-book semantics. Runtime
//! book state is owned by `mm-core::facts::Book`.
use mm_core::Result;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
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
            1 => Ok(Self::Bid),
            -1 => Ok(Self::Ask),
            _ => Err("side sign must be +1 or -1".into()),
        }
    }
}

/// External visible depth in integer ticks and lots, for deterministic
/// settlement calculations only.
#[derive(Debug, Clone, Default)]
pub struct Book {
    bids: BTreeMap<i64, i64>,
    asks: BTreeMap<i64, i64>,
}

impl Book {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add external depth at one price. Repeated levels are accumulated.
    pub fn add_external(&mut self, side: Side, price: i64, lots: i64) -> Result<()> {
        if price <= 0 || lots <= 0 {
            return Err("external depth price and quantity must be positive".into());
        }
        let levels = match side {
            Side::Bid => &mut self.bids,
            Side::Ask => &mut self.asks,
        };
        let current = levels.get(&price).copied().unwrap_or(0);
        let total = current
            .checked_add(lots)
            .ok_or("external depth quantity overflow")?;
        levels.insert(price, total);
        Ok(())
    }

    /// Levels in executable order: best to worst. The tuple is
    /// `(price_ticks, total_lots, external_lots)`; both quantities are the
    /// same because this fixture contains no own orders.
    pub fn levels(&self, side: Side) -> Vec<(i64, i64, i64)> {
        let levels = match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        };
        let iter: Box<dyn Iterator<Item = (&i64, &i64)> + '_> = match side {
            Side::Bid => Box::new(levels.iter().rev()),
            Side::Ask => Box::new(levels.iter()),
        };
        iter.map(|(price, lots)| (*price, *lots, *lots)).collect()
    }
}
