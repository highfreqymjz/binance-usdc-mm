//! Exact history-to-core facts. Unknown cash types/currencies remain gaps.
use crate::{
    Result, decimal,
    execution::Binding,
    hash,
    private::{Fill, Order},
};
use mm_core::input::Fact;
use serde_json::Value;
fn text(v: &Value) -> Result<String> {
    match v {
        Value::String(s) if !s.is_empty() => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err("missing history identifier".into()),
    }
}
pub fn fills(
    binding: &Binding,
    rows: &[Value],
    order_clients: &std::collections::BTreeMap<String, String>,
) -> Result<(Vec<Fill>, String)> {
    let mut fills = Vec::with_capacity(rows.len());
    let scale = binding.contract.units();
    let raw = serde_json::to_vec(rows).map_err(|e| e.to_string())?;
    let evidence_hash = hash(&raw);
    for row in rows {
        let fill = {
            if row["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
                return Err("foreign historical trade".into());
            }
            let order_id = text(&row["orderId"])?;
            let (fee, fee_residual) = crate::private::reported_fee(
                &row["commission"], row["commissionAsset"].as_str(), binding,
            );
            Fill {
                external_id: text(&row["id"])?,
                client_id: order_clients.get(&order_id).cloned(),
                exchange_order_id: order_id,
                symbol: binding.contract.identity.instrument.clone(),
                side: match row["side"].as_str() {
                    Some("BUY") => 1,
                    Some("SELL") => -1,
                    _ => return Err("unknown historical trade side".into()),
                },
                quantity: decimal(&row["qty"], scale.quantity_decimals)?,
                price: decimal(&row["price"], scale.price_decimals)?,
                fee,
                fee_residual,
                fee_currency: row["commissionAsset"].as_str().map(str::to_owned),
                maker: row["maker"].as_bool(),
                event_ms: row["time"].as_u64().ok_or("missing trade time")?,
                evidence_hash: evidence_hash.clone(),
            }
        };
        if fill.quantity <= 0 || fill.price <= 0 {
            return Err("invalid history trade amount".into());
        }
        fills.push(fill);
    }
    Ok((fills, evidence_hash))
}
pub fn orders(binding: &Binding, rows: &[Value]) -> Result<Vec<Order>> {
    let mut out = std::collections::BTreeMap::new();
    for row in rows {
        let parsed = crate::reconcile::order_status(
            binding,
            &serde_json::to_vec(row).map_err(|e| e.to_string())?,
        )?;
        for order in parsed {
            // Overlapping history pages may repeat the same evidence.
            // Conflicting versions require a fresh cut, never last-write-wins.
            match out.entry(order.exchange_order_id.clone()) {
                std::collections::btree_map::Entry::Vacant(entry) => { entry.insert(order); }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    if entry.get().evidence_hash != order.evidence_hash {
                        return Err("conflicting order history across pages".into());
                    }
                }
            }
        }
    }
    Ok(out.into_values().collect())
}
/// How a documented Binance `incomeType` enters this contract's ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncomeClass {
    /// Already in the ledger through the execution it belongs to (the fill's
    /// price and commission); booking it again would count it twice.
    FromTrades,
    /// A wallet flow tied to a position (funding, insurance clearing,
    /// delivery settlement, position-limit fee): booked as cash; its
    /// `symbol`, when given, must be the bound one.
    ContractCash,
    /// A wallet flow of the asset that no position causes but trading
    /// earns (rebates, kickbacks, fee returns) or that the account's other
    /// activity books (options): booked as cash whatever its `symbol`, and
    /// counted as a trading result.
    WalletCash,
    /// A wallet flow that moves capital into or out of the account, or
    /// gives it (transfers, conversions, bonuses, rewards): booked as cash
    /// like `WalletCash`, but marked `capital`, so neither the loss limit
    /// nor the protected floor counts it (`Ledger::trading_wealth`).
    Capital,
}
/// Every `incomeType` listed for `GET /fapi/v1/income` (read 2026-11-11,
/// spelling as documented, including `DELIVERED_SETTELMENT`), and how it is
/// booked. The page documents the names only, not what each one is; the
/// classes follow the names. A row in the settlement asset changes that
/// asset's `walletBalance`, which `binance_account::decode` compares with the
/// ledger, so every class but `FromTrades` is booked as cash; if a class is
/// wrong, the amounts disagree and recovery stops for reconciliation. A type
/// not listed here stops recovery.
/// <https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Get-Income-History>
pub const BINANCE_INCOME_TYPES: &[(&str, IncomeClass)] = &[
    ("TRANSFER", IncomeClass::Capital),
    ("WELCOME_BONUS", IncomeClass::Capital),
    ("REALIZED_PNL", IncomeClass::FromTrades),
    ("FUNDING_FEE", IncomeClass::ContractCash),
    ("COMMISSION", IncomeClass::FromTrades),
    ("INSURANCE_CLEAR", IncomeClass::ContractCash),
    ("REFERRAL_KICKBACK", IncomeClass::WalletCash),
    ("COMMISSION_REBATE", IncomeClass::WalletCash),
    ("API_REBATE", IncomeClass::WalletCash),
    ("CONTEST_REWARD", IncomeClass::Capital),
    ("CROSS_COLLATERAL_TRANSFER", IncomeClass::Capital),
    ("OPTIONS_PREMIUM_FEE", IncomeClass::WalletCash),
    ("OPTIONS_SETTLE_PROFIT", IncomeClass::WalletCash),
    ("INTERNAL_TRANSFER", IncomeClass::Capital),
    ("AUTO_EXCHANGE", IncomeClass::Capital),
    ("DELIVERED_SETTELMENT", IncomeClass::ContractCash),
    ("COIN_SWAP_DEPOSIT", IncomeClass::Capital),
    ("COIN_SWAP_WITHDRAW", IncomeClass::Capital),
    ("POSITION_LIMIT_INCREASE_FEE", IncomeClass::ContractCash),
    ("STRATEGY_UMFUTURES_TRANSFER", IncomeClass::Capital),
    ("FEE_RETURN", IncomeClass::WalletCash),
    ("BFUSD_REWARD", IncomeClass::Capital),
    ("SPECIAL_FUNDING_FEE", IncomeClass::ContractCash),
];
pub fn binance_income_class(kind: &str) -> Option<IncomeClass> {
    BINANCE_INCOME_TYPES
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, c)| *c)
}
pub fn cash(binding: &Binding, rows: &[Value]) -> Result<Vec<Fact>> {
    let mut out = Vec::new();
    for row in rows {
        let kind = row["incomeType"].as_str().ok_or("missing cash type")?;
        let class = binance_income_class(kind).ok_or(format!("unsupported income type:{kind}"))?;
        if row["asset"].as_str().ok_or("missing cash asset")? != binding.contract.identity.settlement_currency {
            continue;
        }
        let symbol = row["symbol"].as_str().ok_or("missing cash symbol")?;
        let ours = symbol.is_empty() || symbol == binding.contract.identity.instrument;
        match class {
            IncomeClass::FromTrades | IncomeClass::ContractCash if !ours => {
                return Err(format!("{kind} of another symbol in a dedicated account"));
            }
            IncomeClass::FromTrades => continue,
            IncomeClass::ContractCash | IncomeClass::WalletCash | IncomeClass::Capital => {}
        }
        let (delta, residual) =
            mm_core::rounded_atoms(&text(&row["income"])?, binding.contract.money_decimals)?;
        let id = format!("income:{kind}:{}", text(&row["tranId"])?);
        out.push(Fact::Cash {
            id: format!("{}:{id}", binding.contract.identity.venue),
            delta,
            residual,
            capital: class == IncomeClass::Capital,
            reported_income_ms: row["time"].as_u64().filter(|time| *time > 0),
        });
    }
    Ok(out)
}
