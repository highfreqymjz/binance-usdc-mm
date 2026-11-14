//! The account's actual Binance commission against the bound fee schedule.
//! `GET /fapi/v1/commissionRate` returns rates as decimal fractions
//! ("0.0002" = 2 bp); the core holds them exactly in 1/1000 bp
//! (`FEE_RATE_DENOMINATOR` = 10^7), so 0 and negative maker rebates such as
//! -0.1 bp ("-0.00001" = -100) are represented without rounding.
//! <https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/User-Commission-Rate>
use crate::{Result, Venue, execution::Binding};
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
    if binding.venue != Venue::Binance {
        return Err("Binance commission on another venue".into());
    }
    let v: Value = serde_json::from_slice(raw).map_err(|_| "invalid commission JSON")?;
    if v["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
        return Err("commission for another symbol".into());
    }
    Ok((
        millibp(&v["makerCommissionRate"])?,
        millibp(&v["takerCommissionRate"])?,
    ))
}

/// The bound schedule may be no cheaper than what the account pays: the fee
/// gate decides on it. A promotion that ends raises the actual rates above
/// the schedule, and this then refuses until the schedule is updated.
/// The account's actual maker rate must be exactly zero: any positive or
/// negative maker rate blocks new risk until a schedule in effect is bound.
pub fn check_schedule(schedule: &FeeSchedule, actual: (i64, i64)) -> Result<()> {
    let (maker, taker) = actual;
    if maker != 0 {
        return Err(format!(
            "account maker fee {maker} millibp is not exactly zero; new risk is blocked"
        ));
    }
    if schedule.maker_fee_millibp < maker || schedule.taker_fee_millibp < taker {
        return Err(format!(
            "bound fee schedule (maker {} / taker {} millibp) is below the account's \
             actual commission (maker {maker} / taker {taker} millibp)",
            schedule.maker_fee_millibp, schedule.taker_fee_millibp
        ));
    }
    Ok(())
}
