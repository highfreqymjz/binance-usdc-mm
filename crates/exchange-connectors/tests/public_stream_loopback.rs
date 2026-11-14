//! Drives the production stream worker against a loopback TLS WebSocket
//! server. Loopback only: no venue host, no credentials, no orders.
use exchange_connectors::{
    Environment, Venue,
    execution::Binding,
    network,
    session::Session,
    stream::{self, Options, Record, Tuning},
};
use mm_core::engine::{Config, Engine};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use serde_json::{Value, json};
use std::{
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};

type Server = WebSocket<StreamOwned<ServerConnection, TcpStream>>;

const SYMBOL: &str = "PF_XBTUSD";
const BASE_NS: u64 = 1_000_000_000;

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("../../../archive/kraken/protocol/", $name, ".json"))
    };
}

/// Starts a one-connection server; returns its address, the client trust
/// configuration and the server thread.
fn serve(
    script: impl FnOnce(&mut Server) + Send + 'static,
) -> (SocketAddr, Arc<ClientConfig>, JoinHandle<()>) {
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
    let worker = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let stream = StreamOwned::new(ServerConnection::new(server).unwrap(), socket);
        let mut ws = tungstenite::accept(stream).unwrap();
        script(&mut ws);
    });
    (address, client, worker)
}

fn request(ws: &mut Server) -> Value {
    match ws.read().unwrap() {
        Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        other => panic!("unexpected client message: {other:?}"),
    }
}

fn text(ws: &mut Server, raw: &str) {
    ws.write(Message::Text(raw.to_owned().into())).unwrap();
}

struct Run {
    result: exchange_connectors::Result<()>,
    records: Vec<(Record, Instant)>,
    origin: Instant,
}

/// Runs the public Kraken worker until `done` says the collected records are
/// complete, the worker fails, or ten seconds pass.
fn run(
    address: SocketAddr,
    client: Arc<ClientConfig>,
    tuning: Tuning,
    done: impl Fn(&[(Record, Instant)]) -> bool,
) -> Run {
    let stop = Arc::new(AtomicBool::new(false));
    let records = Mutex::new(Vec::new());
    let origin = Instant::now();
    let options = Options {
        broker: None,
        gate: None,
        venue: Venue::Kraken,
        environment: Environment::Demo,
        symbol: SYMBOL.into(),
        timeout_ms: 5_000,
        maximum_bytes: 1 << 20,
        duration: Some(Duration::from_secs(10)),
        reconnects: 0,
        private: false,
        reference: false,
        origin,
        base_ns: BASE_NS,
        restart: Default::default(),
        overload: Default::default(),
        stop: stop.clone(),
        tuning: Default::default(),
    };
    let result = stream::run_with_transport(
        options,
        tuning,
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
        |record| {
            let mut records = records.lock().unwrap();
            records.push((record, Instant::now()));
            if done(&records) {
                stop.store(true, Ordering::Relaxed);
            }
            Ok(())
        },
    );
    Run {
        result,
        records: records.into_inner().unwrap(),
        origin,
    }
}

fn count(records: &[(Record, Instant)], kind: &str) -> usize {
    records.iter().filter(|(r, _)| r.kind == kind).count()
}

