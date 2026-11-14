//! Partial ACCOUNT_UPDATE observations. Wallet facts are not economic cash flows.
use crate::{Result, Units, atoms, wide_atoms};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balance {
    pub asset: String,
    pub wallet: i128,
    pub cross_wallet: i128,
    pub change_excluding_pnl_and_commission: i128,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub symbol: String,
    pub quantity: i64,
    pub margin_type: String,
    pub isolated_wallet: i128,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountUpdate {
    pub event_ms: u64,
    pub transaction_ms: u64,
    pub reason: String,
    pub balances: Vec<Balance>,
    pub positions: Vec<Position>,
    pub unsupported_positions: Vec<Value>,
    pub raw: Value,
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or(format!("missing string {key}"))
}
pub fn decode(bytes: &[u8], symbol: &str, units: &Units, money_scale: u8) -> Result<AccountUpdate> {
    units.validate()?;
    if money_scale > 18 {
        return Err("unsupported money scale".into());
    }
    let wrapper: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let v = wrapper.get("data").unwrap_or(&wrapper);
    if string(v, "e")? != "ACCOUNT_UPDATE" {
        return Err("not an account update".into());
    }
    let account = v.get("a").ok_or("missing account payload")?;
    let mut balances = vec![];
    let mut positions = vec![];
    let mut unsupported_positions = vec![];
    let mut assets = BTreeSet::new();
    let mut position_keys = BTreeSet::new();
    for b in account
        .get("B")
        .and_then(Value::as_array)
        .ok_or("missing balances")?
    {
        let asset = string(b, "a")?.to_owned();
        if asset.is_empty() || !assets.insert(asset.clone()) {
            return Err("duplicate/empty balance asset".into());
        }
        balances.push(Balance {
            asset,
            wallet: wide_atoms(string(b, "wb")?, money_scale)?,
            cross_wallet: wide_atoms(string(b, "cw")?, money_scale)?,
            change_excluding_pnl_and_commission: wide_atoms(string(b, "bc")?, money_scale)?,
        });
    }
    // Funding updates can omit P entirely; omission is never a zero position.
    if let Some(ps) = account.get("P") {
        for p in ps.as_array().ok_or("invalid positions")? {
            let s = string(p, "s")?;
            let side = string(p, "ps")?;
            if !position_keys.insert((s.to_owned(), side.to_owned())) {
                return Err("duplicate position".into());
            }
            if s != symbol || side != "BOTH" {
                unsupported_positions.push(p.clone());
                continue;
            }
            let margin = string(p, "mt")?;
            if !["isolated", "cross"].contains(&margin) {
                return Err("unknown margin type".into());
            }
            positions.push(Position {
                symbol: s.into(),
                quantity: atoms(string(p, "pa")?, units.quantity_decimals)?,
                margin_type: margin.into(),
                isolated_wallet: wide_atoms(string(p, "iw")?, money_scale)?,
            });
        }
    }
    Ok(AccountUpdate {
        event_ms: v
            .get("E")
            .and_then(Value::as_u64)
            .ok_or("missing event time")?,
        transaction_ms: v
            .get("T")
            .and_then(Value::as_u64)
            .ok_or("missing transaction time")?,
        reason: string(account, "m")?.into(),
        balances,
        positions,
        unsupported_positions,
        raw: v.clone(),
    })
}
