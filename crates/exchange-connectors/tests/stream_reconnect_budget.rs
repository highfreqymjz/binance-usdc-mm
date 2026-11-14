//! The reconnect budget of the production stream worker, driven through its
//! injectable transport, REST snapshot and clock: a Binance public session
//! against loopback TLS WebSocket servers. `reconnects` bounds consecutive
//! unstable connections, not connections per process: planned rotations and
//! overload resubscriptions never consume it, and a connection that stayed
//! up past `reconnect_reset_after` clears it. The clock is a test clock that
//! only moves when the script moves it (or the worker waits on it), so no
//! test waits for real time. Loopback only: no venue host, no credentials,
//! no orders. Frames are the official documentation examples
//! (fixtures/binance/README.md), not live traffic.
use exchange_connectors::{
    Environment, Venue, network,
    rest::Response,
    stream::{self, CONNECTION_LIFETIME, Clock, Options, Record, Restart, Tuning},
};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use serde_json::{Value, json};
use std::{
    net::{SocketAddr, TcpListener},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tungstenite::Message;

const SYMBOL: &str = "BTCUSDC";
const LIFETIME: Duration = Duration::from_secs(1);
const RESET_AFTER: Duration = Duration::from_secs(10);

/// Moves only when told to, or when the worker waits on it.
struct TestClock {
    base: Instant,
    offset_ns: AtomicU64,
}
impl TestClock {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            offset_ns: AtomicU64::new(0),
        }
    }
    fn advance(&self, by: Duration) {
        self.offset_ns
            .fetch_add(u64::try_from(by.as_nanos()).unwrap(), Ordering::SeqCst);
    }
}
impl Clock for TestClock {
    fn now(&self) -> Instant {
        self.base + Duration::from_nanos(self.offset_ns.load(Ordering::SeqCst))
    }
    fn wait(&self, duration: Duration) {
        self.advance(duration);
    }
}

fn combined(raw: &str, stream: &str) -> String {
    let data: Value = serde_json::from_str(&raw.replace("BTCUSDT", SYMBOL)).unwrap();
    json!({"stream": stream, "data": data}).to_string()
}

/// Accepts connections forever; each streams its route's documentation
/// frames every 20 ms until the client goes away.
// The handshake callback's error type is tungstenite's own.
#[allow(clippy::result_large_err)]
fn serve() -> (SocketAddr, Arc<ClientConfig>) {
    let certificate =
        CertificateDer::from(include_bytes!("fixtures/tls/localhost.cert.der").to_vec());
    let key = PrivatePkcs8KeyDer::from(include_bytes!("fixtures/tls/localhost.key.der").to_vec());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    roots.add(certificate.clone()).unwrap();
    let client = Arc::new(
        ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let server = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key.into())
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(socket) = socket else { break };
            let server = server.clone();
            thread::spawn(move || {
                let stream = StreamOwned::new(ServerConnection::new(server).unwrap(), socket);
                let Ok(mut ws) = tungstenite::accept(stream) else {
                    return;
                };
                let frame = combined(
                    include_str!("fixtures/binance/bookTicker.json"),
                    "btcusdc@bookTicker",
                );
                for _ in 0..500 {
                    if ws.write(Message::Text(frame.clone().into())).is_err() || ws.flush().is_err()
                    {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });
        }
    });
    (address, client)
}

/// What one connection (by number) does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// The dial fails at once.
    Fail,
    /// Connects, gets its snapshot and lives to the planned rotation.
    Rotate,
    /// Connects, gets its snapshot, stays up past the reset bound, then drops.
    StableThenDrop,
    /// Connects, gets its snapshot, drops before the reset bound.
    ShortThenDrop,
    /// Connects; the service resubscribes it after an ingress overload.
    Overload,
    /// Connects; the service resubscribes it for another reason.
    Resubscribe,
}

struct Run {
    result: exchange_connectors::Result<()>,
    disconnects: Vec<(u32, String)>,
    connections: Vec<u32>,
}

