//! Private evidence preserves external identifiers and unknown fees. Normalization
//! does not claim REST snapshots are atomic or historical pages are complete.
use crate::{
    Result,
    execution::Binding,
    protocol::private as wire,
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
    /// Exchange time (ms) the order was placed in the book, where the venue
    /// states it in the order record (a REST order); a private order event
    /// carries its own transaction time instead (`OrderUpdate`).
    pub placed_ms: Option<u64>,
    /// Exchange time (ms) of the reported change (REST updateTime or
    /// private order transaction o.T). This is not the creation time.
    pub updated_ms: Option<u64>,
    pub evidence_hash: String,
}
/// Only coherent venue status and cumulative quantity can prove
/// whether any part of the order is still live.
pub(crate) fn order_terminal(status: Option<&str>, total: i64, filled: i64) -> Result<bool> {
    if total <= 0 || !(0..=total).contains(&filled) {
        return Err("invalid order status quantities".into());
    }
    match status {
        Some("NEW") if filled == 0 => Ok(false),
        Some("PARTIALLY_FILLED") if filled > 0 && filled < total => Ok(false),
        Some("FILLED") if filled == total => Ok(true),
        Some("REJECTED") if filled == 0 => Ok(true),
        Some("CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH") => Ok(true),
        _ => Err("unsupported order status or inconsistent cumulative quantity".into()),
    }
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
    /// `M`.
    pub modify_id: Option<u64>,
    /// Order trade time (`o.T`).
    pub transaction_ms: Option<u64>,
}
/// One balance of an `ACCOUNT_UPDATE` (`a.B[]`). Amounts are the venue's
/// decimal text.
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
    pub isolated_wallet: Option<String>,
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
    /// An event type this system does not know. It carries no facts; the
    /// account is re-read, as after any change it cannot attribute.
    pub unknown: bool,
    /// Of an `ORDER_TRADE_UPDATE`; empty for any other event.
    pub update: OrderUpdate,
    /// Of an `ACCOUNT_UPDATE`.
    pub account: Option<AccountUpdate>,
    pub evidence_hash: String,
}
/// Reported signed commission in settlement atoms and its exact residual.
/// Retain a fill with missing fees when the venue asset or precision cannot
/// be booked in the bound settlement ledger. The original frame remains evidence.
fn settlement_commission(amount: Option<&str>, asset: Option<&str>, settlement: &str, scale: u8) -> (Option<i128>, i128) {
    if asset == Some(settlement)
        && let Some((atoms, residual)) = amount.and_then(|s| mm_core::rounded_atoms(s, scale).ok())
    {
        return (Some(atoms), residual);
    }
    (None, 0)
}

