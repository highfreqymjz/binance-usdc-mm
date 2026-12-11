//! Reusable bounded public/private stream worker. Credentials never enter records.
//! I/O is event-driven via mio::Poll; there is no fixed-interval polling sleep.
use crate::{
    Result,
    auth::Credentials,
    execution::Binding,
    hash, network,
    private::{self, PrivateEvidence},
    protocol::{
        self,
        market::{PublicFrame, Scope},
    },
    rest::{Client, Query},
};
use std::{
    cell::Cell,
    collections::VecDeque,
    sync::{
        Arc,
        Mutex,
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
    /// Everything the requester did before the request (a stream worker's
    /// queued records) is visible to whoever then sees it (`latest`).
    pub fn request(&self, connection: u32) -> bool {
        let wanted = u64::from(connection) + 1;
        self.0.fetch_max(wanted, Ordering::AcqRel) < wanted
    }
    /// Whether a restart of `connection` has been requested. Requests for
    /// earlier connections never match a later one.
    pub fn requested(&self, connection: u32) -> bool {
        self.0.load(Ordering::Acquire) > u64::from(connection)
    }
    /// The latest connection named by any request.
    pub fn latest(&self) -> Option<u32> {
        self.0
            .load(Ordering::Acquire)
            .checked_sub(1)
            .and_then(|c| u32::try_from(c).ok())
    }
}
/// Asks a stream worker to ping its connections now instead of at its next
/// interval. The account recovery waits, after its REST reads, for a private
/// frame that proves the stream alive after them; on a quiet account that
/// frame is the pong to the next client ping, up to one `ping_interval`
/// away. Requesting the ping when the reads end makes the wait one round
/// trip instead.
#[derive(Clone, Default)]
pub struct PingNow(Arc<PingNowState>);
#[derive(Default)]
struct PingNowState {
    requested: AtomicBool,
    /// Wakes the worker's poll; absent until the worker binds it.
    waker: Mutex<Option<Arc<mio::Waker>>>,
}
/// Poll token of the `PingNow` waker; socket tokens start at 1.
const PING_NOW_TOKEN: mio::Token = mio::Token(0);
impl PingNow {
    pub fn new() -> Self {
        Self::default()
    }
    /// Requests one immediate ping and wakes the worker.
    pub fn request(&self) {
        self.0.requested.store(true, Ordering::SeqCst);
        if let Ok(waker) = self.0.waker.lock()
            && let Some(waker) = waker.as_ref()
        {
            let _ = waker.wake();
        }
    }
    /// Whether a ping was requested since the last call.
    fn take(&self) -> bool {
        self.0.requested.swap(false, Ordering::SeqCst)
    }
    fn bind(&self, poll: &mio::Poll) -> Result<()> {
        let waker = mio::Waker::new(poll.registry(), PING_NOW_TOKEN).map_err(|e| e.to_string())?;
        *self.0.waker.lock().map_err(|_| "ping waker poisoned")? = Some(Arc::new(waker));
        Ok(())
    }
}
/// One thing a stream worker observed on one connection, in the order it
/// was read.
pub struct Record {
    pub connection: u32,
    pub receive_ns: u64,
    /// Monotonic time sampled before the worker enforces record order.
    pub sampled_receive_ns: Option<u64>,
    pub wall_time_ns: Option<u64>,
    pub body: Body,
}
/// What was observed. A venue frame is decoded here, on the worker, once:
/// the service receives the typed frame and never the frame's bytes.
pub enum Body {
    /// A public event or the depth snapshot.
    Public(Box<PublicFrame>),
    /// A user data event. `Err`: the frame is not valid evidence; the
    /// service halts on it as on any refused private frame.
    Private(Box<Result<PrivateEvidence>>),
    /// The private subscription is established.
    PrivateReady,
    /// A pong: the connection is alive.
    Heartbeat { private: bool, depth: bool },
    /// The connection ended, for `reason`.
    Ended { private: bool, reason: String },
}
impl Record {
    /// The memory this record holds while queued: its own size, the boxed
    /// frame and every heap allocation of the decoded frame (vector and
    /// string capacities; facts by their serialized size, which bounds the
    /// strings they own). Ingress admits records by these bytes, not by a
    /// uniform slot cost (`daemon::IngressBytes`).
    pub fn retained_bytes(&self) -> u64 {
        use std::mem::size_of;
        fn string(value: &String) -> usize { value.capacity() }
        fn optional(value: &Option<String>) -> usize { value.as_ref().map_or(0, string) }
        let body = match &self.body {
            Body::Public(frame) => {
                let event = match &frame.event {
                    Ok(event) => match &event.content {
                        protocol::market::Content::Snapshot { bids, asks }
                        | protocol::market::Content::Depth { bids, asks, .. } =>
                            (bids.capacity() + asks.capacity()) * size_of::<mm_core::facts::Level>(),
                        protocol::market::Content::Trade(_) => 0,
                        protocol::market::Content::Facts(facts) => facts.capacity() * size_of::<mm_core::input::Fact>()
                            + facts.iter().map(|fact| serde_json::to_vec(fact).map_or(usize::MAX / 4, |bytes| bytes.len()))
                                .fold(0usize, usize::saturating_add),
                    },
                    Err(protocol::market::Reject::Book(reason) | protocol::market::Reject::Frame(reason)) => string(reason),
                };
                size_of::<PublicFrame>() + string(&frame.evidence_sha256) + event
            }
            Body::Private(evidence) => size_of::<Result<PrivateEvidence>>() + match evidence.as_ref() {
                Ok(evidence) => {
                    let fills = evidence.fills.capacity() * size_of::<private::Fill>()
                        + evidence.fills.iter().map(|fill| string(&fill.external_id) + optional(&fill.client_id)
                            + string(&fill.exchange_order_id) + string(&fill.symbol) + optional(&fill.fee_currency)
                            + string(&fill.evidence_hash)).sum::<usize>();
                    let orders = evidence.orders.capacity() * size_of::<private::Order>()
                        + evidence.orders.iter().map(|order| optional(&order.client_id) + string(&order.exchange_order_id)
                            + string(&order.symbol) + string(&order.evidence_hash)).sum::<usize>();
                    let account = evidence.account.as_ref().map_or(0, |account| optional(&account.reason)
                        + account.balances.as_ref().map_or(0, |balances| balances.capacity() * size_of::<private::Balance>()
                            + balances.iter().map(|b| optional(&b.asset) + optional(&b.wallet) + optional(&b.change)).sum::<usize>())
                        + account.positions.as_ref().map_or(0, |positions| positions.capacity() * size_of::<private::Position>()
                            + positions.iter().map(|p| optional(&p.symbol) + optional(&p.position_side) + optional(&p.margin_type)
                                + optional(&p.amount) + optional(&p.entry_price)).sum::<usize>()));
                    fills + orders + account + string(&evidence.event) + string(&evidence.evidence_hash)
                        + optional(&evidence.update.execution) + optional(&evidence.update.status)
                }
                Err(reason) => string(reason),
            },
            Body::PrivateReady | Body::Heartbeat { .. } => 0,
            Body::Ended { reason, .. } => string(reason),
        };
        u64::try_from(size_of::<Self>().saturating_add(body)).unwrap_or(u64::MAX)
    }
}
impl Body {
    pub fn private(&self) -> bool {
        match self {
            Self::Public(_) => false,
            Self::Private(_) | Self::PrivateReady => true,
            Self::Heartbeat { private, .. } | Self::Ended { private, .. } => *private,
        }
    }
    /// The record's name in the run log.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Public(_) => "public",
            Self::Private(_) => "private",
            Self::PrivateReady => "private_ready",
            Self::Heartbeat { private: false, .. } => "public_heartbeat",
            Self::Heartbeat { private: true, .. } => "private_heartbeat",
            Self::Ended { private: false, .. } => "disconnect",
            Self::Ended { private: true, .. } => "private_disconnect",
        }
    }
}
pub struct Options {
    /// The venue, environment and contract of the session. Its instrument
    /// names the streams and its grids convert every frame.
    pub binding: Arc<Binding>,
    pub broker: Arc<crate::broker::Broker>,
    pub gate: Arc<AtomicBool>,
    pub timeout_ms: u64,
    pub maximum_bytes: usize,
    pub duration: Option<Duration>,
    pub private: bool,
    pub origin: Instant,
    pub base_ns: u64,
    pub restart: Restart,
    /// Connections whose next record could not be queued (set here). The
    /// resubscription after an overload never consumes `reconnects`: it
    /// fetches its snapshot through the broker's request budget, and the
    /// book stays invalid until it is applied (`daemon::PUBLIC_OVERLOAD_HALT`).
    pub overload: Restart,
    /// Overloaded connections whose gap the service has declared (set by the
    /// service). The worker resubscribes after an overload only then: until
    /// the service has applied that connection's queued records there is no
    /// room for a new subscription's, and connecting sooner would only spend
    /// CPU and request budget on a subscription that overloads again.
    pub declared: Restart,
    pub stop: Arc<AtomicBool>,
    /// Liveness bounds used by `run`.
    pub tuning: Tuning,
    /// Receive stamp of a frame read but not yet handed to the service
    /// (0: none in flight). The service never claims no-message silence at
    /// or after an in-flight stamp, so a frame stamped before a silence
    /// claim cannot arrive after it.
    pub inflight: Option<Arc<AtomicU64>>,
    /// Immediate ping requests (see `PingNow`).
    pub ping_now: Option<PingNow>,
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
/// back-off are measured on it. Socket readiness waits stay real.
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
/// The listen key's keepalive for one private session, on a thread of its
/// own: every `interval` it renews the key (a blocking REST request, kept
/// off the read loop), through the same broker permits. The first failure
/// is kept for the read loop (`failed`), which ends the connection; the
/// thread stops when the session drops it.
struct Keepalive {
    shared: std::sync::Arc<(std::sync::Mutex<KeepaliveState>, std::sync::Condvar)>,
}

#[derive(Default)]
struct KeepaliveState {
    stop: bool,
    failed: Option<String>,
}

impl Keepalive {
    fn start(
        client: Client, credentials: &Credentials, key: String, broker: std::sync::Arc<crate::broker::Broker>,
        interval: Duration,
    ) -> Result<Self> {
        let credentials = Credentials::new(credentials.key.clone(), credentials.secret.clone())?;
        let shared = std::sync::Arc::new((std::sync::Mutex::new(KeepaliveState::default()), std::sync::Condvar::new()));
        let worker = std::sync::Arc::clone(&shared);
        std::thread::Builder::new()
            .name("listen-key".into())
            .spawn(move || {
                crate::model_lifecycle::placement::leave_event_core();
                let (lock, stopped) = &*worker;
                let mut due = Instant::now() + interval;
                loop {
                    {
                        let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        while !state.stop {
                            let Some(left) = due.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) else { break };
                            state = stopped.wait_timeout(state, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
                        }
                        if state.stop {
                            return;
                        }
                    }
                    let renewed = (|| -> Result<()> {
                        let ticket = crate::broker::permit(&broker, mm_core::service::Kind::ListenKey)?;
                        let result = client.binance_listen_key(&credentials, Some(&key));
                        let status = result
                            .as_ref()
                            .err()
                            .and_then(|e| e.strip_prefix("listen-key HTTP "))
                            .and_then(|e| e.split_whitespace().next())
                            .and_then(|e| e.parse::<u16>().ok());
                        crate::broker::finish(ticket, result.is_ok(), status, None);
                        result.map(|_| ())
                    })();
                    if let Err(reason) = renewed {
                        lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner).failed = Some(reason);
                        return;
                    }
                    due = Instant::now() + interval;
                }
            })
            .map_err(|_| "listen-key keepalive could not start")?;
        Ok(Self { shared })
    }