/// Runs `script` (connection n does `script(n)`, `None` stops the worker
/// before connection n starts) with `reconnects`.
fn drive(reconnects: u32, script: impl Fn(u32) -> Option<Step> + Sync) -> Run {
    let (address, client) = serve();
    let clock = TestClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let restart = Restart::default();
    let overload = Restart::default();
    let current = AtomicU32::new(0);
    let disconnects = Mutex::new(Vec::new());
    let connections = Mutex::new(Vec::new());
    if script(0).is_none() {
        stop.store(true, Ordering::SeqCst);
    }
    let options = Options {
        broker: None,
        gate: None,
        venue: Venue::Binance,
        environment: Environment::Demo,
        symbol: SYMBOL.into(),
        timeout_ms: 5_000,
        maximum_bytes: 1 << 20,
        duration: None,
        reconnects,
        private: false,
        reference: false,
        origin: clock.base,
        base_ns: 1_000_000_000,
        restart: restart.clone(),
        overload: overload.clone(),
        stop: stop.clone(),
        tuning: Default::default(),
    };
    let tuning = Tuning {
        connection_lifetime: Some(LIFETIME),
        reconnect_reset_after: RESET_AFTER,
        ..Tuning::default()
    };
    let step = |n: u32| script(n).expect("the worker stopped before this connection");
    let rest = production_client(&options);
    let result = stream::run_with_clock(
        options,
        tuning,
        &clock,
        rest,
        None,
        |_host, path, timeout, maximum_bytes| {
            if step(current.load(Ordering::SeqCst)) == Step::Fail {
                return Err(network::ConnectError::Transport(
                    "scripted connect failure".into(),
                ));
            }
            network::connect_at(
                "localhost",
                path,
                address,
                client.clone(),
                timeout,
                maximum_bytes,
            )
        },
        |_, _| {
            Ok(Response {
                continuation_token: None,
                complete: true,
                status: 200,
                body: json!({"lastUpdateId": 158, "E": 1, "T": 1,
                    "bids": [["0.00230000", "5"]], "asks": [["0.00270000", "5"]]})
                .to_string()
                .into_bytes(),
                retry_after_seconds: None,
                counters: Default::default(),
            })
        },
        |record: Record| {
            let n = record.connection;
            connections.lock().unwrap().push(n);
            if record.kind == "disconnect" {
                disconnects.lock().unwrap().push((
                    n,
                    record.payload["reason"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                ));
                current.store(n + 1, Ordering::SeqCst);
                if script(n + 1).is_none() {
                    stop.store(true, Ordering::SeqCst);
                }
                return Ok(());
            }
            let snapshot = record
                .raw
                .as_deref()
                .is_some_and(|raw| raw.contains("lastUpdateId"));
            if !snapshot {
                return Ok(());
            }
            match step(n) {
                Step::Fail => unreachable!("a failed dial has no snapshot"),
                Step::Rotate => clock.advance(LIFETIME + Duration::from_millis(1)),
                Step::StableThenDrop => {
                    clock.advance(RESET_AFTER + Duration::from_secs(1));
                    return Err("scripted drop".into());
                }
                Step::ShortThenDrop => {
                    clock.advance(RESET_AFTER - Duration::from_secs(1));
                    return Err("scripted drop".into());
                }
                Step::Overload => {
                    overload.request(n);
                    restart.request(n);
                }
                Step::Resubscribe => {
                    restart.request(n);
                }
            }
            Ok(())
        },
    );
    Run {
        result,
        disconnects: disconnects.into_inner().unwrap(),
        connections: connections.into_inner().unwrap(),
    }
}

/// Connection numbers never go back, and each disconnect ends the next one.
fn assert_monotonic(run: &Run) {
    assert!(run.connections.windows(2).all(|w| w[0] <= w[1]));
    for (i, (n, _)) in run.disconnects.iter().enumerate() {
        assert_eq!(*n, u32::try_from(i).unwrap());
    }
}

#[test]
fn two_hundred_planned_rotations_never_exhaust_the_budget() {
    let run = drive(3, |n| (n < 200).then_some(Step::Rotate));
    run.result.as_ref().unwrap();
    assert_eq!(run.disconnects.len(), 200);
    assert!(
        run.disconnects
            .iter()
            .all(|(_, reason)| reason == CONNECTION_LIFETIME)
    );
    assert_monotonic(&run);
}

#[test]
fn rotations_neither_consume_nor_clear_the_budget() {
    // Three failures leave no room; rotations shorter than the reset bound
    // keep it so; the fourth failure exhausts it.
    let run = drive(3, |n| match n {
        0..3 => Some(Step::Fail),
        3..23 => Some(Step::Rotate),
        23 => Some(Step::Fail),
        _ => None,
    });
    let error = run.result.as_ref().unwrap_err();
    assert!(error.contains("reconnect budget"), "{error}");
    assert_eq!(run.disconnects.len(), 24);
    assert_monotonic(&run);
}

#[test]
fn four_immediate_failures_exhaust_three_reconnects() {
    let run = drive(3, |n| (n < 20).then_some(Step::Fail));
    let error = run.result.as_ref().unwrap_err();
    assert!(error.contains("scripted connect failure"), "{error}");
    assert!(error.contains("reconnect budget"), "{error}");
    assert_eq!(run.disconnects.len(), 4);
    assert_monotonic(&run);
}

#[test]
fn failures_between_long_stable_connections_never_exhaust_the_budget() {
    let run = drive(3, |n| {
        (n < 40).then_some(if n % 4 == 3 {
            Step::StableThenDrop
        } else {
            Step::Fail
        })
    });
    run.result.as_ref().unwrap();
    assert_eq!(run.disconnects.len(), 40);
    assert_monotonic(&run);
}

#[test]
fn a_connection_shorter_than_the_reset_bound_does_not_clear_the_budget() {
    let run = drive(3, |n| match n {
        0..3 => Some(Step::Fail),
        3 => Some(Step::ShortThenDrop),
        4..20 => Some(Step::Fail),
        _ => None,
    });
    assert!(
        run.result
            .as_ref()
            .unwrap_err()
            .contains("reconnect budget")
    );
    assert_eq!(run.disconnects.len(), 4);
    assert_monotonic(&run);
}

#[test]
fn overload_resubscriptions_are_left_to_the_overload_window() {
    // One failure fills a budget of one; overload resubscriptions (bounded
    // by the service's own window) do not add to it.
    let run = drive(1, |n| match n {
        0 => Some(Step::Fail),
        1..11 => Some(Step::Overload),
        _ => None,
    });
    run.result.as_ref().unwrap();
    assert_eq!(run.disconnects.len(), 11);
    assert_monotonic(&run);
    // Any other resubscription of an unstable connection counts.
    let run = drive(1, |n| match n {
        0 => Some(Step::Fail),
        1..20 => Some(Step::Resubscribe),
        _ => None,
    });
    assert!(
        run.result
            .as_ref()
            .unwrap_err()
            .contains("reconnect budget")
    );
    assert_eq!(run.disconnects.len(), 2);
    assert_monotonic(&run);
}

#[test]
fn the_reset_bound_must_be_positive() {
    let clock = TestClock::new();
    let options = Options {
        broker: None,
        gate: None,
        venue: Venue::Binance,
        environment: Environment::Demo,
        symbol: SYMBOL.into(),
        timeout_ms: 5_000,
        maximum_bytes: 1 << 20,
        duration: None,
        reconnects: 0,
        private: false,
        reference: false,
        origin: clock.base,
        base_ns: 1,
        restart: Default::default(),
        overload: Default::default(),
        stop: Arc::new(AtomicBool::new(false)),
        tuning: Default::default(),
    };
    let tuning = Tuning {
        reconnect_reset_after: Duration::ZERO,
        ..Tuning::default()
    };
    let rest = production_client(&options);
    let error = stream::run_with_clock(
        options,
        tuning,
        &clock,
        rest,
        None,
        |_, _, _, _| panic!("no dial with invalid tuning"),
        |_, _| panic!("no snapshot with invalid tuning"),
        |_| Ok(()),
    )
    .unwrap_err();
    assert_eq!(error, "invalid stream tuning");
}

/// Advances by a fixed step on every reading, so a connection that never
/// becomes ready still reaches its planned rotation without real waiting.
struct SteppingClock {
    base: Instant,
    offset_ns: AtomicU64,
}
impl Clock for SteppingClock {
    fn now(&self) -> Instant {
        let step = u64::try_from(Duration::from_millis(20).as_nanos()).unwrap();
        self.base + Duration::from_nanos(self.offset_ns.fetch_add(step, Ordering::SeqCst))
    }
    fn wait(&self, duration: Duration) {
        self.offset_ns.fetch_add(
            u64::try_from(duration.as_nanos()).unwrap(),
            Ordering::SeqCst,
        );
    }
}

#[test]
fn a_rotation_before_the_connection_is_ready_counts_against_the_budget() {
    // A Kraken public connection that is acknowledged and kept alive by
    // heartbeats but never sends its book snapshot: it reaches its planned
    // lifetime unready. Such rotations are unstable connections, so three
    // reconnects allow four of them and the worker then fails.
    let certificate =
        CertificateDer::from(include_bytes!("fixtures/tls/localhost.cert.der").to_vec());
    let key = PrivatePkcs8KeyDer::from(include_bytes!("fixtures/tls/localhost.key.der").to_vec());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    roots.add(certificate.clone()).unwrap();
    let client = Arc::new(
        ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let server = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key.into())
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(socket) = socket else { break };
            let server = server.clone();
            thread::spawn(move || {
                let stream = StreamOwned::new(ServerConnection::new(server).unwrap(), socket);
                let Ok(mut ws) = tungstenite::accept(stream) else {
                    return;
                };
                let frames = [
                    r#"{"event":"info","version":1}"#.to_owned(),
                    include_str!("../../../archive/kraken/protocol/book_subscribed.json")
                        .replace("PI_XBTUSD", "PF_XBTUSD"),
                ];
                for frame in frames {
                    if ws.write(Message::Text(frame.into())).is_err() {
                        return;
                    }
                }
                let heartbeat = include_str!("../../../archive/kraken/protocol/heartbeat.json");
                for _ in 0..1000 {
                    if ws.write(Message::Text(heartbeat.into())).is_err() || ws.flush().is_err() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            });
        }
    });
    let clock = SteppingClock {
        base: Instant::now(),
        offset_ns: AtomicU64::new(0),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let disconnects = Mutex::new(Vec::<String>::new());
    let options = Options {
        broker: None,
        gate: None,
        venue: Venue::Kraken,
        environment: Environment::Demo,
        symbol: "PF_XBTUSD".into(),
        timeout_ms: 5_000,
        maximum_bytes: 1 << 20,
        duration: None,
        reconnects: 3,
        private: false,
        reference: false,
        origin: clock.base,
        base_ns: 1_000_000_000,
        restart: Restart::default(),
        overload: Restart::default(),
        stop: stop.clone(),
        tuning: Default::default(),
    };
    let tuning = Tuning {
        connection_lifetime: Some(LIFETIME),
        reconnect_reset_after: RESET_AFTER,
        ..Tuning::default()
    };
    let rest = production_client(&options);
    let result = stream::run_with_clock(
        options,
        tuning,
        &clock,
        rest,
        None,
        |_host, path, timeout, maximum_bytes| {
            network::connect_at(
                "localhost",
                path,
                address,
                client.clone(),
                timeout,
                maximum_bytes,
            )
        },
        |_, _| panic!("a Kraken public connection takes no REST snapshot"),
        |record: Record| {
            assert_ne!(record.kind, "public", "no snapshot was ever sent");
            if record.kind == "disconnect" {
                let mut disconnects = disconnects.lock().unwrap();
                disconnects.push(
                    record.payload["reason"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                );
                // Bounds the run if unready rotations were (wrongly) free.
                if disconnects.len() >= 12 {
                    stop.store(true, Ordering::SeqCst);
                }
            }
            Ok(())
        },
    );
    let disconnects = disconnects.into_inner().unwrap();
    let error = result.unwrap_err();
    assert!(error.contains("reconnect budget"), "{error}");
    assert_eq!(disconnects.len(), 4, "{disconnects:?}");
    assert!(
        disconnects.iter().all(|r| r == CONNECTION_LIFETIME),
        "{disconnects:?}"
    );
}

/// The production REST client for a public session (never asked to send
/// here: the tests' dialers and snapshots stand in for the venue).
fn production_client(options: &stream::Options) -> exchange_connectors::rest::Client {
    exchange_connectors::rest::Client::new(
        options.venue,
        options.environment,
        Duration::from_millis(options.timeout_ms),
        options.maximum_bytes,
    )
    .unwrap()
}
