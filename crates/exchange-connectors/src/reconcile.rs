//! Command-specific evidence checks and recovery barriers. Missing orders never
//! mean rejected orders, and balances never silently become economic cash.
use crate::{Result, decimal, execution::Binding, hash, private::Order};
use mm_core::{
    engine::{CommandStatus, Receipt, ReceiptOutcome, State},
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
    if v.get("code").is_some() {
        return Err("order not found/error is not a rejection proof".into());
    }
    if v["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
        return Err("foreign status instrument".into());
    }
    if v["positionSide"].as_str() != Some("BOTH") {
        return Err("order outside one-way position mode".into());
    }
    let terminal = match v["status"].as_str() {
        Some("NEW" | "PARTIALLY_FILLED") => false,
        Some("FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH") => true,
        _ => return Err("unsupported status".into()),
    };
    let order = Order {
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
    };
    if order.total <= 0 || order.filled < 0 || order.filled > order.total {
        return Err("invalid order status quantities".into());
    }
    Ok(vec![order])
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
    let attempted_ns = state
        .commands
        .get(&command_id)
        .ok_or("unknown command")?
        .attempted_ns
        .ok_or("receipt has no durable attempt time")?;
    // Query completion and unrelated facts can advance the state clock while
    // REST is in flight. Causality depends on the command's durable attempt.
    if query_started_ns < attempted_ns {
        return Err("receipt query predates durable command attempt".into());
    }
    matched_receipt(binding, state, command_id, order)
}

/// A terminal private notification is identified by the managed client order
/// and the outstanding command, not by the time a REST query began. A later
/// unrelated public event must not make an already received terminal stale.
pub fn private_terminal_receipt(
    binding: &Binding,
    state: &State,
    command_id: u64,
    order: &Order,
    receive_ns: u64,
) -> Result<Receipt> {
    binding.check_state(state)?;
    let intent = state.commands.get(&command_id).ok_or("unknown command")?;
    if !order.terminal
        || receive_ns < intent.created_ns
        || !matches!(
            intent.command.action,
            Action::Post { .. } | Action::Reduce { .. } | Action::Cancel { .. }
        )
    {
        return Err("private terminal lacks causal command identity".into());
    }
    matched_receipt(binding, state, command_id, order)
}

