//! Exact decimal parsing, never traversing binary floating point.
//! Moved in from the retired `trading-types` crate (§17.1: 精确单位归核心).

/// Scale of the rounding differences `rounded_atoms` reports: `10^-18`
/// money units, the finest scale these decimals carry.
pub const RESIDUAL_DECIMALS: u8 = 18;

pub type Result<T> = std::result::Result<T, String>;

/// Exact decimal in units of `10^-decimals` (i64).
pub fn scaled(raw: &str, decimals: u8) -> Result<i64> {
    scaled_wide(raw, decimals)
        .map_err(|_| "decimal overflow".into())
        .and_then(|n| i64::try_from(n).map_err(|_| "decimal overflow".into()))
}

/// Exact decimal in units of `10^-decimals` (i128).
pub fn scaled_wide(raw: &str, decimals: u8) -> Result<i128> {
    let (n, shift, negative) = parse(raw, decimals)?;
    let factor = 10i128
        .checked_pow(shift.unsigned_abs())
        .ok_or_else(|| "decimal overflow".to_string())?;
    let mut n = n;
    if shift >= 0 {
        n = n
            .checked_mul(factor)
            .ok_or_else(|| "decimal overflow".to_string())?;
    } else {
        if n % factor != 0 {
            return Err("precision loss".into());
        }
        n /= factor;
    }
    Ok(if negative { -n } else { n })
}

/// `raw` in units of `10^-decimals`, rounded to the nearest unit, tie away from zero.
pub fn scaled_wide_nearest(raw: &str, decimals: u8) -> Result<i128> {
    let (n, shift, negative) = parse(raw, decimals)?;
    let factor = 10i128
        .checked_pow(shift.unsigned_abs())
        .ok_or_else(|| "decimal overflow".to_string())?;
    let n = if shift >= 0 {
        n.checked_mul(factor)
            .ok_or_else(|| "decimal overflow".to_string())?
    } else {
        let (q, r) = (n / factor, n % factor);
        if r.checked_mul(2)
            .ok_or_else(|| "decimal overflow".to_string())?
            >= factor
        {
            q + 1
        } else {
            q
        }
    };
    Ok(if negative { -n } else { n })
}

fn parse(raw: &str, decimals: u8) -> Result<(i128, i32, bool)> {
    if raw.is_empty() || raw.len() > 64 || decimals > 18 {
        return Err("decimal".into());
    }
    let (negative, s) = raw.strip_prefix('-').map_or((false, raw), |s| (true, s));
    let mut split = s.split(['e', 'E']);
    let mantissa = split.next().unwrap_or("");
    let exponent: i32 = split.next().map_or(Ok::<i32, String>(0), |e| {
        e.parse().map_err(|_| "exponent".into())
    })?;
    if split.next().is_some() || exponent.abs_diff(0) > 64 {
        return Err("exponent".to_string());
    }
    let mut n = 0i128;
    let mut dot = false;
    let mut frac = 0i32;
    let mut digits = 0;
    for b in mantissa.bytes() {
        match b {
            b'0'..=b'9' => {
                n = n
                    .checked_mul(10)
                    .and_then(|n| n.checked_add((b - b'0') as i128))
                    .ok_or_else(|| "decimal overflow".to_string())?;
                digits += 1;
                if dot {
                    frac += 1;
                }
            }
            b'.' if !dot && digits > 0 => dot = true,
            _ => return Err("decimal syntax".into()),
        }
    }
    if digits == 0 || mantissa.ends_with('.') {
        return Err("decimal syntax".into());
    }
    let shift = i32::from(decimals) + exponent - frac;
    if shift.abs_diff(0) > 38 {
        return Err("decimal overflow".into());
    }
    Ok((n, shift, negative))
}

/// A decimal money amount in `10^-scale` units rounded to the nearest atom
/// (tie away from zero), and the exact rounding difference `value - atoms`
/// in `10^-RESIDUAL_DECIMALS` units.
pub fn rounded_atoms(s: &str, scale: u8) -> Result<(i128, i128)> {
    if scale > RESIDUAL_DECIMALS {
        return Err("money scale above residual scale".to_string());
    }
    let fine = scaled_wide_nearest(s, RESIDUAL_DECIMALS)?;
    let factor = 10i128.pow(u32::from(RESIDUAL_DECIMALS - scale));
    let (q, r) = (fine / factor, fine % factor);
    let atoms = if r.abs() * 2 >= factor {
        q + r.signum()
    } else {
        q
    };
    let residual = fine
        .checked_sub(
            atoms
                .checked_mul(factor)
                .ok_or_else(|| "decimal overflow".to_string())?,
        )
        .ok_or_else(|| "decimal overflow".to_string())?;
    Ok((atoms, residual))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nearest_rounds_ties_away_from_zero_and_keeps_exact_values() {
        assert_eq!(scaled_wide_nearest("-0.00009142857", 4).unwrap(), -1);
        assert_eq!(scaled_wide_nearest("0.00004", 4).unwrap(), 0);
        assert_eq!(scaled_wide_nearest("0.00005", 4).unwrap(), 1);
        assert_eq!(scaled_wide_nearest("-0.00005", 4).unwrap(), -1);
        assert_eq!(scaled_wide_nearest("0.00685588921", 4).unwrap(), 69);
        assert_eq!(scaled_wide_nearest("1.5e-3", 4).unwrap(), 15);
        assert_eq!(scaled_wide_nearest("12", 4).unwrap(), 120000);
        assert_eq!(
            scaled_wide_nearest("-0.00009142857", 18).unwrap(),
            -91428570000000
        );
        assert!(scaled_wide("-0.00009142857", 4).is_err());
    }
}
