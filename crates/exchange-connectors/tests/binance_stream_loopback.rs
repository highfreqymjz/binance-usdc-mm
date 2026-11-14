//! The production stream worker on a Binance public session against loopback
//! TLS WebSocket servers: both documented routes, the REST snapshot (injected)
//! and the planned rotation before the 24-hour connection limit. Loopback
//! only: no venue host, no credentials, no orders. Frames are the official
//! documentation examples (fixtures/binance/README.md), not live traffic.
use exchange_connectors::{
    Environment, Venue, network,
    rest::Response,
    stream::{self, CONNECTION_LIFETIME, Options, Record, Tuning},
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
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tungstenite::{
    Message,
    handshake::server::{Request, Response as HandshakeResponse},
};

const SYMBOL: &str = "BTCUSDC";

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("fixtures/binance/", $name, ".json"))
    };
}

fn combined(raw: &str, stream: &str) -> String {
    let data: Value =
        serde_json::from_str(&raw.replace("BTCUSDT", SYMBOL).replace("BNBUSDT", SYMBOL)).unwrap();
    json!({"stream": stream, "data": data}).to_string()
}

/// Accepts connections forever; each one streams the frames of its route
/// every 20 ms until the client goes away. Returns the paths it was asked for.
// The handshake callback's error type is tungstenite's own.
#[allow(clippy::result_large_err)]
fn serve() -> (SocketAddr, Arc<ClientConfig>, Arc<Mutex<Vec<String>>>) {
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
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = paths.clone();
    thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(socket) = socket else { break };
            let server = server.clone();
            let seen = seen.clone();
            thread::spawn(move || {
                let stream = StreamOwned::new(ServerConnection::new(server).unwrap(), socket);
                let mut path = String::new();
                let Ok(mut ws) = tungstenite::accept_hdr(
                    stream,
                    |request: &Request, response: HandshakeResponse| {
                        path = request.uri().to_string();
                        Ok(response)
                    },
                ) else {
                    return;
                };
                seen.lock().unwrap().push(path.clone());
                let frames = if path.starts_with("/public/") {
                    vec![
                        combined(fixture!("depthUpdate"), "btcusdc@depth@100ms"),
                        combined(fixture!("bookTicker"), "btcusdc@bookTicker"),
                    ]
                } else {
                    vec![
                        combined(fixture!("markPriceUpdate"), "btcusdc@markPrice@1s"),
                        combined(fixture!("aggTrade"), "btcusdc@aggTrade"),
                    ]
                };
                for _ in 0..500 {
                    for frame in &frames {
                        if ws.write(Message::Text(frame.clone().into())).is_err() {
                            return;
                        }
                    }
                    if ws.flush().is_err() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });
        }
    });
    (address, client, paths)
}

struct Run {
    result: exchange_connectors::Result<()>,
    records: Vec<Record>,
    snapshots: usize,
}

fn run(tuning: Tuning, reconnects: u32, done: impl Fn(&[Record]) -> bool) -> (Run, Vec<String>) {
    let (address, client, paths) = serve();
    let stop = Arc::new(AtomicBool::new(false));
    let records = Mutex::new(Vec::new());
    let snapshots = AtomicUsize::new(0);
    let options = Options {
        broker: None,
        gate: None,
        venue: Venue::Binance,
        environment: Environment::Demo,
        symbol: SYMBOL.into(),
        timeout_ms: 5_000,
        maximum_bytes: 1 << 20,
        duration: Some(Duration::from_secs(10)),
        reconnects,
        private: false,
        reference: false,
        origin: Instant::now(),
        base_ns: 1_000_000_000,
        restart: Default::default(),
        overload: Default::default(),
        stop: stop.clone(),
        tuning: Default::default(),
    };
    let result = stream::run_with_io(
        options,
        tuning,
        |host, path, timeout, maximum_bytes| {
            assert_eq!(host, "demo-fstream.binance.com");
            network::connect_at(
                "localhost",
                path,
                address,
                client.clone(),
                timeout,
                maximum_bytes,
            )
        },
        |_, symbol| {
            assert_eq!(symbol, SYMBOL);
            snapshots.fetch_add(1, Ordering::SeqCst);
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
        |record| {
            let mut records = records.lock().unwrap();
            records.push(record);
            if done(&records) {
                stop.store(true, Ordering::SeqCst);
            }
            Ok(())
        },
    );
    let paths = paths.lock().unwrap().clone();
    (
        Run {
            result,
            records: records.into_inner().unwrap(),
            snapshots: snapshots.into_inner(),
        },
        paths,
    )
}

fn event(r: &Record) -> Option<String> {
    let raw: Value = serde_json::from_str(r.raw.as_deref()?).ok()?;
    let v = raw.get("data").unwrap_or(&raw);
    v["e"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| v.get("lastUpdateId").map(|_| "snapshot".into()))
}

#[test]
fn one_session_reads_both_documented_routes_after_its_snapshot() {
    let (run, paths) = run(Tuning::default(), 0, |records| {
        ["depthUpdate", "bookTicker", "markPriceUpdate", "aggTrade"]
            .iter()
            .all(|e| records.iter().any(|r| event(r).as_deref() == Some(*e)))
    });
    run.result.unwrap();
    let mut paths = paths;
    paths.sort();
    assert_eq!(
        paths,
        [
            "/market/stream?streams=btcusdc@aggTrade/btcusdc@markPrice@1s",
            "/public/stream?streams=btcusdc@depth@100ms/btcusdc@bookTicker",
        ]
    );
    assert_eq!(run.snapshots, 1);
    // The snapshot record precedes every streamed frame of the session.
    assert_eq!(event(&run.records[0]).as_deref(), Some("snapshot"));
    assert!(run.records.iter().all(|r| r.kind == "public"));
    assert!(run.records.iter().all(|r| r.connection == 0));
}

#[test]
fn a_session_is_rotated_before_the_venue_lifetime_and_resnapshots() {
    let lifetime = Duration::from_millis(400);
    let tuning = Tuning {
        connection_lifetime: Some(lifetime),
        ..Tuning::default()
    };
    let (run, paths) = run(tuning, 1, |records| {
        records
            .iter()
            .any(|r| r.connection == 1 && event(r).as_deref() == Some("markPriceUpdate"))
    });
    run.result.unwrap();
    // Both routes of both sessions, one snapshot each.
    assert_eq!(paths.len(), 4);
    assert_eq!(run.snapshots, 2);
    let disconnects: Vec<_> = run
        .records
        .iter()
        .filter(|r| r.kind == "disconnect")
        .collect();
    assert_eq!(disconnects.len(), 1);
    assert_eq!(disconnects[0].connection, 0);
    assert_eq!(disconnects[0].payload["reason"], CONNECTION_LIFETIME);
    let second: Vec<_> = run.records.iter().filter(|r| r.connection == 1).collect();
    assert_eq!(event(second[0]).as_deref(), Some("snapshot"));
    // The venue default rotates Binance only, and before 24 hours.
    let binance = stream::venue_connection_lifetime(Venue::Binance).unwrap();
    assert!(binance < Duration::from_secs(24 * 3600));
    assert!(stream::venue_connection_lifetime(Venue::Kraken).is_none());
}
