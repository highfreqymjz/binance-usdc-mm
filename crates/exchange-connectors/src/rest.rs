//! Bounded HTTPS requests, fixed destinations, no redirects or mutation retries.
use crate::{
    Environment, Result, Venue,
    auth::{Credentials, form},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub complete: bool,
    pub status: u16,
    /// Stored as text when the bytes are UTF-8 (every Binance JSON body),
    /// else as a byte array. A byte array of a 1.2 MB exchangeInfo body is
    /// a 4 MB WAL record that stalled the Trader for half a second.
    #[serde(with = "body_bytes")]
    pub body: Vec<u8>,
    pub retry_after_seconds: Option<u64>,
    /// Venue usage counters reported on this response, by lower-case header
    /// name: Binance `x-mbx-used-weight-<n><unit>` (IP request weight, on
    /// every response) and `x-mbx-order-count-<n><unit>` (account order
    /// count, on order responses; not guaranteed on rejected ones).
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/general-info>
    pub counters: BTreeMap<String, u64>,
    /// What the read worker derived from this reply (`Response::derive`).
    /// Not part of the evidence envelope.
    #[serde(skip)]
    pub derived: Option<Arc<Derived>>,
}
/// Everything a reply's consumers need from a whole pass over its body,
/// computed once, off the event thread, by the worker that read it
/// (`service::AsyncReads`). The event thread compares these with kernel
/// state; it does not parse or hash the body again.
#[derive(Debug)]
pub struct Derived {
    /// `crate::hash` of the body.
    pub body_sha256: String,
    // Shared until the read consumer drops the response. exchangeInfo is
    // reduced to OfficialRules on the worker and never retained here.
    reconciliation: Option<serde_json::Value>,
    /// Complete, 2xx, and a JSON body that is not an error object.
    pub accepted: bool,
    pub throttle: Option<Throttle>,
    /// Account-wide restriction in a complete venue response.
    pub restriction: Option<i64>,
    /// Of a `/fapi/v1/exchangeInfo` reply read for a binding.
    pub rules: Option<crate::instrument::OfficialRules>,
}
mod body_bytes {
    use serde::{Deserialize, Deserializer, Serializer};
    pub(super) fn serialize<S: Serializer>(body: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        match std::str::from_utf8(body) {
            Ok(text) => serializer.serialize_str(text),
            Err(_) => serializer.collect_seq(body),
        }
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Body {
        Text(String),
        Bytes(Vec<u8>),
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        Ok(match Body::deserialize(deserializer)? {
            Body::Text(text) => text.into_bytes(),
            Body::Bytes(bytes) if std::str::from_utf8(&bytes).is_err() => bytes,
            Body::Bytes(_) => return Err(serde::de::Error::custom("UTF-8 responses require text encoding")),
        })
    }
}
/// A rate-limited response (`Response::usage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Throttle {
    pub retry_after_ms: Option<u64>,
    pub ban: bool,
}
impl Response {
    fn throttle_of(&self, parsed: Option<&serde_json::Value>) -> Option<Throttle> {
        let code = parsed.and_then(|v| v["code"].as_i64());
        crate::outcome::rate_limited(self.status, code).then(|| Throttle {
            retry_after_ms: self.retry_after_seconds.map(|s| s.saturating_mul(1000)),
            ban: self.status == 418,
        })
    }
    /// Both the read worker and an unprocessed command answer use these
    /// rules. Error codes remain failures even in a 2xx envelope.
    pub(crate) fn usage_of(&self, parsed: Option<&serde_json::Value>) -> (bool, Option<Throttle>, Option<i64>) {
        let throttle = self.throttle_of(parsed);
        let restriction = parsed.filter(|_| self.complete).and_then(crate::outcome::account_restriction);
        let accepted = self.complete && (200..300).contains(&self.status) && throttle.is_none()
            && parsed.is_some_and(|v| v["result"] != "error" && v.get("error").is_none()
                && !v.get("code").and_then(serde_json::Value::as_i64).is_some_and(|code| code < 0));
        (accepted, throttle, restriction)
    }
    /// Use the worker's evidence when available. Parse an inline reply
    /// once for all account and request-budget decisions.
    pub(crate) fn usage(&self) -> (bool, Option<Throttle>, Option<i64>) {
        self.usage_or_else(|| self.usage_of(serde_json::from_slice(&self.body).ok().as_ref()))
    }