#[test]
fn burst_is_drained_in_bounded_time_and_startup_frames_do_not_restart() {
    const DELTAS: u64 = 300;
    // snapshot + trade_snapshot + deltas + ticker + trade
    const PUBLIC: usize = DELTAS as usize + 4;
    let (burst_tx, burst_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let (address, client, server) = serve(move |ws| {
        let first = request(ws);
        assert_eq!(
            first,
            json!({"event":"subscribe","feed":"book","product_ids":[SYMBOL]})
        );
        // Nothing but the book is requested before its snapshot exists.
        ws.get_ref()
            .sock
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        assert!(ws.read().is_err(), "early non-book subscription");
        ws.get_ref()
            .sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // Connection notice (not in the official samples; any `event` frame is
        // handled alike), then the acknowledgement, then the snapshot.
        text(ws, r#"{"event":"info","version":1}"#);
        text(ws, fixture!("book_subscribed"));
        text(ws, fixture!("book_snapshot"));
        ws.flush().unwrap();
        let mut feeds = [request(ws), request(ws)].map(|r| {
            assert_eq!(r["event"], "subscribe");
            assert_eq!(r["product_ids"], json!([SYMBOL]));
            r["feed"].as_str().unwrap().to_owned()
        });
        feeds.sort();
        assert_eq!(feeds, ["ticker", "trade"]);
        text(ws, fixture!("trade_subscribed"));
        text(ws, fixture!("trade_snapshot"));
        text(ws, fixture!("ticker_subscribed"));
        ws.flush().unwrap();
        thread::sleep(Duration::from_millis(100));
        // One burst: every frame is buffered, then written at once.
        for i in 1..=DELTAS {
            let delta = json!({"feed":"book","product_id":SYMBOL,"side":"buy",
                "seq":326_072_249u64 + i,"price":34892.5,"qty":i,"timestamp":1612269825817u64});
            text(ws, &delta.to_string());
        }
        text(ws, fixture!("ticker"));
        text(ws, fixture!("trade"));
        ws.flush().unwrap();
        burst_tx.send(Instant::now()).unwrap();
        // Stay silent and connected, like a feed with nothing more to say.
        let _ = done_rx.recv_timeout(Duration::from_secs(10));
    });
    // Restart requests name a connection (stream::Restart); none names this one.
    let run = run(address, client, Tuning::default(), |records| {
        count(records, "public") == PUBLIC
    });
    let burst = burst_rx.recv().unwrap();
    done_tx.send(()).unwrap();
    server.join().unwrap();
    run.result.unwrap();
    let records = run.records;
    assert_eq!(count(&records, "disconnect"), 0);
    assert_eq!(count(&records, "public"), PUBLIC);
    // info + three acknowledgements
    assert_eq!(count(&records, "public_heartbeat"), 4);

    // Everything before the snapshot is transport evidence only.
    let snapshot = records
        .iter()
        .position(|(r, _)| r.kind == "public")
        .unwrap();
    assert_eq!(records[snapshot].0.payload["feed"], "book_snapshot");
    assert_eq!(snapshot, 2);

    // The whole burst is delivered promptly, not one frame per timer tick.
    let last = records.last().unwrap();
    assert_eq!(last.0.payload["feed"], "trade");
    let lag = last.1.saturating_duration_since(burst);
    assert!(lag < Duration::from_secs(3), "burst delivery took {lag:?}");

    // Receive stamps: strictly increasing, taken before delivery, and the
    // burst's stamps lie within the burst's own delivery window.
    for pair in records.windows(2) {
        assert!(pair[0].0.receive_ns < pair[1].0.receive_ns);
    }
    let ns = |at: Instant| BASE_NS + u64::try_from((at - run.origin).as_nanos()).unwrap();
    for (record, delivered) in &records {
        assert!(record.receive_ns <= ns(*delivered));
    }
    let first_delta = &records[records.len() - PUBLIC + 2];
    assert_eq!(first_delta.0.payload["seq"], 326_072_250u64);
    assert!(last.0.receive_ns - first_delta.0.receive_ns < 1_000_000_000);

    // Fed to a session in order, no record meets the daemon's restart condition.
    let service: Value = serde_json::from_str(include_str!(
        "../../../archive/kraken/examples/kraken-service.json"
    ))
    .unwrap();
    let binding: Binding = serde_json::from_value(service["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(service["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("wal"), config, 1 << 20).unwrap();
    let mut session = Session::new(binding, &engine, Default::default()).unwrap();
    for (record, _) in &records {
        let now = record.receive_ns;
        if record.kind == "public_heartbeat" {
            session.transport(&mut engine, false, now).unwrap();
            continue;
        }
        let raw = record.raw.as_deref().unwrap().as_bytes();
        session.public(&mut engine, raw, now).unwrap();
        let state = engine.state();
        assert!(state.book.invalid.is_none(), "{:?}", record.payload);
        assert!(state.system_health.as_ref().unwrap().book.is_usable(now));
    }
    let state = engine.state();
    assert_eq!(state.book.sequence, 326_072_249 + DELTAS);
    assert!(state.official_mark.is_some() && state.reference_price.is_some());
    assert_eq!(
        state.last_public_trade.as_ref().unwrap().trade_id,
        (1_612_266_317_519 << 20) + 653_355
    );
}

#[test]
fn heartbeats_keep_a_quiet_connection_and_real_silence_ends_it() {
    const SILENCE: Duration = Duration::from_millis(500);
    const BEATS: usize = 12;
    let (quiet_tx, quiet_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let (address, client, server) = serve(move |ws| {
        request(ws);
        text(ws, fixture!("book_subscribed"));
        text(ws, fixture!("book_snapshot"));
        ws.flush().unwrap();
        // No market data for well over the silence bound, only heartbeats.
        for _ in 0..BEATS {
            thread::sleep(Duration::from_millis(100));
            text(ws, fixture!("heartbeat"));
            ws.flush().unwrap();
        }
        quiet_tx.send(Instant::now()).unwrap();
        // Now truly silent, connection still open.
        let _ = done_rx.recv_timeout(Duration::from_secs(10));
    });
    let tuning = Tuning {
        ping_interval: Duration::from_secs(10),
        silence_timeout: SILENCE,
        ..Tuning::default()
    };
    let run = run(address, client, tuning, |_| false);
    let quiet = quiet_rx.recv().unwrap();
    done_tx.send(()).unwrap();
    server.join().unwrap();
    let error = run.result.unwrap_err();
    assert!(error.starts_with("websocket heartbeat timeout"), "{error}");
    let records = run.records;
    // Acknowledgement plus every heartbeat, then exactly one disconnect, last.
    assert_eq!(count(&records, "public_heartbeat"), BEATS + 1);
    assert_eq!(count(&records, "public"), 1);
    assert_eq!(count(&records, "disconnect"), 1);
    let (last, ended) = records.last().unwrap();
    assert_eq!(last.kind, "disconnect");
    let after_last_beat = ended.saturating_duration_since(quiet);
    assert!(after_last_beat >= SILENCE - Duration::from_millis(100));
    assert!(after_last_beat < SILENCE + Duration::from_secs(5));
}

#[test]
fn acknowledged_but_missing_snapshot_ends_the_connection() {
    const SILENCE: Duration = Duration::from_millis(500);
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let (address, client, server) = serve(move |ws| {
        request(ws);
        text(ws, r#"{"event":"info","version":1}"#);
        text(ws, fixture!("book_subscribed"));
        ws.flush().unwrap();
        // Alive, but the snapshot never comes.
        for _ in 0..15 {
            thread::sleep(Duration::from_millis(100));
            if ws
                .write(Message::Text(fixture!("heartbeat").into()))
                .is_err()
                || ws.flush().is_err()
            {
                break;
            }
        }
        let _ = done_rx.recv_timeout(Duration::from_secs(10));
    });
    let tuning = Tuning {
        ping_interval: Duration::from_secs(10),
        silence_timeout: SILENCE,
        ..Tuning::default()
    };
    let started = Instant::now();
    let run = run(address, client, tuning, |_| false);
    let elapsed = started.elapsed();
    done_tx.send(()).unwrap();
    server.join().unwrap();
    let error = run.result.unwrap_err();
    assert!(error.starts_with("Kraken book snapshot timeout"), "{error}");
    assert_eq!(count(&run.records, "public"), 0);
    assert_eq!(count(&run.records, "disconnect"), 1);
    assert!(elapsed >= SILENCE && elapsed < SILENCE + Duration::from_secs(3));
}