    /// The keepalive's failure, once it failed.
    fn failed(&self) -> Option<String> {
        self.shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).failed.clone()
    }
}

impl Drop for Keepalive {
    fn drop(&mut self) {
        let (lock, stopped) = &*self.shared;
        lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner).stop = true;
        stopped.notify_all();
    }
}

/// Disconnect reason of a planned rotation.
pub const BINANCE_CONNECTION_LIFETIME_REASON: &str = "planned Binance connection rotation";
/// Binance USDⓈ-M WebSocket Market Streams, Connect: at most ten
/// client messages per second on one connection. These feed URLs carry
/// subscriptions in the path, leaving client ping/pong as normal writes.
const BINANCE_STREAM_MESSAGES_PER_SECOND: usize = 10;

#[derive(Default)]
struct StreamMessageWindow {
    admitted: VecDeque<Instant>,
}

impl StreamMessageWindow {
    fn admit(&mut self, now: Instant, answering_ping: bool) -> Result<()> {
        while self.admitted.front().is_some_and(|sent| {
            now.saturating_duration_since(*sent) >= Duration::from_secs(1)
        }) {
            self.admitted.pop_front();
        }
        // Leave room for a server ping before sending an optional probe.
        let limit = BINANCE_STREAM_MESSAGES_PER_SECOND - usize::from(!answering_ping);
        if self.admitted.len() >= limit {
            return Err("Binance stream connection message window full".into());
        }
        self.admitted.push_back(now);
        Ok(())
    }
}

