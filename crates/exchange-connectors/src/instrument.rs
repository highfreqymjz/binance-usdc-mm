//! Discovery verifies supplied exact contract rules; account margin/fee rules
//! are deliberately not inferred from public instrument metadata.
use crate::{Result, Venue, decimal, execution::Binding};
use serde_json::Value;
/// `validate`, and the kernel's `maximum_orders` (concurrent nonterminal
/// orders) within the venue's per-symbol open-order limit (Binance
/// MAX_NUM_ORDERS; Kraken lists none). Recovery runs this at every start.
pub fn validate_orders(binding: &Binding, raw: &[u8], maximum_orders: usize) -> Result<()> {
    validate(binding, raw)?;
    if binding.venue == Venue::Binance {
        let c = &binding.contract;
        let spec = binance_protocol::metadata::compile(
            raw,
            &c.identity.instrument,
            c.identity.rules_version,
        )?;
        if let Some(limit) = spec.max_num_orders
            && u64::try_from(maximum_orders).map_or(true, |n| n > limit)
        {
            return Err(format!(
                "maximum_orders {maximum_orders} exceeds Binance MAX_NUM_ORDERS {limit}"
            ));
        }
    }
    Ok(())
}
pub fn validate(binding: &Binding, raw: &[u8]) -> Result<()> {
    binding.validate()?;
    let c = &binding.contract;
    if binding.venue == Venue::Binance {
        let spec = binance_protocol::metadata::compile(
            raw,
            &c.identity.instrument,
            c.identity.rules_version,
        )?;
        if spec.status != "TRADING"
            || spec.margin_asset != c.identity.settlement_currency
            || mm_core::joint::controller::fingerprint(&spec.rules)?
                != mm_core::joint::controller::fingerprint(&c.limits)?
            || c.multiplier_numerator != c.multiplier_denominator
        {
            return Err("Binance discovered rules differ from bound contract".into());
        }
        // Every order the bound capabilities can send must be one the symbol
        // accepts: GTX (post only) quotes, IOC reduce-only limits, MARKET
        // reduce-only orders within MARKET_LOT_SIZE.
        let caps = &c.capabilities;
        let tif = |t: &str| spec.time_in_force.iter().any(|x| x == t);
        let kind = |t: &str| spec.order_types.iter().any(|x| x == t);
        if ((caps.post_only || caps.amend_loses_priority) && !(tif("GTX") && kind("LIMIT")))
            || (caps.reduce_only_limit && !(tif("IOC") && kind("LIMIT")))
            || (caps.reduce_only_market && !kind("MARKET"))
        {
            return Err("Binance symbol does not accept the bound order types".into());
        }
        if let Some(market) = &c.market_limits
            && spec
                .market_rules
                .as_ref()
                .map(mm_core::joint::controller::fingerprint)
                .transpose()?
                != Some(mm_core::joint::controller::fingerprint(market)?)
        {
            return Err("Binance MARKET_LOT_SIZE differs from bound market rules".into());
        }
        // The kernel withholds quotes outside the bound band; a band other
        // than the venue's would let it send orders the venue refuses (or
        // hold back ones it accepts), so it must be the venue's exactly.
        if spec.percent_price != c.price_band {
            return Err("Binance PERCENT_PRICE differs from the bound price band".into());
        }
        return Ok(());
    }
    if c.price_band.is_some() {
        return Err("Kraken contracts carry no price band".into());
    }
    let v: Value = serde_json::from_slice(raw).map_err(|_| "invalid instrument response")?;
    let mut found = v["instruments"]
        .as_array()
        .ok_or("missing instruments")?
        .iter()
        .filter(|i| i["symbol"].as_str() == Some(&c.identity.instrument));
    let i = found.next().ok_or("instrument not listed")?;
    if found.next().is_some()
        || i["tradeable"] != true
        || i["type"] != "flexible_futures"
        || i["isExpired"] == true
        || i["suspended"] == true
    {
        return Err("unsupported or inactive Kraken linear perpetual".into());
    }
    if decimal(&i["tickSize"], c.units().price_decimals)? != c.units().tick {
        return Err("Kraken tick differs from bound units".into());
    }
    let precision = i["contractValueTradePrecision"]
        .as_u64()
        .ok_or("missing Kraken trade precision")?;
    let decimals = u64::from(c.units().quantity_decimals);
    if precision > decimals
        || decimals - precision > 18
        || c.units().lot != 10i64.pow((decimals - precision) as u32)
    {
        return Err("Kraken quantity grid mismatch".into());
    }
    // Compare rational multiplier without float conversion or truncation.
    let multiplier = decimal(&i["contractSize"], 18)?;
    if i128::from(multiplier).checked_mul(c.multiplier_denominator)
        != c.multiplier_numerator.checked_mul(10i128.pow(18))
    {
        return Err("Kraken contract multiplier mismatch".into());
    }
    Ok(())
}
