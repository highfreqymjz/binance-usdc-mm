//! The concrete socket sender is private. All mutations use mm-core's WAL/fencing gate.
use crate::{
    Environment, Result, Venue,
    auth::Credentials,
    hash,
    rest::{Client, Response},
    wire_decimal,
};
use mm_core::{
    contracts::Contract,
    engine::{Engine, Event, State},
    fencing::Authority,
    handoff::{self, MonotonicClock},
    joint::{
        control::{Action, Command},
        controller::fingerprint,
    },
    request_budget::TimeRange,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Binding {
    pub venue: Venue,
    pub environment: Environment,
    pub contract: Contract,
    /// Stable unique deployment identifier; must persist with this account WAL.
    pub deployment: String,
}
impl Binding {
    pub fn validate(&self) -> Result<()> {
        self.contract.validate()?;
        crate::validate_symbol(&self.contract.identity.instrument)?;
        if self.contract.identity.venue != self.venue.name() || self.deployment.is_empty() {
            return Err("incomplete adapter binding".into());
        }
        let symbol = &self.contract.identity.instrument;
        if (self.venue == Venue::Kraken && !symbol.starts_with("PF_"))
            || (self.venue == Venue::Binance && !symbol.ends_with("USDC"))
        {
            return Err("unsupported linear perpetual product".into());
        }
        Ok(())
    }
    pub fn check_state(&self, state: &State) -> Result<()> {
        self.validate()?;
        if fingerprint(&self.contract)? != fingerprint(&state.config.contract)? {
            return Err("adapter/core contract mismatch".into());
        }
        Ok(())
    }
    /// Stable through amendments, unique across environment/account/deployment.
    pub fn client_id(&self, order_id: u64) -> Result<String> {
        let namespace = hash(
            serde_json::to_string(&(
                self.venue,
                self.environment,
                &self.contract.identity.account,
                &self.contract.identity.instrument,
                &self.deployment,
            ))
            .map_err(|e| e.to_string())?
            .as_bytes(),
        );
        Ok(format!("mm{}{:016x}", &namespace[..16], order_id))
    }
    pub fn bind_engine(&self, engine: &mut Engine) -> Result<()> {
        self.check_state(engine.state())?;
        let fingerprint = fingerprint(&(
            self.venue,
            self.environment,
            &self.deployment,
            &self.contract.identity.account,
            &self.contract.identity.instrument,
        ))?;
        if engine.state().adapter_binding.as_ref() != Some(&fingerprint) {
            engine.apply(Event::BindAdapter { fingerprint })?;
        }
        Ok(())
    }
    pub fn order_id(&self, client_id: &str) -> Result<u64> {
        if client_id.len() != 34 || !client_id.is_ascii() {
            return Err("foreign client order id".into());
        }
        let id =
            u64::from_str_radix(&client_id[18..], 16).map_err(|_| "invalid client order id")?;
        if self.client_id(id)? != client_id {
            return Err("foreign client order namespace".into());
        }
        Ok(id)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireRequest {
    pub method: String,
    pub path: String,
    pub parameters: BTreeMap<String, String>,
}
/// Pure preparation is reviewable offline. It grants no network authority.
pub fn prepare(binding: &Binding, state: &State, command: &Command) -> Result<WireRequest> {
    binding.check_state(state)?;
    let intent = state
        .commands
        .get(&command.id)
        .ok_or("command not durable")?;
    if fingerprint(&intent.command)? != fingerprint(command)? {
        return Err("changed durable command".into());
    }
    let u = binding.contract.units();
    let caps = &binding.contract.capabilities;
    let mut p = BTreeMap::new();
    let kraken = binding.venue == Venue::Kraken;
    let qty = |q: i64| {
        wire_decimal(
            q.checked_mul(u.lot).ok_or("wire quantity overflow")?,
            u.quantity_decimals,
        )
    };
    let price = |v: i64| {
        wire_decimal(
            v.checked_mul(u.tick).ok_or("wire price overflow")?,
            u.price_decimals,
        )
    };
    let (method, path) = match &command.action {
        Action::Cancel { key } => {
            if !caps.cancel {
                return Err("cancel capability missing".into());
            }
            p.insert(
                if kraken {
                    "cliOrdId"
                } else {
                    "origClientOrderId"
                }
                .into(),
                binding.client_id(key.id)?,
            );
            if kraken {
                ("POST", "/derivatives/api/v3/cancelorder")
            } else {
                p.insert(
                    "symbol".into(),
                    binding.contract.identity.instrument.clone(),
                );
                ("DELETE", "/fapi/v1/order")
            }
        }
        Action::Post {
            key,
            side,
            price: limit,
            lots,
        } => {
            if !caps.post_only {
                return Err("post-only capability missing".into());
            }
            p.insert(
                if kraken {
                    "cliOrdId"
                } else {
                    "newClientOrderId"
                }
                .into(),
                binding.client_id(key.id)?,
            );
            p.insert(
                if kraken { "orderType" } else { "type" }.into(),
                if kraken { "post" } else { "LIMIT" }.into(),
            );
            if !kraken {
                p.insert("timeInForce".into(), "GTX".into());
            }
            order_fields(&mut p, binding, *side, qty(*lots)?, Some(price(*limit)?));
            if kraken {
                ("POST", "/derivatives/api/v3/sendorder")
            } else {
                ("POST", "/fapi/v1/order")
            }
        }
        Action::Amend {
            key,
            price: limit,
            total_lots,
            ..
        } => {
            if !caps.amend_loses_priority {
                return Err("amend capability missing".into());
            }
            let order = state.orders.get(&key.id).ok_or("missing amend order")?;
            p.insert(
                if kraken {
                    "cliOrdId"
                } else {
                    "origClientOrderId"
                }
                .into(),
                binding.client_id(key.id)?,
            );
            if kraken {
                // Explicit total-quantity semantics: Kraken defaults to remaining quantity.
                p.insert("size".into(), qty(*total_lots)?);
                p.insert("limitPrice".into(), price(*limit)?);
                p.insert("qtyMode".into(), "ABSOLUTE".into());
                ("POST", "/derivatives/api/v3/editorder")
            } else {
                order_fields(
                    &mut p,
                    binding,
                    i8::try_from(order.order.side).map_err(|_| "invalid side")?,
                    qty(*total_lots)?,
                    Some(price(*limit)?),
                );
                ("PUT", "/fapi/v1/order")
            }
        }
        Action::Reduce { side, lots, limit } => {
            if (limit.is_some() && !caps.reduce_only_limit)
                || (limit.is_none() && !caps.reduce_only_market)
            {
                return Err("reduce capability missing".into());
            }
            p.insert(
                if kraken {
                    "cliOrdId"
                } else {
                    "newClientOrderId"
                }
                .into(),
                binding.client_id(command.id)?,
            );
            p.insert("reduceOnly".into(), "true".into());
            p.insert(
                if kraken { "orderType" } else { "type" }.into(),
                match (kraken, limit.is_some()) {
                    (true, true) => "ioc",
                    (true, false) => "mkt",
                    (false, true) => "LIMIT",
                    (false, false) => "MARKET",
                }
                .into(),
            );
            if !kraken && limit.is_some() {
                p.insert("timeInForce".into(), "IOC".into());
            }
            order_fields(
                &mut p,
                binding,
                *side,
                qty(*lots)?,
                limit.map(price).transpose()?,
            );
            if kraken {
                ("POST", "/derivatives/api/v3/sendorder")
            } else {
                ("POST", "/fapi/v1/order")
            }
        }
    };
    Ok(WireRequest {
        method: method.into(),
        path: path.into(),
        parameters: p,
    })
}
fn order_fields(
    p: &mut BTreeMap<String, String>,
    b: &Binding,
    side: i8,
    qty: String,
    price: Option<String>,
) {
    let k = b.venue == Venue::Kraken;
    p.insert("symbol".into(), b.contract.identity.instrument.clone());
    p.insert(
        "side".into(),
        match (k, side) {
            (true, 1) => "buy",
            (true, _) => "sell",
            (false, 1) => "BUY",
            _ => "SELL",
        }
        .into(),
    );
    p.insert(if k { "size" } else { "quantity" }.into(), qty);
    if let Some(price) = price {
        p.insert(if k { "limitPrice" } else { "price" }.into(), price);
    }
}
struct Sender<'a> {
    client: &'a Client,
    credentials: &'a Credentials,
    command_hash: String,
    wire: WireRequest,
    timestamp_ms: u64,
    response: Option<Response>,
}
impl handoff::Sender for Sender<'_> {
    fn send_once(&mut self, command: &Command) -> Result<handoff::Response> {
        if fingerprint(command)? != self.command_hash {
            return Err("durable command changed".into());
        }
        let response = self.client.request(
            &self.wire.method,
            &self.wire.path,
            &self.wire.parameters,
            Some(self.credentials),
            self.timestamp_ms,
        )?;
        let payload = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
        let successful = response.complete
            && (200..300).contains(&response.status)
            && serde_json::from_slice::<serde_json::Value>(&response.body)
                .is_ok_and(|v| v["result"] != "error" && v.get("error").is_none());
        self.response = Some(response);
        if !successful {
            return Err("HTTP result requires reconciliation; no retry".into());
        }
        Ok(handoff::Response {
            evidence_hash: hash(&payload),
            payload,
        })
    }
}
pub struct DispatchOptions<'a> {
    pub accounting_time: TimeRange,
    pub maximum_admission_ns: u64,
    pub maximum_response_bytes: usize,
    pub authority: &'a Authority,
    pub owner: &'a str,
    pub term: u64,
    pub timestamp_ms: u64,
}
pub fn dispatch(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    client: &Client,
    credentials: &Credentials,
    options: DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
) -> Result<handoff::Outcome> {
    binding.check_state(engine.state())?;
    if client.venue != binding.venue || client.environment != binding.environment {
        return Err("transport environment mismatch".into());
    }
    let duration = u64::try_from(client.timeout().as_millis()).map_err(|_| "timeout overflow")?;
    if options.timestamp_ms < options.accounting_time.lower_ms
        || options
            .timestamp_ms
            .checked_add(duration)
            .is_none_or(|t| t > options.accounting_time.upper_ms)
    {
        return Err("signing time outside request accounting interval".into());
    }
    let timeout_ns = u64::try_from(client.timeout().as_nanos()).map_err(|_| "timeout overflow")?;
    if options.maximum_admission_ns < timeout_ns {
        return Err("fencing write budget shorter than transport timeout".into());
    }
    let expires = engine
        .state()
        .commands
        .get(&id)
        .ok_or("missing durable command")?
        .expires_ns;
    let latest = clock
        .now_ns()?
        .checked_add(options.maximum_admission_ns)
        .and_then(|t| t.checked_add(timeout_ns))
        .ok_or("transport deadline overflow")?;
    if latest >= expires {
        return Err("intent cannot cover bounded socket write".into());
    }
    binding.bind_engine(engine)?;
    let command = &engine
        .state()
        .commands
        .get(&id)
        .ok_or("missing durable command")?
        .command;
    let wire = prepare(binding, engine.state(), command)?;
    let mut sender = Sender {
        client,
        credentials,
        command_hash: fingerprint(command)?,
        wire,
        timestamp_ms: options.timestamp_ms,
        response: None,
    };
    let upper = options.accounting_time.upper_ms;
    let outcome = handoff::dispatch(
        engine,
        id,
        options.accounting_time,
        handoff::Bounds {
            maximum_admission_ns: options.maximum_admission_ns,
            maximum_response_bytes: options.maximum_response_bytes,
        },
        handoff::AuthorityContext {
            authority: options.authority,
            owner: options.owner,
            term: options.term,
        },
        clock,
        &mut sender,
    )?;
    if let Some(response) = sender.response {
        let rate_limited = matches!(response.status, 418 | 429)
            || serde_json::from_slice::<serde_json::Value>(&response.body)
                .ok()
                .is_some_and(|v| v["error"] == "apiLimitExceeded");
        if rate_limited {
            engine.apply(Event::RequestCooldown {
                until_server_ms: response
                    .retry_after_seconds
                    .and_then(|s| s.checked_mul(1000))
                    .and_then(|ms| upper.checked_add(ms))
                    .unwrap_or(u64::MAX),
            })?;
        }
    }
    Ok(outcome)
}
