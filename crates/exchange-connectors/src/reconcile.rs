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

// A private frame can wait in the ingress queue between the durable
// attempt and socket handoff. Its receive time, not processing time,
// bounds causality. A crash can leave only the attempt in the WAL.
pub(crate) fn command_bound_ns(intent: &mm_core::engine::Intent) -> Option<u64> {
    let attempt = intent.attempted_ns?;
    Some(intent.sent_ns.map_or(attempt, |sent| sent.max(attempt)))
}

pub(crate) fn is_placement(intent: &mm_core::engine::Intent) -> bool {
    matches!(intent.command.action, Action::Post { .. } | Action::Reduce { .. })
}

// Only a unique placement and its original reservation supply exchange time.
// A Reduce uses the command ID as the client order ID.
pub(crate) fn placement_interval(state: &State, id: u64)
    -> Option<(u64, mm_core::request_budget::TimeRange)>
{
    let mut attempts = state.attempted_commands_for_order(id).filter_map(|command| {
        let intent = state.commands.get(&command)?;
        is_placement(intent).then_some((command, intent))
    });
    let (command, intent) = attempts.next()?;
    if attempts.next().is_some() { return None; }
    let reservation = state.requests.budget.reservations.get(&format!("core/{command}"))?;
    (intent.request_serial == Some(reservation.serial)).then_some((command, reservation.interval))
}

// REST creation and private NEW both describe admission, unlike
// later executions and terminal updates, which have no upper bound.
pub(crate) fn placement_time_matches(interval: mm_core::request_budget::TimeRange, ms: u64) -> bool {
    ms != 0 && ms >= interval.lower_ms
        && ms <= interval.upper_ms.saturating_add(crate::rest::BINANCE_RECV_WINDOW_MS)
}

pub(crate) fn order_status(binding: &Binding, response: &crate::rest::Response) -> Result<Order> {
    let row: Value = serde_json::from_slice(&response.body).map_err(|_| "invalid order query JSON")?;
    order_row(binding, &row, response.body_sha256())
}

pub(crate) fn order_row(binding: &Binding, v: &Value, h: String) -> Result<Order> {
    let u = binding.contract.units();
    if v.get("code").is_some() {
        return Err("order not found/error is not a rejection proof".into());
    }
    if v["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
        return Err("foreign status instrument".into());
    }
    if v["positionSide"].as_str() != Some("BOTH") {
        return Err("order outside one-way position mode".into());
    }
    let status = v["status"].as_str();
    if status == Some("REJECTED") {
        return Err("a rejected order cannot prove command acceptance".into());
    }
    let total = decimal(&v["origQty"], u.quantity_decimals)?;
    let filled = decimal(&v["executedQty"], u.quantity_decimals)?;
    let terminal = crate::private::order_terminal(status, total, filled)?;
    // A status or history update is not a creation event.
    let placed_ms = v["time"].as_u64().filter(|&ms| ms > 0);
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
        total,
        filled,
        terminal,
        placed_ms,
        updated_ms: v["updateTime"].as_u64(),
        evidence_hash: h,
    };
    if order.placed_ms.zip(order.updated_ms).is_some_and(|(placed, updated)| updated < placed) {
        return Err("order update predates venue creation".into());
    }
    Ok(order)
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
    if command_bound_ns(intent).is_none_or(|bound| query_started_ns < bound) {
        return Err("receipt query lacks a preceding command attempt or predates handoff".into());
    }
    matched_receipt(binding, state, command_id, order, ReceiptSource::OrderState)
}

