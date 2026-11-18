//! Reusable bounded public/private stream worker. Credentials never enter records.
//! I/O is event-driven via mio::Poll; there is no fixed-interval polling sleep.
use crate::{
    Environment, Result, Venue,
    auth::Credentials,
    network,
    rest::{Client, Query},
};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
/// Asks a stream worker to drop one named connection (`Record::connection`)
/// and subscribe afresh.
///
/// The service judges records from a queue, possibly long after the worker
/// read them. A request therefore names the connection whose record was
/// judged: one decided on the backlog of a connection that has already been
/// replaced cannot tear down its successor.
#[derive(Clone, Debug, Default)]
pub struct Restart(Arc<AtomicU64>);
impl Restart {
    pub fn new() -> Self {
        Self(Arc::new(std::sync::atomic::AtomicU64::new(0)))
    }

    /// Requests a restart of `connection`; true only for the first request.
    pub fn request(&self, connection: u32) -> bool {
        let wanted = u64::from(connection) + 1;
        self.0.fetch_max(wanted, Ordering::Relaxed) < wanted
    }
    /// Whether a restart of `connection` has been requested. Requests for
    /// earlier connections never match a later one.
    pub fn requested(&self, connection: u32) -> bool {
        self.0.load(Ordering::Relaxed) > u64::from(connection)
    }
    /// The latest connection named by any request.
    pub fn latest(&self) -> Option<u32> {
        self.0
            .load(Ordering::Relaxed)
            .checked_sub(1)
            .and_then(|c| u32::try_from(c).ok())
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub venue: Venue,
    pub environment: Environment,
    pub symbol: String,
    pub connection: u32,
    pub receive_ns: u64,
    #[serde(default)]
    pub wall_time_ns: Option<u64>,
    pub kind: String,
    pub payload: serde_json::Value,
    #[serde(default)]
    pub raw: Option<String>,
    /// Typed provenance of an official REST read; absent for stream frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<Box<AuthorityRecord>>,
}
impl Record {
    /// Bind typed provenance to the exact persisted response and its routing
    /// kind. A legacy untyped record cannot acquire an inferred validity.
    pub fn validate_authority(&self) -> Result<&AuthorityRecord> {
        let authority = self
            .authority
            .as_ref()
            .ok_or("missing official authority provenance")?;
        authority.validate(self.receive_ns)?;
        let expected = match authority.endpoint.as_str() {
            "/fapi/v1/exchangeInfo" => "exchange_rules",
            "/fapi/v1/time" => "server_time",
            _ => return Err("unsupported official authority endpoint".into()),
        };
        if (authority.error.is_none() && self.kind != expected)
            || (authority.error.is_some() && self.kind != "official_unavailable")
            || self.raw.as_ref().is_some_and(|raw| {
                authority.raw_evidence_hash.as_deref() != Some(crate::hash(raw.as_bytes()).as_str())
            })
            || (authority.error.is_none() && self.raw.is_none())
        {
            return Err("official response routing or evidence hash mismatch".into());
        }
        if authority.error.is_none() && expected == "server_time" {
            let sent = self.payload["sent_ms"]
                .as_u64()
                .ok_or("missing clock send time")?;
            let received = self.payload["received_ms"]
                .as_u64()
                .ok_or("missing clock receive time")?;
            if received < sent || self.wall_time_ns.map(|ns| ns / 1_000_000) != Some(received) {
                return Err("official clock response timestamps disagree".into());
            }
        }
        Ok(authority)
    }
}
/// Explicit operator maximum accepted age, not a venue promise that rules
/// cannot change. No default age is inferred from account health or receipt.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialRulesPolicy {
    pub refresh_ms: u64,
    pub valid_for_ms: u64,
}
impl OfficialRulesPolicy {
    pub fn validate(&self, timeout_ms: u64) -> Result<()> {
        let needed = timeout_ms
            .checked_mul(4)
            .and_then(|budget| self.refresh_ms.checked_add(budget))
            .ok_or("official rules cadence overflow")?;
        if timeout_ms == 0 || self.refresh_ms < timeout_ms || self.valid_for_ms <= needed {
            return Err(
                "official_rules refresh_ms must cover timeout_ms and valid_for_ms must exceed refresh_ms + 4 * timeout_ms".into(),
            );
        }
        self.valid_for_ms
            .checked_mul(1_000_000)
            .ok_or("official rules validity overflow")?;
        Ok(())
    }
    fn expiry(&self, request_started_ns: u64) -> Result<u64> {
        self.valid_for_ms
            .checked_mul(1_000_000)
            .and_then(|ttl| request_started_ns.checked_add(ttl))
            .ok_or_else(|| "official rules validity overflow".into())
    }
}
/// Evidence from one bounded official request. A denied admission has no
/// dispatched request; its recorded start is the failed admission attempt.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityRecord {
    pub endpoint: String,
    pub service_id: Option<u64>,
    pub request_started_ns: u64,
    pub request_dispatched: bool,
    pub valid_until_ns: Option<u64>,
    pub status: Option<u16>,
    pub retry_after_seconds: Option<u64>,
    pub counters: BTreeMap<String, u64>,
    pub raw_evidence_hash: Option<String>,
    pub error: Option<String>,
}
impl AuthorityRecord {
    pub fn validate(&self, receive_ns: u64) -> Result<()> {
        if !matches!(
            self.endpoint.as_str(),
            "/fapi/v1/exchangeInfo" | "/fapi/v1/time"
        ) || self.request_started_ns > receive_ns
            || self
                .valid_until_ns
                .is_some_and(|expiry| expiry <= self.request_started_ns)
            || self.raw_evidence_hash.as_ref().is_some_and(|hash| {
                hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            || (self.endpoint == "/fapi/v1/time" && self.valid_until_ns.is_some())
            || (self.error.is_some() && self.valid_until_ns.is_some())
            || (self.error.is_none()
                && (!self.request_dispatched
                    || self.status != Some(200)
                    || self.raw_evidence_hash.is_none()))
            || (!self.request_dispatched
                && (self.status.is_some() || self.raw_evidence_hash.is_some()))
            || self.service_id == Some(0)
            || (self.request_dispatched && self.service_id.is_none())
        {
            return Err("invalid official authority provenance".into());
        }
        Ok(())
    }
}
/// One separate official-read worker. It shares the daemon's durable broker
/// and output queue, never its WebSocket read thread or QVI call stack.
pub struct OfficialOptions {
    pub broker: Arc<crate::broker::Broker>,
    pub venue: Venue,
    pub environment: Environment,
    pub symbol: String,
    pub timeout_ms: u64,
    pub maximum_bytes: usize,
    pub duration: Option<Duration>,
    pub origin: Instant,
    pub base_ns: u64,
    pub stop: Arc<AtomicBool>,
    pub policy: Option<OfficialRulesPolicy>,
}
pub struct Options {
    pub broker: Option<Arc<crate::broker::Broker>>,
    pub gate: Option<Arc<AtomicBool>>,
    pub venue: Venue,
    pub environment: Environment,
    pub symbol: String,
    pub timeout_ms: u64,
    pub maximum_bytes: usize,
    pub duration: Option<Duration>,
    pub reconnects: u32,
    pub private: bool,
    pub origin: Instant,
    pub base_ns: u64,
    pub restart: Restart,
    /// Connections the service resubscribes after an ingress overload. Those
    /// resubscriptions are bounded by the service's own overload window
    /// (`daemon::OverloadConfig`) and never consume `reconnects`.
    pub overload: Restart,
    pub stop: Arc<AtomicBool>,
    /// Liveness bounds used by `run`.
    pub tuning: Tuning,
    /// Receive stamp of a frame read but not yet handed to the service
    /// (0: none in flight). The service never claims no-message silence at
    /// or after an in-flight stamp, so a frame stamped before a silence
    /// claim cannot arrive after it.
    pub inflight: Option<Arc<AtomicU64>>,
}
/// Liveness and read-loop bounds of one stream worker.
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    /// Interval between client WebSocket pings.
    pub ping_interval: Duration,
    /// A connection is dead only after this long without any inbound frame
    /// (data, venue heartbeat, ping or pong). A quiet market is not silence.
    /// It also bounds how long a public connection may wait for its first
    /// book snapshot.
    pub silence_timeout: Duration,
    /// Frames read per wake-up before timers and the stop flag are re-checked.
    pub read_batch: usize,
    /// Planned end of every connection, ahead of Binance USD-M's own limit;
    /// `None` uses `BINANCE_CONNECTION_LIFETIME`.
    pub connection_lifetime: Option<Duration>,
    /// A connection that was ready (snapshot or private subscription in hand)
    /// for at least this long clears the count of consecutive unstable
    /// connections that `Options::reconnects` bounds.
    pub reconnect_reset_after: Duration,
    /// Interval between Binance listen-key keepalives; at most
    /// `LISTEN_KEY_RENEWAL` (the service always uses that default; a
    /// shorter interval only renews more often).
    pub listen_key_renewal: Duration,
}
/// Default `Tuning::reconnect_reset_after`.
pub const DEFAULT_RECONNECT_RESET_AFTER: Duration = Duration::from_secs(300);
impl Default for Tuning {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(15),
            silence_timeout: Duration::from_secs(45),
            read_batch: 256,
            connection_lifetime: None,
            reconnect_reset_after: DEFAULT_RECONNECT_RESET_AFTER,
            listen_key_renewal: LISTEN_KEY_RENEWAL,
        }
    }
}
/// Time source of a stream worker: liveness, lifetime, stability and
/// back-off are measured on it, so a test can run days of connections
/// without waiting. Socket readiness waits stay real.
pub trait Clock: Sync {
    fn now(&self) -> Instant;
    /// Actual reception wall clock; absent when the source did not capture it.
    fn wall_time_ns(&self) -> Option<u64> {
        None
    }
    /// Waits about `duration` (the worker re-checks its stop flag between
    /// waits of at most 100 ms).
    fn wait(&self, duration: Duration);
}
/// The process's monotonic clock.
pub struct SystemClock;
impl Clock for SystemClock {
    fn wall_time_ns(&self) -> Option<u64> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_nanos()).ok())
    }
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn wait(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}
/// Binance USDⓈ-M: "A single connection is only valid for 24 hours; expect to
/// be disconnected at the 24 hour mark" (websocket-market-streams and
/// user-data-streams/Connect). The worker rotates 30 minutes earlier, so the
/// reconnect and snapshot happen at a moment it chose, not mid-burst.
pub const BINANCE_CONNECTION_LIFETIME: Duration = Duration::from_secs(23 * 3600 + 30 * 60);
/// A listen key is valid for 60 minutes after creation or its last keepalive
/// (user-data-streams/Connect); keep it alive at half that.
pub const LISTEN_KEY_RENEWAL: Duration = Duration::from_secs(30 * 60);
/// Disconnect reason of a planned rotation.
pub const BINANCE_CONNECTION_LIFETIME_REASON: &str = "planned Binance connection rotation";
/// Whether a frame ends its subscription: a rejected subscription, or the
/// Binance `listenKeyExpired` event, after which "no more user data event
/// will be updated ... until a new valid listenKey used". The connection is
/// then replaced; its `private_disconnect` forces account reconciliation.
/// <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-User-Data-Stream-Expired>
pub fn subscription_ended(v: &serde_json::Value) -> bool {
    let data = v.get("data").unwrap_or(v);
    data["e"] == "listenKeyExpired"
        || matches!(v["event"].as_str(), Some("error" | "subscribed_failed"))
}
/// One WebSocket of a worker session and its liveness clocks.
struct Link {
    feed: network::Feed,
    last_message: Instant,
    last_ping: Instant,
    pending_since: Option<Instant>,
}
fn now_ms() -> Result<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "invalid UTC clock")?
            .as_millis(),
    )
    .map_err(|_| "UTC clock overflow".into())
}
fn official_clock(options: &OfficialOptions) -> Result<u64> {
    options
        .base_ns
        .checked_add(
            u64::try_from(options.origin.elapsed().as_nanos())
                .map_err(|_| "official request clock overflow")?,
        )
        .ok_or_else(|| "official request clock overflow".into())
}
fn official_stopped(options: &OfficialOptions) -> bool {
    options.stop.load(Ordering::Relaxed)
        || options
            .duration
            .is_some_and(|duration| options.origin.elapsed() >= duration)
}
/// Read the real exchange's public authorities on one bounded worker. A
/// policy enables periodic exchangeInfo reads; without one the initial
/// evidence retains Unknown validity. Every periodic cycle measures server
/// time before rules, so a failed initial authority can recover. Real's
/// independent clock checker owns its periodic measurements.
///
/// This worker does not wait for the WebSocket gate: the daemon's single
/// writer must service its broker during startup. In Real the account
/// recovery worker owns exchangeInfo instead, so do not start both owners.
pub fn run_official(options: OfficialOptions) -> Result<()> {
    if let Some(policy) = options.policy {
        policy.validate(options.timeout_ms)?;
    }
    if options.timeout_ms == 0 {
        return Err("official request timeout must be positive".into());
    }
    let client = Client::new(
        options.venue,
        options.environment,
        Duration::from_millis(options.timeout_ms),
        options.maximum_bytes,
    )?;
    loop {
        if official_stopped(&options) {
            return Ok(());
        }
        let mut refresh_origin = Instant::now();
        for (kind, endpoint, query) in [
            ("server_time", "/fapi/v1/time", Query::ServerTime),
            (
                "exchange_rules",
                "/fapi/v1/exchangeInfo",
                Query::Instruments,
            ),
        ] {
            if official_stopped(&options) {
                return Ok(());
            }
            if kind == "exchange_rules" {
                refresh_origin = Instant::now();
            }
            let mut started_ns = official_clock(&options)?;
            let mut dispatched = false;
            let mut service_id = None;
            let mut sent_ms = None;
            let mut response_clock = None;
            let mut admitted_permit = None;
            let result = match options
                .broker
                .authorize(mm_core::service::Kind::QueryWeighted { weight: 1 })
            {
                Ok(permit) => {
                    service_id = Some(permit.id());
                    if official_stopped(&options) {
                        return Ok(());
                    }
                    // Admission can wait; capture the TTL origin immediately
                    // before this actual read, never from its completion.
                    started_ns = official_clock(&options)?;
                    let request = match permit.check() {
                        Ok(()) => match now_ms() {
                            Ok(now) => {
                                sent_ms = Some(now);
                                dispatched = true;
                                client.query(query, &options.symbol, None, now, None)
                            }
                            Err(reason) => Err(reason),
                        },
                        Err(reason) => Err(reason),
                    };
                    let received_ns = official_clock(&options)?;
                    let received_wall_ns = SystemClock.wall_time_ns();
                    response_clock = Some((received_ns, received_wall_ns));
                    admitted_permit = Some(permit);
                    request
                }
                Err(reason) => Err(format!("official read not admitted: {reason}")),
            };
            let (receive_ns, wall_time_ns) = match response_clock {
                Some(value) => value,
                None => (official_clock(&options)?, SystemClock.wall_time_ns()),
            };
            let received_ms = wall_time_ns.map(|ns| ns / 1_000_000);
            let mut authority = AuthorityRecord {
                endpoint: endpoint.into(),
                service_id,
                request_started_ns: started_ns,
                request_dispatched: dispatched,
                valid_until_ns: None,
                status: None,
                retry_after_seconds: None,
                counters: BTreeMap::new(),
                raw_evidence_hash: None,
                error: None,
            };
            let mut raw = None;
            match result {
                Ok(response) => {
                    authority.status = Some(response.status);
                    authority.retry_after_seconds = response.retry_after_seconds;
                    authority.counters = response.counters;
                    authority.raw_evidence_hash = Some(crate::hash(&response.body));
                    let complete = response.complete && response.status == 200;
                    match String::from_utf8(response.body) {
                        Ok(body) => raw = Some(body),
                        Err(_) => authority.error = Some("official response is not UTF-8".into()),
                    }
                    if !complete {
                        authority.error = Some(format!(
                            "official HTTP {} complete={}",
                            response.status, response.complete
                        ));
                    }
                    if authority.error.is_none() && kind == "exchange_rules" {
                        authority.valid_until_ns =
                            options.policy.map(|p| p.expiry(started_ns)).transpose()?;
                    }
                }
                Err(reason) => authority.error = Some(reason),
            }
            if authority.error.is_none()
                && kind == "server_time"
                && !sent_ms
                    .zip(received_ms)
                    .is_some_and(|(sent, received)| sent <= received)
            {
                authority.error =
                    Some("official clock wall timestamps unavailable or backward".into());
            }
            authority.validate(receive_ns)?;
            let record_kind = if authority.error.is_some() {
                "official_unavailable"
            } else {
                kind
            };
            let record = Record {
                venue: options.venue,
                environment: options.environment,
                symbol: options.symbol.clone(),
                connection: 0,
                receive_ns,
                wall_time_ns,
                kind: record_kind.into(),
                payload: serde_json::json!({
                    "source":kind,
                    "sent_ms":sent_ms,
                    "received_ms":received_ms,
                    "reason":authority.error,
                }),
                raw,
                authority: Some(Box::new(authority)),
            };
            record.validate_authority()?;
            if let Some(permit) = admitted_permit {
                permit.finish_reliably(record)?;
            } else {
                options.broker.report_unadmitted(record)?;
            }
            if network::halt_notice().is_some() {
                return Err("official request requires venue compliance halt".into());
            }
        }
        let Some(policy) = options.policy else {
            return Ok(());
        };
        // Never spin/retry inside a request failure. Admission cooldowns are
        // canonical; this local cadence bounds the next attempted read.
        let next = refresh_origin
            .checked_add(Duration::from_millis(policy.refresh_ms))
            .ok_or("official refresh deadline overflow")?;
        while Instant::now() < next {
            if official_stopped(&options) {
                return Ok(());
            }
            std::thread::sleep(
                next.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(100)),
            );
        }
    }
}
/// The production session: the venue's REST client (depth snapshots and
/// Binance listen keys), the account credentials from the environment for
/// a private session, and the direct WebSocket dialer. The only place a
/// stream session reads credentials.
pub fn run(options: Options, callback: impl FnMut(Record) -> Result<()>) -> Result<()> {
    let tuning = options.tuning;
    let client = Client::new(
        options.venue,
        options.environment,
        Duration::from_millis(options.timeout_ms),
        options.maximum_bytes,
    )?;
    let credentials = if options.private {
        Some(Credentials::from_env(options.venue)?)
    } else {
        None
    };
    run_with_clock(
        options,
        tuning,
        &SystemClock,
        client,
        credentials,
        network::connect,
        public_depth,
        callback,
    )
}
fn public_depth(client: &Client, symbol: &str) -> Result<crate::rest::Response> {
    client.query(Query::Book, symbol, None, now_ms()?, None)
}
/// A public session's production REST client (`Client::new`); a private
/// session needs credentials, which only `run` and `run_with_clock` take.
fn public_client(options: &Options) -> Result<Client> {
    if options.private {
        return Err("a private session takes its credentials and client explicitly".into());
    }
    Client::new(
        options.venue,
        options.environment,
        Duration::from_millis(options.timeout_ms),
        options.maximum_bytes,
    )
}
/// `run` with explicit liveness bounds and an injectable WebSocket dialer, so
/// the read loop can be driven against a loopback server.
///
/// `Record::receive_ns` of a frame is taken when the frame is read from the
/// socket, before parsing or delivery, and is strictly increasing per worker.
/// Every wake-up drains the socket to `WouldBlock`, so a frame waits in
/// user-space buffers no longer than the frames read before it take to process.
pub fn run_with_transport(
    options: Options,
    tuning: Tuning,
    dial: impl FnMut(
        &str,
        &str,
        Duration,
        usize,
    ) -> std::result::Result<network::Feed, network::ConnectError>,
    callback: impl FnMut(Record) -> Result<()>,
) -> Result<()> {
    run_with_io(options, tuning, dial, public_depth, callback)
}
/// `run_with_transport` with an injectable REST depth snapshot as well
/// (Binance public sessions), so a whole session can run against loopback.
pub fn run_with_io(
    options: Options,
    tuning: Tuning,
    dial: impl FnMut(
        &str,
        &str,
        Duration,
        usize,
    ) -> std::result::Result<network::Feed, network::ConnectError>,
    snapshot: impl FnMut(&Client, &str) -> Result<crate::rest::Response>,
    callback: impl FnMut(Record) -> Result<()>,
) -> Result<()> {
    let client = public_client(&options)?;
    run_with_clock(
        options,
        tuning,
        &SystemClock,
        client,
        None,
        dial,
        snapshot,
        callback,
    )
}
/// `run_with_io` on an injectable clock, with the session's REST client
/// (depth snapshots, Binance listen keys) and, for a private session, its
/// credentials. Neither is built or read here.
///
/// Connections are numbered from 0 and the number only grows: it names the
/// connection in every record and in `Restart` requests. `reconnects` is a
/// separate budget: the number of consecutive unstable connections tolerated
/// before the worker gives up with an error. A connection ends unstable unless
/// it was ready for at least `Tuning::reconnect_reset_after`, which clears the
/// count. A planned rotation of a ready connection, and a resubscription
/// after an ingress overload (`Options::overload`), neither add to the count
/// nor clear it; a rotation also reconnects at once, without failure
/// back-off.
#[allow(clippy::too_many_arguments)]
pub fn run_with_clock(
    options: Options,
    tuning: Tuning,
    time: &dyn Clock,
    client: Client,
    credentials: Option<Credentials>,
    mut dial: impl FnMut(
        &str,
        &str,
        Duration,
        usize,
    ) -> std::result::Result<network::Feed, network::ConnectError>,
    mut snapshot: impl FnMut(&Client, &str) -> Result<crate::rest::Response>,
    mut callback: impl FnMut(Record) -> Result<()>,
) -> Result<()> {
    if tuning.ping_interval.is_zero()
        || tuning.silence_timeout.is_zero()
        || tuning.read_batch == 0
        || tuning.connection_lifetime.is_some_and(|l| l.is_zero())
        || tuning.reconnect_reset_after.is_zero()
        || tuning.listen_key_renewal.is_zero()
        || tuning.listen_key_renewal > LISTEN_KEY_RENEWAL
    {
        return Err("invalid stream tuning".into());
    }
    let lifetime = tuning
        .connection_lifetime
        .unwrap_or(BINANCE_CONNECTION_LIFETIME);
    let private = options.private;
    if client.venue != options.venue || client.environment != options.environment {
        return Err("stream client does not match the session venue".into());
    }
    if private != credentials.is_some() {
        return Err("a private session, and only a private session, takes credentials".into());
    }
    let deadline = options.duration.unwrap_or(Duration::MAX);
    let started = options.origin;
    let cli = &options;
    let last_ns = Cell::new(0u64);
    let receive_wall_ns = Cell::new(None);
    // Strictly increasing so same-instant frames keep their wire order.
    let clock = || -> Result<u64> {
        let now = cli
            .base_ns
            .checked_add(
                u64::try_from(time.now().saturating_duration_since(started).as_nanos())
                    .map_err(|_| "stream clock overflow")?,
            )
            .ok_or("stream clock overflow")?;
        let ns = now.max(
            last_ns
                .get()
                .checked_add(1)
                .ok_or("stream clock overflow")?,
        );
        receive_wall_ns.set(time.wall_time_ns());
        last_ns.set(ns);
        Ok(ns)
    };
    let mut emit = |connection: u32,
                    kind: &str,
                    payload: serde_json::Value,
                    raw: Option<String>,
                    receive_ns: u64|
     -> Result<()> {
        callback(Record {
            venue: cli.venue,
            environment: cli.environment,
            symbol: cli.symbol.clone(),
            connection,
            receive_ns,
            wall_time_ns: receive_wall_ns.get(),
            kind: if kind == "disconnect" && private {
                "private_disconnect"
            } else {
                kind
            }
            .into(),
            payload,
            raw,
            authority: None,
        })
    };
    let elapsed = || time.now().saturating_duration_since(started);
    let mut poll = mio::Poll::new().map_err(|e| e.to_string())?;
    let mut unstable = 0u32;
    let mut attempt = 0u32;
    loop {
        // Wait for the gate to open, event-driven: bounded kernel wait instead of a
        // fixed-interval busy sleep. The gate AtomicBool cannot be registered with
        // mio, so we poll with a bounded timeout and re-check.
        while options
            .gate
            .as_ref()
            .is_some_and(|gate| !gate.load(Ordering::Relaxed))
        {
            if options.stop.load(Ordering::Relaxed) || elapsed() >= deadline {
                return Ok(());
            }
            let _ = poll.poll(
                &mut mio::Events::with_capacity(1),
                Some(Duration::from_millis(50)),
            );
        }
        if elapsed() >= deadline || options.stop.load(Ordering::Relaxed) {
            break;
        }
        // Typed cause of this attempt's failure, when it decides the retry policy.
        let mut failure: Option<network::ConnectError> = None;
        // When the connection became ready: snapshot (or private subscription) in hand.
        let mut ready_at: Option<Instant> = None;
        // The connection ended at its planned rotation.
        let mut rotated = false;
        let session = (|| -> Result<()> {
            let mut listen_key = None;
            let routes = if private {
                let ticket =
                    crate::broker::permit(&options.broker, mm_core::service::Kind::ListenKey)?;
                let result = client
                    .binance_listen_key(credentials.as_ref().ok_or("missing credentials")?, None);
                let status = result
                    .as_ref()
                    .err()
                    .and_then(|e| e.strip_prefix("listen-key HTTP "))
                    .and_then(|e| e.split_whitespace().next())
                    .and_then(|e| e.parse::<u16>().ok());
                crate::broker::finish(ticket, result.is_ok(), status, None);
                if let Some(status @ (418 | 429)) = status {
                    failure = Some(network::ConnectError::Throttled {
                        status,
                        retry_after_seconds: None,
                    });
                }
                let key = result?;
                let route = cli
                    .venue
                    .private_websocket_route(cli.environment, Some(&key))?;
                listen_key = Some(key);
                vec![route]
            } else {
                cli.venue
                    .public_websocket_routes(cli.environment, &cli.symbol)?
            };
            // One session is every route of this worker: any route failing
            // ends them all, and the next attempt starts from a fresh snapshot.
            let mut links = Vec::with_capacity(routes.len());
            for (index, (host, path)) in routes.iter().enumerate() {
                let ticket =
                    crate::broker::permit(&options.broker, mm_core::service::Kind::WsConnect)?;
                let result = dial(
                    host,
                    path,
                    Duration::from_millis(cli.timeout_ms),
                    cli.maximum_bytes,
                );
                let throttle = result.as_ref().err().and_then(|e| e.throttle());
                crate::broker::finish(
                    ticket,
                    result.is_ok(),
                    throttle.map(|t| t.0),
                    throttle.and_then(|t| t.1),
                );
                let mut feed = match result {
                    Ok(feed) => feed,
                    Err(e) => {
                        let reason = e.to_string();
                        failure = Some(e);
                        return Err(reason);
                    }
                };
                network::register(&poll, &mut feed, mio::Token(index + 1))?;
                links.push(Link {
                    feed,
                    last_message: time.now(),
                    last_ping: time.now(),
                    pending_since: None,
                });
            }
            // The venue's lifetime runs from the connect, not the snapshot.
            let connected = time.now();
            if !private {
                // Sockets established before the REST snapshot: subsequent
                // reads include the updates buffered since.
                let ticket =
                    crate::broker::permit(&options.broker, mm_core::service::Kind::PublicRead)?;
                let result = snapshot(&client, &cli.symbol);
                crate::broker::finish(
                    ticket,
                    result.as_ref().is_ok_and(|r| r.complete),
                    result.as_ref().ok().map(|r| r.status),
                    result.as_ref().ok().and_then(|r| r.retry_after_seconds),
                );
                let snapshot = result?;
                if matches!(snapshot.status, 418 | 429) {
                    failure = Some(network::ConnectError::Throttled {
                        status: snapshot.status,
                        retry_after_seconds: snapshot.retry_after_seconds,
                    });
                }
                if snapshot.status != 200 || !snapshot.complete {
                    return Err("Binance snapshot unavailable".into());
                }
                ready_at = Some(time.now());
                emit(
                    attempt,
                    "public",
                    serde_json::from_slice(&snapshot.body).map_err(|_| "invalid snapshot")?,
                    Some(String::from_utf8(snapshot.body).map_err(|_| "invalid snapshot UTF-8")?),
                    clock()?,
                )?;
            }
            if private {
                ready_at = Some(time.now());
                emit(
                    attempt,
                    "private_ready",
                    serde_json::json!({"authenticated":true}),
                    None,
                    clock()?,
                )?;
            }
            let mut _subscriptions: BTreeSet<String> = BTreeSet::new();
            let mut last_renew = time.now();
            // The handshake may already have buffered frames that no readiness
            // event will announce: the first pass must not wait.
            let mut backlog = true;
            while elapsed() < deadline && !options.stop.load(Ordering::Relaxed) {
                let now = time.now();
                let mut wake = connected + lifetime;
                for link in &links {
                    wake = wake
                        .min(link.last_ping + tuning.ping_interval)
                        .min(link.last_message + tuning.silence_timeout);
                }
                if listen_key.is_some() {
                    wake = wake.min(last_renew + tuning.listen_key_renewal);
                }
                let read_timeout = if backlog {
                    Duration::ZERO
                } else {
                    wake.checked_duration_since(now)
                        .unwrap_or(Duration::from_millis(50))
                        .max(Duration::from_millis(10))
                };
                let mut events = mio::Events::with_capacity(4);
                let _ = poll.poll(&mut events, Some(read_timeout));
                if options.restart.requested(attempt) {
                    return Err("protocol recovery requested; fresh subscription required".into());
                }
                // The venue ends every connection at its lifetime; end it first,
                // at a moment of our choosing, and resubscribe from a snapshot.
                if time.now().saturating_duration_since(connected) >= lifetime {
                    rotated = true;
                    return Err(BINANCE_CONNECTION_LIFETIME_REASON.into());
                }
                if let Some(key) = &listen_key
                    && time.now().saturating_duration_since(last_renew) > tuning.listen_key_renewal
                {
                    let ticket =
                        crate::broker::permit(&options.broker, mm_core::service::Kind::ListenKey)?;
                    let result = client.binance_listen_key(
                        credentials.as_ref().ok_or("missing credentials")?,
                        Some(key),
                    );
                    let status = result
                        .as_ref()
                        .err()
                        .and_then(|e| e.strip_prefix("listen-key HTTP "))
                        .and_then(|e| e.split_whitespace().next())
                        .and_then(|e| e.parse::<u16>().ok());
                    crate::broker::finish(ticket, result.is_ok(), status, None);
                    // A failed keepalive (e.g. -1125, key unknown) ends the
                    // connection: the next attempt creates a new key and the
                    // private disconnect forces account reconciliation.
                    result?;
                    last_renew = time.now();
                }
                // Each socket is edge-triggered: read until WouldBlock, or the
                // rest of a burst waits for an unrelated later event.
                backlog = false;
                for link in &mut links {
                    let feed = &mut link.feed;
                    let mut read = 0usize;
                    loop {
                        if read == tuning.read_batch {
                            backlog = true;
                            break;
                        }
                        // The previous frame (if any) was already handed off.
                        if let Some(inflight) = &options.inflight {
                            inflight.store(0, Ordering::SeqCst);
                        }
                        let message = match feed.read() {
                            Ok(message) => message,
                            Err(e) if network::pending(&e) => break,
                            Err(_) => return Err("websocket read failed".into()),
                        };
                        let receive_ns = clock()?;
                        if let Some(inflight) = &options.inflight {
                            inflight.store(receive_ns.max(1), Ordering::SeqCst);
                        }
                        read += 1;
                        link.last_message = time.now();
                        match message {
                            tungstenite::Message::Text(raw) => {
                                let v: serde_json::Value = serde_json::from_str(raw.as_str())
                                    .map_err(|_| "invalid websocket JSON")?;
                                if subscription_ended(&v) {
                                    return Err("subscription expired or rejected".into());
                                }
                                if !private {
                                    if matches!(
                                        v["event"].as_str(),
                                        Some("unsubscribed" | "unsubscribed_failed")
                                    ) {
                                        return Err("public subscription withdrawn".into());
                                    }
                                    // Acknowledgements, notices and the heartbeat feed
                                    // prove the connection alive and say nothing about
                                    // the book: they are transport evidence only.
                                    if v.get("event").is_some() || v["feed"] == "heartbeat" {
                                        emit(attempt, "public_heartbeat", v, None, receive_ns)?;
                                        continue;
                                    }
                                }
                                emit(
                                    attempt,
                                    if private { "private" } else { "public" },
                                    v,
                                    Some(raw.to_string()),
                                    receive_ns,
                                )?;
                            }
                            tungstenite::Message::Close(_) => {
                                return Err("websocket closed".into());
                            }
                            tungstenite::Message::Ping(_) => {
                                // tungstenite queued the pong while reading;
                                // write it now (Binance: within 10 minutes).
                                let ticket = crate::broker::permit(
                                    &options.broker,
                                    mm_core::service::Kind::WsMessage,
                                )?;
                                let result = feed.flush();
                                crate::broker::finish(ticket, result.is_ok(), None, None);
                                if let Err(e) = result
                                    && !network::pending(&e)
                                {
                                    return Err("pong write failed".into());
                                }
                            }
                            tungstenite::Message::Pong(_) => {
                                emit(
                                    attempt,
                                    if private {
                                        "private_heartbeat"
                                    } else {
                                        "public_heartbeat"
                                    },
                                    serde_json::json!({"alive":true}),
                                    None,
                                    receive_ns,
                                )?;
                            }
                            _ => {}
                        }
                    }
                }
                let now = time.now();
                for link in &mut links {
                    if now.saturating_duration_since(link.last_message) > tuning.silence_timeout {
                        return Err("websocket heartbeat timeout".into());
                    }
                }
                // The public book is ready once the REST snapshot above has
                // been emitted (a failed snapshot already ended the attempt);
                // Binance streams are named in the URL, nothing to subscribe.
                for link in &mut links {
                    if now.saturating_duration_since(link.last_ping) > tuning.ping_interval {
                        match send(
                            &mut link.feed,
                            tungstenite::Message::Ping(Vec::new().into()),
                            &options.broker,
                        ) {
                            Ok(()) => {}
                            Err(_) => return Err("websocket ping failed".into()),
                        }
                        link.last_ping = time.now();
                    }
                    match link.feed.flush() {
                        Ok(()) => {
                            link.pending_since = None;
                        }
                        Err(e) if network::pending(&e) => {
                            link.pending_since.get_or_insert_with(|| time.now());
                        }
                        Err(_) => return Err("websocket flush failed".into()),
                    }
                    if let Some(since) = link.pending_since
                        && time.now().saturating_duration_since(since)
                            >= Duration::from_millis(options.timeout_ms)
                    {
                        return Err("pending socket write deadline exceeded".into());
                    }
                }
            }
            drop(links);
            Ok(())
        })();
        match session {
            Ok(()) => return Ok(()),
            Err(reason) => {
                emit(
                    attempt,
                    "disconnect",
                    serde_json::json!({"reason":reason}),
                    None,
                    clock()?,
                )?;
                // A compliance halt (WebSocket or REST) ends the worker at once.
                if network::halt_notice().is_some() {
                    return Err(reason);
                }
                let ended = time.now();
                let stable = ready_at.is_some_and(|ready| {
                    ended.saturating_duration_since(ready) >= tuning.reconnect_reset_after
                });
                // A planned rotation of a ready connection is no failure: no
                // budget, no back-off. One that never became ready counts.
                let planned = rotated && ready_at.is_some();
                // Bounded by the service's overload window instead.
                let overloaded = options.overload.requested(attempt);
                if stable {
                    unstable = 0;
                } else if !planned && !overloaded {
                    unstable = unstable.saturating_add(1);
                }
                if unstable > options.reconnects {
                    return Err(format!(
                        "{reason}; {unstable} consecutive unstable connections exceed the \
                         reconnect budget of {}",
                        options.reconnects
                    ));
                }
                attempt = attempt
                    .checked_add(1)
                    .ok_or("stream connection number overflow")?;
                if planned {
                    continue;
                }
                // 418 stops the worker and 429 waits out the venue's cool-down.
                let Some(delay) = network::reconnect_delay(failure.as_ref(), unstable) else {
                    // A throttle not waited out here must not be cut short
                    // by an automatic restart of the process either.
                    if failure.as_ref().is_some_and(|f| f.throttle().is_some()) {
                        network::note_throttle_stop(&reason);
                    }
                    return Err(reason);
                };
                let until = time.now() + delay;
                while time.now() < until
                    && elapsed() < deadline
                    && !options.stop.load(Ordering::Relaxed)
                {
                    time.wait(
                        until
                            .saturating_duration_since(time.now())
                            .min(Duration::from_millis(100)),
                    );
                }
            }
        }
    }
    Ok(())
}

