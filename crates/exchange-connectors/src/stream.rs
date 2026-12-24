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
    sync::{
        Arc,
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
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
        self.wake();
    }
    fn wake(&self) {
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
    Heartbeat { private: bool, depth: bool, round_trip_ns: Option<u64> },
    /// The connection ended, for `reason`.
    Ended { private: bool, reason: String },
}
impl Record {
    /// A decoded best quote.
    pub(crate) fn is_quote(&self) -> bool {
        matches!(&self.body, Body::Public(frame) if frame.event.as_ref()
            .is_ok_and(|event| matches!(event.content, protocol::market::Content::Ticker(_))))
    }
    /// A quote, or the mark event of the same shape, for queue tests.
    #[cfg(test)]
    pub(crate) fn sample(quote: bool, connection: u32, receive_ns: u64) -> Self {
        use protocol::market::{Content, Event, Source};
        let content = if quote {
            Content::Ticker(mm_core::facts::Ticker { bid: 1, bid_quantity: 1, ask: 2, ask_quantity: 1, receive_ns })
        } else { Content::Facts(Vec::new()) };
        let stream = if quote { mm_core::input::PublicStream::BookTicker } else { mm_core::input::PublicStream::Mark };
        Self { connection, receive_ns, sampled_receive_ns: None, wall_time_ns: None, body: Body::Public(Box::new(PublicFrame {
            evidence_sha256: String::new(),
            event: Ok(Event { source: Source { stream, native_sequence: receive_ns, event_ms: None, transaction_ms: None }, content }),
        })) }
    }
    /// The memory this record holds while queued: its own size, the boxed
    /// frame and every heap allocation of the decoded frame (vector and
    /// string capacities). The public decoder's inline facts require
    /// no auxiliary heap. Never serialize a second copy for admission.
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
                        protocol::market::Content::Trade(_) | protocol::market::Content::Ticker(_) => 0,
                        protocol::market::Content::Facts(facts) => {
                            use mm_core::input::Fact;
                            // Keep in sync with the mark decoder.
                            // A new heap-owning variant needs its own accounting.
                            if !facts.iter().all(|fact| matches!(fact,
                                Fact::OfficialMark(_) | Fact::ReferencePrice(_) | Fact::FundingForecast(_))) {
                                return u64::MAX;
                            }
                            facts.capacity().saturating_mul(size_of::<Fact>())
                        }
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
                                + optional(&p.amount) + optional(&p.entry_price) + optional(&p.isolated_wallet)).sum::<usize>()));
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
    pub private: bool,
    pub origin: Instant,
    pub base_ns: u64,
    pub restart: Restart,
    /// Connections whose next record could not be queued (set here). The
    /// resubscription after an overload waits for the gap declaration. It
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
    pub inflight: Arc<AtomicU64>,
    /// Immediate ping requests (see `PingNow`).
    pub ping_now: Option<PingNow>,
}
/// Liveness and read-loop bounds of one stream worker.
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    /// Stop and gate checks while no socket can signal readiness.
    pub control_interval: Duration,
    /// Interval between client WebSocket pings.
    pub ping_interval: Duration,
    /// A connection is dead only after this long without any inbound frame
    /// (data, venue heartbeat, ping or pong). A quiet market is not silence.
    /// It also bounds how long a public connection may wait for its first
    /// book snapshot.
    pub silence_timeout: Duration,
}
/// The venue grants an hour from creation or the last renewal.
const LISTEN_KEY_VALIDITY: Duration = Duration::from_secs(60 * 60);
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
    failed: Option<(String, Option<network::ConnectError>)>,
}

fn rest_throttle(status: u16, retry_after_seconds: Option<u64>) -> Option<network::ConnectError> {
    matches!(status, 418 | 429).then_some(network::ConnectError::Throttled { status, retry_after_seconds })
}

#[test]
fn rest_reconnect_respects_bans_and_cooldowns() {
    let delay = |status, retry| network::reconnect_delay(rest_throttle(status, retry).as_ref(), 1);
    assert_eq!(delay(429, Some(37)), Some(Duration::from_secs(37)));
    assert_eq!(delay(418, Some(37)), None);
    assert_eq!(delay(429, None), None);
    assert_eq!(delay(429, Some(0)), None);
    assert!(delay(503, None).is_some());
}

