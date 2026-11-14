//! Exact order rules and price bands derived from exchange filters.
//! Moved in from the retired `trading-types` crate (§17.1: 精确单位归核心).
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// Legal integer lot count interval at a price. No amount buckets or equity fractions.
    pub fn quantity_domain(
        &self,
        price: i64,
        reduce_only: bool,
    ) -> super::Result<Option<(i64, i64)>> {
        self.validate()?;
        if price <= 0
            || price % self.units.tick != 0
            || price < self.min_price
            || (self.max_price != 0 && price > self.max_price)
        {
            return Err("illegal price".into());
        }
        let lot = i128::from(self.units.lot);
        let ceil = |n: i128, d: i128| n / d + i128::from(n % d != 0);
        let mut min = ceil(i128::from(self.min_quantity), lot);
        if !reduce_only {
            min = min.max(ceil(
                self.min_notional_product_atoms,
                i128::from(price) * lot,
            ));
        }
        let max = i128::from(self.max_quantity) / lot;
        if min > max {
            return Ok(None);
        }
        Ok(Some((
            i64::try_from(min).map_err(|_| "quantity overflow")?,
            i64::try_from(max).map_err(|_| "quantity overflow")?,
        )))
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
        self.validate()?;
        let margin = i128::from(margin_bp);
        if side == 0 || price <= 0 || mark <= 0 || margin >= BP {
            return Err("invalid price band check".into());
        }
        let one = 10i128.pow(u32::from(self.multiplier_decimals));
        let quoted = i128::from(price)
            .checked_mul(one)
            .and_then(|x| x.checked_mul(BP))
            .ok_or("price band overflow")?;
        let (multiplier, factor) = if side > 0 {
            (self.multiplier_up, BP - margin)
        } else {
            (self.multiplier_down, BP + margin)
        };
        let bound = i128::from(mark)
            .checked_mul(i128::from(multiplier))
            .and_then(|x| x.checked_mul(factor))
            .ok_or("price band overflow")?;
        Ok(if side > 0 {
            quoted <= bound
        } else {
            quoted >= bound
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn band() -> PriceBand {
        // The documentation example: multiplierUp 1.1500, multiplierDown 0.8500.
        PriceBand {
            multiplier_up: 11_500,
            multiplier_down: 8_500,
            multiplier_decimals: 4,
        }
    }
    #[test]
    fn the_band_is_inclusive_at_its_edges() {
        let b = band();
        assert!(b.admits(1, 1150, 1000, 0).unwrap());
        assert!(!b.admits(1, 1151, 1000, 0).unwrap());
        assert!(b.admits(-1, 850, 1000, 0).unwrap());
        assert!(!b.admits(-1, 849, 1000, 0).unwrap());
        assert!(b.admits(1, 1, 1000, 0).unwrap());
        assert!(b.admits(-1, 1_000_000, 1000, 0).unwrap());
    }
    #[test]
    fn the_margin_narrows_the_band_on_the_side_it_binds() {
        let b = band();
        assert!(b.admits(1, 1148, 1000, 10).unwrap());
        assert!(!b.admits(1, 1149, 1000, 10).unwrap());
        assert!(b.admits(-1, 851, 1000, 10).unwrap());
        assert!(!b.admits(-1, 850, 1000, 10).unwrap());
        assert!(b.admits(1, 114_885, 100_000, 10).unwrap());
        assert!(!b.admits(1, 114_886, 100_000, 10).unwrap());
        assert!(b.admits(-1, 85_085, 100_000, 10).unwrap());
        assert!(!b.admits(-1, 85_084, 100_000, 10).unwrap());
    }
    #[test]
    fn invalid_bands_and_inputs_are_refused() {
        let mut b = band();
        b.multiplier_up = 9_999;
        assert!(b.validate().is_err());
        let mut b = band();
        b.multiplier_down = 0;
        assert!(b.validate().is_err());
        let mut b = band();
        b.multiplier_decimals = 19;
        assert!(b.validate().is_err());
        let b = band();
        assert!(b.admits(0, 1, 1, 0).is_err());
        assert!(b.admits(1, 1, 1, 10_000).is_err());
        let wide = PriceBand {
            multiplier_up: 10i64.pow(18),
            multiplier_down: 10i64.pow(18),
            multiplier_decimals: 18,
        };
        assert!(wide.admits(1, i64::MAX, i64::MAX, 0).is_err());
    }
}