fn send(
    feed: &mut network::Feed,
    message: tungstenite::Message,
    broker: &Option<Arc<crate::broker::Broker>>,
) -> Result<()> {
    let ticket = crate::broker::permit(broker, mm_core::service::Kind::WsMessage)?;
    let result = feed.send(message);
    crate::broker::finish(ticket, result.is_ok(), None, None);
    result.map_err(|_| "websocket write incomplete; reconnect without replaying mutation".into())
}

#[cfg(test)]
mod official_provenance_tests {
    use super::*;

    #[test]
    fn local_validity_is_bounded_from_request_start() {
        let policy = OfficialRulesPolicy {
            refresh_ms: 1_000,
            valid_for_ms: 5_001,
        };
        policy.validate(1_000).unwrap();
        let start = 17;
        assert_eq!(policy.expiry(start).unwrap(), 5_001_000_017);
        assert!(policy.expiry(u64::MAX).is_err());
        assert!(
            OfficialRulesPolicy {
                refresh_ms: 1_000,
                valid_for_ms: 5_000
            }
            .validate(1_000)
            .is_err()
        );
        assert!(
            OfficialRulesPolicy {
                refresh_ms: 999,
                valid_for_ms: 10_000
            }
            .validate(1_000)
            .is_err()
        );
        assert!(
            OfficialRulesPolicy {
                refresh_ms: u64::MAX,
                valid_for_ms: u64::MAX
            }
            .validate(1)
            .is_err()
        );
    }

