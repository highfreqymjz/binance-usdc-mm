//! Command-specific evidence checks and recovery barriers. Missing orders never
//! mean rejected orders, and balances never silently become economic cash.
use crate::{Result, Venue, decimal, execution::Binding, hash, private::Order};
use mm_core::{
    engine::{CommandStatus, Receipt, State},
    joint::control::Action,
    recovery::{OrderFact, Snapshot},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
pub fn order_status(binding: &Binding, bytes: &[u8]) -> Result<Vec<Order>> {
    binding.validate()?;
    let v: Value = serde_json::from_slice(bytes).map_err(|_| "invalid order query JSON")?;
    let u = binding.contract.units();
    let h = hash(bytes);
    let mut result = Vec::new();
    if binding.venue == Venue::Binance {
        if v["result"] != "success" {
            return Err("order status query rejected".into());
        }
        // `POST /orders/status` (getOrderStatus): "Returns information on
        // specified orders which are open or were filled/cancelled in the last
        // 5 seconds", so an absent order proves nothing. `status` is one of
        // ENTERED_BOOK, FULLY_EXECUTED, REJECTED, CANCELLED, TRIGGER_PLACED,
        // TRIGGER_ACTIVATION_FAILURE; `quantity` and `filled` are
        // `number | null`.
        // https://docs.kraken.com/api-reference/order-management/get-specific-orders-status
        // A row is evidence only with a status of an order (not a trigger,
        // which this system never places) and both quantities; any other row,
        // including a status the documentation does not list, is unknown and
        // left out, so the command it concerns stays UNKNOWN.
        for row in v["orders"].as_array().ok_or("missing status orders")? {
            if row.get("error").is_some_and(|e| !e.is_null()) {
                continue;
            }
            let o = &row["order"];
            let terminal = match row["status"].as_str() {
                Some("ENTERED_BOOK") => false,
                Some("FULLY_EXECUTED" | "CANCELLED" | "REJECTED") => true,
                _ => continue,
            };
            if o["quantity"].is_null() || o["filled"].is_null() {
                continue;
            }
            if o["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
                return Err("foreign status instrument".into());
            }
            result.push(Order {
                client_id: o["cliOrdId"].as_str().map(str::to_owned),
                exchange_order_id: o["orderId"]
                    .as_str()
                    .ok_or("missing exchange order id")?
                    .into(),
                symbol: binding.contract.identity.instrument.clone(),
                price: if o["limitPrice"].is_null() {
                    None
                } else {
                    Some(decimal(&o["limitPrice"], u.price_decimals)?)
                },
                side: match o["side"].as_str() {
                    Some("buy") => 1,
                    Some("sell") => -1,
                    _ => return Err("invalid status side".into()),
                },
                total: decimal(&o["quantity"], u.quantity_decimals)?,
                filled: decimal(&o["filled"], u.quantity_decimals)?,
                terminal,
                evidence_hash: h.clone(),
            });
        }
    } else {
        if v.get("code").is_some() {
            return Err("order not found/error is not a rejection proof".into());
        }
        if v["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
            return Err("foreign status instrument".into());
        }
        // One-way mode only: `BOTH` is the position side of every order this
        // system sends; LONG/SHORT is a hedge-mode order it never placed.
        if v["positionSide"].as_str() != Some("BOTH") {
            return Err("order outside one-way position mode".into());
        }
        let terminal = match v["status"].as_str() {
            Some("NEW" | "PARTIALLY_FILLED") => false,
            Some("FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH") => true,
            _ => return Err("unsupported status".into()),
        };
        result.push(Order {
            client_id: v["clientOrderId"].as_str().map(str::to_owned),
            exchange_order_id: v["orderId"].as_u64().ok_or("missing order id")?.to_string(),
            symbol: binding.contract.identity.instrument.clone(),
            price: Some(decimal(&v["price"], u.price_decimals)?),
            side: match v["side"].as_str() {
                Some("BUY") => 1,
                Some("SELL") => -1,
                _ => return Err("invalid status side".into()),
            },
            total: decimal(&v["origQty"], u.quantity_decimals)?,
            filled: decimal(&v["executedQty"], u.quantity_decimals)?,
            terminal,
            evidence_hash: h,
        });
    }
    for o in &result {
        if o.total <= 0 || o.filled < 0 || o.filled > o.total {
            return Err("invalid order status quantities".into());
        }
    }
    Ok(result)
}
/// Only use evidence from a query begun after this command's durable attempt,
/// or a correlated private update. Identity, quantity, side and price must agree.
pub fn receipt(
    binding: &Binding,
    state: &State,
    command_id: u64,
    order: &Order,
    query_started_ns: u64,
) -> Result<Receipt> {
    binding.check_state(state)?;
    let intent = state.commands.get(&command_id).ok_or("unknown command")?;
    if !matches!(
        intent.status,
        CommandStatus::Attempted | CommandStatus::Unknown
    ) || query_started_ns < state.clock_ns
    {
        return Err("receipt query predates current state or no attempt exists".into());
    }
    let (id, total, price, terminal) = match intent.command.action.clone() {
        Action::Post {
            key, lots, price, ..
        } => (key.id, lots, Some(price), false),
        Action::Amend {
            key,
            total_lots,
            price,
            ..
        } => (key.id, total_lots, Some(price), false),
        Action::Reduce { lots, limit, .. } => (command_id, lots, limit, false),
        Action::Cancel { key } => {
            let old = state.orders.get(&key.id).ok_or("unknown order")?;
            (
                key.id,
                old.order.total / binding.contract.units().lot,
                None,
                true,
            )
        }
    };
    let managed = state.orders.get(&id).ok_or("missing managed order")?;
    if order.client_id.as_deref() != Some(&binding.client_id(id)?)
        || order.symbol != binding.contract.identity.instrument
        || order.side != managed.order.side
        || total.checked_mul(binding.contract.units().lot) != Some(order.total)
        || order.filled < managed.order.filled
        || order.filled > order.total
        || order.filled < 0
        || (terminal && !order.terminal)
        || price.is_some_and(|p| p.checked_mul(binding.contract.units().tick) != order.price)
    {
        return Err("order evidence does not prove intended command".into());
    }
    // Never infer an amendment from an unchanged resting order (e.g. same-price
    // amendment after timeout). Query has no exchange command generation field.
    if let Action::Amend {
        price, total_lots, ..
    } = intent.command.action
        && intent.previous_price == price.checked_mul(binding.contract.units().tick)
        && managed.order.total
            == total_lots
                .checked_mul(binding.contract.units().lot)
                .ok_or("quantity overflow")?
    {
        return Err("no observable amendment change; correlated amend event required".into());
    }
    Ok(Receipt {
        command_id,
        accepted: true,
        total: order.total,
        filled: order.filled,
        terminal: order.terminal,
        evidence: order.evidence_hash.clone(),
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Coverage {
    pub started_ns: u64,
    pub completed_ns: u64,
    pub private_watermarks: BTreeMap<String, u64>,
    pub fills_complete: bool,
    pub cash_complete: bool,
    pub orders_complete: bool,
    /// Independent account valuation in the contract money unit; not a copy of core cash.
    pub equivalent_cash: i128,
    /// `mm_core::recovery::Snapshot::equivalent_cash_tolerance`, from the
    /// account adapter (`account::Observation`).
    #[serde(default)]
    pub equivalent_cash_tolerance: i128,
    pub position: i64,
    pub evidence_hashes: Vec<String>,
}
pub fn snapshot(
    binding: &Binding,
    state: &State,
    coverage: Coverage,
    orders: &[Order],
) -> Result<Snapshot> {
    binding.check_state(state)?;
    if coverage.completed_ns < coverage.started_ns
        || coverage.private_watermarks.is_empty()
        || coverage.evidence_hashes.is_empty()
        || coverage
            .evidence_hashes
            .iter()
            .any(|s| s.len() != 64 || !s.bytes().all(|c| c.is_ascii_hexdigit()))
        || coverage.equivalent_cash_tolerance < 0
    {
        return Err("missing recovery coverage or evidence".into());
    }
    let mut seen = BTreeSet::new();
    let mut facts = Vec::new();
    for o in orders {
        let id = binding.order_id(
            o.client_id
                .as_deref()
                .ok_or("external order blocks recovery")?,
        )?;
        if !seen.insert(id) || o.symbol != binding.contract.identity.instrument {
            return Err("duplicate/foreign recovery order".into());
        }
        let known = state
            .orders
            .get(&id)
            .ok_or("external order blocks recovery")?;
        facts.push(OrderFact {
            id,
            generation: known.generation,
            side: o.side,
            total: o.total,
            filled: o.filled,
            terminal: o.terminal,
        });
    }
    Ok(Snapshot {
        identity: binding.contract.identity.clone(),
        started_ns: coverage.started_ns,
        completed_ns: coverage.completed_ns,
        private_watermarks: coverage.private_watermarks,
        complete_orders: coverage.orders_complete,
        complete_fills: coverage.fills_complete,
        complete_cash: coverage.cash_complete,
        position: coverage.position,
        equivalent_cash: coverage.equivalent_cash,
        equivalent_cash_tolerance: coverage.equivalent_cash_tolerance,
        money_decimals: binding.contract.money_decimals,
        orders: facts,
        evidence_hash: hash(
            serde_json::to_string(&coverage.evidence_hashes)
                .map_err(|e| e.to_string())?
                .as_bytes(),
        ),
    })
}

/// Current active-order snapshot, distinct from retained order history.
/// Kraken schema: <https://docs.kraken.com/api-reference/order-management/get-open-orders>
/// `unfilledSize` is remaining, so total = remaining + filledSize. Never
/// interpret an empty history page as proof of no currently active orders.
pub fn open_orders(binding: &Binding, bytes: &[u8]) -> Result<Vec<Order>> {
    binding.validate()?;
    let root: Value = serde_json::from_slice(bytes).map_err(|_| "invalid open orders JSON")?;
    let mut result = Vec::new();
    let evidence_hash = hash(bytes);
    if binding.venue == Venue::Binance {
        for row in root.as_array().ok_or("missing active order array")? {
            let mut orders = order_status(
                binding,
                &serde_json::to_vec(row).map_err(|e| e.to_string())?,
            )?;
            if orders.iter().any(|order| order.terminal) {
                return Err("terminal order in active snapshot".into());
            }
            for order in &mut orders {
                order.evidence_hash = evidence_hash.clone();
            }
            result.extend(orders);
        }
    } else {
        if root["result"] != "success" {
            return Err("active order snapshot rejected".into());
        }
        let units = binding.contract.units();
        for row in root["openOrders"]
            .as_array()
            .ok_or("missing active orders")?
        {
            if row["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
                return Err("foreign active order blocks dedicated-account recovery".into());
            }
            let remaining = decimal(&row["unfilledSize"], units.quantity_decimals)?;
            let filled = decimal(&row["filledSize"], units.quantity_decimals)?;
            if remaining <= 0 || filled < 0 {
                return Err("invalid active cumulative quantities".into());
            }
            let total = remaining
                .checked_add(filled)
                .ok_or("active order quantity overflow")?;
            let exchange_order_id = row["order_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("active exchange order identity missing")?
                .to_owned();
            result.push(Order {
                client_id: row["cliOrdId"].as_str().map(str::to_owned),
                exchange_order_id,
                symbol: binding.contract.identity.instrument.clone(),
                price: if row["limitPrice"].is_null() {
                    None
                } else {
                    Some(decimal(&row["limitPrice"], units.price_decimals)?)
                },
                side: match row["side"].as_str() {
                    Some("buy") => 1,
                    Some("sell") => -1,
                    _ => return Err("invalid active order side".into()),
                },
                total,
                filled,
                terminal: false,
                evidence_hash: evidence_hash.clone(),
            });
        }
    }
    let mut ids = BTreeSet::new();
    if result
        .iter()
        .any(|order| !ids.insert(order.exchange_order_id.clone()))
    {
        return Err("duplicate active order identity".into());
    }
    Ok(result)
}
