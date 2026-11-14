//! Bounded HTTPS requests, fixed destinations, no redirects or mutation retries.
use crate::{
    Environment, Result, Venue,
    auth::{Credentials, form, kraken_signature},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    #[serde(default)]
    pub continuation_token: Option<String>,
    pub complete: bool,
    pub status: u16,
    pub body: Vec<u8>,
    pub retry_after_seconds: Option<u64>,
    /// Venue usage counters reported on this response, by lower-case header
    /// name: Binance `x-mbx-used-weight-<n><unit>` (IP request weight, on
    /// every response) and `x-mbx-order-count-<n><unit>` (account order
    /// count, on order responses; not guaranteed on rejected ones).
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/general-info>
    #[serde(default)]
    pub counters: BTreeMap<String, u64>,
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
    /// (limit) or 418 (IP ban after ignoring 429s), Kraken `apiLimitExceeded`,
    /// or a Binance rate-limit error code. Every request path then applies
    /// one cooldown before anything else may be sent.
    pub fn rate_limited(&self) -> bool {
        if matches!(self.status, 418 | 429) {
            return true;
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&self.body) else {
            return false;
        };
        v["error"] == "apiLimitExceeded"
            || v["code"]
                .as_i64()
                .is_some_and(|code| BINANCE_RATE_LIMIT_CODES.contains(&code))
    }
    /// What a rate-limited response asks for: its `Retry-After` in ms, and
    /// whether it is an IP ban (HTTP 418). The cooldown itself is the
    /// kernel's (`Event::RequestThrottled`, `request_budget::ThrottlePolicy`).
    pub fn throttle(&self) -> Option<Throttle> {
        self.rate_limited().then(|| Throttle {
            retry_after_ms: self.retry_after_seconds.map(|s| s.saturating_mul(1000)),
            ban: self.status == 418,
        })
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
    /// Binance `GET /sapi/v1/account/apiRestrictions` (spot host, signed):
    /// the key's permissions, read by the startup account check only.
    ApiRestrictions,
}
/// The one path served by the spot SAPI host that this service may call.
pub const BINANCE_API_RESTRICTIONS: &str = "/sapi/v1/account/apiRestrictions";
/// The host a REST request goes to: the venue's own host, except the one
/// allowed spot SAPI read. Binance requests must be USDⓈ-M (`/fapi/`) or
/// exactly a live signed `GET` of [`BINANCE_API_RESTRICTIONS`] (on
/// `api.binance.com`; the demo has no SAPI); every other SAPI path, method
/// or environment is refused before anything resolves or connects.
pub fn rest_destination(
    venue: Venue,
    environment: Environment,
    method: &str,
    path: &str,
) -> Result<&'static str> {
    if venue != Venue::Binance || path.starts_with("/fapi/") {
        return Ok(venue.rest_host(environment));
    }
    if path == BINANCE_API_RESTRICTIONS && method == "GET" && environment == Environment::Live {
        return Ok("api.binance.com");
    }
    Err(format!(
        "egress allowlist refuses Binance {method} {path} ({environment:?}): only /fapi/ and a live GET {BINANCE_API_RESTRICTIONS}"
    ))
}
#[derive(Clone)]
pub struct Client {
    pub venue: Venue,
    pub environment: Environment,
    timeout: Duration,
    maximum_body: usize,
    agent: ureq::Agent,
    egress: Arc<crate::network::Egress>,
}
/// How a `Client` reaches its venue: the HTTP agent (name resolution and
/// TLS trust roots) and the sticky egress state it reports statuses to.
///
/// Outside tests `Transport::production` is the only constructor: public
/// DNS, the webpki roots, no proxy, the process-wide egress state. The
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
    /// An agent and egress state built by a test (a loopback venue double
    /// with a resolver and trust root of its own). Test builds only.
    #[cfg(test)]
    pub(crate) fn injected(agent: ureq::Agent, egress: Arc<crate::network::Egress>) -> Self {
        Self { agent, egress }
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
    /// `venue.rest_host(environment)`; only resolution and trust roots come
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
        })
    }
    /// Session management only; never submits, changes or cancels orders.
    pub fn binance_listen_key(&self, c: &Credentials, existing: Option<&str>) -> Result<String> {
        if self.venue != Venue::Binance {
            return Err("wrong listen-key venue".into());
        }
        self.egress.check()?;
        let host = self.venue.rest_host(self.environment);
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
        if self.venue != Venue::Binance {
            return Err("server time query is Binance only".into());
        }
        let (wire, _) = self.query_wire(Query::ServerTime, "BTCUSDC", None)?;
        let sent = wall()?;
        let response = self.request(&wire.method, &wire.path, &wire.parameters, None, sent)?;
        let received = wall()?;
        Ok((response, sent, received))
    }
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
    pub fn query(
        &self,
        query: Query,
        symbol: &str,
        credentials: Option<&Credentials>,
        timestamp_ms: u64,
        client_id: Option<&str>,
    ) -> Result<Response> {
        let (wire, private) = self.query_wire(query, symbol, client_id)?;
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
        crate::validate_symbol(symbol)?;
        let mut params = BTreeMap::new();
        let (method, path, private) = match (self.venue, query) {
            (Venue::Kraken, Query::Mark) => ("GET", "/derivatives/api/v3/tickers", false),
            (Venue::Binance, Query::Mark) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/premiumIndex", false)
            }
            (Venue::Kraken, Query::Instruments) => {
                ("GET", "/derivatives/api/v3/instruments", false)
            }
            (Venue::Kraken, Query::Book) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/derivatives/api/v3/orderbook", false)
            }
            (Venue::Kraken, Query::Account) => ("GET", "/derivatives/api/v3/accounts", true),
            (Venue::Kraken, Query::Positions) => ("GET", "/derivatives/api/v3/openpositions", true),
            (Venue::Kraken, Query::OpenOrders) => ("GET", "/derivatives/api/v3/openorders", true),
            (Venue::Kraken, Query::Fills) => ("GET", "/derivatives/api/v3/fills", true),
            (Venue::Kraken, Query::Order) => {
                // `cliOrdIds` is a query parameter of type array of string
                // with no `style`/`explode`, so OpenAPI 3.1's defaults apply
                // (`form`, exploded: one `cliOrdIds=<id>` pair per element).
                // For one id the non-exploded form gives the same pair. Not
                // verified against the live venue.
                params.insert(
                    "cliOrdIds".into(),
                    client_id.ok_or("missing client order id")?.to_owned(),
                );
                ("POST", "/derivatives/api/v3/orders/status", true)
            }
            (Venue::Binance, Query::Instruments) => ("GET", "/fapi/v1/exchangeInfo", false),
            (Venue::Binance, Query::Book) => {
                params.insert("symbol".into(), symbol.into());
                params.insert("limit".into(), "1000".into());
                ("GET", "/fapi/v1/depth", false)
            }
            (Venue::Binance, Query::Account) => ("GET", "/fapi/v3/account", true),
            (Venue::Binance, Query::Positions) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v3/positionRisk", true)
            }
            (Venue::Binance, Query::OpenOrders) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/openOrders", true)
            }
            (Venue::Binance, Query::Fills) => {
                params.insert("symbol".into(), symbol.into());
                params.insert("limit".into(), "1000".into());
                ("GET", "/fapi/v1/userTrades", true)
            }
            (Venue::Binance, Query::AccountConfig) => ("GET", "/fapi/v1/accountConfig", true),
            (Venue::Binance, Query::SymbolConfig) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/symbolConfig", true)
            }
            (Venue::Binance, Query::Commission) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/commissionRate", true)
            }
            (Venue::Binance, Query::ServerTime) => ("GET", "/fapi/v1/time", false),
            (Venue::Binance, Query::ApiRestrictions) => ("GET", BINANCE_API_RESTRICTIONS, true),
            (
                Venue::Kraken,
                Query::AccountConfig
                | Query::SymbolConfig
                | Query::Commission
                | Query::ServerTime
                | Query::ApiRestrictions,
            ) => return Err("query not supported by this venue".into()),
            (Venue::Binance, Query::Order) => {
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
    /// (general-info, SIGNED endpoints); Kraken signs it as `postData` with
    /// an empty nonce and the path without `/derivatives` (futures-rest
    /// guide, Authentication).
    ///
    /// Kraken state-changing POSTs: the two official sources disagree on
    /// where the parameters go, and we keep them in the query. The endpoint
    /// specifications (send-order, edit-order, cancel-order, get-order-status,
    /// dead man's switch; read 2026-11-12) declare every parameter
    /// `in: query` and define no request body. The futures-rest guide, "Calls
    /// and Returns", says state-changing calls go as POST or PUT "with request
    /// parameters submitted in the request body". Kraken's own clients on
    /// GitHub (krakenfx/kraken-cli `futures/mod.rs`, krakenfx/api-go
    /// `pkg/derivatives/rest.go`) send a POST's parameters as an
    /// `application/x-www-form-urlencoded` body and sign that body. Which
    /// placements the live venue accepts is unverified; only a demo or live
    /// account can settle it.
    pub(crate) fn signed_parts(
        &self,
        path: &str,
        params: &BTreeMap<String, String>,
        credentials: Option<&Credentials>,
        timestamp_ms: u64,
    ) -> Result<(String, Vec<(&'static str, String)>)> {
        let mut headers = Vec::new();
        let Some(c) = credentials else {
            return Ok((form(params), headers));
        };
        let encoded = if self.venue == Venue::Binance {
            let mut params = params.clone();
            params.insert("timestamp".into(), timestamp_ms.to_string());
            params.insert("recvWindow".into(), BINANCE_RECV_WINDOW_MS.to_string());
            headers.push(("X-MBX-APIKEY", c.key.clone()));
            binance_protocol::signed_query(&params, &c.secret)?
        } else {
            let encoded = form(params);
            headers.push(("APIKey", c.key.clone()));
            headers.push((
                "Authent",
                kraken_signature(
                    &c.secret,
                    &encoded,
                    "",
                    path.strip_prefix("/derivatives").unwrap_or(path),
                )?,
            ));
            encoded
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
        let host = rest_destination(self.venue, self.environment, method, path)?;
        let (encoded, headers) = self.signed_parts(path, params, credentials, timestamp_ms)?;
        let url = format!(
            "https://{}{}{}{}",
            host,
            path,
            if encoded.is_empty() { "" } else { "?" },
            encoded
        );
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
        let mut response =
            response.map_err(|_| "REST transport failed; mutation outcome unknown")?;
        let status = response.status().as_u16();
        // 451/403 becomes an error, so a mutation stays UNKNOWN, not rejected.
        self.egress.observe("rest", host, path, status)?;
        let continuation_token = response
            .headers()
            .get("next-continuation-token")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let retry_after_seconds = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok());
        let counters = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                let name = name.as_str().to_ascii_lowercase();
                counter_window_ms(&name)?;
                Some((name, value.to_str().ok()?.trim().parse::<u64>().ok()?))
            })
            .collect();
        let body = response
            .body_mut()
            .with_config()
            .limit(self.maximum_body as u64)
            .read_to_vec();
        let complete = body.is_ok();
        Ok(Response {
            continuation_token,
            complete,
            status,
            body: body.unwrap_or_default(),
            retry_after_seconds,
            counters,
        })
    }
}

