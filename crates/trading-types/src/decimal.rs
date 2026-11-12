type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
pub enum Error {
    Overflow,
    Invalid(String),
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Overflow => write!(f, "decimal overflow"),
            Self::Invalid(s) => write!(f, "{s}"),
        }
    }
}

/// Exact decimal, including exponent. Never traverses binary floating point.
pub fn scaled(raw: &str, decimals: u8) -> Result<i64> {
    i64::try_from(scaled_wide(raw, decimals)?).map_err(|_| Error::Overflow)
}

pub fn scaled_wide(raw: &str, decimals: u8) -> Result<i128> {
    let (n, shift, negative) = parse(raw, decimals)?;
    let factor = 10i128
        .checked_pow(shift.unsigned_abs())
        .ok_or(Error::Overflow)?;
    let mut n = n;
    if shift >= 0 {
        n = n.checked_mul(factor).ok_or(Error::Overflow)?;
    } else {
        if n % factor != 0 {
            return Err(Error::Invalid("precision loss".into()));
        }
        n /= factor;
    }
    Ok(if negative { -n } else { n })
}

/// `raw` in units of `10^-decimals`, rounded to the nearest unit, a tie
/// away from zero. Exact (no binary floating point) up to the rounding.
pub fn scaled_wide_nearest(raw: &str, decimals: u8) -> Result<i128> {
    let (n, shift, negative) = parse(raw, decimals)?;
    let factor = 10i128
        .checked_pow(shift.unsigned_abs())
        .ok_or(Error::Overflow)?;
    let n = if shift >= 0 {
        n.checked_mul(factor).ok_or(Error::Overflow)?
    } else {
        let (q, r) = (n / factor, n % factor);
        // r < factor, so 2r cannot overflow when factor fits.
        if r.checked_mul(2).ok_or(Error::Overflow)? >= factor {
            q + 1
        } else {
            q
        }
    };
    Ok(if negative { -n } else { n })
}

/// Unsigned digits, the power of ten that scales them to `10^-decimals`
/// units, and the sign.
fn parse(raw: &str, decimals: u8) -> Result<(i128, i32, bool)> {
    if raw.is_empty() || raw.len() > 64 || decimals > 18 {
        return Err(Error::Invalid("decimal".into()));
    }
    let (negative, s) = raw.strip_prefix('-').map_or((false, raw), |s| (true, s));
    let mut split = s.split(['e', 'E']);
    let mantissa = split.next().unwrap_or("");
    let exponent: i32 = split.next().map_or(Ok(0), |e| {
        e.parse().map_err(|_| Error::Invalid("exponent".into()))
    })?;
    if split.next().is_some() || exponent.abs_diff(0) > 64 {
        return Err(Error::Invalid("exponent".into()));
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
                    .ok_or(Error::Overflow)?;
                digits += 1;
                if dot {
                    frac += 1;
                }
            }
            b'.' if !dot && digits > 0 => dot = true,
            _ => return Err(Error::Invalid("decimal syntax".into())),
        }
    }
    if digits == 0 || mantissa.ends_with('.') {
        return Err(Error::Invalid("decimal syntax".into()));
    }
    let shift = i32::from(decimals) + exponent - frac;
    if shift.abs_diff(0) > 38 {
        return Err(Error::Overflow);
    }
    Ok((n, shift, negative))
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