    pub(crate) fn usage_or_else(
        &self, inline: impl FnOnce() -> (bool, Option<Throttle>, Option<i64>),
    ) -> (bool, Option<Throttle>, Option<i64>) {
        self.derived.as_ref().map_or_else(inline, |d| (d.accepted, d.throttle, d.restriction))
    }
    /// `crate::hash` of the body: the worker's when it derived one.
    pub fn body_sha256(&self) -> String {
        match &self.derived {
            Some(derived) => derived.body_sha256.clone(),
            None => crate::hash(&self.body),
        }
    }
    /// One parse and one hash of the body, for every later consumer. Run by
    /// the worker that read the reply; `rules` is the binding an
    /// exchangeInfo reply is checked against.
    pub fn derive(&mut self, rules: Option<&crate::execution::Binding>) {
        let parsed =
            serde_json::from_slice::<serde_json::Value>(&self.body).map_err(|e| e.to_string());
        self.derive_json(rules, parsed);
    }

    pub(crate) fn derive_json(&mut self, rules: Option<&crate::execution::Binding>,
                              parsed: Result<serde_json::Value>) {
        let (accepted, throttle, restriction) = self.usage_of(parsed.as_ref().ok());
        let derived = Derived {
            body_sha256: crate::hash(&self.body),
            accepted,
            throttle,
            restriction,
            rules: rules.map(|binding| crate::instrument::official_rules(binding, &parsed)),
            reconciliation: if rules.is_none() { parsed.ok() } else { None },
        };
        self.derived = Some(Arc::new(derived));
    }

    // Inline replies and deserialized WAL records have no worker cache.
    pub(crate) fn json(&self, invalid: &str) -> Result<std::borrow::Cow<'_, serde_json::Value>> {
        if let Some(value) = self.derived.as_ref().and_then(|d| d.reconciliation.as_ref()) {
            return Ok(std::borrow::Cow::Borrowed(value));
        }
        serde_json::from_slice(&self.body).map(std::borrow::Cow::Owned).map_err(|_| invalid.to_owned())
    }
}
/// `recvWindow` sent with every signed Binance request: the documented
/// default, and the largest value the documentation recommends. The server
/// processes a request only if `timestamp < serverTime + 1000` and
/// `serverTime - timestamp <= recvWindow` (general-info, timing security).
pub const BINANCE_RECV_WINDOW_MS: u64 = 5000;
/// How far ahead of the server a Binance timestamp may be.
pub const BINANCE_AHEAD_MS: i64 = 1000;
pub(crate) fn system_wall_ns() -> Result<u64> {
    let elapsed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "invalid UTC clock")?;
    u64::try_from(elapsed.as_nanos()).map_err(|_| "UTC clock overflow".into())
}