impl Keepalive {
    fn start(
        client: Client, credentials: &Credentials, key: String, broker: std::sync::Arc<crate::broker::Broker>,
        created: Instant, interval: Duration, wake: Option<PingNow>,
    ) -> Result<Self> {
        let credentials = credentials.clone();
        let shared = std::sync::Arc::new((std::sync::Mutex::new(KeepaliveState::default()), std::sync::Condvar::new()));
        let worker = std::sync::Arc::clone(&shared);
        std::thread::Builder::new()
            .name("listen-key".into())
            .spawn(move || {
                crate::model_lifecycle::placement::leave_event_core();
                let (lock, stopped) = &*worker;
                let mut due = created + interval;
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
                    let requested = Instant::now();
                    let mut throttle = None;
                    let renewed = (|| -> Result<()> {
                        let ticket = crate::broker::permit(&broker, mm_core::service::Kind::ListenKey)?;
                        let result = client.binance_listen_key(&credentials, Some(&key), |status, retry, counters| {
                            throttle = rest_throttle(status, retry);
                            ticket.finish_counted(status == 200, Some(status), retry, counters);
                        });
                        result.map(|_| ())
                    })();
                    if let Err(reason) = renewed {
                        lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner).failed = Some((reason, throttle));
                        if let Some(signal) = &wake { signal.wake(); }
                        return;
                    }
                    due = requested + interval;
                }
            })
            .map_err(|_| "listen-key keepalive could not start")?;
        Ok(Self { shared })
    }

    /// The keepalive's failure, once it failed.
    fn failed(&self) -> Option<(String, Option<network::ConnectError>)> {
        self.shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).failed.take()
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
/// One WebSocket of a worker session and its liveness clocks.
struct Link {
    feed: network::Feed,
    batch_receive_time: bool,
    depth: bool,
    last_message: Instant,
    last_ping: Instant,
    probes: std::collections::VecDeque<(u64, Instant)>,
    pending_since: Option<Instant>,
    messages: crate::broker::MessageWindow,
}
fn reader_order<T>(links: &mut [T], first: usize) -> impl Iterator<Item = &mut T> {
    let (left, right) = links.split_at_mut(first);
    right.iter_mut().chain(left.iter_mut())
}

#[test]
fn saturated_reader_rotation_keeps_every_registration_once() {
    let mut links = ["depth", "trades"];
    let mut first = 0;
    for expected in [["depth", "trades"], ["trades", "depth"], ["depth", "trades"]] {
        assert!(reader_order(&mut links, first).map(|s| *s).eq(expected));
        first = (first + 1) % links.len();
    }
    assert_eq!(links, ["depth", "trades"]);
    assert!(reader_order(&mut ["private"], 0).map(|s| *s).eq(["private"]));
}

/// A completed handshake does not mean the depth stream is publishing yet.
/// Keep the public socket FIFO intact until the first depth envelope arrives.
/// The suffix is only a wake hint. Scope and MarketAdapter still validate every
/// frame, including the snapshot overlap and subsequent parent sequence.
fn buffer_depth_start(
    feed: &mut network::Feed,
    poll: &mut mio::Poll,
    deadline: Instant,
    mut remaining: usize,
    stop: &AtomicBool,
    mut admit_pong: impl FnMut() -> Result<()>,
) -> Result<std::collections::VecDeque<tungstenite::Utf8Bytes>> {
    use tungstenite::Message;
    let mut events = mio::Events::with_capacity(1);
    let mut frames = std::collections::VecDeque::new();
    loop {
        if stop.load(Ordering::Relaxed) { return Err("stream stopped during depth setup".into()); }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() { return Err("depth startup timeout".into()); }
        match feed.read() {
            Ok(Message::Text(raw)) => {
                remaining = remaining.checked_sub(raw.len() + std::mem::size_of_val(&raw))
                    .ok_or("depth startup buffer exceeds message budget")?;
                let depth = raw.contains("@depth@100ms");
                frames.push_back(raw);
                if depth { return Ok(frames); }
            }
            Ok(Message::Ping(_)) => {
                admit_pong()?;
                if let Err(e) = feed.flush() && !network::pending(&e) {
                    return Err("startup pong write failed".into());
                }
            }
            Ok(Message::Close(_)) => return Err("websocket closed during depth setup".into()),
            Ok(_) => {}
            Err(e) if network::pending(&e) => network::wait_ready(poll, &mut events, Some(left))?,
            Err(_) => return Err("websocket read failed during depth setup".into()),
        }
    }
}

