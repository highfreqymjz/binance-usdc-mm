//! Discovery verifies supplied exact contract rules; account margin/fee rules
//! are deliberately not inferred from public instrument metadata.
use crate::{Result, execution::Binding};
/// `validate`, and the kernel's `maximum_orders` (concurrent nonterminal
/// orders) within the venue's per-symbol open-order limit (Binance
/// MAX_NUM_ORDERS is none). Recovery runs this at every start.
pub fn validate_orders(binding: &Binding, raw: &[u8], maximum_orders: usize) -> Result<()> {
    validate(binding, raw)?;
    let c = &binding.contract;
    let spec =
        crate::protocol::metadata::compile(raw, &c.identity.instrument, c.identity.rules_version)?;
    if let Some(limit) = spec.max_num_orders
        && u64::try_from(maximum_orders).map_or(true, |n| n > limit)
    {
        return Err(format!(
            "maximum_orders {maximum_orders} exceeds Binance MAX_NUM_ORDERS {limit}"
        ));
    }
    Ok(())
}
pub fn validate(binding: &Binding, raw: &[u8]) -> Result<()> {
    binding.validate()?;
    let c = &binding.contract;
    let spec =
        crate::protocol::metadata::compile(raw, &c.identity.instrument, c.identity.rules_version)?;
    if let Some(reference) = &c.identity.reference_market {
        let other = crate::protocol::metadata::compile(raw, &reference.symbol, c.identity.rules_version)?;
        if reference.units != other.rules.units || reference.symbol == c.identity.instrument || other.status != "TRADING" || other.base_asset != spec.base_asset {
            return Err("reference market differs from bound underlying or is unavailable".into());
        }
    }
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
    Ok(())
}
