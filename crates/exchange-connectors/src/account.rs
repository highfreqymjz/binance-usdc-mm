//! Account snapshots for explicitly supported linear, single-market accounting.
//! Multi-collateral FX, hedge mode, external positions and inexact conversion
//! fail closed instead of inheriting another venue's account assumptions.
use crate::{Result, Venue, decimal, execution::Binding, hash};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub position: i64,
    pub wallet: i128,
    pub equivalent_cash: i128,
    pub equity: i128,
    pub free_margin: i128,
    pub evidence_hashes: Vec<String>,
}
fn money(v: &Value, scale: u8) -> Result<i128> {
    let text = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return Err("missing account money field".into()),
    };
    trading_types::wide_atoms(&text, scale)
}
fn entry_notional(binding: &Binding, position: i64, entry: &Value) -> Result<i128> {
    if position == 0 {
        return Ok(0);
    }
    let c = &binding.contract;
    let price = money(entry, 18)?;
    if price <= 0 {
        return Err("invalid average entry price".into());
    }
    let mut numerator = [
        price,
        i128::from(position),
        c.multiplier_numerator,
        10i128.pow(u32::from(c.money_decimals)),
    ];
    let mut denominator = [
        10i128.pow(18),
        10i128.pow(u32::from(c.units().quantity_decimals)),
        c.multiplier_denominator,
    ];
    fn gcd(mut a: i128, mut b: i128) -> i128 {
        a = a.abs();
        b = b.abs();
        while b != 0 {
            let r = a % b;
            a = b;
            b = r;
        }
        a
    }
    for n in &mut numerator {
        for d in &mut denominator {
            let g = gcd(*n, *d);
            *n /= g;
            *d /= g;
        }
    }
    let n = numerator.into_iter().try_fold(1i128, |a, b| {
        a.checked_mul(b).ok_or("entry valuation overflow")
    })?;
    let d = denominator
        .into_iter()
        .try_fold(1i128, |a, b| a.checked_mul(b).ok_or("entry unit overflow"))?;
    if n % d != 0 {
        return Err("account entry notional needs finer money units".into());
    }
    Ok(n / d)
}
pub fn decode(binding: &Binding, account_raw: &[u8], positions_raw: &[u8]) -> Result<Observation> {
    binding.validate()?;
    let account: Value = serde_json::from_slice(account_raw).map_err(|_| "invalid account JSON")?;
    let positions: Value =
        serde_json::from_slice(positions_raw).map_err(|_| "invalid position JSON")?;
    let c = &binding.contract;
    let (position, entry, wallet, equity, free_margin) = match binding.venue {
        Venue::Kraken => {
            if account["result"] != "success"
                || positions["result"] != "success"
                || c.identity.settlement_currency != "USD"
            {
                return Err("unsupported Kraken account response/currency".into());
            }
            let flex = &account["accounts"]["flex"];
            if flex["type"] != "multiCollateralMarginAccount" {
                return Err("Kraken flex account missing".into());
            }
            let currencies = flex["currencies"]
                .as_object()
                .ok_or("Kraken collateral composition missing")?;
            for (asset, row) in currencies {
                if asset != "USD" && money(&row["quantity"], 18)? != 0 {
                    return Err(
                        "multi-collateral FX valuation not authorized by USD contract".into(),
                    );
                }
            }
            let mut position = 0;
            let mut entry = Value::Null;
            let mut seen = false;
            for row in positions["openPositions"]
                .as_array()
                .ok_or("missing complete positions")?
            {
                let qty = decimal(&row["size"], c.units().quantity_decimals)?;
                if row["symbol"].as_str() != Some(&c.identity.instrument) {
                    if qty != 0 {
                        return Err("external position in shared margin account".into());
                    }
                    continue;
                }
                if seen {
                    return Err("duplicate Kraken position".into());
                }
                seen = true;
                if row.get("pnlCurrency").is_some_and(|v| v != "USD") {
                    return Err("non-USD pnl settlement".into());
                }
                position = match row["side"].as_str() {
                    Some("long") => qty,
                    Some("short") => qty.checked_neg().ok_or("position overflow")?,
                    _ => return Err("unknown Kraken position side".into()),
                };
                entry = row["price"].clone();
            }
            (
                position,
                entry,
                money(&flex["balanceValue"], c.money_decimals)?,
                money(&flex["marginEquity"], c.money_decimals)?,
                money(&flex["availableMargin"], c.money_decimals)?,
            )
        }
        Venue::Binance => {
            if account["multiAssetsMargin"] != false || account["canTrade"] != true {
                return Err("Binance account mode/permission unverified".into());
            }
            let rows = positions.as_array().ok_or("missing Binance positions")?;
            for other in account["positions"]
                .as_array()
                .ok_or("missing account positions")?
            {
                if other["symbol"].as_str() != Some(&c.identity.instrument)
                    && decimal(&other["positionAmt"], c.units().quantity_decimals)? != 0
                {
                    return Err("external position in dedicated Binance account".into());
                }
            }
            let mut matches = rows
                .iter()
                .filter(|p| p["symbol"].as_str() == Some(&c.identity.instrument));
            let row = matches
                .next()
                .ok_or("missing Binance position including flat state")?;
            if matches.next().is_some()
                || row["positionSide"] != "BOTH"
                || row["marginAsset"].as_str() != Some(&c.identity.settlement_currency)
            {
                return Err("unsupported hedge/margin position mode".into());
            }
            // v3 positionRisk identifies isolated accounts with isolatedMargin/Wallet;
            // isolated flag and auto-add are verified via the account position row.
            let matching: Vec<_> = account["positions"]
                .as_array()
                .ok_or("missing account position rules")?
                .iter()
                .filter(|p| p["symbol"].as_str() == Some(&c.identity.instrument))
                .collect();
            if matching.len() != 1
                || matching[0]["isolated"] != true
                || matching[0]["positionSide"] != "BOTH"
            {
                return Err("isolated one-way account rules unverified".into());
            }
            if !matches!(row["isAutoAddMargin"].as_str(), Some("false"))
                && row["isAutoAddMargin"] != false
            {
                return Err("auto-add margin must be explicitly disabled".into());
            }
            let position = decimal(&row["positionAmt"], c.units().quantity_decimals)?;
            let wallet = money(&row["isolatedWallet"], c.money_decimals)?;
            let equity = wallet
                .checked_add(money(&row["unRealizedProfit"], c.money_decimals)?)
                .ok_or("equity overflow")?;
            let initial = money(&row["initialMargin"], c.money_decimals)?;
            let free = equity.checked_sub(initial).ok_or("free margin overflow")?;
            (position, row["entryPrice"].clone(), wallet, equity, free)
        }
    };
    if equity < 0 || free_margin < 0 || wallet < 0 {
        return Err("negative or invalid available account resources".into());
    }
    let equivalent_cash = wallet
        .checked_sub(entry_notional(binding, position, &entry)?)
        .ok_or("economic account cash overflow")?;
    Ok(Observation {
        position,
        wallet,
        equivalent_cash,
        equity,
        free_margin,
        evidence_hashes: vec![hash(account_raw), hash(positions_raw)],
    })
}