pub(crate) fn reported_fee(
    amount: &Value,
    asset: Option<&str>,
    binding: &Binding,
) -> (Option<i128>, i128) {
    settlement_commission(
        crate::scalar_text(amount).filter(|s| !s.is_empty()),
        asset,
        &binding.contract.identity.settlement_currency,
        binding.contract.money_decimals,
    )
}
fn string<'i>(field: &'i Option<wire::Text<'_>>) -> Option<&'i str> {
    field.as_ref().map(|text| text.0.as_ref())
}
/// An identifier: a non-empty string, or a number.
fn identifier(field: &wire::Id) -> Result<String> {
    match &field.0 {
        Some(text) if !text.is_empty() => Ok(text.clone()),
        _ => Err("missing private identifier".into()),
    }
}
fn symbol(field: &Option<wire::Text<'_>>) -> Result<String> {
    match string(field) {
        Some(text) if !text.is_empty() => Ok(text.to_owned()),
        _ => Err("missing private identifier".into()),
    }
}
/// The venue's text of a decimal field.
fn amount<'i>(field: &'i Option<wire::Decimal<'_>>) -> Option<&'i str> {
    field.as_ref().map(|decimal| decimal.0.as_ref())
}
fn decimal(field: &Option<wire::Decimal<'_>>, scale: u8) -> Result<i64> {
    mm_core::atoms(amount(field).ok_or("missing exact decimal")?, scale)
}
fn side(field: &Option<wire::Text<'_>>, reason: &str) -> Result<i64> {
    match string(field) {
        Some("BUY") => Ok(1),
        Some("SELL") => Ok(-1),
        _ => Err(reason.into()),
    }
}
fn account_update(account: Option<&wire::Account<'_>>) -> AccountUpdate {
    let Some(account) = account else {
        return AccountUpdate::default();
    };
    let owned = |field: &Option<wire::Text<'_>>| string(field).map(str::to_owned);
    let decimal = |field: &Option<wire::Decimal<'_>>| amount(field).map(str::to_owned);
    AccountUpdate {
        reason: owned(&account.reason),
        balances: account.balances.as_ref().map(|rows| {
            rows.iter()
                .map(|balance| Balance {
                    asset: owned(&balance.asset),
                    wallet: decimal(&balance.wallet),
                    change: decimal(&balance.change),
                })
                .collect()
        }),
        positions: account.positions.as_ref().map(|rows| {
            rows.iter()
                .map(|position| Position {
                    symbol: owned(&position.symbol),
                    position_side: owned(&position.position_side),
                    margin_type: owned(&position.margin_type),
                    amount: decimal(&position.amount),
                    entry_price: decimal(&position.entry_price),
                    isolated_wallet: decimal(&position.isolated_wallet),
                })
                .collect()
        }),
    }
}
impl PrivateEvidence {
    /// Evidence of an event that carries no fill and no order state.
    fn bare(event: &str, clock: (wire::Loose, wire::Loose), evidence_hash: String) -> Self {
        Self {
            fills: Vec::new(),
            orders: Vec::new(),
            event: event.to_owned(),
            event_ms: clock.0.0,
            transaction_ms: clock.1.0,
            foreign: false,
            unknown: false,
            update: OrderUpdate::default(),
            account: None,
            evidence_hash,
        }
    }
}
/// The evidence of one parsed user data event; `text` is the event's text
/// and `evidence_hash` the hash of the frame's bytes. The events that carry no fill are recorded as
/// evidence with no facts; `Session` decides what each one latches
/// (ACCOUNT_UPDATE: account refresh; MARGIN_CALL: a margin-call halt;
/// ACCOUNT_CONFIG_UPDATE: the account modes are no longer proven). The algo,
/// strategy and grid events and the conditional trigger reject concern order
/// kinds this system never places, held outside the open-order reads: they
/// latch `session::EXTERNAL_ALGO_HALT`, which only an operator clears; any
/// execution they lead to also arrives as ORDER_TRADE_UPDATE.
pub fn decode(
    binding: &Binding,
    event: &wire::Event<'_>,
    text: &str,
    evidence_hash: String,
) -> Result<PrivateEvidence> {
    let h = evidence_hash;
    let u = binding.contract.units();
    let foreign = |symbol: &Option<wire::Text<'_>>| {
        string(symbol).is_some_and(|symbol| symbol != binding.contract.identity.instrument)
    };
    let evidence = match event {
        wire::Event::OrderTradeUpdate(v) => {
            let no_order = wire::Order::default();
            let o = v.order.as_ref().unwrap_or(&no_order);
            let mut evidence = PrivateEvidence::bare(
                "ORDER_TRADE_UPDATE",
                (v.event_ms, v.transaction_ms),
                h.clone(),
            );
            evidence.update = OrderUpdate {
                execution: string(&o.execution).map(str::to_owned),
                status: string(&o.status).map(str::to_owned),
                modify_id: o.modify_id.0,
                transaction_ms: o.transaction_ms.0,
            };
            // An order of another contract is separated from the target
            // contract's ledger before any of its fields is read.
            if foreign(&o.symbol) {
                evidence.foreign = true;
                return Ok(evidence);
            }
            let symbol = symbol(&o.symbol)?;
            if string(&o.position_side) != Some("BOTH") {
                return Err("private order outside one-way position mode".into());
            }
            let client_id = string(&o.client_id).map(str::to_owned);
            let exchange_order_id = identifier(&o.order_id)?;
            let total = decimal(&o.quantity, u.quantity_decimals)?;
            let filled = decimal(&o.filled, u.quantity_decimals)?;
            let order = Order {
                client_id,
                exchange_order_id,
                symbol,
                price: Some(decimal(&o.price, u.price_decimals)?),
                side: side(&o.side, "invalid order side")?,
                total,
                filled,
                terminal: order_terminal(evidence.update.status.as_deref(), total, filled)?,
                placed_ms: None,
                updated_ms: o.transaction_ms.0.filter(|&ms| ms > 0),
                evidence_hash: h.clone(),
            };
            if evidence.update.execution.as_deref() == Some("TRADE") {
                let quantity = decimal(&o.last_quantity, u.quantity_decimals)?;
                if quantity > filled { return Err("trade exceeds cumulative order fill".into()); }
                let currency = string(&o.fee_asset).map(str::to_owned);
                let (fee_atoms, fee_residual) = settlement_commission(
                    amount(&o.fee).filter(|amount| !amount.is_empty()),
                    currency.as_deref(),
                    &binding.contract.identity.settlement_currency,
                    binding.contract.money_decimals,
                );
                evidence.fills.push(Fill {
                    external_id: identifier(&o.trade_id)?,
                    client_id: order.client_id.clone(),
                    exchange_order_id: order.exchange_order_id.clone(),
                    symbol: order.symbol.clone(),
                    side: order.side,
                    quantity,
                    price: decimal(&o.last_price, u.price_decimals)?,
                    fee: fee_atoms,
                    fee_residual,
                    fee_currency: currency,
                    maker: o.maker.0,
                    event_ms: o.transaction_ms.0.ok_or("missing fill clock")?,
                    evidence_hash: h,
                });
            }
            evidence.orders.push(order);
            evidence
        }
        // "Fast trade stream ... only pushes TRADE Execution Type, and fewer
        // data fields": the execution without the fee and without the
        // order's cumulative quantity. It is booked under the same trade id
        // `t` as the ORDER_TRADE_UPDATE of that execution, so whichever comes
        // first books the position and the full event adds the fee once
        // (`Ledger::trade`: same id, side, quantity and price; fee filled in
        // once). It proves nothing about the order's state.
        // https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-Trade-Lite
        wire::Event::TradeLite(v) => {
            let mut evidence =
                PrivateEvidence::bare("TRADE_LITE", (v.event_ms, v.transaction_ms), h.clone());
            if foreign(&v.symbol) {
                evidence.foreign = true;
                return Ok(evidence);
            }
            evidence.fills.push(Fill {
                symbol: symbol(&v.symbol)?,
                external_id: identifier(&v.trade_id)?,
                client_id: string(&v.client_id).map(str::to_owned),
                exchange_order_id: identifier(&v.order_id)?,
                side: side(&v.side, "invalid fill side")?,
                quantity: decimal(&v.last_quantity, u.quantity_decimals)?,
                price: decimal(&v.last_price, u.price_decimals)?,
                fee: None,
                fee_residual: 0,
                fee_currency: None,
                maker: v.maker.0,
                event_ms: v.transaction_ms.0.ok_or("missing fill clock")?,
                evidence_hash: h,
            });
            evidence
        }
        wire::Event::AccountUpdate(v) => PrivateEvidence {
            account: Some(account_update(v.account.as_ref())),
            ..PrivateEvidence::bare("ACCOUNT_UPDATE", (v.event_ms, v.transaction_ms), h)
        },
        wire::Event::MarginCall(clock) => bare("MARGIN_CALL", clock, h),
        wire::Event::AccountConfigUpdate(clock) => bare("ACCOUNT_CONFIG_UPDATE", clock, h),
        wire::Event::ConditionalOrderTriggerReject(clock) => {
            bare("CONDITIONAL_ORDER_TRIGGER_REJECT", clock, h)
        }
        wire::Event::StrategyUpdate(clock) => bare("STRATEGY_UPDATE", clock, h),
        wire::Event::GridUpdate(clock) => bare("GRID_UPDATE", clock, h),
        wire::Event::AlgoUpdate(clock) => bare("ALGO_UPDATE", clock, h),
        wire::Event::ListenKeyExpired => {
            PrivateEvidence::bare("listenKeyExpired", Default::default(), h)
        }
        // An event type this system does not know is evidence of its
        // arrival only.
        wire::Event::Unknown => PrivateEvidence {
            unknown: true,
            ..PrivateEvidence::bare(
                wire::unknown_type(text).as_deref().unwrap_or("unknown"),
                Default::default(),
                h,
            )
        },
    };
    for f in &evidence.fills {
        if f.quantity <= 0 || f.price <= 0 {
            return Err("invalid private fill amount".into());
        }
    }
    Ok(evidence)
}
fn bare(event: &str, clock: &wire::Clock, evidence_hash: String) -> PrivateEvidence {
    PrivateEvidence::bare(event, (clock.event_ms, clock.transaction_ms), evidence_hash)
}
// The persisted key is the first 16 hex digits in big-endian order.
// Keep the tuple shared between evidence exports and the live lookup.
fn trade_fields<'a>(binding: &'a Binding, symbol: &'a str, external_id: &'a str) -> impl serde::Serialize + 'a {
    (binding.venue, binding.environment, &binding.contract.identity.account, symbol, external_id)
}