/// One WebSocket of a worker session and its liveness clocks.
struct Link {
    feed: network::Feed,
    batch_receive_time: bool,
    depth: bool,
    last_message: Instant,
    last_ping: Instant,
    pending_since: Option<Instant>,
    messages: StreamMessageWindow,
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
        options.binding.venue,
        options.binding.environment,
        Duration::from_millis(options.timeout_ms),
        options.maximum_bytes,
    )?;
    let credentials = if options.private {
        Some(Credentials::from_env(options.binding.venue)?)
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
/// One stream worker on an injectable clock, with the session's REST client
/// (depth snapshots, Binance listen keys) and, for a private session, its
/// credentials. Neither is built or read here.
///
/// Connections are numbered from 0 and the number only grows: it names the
/// connection in every record and in `Restart` requests. Reconnection is
/// bounded by the venue's connection limit through the request budget, not by
/// a configured count; the consecutive unstable connections lengthen the
/// failure back-off. A connection ends unstable unless it was ready for at
/// least `Tuning::reconnect_reset_after`, which clears the count. A planned rotation of a ready connection, and a resubscription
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
    let venue = options.binding.venue;
    if client.venue != venue || client.environment != options.binding.environment {
        return Err("stream client does not match the session venue".into());
    }
    options.binding.validate()?;
    let symbol = options.binding.contract.identity.instrument.as_str();
    let scope = Scope::new(
        &options.binding.contract.identity,
        *options.binding.contract.units(),
    );
    if private != credentials.is_some() {
        return Err("a private session, and only a private session, takes credentials".into());
    }
    let deadline = options.duration.unwrap_or(Duration::MAX);
    let started = options.origin;
    let cli = &options;
    let last_ns = Cell::new(0u64);
    let sampled_receive_ns = Cell::new(None);
    let receive_wall_ns = Cell::new(None);
    // Trade batches preserve equal acquisition times. Their source sequence
    // supplies wire order separately from the observation clock.
    let clock = |batch_receive_time: bool| -> Result<u64> {
        let now = cli
            .base_ns
            .checked_add(
                u64::try_from(time.now().saturating_duration_since(started).as_nanos())
                    .map_err(|_| "stream clock overflow")?,
            )
            .ok_or("stream clock overflow")?;
        let previous = last_ns.get();
        let floor = if batch_receive_time {
            previous
        } else {
            previous.checked_add(1).ok_or("stream clock overflow")?
        };
        let ns = now.max(floor);
        sampled_receive_ns.set(Some(now));
        receive_wall_ns.set(time.wall_time_ns());
        last_ns.set(ns);
        Ok(ns)
    };
    let mut emit = |connection: u32, body: Body, receive_ns: u64| -> Result<()> {
        callback(Record {
            connection,
            receive_ns,
            sampled_receive_ns: sampled_receive_ns.get(),
            wall_time_ns: receive_wall_ns.get(),
            body,
        })
    };
    let elapsed = || time.now().saturating_duration_since(started);
    let mut poll = mio::Poll::new().map_err(|e| e.to_string())?;
    if let Some(ping_now) = &options.ping_now {
        ping_now.bind(&poll)?;
    }
    let mut gate_events = mio::Events::with_capacity(1);
    let mut unstable = 0u32;
    let mut attempt = 0u32;
    loop {
        // Wait for the gate to open, event-driven: bounded kernel wait instead of a
        // fixed-interval busy sleep. The gate AtomicBool cannot be registered with
        // mio, so we poll with a bounded timeout and re-check.
        while !options.gate.load(Ordering::Relaxed) {
            if options.stop.load(Ordering::Relaxed) || elapsed() >= deadline {
                return Ok(());
            }
            let _ = poll.poll(
                &mut gate_events,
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
                let route = venue.private_websocket_route(Some(&key))?;
                listen_key = Some(key);
                vec![route]
            } else {
                venue.public_websocket_routes(symbol)?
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
                    batch_receive_time: !private && path.contains("@aggTrade"),
                    depth: path.starts_with("/public/"),
                    last_message: time.now(),
                    last_ping: time.now(),
                    pending_since: None,
                    messages: StreamMessageWindow::default(),
                });
            }
            // The venue's lifetime runs from the connect, not the snapshot.
            let connected = time.now();
            if !private {
                // Sockets established before the REST snapshot: subsequent
                // reads include the updates buffered since.
                let ticket =
                    crate::broker::permit(&options.broker, mm_core::service::Kind::PublicRead)?;
                let result = snapshot(&client, symbol);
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
                // The snapshot is decoded here like any public frame.
                let frame = scope.snapshot(&snapshot.body)?;
                emit(attempt, Body::Public(Box::new(frame)), clock(false)?)?;
            }
            if private {
                ready_at = Some(time.now());
                emit(attempt, Body::PrivateReady, clock(false)?)?;
            }
            // The listen key is kept alive off this read loop (its keepalive
            // is a blocking REST request): stopped when the session ends.
            let keepalive = match &listen_key {
                Some(key) => Some(Keepalive::start(
                    client.clone(),
                    credentials.as_ref().ok_or("missing credentials")?,
                    key.clone(),
                    std::sync::Arc::clone(&options.broker),
                    tuning.listen_key_renewal,
                )?),
                None => None,
            };
            // The handshake may already have buffered frames that no readiness
            // event will announce: the first pass must not wait.
            let mut backlog = true;
            let registered = links.len() + usize::from(options.ping_now.is_some());
            let mut events = mio::Events::with_capacity(registered.max(1));
            while elapsed() < deadline && !options.stop.load(Ordering::Relaxed) {
                let now = time.now();
                let mut wake = connected + lifetime;
                for link in &links {
                    wake = wake
                        .min(link.last_ping + tuning.ping_interval)
                        .min(link.last_message + tuning.silence_timeout);
                }
                let read_timeout = if backlog {
                    Duration::ZERO
                } else {
                    wake.checked_duration_since(now)
                        .unwrap_or(Duration::from_millis(50))
                        .max(Duration::from_millis(10))
                };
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
                // A failed keepalive (e.g. -1125, key unknown) ends the
                // connection: the next attempt creates a new key and the
                // private disconnect forces account reconciliation.
                if let Some(reason) = keepalive.as_ref().and_then(Keepalive::failed) {
                    return Err(reason);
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
                        let receive_ns = clock(link.batch_receive_time)?;
                        if let Some(inflight) = &options.inflight {
                            inflight.store(receive_ns.max(1), Ordering::SeqCst);
                        }
                        read += 1;
                        link.last_message = time.now();
                        match message {
                            // The one decode of a frame: from its bytes to the
                            // typed frame the service commits.
                            tungstenite::Message::Text(raw) if private => {
                                use protocol::private::{Event, event_text};
                                let evidence = match event_text(raw.as_str())
                                    .and_then(|text| Ok((Event::parse(text)?, text)))
                                {
                                    Ok((Event::ListenKeyExpired, _)) => {
                                        return Err("subscription expired".into());
                                    }
                                    Ok((event, text)) => private::decode(
                                        &options.binding,
                                        &event,
                                        text,
                                        hash(raw.as_bytes()),
                                    ),
                                    // JSON, but not a user data event: the
                                    // parser's text names what it refused.
                                    Err(e) if e.is_data() => {
                                        Err(format!("invalid private frame: {e}"))
                                    }
                                    Err(_) => return Err("invalid websocket JSON".into()),
                                };
                                emit(attempt, Body::Private(Box::new(evidence)), receive_ns)?;
                            }
                            tungstenite::Message::Text(raw) => {
                                let frame = scope.frame(raw.as_str(), receive_ns)?;
                                emit(attempt, Body::Public(Box::new(frame)), receive_ns)?;
                            }
                            tungstenite::Message::Close(_) => {
                                return Err("websocket closed".into());
                            }
                            tungstenite::Message::Ping(_) => {
                                // tungstenite queued the pong while reading;
                                // write it now (Binance: within 10 minutes).
                                link.messages.admit(time.now(), true)?;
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
                                emit(attempt, Body::Heartbeat { private, depth: link.depth }, receive_ns)?;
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
                let ping_now = options.ping_now.as_ref().is_some_and(PingNow::take);
                for link in &mut links {
                    if ping_now
                        || now.saturating_duration_since(link.last_ping) > tuning.ping_interval
                    {
                        // A ping the writer did not admit in time was never
                        // sent: skip it and try again next interval. The
                        // silence timeout still ends a dead connection. On
                        // Tokyo Live one slow WAL fsync dropped both streams.
                        let ticket = link.messages.admit(time.now(), false).and_then(|()| {
                            crate::broker::permit(&options.broker, mm_core::service::Kind::WsMessage)
                        });
                        match ticket {
                            Ok(ticket) => {
                                let result = link.feed.send(tungstenite::Message::Ping(Vec::new().into()));
                                crate::broker::finish(ticket, result.is_ok(), None, None);
                                if result.is_err() {
                                    return Err("websocket ping failed: websocket write incomplete; \
                                        reconnect without replaying mutation".into());
                                }
                            }
                            Err(e) => eprintln!("websocket ping skipped: {e}"),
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
        // A frame read when the connection ended is never handed over; its
        // stamp must not hold the service's receive order or silence back.
        if let Some(inflight) = &options.inflight {
            inflight.store(0, Ordering::SeqCst);
        }
        match session {
            Ok(()) => return Ok(()),
            Err(reason) => {
                emit(
                    attempt,
                    Body::Ended {
                        private,
                        reason: reason.clone(),
                    },
                    clock(false)?,
                )?;
                // A compliance halt (WebSocket or REST) ends the worker at once.
                if network::halt_notice().is_some() {
                    return Err(reason);
                }
                let ended = time.now();
                let stable = ready_at.is_some_and(|ready| {
                    ended.saturating_duration_since(ready) >= tuning.reconnect_reset_after
                });
                // Bounded by the request budget of the snapshot instead.
                let overloaded = options.overload.requested(attempt);
                // A planned rotation of a ready connection is no failure: no
                // budget, no back-off. One that never became ready counts,
                // and one whose end overloaded waits for its gap like any
                // overload.
                let planned = rotated && ready_at.is_some() && !overloaded;
                let ended_attempt = attempt;
                if stable {
                    unstable = 0;
                } else if !planned && !overloaded {
                    unstable = unstable.saturating_add(1);
                }
                // No reconnect count: every attempt is admitted through the
                // venue's own connection limit (`Kind::WsConnect`, Binance's
                // 300 attempts per 5 minutes), and the failure back-off
                // grows with the consecutive unstable connections.
                attempt = attempt
                    .checked_add(1)
                    .ok_or("stream connection number overflow")?;
                if planned {
                    continue;
                }
                if overloaded {
                    // Resubscribe once the service has declared this
                    // connection's gap: its queued records are applied.
                    while !options.declared.requested(ended_attempt)
                        && elapsed() < deadline
                        && !options.stop.load(Ordering::Relaxed)
                    {
                        time.wait(Duration::from_millis(100));
                    }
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