    fn rules_record() -> Record {
        let raw = "official response bytes";
        Record {
            venue: Venue::Binance,
            environment: Environment::Live,
            symbol: "BTCUSDC".into(),
            connection: 0,
            receive_ns: 30,
            wall_time_ns: None,
            kind: "exchange_rules".into(),
            payload: serde_json::Value::Null,
            raw: Some(raw.into()),
            authority: Some(Box::new(AuthorityRecord {
                endpoint: "/fapi/v1/exchangeInfo".into(),
                service_id: Some(1),
                request_started_ns: 10,
                request_dispatched: true,
                valid_until_ns: None,
                status: Some(200),
                retry_after_seconds: None,
                counters: BTreeMap::new(),
                raw_evidence_hash: Some(crate::hash(raw.as_bytes())),
                error: None,
            })),
        }
    }

    #[test]
    fn provenance_binds_exact_bytes_and_never_infers_validity() {
        let mut record = rules_record();
        assert!(
            record
                .validate_authority()
                .unwrap()
                .valid_until_ns
                .is_none()
        );
        record.raw = Some("different response bytes".into());
        assert!(record.validate_authority().is_err());
        let mut record = rules_record();
        record.authority.as_mut().unwrap().request_started_ns = 31;
        assert!(record.validate_authority().is_err());
        let mut record = rules_record();
        record.kind = "server_time".into();
        assert!(record.validate_authority().is_err());
        let mut record = rules_record();
        record.authority = None;
        assert!(record.validate_authority().is_err());
    }