pub fn system_wall_ms() -> Result<u64> {
    Ok(system_wall_ns()? / 1_000_000)
}
/// Bounds on `server - local` clock offset, in ms, from one `GET /fapi/v1/time`
/// whose local send and receive times were `sent_ms` and `received_ms`: the
/// server stamped its time somewhere between the two.
pub fn binance_clock_offset(sent_ms: u64, received_ms: u64, body: &[u8]) -> Result<(i64, i64)> {
    if received_ms < sent_ms {
        return Err("local clock went backwards during the time query".into());
    }
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "invalid server time response")?;
    let server = v["serverTime"].as_u64().ok_or("missing serverTime")?;
    let signed = |n: u64| i64::try_from(n).map_err(|_| "time overflow".to_string());
    Ok((
        signed(server)? - signed(received_ms)?,
        signed(server)? - signed(sent_ms)?,
    ))
}
/// Whether a measured offset interval leaves signed requests acceptable:
/// our timestamp must not be `BINANCE_AHEAD_MS` ahead of the server, nor
/// further behind than `recvWindow`. Its uncertainty is calibrated from the
/// interval itself (`clock_check::calibrate`), never configured.
pub fn check_binance_clock(offset: (i64, i64)) -> Result<()> {
    let (lower, upper) = offset;
    if lower > upper {
        return Err("inverted server clock offset interval".into());
    }
    if lower <= -BINANCE_AHEAD_MS
        || upper >= i64::try_from(BINANCE_RECV_WINDOW_MS).map_err(|_| "overflow")?
    {
        return Err(format!(
            "server clock offset {lower}..{upper} ms would put signed requests outside recvWindow"
        ));
    }
    Ok(())
}
/// Whether a measured offset interval lies wholly outside the bound
/// `check_binance_clock` requires: every offset it admits is out of bounds.
pub fn binance_clock_outside(offset: (i64, i64)) -> Result<bool> {
    let (lower, upper) = offset;
    if lower > upper {
        return Err("inverted server clock offset interval".into());
    }
    Ok(upper <= -BINANCE_AHEAD_MS
        || lower >= i64::try_from(BINANCE_RECV_WINDOW_MS).map_err(|_| "overflow")?)
}
/// A receipt needs a network round trip and the configured durable hand-off margin.
pub(crate) fn check_delivery_budget(delivery_budget_ms: u64, round_trip_ms: u64, margin_ms: u64) -> Result<()> {
    let minimum = round_trip_ms.checked_add(margin_ms).ok_or("delivery bound overflow")?;
    if delivery_budget_ms < minimum {
        return Err(format!(
            "delivery budget {delivery_budget_ms} ms cannot cover measured round trip {round_trip_ms} ms and delivery margin {margin_ms} ms"
        ));
    }
    Ok(())
}
/// Window length of a Binance counter header suffix such as `1m` or `10s`.
pub fn counter_window_ms(header: &str) -> Option<u64> {
    let suffix = header
        .strip_prefix("x-mbx-used-weight-")
        .or_else(|| header.strip_prefix("x-mbx-order-count-"))
        // The WebSocket API's own weight pool (`rateLimits` of a ws-fapi
        // answer, `binance_request_load::WS_WEIGHT_PREFIX`).
        .or_else(|| header.strip_prefix(crate::binance_request_load::WS_WEIGHT_PREFIX))?;
    let unit = suffix.chars().last()?;
    let count: u64 = suffix[..suffix.len() - unit.len_utf8()].parse().ok()?;
    let unit_ms = match unit {
        's' => 1_000,
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        _ => return None,
    };
    count.checked_mul(unit_ms).filter(|ms| *ms > 0)
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Query {
    Instruments,
    Book,
    Account,
    Positions,
    OpenOrders,
    Fills,
    Order,
    Mark,
    /// Binance `GET /fapi/v1/accountConfig`: trading permission, position
    /// mode (`dualSidePosition`) and `multiAssetsMargin`, which
    /// `/fapi/v3/account` no longer returns.
    AccountConfig,
    /// Binance `GET /fapi/v1/symbolConfig`: margin type and auto-add margin.
    SymbolConfig,
    /// Binance `GET /fapi/v1/time`.
    ServerTime,
    /// Binance `GET /fapi/v1/openAlgoOrders`: the symbol's open conditional
    /// (algo) orders (STOP/TAKE_PROFIT/TRAILING moved to the Algo Service on
    /// 2025-12-09; `openOrders` no longer lists them).
    OpenAlgoOrders,
    /// Binance `GET /fapi/v1/leverageBracket`: the account's notional
    /// brackets (maintenance margin ratio and cumulative amount).
    LeverageBracket,
    /// Binance USDⓈ-M account quantitative-trading restriction status.
    ApiTradingStatus,
    /// Binance USDⓈ-M user order-rate limits.
    OrderRateLimit,
    /// Binance USDⓈ-M symbol-specific funding cap/floor configuration.
    FundingInfo,
    /// Binance USDⓈ-M historical funding settlements for the requested symbol.
    FundingHistory,
}
#[derive(Clone)]
pub struct Client {
    pub venue: Venue,
    pub environment: Environment,
    timeout: Duration,
    maximum_body: usize,
    agent: ureq::Agent,
    egress: Arc<crate::network::Egress>,
    trading_sends: Arc<std::sync::Mutex<TradingSendCounts>>,
}

/// Process-local trading HTTP observations, shared by cloned transport workers.
/// A transport error leaves venue receipt unknown, even if bytes were written.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct TradingSendCounts {
    pub transport_attempts: u64,
    pub confirmed_responses: u64,
    pub transport_failures: u64,
}
/// An immutable read prepared once for transmission and evidence.
pub struct PreparedQuery {
    wire: crate::execution::WireRequest,
    private: bool,
}
impl PreparedQuery {
    pub fn authenticated(&self) -> bool { self.private }
}
impl Client {
    pub fn new(
        venue: Venue,
        environment: Environment,
        timeout: Duration,
        maximum_body: usize,
    ) -> Result<Self> {
        if timeout.is_zero() || maximum_body == 0 {
            return Err("invalid HTTP bounds".into());
        }
        // Proxy variables and a standing compliance halt refuse here, before
        // any request can resolve or connect.
        let egress = crate::network::process_egress();
        egress.preflight()?;
        Ok(Self {
            venue,
            environment,
            timeout,
            maximum_body,
            agent: ureq::Agent::new_with_config(crate::network::agent_config(timeout)),
            egress,
            trading_sends: Arc::new(std::sync::Mutex::new(TradingSendCounts::default())),
        })
    }