// Reverse SPSC rings retain only empty boxes. Prewarm one ingress
// segment per stream. Overflow boxes are released when the pool is full.
pub(crate) struct Reuse<T>(rtrb::Consumer<Box<T>>);
pub(crate) struct Return<T> {
    free: rtrb::Producer<Box<T>>,
    empty: fn() -> T,
}

fn pool<T>(slots: usize, empty: fn() -> T) -> (Reuse<T>, Return<T>) {
    let (mut free, receiver) = rtrb::RingBuffer::new(slots);
    for _ in 0..slots {
        let _ = free.push(Box::new(empty()));
    }
    (Reuse(receiver), Return { free, empty })
}

impl<T> Reuse<T> {
    fn pack(pool: &mut Option<&mut Self>, value: T) -> Box<T> {
        if let Some(mut slot) = pool.as_mut().and_then(|p| p.0.pop().ok()) {
            *slot = value;
            slot
        } else {
            Box::new(value)
        }
    }
}

impl<T> Return<T> {
    pub(crate) fn take(&mut self, mut slot: Box<T>) -> T {
        let value = std::mem::replace(&mut *slot, (self.empty)());
        let _ = self.free.push(slot);
        value
    }
}

pub(crate) fn public_pool(slots: usize) -> (Pool, Return<PublicFrame>) {
    let (reuse, give_back) = pool(slots, || PublicFrame {
        evidence_sha256: String::new(),
        event: Err(protocol::market::Reject::Frame(String::new())),
    });
    (Pool::Public(reuse), give_back)
}

pub(crate) fn private_pool(slots: usize) -> (Pool, Return<Result<PrivateEvidence>>) {
    let (reuse, give_back) = pool(slots, || Err(String::new()));
    (Pool::Private(reuse), give_back)
}

pub(crate) enum Pool {
    Public(Reuse<PublicFrame>),
    Private(Reuse<Result<PrivateEvidence>>),
}

/// The production session: the venue's REST client (depth snapshots and
/// Binance listen keys), the account credentials from the environment for
/// a private session, and the direct WebSocket dialer. The only place a
/// stream session reads credentials.
pub fn run(options: Options, mut callback: impl FnMut(Record) -> Result<()>) -> Result<()> {
    run_observed(options, |record,_| callback(record))
}

pub(crate) fn run_observed(
    options: Options,
    callback: impl FnMut(Record, Option<&[u8]>) -> Result<()>,
) -> Result<()> {
    run_inner(options, None, callback)
}

pub(crate) fn run_pooled(options: Options, pool: Pool, mut callback: impl FnMut(Record) -> Result<()>) -> Result<()> {
    run_inner(options, Some(pool), |record, _| callback(record))
}