/// The transport matched this acknowledgement to an exact request and
/// attempt. An amendment also echoed that command's modifyId.
pub(crate) fn write_receipt(
    binding: &Binding,
    state: &State,
    command_id: u64,
    order: &Order,
) -> Result<Receipt> {
    binding.check_state(state)?;
    matched_receipt(binding, state, command_id, order, ReceiptSource::Write)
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
        // A queued terminal can predate a cancel attempt even if the command already existed.
        || command_bound_ns(intent).is_none_or(|bound| receive_ns < bound)
        || !matches!(
            intent.command.action,
            Action::Post { .. } | Action::Reduce { .. } | Action::Cancel { .. }
        )
    {
        return Err("private terminal lacks causal command identity".into());
    }
    matched_receipt(binding, state, command_id, order, ReceiptSource::PrivateTerminal)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiptSource {
    Write,
    PrivateTerminal,
    OrderState,
}

fn matched_receipt(
    binding: &Binding,
    state: &State,
    command_id: u64,
    order: &Order,
    source: ReceiptSource,
) -> Result<Receipt> {
    let intent = state.commands.get(&command_id).ok_or("unknown command")?;
    if intent.attempted_ns.is_none() || !matches!(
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
            if intent.origin == mm_core::engine::CommandOrigin::CrossedBook
                && source != ReceiptSource::Write && order.terminal && order.filled == order.total
            {
                return Err("full execution cannot acknowledge a crossed cancel".into());
            }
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
    // An order lookup can return a historical namesake even when its
    // price and quantity happen to match. Compare like exchange clocks.
    if source != ReceiptSource::Write && is_placement(intent) {
        let (_, interval) = placement_interval(state, id)
            .filter(|(command, _)| *command == command_id)
            .ok_or("placement lacks its original server-time reservation")?;
        // A private terminal carries the order transaction clock, never
        // the REST creation clock. A resting order can finish long after
        // its acceptance window. Do not mislabel its end as its entry.
        if source == ReceiptSource::PrivateTerminal {
            if order.updated_ms.is_none_or(|ms| ms == 0 || ms < interval.lower_ms) {
                return Err("private terminal predates its placement or lacks a transaction clock".into());
            }
        } else if order.placed_ms.is_none_or(|ms| !placement_time_matches(interval, ms)) {
            return Err("order creation outside the placement interval".into());
        }
    }
    if order.client_id.as_deref() != Some(&binding.client_id(id)?)
        || order.symbol != binding.contract.identity.instrument
        || order.side != managed.order.side
        || total.checked_mul(binding.contract.units().lot) != Some(order.total)
        // A private execution may overtake the live write ACK. Keep the
        // reported quantity on the receipt. Core retains the larger booked
        // cumulative amount without inventing another execution.
        || order.filled < managed.order.filled && (order.terminal || source != ReceiptSource::Write)
        || managed.order.filled > order.total
        || order.filled > order.total
        || order.filled < 0
        || (terminal && !order.terminal)
        || order.price != Some(match price {
            Some(p) => p.checked_mul(binding.contract.units().tick).ok_or("order price overflow")?,
            None => state.venue_order_price(id)?,
        })
    {
        return Err("order evidence does not prove intended command".into());
    }
    // Never infer an amendment from an unchanged resting order (e.g. same-price
    // amendment after timeout). Query has no exchange command generation field.
    if let Action::Amend {
        price, total_lots, ..
    } = intent.command.action
        && source == ReceiptSource::OrderState
        && intent.previous_price == price.checked_mul(binding.contract.units().tick)
        && managed.order.total
            == total_lots
                .checked_mul(binding.contract.units().lot)
                .ok_or("quantity overflow")?
    {
        return Err("no observable amendment change; correlated amend event required".into());
    }
    // updateTime is the last order change. A fill can be fully
    // booked and still be that change. Only a strictly later update
    // on a live, changed order identifies the amendment's book entry.
    let placed_ms = match intent.command.action {
        Action::Post { .. } => order.placed_ms,
        Action::Amend { .. } if !order.terminal && order.filled == managed.order.filled => {
            let mut time = order.updated_ms.filter(|&ms| ms > 0);
            if let Some(update) = time {
                for (trade_id, _) in managed.order.trades() {
                    let fill = state.ledger.lookup_trade(trade_id)?;
                    if !fill.as_ref().and_then(|t| t.execution_ms).is_some_and(|ms| ms > 0 && ms < update) {
                        time = None;
                        break;
                    }
                }
            }
            time
        }
        _ => None,
    };
    Ok(Receipt {
        command_id,
        outcome: ReceiptOutcome::Accepted,
        rejection_rule: None,
        total: order.total,
        filled: order.filled,
        terminal: order.terminal,
        effective_ms: None,
        placed_ms,
        evidence: order.evidence_hash.clone(),
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Coverage {
    pub started_ns: u64,
    pub completed_ns: u64,
    pub private_watermarks: BTreeMap<String, u64>,
    pub fills_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_history_ms: Option<[u64; 2]>,
    pub cash_complete: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub cash_history: Option<mm_core::recovery::CashHistory>,
    pub orders_complete: bool,
    /// Independent account valuation in the contract money unit; not a copy of core cash.
    pub equivalent_cash: i128,
    /// `mm_core::recovery::Snapshot::equivalent_cash_tolerance`, from the
    /// account adapter (`binance_account::Observation`).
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
            price_atoms: o.price.ok_or("missing recovery order price")?,
            total: o.total,
            filled: o.filled,
            terminal: o.terminal,
            terminal_observed_by_ms: o.updated_ms.filter(|&ms| {
                o.terminal && ms > 0 && o.placed_ms.is_none_or(|placed| ms >= placed)
            }),
        });
    }
    Ok(Snapshot {
        identity: binding.contract.identity.clone(),
        started_ns: coverage.started_ns,
        completed_ns: coverage.completed_ns,
        private_watermarks: coverage.private_watermarks,
        complete_orders: coverage.orders_complete,
        complete_fills: coverage.fills_complete,
        fill_history_ms: coverage.fill_history_ms,
        complete_cash: coverage.cash_complete,
        cash_history: coverage.cash_history,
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
    brackets_for_symbol(&binding.contract.identity.instrument, binding.contract.money_decimals, bytes)
}

/// Decode signed account tiers in the same monetary units used by the ledger.
pub fn brackets_for_symbol(symbol: &str, decimals: u8, bytes: &[u8]) -> Result<Vec<mm_core::risk::Bracket>> {
    if decimals > 18 {
        return Err("unsupported bracket money scale".into());
    }
    let root: Value = serde_json::from_slice(bytes).map_err(|_| "invalid leverage bracket JSON")?;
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
/// Current active-order snapshot, distinct from retained order history.
/// Binance `GET /fapi/v1/openOrders` returns the active rows with `origQty`,
/// `executedQty`, and `status`. Never interpret an empty history page as proof
/// of no currently active orders.
pub(crate) fn open_orders(binding: &Binding, response: &crate::rest::Response) -> Result<Vec<Order>> {
    let rows: Vec<Value> = serde_json::from_slice(&response.body).map_err(|_| "invalid open orders JSON")?;
    let evidence_hash = response.body_sha256();
    let mut result = Vec::with_capacity(rows.len());
    let mut ids = BTreeSet::new();
    for row in rows {
        let order = order_row(binding, &row, evidence_hash.clone())?;
        if order.terminal {
            return Err("terminal order in active snapshot".into());
        }
        if !ids.insert(order.exchange_order_id.clone()) {
            return Err("duplicate active order identity".into());
        }
        result.push(order);
    }
    Ok(result)
}