    #[test]
    fn failed_admission_has_no_dispatched_request_or_validity() {
        let mut record = rules_record();
        record.kind = "official_unavailable".into();
        record.raw = None;
        let authority = record.authority.as_mut().unwrap();
        authority.request_dispatched = false;
        authority.service_id = None;
        authority.status = None;
        authority.raw_evidence_hash = None;
        authority.error = Some("request admission timed out".into());
        record.validate_authority().unwrap();
        record.authority.as_mut().unwrap().valid_until_ns = Some(100);
        assert!(record.validate_authority().is_err());
        record.authority.as_mut().unwrap().valid_until_ns = None;
        record.authority.as_mut().unwrap().status = Some(200);
        assert!(record.validate_authority().is_err());
    }
}

#[cfg(test)]
mod restart_tests {
    use super::Restart;
    #[test]
    fn a_request_names_one_connection_and_never_reaches_a_later_one() {
        let restart = Restart::default();
        assert!(!restart.requested(0));
        assert!(restart.request(0));
        assert!(!restart.request(0), "repeated request is not new");
        assert!(restart.requested(0));
        // Its successor, connected before the backlog was judged, survives.
        assert!(!restart.requested(1));
        assert!(restart.request(1));
        assert!(restart.requested(1));
        // A late request for the old connection cannot revive or move it.
        assert!(!restart.request(0));
        assert!(!restart.requested(2));
    }
}
