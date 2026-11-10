//! Exact durable wire intents. Credentials/signatures are never persisted.
//! No network write is legal until the single-writer budgeted WAL gate succeeds.
use crate::{
    orders::Pending,
    runtime::{DurableEngine, Event, State},
};
use binance_protocol::{Result, rules::LimitRules};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireIntent {
    pub client_id: String,
    pub generation: u64,
    pub method: String,
    pub path: String,
    pub parameters: BTreeMap<String, String>,
}
fn decimal(value: i64, scale: u8) -> Result<String> {
    if value < 0 || scale > 18 {
        return Err("invalid wire decimal".into());
    }
    let base = 10_i64.pow(u32::from(scale));
    Ok(if scale == 0 {
        value.to_string()
    } else {
        format!(
            "{}.{:0width$}",
            value / base,
            value % base,
            width = usize::from(scale)
        )
    })
}
impl WireIntent {
    pub fn build(
        s: &State,
        id: &str,
        generation: u64,
        price: Option<i64>,
        rules: &LimitRules,
    ) -> Result<Self> {
        rules.validate()?;
        if s.config.symbol != rules.symbol
            || s.config.rule_version != rules.version
            || s.command_generations.get(id) != Some(&generation)
            || s.sent.get(id) != Some(&false)
        {
            return Err("stale wire preparation".into());
        }
        let units = &s
            .config
            .accounting
            .as_ref()
            .ok_or("wire requires exact accounting units")?
            .units;
        if serde_json::to_value(units).map_err(|e| e.to_string())?
            != serde_json::to_value(&rules.units).map_err(|e| e.to_string())?
        {
            return Err("wire/rule unit mismatch".into());
        }
        let order = s.orders.get(id).ok_or("wire order absent")?;
        let mut parameters = BTreeMap::from([("symbol".into(), rules.symbol.clone())]);
        let method = match order.pending {
            Pending::Cancel => {
                if price.is_some() {
                    return Err("cancel must not carry price".into());
                }
                parameters.insert("origClientOrderId".into(), id.into());
                "DELETE"
            }
            Pending::Place | Pending::Amend { .. } => {
                // MARKET_LOT_SIZE and exit capability have their own contract;
                // never submit a reduce-only order through ordinary LIMIT rules.
                if s.reduce_only_orders.contains(id) {
                    return Err("reduce market requires validated market capability".into());
                }
                let price = price.ok_or("missing limit price")?;
                let quantity = match order.pending {
                    Pending::Amend { new_total } => new_total,
                    _ => order.total,
                };
                rules.check(price, quantity, false)?;
                parameters.insert(
                    "side".into(),
                    if order.side == 1 { "BUY" } else { "SELL" }.into(),
                );
                parameters.insert(
                    "quantity".into(),
                    decimal(quantity, units.quantity_decimals)?,
                );
                parameters.insert("price".into(), decimal(price, units.price_decimals)?);
                if matches!(order.pending, Pending::Place) {
                    parameters.insert("newClientOrderId".into(), id.into());
                    parameters.insert("type".into(), "LIMIT".into());
                    parameters.insert("timeInForce".into(), "GTX".into());
                    "POST"
                } else {
                    parameters.insert("origClientOrderId".into(), id.into());
                    "PUT"
                }
            }
            _ => return Err("uncertain or resolved command is not wire-sendable".into()),
        };
        Ok(Self {
            client_id: id.into(),
            generation,
            method: method.into(),
            path: "/fapi/v1/order".into(),
            parameters,
        })
    }
}
/// Transport-specific implementation receives only the persisted intent. It
/// must sign the exact transmitted parameters and may not retry a mutation.
pub trait Sender {
    fn maximum_write_delay_ms(&self) -> u64;
    fn send(&mut self, intent: &WireIntent) -> Result<()>;
}
pub struct SendClock {
    pub now_ms: u64,
    pub server_time: crate::request_budget::TimeRange,
    pub request_version: u64,
}
/// A transport error remains ambiguous. The durable attempt and request debit
/// survive; no path here retries or declares the venue order rejected.
pub fn dispatch(
    engine: &mut DurableEngine,
    id: &str,
    generation: u64,
    clock: SendClock,
    sender: &mut impl Sender,
) -> Result<()> {
    let started = std::time::Instant::now();
    let intent = engine
        .state()
        .wire_intents
        .get(id)
        .filter(|i| i.generation == generation)
        .ok_or("missing durable wire intent")?
        .clone();
    engine.apply(Event::BudgetedSendAttempt {
        client_id: id.into(),
        generation,
        now_ms: clock.now_ms,
        version: clock.request_version,
        time: clock.server_time,
    })?;
    let elapsed =
        u64::try_from(started.elapsed().as_millis()).map_err(|_| "send deadline overflow")?;
    let deadline = clock
        .now_ms
        .checked_add(elapsed)
        .and_then(|t| t.checked_add(sender.maximum_write_delay_ms()))
        .ok_or("send deadline overflow")?;
    if engine
        .state()
        .socket_authority(id, generation, deadline)
        .is_err()
    {
        engine.apply(Event::Timeout {
            client_id: id.into(),
        })?;
        return Err("send authority expired after durable gate; no socket write".into());
    }
    if sender.send(&intent).is_err() {
        engine.apply(Event::Timeout {
            client_id: id.into(),
        })?;
        return Err("ambiguous transport result; reconcile, do not resend".into());
    }
    Ok(())
}

