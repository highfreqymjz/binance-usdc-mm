//! Loopback TLS WebSocket edge for a venue's stream host (test builds only).
//!
//! The certificate is generated in this process with rcgen for the venue's
//! own stream host name and never written to disk; clients reach it through
//! `network::connect_at` with that name and a trust root holding only this
//! certificate. Each connection runs on its own thread: the route decides,
//! every few milliseconds, which frames go out and whether the connection
//! ends. Client pings are answered by tungstenite while reading. Loopback,
//! not production evidence.
use rustls::{
    ClientConfig, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use std::{
    net::{SocketAddr, TcpListener},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tungstenite::{Message, handshake::server};

/// What one accepted connection does.
pub(crate) trait Connection: Send {
    /// Frames to write now; `None` ends the connection (no close frame: the
    /// socket is dropped, as a lost connection would be).
    fn poll(&mut self) -> Option<Vec<String>>;
}
/// Opens a connection for a requested path, or refuses the handshake.
pub(crate) type Router = Arc<dyn Fn(&str) -> Option<Box<dyn Connection>> + Send + Sync>;

pub(crate) struct WsEdge {
    pub host: &'static str,
    pub address: SocketAddr,
    pub client: Arc<ClientConfig>,
    /// Paths of every accepted handshake, in order.
    pub paths: Arc<Mutex<Vec<String>>>,
    /// When non-zero, every connection reads (answering pings) and writes
    /// only at wall-clock multiples of this many milliseconds, so all
    /// inbound frames of all connections arrive in bursts with quiet gaps
    /// between them (see `Binance::quiet_bursts`).
    pub grid_ms: Arc<AtomicU64>,
}
impl WsEdge {
    pub fn start(host: &'static str, router: Router) -> Self {
        let keys = rcgen::generate_simple_self_signed(vec![host.into()]).unwrap();
        let certificate = CertificateDer::from(keys.cert.der().to_vec());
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
        let config = Arc::new(
            ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![certificate],
                    PrivatePkcs8KeyDer::from(keys.signing_key.serialize_der()).into(),
                )
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let seen = paths.clone();
        let grid_ms = Arc::new(AtomicU64::new(0));
        let grid = grid_ms.clone();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(socket) = socket else { break };
                let config = config.clone();
                let router = router.clone();
                let seen = seen.clone();
                let grid = grid.clone();
                std::thread::spawn(move || serve(socket, config, &router, &seen, &grid));
            }
        });
        Self {
            host,
            address,
            client,
            paths,
            grid_ms,
        }
    }
    /// The production dialer's loopback counterpart: same host name (TLS
    /// server name), this edge's address and trust root.
    pub fn dial(
        &self,
        host: &str,
        path: &str,
        timeout: Duration,
        maximum_bytes: usize,
    ) -> std::result::Result<crate::network::Feed, crate::network::ConnectError> {
        assert_eq!(host, self.host, "a double serves its own stream host only");
        crate::network::connect_at(
            host,
            path,
            self.address,
            self.client.clone(),
            timeout,
            maximum_bytes,
        )
    }
}

// The handshake callback's error type is tungstenite's own.
#[allow(clippy::result_large_err)]
fn serve(
    socket: std::net::TcpStream,
    config: Arc<ServerConfig>,
    router: &Router,
    seen: &Mutex<Vec<String>>,
    grid: &AtomicU64,
) {
    let _ = socket.set_nodelay(true);
    let stream = StreamOwned::new(ServerConnection::new(config).unwrap(), socket);
    let mut path = String::new();
    let mut connection = None;
    let Ok(mut ws) = tungstenite::accept_hdr(
        stream,
        |request: &server::Request, response: server::Response| {
            path = request.uri().to_string();
            connection = router(&path);
            if connection.is_some() {
                Ok(response)
            } else {
                let mut refused = server::ErrorResponse::new(None);
                *refused.status_mut() = tungstenite::http::StatusCode::NOT_FOUND;
                Err(refused)
            }
        },
    ) else {
        return;
    };
    let Some(mut connection) = connection else {
        return;
    };
    seen.lock().unwrap().push(path);
    // Short reads interleave the route's writes with ping handling.
    let _ = ws
        .get_ref()
        .sock
        .set_read_timeout(Some(Duration::from_millis(5)));
    loop {
        wait_for_grid(grid.load(Ordering::SeqCst));
        match ws.read() {
            Ok(Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
        let Some(frames) = connection.poll() else {
            return;
        };
        for frame in frames {
            if ws.write(Message::Text(frame.into())).is_err() {
                return;
            }
        }
        match ws.flush() {
            Ok(()) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
    }
}

/// Sleeps until the next wall-clock multiple of `grid` ms (no wait at 0).
fn wait_for_grid(grid: u64) {
    if grid == 0 {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let grid = u128::from(grid);
    let wait = grid - now % grid;
    std::thread::sleep(Duration::from_millis(u64::try_from(wait).unwrap()));
}
