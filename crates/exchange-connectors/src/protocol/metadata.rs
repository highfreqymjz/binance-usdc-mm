//! Compile unit grids from exchange filters, never from display precision.
use crate::{Result, Units, atoms, wide_atoms};
use mm_core::rules::{LimitRules, PriceBand};
use serde_json::Value;
pub struct Instrument {
    pub rules: LimitRules,
    pub status: String,
    pub margin_asset: String,
    pub liquidation_fee_18: i128,
    pub post_only_limit: bool,
    pub ioc_limit: bool,
    pub market_order: bool,
    /// MARKET_LOT_SIZE as rules on the same grid (market-order quantity
    /// bounds); `None` when the filter is absent.
    pub market_rules: Option<LimitRules>,
    /// PERCENT_PRICE: the price band around the mark price (buy at most
    /// `markPrice × multiplierUp`, sell at least `markPrice ×
    /// multiplierDown`); `None` when the filter is absent.
    pub percent_price: Option<PriceBand>,
    /// MAX_NUM_ORDERS `limit`: open orders an account may have on the
    /// symbol, algo orders included; `None` when the filter is absent.
    pub max_num_orders: Option<u64>,
}
fn str_field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or(format!("missing {key}"))
}
fn scale(raw: &str) -> Result<u8> {
    if raw.is_empty()
        || raw.bytes().any(|b| !b.is_ascii_digit() && b != b'.')
        || raw.matches('.').count() > 1
    {
        return Err("invalid filter decimal".into());
    }
    let trimmed = raw.trim_end_matches('0');
    let n = trimmed.split_once('.').map_or(0, |(_, frac)| frac.len());
    let n = u8::try_from(n).map_err(|_| "filter scale overflow")?;
    if n > 18 {
        return Err("filter precision unsupported".into());
    }
    Ok(n)
}
/// `root` is the parsed exchangeInfo reply; one parse serves every symbol
/// and the rate limits.
pub fn compile(root: &Value, symbol: &str, version: u64) -> Result<Instrument> {
    let symbols = root
        .get("symbols")
        .and_then(Value::as_array)
        .ok_or("missing symbol array")?;
    let mut found = symbols
        .iter()
        .filter(|s| s.get("symbol").and_then(Value::as_str) == Some(symbol));
    let s = found.next().ok_or("symbol not found")?;
    if found.next().is_some() {
        return Err("duplicate symbol".into());
    }
    if let Some(size) = s.get("contractSize") {
        let text = match size {
            Value::String(text) => text.clone(),
            Value::Number(value) => value.to_string(),
            _ => return Err("invalid contractSize".into()),
        };
        if wide_atoms(&text, 18)? != 10_i128.pow(18) {
            return Err("unsupported nonunit contractSize".into());
        }
    }
    let base = str_field(s, "baseAsset")?;
    let quote = str_field(s, "quoteAsset")?;
    if base.is_empty() || base == quote || symbol.strip_suffix(quote) != Some(base)
        || str_field(s, "contractType")? != "PERPETUAL"
        || str_field(s, "marginAsset")? != quote
        || !matches!(quote, "USDT" | "USDC")
    {
        return Err("unsupported contract settlement".into());
    }
    if s.get("underlyingType")
        .and_then(Value::as_str)
        != Some("COIN")
    {
        return Err("unsupported underlying".into());
    }
    let filters = s
        .get("filters")
        .and_then(Value::as_array)
        .ok_or("missing filters")?;
    // Index only the filters consumed by quoting, protection and order bounds.
    let (mut price, mut qty, mut notional) = (None, None, None);
    let (mut market_lot, mut band, mut order_limit) = (None, None, None);
    for filter in filters {
        let Some(name) = filter.get("filterType").and_then(Value::as_str) else { continue };
        let slot = match name {
            "PRICE_FILTER" => &mut price,
            "LOT_SIZE" => &mut qty,
            "MIN_NOTIONAL" => &mut notional,
            "MARKET_LOT_SIZE" => &mut market_lot,
            "PERCENT_PRICE" => &mut band,
            "MAX_NUM_ORDERS" => &mut order_limit,
            _ => continue,
        };
        if slot.replace(filter).is_some() { return Err(format!("duplicate {name}")); }
    }
    let price = price.ok_or("missing PRICE_FILTER")?;
    let qty = qty.ok_or("missing LOT_SIZE")?;
    let notional = notional.ok_or("missing MIN_NOTIONAL")?;
    let pd = scale(str_field(price, "tickSize")?)?;
    let qd = scale(str_field(qty, "stepSize")?)?;
    let cash_scale = pd
        .checked_add(qd)
        .filter(|x| *x <= 18)
        .ok_or("unsupported product scale")?;
    let rules = LimitRules {
        symbol: symbol.into(),
        version,
        units: Units {
            price_decimals: pd,
            quantity_decimals: qd,
            tick: atoms(str_field(price, "tickSize")?, pd)?,
            lot: atoms(str_field(qty, "stepSize")?, qd)?,
        },
        min_price: atoms(str_field(price, "minPrice")?, pd)?,
        max_price: atoms(str_field(price, "maxPrice")?, pd)?,
        min_quantity: atoms(str_field(qty, "minQty")?, qd)?,
        max_quantity: atoms(str_field(qty, "maxQty")?, qd)?,
        min_notional_product_atoms: wide_atoms(str_field(notional, "notional")?, cash_scale)?,
    };
    rules.validate()?;
    let market_rules = market_lot.map(|market| -> Result<LimitRules> {
        if atoms(str_field(market, "stepSize")?, qd)? != rules.units.lot {
            return Err("market lot differs from limit lot".into());
        }
        let market = LimitRules {
            min_quantity: atoms(str_field(market, "minQty")?, qd)?,
            max_quantity: atoms(str_field(market, "maxQty")?, qd)?,
            ..rules.clone()
        };
        market.validate()?;
        Ok(market)
    }).transpose()?;
    let percent_price = band.map(percent_price).transpose()?;
    let max_num_orders = order_limit.map(|filter| {
        filter.get("limit").and_then(Value::as_u64).filter(|n| *n > 0)
            .ok_or("invalid MAX_NUM_ORDERS limit")
    }).transpose()?;
    // Inspect every element, including those after both matches, so malformed
    // metadata cannot be accepted just because the required flags came first.
    let supports = |field: &str, first: &str, second: &str| -> Result<(bool, bool)> {
        let values = s.get(field).and_then(Value::as_array).ok_or_else(|| format!("missing {field}"))?;
        let mut found = (false, false);
        for value in values {
            let name = value.as_str().ok_or_else(|| format!("invalid {field}"))?;
            found.0 |= name == first;
            found.1 |= name == second;
        }
        Ok(found)
    };
    let (gtx, ioc) = supports("timeInForce", "GTX", "IOC")?;
    let (limit, market_order) = supports("orderTypes", "LIMIT", "MARKET")?;
    Ok(Instrument {
        rules,
        status: str_field(s, "status")?.into(),
        margin_asset: quote.into(),
        liquidation_fee_18: wide_atoms(str_field(s, "liquidationFee")?, 18)?,
        post_only_limit: limit && gtx,
        ioc_limit: limit && ioc,
        market_order,
        market_rules,
        percent_price,
        max_num_orders,
    })
}
/// `multiplierUp` / `multiplierDown` as exact integers at
/// `multiplierDecimal` (a number, or a string of digits); more fractional
/// digits than that are refused, never rounded.
fn percent_price(f: &Value) -> Result<PriceBand> {
    let decimals = match f.get("multiplierDecimal") {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().ok()
        }
        _ => None,
    }
    .and_then(|n| u8::try_from(n).ok())
    .filter(|n| *n <= 18)
    .ok_or("invalid PERCENT_PRICE multiplierDecimal")?;
    let multiplier = |key: &str| -> Result<i64> {
        let raw = str_field(f, key)?;
        if scale(raw)? > decimals {
            return Err(format!("PERCENT_PRICE {key} finer than multiplierDecimal"));
        }
        atoms(raw, decimals)
    };
    let band = PriceBand {
        multiplier_up: multiplier("multiplierUp")?,
        multiplier_down: multiplier("multiplierDown")?,
        multiplier_decimals: decimals,
    };
    band.validate()?;
    Ok(band)
}
