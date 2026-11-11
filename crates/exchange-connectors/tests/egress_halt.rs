//! Compliance/throttle classification of WebSocket handshakes against a
//! loopback TLS server, and the sticky halt file life cycle. No venue traffic.
use exchange_connectors::network::{self, ConnectError, Egress, HALT_FILE, HaltSignal};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::PrivatePkcs8KeyDer,
};
use std::{net::TcpListener, sync::Arc, time::Duration};

/// One TLS accept that answers the upgrade request with `status`.
fn handshake(status: u16, retry_after: Option<&'static str>) -> Result<(), ConnectError> {
    let keys = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(keys.cert.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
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
            .with_single_cert(
                vec![keys.cert.der().clone()],
                PrivatePkcs8KeyDer::from(keys.signing_key.serialize_der()).into(),
            )
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let worker = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let stream = StreamOwned::new(ServerConnection::new(server).unwrap(), socket);
        #[allow(clippy::result_large_err)]
        let refused = tungstenite::accept_hdr(
            stream,
            move |_: &tungstenite::handshake::server::Request,
                  _: tungstenite::handshake::server::Response| {
                let mut response = tungstenite::http::Response::builder().status(status);
                if let Some(value) = retry_after {
                    response = response.header("Retry-After", value);
                }
                Err(response.body(None).unwrap())
            },
        );
        assert!(refused.is_err());
    });
    let result = network::connect_at(
        "localhost",
        "/ws/v1",
        address,
        client,
        Duration::from_secs(5),
        65536,
    )
    .map(|_| ());
    worker.join().unwrap();
    result
}

#[test]
fn handshake_error_text_keeps_the_http_status() {
    for status in [451u16, 403, 418, 429] {
        let text = handshake(status, None).unwrap_err().to_string();
        assert!(text.contains(&status.to_string()), "{status}: {text}");
    }
}

#[test]
fn handshake_status_is_typed() {
    assert_eq!(
        handshake(451, None),
        Err(ConnectError::Compliance { status: 451 })
    );
    assert_eq!(
        handshake(403, None),
        Err(ConnectError::Compliance { status: 403 })
    );
    assert_eq!(
        handshake(418, None),
        Err(ConnectError::Throttled {
            status: 418,
            retry_after_seconds: None
        })
    );
    assert_eq!(
        handshake(429, Some("7")),
        Err(ConnectError::Throttled {
            status: 429,
            retry_after_seconds: Some(7)
        })
    );
    // An HTTP-date Retry-After is not guessed at.
    assert_eq!(
        handshake(429, Some("Wed, 11 Nov 2026 00:00:00 GMT")),
        Err(ConnectError::Throttled {
            status: 429,
            retry_after_seconds: None
        })
    );
    let ordinary = handshake(500, None).unwrap_err();
    assert!(matches!(&ordinary, ConnectError::Transport(text) if text.contains("HTTP 500")));
    assert_eq!(ordinary.throttle(), None);
}

#[test]
fn compliance_and_throttle_never_become_a_reconnect_storm() {
    let seconds = |failure: &ConnectError, attempt| {
        network::reconnect_delay(Some(failure), attempt).map(|d| d.as_secs())
    };
    for attempt in [0, 1, 50] {
        for status in [451, 403] {
            assert_eq!(seconds(&ConnectError::Compliance { status }, attempt), None);
        }
        assert_eq!(
            seconds(&ConnectError::Refused("halt".into()), attempt),
            None
        );
        let throttled = |status, retry_after_seconds| ConnectError::Throttled {
            status,
            retry_after_seconds,
        };
        // 418 is an IP ban: stop, whatever Retry-After says.
        assert_eq!(seconds(&throttled(418, None), attempt), None);
        assert_eq!(seconds(&throttled(418, Some(1)), attempt), None);
        // 429: at least a minute, the venue's figure when longer, never hours.
        assert_eq!(seconds(&throttled(429, None), attempt), Some(60));
        assert_eq!(seconds(&throttled(429, Some(1)), attempt), Some(60));
        assert_eq!(seconds(&throttled(429, Some(900)), attempt), Some(900));
        assert_eq!(seconds(&throttled(429, Some(3601)), attempt), None);
    }
    // Ordinary transport failures keep the existing bounded backoff.
    let transport = ConnectError::Transport("reset".into());
    let millis = |attempt| {
        network::reconnect_delay(Some(&transport), attempt)
            .unwrap()
            .as_millis()
    };
    assert_eq!(
        [millis(0), millis(1), millis(5), millis(6), millis(99)],
        [250, 500, 8000, 10000, 10000]
    );
    assert_eq!(
        network::reconnect_delay(None, 2),
        Some(Duration::from_millis(1000))
    );
}

