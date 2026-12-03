//! Discovery verifies supplied exact contract rules; account margin/fee rules
//! are deliberately not inferred from public instrument metadata.
use crate::{Result, execution::Binding};
use mm_core::request_budget::Limit;
use serde_json::Value;
use std::collections::BTreeMap;
/// What the request budget and the bound contract take from one
/// `/fapi/v1/exchangeInfo` reply (the whole market's rules, 1–2 MB): formed
/// from one parse by the worker that read it (`rest::Response::derive`).
/// Nothing here depends on kernel state; the event thread compares these
/// with the budget, the order bound and the clock.
#[derive(Debug, Clone)]
pub struct OfficialRules {
    /// `rateLimits` (`binance_request_load::parse_limits`).
    pub limits: Result<BTreeMap<String, Limit>>,
    /// `validate` against the binding: the symbol's MAX_NUM_ORDERS.
    pub max_num_orders: Result<Option<u64>>,
}
pub fn official_rules(binding: &Binding, parsed: &Result<Value>) -> OfficialRules {
    match parsed {
        Ok(root) => OfficialRules {
            limits: crate::binance_request_load::parse_limits(root),
            max_num_orders: validate(binding, root),
        },
        Err(reason) => OfficialRules {
            limits: Err(format!("invalid exchangeInfo rateLimits: {reason}")),
            max_num_orders: Err(reason.clone()),
        },
    }
}
/// The kernel's `maximum_orders` (concurrent nonterminal orders) within the
/// venue's per-symbol open-order limit (Binance MAX_NUM_ORDERS; none when
/// the filter is absent). Recovery checks this at every rules read.
pub fn check_orders(max_num_orders: Option<u64>, maximum_orders: usize) -> Result<()> {
    if let Some(limit) = max_num_orders
        && u64::try_from(maximum_orders).map_or(true, |n| n > limit)
    {
        return Err(format!(
            "maximum_orders {maximum_orders} exceeds Binance MAX_NUM_ORDERS {limit}"
        ));
    }
    Ok(())
}
/// The parsed exchangeInfo reply against the bound contract; the symbol's
/// MAX_NUM_ORDERS when they agree.
pub fn validate(binding: &Binding, raw: &Value) -> Result<Option<u64>> {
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
    Ok(spec.max_num_orders)
}