fn run_inner(
    options: Options,
    mut pool: Option<Pool>,
    mut callback: impl FnMut(Record, Option<&[u8]>) -> Result<()>,
) -> Result<()> {
    let (mut public_pool, mut private_pool) = match &mut pool {
        Some(Pool::Public(p)) => (Some(p), None),
        Some(Pool::Private(p)) => (None, Some(p)),
        None => (None, None),
    };
    let tuning = options.tuning;
    let client = Client::new(
        options.binding.venue,
        options.binding.environment,
        Duration::from_millis(options.timeout_ms),
        options.maximum_bytes,
    )?;
    let credentials = if options.private {
        Some(Credentials::from_env()?)
    } else {
        None
    };
    if tuning.control_interval.is_zero() || tuning.ping_interval.is_zero()
        || tuning.silence_timeout.is_zero()
    {
        return Err("invalid stream tuning".into());
    }
    let private = options.private;
    let venue = options.binding.venue;
    options.binding.validate()?;
    let symbol = options.binding.contract.identity.instrument.as_str();
    let scope = Scope::new(
        &options.binding.contract.identity,
        *options.binding.contract.units(),
    );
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
                u64::try_from(Instant::now().saturating_duration_since(started).as_nanos())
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
        receive_wall_ns.set(Some(crate::rest::system_wall_ns()?));
        last_ns.set(ns);
        Ok(ns)
    };
    let mut emit = |connection: u32, body: Body, receive_ns: u64, raw:Option<&[u8]>| -> Result<()> {
        callback(Record {
            connection,
            receive_ns,
            sampled_receive_ns: sampled_receive_ns.get(),
            wall_time_ns: receive_wall_ns.get(),
            body,
        },raw)
    };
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
            if options.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            network::wait_ready(&mut poll, &mut gate_events, Some(tuning.control_interval))?;
        }
        if options.stop.load(Ordering::Relaxed) {
            break;
        }
        // Typed cause of this attempt's failure, when it decides the retry policy.
        let mut failure: Option<network::ConnectError> = None;
        // When the connection became ready: snapshot (or private subscription) in hand.
        let mut ready_at: Option<Instant> = None;
        // The connection ended at its planned rotation.
        let mut rotated = false;
        let session = (|| -> Result<()> {
            let connected = Instant::now();
            let mut listen_key = None;
            let routes = if private {
                let ticket =
                    crate::broker::permit(&options.broker, mm_core::service::Kind::ListenKey)?;
                let key = client.binance_listen_key(credentials.as_ref().ok_or("missing credentials")?, None,
                    |status, retry_after_seconds, counters| {
                        ticket.finish_counted(status == 200, Some(status), retry_after_seconds, counters);
                        failure = rest_throttle(status, retry_after_seconds);
                    })?;
                let route = venue.private_websocket_route(&key);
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
                let result = network::connect(
                    host,
                    path,
                    Duration::from_millis(cli.timeout_ms),
                    cli.maximum_bytes,
                );
                let throttle = result.as_ref().err().and_then(|e| e.throttle());
                ticket.finish(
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
                    last_message: Instant::now(),
                    last_ping: Instant::now(),
                    probes: Default::default(),
                    pending_since: None,
                    messages: crate::broker::MessageWindow::new(crate::binance_request_load::WS_MESSAGE_LIMIT),
                });
            }
            let mut buffered = std::collections::VecDeque::new();
            if !private {
                let depth = links.iter_mut().find(|link| link.depth).ok_or("missing public depth route")?;
                buffered = buffer_depth_start(
                    &mut depth.feed, &mut poll, depth.last_message + tuning.silence_timeout,
                    cli.maximum_bytes, &options.stop,
                    || options.broker.message(&mut depth.messages, false),
                )?;
                depth.last_message = Instant::now();
                let ticket =
                    crate::broker::permit(&options.broker, mm_core::service::Kind::PublicRead)?;
                let book = Client::prepare_query(Query::Book, symbol, None, None, None)?;
                let (_, snapshot) = client.query(book, None, crate::rest::system_wall_ms()?)?;
                ticket.finish_counted(snapshot.complete, Some(snapshot.status),
                        snapshot.retry_after_seconds, snapshot.counters.clone());
                failure = rest_throttle(snapshot.status, snapshot.retry_after_seconds);
                if snapshot.status != 200 || !snapshot.complete {
                    return Err("Binance snapshot unavailable".into());
                }
                ready_at = Some(Instant::now());
                // The snapshot is decoded here like any public frame.
                let frame = scope.snapshot(&snapshot.body)?;
                emit(attempt, Body::Public(Reuse::pack(&mut public_pool, frame)), clock(false)?,Some(&snapshot.body))?;
            }
            if private {
                ready_at = Some(Instant::now());
                emit(attempt, Body::PrivateReady, clock(false)?,None)?;
            }
            // Reserve the measured cost of rebuilding every link and snapshot,
            // plus time to detect a silent socket. Start at the first request.
            let lead = connected.elapsed().checked_add(tuning.silence_timeout)
                .ok_or("stream setup duration overflow")?;
            let lifetime = Duration::from_nanos(network::command::CONNECTION_LIFETIME_NS)
                .checked_sub(lead).filter(|v| *v > connected.elapsed())
                .ok_or("stream setup consumed connection lifetime")?;
            // The listen key is kept alive off this read loop (its keepalive
            // is a blocking REST request): stopped when the session ends.
            let keepalive = match &listen_key {
                Some(key) => Some(Keepalive::start(
                    client.clone(),
                    credentials.as_ref().ok_or("missing credentials")?,
                    key.clone(),
                    std::sync::Arc::clone(&options.broker),
                    connected,
                    LISTEN_KEY_VALIDITY.checked_sub(lead).filter(|v| !v.is_zero())
                        .ok_or("no time to renew listen key")? / 2,
                    options.ping_now.clone(),
                )?),
                None => None,
            };
            // The handshake may already have buffered frames that no readiness
            // event will announce: the first pass must not wait.
            let mut backlog = true;
            let mut first_link = 0usize;
            let connections = u32::try_from(links.len()).map_err(|_| "too many stream links")?;
            if connections == 0 { return Err("stream has no links".into()); }
            let registered = links.len() + usize::from(options.ping_now.is_some());
            let mut events = mio::Events::with_capacity(registered);
            while !options.stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                let mut wake = connected + lifetime;
                for link in &links {
                    wake = wake
                        .min(link.last_ping + tuning.ping_interval)
                        .min(link.last_message + tuning.silence_timeout);
                    if let Some(since) = link.pending_since {
                        wake = wake.min(since + Duration::from_millis(options.timeout_ms));
                    }
                }
                // A yielded socket can still have frames inside TLS or the
                // websocket decoder. Drain it without a zero-time poll. Every
                // pass still checks rotation, restart, keepalive and pings.
                if !backlog {
                    network::wait_ready(&mut poll, &mut events, Some(wake.saturating_duration_since(now)))?;
                    if let Some(index) = events.iter().filter(|e| e.is_readable())
                        .filter_map(|e| e.token().0.checked_sub(1)).find(|&i| i < links.len())
                    {
                        first_link = index;
                    }
                }
                if options.restart.requested(attempt) {
                    return Err("protocol recovery requested; fresh subscription required".into());
                }
                // The venue ends every connection at its lifetime; end it first,
                // at a moment of our choosing, and resubscribe from a snapshot.
                if Instant::now().saturating_duration_since(connected) >= lifetime {
                    rotated = true;
                    return Err(BINANCE_CONNECTION_LIFETIME_REASON.into());
                }
                // A failed keepalive (e.g. -1125, key unknown) ends the
                // connection: the next attempt creates a new key and the
                // private disconnect forces account reconciliation.
                if let Some((reason, throttle)) = keepalive.as_ref().and_then(Keepalive::failed) {
                    failure = throttle;
                    return Err(reason);
                }
                // Each socket is edge-triggered: read until WouldBlock, or the
                // rest of a burst waits for an unrelated later event.
                backlog = false;
                let share = wake.saturating_duration_since(Instant::now())
                    .min(tuning.control_interval) / connections;
                // Rotate the first reader after a saturated round. Preserve
                // socket registration tokens, per-link FIFO and probe state.
                for link in reader_order(&mut links, first_link) {
                    let feed = &mut link.feed;
                    let started = Instant::now();
                    let mut read = 0usize;
                    loop {
                        options.inflight.store(0, Ordering::SeqCst);
                        if crate::batch_due(started, read, share) {
                            backlog = true;
                            break;
                        }
                        let incoming = if link.depth && let Some(raw) = buffered.pop_front() {
                            Ok(tungstenite::Message::Text(raw))
                        } else {
                            feed.read()
                        };
                        let message = match incoming {
                            Ok(message) => message,
                            Err(e) if network::pending(&e) => break,
                            Err(_) => return Err("websocket read failed".into()),
                        };
                        let receive_ns = clock(link.batch_receive_time)?;
                        options.inflight.store(receive_ns.max(1), Ordering::SeqCst);
                        read += 1;
                        link.last_message = Instant::now();
                        match message {
                            // The one decode of a frame: from its bytes to the
                            // typed frame the service commits.
                            tungstenite::Message::Text(raw) if private => {
                                use protocol::private::Event;
                                let text = raw.as_str();
                                let evidence = match serde_json::from_str::<Event<'_>>(text) {
                                    Ok(Event::ListenKeyExpired) => {
                                        return Err("subscription expired".into());
                                    }
                                    Ok(event) => private::decode(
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
                                emit(attempt, Body::Private(Reuse::pack(&mut private_pool, evidence)), receive_ns,None)?;
                            }
                            tungstenite::Message::Text(raw) => {
                                let frame = scope.frame(raw.as_str(), receive_ns)?;
                                emit(attempt, Body::Public(Reuse::pack(&mut public_pool, frame)), receive_ns,Some(raw.as_bytes()))?;
                            }
                            tungstenite::Message::Close(_) => {
                                return Err("websocket closed".into());
                            }
                            tungstenite::Message::Ping(_) => {
                                // tungstenite queued the pong while reading;
                                // write it now (Binance: within 10 minutes).
                                options.broker.message(&mut link.messages, false)?;
                                let result = feed.flush();
                                if let Err(e) = result
                                    && !network::pending(&e)
                                {
                                    return Err("pong write failed".into());
                                }
                            }
                            tungstenite::Message::Pong(payload) => {
                                // A recovery ping can overtake an ordinary probe.
                                // Keep each nonce until its own pong or the stream
                                // silence deadline. Overwriting the last probe
                                // systematically drops slower round trips.
                                let round_trip_ns = link.probes.iter()
                                    .position(|(nonce, _)| payload.as_ref() == nonce.to_be_bytes().as_slice())
                                    .and_then(|i| link.probes.remove(i))
                                    .map(|(_, sent)| link.last_message.saturating_duration_since(sent))
                                    .filter(|elapsed| !elapsed.is_zero() && *elapsed < tuning.silence_timeout)
                                    .and_then(|elapsed| u64::try_from(elapsed.as_nanos()).ok());
                                emit(attempt, Body::Heartbeat { private, depth: link.depth, round_trip_ns }, receive_ns,None)?;
                            }
                            _ => {}
                        }
                    }
                }
                first_link = if backlog { (first_link + 1) % links.len() } else { 0 };
                let now = Instant::now();
                for link in &mut links {
                    if now.saturating_duration_since(link.last_message) >= tuning.silence_timeout {
                        return Err("websocket heartbeat timeout".into());
                    }
                }
                // The public book is ready once the REST snapshot above has
                // been emitted (a failed snapshot already ended the attempt);
                // Binance streams are named in the URL, nothing to subscribe.
                let ping_now = options.ping_now.as_ref().is_some_and(PingNow::take);
                for link in &mut links {
                    if ping_now
                        || now.saturating_duration_since(link.last_ping) >= tuning.ping_interval
                    {
                        // A ping the writer did not admit in time was never
                        // sent: skip it and try again next interval. The
                        // silence timeout still ends a dead connection. On
                        // Tokyo Live one slow WAL fsync dropped both streams.
                        match options.broker.message(&mut link.messages, true) {
                            Ok(()) => {
                                let sent = Instant::now();
                                let nonce = sent.saturating_duration_since(started).as_nanos() as u64;
                                let result = link.feed.send(tungstenite::Message::Ping(nonce.to_be_bytes().to_vec().into()));
                                // WouldBlock leaves the frame queued. Flush it under
                                // the existing write deadline without sending it twice.
                                if let Err(error) = result && !network::pending(&error) {
                                    return Err("websocket ping failed".into());
                                }
                                if private || link.batch_receive_time {
                                    while link.probes.front().is_some_and(|(_, at)|
                                        sent.saturating_duration_since(*at) >= tuning.silence_timeout)
                                    {
                                        link.probes.pop_front();
                                    }
                                    link.probes.push_back((nonce, sent));
                                }
                            }
                            Err(e) => eprintln!("websocket ping skipped: {e}"),
                        }
                        link.last_ping = Instant::now();
                    }
                    match link.feed.flush() {
                        Ok(()) => {
                            link.pending_since = None;
                        }
                        Err(e) if network::pending(&e) => {
                            link.pending_since.get_or_insert_with(Instant::now);
                        }
                        Err(_) => return Err("websocket flush failed".into()),
                    }
                    if let Some(since) = link.pending_since
                        && Instant::now().saturating_duration_since(since)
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
        options.inflight.store(0, Ordering::SeqCst);
        match session {
            Ok(()) => return Ok(()),
            Err(reason) => {
                emit(
                    attempt,
                    Body::Ended {
                        private,
                        reason: reason.clone(),
                    },
                    clock(false)?,None,
                )?;
                // A compliance halt (WebSocket or REST) ends the worker at once.
                if network::halt_notice().is_some() {
                    return Err(reason);
                }
                let ended = Instant::now();
                let stable = ready_at.is_some_and(|ready| {
                    ended.saturating_duration_since(ready) >= Duration::from_millis(crate::binance_request_load::WS_CONNECT_LIMIT.window_ms)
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
                } else if !planned && !overloaded && !crate::driver::budget_refused(&reason) {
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
                        && !options.stop.load(Ordering::Relaxed)
                    {
                        std::thread::sleep(tuning.control_interval);
                    }
                    if failure.is_none() {
                        continue;
                    }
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
                let until = Instant::now().checked_add(delay).ok_or("stream retry deadline overflow")?;
                while Instant::now() < until
                    && !options.stop.load(Ordering::Relaxed)
                {
                    std::thread::sleep(
                        until
                            .saturating_duration_since(Instant::now())
                            .min(tuning.control_interval),
                    );
                }
            }
        }
    }
    Ok(())
}
