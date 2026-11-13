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
            let (fee, fee_residual) = if row["commissionAsset"].as_str()
                == Some(&binding.contract.identity.settlement_currency)
            {
                crate::private::fee(&row["commission"], binding.contract.money_decimals)?
            } else {
                (None, 0)
            };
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
                fee_residual: 0,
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
        removed: vec![],
        raw: serde_json::from_slice(&raw).map_err(|e| e.to_string())?,
        evidence_hash,
    })
}
pub fn orders(binding: &Binding, rows: &[Value]) -> Result<Vec<Order>> {
    let mut out = std::collections::BTreeMap::new();
    // Kraken placements the venue refused. Kept apart so a refused duplicate
    // never shadows the live order that owns the same client id.
    let mut rejected = std::collections::BTreeMap::new();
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
            // Variants per <https://docs.kraken.com/api-reference/account-history/get-order-events>.
            let (o, terminal) = match kind.as_str() {
                "OrderPlaced" | "OrderUpdated" | "OrderEdited" => {
                    (body.get("newOrder").or_else(|| body.get("order")), false)
                }
                "OrderCancelled" | "OrderCanceled" | "OrderFilled" | "OrderFullyFilled" => {
                    (body.get("newOrder").or_else(|| body.get("order")), true)
                }
                // Never on the book: terminal with whatever it filled.
                "OrderRejected" => (body.get("order"), true),
                // A refused edit changes nothing; later rows carry the order.
                "OrderEditRejected" => {
                    let old = body.get("oldOrder").ok_or("missing historical order")?;
                    if old["tradeable"].as_str() != Some(&binding.contract.identity.instrument) {
                        return Err("foreign historical order".into());
                    }
                    continue;
                }
                // A cancel or edit aimed at an id the venue did not hold. It
                // carries no order and proves nothing about our orders.
                "OrderNotFound" => {
                    if body["orderId"].as_str().is_none_or(str::is_empty) {
                        return Err("malformed order-not-found event".into());
                    }
                    continue;
                }
                _ => return Err(format!("unsupported historical order event:{kind}")),
            };
            let o = o.ok_or("missing historical order")?;
            if o["tradeable"].as_str() != Some(&binding.contract.identity.instrument) {
                return Err("foreign historical order".into());
            }
            let id = text(&o["uid"])?;
            let order = Order {
                client_id: o["clientId"].as_str().map(str::to_owned),
                exchange_order_id: id.clone(),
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
            };
            if kind == "OrderRejected" {
                rejected.insert(id, order);
            } else {
                out.insert(id, order);
            }
        }
    }
    for (id, order) in rejected {
        let shadowed = out.contains_key(&id)
            || out
                .values()
                .any(|o: &Order| o.client_id.is_some() && o.client_id == order.client_id);
        if !shadowed {
            out.insert(id, order);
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
/// asset's `walletBalance`, which `account::decode` compares with the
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
        let (id, delta, residual, capital) = if binding.venue == Venue::Binance {
            let kind = row["incomeType"].as_str().ok_or("missing cash type")?;
            let class =
                binance_income_class(kind).ok_or(format!("unsupported income type:{kind}"))?;
            // Single-asset mode (proven by `account::binance_mode`): each
            // asset has its own wallet, and only the settlement asset's is
            // compared with the ledger. A row of another asset moves another
            // wallet. (A conversion that moves this one, e.g. AUTO_EXCHANGE,
            // has its own row in this asset.)
            if row["asset"].as_str() != Some(&binding.contract.identity.settlement_currency) {
                continue;
            }
            let symbol = row["symbol"].as_str().unwrap_or("");
            let ours = symbol.is_empty() || symbol == binding.contract.identity.instrument;
            match class {
                IncomeClass::FromTrades | IncomeClass::ContractCash if !ours => {
                    return Err(format!("{kind} of another symbol in a dedicated account"));
                }
                IncomeClass::FromTrades => continue,
                IncomeClass::ContractCash | IncomeClass::WalletCash | IncomeClass::Capital => {}
            }
            // Income is reported to 8 decimals; finer than the money unit it
            // is booked rounded, with the exact residual kept.
            let (delta, residual) = trading_types::rounded_atoms(
                &text(&row["income"])?,
                binding.contract.money_decimals,
            )?;
            (
                format!("income:{kind}:{}", text(&row["tranId"])?),
                delta,
                residual,
                class == IncomeClass::Capital,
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
                    residual: 0,
                    capital: false,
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
                0,
                // Moves capital; a fee credit is a trading result.
                kind != "fee credit",
            )
        };
        out.push(Fact::Cash {
            id: format!("{}:{id}", binding.venue.name()),
            delta,
            residual,
            capital,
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
            // Rounded like the private stream's fee, so both report the
            // same booked fee and residual for one execution.
            let fee = crate::private::fee(&row["fee"], binding.contract.money_decimals)?;
            if fees.insert(id, fee).is_some() {
                return Err("ambiguous duplicate fee log execution".into());
            }
        }
    }
    for fill in &mut evidence.fills {
        if let Some((fee, residual)) = fees.get(&fill.external_id) {
            fill.fee = *fee;
            fill.fee_residual = *residual;
            fill.fee_currency = Some(binding.contract.identity.settlement_currency.clone());
        }
    }
    Ok(())
}

#[cfg(test)]
mod order_event_tests {
    //! Kraken order-history events, schema from
    //! <https://docs.kraken.com/api-reference/account-history/get-order-events>.
    //! `reason` and `orderError` are free strings there and are not interpreted.
    use super::*;
    use crate::execution::outcome_tests::{
        POST, attempted, binding, needs_recovery, poll, post, status,
    };
    use mm_core::engine::{CommandStatus, Event};
    use serde_json::json;

    fn order(uid: &str, client: &str) -> Value {
        json!({"uid":uid,"accountUid":"3c90c3cc-0d44-4b50-8888-8dd25736052a","tradeable":"PF_XBTUSD",
            "direction":"Buy","quantity":"0.001","filled":"0","timestamp":1604937694000u64,
            "limitPrice":"49.5","orderType":"Post","clientId":client,"reduceOnly":false,
            "lastUpdateTimestamp":1604937694000u64})
    }
    fn row(event: Value) -> Value {
        json!({"uid":"e1","timestamp":1604937694000u64,"event":event})
    }

    /// Review P10 (wealth): Kraken account-log transfers are capital, a
    /// fee credit is a trading result.
    #[test]
    fn kraken_transfers_are_capital_and_fee_credits_are_not() {
        let b = binding(Venue::Kraken);
        let currency = b.contract.identity.settlement_currency.clone();
        for (info, capital) in [
            ("deposit", true),
            ("withdrawal", true),
            ("transfer", true),
            ("admin transfer", true),
            ("subaccount transfer", true),
            ("fee credit", false),
        ] {
            let row = json!({"id": 7, "info": info, "asset": currency,
                "old_balance": "10", "new_balance": "12"});
            match &cash(&b, &[row]).unwrap()[..] {
                [Fact::Cash { capital: c, .. }] => assert_eq!(*c, capital, "{info}"),
                other => panic!("{info}: {other:?}"),
            }
        }
    }

    #[test]
    fn rejected_placement_is_a_terminal_fact_not_a_recovery_error() {
        let b = binding(Venue::Kraken);
        let client = b.client_id(POST).unwrap();
        let rows = [row(
            json!({"OrderRejected":{"order":order("u-rejected", &client),
            "reason":"synthetic","orderError":"synthetic"}}),
        )];
        let orders = orders(&b, &rows).unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(
            (
                orders[0].client_id.as_deref(),
                orders[0].total,
                orders[0].filled,
                orders[0].terminal
            ),
            (Some(client.as_str()), 1, 0, true)
        );
    }

    #[test]
    fn rejected_placement_in_history_resolves_an_unknown_post() {
        let (_dir, mut engine, b) = attempted(Venue::Kraken, post);
        poll(&mut engine, &b, Err("timed out".into()), true);
        assert_eq!(status(&engine), CommandStatus::Unknown);
        let rows = [row(
            json!({"OrderRejected":{"order":order("u-rejected", &b.client_id(POST).unwrap()),
            "reason":"synthetic","orderError":"synthetic"}}),
        )];
        let orders = orders(&b, &rows).unwrap();
        let now = engine.state().clock_ns;
        let receipt = crate::reconcile::receipt(&b, engine.state(), POST, &orders[0], now).unwrap();
        engine.apply(Event::Receipt(receipt)).unwrap();
        assert_eq!(engine.state().orders[&POST].order.remaining_bound(), 0);
        let snapshot = crate::reconcile::snapshot(
            &b,
            engine.state(),
            crate::reconcile::Coverage {
                started_ns: now,
                completed_ns: now,
                private_watermarks: std::collections::BTreeMap::from([("private/test".into(), 1)]),
                fills_complete: true,
                cash_complete: true,
                orders_complete: true,
                equivalent_cash: engine.state().ledger.cash_product_atoms,
                equivalent_cash_tolerance: 0,
                position: 0,
                evidence_hashes: vec!["a".repeat(64)],
            },
            &orders,
        )
        .unwrap();
        engine
            .apply(Event::Reconciliation(Box::new(snapshot)))
            .unwrap();
        assert_eq!(
            engine.state().recovery.as_ref().unwrap().issues,
            Vec::<String>::new()
        );
        assert!(!needs_recovery(&engine));
    }

    #[test]
    fn not_found_and_rejected_edit_leave_the_order_as_last_reported() {
        let b = binding(Venue::Kraken);
        let client = b.client_id(POST).unwrap();
        let live = order("u-live", &client);
        let mut attempted = live.clone();
        attempted["limitPrice"] = json!("50.0");
        let rows = [
            row(
                json!({"OrderPlaced":{"order":live,"reason":"new_placed_order_by_user","reducedQuantity":""}}),
            ),
            row(
                json!({"OrderNotFound":{"accountUid":"3c90c3cc-0d44-4b50-8888-8dd25736052a",
                "orderId":"Uuid(uuid=2ceb1d31-f619-457b-870c-fd4ddbb10d45)"}}),
            ),
            row(
                json!({"OrderEditRejected":{"oldOrder":order("u-live", &client),
                "attemptedOrder":attempted,"orderError":"synthetic"}}),
            ),
        ];
        let orders = orders(&b, &rows).unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(
            (
                orders[0].exchange_order_id.as_str(),
                orders[0].price,
                orders[0].terminal
            ),
            ("u-live", Some(495), false)
        );
    }

    #[test]
    fn rejected_duplicate_does_not_shadow_the_live_order_with_the_same_client_id() {
        let b = binding(Venue::Kraken);
        let client = b.client_id(POST).unwrap();
        let rows = [
            row(
                json!({"OrderPlaced":{"order":order("u-live", &client),"reason":"new_placed_order_by_user","reducedQuantity":""}}),
            ),
            row(
                json!({"OrderRejected":{"order":order("u-duplicate", &client),
                "reason":"synthetic","orderError":"synthetic"}}),
            ),
        ];
        let orders = orders(&b, &rows).unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(
            (orders[0].exchange_order_id.as_str(), orders[0].terminal),
            ("u-live", false)
        );
    }

    #[test]
    fn undocumented_event_still_stops_recovery() {
        let b = binding(Venue::Kraken);
        let rows = [row(json!({"OrderTeleported":{"order":order("u", "c")}}))];
        assert!(orders(&b, &rows).is_err());
    }
}