/// Signed REST adapter. Deliberately not Debug/Serialize: keys, signatures and
/// request URLs must never appear in logs. Constructing it does not send.
struct HttpSender {
    host: String,
    api_key: String,
    secret: Vec<u8>,
    timestamp_ms: u64,
    recv_window_ms: u64,
    timeout: std::time::Duration,
    maximum_body: usize,
    response: Option<HttpResponse>,
}
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub retry_after_seconds: Option<u64>,
    pub complete: bool,
}
pub struct HttpDispatch {
    pub response: HttpResponse,
    pub transport_error: Option<String>,
}
pub struct HttpOptions {
    pub host: String,
    pub timestamp_ms: u64,
    pub recv_window_ms: u64,
    pub timeout: std::time::Duration,
    pub maximum_body: usize,
}
impl HttpSender {
    fn new(api_key: String, secret: Vec<u8>, options: HttpOptions) -> Result<Self> {
        if !matches!(
            options.host.as_str(),
            "fapi.binance.com" | "demo-fapi.binance.com"
        ) || api_key.is_empty()
            || !api_key.bytes().all(|c| c.is_ascii_graphic())
            || secret.is_empty()
            || options.timeout.is_zero()
            || options.maximum_body == 0
            || options.recv_window_ms == 0
            || options.recv_window_ms > 60000
        {
            return Err("invalid signed REST configuration".into());
        }
        Ok(Self {
            host: options.host,
            api_key,
            secret,
            timestamp_ms: options.timestamp_ms,
            recv_window_ms: options.recv_window_ms,
            timeout: options.timeout,
            maximum_body: options.maximum_body,
            response: None,
        })
    }
}
impl Sender for HttpSender {
    fn maximum_write_delay_ms(&self) -> u64 {
        u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX)
    }
    fn send(&mut self, intent: &WireIntent) -> Result<()> {
        self.response = None;
        if intent.path != "/fapi/v1/order"
            || !matches!(intent.method.as_str(), "POST" | "PUT" | "DELETE")
            || intent.parameters.contains_key("timestamp")
            || intent.parameters.contains_key("recvWindow")
        {
            return Err("invalid persisted REST intent".into());
        }
        let mut params = intent.parameters.clone();
        params.insert("timestamp".into(), self.timestamp_ms.to_string());
        params.insert("recvWindow".into(), self.recv_window_ms.to_string());
        let query = binance_protocol::signed_query(&params, &self.secret)?;
        let url = format!("https://{}{}?{}", self.host, intent.path, query);
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(self.timeout))
            .max_redirects(0)
            .http_status_as_error(false)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .unversioned_rustls_crypto_provider(std::sync::Arc::new(
                        rustls::crypto::aws_lc_rs::default_provider(),
                    ))
                    .build(),
            )
            .build();
        let agent = ureq::Agent::new_with_config(config);
        let mut response = match intent.method.as_str() {
            "POST" => agent
                .post(&url)
                .header("X-MBX-APIKEY", &self.api_key)
                .send_empty(),
            "PUT" => agent
                .put(&url)
                .header("X-MBX-APIKEY", &self.api_key)
                .send_empty(),
            "DELETE" => agent
                .delete(&url)
                .header("X-MBX-APIKEY", &self.api_key)
                .call(),
            _ => unreachable!(),
        }
        .map_err(|_| "signed REST transport result unknown".to_string())?;
        let status = response.status().as_u16();
        let retry_after_seconds = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        self.response = Some(HttpResponse {
            status,
            body: Vec::new(),
            retry_after_seconds,
            complete: false,
        });
        let body = response
            .body_mut()
            .with_config()
            .limit(self.maximum_body as u64)
            .read_to_vec()
            .map_err(|_| "signed REST response incomplete".to_string())?;
        self.response = Some(HttpResponse {
            status,
            body,
            retry_after_seconds,
            complete: true,
        });
        if !(200..300).contains(&status) {
            return Err("signed REST response requires reconciliation; no retry".into());
        }
        // HTTP success does not resolve command state. Private/account evidence
        // or an independently validated command receipt must do that.
        Ok(())
    }
}

/// The concrete network sender is private so all exported authenticated writes
/// pass through the durable command gate. Credentials never enter the WAL.
pub struct Credentials {
    api_key: String,
    secret: Vec<u8>,
}
impl Credentials {
    pub fn new(api_key: String, secret: Vec<u8>) -> Self {
        Self { api_key, secret }
    }
}
pub fn dispatch_http(
    engine: &mut DurableEngine,
    id: &str,
    generation: u64,
    clock: SendClock,
    credentials: Credentials,
    options: HttpOptions,
) -> Result<HttpDispatch> {
    if options.timestamp_ms < clock.server_time.lower_ms
        || options
            .timestamp_ms
            .checked_add(u64::try_from(options.timeout.as_millis()).unwrap_or(u64::MAX))
            .is_none_or(|end| end > clock.server_time.upper_ms)
    {
        return Err("signing time outside admitted server interval".into());
    }
    let mut sender = HttpSender::new(credentials.api_key, credentials.secret, options)?;
    let accounting_upper = clock.server_time.upper_ms;
    let outcome = dispatch(engine, id, generation, clock, &mut sender);
    if let Some(response) = sender.response {
        if matches!(response.status, 429 | 418) {
            // Missing Retry-After has no defensible finite release time. Latch
            // globally until a separately verified recovery policy is supplied.
            let until = response
                .retry_after_seconds
                .and_then(|s| s.checked_mul(1000))
                .and_then(|delay| accounting_upper.checked_add(delay))
                .unwrap_or(u64::MAX);
            engine.apply(Event::RequestCooldown {
                until_server_ms: until,
            })?;
        }
        return Ok(HttpDispatch {
            response,
            transport_error: outcome.err(),
        });
    }
    outcome?;
    Err("missing signed REST response".into())
}