fn matched_receipt(
    binding: &Binding,
    state: &State,
    command_id: u64,
    order: &Order,
) -> Result<Receipt> {
    let intent = state.commands.get(&command_id).ok_or("unknown command")?;
    if !matches!(
        intent.status,
        CommandStatus::Attempted | CommandStatus::Unknown
    ) {
        return Err("receipt has no unresolved command attempt".into());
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
        outcome: ReceiptOutcome::Accepted,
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
    /// account adapter (`binance_account::Observation`).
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
/// Binance `GET /fapi/v1/openOrders` returns the active rows with `origQty`,
/// `executedQty`, and `status`. Never interpret an empty history page as proof
/// of no currently active orders.
/// The symbol's open conditional (algo) orders in a Binance
/// `GET /fapi/v1/openAlgoOrders` reply: an array of algo orders (`algoId`,
/// `symbol`, `algoStatus`, ...). Every row of the symbol counts: the kernel
/// never places one, so any is an order it does not manage and blocks new
/// risk until a stop's sweep or the operator removes it.
pub fn open_algo_orders(binding: &Binding, bytes: &[u8]) -> Result<u64> {
    binding.validate()?;
    let root: Value = serde_json::from_slice(bytes).map_err(|_| "invalid open algo orders JSON")?;
    let rows = root
        .as_array()
        .or_else(|| root["orders"].as_array())
        .ok_or("missing open algo order array")?;
    let symbol = &binding.contract.identity.instrument;
    let mut count = 0u64;
    for row in rows {
        if row["algoId"].is_null() {
            return Err("open algo order without algoId".into());
        }
        match row["symbol"].as_str() {
            Some(s) if s == symbol => count += 1,
            Some(_) => {}
            None => return Err("open algo order without symbol".into()),
        }
    }
    Ok(count)
}
/// The symbol's maintenance brackets in a Binance
/// `GET /fapi/v1/leverageBracket` reply, in the contract's units:
/// notional floor/cap and cumulative amount in money atoms, the
/// maintenance margin ratio as an exact decimal fraction.
pub fn leverage_brackets(binding: &Binding, bytes: &[u8]) -> Result<Vec<mm_core::risk::Bracket>> {
    binding.validate()?;
    let root: Value = serde_json::from_slice(bytes).map_err(|_| "invalid leverage bracket JSON")?;
    let symbol = &binding.contract.identity.instrument;
    let entry = match &root {
        Value::Array(rows) => {
            let matches = rows
                .iter()
                .filter(|r| r["symbol"].as_str() == Some(symbol))
                .collect::<Vec<_>>();
            match matches.as_slice() {
                [entry] => *entry,
                [] => return Err("leverage brackets of another symbol".into()),
                _ => return Err("duplicate leverage bracket symbol".into()),
            }
        }
        Value::Object(_) if root["symbol"].as_str() == Some(symbol) => &root,
        _ => return Err("missing leverage bracket entry".into()),
    };
    let decimals = binding.contract.money_decimals;
    // Numbers or strings, read exactly from their decimal text.
    let text = |v: &Value| -> Result<String> {
        match v {
            Value::String(s) => Ok(s.clone()),
            Value::Number(n) => Ok(n.to_string()),
            _ => Err("leverage bracket field absent".into()),
        }
    };
    const RATIO_DECIMALS: u8 = 12;
    // Account-specific notionalCoef changes the bracket interpretation.
    // Until the venue contract confirms whether returned bounds/cumulative
    // amounts are already adjusted, neither ignore nor apply it a second time.
    if let Some(coefficient) = entry.get("notionalCoef") {
        if mm_core::decimal::scaled_wide(&text(coefficient)?, RATIO_DECIMALS)?
            != 10_i128.pow(u32::from(RATIO_DECIMALS))
        {
            return Err("nonunit notionalCoef leverage brackets are not verified".into());
        }
    }
    let mut out: Vec<mm_core::risk::Bracket> = Vec::new();
    for b in entry["brackets"].as_array().ok_or("missing brackets")? {
        let bracket = mm_core::risk::Bracket {
            floor: mm_core::decimal::scaled_wide(&text(&b["notionalFloor"])?, decimals)?,
            cap: mm_core::decimal::scaled_wide(&text(&b["notionalCap"])?, decimals)?,
            rate_numerator: mm_core::decimal::scaled_wide(
                &text(&b["maintMarginRatio"])?,
                RATIO_DECIMALS,
            )?,
            rate_denominator: 10_i128.pow(u32::from(RATIO_DECIMALS)),
            cumulative: mm_core::decimal::scaled_wide(&text(&b["cum"])?, decimals)?,
        };
        if bracket.floor < 0
            || bracket.cap <= bracket.floor
            || bracket.rate_numerator < 0
            || bracket.cumulative < 0
        {
            return Err("invalid leverage bracket interval or margin ratio".into());
        }
        if bracket.floor != out.last().map_or(0, |previous| previous.cap) {
            return Err("unordered, overlapping or incomplete leverage brackets".into());
        }
        out.push(bracket);
    }
    if out.is_empty() {
        return Err("empty leverage brackets".into());
    }
    Ok(out)
}
/// Whether two bracket ladders are the same (ratios compared exactly).
pub fn same_brackets(a: &[mm_core::risk::Bracket], b: &[mm_core::risk::Bracket]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.floor == y.floor
                && x.cap == y.cap
                && x.cumulative == y.cumulative
                && match (
                    x.rate_numerator.checked_mul(y.rate_denominator),
                    y.rate_numerator.checked_mul(x.rate_denominator),
                ) {
                    (Some(left), Some(right)) => left == right,
                    _ => false,
                }
        })
}
pub fn open_orders(binding: &Binding, bytes: &[u8]) -> Result<Vec<Order>> {
    binding.validate()?;
    let root: Value = serde_json::from_slice(bytes).map_err(|_| "invalid open orders JSON")?;
    let mut result = Vec::new();
    let evidence_hash = hash(bytes);
    let _units = binding.contract.units();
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
    let mut ids = BTreeSet::new();
    if result
        .iter()
        .any(|order| !ids.insert(order.exchange_order_id.clone()))
    {
        return Err("duplicate active order identity".into());
    }
    Ok(result)
}

#[cfg(test)]
mod receipt_freshness_invariants {
    use super::*;
    use mm_core::{
        engine::{Intent, ManagedOrder},
        joint::{control::Command, market::OrderKey},
    };

    fn fixture() -> (Binding, State, Order) {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
        let mut state =
            State::new(serde_json::from_value(fixture["core"].clone()).unwrap()).unwrap();
        state.clock_ns = 100;
        state.orders.insert(
            7,
            ManagedOrder {
                order: mm_core::orders::Order::new(1, 3).unwrap(),
                generation: 0,
                price: 1_000_000,
                reduce_only: false,
            },
        );
        state.commands.insert(
            7,
            Intent {
                decision_certificate: None,
                command: Command {
                    id: 7,
                    after_ack: vec![],
                    action: Action::Post {
                        key: OrderKey {
                            id: 7,
                            generation: 0,
                        },
                        side: 1,
                        price: 200_000,
                        lots: 3,
                    },
                },
                status: CommandStatus::Attempted,
                created_ns: 1,
                attempted_ns: Some(20),
                expires_ns: 200,
                rule_version: 1,
                account_version: 1,
                resolved_evidence: None,
                receipt: None,
                request_serial: Some(1),
                previous_price: None,
            },
        );
        let order = Order {
            client_id: Some(binding.client_id(7).unwrap()),
            exchange_order_id: "1234".into(),
            symbol: binding.contract.identity.instrument.clone(),
            price: Some(1_000_000),
            side: 1,
            total: 3,
            filled: 0,
            terminal: false,
            evidence_hash: "a".repeat(64),
        };
        (binding, state, order)
    }

