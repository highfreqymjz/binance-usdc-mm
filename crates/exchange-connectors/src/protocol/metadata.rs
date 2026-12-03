//! Compile unit grids from exchange filters, never from display precision.
use crate::{Result, Units, atoms, wide_atoms};
use mm_core::rules::{LimitRules, PriceBand};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Instrument {
    pub rules: LimitRules,
    pub status: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub margin_asset: String,
    pub additional_filters: Vec<Value>,
    pub time_in_force: Vec<String>,
    /// `orderTypes`; empty when the venue omits it.
    #[serde(default)]
    pub order_types: Vec<String>,
    /// MARKET_LOT_SIZE as rules on the same grid (market-order quantity
    /// bounds); `None` when the filter is absent.
    #[serde(default)]
    pub market_rules: Option<LimitRules>,
    /// PERCENT_PRICE: the price band around the mark price (buy at most
    /// `markPrice × multiplierUp`, sell at least `markPrice ×
    /// multiplierDown`); `None` when the filter is absent.
    #[serde(default)]
    pub percent_price: Option<PriceBand>,
    /// MAX_NUM_ORDERS `limit`: open orders an account may have on the
    /// symbol, algo orders included; `None` when the filter is absent.
    #[serde(default)]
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
    let get = |name: &str| -> Result<&Value> {
        let mut it = filters
            .iter()
            .filter(|f| f.get("filterType").and_then(Value::as_str) == Some(name));
        let v = it.next().ok_or(format!("missing {name}"))?;
        if it.next().is_some() {
            return Err(format!("duplicate {name}"));
        }
        Ok(v)
    };
    let price = get("PRICE_FILTER")?;
    let qty = get("LOT_SIZE")?;
    let notional = get("MIN_NOTIONAL")?;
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
    let market_rules = match filters
        .iter()
        .filter(|f| f.get("filterType").and_then(Value::as_str) == Some("MARKET_LOT_SIZE"))
        .count()
    {
        0 => None,
        1 => {
            let market = get("MARKET_LOT_SIZE")?;
            if atoms(str_field(market, "stepSize")?, qd)? != rules.units.lot {
                return Err("market lot differs from limit lot".into());
            }
            let market = LimitRules {
                min_quantity: atoms(str_field(market, "minQty")?, qd)?,
                max_quantity: atoms(str_field(market, "maxQty")?, qd)?,
                ..rules.clone()
            };
            market.validate()?;
            Some(market)
        }
        _ => return Err("duplicate MARKET_LOT_SIZE".into()),
    };
    let percent_price = match filters
        .iter()
        .filter(|f| f.get("filterType").and_then(Value::as_str) == Some("PERCENT_PRICE"))
        .count()
    {
        0 => None,
        1 => Some(percent_price(get("PERCENT_PRICE")?)?),
        _ => return Err("duplicate PERCENT_PRICE".into()),
    };
    let max_num_orders = match filters
        .iter()
        .filter(|f| f.get("filterType").and_then(Value::as_str) == Some("MAX_NUM_ORDERS"))
        .count()
    {
        0 => None,
        1 => Some(
            get("MAX_NUM_ORDERS")?
                .get("limit")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .ok_or("invalid MAX_NUM_ORDERS limit")?,
        ),
        _ => return Err("duplicate MAX_NUM_ORDERS".into()),
    };
    let additional_filters = filters
        .iter()
        .filter(|f| {
            !matches!(
                f.get("filterType").and_then(Value::as_str),
                Some(
                    "PRICE_FILTER"
                        | "LOT_SIZE"
                        | "MIN_NOTIONAL"
                        | "MARKET_LOT_SIZE"
                        | "PERCENT_PRICE"
                        | "MAX_NUM_ORDERS"
                )
            )
        })
        .cloned()
        .collect();
    let time_in_force = s
        .get("timeInForce")
        .and_then(Value::as_array)
        .ok_or("missing timeInForce")?
        .iter()
        .map(|x| {
            x.as_str()
                .map(str::to_owned)
                .ok_or("invalid timeInForce".into())
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Instrument {
        rules,
        status: str_field(s, "status")?.into(),
        base_asset: str_field(s, "baseAsset")?.into(),
        quote_asset: str_field(s, "quoteAsset")?.into(),
        margin_asset: str_field(s, "marginAsset")?.into(),
        additional_filters,
        time_in_force,
        order_types: match s.get("orderTypes") {
            None => vec![],
            Some(types) => types
                .as_array()
                .ok_or("invalid orderTypes")?
                .iter()
                .map(|x| {
                    x.as_str()
                        .map(str::to_owned)
                        .ok_or("invalid orderTypes".into())
                })
                .collect::<Result<Vec<_>>>()?,
        },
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
