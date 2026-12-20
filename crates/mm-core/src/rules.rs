//! Exact order rules and price bands derived from exchange filters.
//! Filter precision comes from filter decimals, never from display precision.

use super::decimal::scaled;
use serde::{Deserialize, Serialize};

/// Exact venue units: price/quantity decimals and tick/lot granularity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Units {
    pub price_decimals: u8,
    pub quantity_decimals: u8,
    pub tick: i64,
    pub lot: i64,
}
impl Units {
    pub fn validate(&self) -> super::Result<()> {
        if self.tick <= 0
            || self.lot <= 0
            || self.price_decimals > 18
            || self.quantity_decimals > 18
        {
            return Err("invalid units".into());
        }
        Ok(())
    }
    pub fn level(&self, row: &[String; 2]) -> super::Result<(i64, i64)> {
        self.validate()?;
        let p = scaled(&row[0], self.price_decimals)?;
        let q = scaled(&row[1], self.quantity_decimals)?;
        if p <= 0 || q < 0 || p % self.tick != 0 || q % self.lot != 0 {
            return Err("off-grid depth level".into());
        }
        Ok((p, q))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitRules {
    pub symbol: String,
    pub version: u64,
    pub units: Units,
    pub min_price: i64,
    pub max_price: i64,
    pub min_quantity: i64,
    pub max_quantity: i64,
    pub min_notional_product_atoms: i128,
}
impl LimitRules {
    pub fn validate(&self) -> super::Result<()> {
        self.units.validate()?;
        if self.symbol.is_empty()
            || self.min_price < 0
            || self.max_price < 0
            || (self.max_price != 0 && self.min_price > self.max_price)
            || self.min_quantity <= 0
            || self.max_quantity < self.min_quantity
            || self.min_notional_product_atoms < 0
        {
            return Err("invalid LIMIT rules".into());
        }
        Ok(())
    }
    /// Upper bound on the spread supported by this venue's price domain.
    /// A disabled venue maximum leaves the representable atom bound.
    pub fn quote_spread_ceiling_ticks(&self) -> i64 {
        let upper_price = if self.max_price == 0 { i64::MAX } else { self.max_price };
        upper_price / self.units.tick
    }

    pub fn below_notional(&self, price: i64, quantity: i64) -> bool {
        i128::from(price) * i128::from(quantity) < self.min_notional_product_atoms
    }

    pub fn check(&self, price: i64, quantity: i64, reduce_only: bool) -> super::Result<()> {
        self.validate()?;
        if price <= 0
            || price % self.units.tick != 0
            || price < self.min_price
            || (self.max_price != 0 && price > self.max_price)
            || quantity < self.min_quantity
            || quantity > self.max_quantity
            || quantity % self.units.lot != 0
        {
            return Err("price/quantity filter violation".into());
        }
        if !reduce_only && self.below_notional(price, quantity) {
            return Err("minimum notional".into());
        }
        Ok(())
    }
}

/// Venue price protection around the official mark price (Binance USDⓈ-M
/// `PERCENT_PRICE`): a buy is accepted at or below `mark × multiplier_up`,
/// a sell at or above `mark × multiplier_down`. The multipliers are integers
/// at `multiplier_decimals` (`"1.1500"` at 4 is 11500).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceBand {
    pub multiplier_up: i64,
    pub multiplier_down: i64,
    pub multiplier_decimals: u8,
}

impl PriceBand {
    pub fn validate(&self) -> super::Result<()> {
        if self.multiplier_decimals > 18 {
            return Err("price band precision unsupported".into());
        }
        let one = 10i64.pow(u32::from(self.multiplier_decimals));
        if self.multiplier_down <= 0 || self.multiplier_down > one || self.multiplier_up < one {
            return Err("invalid price band multipliers".into());
        }
        Ok(())
    }
    /// The venue's inclusive price-atom bounds around `mark` (a buy at or
    /// below `mark × up`, a sell at or above `mark × down`), rounded towards
    /// the permitted side. Exact integers; an overflow is an error.
    pub(crate) fn quote_bounds(&self, mark: &crate::facts::OfficialMark) -> super::Result<[i128; 2]> {
        self.validate()?;
        if !mark.valid() {
            return Err("invalid price band check".into());
        }
        let scale = 10i128.pow(u32::from(self.multiplier_decimals));
        // Split before multiplying. The integer and signed sub-atom
        // products each fit i64 × i64, even at 18 decimal places.
        let bound = |multiplier: i64, ceil: bool| {
            let multiplier = i128::from(multiplier);
            let (fraction, unit) = mark.residual.map_or((0, 1), |r| {
                (i128::from(r.numerator) * multiplier, 10i128.pow(u32::from(r.scale)))
            });
            let whole = i128::from(mark.price_atoms) * multiplier + fraction.div_euclid(unit);
            let remainder = whole % scale != 0 || fraction.rem_euclid(unit) != 0;
            whole / scale + i128::from(ceil && remainder)
        };
        Ok([bound(self.multiplier_down, true), bound(self.multiplier_up, false)])
    }
}
