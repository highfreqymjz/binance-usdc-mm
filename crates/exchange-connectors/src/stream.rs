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
    collections::BTreeSet,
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
    pub kind: String,
    pub payload: serde_json::Value,
    #[serde(default)]
    pub raw: Option<String>,
}
/// Snapshots a Binance public connection may take again when its depth
/// snapshot is older than the stream (`U > lastUpdateId`), and the wait
/// before each.
const SNAPSHOT_REFETCHES: u32 = 5;
const SNAPSHOT_REFETCH_WAIT: Duration = Duration::from_millis(100);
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
    /// A read-only reference stream (`ConfigFile::reference_symbol`): the
    /// `bookTicker` of `symbol` only, no REST snapshot, ready at connect;
    /// its records are `reference`, `reference_heartbeat` and
    /// `reference_disconnect`. Never private.
    pub reference: bool,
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
}
/// Liveness and read-loop bounds of one stream worker.
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    /// Interval between client WebSocket pings.
    pub ping_interval: Duration,
    /// A connection is dead only after this long without any inbound frame
    /// (data, venue heartbeat, ping or pong). A quiet market is not silence.
    /// It also bounds how long a Kraken public connection may wait for its
    /// first book snapshot.
    pub silence_timeout: Duration,
    /// Frames read per wake-up before timers and the stop flag are re-checked.
    pub read_batch: usize,
    /// Planned end of every connection, ahead of the venue's own limit;
    /// `None` uses the venue default (`venue_connection_lifetime`).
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
    /// Waits about `duration` (the worker re-checks its stop flag between
    /// waits of at most 100 ms).
    fn wait(&self, duration: Duration);
}
/// The process's monotonic clock.
pub struct SystemClock;
impl Clock for SystemClock {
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
pub const CONNECTION_LIFETIME: &str = "planned rotation before the venue connection lifetime";
pub fn venue_connection_lifetime(venue: Venue) -> Option<Duration> {
    match venue {
        Venue::Binance => Some(BINANCE_CONNECTION_LIFETIME),
        Venue::Kraken => None,
    }
}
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
        .or(venue_connection_lifetime(options.venue));
    let private = options.private;
    let reference = options.reference;
    if reference && (private || options.venue != Venue::Binance) {
        return Err("a reference stream is public and Binance only".into());
    }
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
            kind: match kind {
                "disconnect" if private => "private_disconnect",
                "disconnect" if reference => "reference_disconnect",
                "public" if reference => "reference",
                "public_heartbeat" if reference => "reference_heartbeat",
                other => other,
            }
            .into(),
            payload,
            raw,
        })
    };
    let elapsed = || time.now().saturating_duration_since(started);
    let mut poll = mio::Poll::new().map_err(|e| e.to_string())?;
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
    // Consecutive unstable connections, bounded by `reconnects`.
    let mut unstable = 0u32;
    let mut attempt = 0u32;
    loop {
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
                if cli.venue == Venue::Binance {
                    let ticket =
                        crate::broker::permit(&options.broker, mm_core::service::Kind::ListenKey)?;
                    let result = client.binance_listen_key(
                        credentials.as_ref().ok_or("missing credentials")?,
                        None,
                    );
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
                    vec![cli.venue.private_websocket_route(cli.environment, None)?]
                }
            } else if reference {
                crate::validate_symbol(&cli.symbol)?;
                vec![(
                    cli.venue.websocket_host(cli.environment),
                    format!(
                        "/public/stream?streams={}@bookTicker",
                        cli.symbol.to_ascii_lowercase()
                    ),
                )]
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
            if cli.venue == Venue::Kraken {
                let feed = &mut links.first_mut().ok_or("no Kraken connection")?.feed;
                if let Some(c) = &credentials {
                    send(
                        feed,
                        tungstenite::Message::Text(c.challenge_request().to_string().into()),
                        &options.broker,
                    )?;
                } else {
                    // Book first: trade and ticker are requested only once the
                    // book snapshot arrived, so no market frame precedes it.
                    let request = serde_json::json!({"event":"subscribe","feed":"book","product_ids":[cli.symbol]});
                    send(
                        feed,
                        tungstenite::Message::Text(request.to_string().into()),
                        &options.broker,
                    )?;
                }
            } else if reference {
                // Top of book only: nothing to bridge, ready at connect.
                ready_at = Some(time.now());
            }
            // The Binance depth snapshot's lastUpdateId until the first
            // depth update bridges it (`U <= lastUpdateId <= u`).
            let mut bridge: Option<u64> = None;
            let mut refetches = 0u32;
            if !private && !reference && cli.venue == Venue::Binance {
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
                let body: serde_json::Value =
                    serde_json::from_slice(&snapshot.body).map_err(|_| "invalid snapshot")?;
                bridge = body["lastUpdateId"].as_u64();
                emit(
                    attempt,
                    "public",
                    body,
                    Some(String::from_utf8(snapshot.body).map_err(|_| "invalid snapshot UTF-8")?),
                    clock()?,
                )?;
            }
            if private && cli.venue == Venue::Binance {
                ready_at = Some(time.now());
                emit(
                    attempt,
                    "private_ready",
                    serde_json::json!({"authenticated":true}),
                    None,
                    clock()?,
                )?;
            }
            let mut subscriptions = BTreeSet::new();
            // Only a Kraken public connection waits for an in-band snapshot.
            let mut book_ready = private || cli.venue != Venue::Kraken;
            let mut last_renew = time.now();
            // The handshake may already have buffered frames that no readiness
            // event will announce: the first pass must not wait.
            let mut backlog = true;
            while elapsed() < deadline && !options.stop.load(Ordering::Relaxed) {
                let now = time.now();
                let mut wake = connected + lifetime.unwrap_or(Duration::MAX / 4);
                for link in &links {
                    wake = wake
                        .min(link.last_ping + tuning.ping_interval)
                        .min(link.last_message + tuning.silence_timeout);
                }
                if listen_key.is_some() {
                    wake = wake.min(last_renew + tuning.listen_key_renewal);
                }
                if !book_ready {
                    wake = wake.min(connected + tuning.silence_timeout);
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
                if lifetime
                    .is_some_and(|life| time.now().saturating_duration_since(connected) >= life)
                {
                    rotated = true;
                    return Err(CONNECTION_LIFETIME.into());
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
                        let message = match feed.read() {
                            Ok(message) => message,
                            Err(e) if network::pending(&e) => break,
                            Err(_) => return Err("websocket read failed".into()),
                        };
                        let receive_ns = clock()?;
                        read += 1;
                        link.last_message = time.now();
                        match message {
                            tungstenite::Message::Text(raw) => {
                                let v: serde_json::Value = serde_json::from_str(raw.as_str())
                                    .map_err(|_| "invalid websocket JSON")?;
                                if private && cli.venue == Venue::Kraken {
                                    if v["event"] == "challenge" {
                                        let challenge =
                                            v["message"].as_str().ok_or("missing challenge")?;
                                        for name in
                                            ["fills", "open_orders", "open_positions", "balances"]
                                        {
                                            let request = credentials
                                                .as_ref()
                                                .ok_or("missing credentials")?
                                                .kraken_subscription(name, challenge)?;
                                            send(
                                                feed,
                                                tungstenite::Message::Text(
                                                    request.to_string().into(),
                                                ),
                                                &options.broker,
                                            )?;
                                        }
                                        continue;
                                    }
                                    // Auth acknowledgements can echo keys and signatures: never archive them.
                                    if v.get("event").is_some() {
                                        if v["event"] == "subscribed" {
                                            if let Some(name) = v["feed"].as_str() {
                                                subscriptions.insert(name.to_owned());
                                            }
                                            if [
                                                "fills",
                                                "open_orders",
                                                "open_positions",
                                                "balances",
                                            ]
                                            .iter()
                                            .all(|name| subscriptions.contains(*name))
                                            {
                                                ready_at.get_or_insert_with(|| time.now());
                                                emit(
                                                    attempt,
                                                    "private_ready",
                                                    serde_json::json!({"authenticated":true}),
                                                    None,
                                                    receive_ns,
                                                )?;
                                            }
                                        }
                                        if matches!(
                                            v["event"].as_str(),
                                            Some("error" | "subscribed_failed")
                                        ) {
                                            return Err("private subscription rejected".into());
                                        }
                                        continue;
                                    }
                                }
                                if subscription_ended(&v) {
                                    return Err("subscription expired or rejected".into());
                                }
                                if !private && cli.venue == Venue::Kraken {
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
                                    if !book_ready && v["feed"] == "book_snapshot" {
                                        book_ready = true;
                                        ready_at = Some(time.now());
                                        for name in ["trade", "ticker"] {
                                            let request = serde_json::json!({"event":"subscribe","feed":name,"product_ids":[cli.symbol]});
                                            send(
                                                feed,
                                                tungstenite::Message::Text(
                                                    request.to_string().into(),
                                                ),
                                                &options.broker,
                                            )?;
                                        }
                                    }
                                }
                                // A snapshot older than the stream (the first
                                // update not dropped starts after its
                                // lastUpdateId, `U > lastUpdateId`) is taken
                                // again while the socket buffers, as the venue
                                // documents, instead of ending the connection:
                                // REST depth can lag the stream. Bounded.
                                if let Some(last) = bridge {
                                    let data = v.get("data").unwrap_or(&v);
                                    if data["e"] == "depthUpdate"
                                        && let (Some(first), Some(final_id)) =
                                            (data["U"].as_u64(), data["u"].as_u64())
                                        && final_id >= last
                                    {
                                        let mut last = last;
                                        while first > last && refetches < SNAPSHOT_REFETCHES {
                                            refetches += 1;
                                            std::thread::sleep(SNAPSHOT_REFETCH_WAIT);
                                            let ticket = crate::broker::permit(
                                                &options.broker,
                                                mm_core::service::Kind::PublicRead,
                                            )?;
                                            let result = snapshot(&client, &cli.symbol);
                                            crate::broker::finish(
                                                ticket,
                                                result.as_ref().is_ok_and(|r| r.complete),
                                                result.as_ref().ok().map(|r| r.status),
                                                result
                                                    .as_ref()
                                                    .ok()
                                                    .and_then(|r| r.retry_after_seconds),
                                            );
                                            let fresh = result?;
                                            if fresh.status != 200 || !fresh.complete {
                                                return Err("Binance snapshot unavailable".into());
                                            }
                                            let body: serde_json::Value =
                                                serde_json::from_slice(&fresh.body)
                                                    .map_err(|_| "invalid snapshot")?;
                                            last = body["lastUpdateId"]
                                                .as_u64()
                                                .ok_or("snapshot without lastUpdateId")?;
                                            emit(
                                                attempt,
                                                "public",
                                                body,
                                                Some(
                                                    String::from_utf8(fresh.body)
                                                        .map_err(|_| "invalid snapshot UTF-8")?,
                                                ),
                                                clock()?,
                                            )?;
                                        }
                                        // Bridged, or out of refetches (the
                                        // adapter then refuses the gap and the
                                        // connection is replaced, as before).
                                        bridge = None;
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
                // Acknowledgements and heartbeats do not restart the connection,
                // so a snapshot that never comes must.
                if !book_ready && now.saturating_duration_since(connected) > tuning.silence_timeout
                {
                    return Err("Kraken book snapshot timeout".into());
                }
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
#[cfg(test)]
mod session_link_tests;
