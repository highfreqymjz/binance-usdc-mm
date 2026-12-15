//! The account's actual Binance commission against the bound fee schedule.
//! `GET /fapi/v1/commissionRate` returns rates as decimal fractions
//! ("0.0002" = 2 bp); the core holds them exactly in 1/1000 bp
//! (`FEE_RATE_DENOMINATOR` = 10^7), so 0 and negative maker rebates such as
//! -0.1 bp ("-0.00001" = -100) are represented without rounding.
//! <https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/User-Commission-Rate>
use crate::Result;
use mm_core::contracts::FeeSchedule;
use serde_json::Value;

/// One fee rate: a decimal fraction, exactly in millibp (7 decimals).
fn millibp(v: &Value) -> Result<i64> {
    let raw = v.as_str().ok_or("missing commission rate")?;
    mm_core::atoms(raw, 7).map_err(|_| "commission rate finer than 1/1000 bp".into())
}

/// Decode an authenticated response before a contract exists at first installation.
pub fn commission_for_symbol(symbol: &str, raw: &[u8]) -> Result<(i64, i64)> {
    let v: Value = serde_json::from_slice(raw).map_err(|_| "invalid commission JSON")?;
    if v["symbol"].as_str() != Some(symbol) {
        return Err("commission for another symbol".into());
    }
    Ok((
        millibp(&v["makerCommissionRate"])?,
        millibp(&v["takerCommissionRate"])?,
    ))
}

/// The versioned wealth kernel prices fills at the account's quoted signed
/// rates. A change in either rate requires a matching contract and release.
pub fn check_schedule(schedule: &FeeSchedule, actual: (i64, i64)) -> Result<()> {
    schedule.validate()?;
    let quoted = (schedule.maker_fee_millibp, schedule.taker_fee_millibp);
    if quoted != actual {
        return Err(format!(
            "account commission differs from bound schedule (actual maker/taker {:?}, bound {:?} millibp)",
            actual, quoted
        ));
    }
    Ok(())
}

/// Reported signed commission in settlement atoms and its exact residual.
/// Retain a fill with missing fees when the venue asset or precision cannot
/// be booked in the bound settlement ledger. The original frame remains evidence.
pub(crate) fn reported(amount: Option<&str>, asset: Option<&str>, settlement: &str, scale: u8) -> (Option<i128>, i128) {
    if asset == Some(settlement)
        && let Some((atoms, residual)) = amount.and_then(|s| mm_core::rounded_atoms(s, scale).ok())
    {
        return (Some(atoms), residual);
    }
    (None, 0)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_rates_must_match_both_sides_of_the_bound_symbol() {
        let raw = br#"{"symbol":"SOLUSDC","makerCommissionRate":"-0.00001","takerCommissionRate":"0.0004"}"#;
        let rates = commission_for_symbol("SOLUSDC", raw).unwrap();
        assert_eq!(rates, (-100, 4000));
        assert!(commission_for_symbol("BTCUSDC", raw).is_err());
        assert!(commission_for_symbol("SOLUSDC", br#"{"symbol":"SOLUSDC","makerCommissionRate":"0"}"#).is_err());
        let schedule = FeeSchedule {
            venue: "binance".into(), instrument: "SOLUSDC".into(), account: "fixture".into(),
            source: "fixture".into(), version: 1, effective_ms: 1, expires_ms: None,
            maker_fee_millibp: -100, taker_fee_millibp: 4000,
            fee_currency: "USDC".into(), eligible: true, rounding_scale: 8,
        };
        check_schedule(&schedule, rates).unwrap();
        assert!(check_schedule(&schedule, (0, rates.1)).is_err());
        assert!(check_schedule(&schedule, (rates.0, 0)).is_err());
    }
}