    #[test]
    fn rest_latency_and_later_facts_do_not_stale_a_post_attempt_query() {
        let (binding, mut state, order) = fixture();
        for status in [CommandStatus::Attempted, CommandStatus::Unknown] {
            state.commands.get_mut(&7).unwrap().status = status;
            assert!(receipt(&binding, &state, 7, &order, 30).is_ok());
            assert!(receipt(&binding, &state, 7, &order, 20).is_ok());
            assert!(receipt(&binding, &state, 7, &order, 19).is_err());
        }
        state.commands.get_mut(&7).unwrap().attempted_ns = None;
        assert!(receipt(&binding, &state, 7, &order, 100).is_err());
    }

    #[test]
    fn fresh_queries_still_require_unresolved_attempt_and_exact_economic_identity() {
        let (binding, mut state, order) = fixture();
        for status in [CommandStatus::Prepared, CommandStatus::Confirmed] {
            state.commands.get_mut(&7).unwrap().status = status;
            assert!(receipt(&binding, &state, 7, &order, 30).is_err());
        }
        state.commands.get_mut(&7).unwrap().status = CommandStatus::Attempted;
        let mut wrong_side = order.clone();
        wrong_side.side = -1;
        let mut wrong_total = order.clone();
        wrong_total.total = 4;
        let mut wrong_client = order.clone();
        wrong_client.client_id = Some(binding.client_id(8).unwrap());
        let mut wrong_price = order.clone();
        wrong_price.price = Some(1_000_005);
        for observed in [wrong_side, wrong_total, wrong_client, wrong_price] {
            assert!(receipt(&binding, &state, 7, &observed, 30).is_err());
        }
    }
}

#[cfg(test)]
mod bracket_identity_tests {
    #[test]
    fn duplicate_symbols_and_incomplete_brackets_cannot_be_authority() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let binding: crate::execution::Binding =
            serde_json::from_value(fixture["binding"].clone()).unwrap();
        let entry = serde_json::json!({"symbol": binding.contract.identity.instrument, "brackets": [{"notionalFloor": "0", "notionalCap": "100", "maintMarginRatio": "0.01", "cum": "0"}]});
        assert!(super::leverage_brackets(&binding, &serde_json::to_vec(&entry).unwrap()).is_ok());
        for unit in [serde_json::json!(1), serde_json::json!("1.000")] {
            let mut adjusted = entry.clone();
            adjusted["notionalCoef"] = unit;
            assert!(
                super::leverage_brackets(&binding, &serde_json::to_vec(&adjusted).unwrap()).is_ok()
            );
        }
        for unknown in [
            serde_json::json!(1.5),
            serde_json::json!("0.5"),
            serde_json::Value::Null,
        ] {
            let mut adjusted = entry.clone();
            adjusted["notionalCoef"] = unknown;
            assert!(
                super::leverage_brackets(&binding, &serde_json::to_vec(&adjusted).unwrap())
                    .is_err()
            );
        }
        assert!(
            super::leverage_brackets(
                &binding,
                &serde_json::to_vec(&vec![entry.clone(), entry.clone()]).unwrap()
            )
            .is_err()
        );
        let mut gap = entry.clone();
        gap["brackets"][0]["notionalFloor"] = "1".into();
        assert!(super::leverage_brackets(&binding, &serde_json::to_vec(&gap).unwrap()).is_err());
        let mut duplicate = entry;
        let repeated = duplicate["brackets"][0].clone();
        duplicate["brackets"].as_array_mut().unwrap().push(repeated);
        assert!(
            super::leverage_brackets(&binding, &serde_json::to_vec(&duplicate).unwrap()).is_err()
        );
    }
    #[test]
    fn overflowing_ratios_cannot_compare_equal_as_two_missing_products() {
        let bracket = mm_core::risk::Bracket {
            floor: 0,
            cap: 100,
            rate_numerator: i128::MAX,
            rate_denominator: 2,
            cumulative: 0,
        };
        assert!(!super::same_brackets(
            std::slice::from_ref(&bracket),
            std::slice::from_ref(&bracket)
        ));
        let exact = mm_core::risk::Bracket {
            rate_numerator: 1,
            rate_denominator: 100,
            ..bracket
        };
        let equivalent = mm_core::risk::Bracket {
            rate_numerator: 2,
            rate_denominator: 200,
            ..exact.clone()
        };
        assert!(super::same_brackets(&[exact], &[equivalent]));
    }
}