#[test]
fn compliance_signal_is_persisted_sticky_and_cleared_only_by_hash() {
    use std::os::unix::fs::PermissionsExt;
    let state = tempfile::tempdir().unwrap();
    let file = state.path().join(HALT_FILE);
    let egress = Egress::new();
    egress.arm(state.path()).unwrap();
    for status in [200u16, 400, 401, 404, 418, 429, 500, 503] {
        egress
            .observe("rest", "futures.kraken.com", "/x", status)
            .unwrap();
    }
    assert!(egress.check().is_ok() && !file.exists());

    let notice = egress
        .observe(
            "rest",
            "futures.kraken.com",
            "/derivatives/api/v3/sendorder?orderType=post&signature=SECRET",
            451,
        )
        .unwrap_err();
    assert!(notice.starts_with("compliance halt: HTTP 451 from futures.kraken.com"));
    assert!(notice.contains(file.to_str().unwrap()) && !notice.contains("SECRET"));
    let bytes = std::fs::read(&file).unwrap();
    let signal: HaltSignal = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        (
            signal.version,
            signal.signal.as_str(),
            signal.status,
            signal.transport.as_str(),
            signal.host.as_str(),
            signal.path.as_str(),
            signal.pid,
        ),
        (
            1,
            "http_451",
            451,
            "rest",
            "futures.kraken.com",
            "/derivatives/api/v3/sendorder",
            std::process::id(),
        )
    );
    assert!(signal.software.starts_with("exchange-connectors "));
    assert!(signal.local_unix_ms > 1_700_000_000_000);
    assert!(signal.local_time_utc.len() == 20 && signal.local_time_utc.ends_with('Z'));
    assert!(signal.residual_risk.contains("dead-man"));
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // No temporary file is left behind.
    assert_eq!(std::fs::read_dir(state.path()).unwrap().count(), 1);

    // Sticky in process: every gate now refuses, and a later signal neither
    // replaces the first record nor changes the notice.
    assert_eq!(egress.check().unwrap_err(), notice);
    assert_eq!(egress.preflight().unwrap_err(), notice);
    assert_eq!(egress.halt_notice(), Some(notice.as_str()));
    assert_eq!(
        egress.trip("websocket", "other.example", "/ws", 403),
        notice
    );
    assert_eq!(std::fs::read(&file).unwrap(), bytes);

    // Sticky across restarts: a fresh process refuses to arm on this directory.
    let digest = exchange_connectors::hash(&bytes);
    let refusal = Egress::new().arm(state.path()).unwrap_err();
    assert!(refusal.contains("compliance halt file") && refusal.contains(&digest));
    assert!(network::halt_file_refusal(state.path()).is_err());

    assert!(network::clear_halt(state.path(), &"f".repeat(64)).is_err());
    assert!(network::clear_halt(state.path(), "").is_err());
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    let archive = network::clear_halt(state.path(), &digest.to_uppercase()).unwrap();
    assert!(!file.exists());
    assert_eq!(std::fs::read(&archive).unwrap(), bytes);
    assert_eq!(archive.parent().unwrap(), state.path());
    Egress::new().arm(state.path()).unwrap();
    assert!(network::clear_halt(state.path(), &digest).is_err());
}

#[test]
fn a_halt_file_from_another_process_is_kept_and_blocks_later_arming() {
    let state = tempfile::tempdir().unwrap();
    let egress = Egress::new();
    egress.arm(state.path()).unwrap();
    // E.g. the watchdog tripped first; this process must not overwrite it.
    let file = state.path().join(HALT_FILE);
    std::fs::write(&file, b"first signal").unwrap();
    assert!(egress.preflight().is_err());
    egress.trip("websocket", "demo-futures.kraken.com", "/ws/v1", 403);
    assert_eq!(std::fs::read(&file).unwrap(), b"first signal");
    // A second directory armed later is still checked, though not written to.
    let other = tempfile::tempdir().unwrap();
    let fresh = Egress::new();
    fresh.arm(other.path()).unwrap();
    assert!(fresh.arm(state.path()).is_err());
}

#[test]
fn listen_key_path_is_redacted_and_unarmed_signal_still_halts() {
    let state = tempfile::tempdir().unwrap();
    let egress = Egress::new();
    egress.arm(state.path()).unwrap();
    let notice = egress.trip(
        "websocket",
        "fstream.binance.com",
        "/private/ws/LISTENKEY123",
        403,
    );
    let text = std::fs::read_to_string(state.path().join(HALT_FILE)).unwrap();
    assert!(!text.contains("LISTENKEY123") && !notice.contains("LISTENKEY123"));
    assert!(text.contains("/private/ws/<redacted>"));

    let unarmed = Egress::new();
    let notice = unarmed
        .observe("rest", "fapi.binance.com", "/fapi/v1/depth", 451)
        .unwrap_err();
    assert!(notice.contains("NOT persisted"));
    assert!(unarmed.check().is_err());
}

#[test]
fn unwritable_state_directory_still_halts_and_says_so() {
    let state = tempfile::tempdir().unwrap();
    let missing = state.path().join("gone");
    std::fs::create_dir(&missing).unwrap();
    let egress = Egress::new();
    egress.arm(&missing).unwrap();
    std::fs::remove_dir(&missing).unwrap();
    let notice = egress.trip("rest", "futures.kraken.com", "/x", 451);
    assert!(notice.contains("NOT persisted"), "{notice}");
    assert!(egress.check().is_err());
}
