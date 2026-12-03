//! Bounded HTTPS requests, fixed destinations, no redirects or mutation retries.
use crate::{
    Environment, Result, Venue,
    auth::{Credentials, form},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    #[serde(default)]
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
    #[serde(default)]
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
    /// Complete, 2xx, and a JSON body that is not an error object.
    pub accepted: bool,
    pub throttle: Option<Throttle>,
    /// Of a `/fapi/v1/exchangeInfo` reply read for a binding.
    pub rules: Option<crate::instrument::OfficialRules>,
}
mod body_bytes {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(body: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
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
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        Ok(match Body::deserialize(deserializer)? {
            Body::Text(text) => text.into_bytes(),
            Body::Bytes(bytes) => bytes,
        })
    }
}
/// A rate-limited response (`Response::throttle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Throttle {
    pub retry_after_ms: Option<u64>,
    pub ban: bool,
}
/// Binance error codes that mean a request rate limit was hit, whatever the
/// HTTP status: -1003 TOO_MANY_REQUESTS (also "IP banned until"), -1015
/// TOO_MANY_ORDERS. <https://developers.binance.com/docs/derivatives/usds-margined-futures/error-code>
const BINANCE_RATE_LIMIT_CODES: &[i64] = &[-1003, -1015];
impl Response {
    /// Whether this response says a venue request limit was hit: HTTP 429
    /// (limit) or 418 (IP ban after ignoring 429s), or a Binance rate-limit
    /// error code. Every request path then applies one cooldown before anything
    /// else may be sent.
    fn rate_limited(&self, parsed: Option<&serde_json::Value>) -> bool {
        matches!(self.status, 418 | 429)
            || parsed.is_some_and(|v| {
                v["code"]
                    .as_i64()
                    .is_some_and(|code| BINANCE_RATE_LIMIT_CODES.contains(&code))
            })
    }
    fn throttle_of(&self, parsed: Option<&serde_json::Value>) -> Option<Throttle> {
        self.rate_limited(parsed).then(|| Throttle {
            retry_after_ms: self.retry_after_seconds.map(|s| s.saturating_mul(1000)),
            ban: self.status == 418,
        })
    }
    /// What a rate-limited response asks for: its `Retry-After` in ms, and
    /// whether it is an IP ban (HTTP 418). The cooldown itself is the
    /// kernel's (`Event::RequestThrottled`, `request_budget::ThrottlePolicy`).
    pub fn throttle(&self) -> Option<Throttle> {
        match &self.derived {
            Some(derived) => derived.throttle,
            None => self.throttle_of(serde_json::from_slice(&self.body).ok().as_ref()),
        }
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
        let derived = Derived {
            body_sha256: crate::hash(&self.body),
            accepted: self.complete
                && (200..300).contains(&self.status)
                && parsed
                    .as_ref()
                    .is_ok_and(|v| v["result"] != "error" && v.get("error").is_none()),
            throttle: self.throttle_of(parsed.as_ref().ok()),
            rules: rules.map(|binding| crate::instrument::official_rules(binding, &parsed)),
        };
        self.derived = Some(Arc::new(derived));
    }
}
/// `recvWindow` sent with every signed Binance request: the documented
/// default, and the largest value the documentation recommends. The server
/// processes a request only if `timestamp < serverTime + 1000` and
/// `serverTime - timestamp <= recvWindow` (general-info, timing security).
pub const BINANCE_RECV_WINDOW_MS: u64 = 5000;
/// How far ahead of the server a Binance timestamp may be.
pub const BINANCE_AHEAD_MS: i64 = 1000;
/// The local wall clock, UTC ms.
pub(crate) fn system_wall_ms() -> Result<u64> {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "invalid UTC clock")?
            .as_millis(),
    )
    .map_err(|_| "UTC clock overflow".into())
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
/// Whether a measured offset interval is inside the clock bound the request
/// budget assumes (`server_uncertainty_ms`) and leaves signed requests
/// acceptable: our timestamp must not be `BINANCE_AHEAD_MS` ahead of the
/// server, nor further behind than `recvWindow`.
pub fn check_binance_clock(offset: (i64, i64), server_uncertainty_ms: u64) -> Result<()> {
    let bound = i64::try_from(server_uncertainty_ms).map_err(|_| "uncertainty overflow")?;
    let (lower, upper) = offset;
    if lower > upper {
        return Err("inverted server clock offset interval".into());
    }
    if lower < -bound || upper > bound {
        return Err(format!(
            "server clock offset {lower}..{upper} ms exceeds server_uncertainty_ms {bound}"
        ));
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
/// Whether a measured offset interval lies wholly outside the clock bound
/// `check_binance_clock` requires: every offset it admits is out of bounds.
pub fn binance_clock_outside(offset: (i64, i64), server_uncertainty_ms: u64) -> Result<bool> {
    let bound = i64::try_from(server_uncertainty_ms).map_err(|_| "uncertainty overflow")?;
    let (lower, upper) = offset;
    if lower > upper {
        return Err("inverted server clock offset interval".into());
    }
    Ok(lower > bound || upper < -bound)
}
/// What a deadman receipt needs on top of one network round trip before the
/// kernel sees it: the durable attempt record, the worker thread handing the
/// response back, and the service loop polling it between ingress batches.
pub const DELIVERY_SCHEDULING_MARGIN_MS: u64 = 100;
/// Whether `core.safety_policy.delivery_budget_ms` can confirm a deadman
/// receipt over a link whose measured round trip is `round_trip_ms` (the
/// startup clock query, connection set-up included): the budget must cover
/// one round trip plus `DELIVERY_SCHEDULING_MARGIN_MS`. A smaller budget
/// can never confirm a renewal, so the service would never arm; it is
/// refused with a suggestion of twice the round trip plus the margin, which
/// leaves room for jitter.
pub fn check_delivery_budget(delivery_budget_ms: u64, round_trip_ms: u64) -> Result<()> {
    let minimum = round_trip_ms.saturating_add(DELIVERY_SCHEDULING_MARGIN_MS);
    if delivery_budget_ms < minimum {
        let suggested = round_trip_ms
            .saturating_mul(2)
            .saturating_add(DELIVERY_SCHEDULING_MARGIN_MS)
            .div_ceil(50)
            .saturating_mul(50);
        return Err(format!(
            "core.safety_policy.delivery_budget_ms ({delivery_budget_ms}) is below the measured \
             round trip to the venue ({round_trip_ms} ms) plus {DELIVERY_SCHEDULING_MARGIN_MS} ms \
             scheduling margin ({minimum} ms): no deadman receipt could be confirmed in time. \
             Suggested: delivery_budget_ms = {suggested} (2 x round trip + margin), with \
             renewal_interval_ms + 2 x max(renewal_interval_ms, delivery_budget_ms) + \
             delivery_budget_ms <= countdown_ms"
        ));
    }
    Ok(())
}
/// Window length of a Binance counter header suffix such as `1m` or `10s`.
pub fn counter_window_ms(header: &str) -> Option<u64> {
    let suffix = header
        .strip_prefix("x-mbx-used-weight-")
        .or_else(|| header.strip_prefix("x-mbx-order-count-"))?;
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
    /// Binance `GET /fapi/v1/commissionRate`: the account's actual rates.
    Commission,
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
/// How a `Client` reaches its venue: the HTTP agent (name resolution and
/// TLS trust roots) and the sticky egress state it reports statuses to.
///
/// `Transport::production` uses public DNS, the webpki roots, no proxy, and
/// the process-wide egress state. The
/// request host is never part of it; it is always the venue's own
/// (`Venue::rest_host`).
pub(crate) struct Transport {
    agent: ureq::Agent,
    egress: Arc<crate::network::Egress>,
}
impl Transport {
    pub(crate) fn production(timeout: Duration) -> Self {
        Self {
            agent: ureq::Agent::new_with_config(crate::network::agent_config(timeout)),
            egress: crate::network::process_egress(),
        }
    }
}
impl Client {
    pub fn new(
        venue: Venue,
        environment: Environment,
        timeout: Duration,
        maximum_body: usize,
    ) -> Result<Self> {
        Self::with_transport(
            venue,
            environment,
            Transport::production(timeout),
            timeout,
            maximum_body,
        )
    }
    /// `new` over a given transport. Requests still go to
    /// `venue.rest_host()`; only resolution and trust roots come
    /// from `transport`.
    pub(crate) fn with_transport(
        venue: Venue,
        environment: Environment,
        transport: Transport,
        timeout: Duration,
        maximum_body: usize,
    ) -> Result<Self> {
        if timeout.is_zero() || maximum_body == 0 {
            return Err("invalid HTTP bounds".into());
        }
        // Proxy variables and a standing compliance halt refuse here, before
        // any request can resolve or connect.
        transport.egress.preflight()?;
        Ok(Self {
            venue,
            environment,
            timeout,
            maximum_body,
            agent: transport.agent,
            egress: transport.egress,
            trading_sends: Arc::new(std::sync::Mutex::new(TradingSendCounts::default())),
        })
    }

    /// Session management only; never submits, changes or cancels orders.
    pub fn binance_listen_key(&self, c: &Credentials, existing: Option<&str>) -> Result<String> {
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
            .or(existing)
            .ok_or("missing listen key")?;
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("invalid listen key".into());
        }
        Ok(key.into())
    }
    /// One public `GET /fapi/v1/time`, timed with the local wall clock.
    /// Returns the bounds on `server - local` offset (`binance_clock_offset`).
    pub fn binance_clock_offset(&self) -> Result<(i64, i64)> {
        self.binance_clock_offset_with(&system_wall_ms)
    }
    /// `binance_clock_offset`, timed with `wall` (UTC ms).
    pub(crate) fn binance_clock_offset_with(
        &self,
        wall: &dyn Fn() -> Result<u64>,
    ) -> Result<(i64, i64)> {
        let (response, sent, received) = self.binance_server_time_with(wall)?;
        if response.status != 200 || !response.complete {
            return Err(format!("server time HTTP {}", response.status));
        }
        binance_clock_offset(sent, received, &response.body)
    }
    /// One public `GET /fapi/v1/time` and the local wall times (ms) at which
    /// it was sent and its response received.
    pub fn binance_server_time(&self) -> Result<(Response, u64, u64)> {
        self.binance_server_time_with(&system_wall_ms)
    }
    /// `binance_server_time`, timed with `wall` (UTC ms).
    pub(crate) fn binance_server_time_with(
        &self,
        wall: &dyn Fn() -> Result<u64>,
    ) -> Result<(Response, u64, u64)> {
        let parameters = BTreeMap::new();
        let sent = wall()?;
        let response = self.request("GET", "/fapi/v1/time", &parameters, None, sent)?;
        let received = wall()?;
        Ok((response, sent, received))
    }
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
    pub fn trading_send_counts(&self) -> TradingSendCounts {
        *self.trading_sends.lock().unwrap_or_else(|error| error.into_inner())
    }
    pub fn query(
        &self,
        query: Query,
        symbol: &str,
        credentials: Option<&Credentials>,
        timestamp_ms: u64,
        client_id: Option<&str>,
    ) -> Result<Response> {
        self.query_with_time_range(
            query,
            symbol,
            credentials,
            timestamp_ms,
            client_id,
            None,
            None,
        )
    }
    pub fn query_with_time_range(
        &self,
        query: Query,
        symbol: &str,
        credentials: Option<&Credentials>,
        timestamp_ms: u64,
        client_id: Option<&str>,
        start_time_ms: Option<u64>,
        end_time_ms: Option<u64>,
    ) -> Result<Response> {
        let (wire, private) =
            self.query_wire_with_time_range(query, symbol, client_id, start_time_ms, end_time_ms)?;
        let credentials = if private {
            Some(credentials.ok_or("private query requires credentials")?)
        } else {
            None
        };
        self.request(
            &wire.method,
            &wire.path,
            &wire.parameters,
            credentials,
            timestamp_ms,
        )
    }
    pub fn query_wire(
        &self,
        query: Query,
        symbol: &str,
        client_id: Option<&str>,
    ) -> Result<(crate::execution::WireRequest, bool)> {
        self.query_wire_with_time_range(query, symbol, client_id, None, None)
    }
    pub fn query_wire_with_time_range(
        &self,
        query: Query,
        symbol: &str,
        client_id: Option<&str>,
        start_time_ms: Option<u64>,
        end_time_ms: Option<u64>,
    ) -> Result<(crate::execution::WireRequest, bool)> {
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
        let (method, path, private) = match query {
            Query::Mark => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/premiumIndex", false)
            }
            Query::Instruments => ("GET", "/fapi/v1/exchangeInfo", false),
            Query::Book => {
                params.insert("symbol".into(), symbol.into());
                params.insert("limit".into(), "1000".into());
                ("GET", "/fapi/v1/depth", false)
            }
            Query::Account => ("GET", "/fapi/v3/account", true),
            Query::Positions => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v3/positionRisk", true)
            }
            Query::OpenOrders => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/openOrders", true)
            }
            Query::Fills => {
                params.insert("symbol".into(), symbol.into());
                params.insert("limit".into(), "1000".into());
                ("GET", "/fapi/v1/userTrades", true)
            }
            Query::AccountConfig => ("GET", "/fapi/v1/accountConfig", true),
            Query::SymbolConfig => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/symbolConfig", true)
            }
            Query::Commission => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/commissionRate", true)
            }
            Query::ServerTime => ("GET", "/fapi/v1/time", false),
            Query::OpenAlgoOrders => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/openAlgoOrders", true)
            }
            Query::LeverageBracket => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/leverageBracket", true)
            }
            // Omit symbol so Binance returns symbol-level indicators and
            // ACCOUNT-wide indicators such as TMV in one response.
            Query::ApiTradingStatus => ("GET", "/fapi/v1/apiTradingStatus", true),
            Query::OrderRateLimit => ("GET", "/fapi/v1/rateLimit/order", true),
            Query::FundingInfo => ("GET", "/fapi/v1/fundingInfo", false),
            Query::FundingHistory => {
                params.insert("symbol".into(), symbol.into());
                params.insert("limit".into(), "1000".into());
                if let Some(start) = start_time_ms {
                    params.insert("startTime".into(), start.to_string());
                }
                if let Some(end) = end_time_ms {
                    params.insert("endTime".into(), end.to_string());
                }
                ("GET", "/fapi/v1/fundingRate", false)
            }
            Query::Order => {
                params.insert("symbol".into(), symbol.into());
                params.insert(
                    "origClientOrderId".into(),
                    client_id.ok_or("missing client order id")?.into(),
                );
                ("GET", "/fapi/v1/order", true)
            }
        };
        Ok((
            crate::execution::WireRequest {
                method: method.into(),
                path: path.into(),
                parameters: params,
            },
            private,
        ))
    }
    /// The exact query string a request sends and its authentication
    /// headers. Every parameter travels in the URL query (the body is empty)
    /// and the signature is computed over this same encoded string: Binance
    /// appends `timestamp`, `recvWindow` and finally `signature`
    /// (general-info, SIGNED endpoints). The endpoint specifications declare
    /// every parameter `in: query` and define no request body.
    pub(crate) fn signed_parts(
        &self,
        _path: &str,
        params: &BTreeMap<String, String>,
        credentials: Option<&Credentials>,
        timestamp_ms: u64,
    ) -> Result<(String, Vec<(&'static str, String)>)> {
        let mut headers = Vec::new();
        let Some(c) = credentials else {
            return Ok((form(params), headers));
        };
        let encoded = {
            let mut params = params.clone();
            params.insert("timestamp".into(), timestamp_ms.to_string());
            params.insert("recvWindow".into(), BINANCE_RECV_WINDOW_MS.to_string());
            headers.push(("X-MBX-APIKEY", c.key.clone()));
            crate::protocol::signed_query(&params, &c.secret)?
        };
        Ok((encoded, headers))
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
        let (encoded, headers) = self.signed_parts(path, params, credentials, timestamp_ms)?;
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
        let response = match method {
            "GET" => {
                let mut r = self.agent.get(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.call()
            }
            "DELETE" => {
                let mut r = self.agent.delete(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.call()
            }
            "POST" => {
                let mut r = self.agent.post(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.send_empty()
            }
            "PUT" => {
                let mut r = self.agent.put(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.send_empty()
            }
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
        let retry_after_seconds = response
            .headers()
            .get_all("retry-after")
            .iter()
            .filter_map(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
            .max();
        // Repeated valid headers must not lower the debit just because a
        // smaller value happened to arrive later in the same response.
        let mut counters = BTreeMap::<String, u64>::new();
        for (name, value) in response.headers() {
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

#[cfg(test)]
mod tests {
    use super::{Client, Query};
    use crate::{Environment, Venue};
    use std::time::Duration;

    fn client() -> Client {
        Client::new(
            Venue::Binance,
            Environment::Live,
            Duration::from_secs(1),
            1024,
        )
        .unwrap()
    }

    #[test]
    fn binance_account_and_funding_queries_use_documented_routes_and_parameters() {
        let client = client();
        let (status, status_private) = client
            .query_wire(Query::ApiTradingStatus, "BTCUSDC", None)
            .unwrap();
        assert_eq!(status.path, "/fapi/v1/apiTradingStatus");
        assert!(status_private);
        assert!(status.parameters.is_empty());

        let (limits, limits_private) = client
            .query_wire(Query::OrderRateLimit, "BTCUSDC", None)
            .unwrap();
        assert_eq!(limits.path, "/fapi/v1/rateLimit/order");
        assert!(limits_private);
        assert!(limits.parameters.is_empty());

        let (funding_info, info_private) = client
            .query_wire(Query::FundingInfo, "BTCUSDC", None)
            .unwrap();
        assert_eq!(funding_info.path, "/fapi/v1/fundingInfo");
        assert!(!info_private);
        assert!(funding_info.parameters.is_empty());

        let (history, history_private) = client
            .query_wire_with_time_range(
                Query::FundingHistory,
                "BTCUSDC",
                None,
                Some(1_000),
                Some(2_000),
            )
            .unwrap();
        assert_eq!(history.path, "/fapi/v1/fundingRate");
        assert!(!history_private);
        assert_eq!(
            history.parameters.get("limit").map(String::as_str),
            Some("1000")
        );
        assert_eq!(
            history.parameters.get("startTime").map(String::as_str),
            Some("1000")
        );
        assert_eq!(
            history.parameters.get("endTime").map(String::as_str),
            Some("2000")
        );
    }

    #[test]
    fn funding_history_rejects_invalid_or_unrelated_time_ranges() {
        let client = client();
        assert!(
            client
                .query_wire_with_time_range(
                    Query::FundingHistory,
                    "BTCUSDC",
                    None,
                    Some(2),
                    Some(1)
                )
                .is_err()
        );
        assert!(
            client
                .query_wire_with_time_range(Query::Account, "BTCUSDC", None, Some(1), None)
                .is_err()
        );
    }
}