pub(crate) fn trade_key(binding: &Binding, symbol: &str, external_id: &str) -> Result<u64> {
    let digest = crate::json_digest(&trade_fields(binding, symbol, external_id))?;
    Ok(crate::digest_prefix(&digest))
}

/// Core trade id and its original serialized identity for external callers.
pub fn trade_identity(binding: &Binding, symbol: &str, external_id: &str) -> Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    let identity = serde_json::to_string(&trade_fields(binding, symbol, external_id))
        .map_err(|e| e.to_string())?;
    Ok((crate::digest_prefix(&Sha256::digest(identity.as_bytes()).into()), identity))
}
pub(crate) fn native_trade_id(external_id: &str) -> Result<u64> {
    let id: u64 = external_id.parse().map_err(|_| "invalid Binance trade ID")?;
    if external_id.starts_with('+') || (external_id.len() > 1 && external_id.starts_with('0')) {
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
    // Both session ingress paths check the engine binding before staging.
    let mut facts = Vec::new();
    let mut external = 0usize;
    for fill in fills {
        if fill.event_ms == 0 || fill.symbol != binding.contract.identity.instrument {
            return Err("missing execution time or foreign fill".into());
        }
        // One order can have many trades. Only the scoped trade key is
        // shared by TRADE_LITE, ORDER_TRADE_UPDATE and account history.
        let trade_id = trade_key(binding, &fill.symbol, &fill.external_id)?;
        let reason = match fill.client_id.as_deref() {
            Some(client) => crate::session::forced_close_halt(client).map(str::to_owned),
            None => state.ledger.lookup_trade(trade_id)?.and_then(|booked| booked.forced_close_reason.clone()),
        };
        if let Some(reason) = reason {
            external = external.checked_add(1).ok_or("external fill count overflow")?;
            let native_trade_id = native_trade_id(&fill.external_id)?;
            facts.push(Fact::ForcedFill { trade: Trade {
                symbol: fill.symbol.clone(), id: trade_id, native_trade_id: Some(native_trade_id),
                managed_order_id: None, managed_order_generation: None, forced_close_reason: Some(reason),
                side: fill.side, quantity: fill.quantity, price: fill.price,
                maker: fill.maker, execution_ms: Some(fill.event_ms),
                fee: fill.fee, fee_residual: fill.fee_residual,
            }});
            continue;
        }
        let Some(id) = fill.client_id.as_deref().and_then(|client| binding.order_id(client).ok())
        else {
            external = external.checked_add(1).ok_or("external fill count overflow")?;
            continue;
        };
        let order = state.orders.get(&id).ok_or("unknown managed order; reconciliation required")?;
        // History fills are staged before receipts. A historical namesake
        // must not book against a prepared or newly attempted placement.
        if matches!(order.order.pending, mm_core::orders::Pending::Place | mm_core::orders::Pending::UnknownPlace)
            && crate::reconcile::placement_interval(state, id)
                .is_none_or(|(_, interval)| fill.event_ms < interval.lower_ms)
        {
            return Err("execution lacks a matching prior placement attempt".into());
        }
        let native_id = native_trade_id(&fill.external_id)?;
        facts.push(Fact::Fill {
            order_id: id,
            generation: order_generation(state, id, fill.event_ms, Some((fill.side, fill.price))),
            trade: Trade {
                symbol: fill.symbol.clone(),
                id: trade_id,
                native_trade_id: Some(native_id),
                managed_order_id: Some(id),
                managed_order_generation: None,
                forced_close_reason: None,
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

// A missing receipt cannot establish an amendment outcome. A native
// execution can, however, rule out the requested limit for that trade.
fn previous_only(side: i64, fill: i64, old: i64, requested: i64) -> bool {
    fill > 0 && old > 0 && requested > 0 && match side {
        1 => requested < fill && fill <= old,
        -1 => old <= fill && fill < requested,
        _ => false,
    }
}

#[test]
fn execution_excludes_only_incompatible_replacement_prices() {
    assert!(previous_only(1, 5990, 5990, 5989));
    assert!(previous_only(-1, 5990, 5990, 5991));
    assert!(!previous_only(1, 5989, 5990, 5989));
    assert!(!previous_only(-1, 5991, 5990, 5991));
    assert!(!previous_only(1, 5991, 5990, 5989));
    assert!(!previous_only(1, 5990, 5990, 5990));
    assert!(!previous_only(1, 5990, 5990, 0));
}

/// At an exchange millisecond boundary, all generations in the amendment
/// chain are possible. A fill can exclude a generation by its limit price.
pub(crate) fn order_generation(
    state: &State, order_id: u64, event_ms: u64, execution: Option<(i64, i64)>,
) -> Option<u64> {
    // A reduce order is created by its own Reduce command (same id) and is
    // never amended. Its single generation is unambiguous.
    if state.commands.get(&order_id).is_some_and(|intent| {
        matches!(intent.command.action, Action::Reduce { .. })
    }) {
        return state.orders.get(&order_id).map(|order| order.generation);
    }
    let mut post = None;
    let mut excluded = None;
    let mut first_generation = None;
    let mut amendments = Vec::new();
    for intent in state.order_generation_commands(order_id) {
        match &intent.command.action {
            Action::Post { key, .. } if key.id == order_id => {
                post = Some(key.generation);
                first_generation = Some(first_generation.map_or(key.generation, |old: u64| old.min(key.generation)));
            }
            Action::Amend { key, new_generation, price, .. } if key.id == order_id => {
                first_generation = Some(first_generation.map_or(key.generation, |old: u64| old.min(key.generation)));
                if matches!(intent.status, CommandStatus::Attempted | CommandStatus::Unknown)
                    && intent.receipt.is_none()
                {
                    let (side, fill) = execution?;
                    let managed = state.orders.get(&order_id)?;
                    if managed.generation != key.generation || managed.order.side != side
                        || intent.rule_version != state.config.contract.identity.rules_version
                        || *new_generation <= key.generation || excluded.is_some()
                        || !previous_only(side, fill, intent.previous_price?,
                            price.checked_mul(state.config.contract.units().tick)?)
                    { return None; }
                    excluded = Some(key.generation);
                    continue;
                }
                let receipt = match intent.status {
                    CommandStatus::Confirmed | CommandStatus::Attempted | CommandStatus::Unknown => intent.receipt.as_ref()?,
                    // Equal exhausted totals settle the exposure, not the
                    // amendment's effective generation. A restart can retain
                    // only this command, so its old key is not proof either.
                    CommandStatus::TerminalUnknown => return None,
                    CommandStatus::Rejected | CommandStatus::Abandoned | CommandStatus::Waiting | CommandStatus::Prepared => continue,
                };
                if receipt.outcome != ReceiptOutcome::Accepted {
                    if intent.status == CommandStatus::Confirmed { continue; }
                    return None;
                }
                amendments.push((receipt.effective_ms.or(receipt.placed_ms)?, key.generation, *new_generation, intent.previous_price, *price));
            }
            _ => {}
        }
    }
    let mut generation = first_generation?;
    amendments.sort_unstable_by_key(|&(effective_ms, from, ..)| (effective_ms, from));
    // Never reconstruct an unacknowledged amendment from a recovery suffix.
    if excluded.is_some() && (post != Some(generation) || event_ms == 0) {
        return None;
    }
    let mut amendments = amendments.into_iter().peekable();
    while let Some((effective_ms, from_generation, new_generation, old_limit, new_ticks)) = amendments.next() {
        if from_generation != generation || new_generation <= from_generation {
            return None;
        }
        if excluded.is_some() && (effective_ms == 0 || event_ms <= effective_ms) {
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
    excluded.is_none_or(|old| old == generation).then_some(generation)
}



#[cfg(test)]
mod account_tests;
