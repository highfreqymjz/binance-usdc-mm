//! Exact venue-neutral quantities and basic order constraints.
mod decimal;
pub mod rules;
use serde::{Deserialize, Serialize};
pub type Result<T> = std::result::Result<T, String>;
pub fn atoms(s: &str, scale: u8) -> Result<i64> {
    decimal::scaled(s, scale).map_err(|e| e.to_string())
}
pub fn wide_atoms(s: &str, scale: u8) -> Result<i128> {
    decimal::scaled_wide(s, scale).map_err(|e| e.to_string())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Units {
    pub price_decimals: u8,
    pub quantity_decimals: u8,
    pub tick: i64,
    pub lot: i64,
}
impl Units {
    pub fn validate(&self) -> Result<()> {
        if self.tick <= 0
            || self.lot <= 0
            || self.price_decimals > 18
            || self.quantity_decimals > 18
        {
            return Err("invalid units".into());
        }
        Ok(())
    }
    pub fn level(&self, row: &[String; 2]) -> Result<(i64, i64)> {
        self.validate()?;
        let p = atoms(&row[0], self.price_decimals)?;
        let q = atoms(&row[1], self.quantity_decimals)?;
        if p <= 0 || q < 0 || p % self.tick != 0 || q % self.lot != 0 {
            return Err("off-grid depth level".into());
        }
        Ok((p, q))
    }
}
