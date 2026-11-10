// Tungstenite fixes the callback error type in its public handshake API.
#![allow(clippy::result_large_err)]
use binance_mm::network;
use rustls::{
    ClientConfig, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::PrivatePkcs8KeyDer,
};
use std::{
    net::TcpListener,
    sync::Arc,
    time::{Duration, Instant},
};
use tungstenite::Message;
#[test]
fn native_tls_websocket_routes_and_pongs() {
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
        let mut ws = tungstenite::accept_hdr(
            stream,
            |req: &tungstenite::handshake::server::Request,
             resp: tungstenite::handshake::server::Response| {
                assert_eq!(req.uri().path(), "/public/ws/testusdc@depth");
                Ok(resp)
            },
        )
        .unwrap();
        ws.send(Message::Ping(vec![1, 2, 3].into())).unwrap();
        ws.send(Message::Text("fixture".into())).unwrap();
        assert_eq!(ws.read().unwrap(), Message::Pong(vec![1, 2, 3].into()));
    });
    let mut feed = network::connect_at(
        "localhost",
        "/public/ws/testusdc@depth",
        address,
        client,
        Duration::from_secs(5),
        65536,
    )
    .unwrap();
    let start = Instant::now();
    let mut text = false;
    let mut ping = false;
    while !(text && ping) {
        assert!(start.elapsed() < Duration::from_secs(5));
        match feed.read() {
            Ok(Message::Text(t)) => {
                assert_eq!(t.as_str(), "fixture");
                text = true
            }
            Ok(Message::Ping(_)) => ping = true,
            Ok(_) => {}
            Err(e) if network::pending(&e) => std::thread::yield_now(),
            Err(e) => panic!("{e}"),
        }
    }
    loop {
        match feed.flush() {
            Ok(()) => break,
            Err(e) if network::pending(&e) => {
                assert!(start.elapsed() < Duration::from_secs(5));
                std::thread::yield_now()
            }
            Err(e) => panic!("{e}"),
        }
    }
    worker.join().unwrap();
}
