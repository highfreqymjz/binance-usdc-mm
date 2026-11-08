//! Exact basic LIMIT filters. Other venue/account filters require additional safety checks.
use crate::{Result, Units};
use serde::{Deserialize, Serialize};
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
    pub fn validate(&self) -> Result<()> {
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
    pub fn check(&self, price: i64, quantity: i64, reduce_only: bool) -> Result<()> {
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
    pub fn quantity_domain(&self, price: i64, reduce_only: bool) -> Result<Option<(i64, i64)>> {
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