    /// Session management only; never submits, changes or cancels orders.
    pub fn binance_listen_key(&self, c: &Credentials, existing: Option<&str>,
        received: impl FnOnce(u16, Option<u64>, BTreeMap<String, u64>)) -> Result<String> {
        self.egress.check()?;
        let host = self.venue.rest_host();
        let url = format!("https://{host}/fapi/v1/listenKey");
        let response = if existing.is_some() {
            self.agent
                .put(&url)
                .header("X-MBX-APIKEY", &c.key)
                .send_empty()
        } else {
            self.agent
                .post(&url)
                .header("X-MBX-APIKEY", &c.key)
                .send_empty()
        };
        let mut response = response.map_err(|_| "listen-key transport failed")?;
        self.egress.observe(
            "rest",
            host,
            "/fapi/v1/listenKey",
            response.status().as_u16(),
        )?;
        let (retry, counters) = rate_headers(response.headers());
        received(response.status().as_u16(), retry, counters);
        if response.status().as_u16() != 200 {
            return Err(format!("listen-key HTTP {}", response.status().as_u16()));
        }
        let raw = response
            .body_mut()
            .with_config()
            .limit(self.maximum_body as u64)
            .read_to_vec()
            .map_err(|_| "incomplete listen-key response")?;
        let v: serde_json::Value =
            serde_json::from_slice(&raw).map_err(|_| "invalid listen-key response")?;
        let key = v["listenKey"]
            .as_str()
            .ok_or("missing listen key")?;
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("invalid listen key".into());
        }
        if existing.is_some_and(|active| active != key) {
            return Err("listen key changed during renewal".into());
        }
        Ok(key.into())
    }
    /// One public `GET /fapi/v1/time` and the local wall times (ms) at which
    /// it was sent and its response received, timed with `wall` (UTC ms).
    pub(crate) fn binance_server_time(&self) -> Result<(Response, u64, u64)> {
        let parameters = BTreeMap::new();
        let sent = system_wall_ms()?;
        let response = self.request("GET", "/fapi/v1/time", &parameters, None, sent)?;
        let received = system_wall_ms()?;
        Ok((response, sent, received))
    }
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
    pub fn trading_send_counts(&self) -> TradingSendCounts {
        *self.trading_sends.lock().unwrap_or_else(|error| error.into_inner())
    }
    pub fn query(
        &self, prepared: PreparedQuery, credentials: Option<&Credentials>, timestamp_ms: u64,
    ) -> Result<(crate::execution::WireRequest, Response)> {
        if prepared.private != credentials.is_some() {
            return Err("query authentication mismatch".into());
        }
        let wire = prepared.wire;
        let response = self.request(&wire.method, &wire.path, &wire.parameters, credentials, timestamp_ms)?;
        Ok((wire, response))
    }

    pub(crate) fn bound_query(
        &self,
        binding: &crate::execution::Binding,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(crate::execution::WireRequest, bool)> {
        binding.validate()?;
        if self.venue != binding.venue || self.environment != binding.environment {
            return Err("query transport environment mismatch".into());
        }
        let prepared = Self::prepare_query(query, &binding.contract.identity.instrument, client_id, None, None)?;
        Ok((prepared.wire, prepared.private))
    }
    pub fn prepare_query(
        query: Query,
        symbol: &str,
        client_id: Option<&str>,
        start_time_ms: Option<u64>,
        end_time_ms: Option<u64>,
    ) -> Result<PreparedQuery> {
        crate::validate_symbol(symbol)?;
        if start_time_ms.is_some() || end_time_ms.is_some() {
            if !matches!(query, Query::FundingHistory) {
                return Err("time range applies only to funding-history".into());
            }
            if start_time_ms
                .zip(end_time_ms)
                .is_some_and(|(start, end)| start > end)
            {
                return Err("funding-history startTime exceeds endTime".into());
            }
        }
        let mut params = BTreeMap::new();
        // Account restrictions (including TMV) must be read without a
        // symbol filter, even when trading a single contract.
        enum Scope { Global, Symbol }
        use Scope::{Global, Symbol};
        let (path, private, scope) = match query {
            Query::Mark => ("/fapi/v1/premiumIndex", false, Symbol),
            Query::Instruments => ("/fapi/v1/exchangeInfo", false, Global),
            Query::Book => {
                params.insert("limit".into(), crate::protocol::market::REST_DEPTH_LEVELS.to_string());
                ("/fapi/v1/depth", false, Symbol)
            }
            Query::Account => ("/fapi/v3/account", true, Global),
            Query::Positions => ("/fapi/v3/positionRisk", true, Symbol),
            Query::OpenOrders => ("/fapi/v1/openOrders", true, Symbol),
            Query::Fills => {
                params.insert("limit".into(), "1000".into());
                ("/fapi/v1/userTrades", true, Symbol)
            }
            Query::AccountConfig => ("/fapi/v1/accountConfig", true, Global),
            Query::SymbolConfig => ("/fapi/v1/symbolConfig", true, Symbol),
            Query::ServerTime => ("/fapi/v1/time", false, Global),
            Query::OpenAlgoOrders => ("/fapi/v1/openAlgoOrders", true, Symbol),
            Query::LeverageBracket => ("/fapi/v1/leverageBracket", true, Symbol),
            Query::ApiTradingStatus => ("/fapi/v1/apiTradingStatus", true, Global),
            Query::OrderRateLimit => ("/fapi/v1/rateLimit/order", true, Global),
            Query::FundingInfo => ("/fapi/v1/fundingInfo", false, Global),
            Query::FundingHistory => {
                params.insert("limit".into(), "1000".into());
                if let Some(start) = start_time_ms {
                    params.insert("startTime".into(), start.to_string());
                }
                if let Some(end) = end_time_ms {
                    params.insert("endTime".into(), end.to_string());
                }
                ("/fapi/v1/fundingRate", false, Symbol)
            }
            Query::Order => {
                params.insert("origClientOrderId".into(), client_id.ok_or("missing client order id")?.into());
                ("/fapi/v1/order", true, Symbol)
            }
        };
        if matches!(scope, Symbol) {
            params.insert("symbol".into(), symbol.into());
        }
        Ok(PreparedQuery {
            wire: crate::execution::WireRequest {
                method: "GET".into(),
                path: path.into(),
                parameters: params,
            },
            private,
        })
    }
    pub(crate) fn request(
        &self,
        method: &str,
        path: &str,
        params: &BTreeMap<String, String>,
        credentials: Option<&Credentials>,
        timestamp_ms: u64,
    ) -> Result<Response> {
        // After a compliance signal nothing leaves this process, cancels included.
        self.egress.check()?;
        let encoded = match credentials {
            Some(c) => crate::auth::signed_query(params, &c.secret, timestamp_ms)?,
            None => form(params),
        };
        let host = self.venue.rest_host();
        let url = format!(
            "https://{}{}{}{}",
            host,
            path,
            if encoded.is_empty() { "" } else { "?" },
            encoded
        );
        if !matches!(method, "GET" | "DELETE" | "POST" | "PUT") {
            return Err("unsupported HTTP method".into());
        }
        let trading_write = method != "GET" && matches!(path,
            "/fapi/v1/order" | "/fapi/v1/allOpenOrders" | "/fapi/v1/algoOpenOrders" | "/fapi/v1/countdownCancelAll");
        if trading_write {
            self.trading_sends.lock().unwrap_or_else(|error| error.into_inner()).transport_attempts += 1;
        }
        // Do not propagate HTTP library errors: they may contain signed URLs.
        // ureq uses distinct request types for methods with and without a body.
        macro_rules! request {
            ($method:ident) => {{
                let request = self.agent.$method(&url);
                match credentials {
                    Some(c) => request.header("X-MBX-APIKEY", c.key.as_str()),
                    None => request,
                }
            }};
        }
        let response = match method {
            "GET" => request!(get).call(),
            "DELETE" => request!(delete).call(),
            "POST" => request!(post).send_empty(),
            "PUT" => request!(put).send_empty(),
            _ => return Err("unsupported HTTP method".into()),
        };
        if trading_write {
            let mut counts = self.trading_sends.lock().unwrap_or_else(|error| error.into_inner());
            if response.is_ok() {
                counts.confirmed_responses += 1;
            } else {
                counts.transport_failures += 1;
            }
        }
        let mut response =
            response.map_err(|_| "REST transport failed; mutation outcome unknown")?;
        let status = response.status().as_u16();
        // 451/403 becomes an error, so a mutation stays UNKNOWN, not rejected.
        self.egress.observe("rest", host, path, status)?;
        let (retry_after_seconds, counters) = rate_headers(response.headers());
        let body = response
            .body_mut()
            .with_config()
            .limit(self.maximum_body as u64)
            .read_to_vec();
        let complete = body.is_ok();
        Ok(Response {
            complete,
            status,
            body: body.unwrap_or_default(),
            retry_after_seconds,
            counters,
            derived: None,
        })
    }
}

