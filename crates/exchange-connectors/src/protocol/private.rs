//! Only typed ordinary-order execution events; unsupported events remain explicit errors.
use crate::{Result, Units, atoms};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Execution {
    pub symbol: String,
    pub client_id: String,
    pub order_id: u64,
    pub trade_id: Option<u64>,
    pub side: i64,
    pub last_quantity: i64,
    pub last_price: i64,
    pub cumulative_quantity: Option<i64>,
    pub original_quantity: Option<i64>,
    pub status: Option<String>,
    pub fee: Option<i128>,
    #[serde(default)]
    pub fee_residual: i128,
    pub fee_asset: Option<String>,
    pub fee_raw: Option<String>,
    pub event_ms: u64,
    pub transaction_ms: u64,
}
fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v.get(k)
        .and_then(Value::as_str)
        .ok_or(format!("missing/string field {k}"))
}
fn number(v: &Value, k: &str) -> Result<u64> {
    v.get(k)
        .and_then(Value::as_u64)
        .ok_or(format!("missing/unsigned field {k}"))
}
pub fn execution(
    bytes: &[u8],
    units: &Units,
    symbol: &str,
    fee_asset_expected: &str,
) -> Result<Execution> {
    let scale = units
        .price_decimals
        .checked_add(units.quantity_decimals)
        .filter(|n| *n <= 18)
        .ok_or("unsupported economic atom scale")?;
    execution_with_money_scale(bytes, units, symbol, fee_asset_expected, scale)
}
/// Money scale belongs to the accounting schema, not the price/quantity filters.
/// A malformed or finer-than-supported fee never suppresses an otherwise valid fill.
pub fn execution_with_money_scale(
    bytes: &[u8],
    units: &Units,
    symbol: &str,
    fee_asset_expected: &str,
    scale: u8,
) -> Result<Execution> {
    units.validate()?;
    if scale > 18 {
        return Err("unsupported money scale".into());
    }
    let wrapper: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let root = wrapper.get("data").unwrap_or(&wrapper);
    let kind = text(root, "e")?;
    let full = match kind {
        "TRADE_LITE" => false,
        "ORDER_TRADE_UPDATE" => true,
        _ => return Err("unsupported private event: route to other handlers".into()),
    };
    let o = if full {
        root.get("o").ok_or("missing order")?
    } else {
        root
    };
    if text(o, "s")? != symbol {
        return Err("unexpected execution symbol".into());
    }
    if full && text(o, "ps")? != "BOTH" {
        return Err("unsupported position mode".into());
    }
    let side = match text(o, "S")? {
        "BUY" => 1,
        "SELL" => -1,
        _ => return Err("unknown side".into()),
    };
    let is_trade = !full || text(o, "x")? == "TRADE";
    let quantity = if is_trade {
        atoms(text(o, "l")?, units.quantity_decimals)?
    } else {
        0
    };
    let price = if is_trade {
        atoms(text(o, "L")?, units.price_decimals)?
    } else {
        0
    };
    if is_trade && (quantity <= 0 || price <= 0) {
        return Err("invalid trade quantity/price".into());
    }
    let fee_asset = if full && is_trade {
        o.get("N").and_then(Value::as_str).map(str::to_owned)
    } else {
        None
    };
    let fee_raw = if full && is_trade {
        o.get("n").and_then(Value::as_str).map(str::to_owned)
    } else {
        None
    };
    let (fee, fee_residual) = crate::fees::reported(
        fee_raw.as_deref(), fee_asset.as_deref(), fee_asset_expected, scale,
    );
    let status = if full {
        let s = text(o, "X")?;
        if ![
            "NEW",
            "PARTIALLY_FILLED",
            "FILLED",
            "CANCELED",
            "EXPIRED",
            "EXPIRED_IN_MATCH",
            "NEW_INSURANCE",
            "NEW_ADL",
        ]
        .contains(&s)
        {
            return Err("unknown order status".into());
        }
        Some(s.into())
    } else {
        None
    };
    Ok(Execution {
        symbol: symbol.into(),
        client_id: text(o, "c")?.into(),
        order_id: number(o, "i")?,
        trade_id: if is_trade {
            Some(number(o, "t")?)
        } else {
            None
        },
        side,
        last_quantity: quantity,
        last_price: price,
        cumulative_quantity: if full {
            Some(atoms(text(o, "z")?, units.quantity_decimals)?)
        } else {
            None
        },
        original_quantity: if full {
            Some(atoms(text(o, "q")?, units.quantity_decimals)?)
        } else {
            None
        },
        status,
        fee,
        fee_residual,
        fee_asset,
        fee_raw,
        event_ms: number(root, "E")?,
        transaction_ms: number(root, "T")?,
    })
}
