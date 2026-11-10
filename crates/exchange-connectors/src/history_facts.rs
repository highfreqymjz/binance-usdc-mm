//! Exact history-to-core facts. Unknown cash types/currencies remain gaps.
use crate::{
    Result, Venue, decimal,
    execution::Binding,
    hash,
    private::{Fill, Order, PrivateEvidence},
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
fn money(v: &Value, scale: u8) -> Result<i128> {
    trading_types::wide_atoms(&text(v)?, scale)
}
pub fn fills(
    binding: &Binding,
    rows: &[Value],
    order_clients: &std::collections::BTreeMap<String, String>,
) -> Result<PrivateEvidence> {
    let mut fills = Vec::new();
    let scale = binding.contract.units();
    let raw = serde_json::to_vec(rows).map_err(|e| e.to_string())?;
    let evidence_hash = hash(&raw);
    for row in rows {
        let fill = if binding.venue == Venue::Binance {
            if row["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
                return Err("foreign historical trade".into());
            }
            let order_id = text(&row["orderId"])?;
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
                fee: if row["commissionAsset"].as_str()
                    == Some(&binding.contract.identity.settlement_currency)
                {
                    Some(money(&row["commission"], binding.contract.money_decimals)?)
                } else {
                    None
                },
                fee_currency: row["commissionAsset"].as_str().map(str::to_owned),
                event_ms: row["time"].as_u64().ok_or("missing trade time")?,
                evidence_hash: evidence_hash.clone(),
            }
        } else {
            let e = &row["event"]["execution"]["execution"];
            let o = &e["order"];
            if o["tradeable"].as_str() != Some(&binding.contract.identity.instrument) {
                return Err("foreign Kraken execution".into());
            }
            // History lacks an explicit fee currency. Preserve unknown until
            // matching private/account-log evidence proves the settlement unit.
            Fill {
                external_id: text(&e["uid"])?,
                client_id: o["clientId"].as_str().map(str::to_owned),
                exchange_order_id: text(&o["uid"])?,
                symbol: binding.contract.identity.instrument.clone(),
                side: match o["direction"].as_str() {
                    Some("Buy") => 1,
                    Some("Sell") => -1,
                    _ => return Err("unknown historical direction".into()),
                },
                quantity: decimal(&e["quantity"], scale.quantity_decimals)?,
                price: decimal(&e["price"], scale.price_decimals)?,
                fee: None,
                fee_currency: None,
                event_ms: e["timestamp"].as_u64().ok_or("missing execution time")?,
                evidence_hash: evidence_hash.clone(),
            }
        };
        if fill.quantity <= 0 || fill.price <= 0 {
            return Err("invalid history trade amount".into());
        }
        fills.push(fill);
    }
    Ok(PrivateEvidence {
        fills,
        orders: vec![],
        raw: serde_json::from_slice(&raw).map_err(|e| e.to_string())?,
        evidence_hash,
    })
}
pub fn orders(binding: &Binding, rows: &[Value]) -> Result<Vec<Order>> {
    let mut out = std::collections::BTreeMap::new();
    for row in rows {
        if binding.venue == Venue::Binance {
            let parsed = crate::reconcile::order_status(
                binding,
                &serde_json::to_vec(row).map_err(|e| e.to_string())?,
            )?;
            for o in parsed {
                out.insert(o.exchange_order_id.clone(), o);
            }
        } else {
            let event = row["event"]
                .as_object()
                .ok_or("missing history order event")?;
            if event.len() != 1 {
                return Err("ambiguous order history event".into());
            }
            let (kind, body) = event.iter().next().ok_or("empty order event")?;
            let terminal = match kind.as_str() {
                "OrderPlaced" | "OrderUpdated" | "OrderEdited" => false,
                "OrderCancelled" | "OrderCanceled" | "OrderFilled" | "OrderFullyFilled" => true,
                _ => return Err(format!("unsupported historical order event:{kind}")),
            };
            let o = body
                .get("newOrder")
                .or_else(|| body.get("order"))
                .ok_or("missing historical order")?;
            if o["tradeable"].as_str() != Some(&binding.contract.identity.instrument) {
                return Err("foreign historical order".into());
            }
            let id = text(&o["uid"])?;
            out.insert(
                id.clone(),
                Order {
                    client_id: o["clientId"].as_str().map(str::to_owned),
                    exchange_order_id: id,
                    symbol: binding.contract.identity.instrument.clone(),
                    price: if o["limitPrice"].is_null() {
                        None
                    } else {
                        Some(decimal(
                            &o["limitPrice"],
                            binding.contract.units().price_decimals,
                        )?)
                    },
                    side: match o["direction"].as_str() {
                        Some("Buy") => 1,
                        Some("Sell") => -1,
                        _ => return Err("invalid historical order side".into()),
                    },
                    total: decimal(&o["quantity"], binding.contract.units().quantity_decimals)?,
                    filled: decimal(&o["filled"], binding.contract.units().quantity_decimals)?,
                    terminal,
                    evidence_hash: hash(
                        serde_json::to_string(row)
                            .map_err(|e| e.to_string())?
                            .as_bytes(),
                    ),
                },
            );
        }
    }
    Ok(out.into_values().collect())
}
pub fn cash(binding: &Binding, rows: &[Value]) -> Result<Vec<Fact>> {
    let mut out = Vec::new();
    for row in rows {
        let (id, delta) = if binding.venue == Venue::Binance {
            if row["asset"].as_str() != Some(&binding.contract.identity.settlement_currency) {
                return Err("cash conversion evidence missing".into());
            }
            let kind = row["incomeType"].as_str().ok_or("missing cash type")?;
            match kind {
                "REALIZED_PNL" | "COMMISSION" => continue,
                "FUNDING_FEE" | "TRANSFER" | "COMMISSION_REBATE" | "WELCOME_BONUS" => {}
                _ => return Err(format!("unsupported income type:{kind}")),
            }
            (
                format!("income:{kind}:{}", text(&row["tranId"])?),
                money(&row["income"], binding.contract.money_decimals)?,
            )
        } else {
            if row["asset"].as_str() != Some(&binding.contract.identity.settlement_currency) {
                return Err("nonsettlement account log currency".into());
            }
            let kind = row["info"].as_str().ok_or("missing account-log type")?;
            if matches!(kind, "futures trade" | "funding rate change") {
                let delta = money(&row["realized_funding"], binding.contract.money_decimals)?;
                out.push(Fact::Cash {
                    id: format!("kraken:account-log:{}:funding", text(&row["id"])?),
                    delta,
                });
                continue;
            }
            match kind {
                "futures trade" => continue,
                "deposit"
                | "withdrawal"
                | "transfer"
                | "admin transfer"
                | "subaccount transfer"
                | "fee credit" => {}
                _ => return Err(format!("unsupported account-log cash type:{kind}")),
            }
            (
                format!("account-log:{}", text(&row["id"])?),
                money(&row["new_balance"], binding.contract.money_decimals)?
                    .checked_sub(money(&row["old_balance"], binding.contract.money_decimals)?)
                    .ok_or("cash delta overflow")?,
            )
        };
        out.push(Fact::Cash {
            id: format!("{}:{id}", binding.venue.name()),
            delta,
        });
    }
    Ok(out)
}

pub fn enrich_fees(
    binding: &Binding,
    evidence: &mut PrivateEvidence,
    cash_rows: &[Value],
) -> Result<()> {
    if binding.venue != Venue::Kraken {
        return Ok(());
    }
    let mut fees = std::collections::BTreeMap::new();
    for row in cash_rows {
        if row["info"] == "futures trade"
            && row["asset"].as_str() == Some(&binding.contract.identity.settlement_currency)
            && !row["execution"].is_null()
        {
            if row["contract"]
                .as_str()
                .is_some_and(|s| s != binding.contract.identity.instrument)
            {
                return Err("foreign fee log contract".into());
            }
            let id = text(&row["execution"])?;
            let fee = money(&row["fee"], binding.contract.money_decimals)?;
            if fees.insert(id, fee).is_some() {
                return Err("ambiguous duplicate fee log execution".into());
            }
        }
    }
    for fill in &mut evidence.fills {
        if let Some(fee) = fees.get(&fill.external_id) {
            fill.fee = Some(*fee);
            fill.fee_currency = Some(binding.contract.identity.settlement_currency.clone());
        }
    }
    Ok(())
}
