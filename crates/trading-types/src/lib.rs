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
/// `s` in `10^-scale` units rounded to the nearest unit, a tie away from
/// zero; see `rounded_atoms` for the rounding difference.
pub fn nearest_atoms(s: &str, scale: u8) -> Result<i128> {
    decimal::scaled_wide_nearest(s, scale).map_err(|e| e.to_string())
}
/// Scale of the rounding differences `rounded_atoms` reports: `10^-18`
/// money units, the finest scale these decimals carry.
pub const RESIDUAL_DECIMALS: u8 = 18;
/// A decimal money amount in `10^-scale` atoms rounded to the nearest atom
/// (tie away from zero), and the exact rounding difference `value - atoms`
/// in `10^-RESIDUAL_DECIMALS` units. The value itself is taken to
/// `10^-18` (nearest) first: digits beyond the 18th decimal are the only
/// information dropped, under `0.5e-18` per amount.
pub fn rounded_atoms(s: &str, scale: u8) -> Result<(i128, i128)> {
    if scale > RESIDUAL_DECIMALS {
        return Err("money scale above residual scale".into());
    }
    let fine = nearest_atoms(s, RESIDUAL_DECIMALS)?;
    let factor = 10i128.pow(u32::from(RESIDUAL_DECIMALS - scale));
    let (q, r) = (fine / factor, fine % factor);
    let atoms = if r.abs() * 2 >= factor {
        q + r.signum()
    } else {
        q
    };
    let residual = fine
        .checked_sub(atoms.checked_mul(factor).ok_or("money overflow")?)
        .ok_or("money overflow")?;
    Ok((atoms, residual))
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
#[cfg(test)]
mod money_tests {
    use super::*;
    #[test]
    fn rounded_atoms_keeps_the_exact_difference() {
        // The documented Kraken maker fee (fills page example).
        assert_eq!(
            rounded_atoms("-0.00009142857", 4).unwrap(),
            (-1, 8_571_430_000_000)
        );
        assert_eq!(
            rounded_atoms("0.00685588921", 4).unwrap(),
            (69, -44_110_790_000_000)
        );
        assert_eq!(rounded_atoms("1.25", 4).unwrap(), (12_500, 0));
        assert_eq!(
            rounded_atoms("-0.00005", 4).unwrap(),
            (-1, 50_000_000_000_000)
        );
        // atoms * 10^14 + residual is the value at 10^-18.
        for s in ["0.215294", "-3.14159265358979", "1e-20", "123456.000049999"] {
            let (a, r) = rounded_atoms(s, 4).unwrap();
            assert_eq!(a * 10i128.pow(14) + r, nearest_atoms(s, 18).unwrap(), "{s}");
            assert!(r.abs() * 2 <= 10i128.pow(14), "{s}");
        }
    }
}