#[cfg(test)]
mod egress_tests {
    //! Loopback HTTPS standing in for a venue edge. The fixed production host
    //! name is kept; only resolution and the trust root are local.
    use super::*;
    use crate::network::{Egress, HALT_FILE, HaltSignal};
    use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer};
    use std::{
        io::{Read, Write},
        net::{SocketAddr, TcpListener},
        sync::atomic::{AtomicUsize, Ordering},
    };

    #[derive(Debug)]
    struct Loopback(SocketAddr);
    impl ureq::unversioned::resolver::Resolver for Loopback {
        fn resolve(
            &self,
            _: &ureq::http::Uri,
            _: &ureq::config::Config,
            _: ureq::unversioned::transport::NextTimeout,
        ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error>
        {
            let mut addresses = self.empty();
            addresses.push(self.0);
            Ok(addresses)
        }
    }

    pub(super) struct Edge {
        pub(super) client: Client,
        egress: Arc<Egress>,
        pub(super) requests: Arc<AtomicUsize>,
        pub(super) seen: Arc<std::sync::Mutex<Vec<String>>>,
        state: tempfile::TempDir,
    }
    /// Every request is answered with `status`; request heads are recorded.
    pub(super) fn edge(venue: Venue, status: u16, extra_header: &'static str) -> Edge {
        let host = venue.rest_host(Environment::Demo);
        let keys = rcgen::generate_simple_self_signed(vec![host.into()]).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server = Arc::new(
            ServerConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![keys.cert.der().clone()],
                    PrivatePkcs8KeyDer::from(keys.signing_key.serialize_der()).into(),
                )
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (count, heads) = (requests.clone(), seen.clone());
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(socket) = socket else { break };
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut stream =
                    StreamOwned::new(ServerConnection::new(server.clone()).unwrap(), socket);
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => break,
                    }
                }
                if head.is_empty() {
                    continue;
                }
                count.fetch_add(1, Ordering::SeqCst);
                heads
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).into_owned());
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status} Edge\r\n{extra_header}content-length: 2\r\nconnection: close\r\n\r\n{{}}"
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
                stream.conn.send_close_notify();
                let _ = stream.flush();
            }
        });
        let timeout = Duration::from_secs(5);
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .max_redirects(0)
            .http_status_as_error(false)
            .proxy(None)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .unversioned_rustls_crypto_provider(provider)
                    .root_certs(ureq::tls::RootCerts::from([
                        ureq::tls::Certificate::from_der(keys.cert.der()).to_owned(),
                    ]))
                    .build(),
            )
            .build();
        let state = tempfile::tempdir().unwrap();
        let egress = Arc::new(Egress::new());
        egress.arm(state.path()).unwrap();
        Edge {
            client: Client::with_transport(
                venue,
                Environment::Demo,
                Transport::injected(
                    ureq::Agent::with_parts(
                        config,
                        ureq::unversioned::transport::DefaultConnector::default(),
                        Loopback(address),
                    ),
                    egress.clone(),
                ),
                timeout,
                4096,
            )
            .unwrap(),
            egress,
            requests,
            seen,
            state,
        }
    }
    fn credentials() -> Credentials {
        Credentials::new("test-key".into(), b"test-secret".to_vec()).unwrap()
    }

    // The egress allowlist admits exactly one SAPI read: a live signed GET
    // of the key's restrictions. Every other SAPI path, method or
    // environment is refused before anything resolves or connects.
    #[test]
    fn the_egress_allowlist_admits_only_the_api_restrictions_read() {
        use Environment::{Demo, Live};
        assert_eq!(
            rest_destination(Venue::Binance, Live, "GET", BINANCE_API_RESTRICTIONS).unwrap(),
            "api.binance.com"
        );
        let edge = edge(Venue::Binance, 200, "");
        let (wire, signed) = edge
            .client
            .query_wire(Query::ApiRestrictions, "BTCUSDC", None)
            .unwrap();
        assert!(signed);
        assert_eq!(
            (wire.method.as_str(), wire.path.as_str()),
            ("GET", BINANCE_API_RESTRICTIONS)
        );
        assert!(wire.parameters.is_empty());
        for (env, method, path) in [
            (Demo, "GET", BINANCE_API_RESTRICTIONS),
            (Live, "POST", BINANCE_API_RESTRICTIONS),
            (Live, "DELETE", BINANCE_API_RESTRICTIONS),
            (Live, "GET", "/sapi/v1/account/apiRestrictions/"),
            (Live, "GET", "/sapi/v1/account/apiRestrictionsX"),
            (
                Live,
                "GET",
                "/sapi/v1/account/apiRestrictions/../../capital/withdraw/apply",
            ),
            (Live, "POST", "/sapi/v1/capital/withdraw/apply"),
            (Live, "POST", "/sapi/v1/asset/transfer"),
            (Live, "POST", "/sapi/v1/futures/transfer"),
            (Live, "GET", "/sapi/v1/capital/config/getall"),
            (Live, "GET", "/sapi/v1/account/status"),
            (Live, "GET", "/sapi/v2/account/apiRestrictions"),
            (Live, "GET", "/api/v3/account"),
            (Live, "POST", "/api/v3/order"),
            (Live, "GET", "/dapi/v1/account"),
            (Live, "GET", "/papi/v1/account"),
        ] {
            assert!(
                rest_destination(Venue::Binance, env, method, path).is_err(),
                "{env:?} {method} {path}"
            );
        }
        // USDⓈ-M and Kraken keep their own hosts.
        assert_eq!(
            rest_destination(Venue::Binance, Live, "POST", "/fapi/v1/order").unwrap(),
            "fapi.binance.com"
        );
        assert_eq!(
            rest_destination(Venue::Kraken, Demo, "GET", "/derivatives/api/v3/accounts").unwrap(),
            "demo-futures.kraken.com"
        );
        // Through the client: a refused SAPI request never reaches the edge.
        let credentials = credentials();
        for (method, path) in [
            ("GET", BINANCE_API_RESTRICTIONS),
            ("POST", "/sapi/v1/capital/withdraw/apply"),
            ("GET", "/api/v3/account"),
        ] {
            let error = edge
                .client
                .request(method, path, &BTreeMap::new(), Some(&credentials), 0)
                .unwrap_err();
            assert!(error.starts_with("egress allowlist refuses"), "{error}");
        }
        assert_eq!(edge.requests.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn rest_451_and_403_halt_persist_and_stop_all_further_requests() {
        for status in [451u16, 403] {
            let edge = edge(Venue::Kraken, status, "");
            let error = edge
                .client
                .query(Query::Instruments, "PF_XBTUSD", None, 0, None)
                .unwrap_err();
            assert!(
                error.starts_with(&format!(
                    "compliance halt: HTTP {status} from demo-futures.kraken.com"
                )),
                "{error}"
            );
            assert_eq!(edge.requests.load(Ordering::SeqCst), 1);
            let signal: HaltSignal =
                serde_json::from_slice(&std::fs::read(edge.state.path().join(HALT_FILE)).unwrap())
                    .unwrap();
            assert_eq!(signal.status, status);
            assert_eq!(signal.transport, "rest");
            assert_eq!(signal.host, "demo-futures.kraken.com");
            assert_eq!(signal.path, "/derivatives/api/v3/instruments");

            // Sticky: reads, signed reads and mutations are refused locally,
            // on this client and on its clones. Nothing more reaches the edge.
            let credentials = credentials();
            let again = [
                edge.client
                    .query(Query::Book, "PF_XBTUSD", None, 0, None)
                    .unwrap_err(),
                edge.client
                    .clone()
                    .query(Query::Account, "PF_XBTUSD", Some(&credentials), 0, None)
                    .unwrap_err(),
                edge.client
                    .request(
                        "POST",
                        "/derivatives/api/v3/cancelallorders",
                        &BTreeMap::new(),
                        Some(&credentials),
                        0,
                    )
                    .unwrap_err(),
            ];
            assert!(again.iter().all(|e| *e == error));
            assert_eq!(edge.requests.load(Ordering::SeqCst), 1);
            assert!(edge.egress.arm(edge.state.path()).is_err());
        }
    }

    #[test]
    fn signed_request_denied_by_the_edge_records_no_key_or_signature() {
        let edge = edge(Venue::Binance, 451, "");
        let error = edge
            .client
            .query(Query::Account, "BTCUSDC", Some(&credentials()), 1, None)
            .unwrap_err();
        let head = edge.seen.lock().unwrap()[0].clone();
        assert!(head.starts_with("GET /fapi/v3/account?") && head.contains("signature="));
        let file = std::fs::read_to_string(edge.state.path().join(HALT_FILE)).unwrap();
        for text in [&error, &file] {
            assert!(!text.contains("signature") && !text.contains("test-key"));
            assert!(!text.contains("timestamp") && !text.contains('?'));
        }
        let signal: HaltSignal = serde_json::from_str(&file).unwrap();
        assert_eq!(signal.host, "demo-fapi.binance.com");
        assert_eq!(signal.path, "/fapi/v3/account");
    }

    #[test]
    fn listen_key_denied_by_the_edge_halts() {
        let edge = edge(Venue::Binance, 403, "");
        let error = edge
            .client
            .binance_listen_key(&credentials(), None)
            .unwrap_err();
        assert!(error.starts_with("compliance halt: HTTP 403 from demo-fapi.binance.com"));
        assert!(
            edge.client
                .binance_listen_key(&credentials(), Some("key"))
                .is_err()
        );
        assert_eq!(edge.requests.load(Ordering::SeqCst), 1);
        assert!(edge.state.path().join(HALT_FILE).exists());
    }

    #[test]
    fn rate_limit_and_ordinary_errors_are_returned_without_halting() {
        for (status, header, retry) in [
            (429u16, "retry-after: 7\r\n", Some(7)),
            (418, "", None),
            (400, "", None),
            (503, "", None),
        ] {
            let edge = edge(Venue::Kraken, status, header);
            for expected in 1..=2 {
                let response = edge
                    .client
                    .query(Query::Instruments, "PF_XBTUSD", None, 0, None)
                    .unwrap();
                assert_eq!(response.status, status);
                assert_eq!(response.retry_after_seconds, retry);
                assert_eq!(edge.requests.load(Ordering::SeqCst), expected);
            }
            assert!(edge.egress.check().is_ok());
            assert!(!edge.state.path().join(HALT_FILE).exists());
        }
    }

    /// Header names from general-info ("X-MBX-USED-WEIGHT-(intervalNum)
    /// (intervalLetter)", "X-MBX-ORDER-COUNT-(intervalNum)(intervalLetter)");
    /// header case is not significant.
    #[test]
    fn binance_usage_headers_are_kept_by_name_and_window() {
        let edge = edge(
            Venue::Binance,
            200,
            "X-MBX-USED-WEIGHT-1M: 37\r\nx-mbx-order-count-10s: 2\r\nX-MBX-ORDER-COUNT-1M: 5\r\nx-mbx-other: 9\r\n",
        );
        let response = edge
            .client
            .query(Query::Instruments, "BTCUSDC", None, 0, None)
            .unwrap();
        assert_eq!(
            response.counters,
            BTreeMap::from([
                ("x-mbx-order-count-10s".to_owned(), 2),
                ("x-mbx-order-count-1m".to_owned(), 5),
                ("x-mbx-used-weight-1m".to_owned(), 37),
            ])
        );
        assert_eq!(counter_window_ms("x-mbx-order-count-10s"), Some(10_000));
        assert_eq!(counter_window_ms("x-mbx-used-weight-1m"), Some(60_000));
        assert_eq!(counter_window_ms("x-mbx-used-weight-1x"), None);
        assert_eq!(counter_window_ms("x-mbx-used-weight-0m"), None);
    }

    fn reply(status: u16, body: &str, retry: Option<u64>) -> Response {
        Response {
            continuation_token: None,
            complete: true,
            status,
            body: body.as_bytes().to_vec(),
            retry_after_seconds: retry,
            counters: BTreeMap::new(),
        }
    }

    /// -1003 TOO_MANY_REQUESTS and -1015 TOO_MANY_ORDERS (error-code page)
    /// are rate limits whatever HTTP status carries them.
    #[test]
    fn binance_rate_limit_codes_cool_down_whatever_the_status() {
        for (status, body, retry, expected) in [
            (
                429,
                r#"{"code":-1003,"msg":"Too many requests"}"#,
                Some(7),
                Some((Some(7_000), false)),
            ),
            (
                418,
                r#"{"code":-1003,"msg":"Way too many requests; IP banned until 1."}"#,
                None,
                Some((None, true)),
            ),
            (
                400,
                r#"{"code":-1015,"msg":"Too many new orders."}"#,
                None,
                Some((None, false)),
            ),
            (
                400,
                r#"{"code":-1003,"msg":"Too many requests"}"#,
                Some(1),
                Some((Some(1_000), false)),
            ),
            (
                400,
                r#"{"code":-2011,"msg":"Unknown order sent."}"#,
                None,
                None,
            ),
            (
                503,
                r#"{"code":-1008,"msg":"Request throttled by system-level protection."}"#,
                None,
                None,
            ),
            (200, r#"{"orderId":1}"#, None, None),
        ] {
            let r = reply(status, body, retry);
            let throttle = r.throttle().map(|t| (t.retry_after_ms, t.ban));
            assert_eq!(throttle, expected, "{status} {body}");
            assert_eq!(r.rate_limited(), expected.is_some(), "{status} {body}");
        }
    }

    /// Check-Server-Time example `{"serverTime": 1499827319559}`.
    #[test]
    fn documented_server_time_bounds_the_clock_offset() {
        let body = include_bytes!("../tests/fixtures/binance/serverTime.json");
        let offset = binance_clock_offset(1_499_827_319_500, 1_499_827_319_600, body).unwrap();
        assert_eq!(offset, (-41, 59));
        check_binance_clock(offset, 100).unwrap();
        // The measurement itself is wider than the assumed bound.
        assert!(check_binance_clock(offset, 50).is_err());
        // A bound the venue would not honour: we are a second ahead.
        assert!(check_binance_clock((-1000, -900), 2000).is_err());
        // Or behind by recvWindow.
        assert!(check_binance_clock((4900, 5000), 6000).is_err());
        assert!(binance_clock_offset(2, 1, body).is_err());
        assert!(binance_clock_offset(1, 2, b"{}").is_err());
    }

    #[test]
    fn server_time_is_one_public_unsigned_request() {
        let edge = edge(Venue::Binance, 200, "");
        // The loopback edge answers `{}`: no serverTime, so no offset.
        assert!(edge.client.binance_clock_offset().is_err());
        let head = edge.seen.lock().unwrap()[0].clone();
        assert!(head.starts_with("GET /fapi/v1/time "), "{head}");
        assert!(!head.contains("signature") && !head.contains("X-MBX-APIKEY"));
    }
}

#[cfg(test)]
mod loopback_writes;
#[cfg(test)]
mod wire_golden;
#[cfg(test)]
mod delivery_budget_tests {
    /// Audit 2026-11-11 (P2): a 100 ms delivery budget cannot confirm a
    /// receipt over a cross-region round trip, so the service never arms.
    /// The startup measurement (offline numbers, not a live venue) refuses
    /// such a budget and suggests a value.
    #[test]
    fn a_budget_below_round_trip_plus_margin_is_refused_with_a_suggestion() {
        use super::{DELIVERY_SCHEDULING_MARGIN_MS as MARGIN, check_delivery_budget};
        // Exactly one round trip plus the margin is enough; one more is not.
        check_delivery_budget(500, 500 - MARGIN).unwrap();
        assert!(check_delivery_budget(500, 500 - MARGIN + 1).is_err());
        let refused = check_delivery_budget(100, 180).unwrap_err();
        assert!(refused.contains("delivery_budget_ms (100)"), "{refused}");
        assert!(
            refused.contains("round trip to the venue (180 ms)"),
            "{refused}"
        );
        // 2 x 180 + 100 = 460, rounded up to 500.
        assert!(
            refused.contains("Suggested: delivery_budget_ms = 500"),
            "{refused}"
        );
    }
}
