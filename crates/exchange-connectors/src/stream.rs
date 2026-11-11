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
}
impl Default for Tuning {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(15),
            silence_timeout: Duration::from_secs(45),
            read_batch: 256,
        }
    }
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
pub fn run(options: Options, callback: impl FnMut(Record) -> Result<()>) -> Result<()> {
    let tuning = options.tuning;
    run_with_transport(options, tuning, network::connect, callback)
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
    mut dial: impl FnMut(
        &str,
        &str,
        Duration,
        usize,
    ) -> std::result::Result<network::Feed, network::ConnectError>,
    mut callback: impl FnMut(Record) -> Result<()>,
) -> Result<()> {
    if tuning.ping_interval.is_zero() || tuning.silence_timeout.is_zero() || tuning.read_batch == 0
    {
        return Err("invalid stream tuning".into());
    }
    let cli = &options;
    let private = options.private;
    let client = Client::new(
        options.venue,
        options.environment,
        Duration::from_millis(options.timeout_ms),
        options.maximum_bytes,
    )?;
    let credentials = if private {
        Some(Credentials::from_env(cli.venue)?)
    } else {
        None
    };
    let deadline = options.duration.unwrap_or(Duration::MAX);
    let started = options.origin;
    let cli = &options;
    let last_ns = Cell::new(0u64);
    // Strictly increasing so same-instant frames keep their wire order.
    let clock = || -> Result<u64> {
        let now = cli
            .base_ns
            .checked_add(
                u64::try_from(started.elapsed().as_nanos()).map_err(|_| "stream clock overflow")?,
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
            kind: if kind == "disconnect" && private {
                "private_disconnect"
            } else {
                kind
            }
            .into(),
            payload,
            raw,
        })
    };
    let mut poll = mio::Poll::new().map_err(|e| e.to_string())?;
    // Wait for the gate to open, event-driven: bounded kernel wait instead of a
    // fixed-interval busy sleep. The gate AtomicBool cannot be registered with
    // mio, so we poll with a bounded timeout and re-check.
    let gate_token = mio::Token(0);
    while options
        .gate
        .as_ref()
        .is_some_and(|gate| !gate.load(Ordering::Relaxed))
    {
        if options.stop.load(Ordering::Relaxed) || started.elapsed() >= deadline {
            return Ok(());
        }
        let _ = poll.poll(
            &mut mio::Events::with_capacity(1),
            Some(Duration::from_millis(50)),
        );
    }
    for attempt in 0..=options.reconnects {
        if started.elapsed() >= deadline || options.stop.load(Ordering::Relaxed) {
            break;
        }
        // Typed cause of this attempt's failure, when it decides the retry policy.
        let mut failure: Option<network::ConnectError> = None;
        let session = (|| -> Result<()> {
            let (host, mut path) = cli.venue.websocket(cli.environment, &cli.symbol)?;
            let mut listen_key = None;
            if private && cli.venue == Venue::Binance {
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
                path = format!("/private/ws/{key}");
                listen_key = Some(key);
            }
            let ticket = crate::broker::permit(&options.broker, mm_core::service::Kind::WsConnect)?;
            let result = dial(
                host,
                &path,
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
            network::register(&poll, &mut feed, gate_token)?;
            if cli.venue == Venue::Kraken {
                if let Some(c) = &credentials {
                    send(
                        &mut feed,
                        tungstenite::Message::Text(c.challenge_request().to_string().into()),
                        &options.broker,
                    )?;
                } else {
                    // Book first: trade and ticker are requested only once the
                    // book snapshot arrived, so no market frame precedes it.
                    let request = serde_json::json!({"event":"subscribe","feed":"book","product_ids":[cli.symbol]});
                    send(
                        &mut feed,
                        tungstenite::Message::Text(request.to_string().into()),
                        &options.broker,
                    )?;
                }
            } else if !private {
                // Socket established before REST snapshot: subsequent reads include buffered updates.
                let ticket =
                    crate::broker::permit(&options.broker, mm_core::service::Kind::PublicRead)?;
                let result = client.query(Query::Book, &cli.symbol, None, now_ms()?, None);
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
                emit(
                    attempt,
                    "public",
                    serde_json::from_slice(&snapshot.body).map_err(|_| "invalid snapshot")?,
                    Some(String::from_utf8(snapshot.body).map_err(|_| "invalid snapshot UTF-8")?),
                    clock()?,
                )?;
            }
            if private && cli.venue == Venue::Binance {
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
            let connected = Instant::now();
            let mut last_message = Instant::now();
            let mut last_ping = Instant::now();
            let mut last_renew = Instant::now();
            let mut pending_since: Option<Instant> = None;
            // The handshake may already have buffered frames that no readiness
            // event will announce: the first pass must not wait.
            let mut backlog = true;
            while started.elapsed() < deadline && !options.stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                let next_ping = last_ping + tuning.ping_interval;
                let next_renew = listen_key
                    .as_ref()
                    .map(|_| last_renew + Duration::from_secs(1800));
                let mut wake = next_ping
                    .min(next_renew.unwrap_or(next_ping))
                    .min(last_message + tuning.silence_timeout);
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
                if let Some(key) = &listen_key
                    && last_renew.elapsed() > Duration::from_secs(1800)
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
                    result?;
                    last_renew = Instant::now();
                }
                // The socket is edge-triggered: read until WouldBlock, or the
                // rest of a burst waits for an unrelated later event.
                backlog = false;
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
                    last_message = Instant::now();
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
                                            &mut feed,
                                            tungstenite::Message::Text(request.to_string().into()),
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
                                        if ["fills", "open_orders", "open_positions", "balances"]
                                            .iter()
                                            .all(|name| subscriptions.contains(*name))
                                        {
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
                            if v["e"] == "listenKeyExpired"
                                || matches!(
                                    v["event"].as_str(),
                                    Some("error" | "subscribed_failed")
                                )
                            {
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
                                    for name in ["trade", "ticker"] {
                                        let request = serde_json::json!({"event":"subscribe","feed":name,"product_ids":[cli.symbol]});
                                        send(
                                            &mut feed,
                                            tungstenite::Message::Text(request.to_string().into()),
                                            &options.broker,
                                        )?;
                                    }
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
                        tungstenite::Message::Close(_) => return Err("websocket closed".into()),
                        tungstenite::Message::Ping(_) => {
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
                if last_message.elapsed() > tuning.silence_timeout {
                    return Err("websocket heartbeat timeout".into());
                }
                // Acknowledgements and heartbeats do not restart the connection,
                // so a snapshot that never comes must.
                if !book_ready && connected.elapsed() > tuning.silence_timeout {
                    return Err("Kraken book snapshot timeout".into());
                }
                if last_ping.elapsed() > tuning.ping_interval {
                    match send(
                        &mut feed,
                        tungstenite::Message::Ping(Vec::new().into()),
                        &options.broker,
                    ) {
                        Ok(()) => {}
                        Err(_) => return Err("websocket ping failed".into()),
                    }
                    last_ping = Instant::now();
                }
                match feed.flush() {
                    Ok(()) => {
                        pending_since = None;
                    }
                    Err(e) if network::pending(&e) => {
                        pending_since.get_or_insert_with(Instant::now);
                    }
                    Err(_) => return Err("websocket flush failed".into()),
                }
                if let Some(since) = pending_since
                    && since.elapsed() >= Duration::from_millis(options.timeout_ms)
                {
                    return Err("pending socket write deadline exceeded".into());
                }
            }
            drop(feed);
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
                // A compliance halt (WebSocket or REST) ends the worker at once;
                // 418 stops it and 429 waits out the venue's cool-down.
                let delay = network::reconnect_delay(failure.as_ref(), attempt)
                    .filter(|_| network::halt_notice().is_none());
                let Some(delay) = delay.filter(|_| attempt != options.reconnects) else {
                    return Err(reason);
                };
                let until = Instant::now() + delay;
                while Instant::now() < until
                    && started.elapsed() < deadline
                    && !options.stop.load(Ordering::Relaxed)
                {
                    let _ = poll.poll(
                        &mut mio::Events::with_capacity(1),
                        Some(
                            until
                                .saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(100)),
                        ),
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
