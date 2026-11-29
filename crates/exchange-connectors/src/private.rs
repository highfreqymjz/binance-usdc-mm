//! Private evidence preserves external identifiers and unknown fees. Normalization
//! does not claim REST snapshots are atomic or historical pages are complete.
use crate::{Result, decimal, execution::Binding, hash};
use mm_core::{
    engine::{CommandStatus, ReceiptOutcome, State},
    input::Fact,
    joint::control::Action,
    ledger::Trade,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivateEvidence {
    pub fills: Vec<Fill>,
    pub orders: Vec<Order>,
    pub raw: Value,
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
pub(crate) fn is_foreign_trade_event(raw: &Value, target_symbol: &str) -> bool {
    let value = raw.get("data").unwrap_or(raw);
    let symbol = match value["e"].as_str() {
        Some("ORDER_TRADE_UPDATE") => value["o"]["s"].as_str(),
        Some("TRADE_LITE") => value["s"].as_str(),
        _ => None,
    };
    symbol.is_some_and(|symbol| symbol != target_symbol)
}
pub fn decode(binding: &Binding, raw: &[u8]) -> Result<PrivateEvidence> {
    binding.validate()?;
    let root: Value = serde_json::from_slice(raw).map_err(|_| "invalid private JSON")?;
    let mut fills = Vec::new();
    let mut orders = Vec::new();
    let h = hash(raw);
    let u = binding.contract.units();
    let v = root.get("data").unwrap_or(&root);
    if is_foreign_trade_event(&root, &binding.contract.identity.instrument) {
        return Ok(PrivateEvidence {
            fills,
            orders,
            raw: root,
            evidence_hash: h,
        });
    }
    if v["e"] == "ORDER_TRADE_UPDATE" {
        let o = &v["o"];
        let symbol = text(&o["s"])?;
        if o["ps"].as_str() != Some("BOTH") {
            return Err("private order outside one-way position mode".into());
        }
        let client_id = o["c"].as_str().map(str::to_owned);
        let exchange_order_id = text(&o["i"])?;
        orders.push(Order {
            client_id: client_id.clone(),
            exchange_order_id: exchange_order_id.clone(),
            symbol: symbol.clone(),
            price: Some(decimal(&o["p"], u.price_decimals)?),
            side: match o["S"].as_str() {
                Some("BUY") => 1,
                Some("SELL") => -1,
                _ => return Err("invalid order side".into()),
            },
            total: decimal(&o["q"], u.quantity_decimals)?,
            filled: decimal(&o["z"], u.quantity_decimals)?,
            terminal: matches!(
                o["X"].as_str(),
                Some("FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED")
            ),
            evidence_hash: h.clone(),
        });
        if o["x"] == "TRADE" {
            let currency = o["N"].as_str().map(str::to_owned);
            let (fee_atoms, fee_residual) = reported_fee(&o["n"], currency.as_deref(), binding);
            fills.push(Fill {
                external_id: text(&o["t"])?,
                client_id,
                exchange_order_id,
                symbol,
                side: match o["S"].as_str() {
                    Some("BUY") => 1,
                    Some("SELL") => -1,
                    _ => return Err("invalid fill side".into()),
                },
                quantity: decimal(&o["l"], u.quantity_decimals)?,
                price: decimal(&o["L"], u.price_decimals)?,
                fee: fee_atoms,
                fee_residual,
                fee_currency: currency,
                maker: o["m"].as_bool(),
                event_ms: o["T"].as_u64().ok_or("missing fill clock")?,
                evidence_hash: h.clone(),
            });
        }
    } else if v["e"] == "TRADE_LITE" {
        // "Fast trade stream ... only pushes TRADE Execution Type, and fewer
        // data fields": the execution without the fee and without the
        // order's cumulative quantity. It is booked under the same trade id
        // `t` as the ORDER_TRADE_UPDATE of that execution, so whichever comes
        // first books the position and the full event adds the fee once
        // (`Ledger::trade`: same id, side, quantity and price; fee filled in
        // once). It proves nothing about the order's state.
        // https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-Trade-Lite
        let symbol = text(&v["s"])?;
        fills.push(Fill {
            external_id: text(&v["t"])?,
            client_id: v["c"].as_str().map(str::to_owned),
            exchange_order_id: text(&v["i"])?,
            symbol,
            side: match v["S"].as_str() {
                Some("BUY") => 1,
                Some("SELL") => -1,
                _ => return Err("invalid fill side".into()),
            },
            quantity: decimal(&v["l"], u.quantity_decimals)?,
            price: decimal(&v["L"], u.price_decimals)?,
            fee: None,
            fee_residual: 0,
            fee_currency: None,
            maker: v["m"].as_bool(),
            event_ms: v["T"].as_u64().ok_or("missing fill clock")?,
            evidence_hash: h.clone(),
        });
    } else if !v["e"]
        .as_str()
        .is_some_and(|e| BINANCE_RECORDED_EVENTS.contains(&e))
    {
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
    Ok(PrivateEvidence {
        fills,
        orders,
        raw: root,
        evidence_hash: h,
    })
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
/// Persist this registry with adapter checkpoints, or rebuild from the raw
/// archive before resuming. Colliding external IDs fail closed, never dedupe.
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct FillRegistry {
    ids: BTreeMap<u64, String>,
}

pub(crate) struct FillBatch {
    pub(crate) facts: Vec<Fact>,
    pub(crate) external: usize,
    pub(crate) new_identities: BTreeMap<u64, String>,
    pub(crate) requires_account_refresh: bool,
}

impl FillRegistry {
    /// Classify the batch without changing the identity registry. External
    /// executions require account reconciliation. An execution in the local
    /// namespace for an unknown order is an evidence error.
    pub(crate) fn stage(
        &self,
        binding: &Binding,
        state: &State,
        evidence: &PrivateEvidence,
    ) -> Result<FillBatch> {
        binding.check_state(state)?;
        let mut new_identities = BTreeMap::new();
        let mut facts = Vec::new();
        let mut external = 0usize;
        for f in &evidence.fills {
            let Some(id) = f
                .client_id
                .as_deref()
                .and_then(|c| binding.order_id(c).ok())
            else {
                external = external
                    .checked_add(1)
                    .ok_or("external fill count overflow")?;
                continue;
            };
            if !state.orders.contains_key(&id) {
                return Err("unknown managed order; reconciliation required".into());
            }
            let (trade_id, identity) = trade_identity(binding, &f.symbol, &f.external_id)?;
            match self
                .ids
                .get(&trade_id)
                .or_else(|| new_identities.get(&trade_id))
            {
                Some(old) if old != &identity => {
                    return Err("external fill identity collision".into());
                }
                Some(_) => {}
                None => {
                    new_identities.insert(trade_id, identity);
                }
            }
            facts.push(Fact::Fill {
                order_id: id,
                generation: order_generation(state, id, f.event_ms, Some((f.side, f.price))),
                trade: Trade {
                    symbol: f.symbol.clone(),
                    id: trade_id,
                    side: f.side,
                    quantity: f.quantity,
                    price: f.price,
                    maker: f.maker,
                    execution_ms: Some(f.event_ms),
                    fee: f.fee,
                    fee_residual: f.fee_residual,
                },
            });
        }
        Ok(FillBatch {
            facts,
            external,
            new_identities,
            requires_account_refresh: false,
        })
    }

    pub(crate) fn commit(&mut self, new_identities: BTreeMap<u64, String>) {
        for (id, identity) in new_identities {
            self.ids.insert(id, identity);
        }
    }
}

/// At an exchange millisecond boundary, all generations in the amendment
/// chain are possible. A fill can exclude a generation by its limit price.
pub(crate) fn order_generation(
    state: &State, order_id: u64, event_ms: u64, execution: Option<(i64, i64)>,
) -> Option<u64> {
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

#[cfg(test)]
mod tests {
    use super::is_foreign_trade_event;
    use serde_json::json;

    #[test]
    fn foreign_trade_events_are_separated_from_the_target_contract_ledger() {
        assert!(is_foreign_trade_event(
            &json!({"e":"TRADE_LITE", "s":"BTCUSDT"}),
            "BTCUSDC"
        ));
        assert!(is_foreign_trade_event(
            &json!({"e":"ORDER_TRADE_UPDATE", "o":{"s":"BTCUSDT"}}),
            "BTCUSDC"
        ));
        assert!(is_foreign_trade_event(
            &json!({"data":{"e":"TRADE_LITE", "s":"BTCUSDT"}}),
            "BTCUSDC"
        ));
        assert!(!is_foreign_trade_event(
            &json!({"e":"TRADE_LITE", "s":"BTCUSDC"}),
            "BTCUSDC"
        ));
    }
}
