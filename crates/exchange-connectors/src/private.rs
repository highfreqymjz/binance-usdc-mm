//! Private evidence preserves external identifiers and unknown fees. Normalization
//! does not claim REST snapshots are atomic or historical pages are complete.
use crate::{
    Result,
    execution::Binding,
    hash,
    protocol::{
        private as wire,
        wire::{Item, decimal},
    },
};
use mm_core::{
    engine::{CommandStatus, ReceiptOutcome, State},
    input::Fact,
    joint::control::Action,
    ledger::Trade,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fill {
    pub external_id: String,
    pub client_id: Option<String>,
    pub exchange_order_id: String,
    pub symbol: String,
    pub side: i64,
    pub quantity: i64,
    pub price: i64,
    /// The fee in contract money atoms, rounded to the nearest atom (a tie
    /// away from zero) when the venue reports more decimals; `None` when
    /// unknown (never zero). Positive is a cost, negative a rebate.
    pub fee: Option<i128>,
    /// The reported fee minus `fee`, exactly, in `10^-18` money units
    /// (`mm_core::rounded_atoms`): the rounding is kept, not lost.
    #[serde(default)]
    pub fee_residual: i128,
    pub fee_currency: Option<String>,
    pub maker: Option<bool>,
    pub event_ms: u64,
    pub evidence_hash: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    pub client_id: Option<String>,
    pub exchange_order_id: String,
    pub symbol: String,
    pub price: Option<i64>,
    pub side: i64,
    pub total: i64,
    pub filled: i64,
    pub terminal: bool,
    pub evidence_hash: String,
}
/// What an `ORDER_TRADE_UPDATE` says of its order beyond the order state
/// (`Order`) and the execution (`Fill`); each field as the venue sent it,
/// absent when it did not.
#[derive(Debug, Clone, Default)]
pub struct OrderUpdate {
    /// Execution type (`x`).
    pub execution: Option<String>,
    /// Order status (`X`).
    pub status: Option<String>,
    /// `M`, sent as a number or as its decimal text.
    pub modify_id: Option<u64>,
    /// Order trade time (`o.T`).
    pub transaction_ms: Option<u64>,
}
/// One balance of an `ACCOUNT_UPDATE` (`a.B[]`). Amounts are the venue's
/// decimal text, sent as a string or as a number.
#[derive(Debug, Clone, Default)]
pub struct Balance {
    pub asset: Option<String>,
    pub wallet: Option<String>,
    pub change: Option<String>,
}
/// One position of an `ACCOUNT_UPDATE` (`a.P[]`).
#[derive(Debug, Clone, Default)]
pub struct Position {
    pub symbol: Option<String>,
    pub position_side: Option<String>,
    pub margin_type: Option<String>,
    pub amount: Option<String>,
    pub entry_price: Option<String>,
}
/// `a` of an `ACCOUNT_UPDATE`: a partial update; a list is `None` when the
/// event carries none.
#[derive(Debug, Clone, Default)]
pub struct AccountUpdate {
    /// Event reason type (`m`).
    pub reason: Option<String>,
    pub balances: Option<Vec<Balance>>,
    pub positions: Option<Vec<Position>>,
}
/// One user data frame, decoded once, off the event thread.
#[derive(Debug, Clone)]
pub struct PrivateEvidence {
    pub fills: Vec<Fill>,
    pub orders: Vec<Order>,
    /// Event type (`e`).
    pub event: String,
    pub event_ms: Option<u64>,
    pub transaction_ms: Option<u64>,
    /// An execution or order update of another contract on this account.
    pub foreign: bool,
    /// Of an `ORDER_TRADE_UPDATE`; empty for any other event.
    pub update: OrderUpdate,
    /// Of an `ACCOUNT_UPDATE`.
    pub account: Option<AccountUpdate>,
    pub evidence_hash: String,
}
pub(crate) fn text(v: &Value) -> Result<String> {
    match v {
        Value::String(s) if !s.is_empty() => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err("missing private identifier".into()),
    }
}
pub(crate) fn reported_fee(
    amount: &Value,
    asset: Option<&str>,
    binding: &Binding,
) -> (Option<i128>, i128) {
    let amount = text(amount).ok();
    crate::fees::reported(
        amount.as_deref(),
        asset,
        &binding.contract.identity.settlement_currency,
        binding.contract.money_decimals,
    )
}
/// Documented Binance user-data events that carry no fill: recorded as
/// evidence with no facts; `Session::private` decides what each one latches
/// (ACCOUNT_UPDATE: account refresh; MARGIN_CALL: a margin-call halt;
/// ACCOUNT_CONFIG_UPDATE: the account modes are no longer proven;
/// listenKeyExpired: the private connection is lost). The algo, strategy and
/// grid events and the conditional trigger reject concern order kinds this
/// system never places, held outside the open-order reads: they latch
/// `session::EXTERNAL_ALGO_HALT`, which only an operator clears; any
/// execution they lead to also arrives as ORDER_TRADE_UPDATE. An event not
/// listed here, or not documented, is still invalid evidence.
/// <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams>
pub const BINANCE_RECORDED_EVENTS: &[&str] = &[
    "ACCOUNT_UPDATE",
    "MARGIN_CALL",
    "ACCOUNT_CONFIG_UPDATE",
    "listenKeyExpired",
    "CONDITIONAL_ORDER_TRIGGER_REJECT",
    "STRATEGY_UPDATE",
    "GRID_UPDATE",
    "ALGO_UPDATE",
];
fn string<'i>(item: &'i Option<Item<'_>>) -> Option<&'i str> {
    item.as_ref().and_then(Item::as_str)
}
fn integer(item: &Option<Item<'_>>) -> Option<u64> {
    item.as_ref().and_then(Item::as_u64)
}
/// An identifier sent as a non-empty string or as a number.
fn identifier(item: &Option<Item<'_>>) -> Result<String> {
    match item {
        Some(Item::Str(text)) if !text.is_empty() => Ok(text.to_string()),
        Some(Item::U64(number)) => Ok(number.to_string()),
        Some(Item::Number(number)) => Ok(number.clone()),
        _ => Err("missing private identifier".into()),
    }
}
fn side(item: &Option<Item<'_>>, reason: &str) -> Result<i64> {
    match string(item) {
        Some("BUY") => Ok(1),
        Some("SELL") => Ok(-1),
        _ => Err(reason.into()),
    }
}
fn account_update(account: Option<&wire::Account<'_>>) -> AccountUpdate {
    let Some(account) = account else {
        return AccountUpdate::default();
    };
    let owned = |item: &Option<Item<'_>>| string(item).map(str::to_owned);
    let amount = |item: &Option<Item<'_>>| {
        item.as_ref()
            .and_then(Item::text)
            .map(std::borrow::Cow::into_owned)
    };
    AccountUpdate {
        reason: owned(&account.reason),
        balances: account
            .balances
            .as_ref()
            .and_then(|rows| rows.0.as_ref())
            .map(|rows| {
                rows.iter()
                    .map(|row| match &row.0 {
                        Some(balance) => Balance {
                            asset: owned(&balance.asset),
                            wallet: amount(&balance.wallet),
                            change: amount(&balance.change),
                        },
                        None => Balance::default(),
                    })
                    .collect()
            }),
        positions: account
            .positions
            .as_ref()
            .and_then(|rows| rows.0.as_ref())
            .map(|rows| {
                rows.iter()
                    .map(|row| match &row.0 {
                        Some(position) => Position {
                            symbol: owned(&position.symbol),
                            position_side: owned(&position.position_side),
                            margin_type: owned(&position.margin_type),
                            amount: amount(&position.amount),
                            entry_price: amount(&position.entry_price),
                        },
                        None => Position::default(),
                    })
                    .collect()
            }),
    }
}
/// The evidence of one parsed user data frame. `evidence_hash` is the hash
/// of the frame's bytes.
pub fn decode(
    binding: &Binding,
    frame: &wire::Frame<'_>,
    evidence_hash: String,
) -> Result<PrivateEvidence> {
    let mut fills = Vec::new();
    let mut orders = Vec::new();
    let h = evidence_hash;
    let u = binding.contract.units();
    let absent = wire::Event::default();
    let v = frame.event().unwrap_or(&absent);
    let event = string(&v.event);
    let no_order = wire::Order::default();
    let o = v
        .order
        .as_ref()
        .and_then(|order| order.0.as_ref())
        .unwrap_or(&no_order);
    let update = if event == Some("ORDER_TRADE_UPDATE") {
        OrderUpdate {
            execution: string(&o.execution).map(str::to_owned),
            status: string(&o.status).map(str::to_owned),
            modify_id: integer(&o.modify_id).or_else(|| string(&o.modify_id)?.parse().ok()),
            transaction_ms: integer(&o.transaction_ms),
        }
    } else {
        OrderUpdate::default()
    };
    let evidence = |fills, orders, foreign, event: &str, evidence_hash| PrivateEvidence {
        fills,
        orders,
        event: event.to_owned(),
        event_ms: integer(&v.event_ms),
        transaction_ms: integer(&v.transaction_ms),
        foreign,
        update,
        account: (event == "ACCOUNT_UPDATE")
            .then(|| account_update(v.account.as_ref().and_then(|account| account.0.as_ref()))),
        evidence_hash,
    };
    // An execution of another contract is separated from the target
    // contract's ledger before any of its fields is read.
    let traded = match event {
        Some("ORDER_TRADE_UPDATE") => string(&o.symbol),
        Some("TRADE_LITE") => string(&v.symbol),
        _ => None,
    };
    if let Some(event) = event
        && traded.is_some_and(|symbol| symbol != binding.contract.identity.instrument)
    {
        return Ok(evidence(fills, orders, true, event, h));
    }
    if event == Some("ORDER_TRADE_UPDATE") {
        let symbol = identifier(&o.symbol)?;
        if string(&o.position_side) != Some("BOTH") {
            return Err("private order outside one-way position mode".into());
        }
        let client_id = string(&o.client_id).map(str::to_owned);
        let exchange_order_id = identifier(&o.order_id)?;
        orders.push(Order {
            client_id: client_id.clone(),
            exchange_order_id: exchange_order_id.clone(),
            symbol: symbol.clone(),
            price: Some(decimal(o.price.as_ref(), u.price_decimals)?),
            side: side(&o.side, "invalid order side")?,
            total: decimal(o.quantity.as_ref(), u.quantity_decimals)?,
            filled: decimal(o.filled.as_ref(), u.quantity_decimals)?,
            terminal: matches!(
                string(&o.status),
                Some("FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED")
            ),
            evidence_hash: h.clone(),
        });
        if string(&o.execution) == Some("TRADE") {
            let currency = string(&o.fee_asset).map(str::to_owned);
            let amount = identifier(&o.fee).ok();
            let (fee_atoms, fee_residual) = crate::fees::reported(
                amount.as_deref(),
                currency.as_deref(),
                &binding.contract.identity.settlement_currency,
                binding.contract.money_decimals,
            );
            fills.push(Fill {
                external_id: identifier(&o.trade_id)?,
                client_id,
                exchange_order_id,
                symbol,
                side: side(&o.side, "invalid fill side")?,
                quantity: decimal(o.last_quantity.as_ref(), u.quantity_decimals)?,
                price: decimal(o.last_price.as_ref(), u.price_decimals)?,
                fee: fee_atoms,
                fee_residual,
                fee_currency: currency,
                maker: o.maker.as_ref().and_then(Item::as_bool),
                event_ms: integer(&o.transaction_ms).ok_or("missing fill clock")?,
                evidence_hash: h.clone(),
            });
        }
    } else if event == Some("TRADE_LITE") {
        // "Fast trade stream ... only pushes TRADE Execution Type, and fewer
        // data fields": the execution without the fee and without the
        // order's cumulative quantity. It is booked under the same trade id
        // `t` as the ORDER_TRADE_UPDATE of that execution, so whichever comes
        // first books the position and the full event adds the fee once
        // (`Ledger::trade`: same id, side, quantity and price; fee filled in
        // once). It proves nothing about the order's state.
        // https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-Trade-Lite
        let symbol = identifier(&v.symbol)?;
        fills.push(Fill {
            external_id: identifier(&v.trade_id)?,
            client_id: string(&v.client_id).map(str::to_owned),
            exchange_order_id: identifier(&v.order_id)?,
            symbol,
            side: side(&v.side, "invalid fill side")?,
            quantity: decimal(v.last_quantity.as_ref(), u.quantity_decimals)?,
            price: decimal(v.last_price.as_ref(), u.price_decimals)?,
            fee: None,
            fee_residual: 0,
            fee_currency: None,
            maker: v.maker.as_ref().and_then(Item::as_bool),
            event_ms: integer(&v.transaction_ms).ok_or("missing fill clock")?,
            evidence_hash: h.clone(),
        });
    } else if !event.is_some_and(|e| BINANCE_RECORDED_EVENTS.contains(&e)) {
        return Err("unsupported Binance private event".into());
    }
    for f in &fills {
        if f.quantity <= 0 || f.price <= 0 {
            return Err("invalid private fill amount".into());
        }
    }
    for o in &orders {
        if o.total <= 0 || o.filled < 0 || o.filled > o.total {
            return Err("invalid order cumulative quantities".into());
        }
    }
    let event = event.ok_or("unsupported Binance private event")?;
    Ok(evidence(fills, orders, false, event, h))
}
/// Core trade id for a venue execution; stable across stream and history.
pub fn trade_identity(binding: &Binding, symbol: &str, external_id: &str) -> Result<(u64, String)> {
    scoped_trade_identity(
        binding.venue,
        binding.environment,
        &binding.contract.identity.account,
        symbol,
        external_id,
    )
}

