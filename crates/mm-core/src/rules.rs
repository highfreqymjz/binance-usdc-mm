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
        let notional = i128::from(price) * i128::from(quantity);
        if !reduce_only && notional < self.min_notional_product_atoms {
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

/// Basis points in one.
const BP: i128 = 10_000;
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
    /// Whether a limit at `price` on `side` (positive buys, negative sells)
    /// passes against `mark` (both in price atoms), with the band narrowed
    /// by `margin_bp` on the side it binds: a buy must be at or below
    /// `mark × up × (1 − margin)`, a sell at or above
    /// `mark × down × (1 + margin)`. Exact integers; an overflow is an error.
    pub fn admits(&self, side: i64, price: i64, mark: i64, margin_bp: u32) -> super::Result<bool> {
        if side == 0 || price <= 0 {
            return Err("invalid price band check".into());
        }
        let [minimum_ask, maximum_bid] = self.quote_bounds(mark, margin_bp)?;
        Ok(if side > 0 {
            i128::from(price) <= maximum_bid
        } else {
            i128::from(price) >= minimum_ask
        })
    }

    /// Inclusive price-atom bounds, rounded towards the permitted side.
    pub(crate) fn quote_bounds(&self, mark: i64, margin_bp: u32) -> super::Result<[i128; 2]> {
        self.validate()?;
        let margin = i128::from(margin_bp);
        if mark <= 0 || margin >= BP {
            return Err("invalid price band check".into());
        }
        let scale = 10i128.pow(u32::from(self.multiplier_decimals)) * BP;
        let numerator = |multiplier: i64, factor: i128| {
            i128::from(mark)
                .checked_mul(i128::from(multiplier))
                .and_then(|value| value.checked_mul(factor))
                .ok_or("price band overflow")
        };
        let ask = numerator(self.multiplier_down, BP + margin)?;
        let bid = numerator(self.multiplier_up, BP - margin)?;
        Ok([ask / scale + i128::from(ask % scale != 0), bid / scale])
    }
}