// HTTP upgrades and REST share the same IP cooldown. A repeated header
// must never shorten the wait that another valid value imposed.
pub(crate) fn retry_after(headers: &ureq::http::HeaderMap) -> Option<u64> {
    headers.get_all("retry-after").iter()
        .filter_map(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
        .max()
}

fn rate_headers(headers: &ureq::http::HeaderMap) -> (Option<u64>, BTreeMap<String, u64>) {
    let retry_after_seconds = retry_after(headers);
    // Repeated valid headers must not lower the debit just because a
    // smaller value happened to arrive later in the same response.
    let mut counters = BTreeMap::<String, u64>::new();
    for (name, value) in headers {
        let name = name.as_str();
        if counter_window_ms(name).is_some()
            && let Some(used) = value
                .to_str()
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
        {
            counters
                .entry(name.into())
                .and_modify(|n| *n = (*n).max(used))
                .or_insert(used);
        }
    }
    (retry_after_seconds, counters)
}


#[cfg(test)]
mod response_encoding_tests {
    use super::Response;

    #[test]
    fn repeated_retry_after_never_shortens_the_upgrade_or_rest_cooldown() {
        use crate::network::{ConnectError, reconnect_delay};
        use std::time::Duration;
        let mut headers = ureq::http::HeaderMap::new();
        for value in ["1", "bad", "17", "2"] {
            headers.append("retry-after", value.parse().unwrap());
        }
        let (delay, _) = super::rate_headers(&headers);
        assert_eq!(delay, Some(17));
        let limit = ConnectError::from_handshake_status(429, super::retry_after(&headers));
        assert_eq!(reconnect_delay(Some(&limit), 0), Some(Duration::from_secs(17)));
        let ban = ConnectError::from_handshake_status(418, delay);
        assert!(reconnect_delay(Some(&ban), 0).is_none());
    }

    #[test]
    fn reconciliation_cache_is_shared_and_never_journaled() {
        use std::borrow::Cow;
        let mut response = Response {
            complete: true, status: 200, body: br#"[{"orderId":123}]"#.to_vec(),
            retry_after_seconds: None, counters: Default::default(), derived: None,
        };
        let envelope = serde_json::to_vec(&response).unwrap();
        response.derive(None);
        assert!(matches!(response.clone().json("bad"), Ok(Cow::Borrowed(_))));
        assert_eq!(serde_json::to_vec(&response).unwrap(), envelope);
        let restored: Response = serde_json::from_slice(&envelope).unwrap();
        assert_eq!(response.json("bad").unwrap(), restored.json("bad").unwrap());
        assert!(matches!(restored.json("bad"), Ok(Cow::Owned(_))));
        response.body = b"[".to_vec();
        response.derive(None);
        assert!(!response.usage().0);
        assert!(response.json("bad").is_err());
    }

    #[test]
    fn reject_noncanonical_text_bytes_and_preserve_binary_evidence() {
        let mut record = serde_json::json!({
            "complete": true, "status": 200, "body": [123, 125],
            "retry_after_seconds": null, "counters": {}
        });
        assert!(serde_json::from_value::<Response>(record.clone()).is_err());
        for body in [serde_json::json!("{}"), serde_json::json!([255, 0])] {
            record["body"] = body;
            let response: Response = serde_json::from_value(record.clone()).unwrap();
            assert_eq!(serde_json::to_value(response).unwrap(), record);
        }
    }
}