pub(crate) fn scoped_trade_identity(
    venue: crate::Venue,
    environment: crate::Environment,
    account: &str,
    symbol: &str,
    external_id: &str,
) -> Result<(u64, String)> {
    let identity = serde_json::to_string(&(venue, environment, account, symbol, external_id))
        .map_err(|e| e.to_string())?;
    let id = u64::from_str_radix(&hash(identity.as_bytes())[..16], 16)
        .map_err(|_| "fill identifier overflow")?;
    Ok((id, identity))
}
pub(crate) fn native_trade_id(external_id: &str) -> Result<u64> {
    let id: u64 = external_id.parse().map_err(|_| "invalid Binance trade ID")?;
    if id.to_string() != external_id {
        return Err("noncanonical Binance trade ID".into());
    }
    Ok(id)
}

pub(crate) struct FillBatch {
    pub(crate) facts: Vec<Fact>,
    pub(crate) external: usize,
    pub(crate) requires_account_refresh: bool,
}

/// Classify managed fills for atomic booking. The Core ledger checks native
/// identity and order ownership when the same scoped trade key is seen again.
pub(crate) fn stage_fills(
    binding: &Binding,
    state: &State,
    fills: &[Fill],
) -> Result<FillBatch> {
    binding.check_state(state)?;
    let mut facts = Vec::new();
    let mut external = 0usize;
    for fill in fills {
        let Some(id) = fill.client_id.as_deref().and_then(|client| binding.order_id(client).ok())
        else {
            external = external.checked_add(1).ok_or("external fill count overflow")?;
            continue;
        };
        if !state.orders.contains_key(&id) {
            return Err("unknown managed order; reconciliation required".into());
        }
        let native_id = native_trade_id(&fill.external_id)?;
        let (trade_id, _) = trade_identity(binding, &fill.symbol, &fill.external_id)?;
        facts.push(Fact::Fill {
            order_id: id,
            generation: order_generation(state, id, fill.event_ms, Some((fill.side, fill.price))),
            trade: Trade {
                symbol: fill.symbol.clone(),
                id: trade_id,
                native_trade_id: Some(native_id),
                managed_order_id: Some(id),
                side: fill.side,
                quantity: fill.quantity,
                price: fill.price,
                maker: fill.maker,
                execution_ms: Some(fill.event_ms),
                fee: fill.fee,
                fee_residual: fill.fee_residual,
            },
        });
    }
    Ok(FillBatch {
        facts,
        external,
        requires_account_refresh: false,
    })
}

