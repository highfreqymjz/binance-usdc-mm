//! The account's actual Binance commission against the bound fee schedule.
//! `GET /fapi/v1/commissionRate` returns rates as decimal fractions
//! ("0.0002" = 2 bp); the core holds them exactly in 1/1000 bp
//! (`FEE_RATE_DENOMINATOR` = 10^7), so 0 and negative maker rebates such as
//! -0.1 bp ("-0.00001" = -100) are represented without rounding.
//! <https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/User-Commission-Rate>
use crate::{Result, execution::Binding};
use mm_core::contracts::FeeSchedule;
use serde_json::Value;

/// One fee rate: a decimal fraction, exactly in millibp (7 decimals).
fn millibp(v: &Value) -> Result<i64> {
    let raw = v.as_str().ok_or("missing commission rate")?;
    mm_core::atoms(raw, 7).map_err(|_| "commission rate finer than 1/1000 bp".into())
}

/// `(maker, taker)` in 1/1000 bp for the bound symbol.
pub fn binance_commission(binding: &Binding, raw: &[u8]) -> Result<(i64, i64)> {
    binding.validate()?;
    commission_for_symbol(&binding.contract.identity.instrument, raw)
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
