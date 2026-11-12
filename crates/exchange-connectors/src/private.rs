//! Private evidence preserves external identifiers and unknown fees. Normalization
//! does not claim REST snapshots are atomic or historical pages are complete.
use crate::{Result, Venue, decimal, execution::Binding, hash};
use mm_core::{engine::State, input::Fact, ledger::Trade};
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
    /// (`trading_types::rounded_atoms`): the rounding is kept, not lost.
    #[serde(default)]
    pub fee_residual: i128,
    pub fee_currency: Option<String>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removal {
    pub exchange_order_id: String,
    pub reason: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivateEvidence {
    pub fills: Vec<Fill>,
    pub orders: Vec<Order>,
    /// Kraken `open_orders` removal messages: an order left the book (`order`
    /// absent, `is_cancel`), with the venue's `reason` (`cancelled_by_user`,
    /// `dead_man_switch`, `liquidation`, ...). They name the venue order id
    /// only, with neither instrument nor quantities, so they say nothing
    /// about cumulative executions: the session latches an account refresh
    /// and recovery reads the order's final record.
    #[serde(default)]
    pub removed: Vec<Removal>,
    pub raw: Value,
    pub evidence_hash: String,
}
fn text(v: &Value) -> Result<String> {
    match v {
        Value::String(s) if !s.is_empty() => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err("missing private identifier".into()),
    }
}
/// A reported fee, rounded to money atoms with its exact residual (see
/// `Fill::fee_residual`); `(None, 0)` when absent.
pub(crate) fn fee(v: &Value, scale: u8) -> Result<(Option<i128>, i128)> {
    if v.is_null() {
        return Ok((None, 0));
    }
    let s = text(v)?;
    let (atoms, residual) = trading_types::rounded_atoms(&s, scale)?;
    Ok((Some(atoms), residual))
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
pub fn decode(binding: &Binding, raw: &[u8]) -> Result<PrivateEvidence> {
    binding.validate()?;
    let root: Value = serde_json::from_slice(raw).map_err(|_| "invalid private JSON")?;
    let v = root.get("data").unwrap_or(&root);
    let mut fills = Vec::new();
    let mut orders = Vec::new();
    let mut removed = Vec::new();
    let h = hash(raw);
    let u = binding.contract.units();
    if binding.venue == Venue::Kraken {
        match v["feed"].as_str() {
            Some("fills" | "fills_snapshot") => {
                for f in v["fills"].as_array().ok_or("missing Kraken fills")? {
                    let symbol = text(&f["instrument"])?;
                    if symbol != binding.contract.identity.instrument {
                        continue;
                    }
                    let currency = f["fee_currency"].as_str().map(str::to_owned);
                    // `fee_paid` is documented as a "positive float", but the
                    // documented example has -0.00009142857 on a maker fill and
                    // 0.00685588921 on a taker fill: the value is booked as
                    // reported, positive a cost and negative a rebate.
                    // A fee in another currency than settlement stays unknown.
                    let (fee_atoms, fee_residual) = if currency.as_deref()
                        == Some(&binding.contract.identity.settlement_currency)
                    {
                        fee(&f["fee_paid"], binding.contract.money_decimals)?
                    } else {
                        (None, 0)
                    };
                    fills.push(Fill {
                        external_id: text(&f["fill_id"])?,
                        client_id: f["cli_ord_id"].as_str().map(str::to_owned),
                        exchange_order_id: text(&f["order_id"])?,
                        symbol,
                        side: if f["buy"].as_bool().ok_or("missing fill direction")? {
                            1
                        } else {
                            -1
                        },
                        quantity: decimal(&f["qty"], u.quantity_decimals)?,
                        price: decimal(&f["price"], u.price_decimals)?,
                        fee: fee_atoms,
                        fee_residual,
                        fee_currency: currency,
                        event_ms: f["time"].as_u64().ok_or("missing fill clock")?,
                        evidence_hash: h.clone(),
                    });
                }
            }
            Some("open_orders" | "open_orders_snapshot") => {
                let list: Vec<&Value> = if v["feed"] == "open_orders_snapshot" {
                    v["orders"]
                        .as_array()
                        .ok_or("missing open orders")?
                        .iter()
                        .collect()
                } else {
                    vec![&v["order"]]
                };
                if v["feed"] == "open_orders" && v["order"].is_null() {
                    // Removal-only message ("Example: Cancelled Order"): no
                    // cumulative quantities to invent; recorded as a removal.
                    if v["is_cancel"] != true {
                        return Err("Kraken open_orders message without order or removal".into());
                    }
                    removed.push(Removal {
                        exchange_order_id: text(&v["order_id"])?,
                        reason: v["reason"].as_str().map(str::to_owned),
                    });
                }
                for o in list {
                    // An order without cumulative quantities: keep the raw
                    // evidence, do not invent a filled/zero total.
                    if o.is_null() || o.get("qty").is_none() {
                        continue;
                    }
                    let symbol = text(&o["instrument"])?;
                    if symbol != binding.contract.identity.instrument {
                        continue;
                    }
                    orders.push(Order {
                        client_id: o["cli_ord_id"].as_str().map(str::to_owned),
                        exchange_order_id: text(&o["order_id"])?,
                        symbol,
                        total: decimal(&o["qty"], u.quantity_decimals)?,
                        filled: decimal(&o["filled"], u.quantity_decimals)?,
                        price: if o["limit_price"].is_null() {
                            None
                        } else {
                            Some(decimal(&o["limit_price"], u.price_decimals)?)
                        },
                        side: match o["direction"].as_u64() {
                            Some(0) => 1,
                            Some(1) => -1,
                            _ => return Err("invalid Kraken order direction".into()),
                        },
                        terminal: v["is_cancel"] == true,
                        evidence_hash: h.clone(),
                    });
                }
            }
            // The documented feed names: `open_positions` has no `_snapshot`
            // variant (its snapshot uses `open_positions` itself).
            // https://docs.kraken.com/exchange/api-reference/futures-websocket/open_position
            Some("open_positions" | "balances" | "balances_snapshot") => {}
            _ => return Err("unsupported Kraken private feed".into()),
        }
    } else if v["e"] == "ORDER_TRADE_UPDATE" {
        let o = &v["o"];
        let symbol = text(&o["s"])?;
        if symbol != binding.contract.identity.instrument {
            return Err("foreign private symbol".into());
        }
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
                Some("FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH")
            ),
            evidence_hash: h.clone(),
        });
        if o["x"] == "TRADE" {
            let currency = o["N"].as_str().map(str::to_owned);
            let (fee_atoms, fee_residual) =
                if currency.as_deref() == Some(&binding.contract.identity.settlement_currency) {
                    fee(&o["n"], binding.contract.money_decimals)?
                } else {
                    (None, 0)
                };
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
        if symbol != binding.contract.identity.instrument {
            return Err("foreign private symbol".into());
        }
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
        removed,
        raw: root,
        evidence_hash: h,
    })
}
/// Core trade id for a venue execution; stable across stream and history.
pub fn trade_identity(binding: &Binding, symbol: &str, external_id: &str) -> Result<(u64, String)> {
    let identity = serde_json::to_string(&(
        binding.venue,
        binding.environment,
        &binding.contract.identity.account,
        symbol,
        external_id,
    ))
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
impl FillRegistry {
    /// Core facts for the fills of this system's orders, and how many fills
    /// are provably of other orders: no client order id (a manual order;
    /// Kraken returns `cli_ord_id` "only if the order has a client order
    /// id"), or one outside this deployment's namespace (another deployment
    /// or tool). Those are not booked and not an evidence error, but the
    /// caller must treat the position as unconfirmed until reconciled. A
    /// fill with an id in this namespace for an order the kernel does not
    /// know is an error: it may be this system's own order.
    pub fn facts(
        &mut self,
        binding: &Binding,
        state: &State,
        evidence: &PrivateEvidence,
    ) -> Result<(Vec<Fact>, usize)> {
        binding.check_state(state)?;
        let mut next = self.clone();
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
            if next.ids.get(&trade_id).is_some_and(|old| old != &identity) {
                return Err("external fill identity collision".into());
            }
            next.ids.insert(trade_id, identity);
            facts.push(Fact::Fill {
                order_id: id,
                trade: Trade {
                    symbol: f.symbol.clone(),
                    id: trade_id,
                    side: f.side,
                    quantity: f.quantity,
                    price: f.price,
                    fee: f.fee,
                    fee_residual: f.fee_residual,
                },
            });
        }
        // Receipts require command-specific account evidence. An open-order
        // snapshot or transport ACK alone never resolves UNKNOWN.
        *self = next;
        Ok((facts, external))
    }
}