/// At an exchange millisecond boundary, all generations in the amendment
/// chain are possible. A fill can exclude a generation by its limit price.
pub(crate) fn order_generation(
    state: &State, order_id: u64, event_ms: u64, execution: Option<(i64, i64)>,
) -> Option<u64> {
    // A reduce order is created by its own Reduce command (same id) and is
    // never amended: its one generation is the order's. Without this its
    // fills booked to the ledger but never to the order, and the reduce's
    // receipt then waited for them for good.
    if state.commands.get(&order_id).is_some_and(|intent| {
        matches!(intent.command.action, Action::Reduce { .. })
    }) {
        return state.orders.get(&order_id).map(|order| order.generation);
    }
    let mut first_generation = None;
    let mut amendments = Vec::new();
    for intent in state.order_generation_commands(order_id) {
        match &intent.command.action {
            Action::Post { key, .. } if key.id == order_id => {
                first_generation = Some(first_generation.map_or(key.generation, |old: u64| old.min(key.generation)));
            }
            Action::Amend { key, new_generation, price, .. } if key.id == order_id => {
                first_generation = Some(first_generation.map_or(key.generation, |old: u64| old.min(key.generation)));
                match intent.status {
                    CommandStatus::Confirmed => {
                        let receipt = intent.receipt.as_ref()?;
                        if receipt.outcome != ReceiptOutcome::Accepted {
                            continue;
                        }
                        amendments.push((receipt.effective_ms?, key.generation, *new_generation, intent.previous_price, *price));
                    }
                    CommandStatus::Attempted | CommandStatus::Unknown => {
                        let Some(receipt) = intent.receipt.as_ref().filter(|receipt| {
                            receipt.outcome == ReceiptOutcome::Accepted
                        }) else {
                            return None;
                        };
                        amendments.push((receipt.effective_ms?, key.generation, *new_generation, intent.previous_price, *price));
                    }
                    CommandStatus::Rejected | CommandStatus::Abandoned | CommandStatus::Waiting | CommandStatus::Prepared => {}
                }
            }
            _ => {}
        }
    }
    let mut generation = first_generation?;
    amendments.sort_unstable_by_key(|&(effective_ms, from, ..)| (effective_ms, from));
    let mut amendments = amendments.into_iter().peekable();
    while let Some((effective_ms, from_generation, new_generation, old_limit, new_ticks)) = amendments.next() {
        if from_generation != generation || new_generation <= from_generation {
            return None;
        }
        if event_ms < effective_ms {
            return Some(generation);
        }
        if event_ms == effective_ms {
            let (side, price) = execution?;
            if side != state.orders.get(&order_id)?.order.side || price <= 0 {
                return None;
            }
            let admits = |limit: i64| match side {
                1 => price <= limit,
                -1 => price >= limit,
                _ => false,
            };
            let tick = state.config.contract.units().tick;
            let mut candidate = admits(old_limit?).then_some(generation);
            let mut limit = new_ticks.checked_mul(tick)?;
            generation = new_generation;
            loop {
                if admits(limit) && candidate.replace(generation).is_some() {
                    return None;
                }
                if !amendments.peek().is_some_and(|next| next.0 == event_ms) {
                    return candidate;
                }
                let (_, from, to, prior_limit, ticks) = amendments.next()?;
                if from != generation || to <= from || prior_limit != Some(limit) {
                    return None;
                }
                limit = ticks.checked_mul(tick)?;
                generation = to;
            }
        }
        generation = new_generation;
    }
    Some(generation)
}

