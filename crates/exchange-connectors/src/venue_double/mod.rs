//! Loopback HTTPS venue double (test builds only: `#[cfg(test)] mod
//! venue_double` in lib.rs).
//!
//! A `Client` built here keeps the venue's own host name
//! (`Venue::rest_host`) and only replaces name resolution (127.0.0.1) and
//! the trust root (a certificate generated in this process with rcgen,
//! never written to disk). The environment must be `Demo`. Credentials are
//! random fakes generated per test; nothing here reads or sets an
//! environment variable. A loopback double is not production evidence:
//! nothing it answers has been verified against the live venues.
pub(crate) mod binance;
pub(crate) mod release;
pub(crate) mod ws;

use crate::{
    Environment, Venue,
    auth::Credentials,
    network::Egress,
    rest::{Client, Transport},
};
use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    sync::{Arc, Mutex},
    time::Duration,
};

/// One request as the double received it.
#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    /// Lower-cased names.
    pub headers: BTreeMap<String, String>,
}
/// What the double answers.
pub(crate) struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// How the answer goes on the wire (default: whole, then closed).
    pub fault: Fault,
}
/// How a reply reaches the client: injected transport faults.
#[derive(Debug, Clone, Default)]
pub(crate) enum Fault {
    /// The whole answer, then the connection is closed.
    #[default]
    Whole,
    /// The head declares the whole body but only half of it is written
    /// before the connection is closed (a half-delivered response).
    Truncated,
    /// No answer: the TCP connection is reset (SO_LINGER 0, then closed).
    Reset,
    /// The answer is held for this long before it is written.
    Delayed(Duration),
}
impl Reply {
    pub fn json(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.into(),
            fault: Fault::Whole,
        }
    }
    pub fn with_fault(mut self, fault: Fault) -> Self {
        self.fault = fault;
        self
    }
}
pub(crate) type Handler = Arc<dyn Fn(&Request) -> Reply + Send + Sync>;

#[derive(Debug)]
struct Loopback(SocketAddr);
impl ureq::unversioned::resolver::Resolver for Loopback {
    fn resolve(
        &self,
        _: &ureq::http::Uri,
        _: &ureq::config::Config,
        _: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let mut addresses = self.empty();
        addresses.push(self.0);
        Ok(addresses)
    }
}

/// A loopback HTTPS edge for one venue host.
pub(crate) struct Double {
    pub venue: Venue,
    host: &'static str,
    address: SocketAddr,
    certificate: Vec<u8>,
    /// Every request received, in order.
    pub requests: Arc<Mutex<Vec<Request>>>,
    pub egress: Arc<Egress>,
    _state: tempfile::TempDir,
}
impl Double {
    /// Serves `venue.rest_host(Demo)` on 127.0.0.1 with `handler`.
    pub fn start(venue: Venue, handler: Handler) -> Self {
        let host = venue.rest_host(Environment::Demo);
        let keys = rcgen::generate_simple_self_signed(vec![host.into()]).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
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
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        // One thread per connection: a held or slow answer never delays
        // another request.
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(socket) = socket else { break };
                let server = server.clone();
                let seen = seen.clone();
                let handler = handler.clone();
                std::thread::spawn(move || serve(socket, server, &seen, &handler));
            }
        });
        let state = tempfile::tempdir().unwrap();
        let egress = Arc::new(Egress::new());
        egress.arm(state.path()).unwrap();
        Self {
            venue,
            host,
            address,
            certificate: keys.cert.der().to_vec(),
            requests,
            egress,
            _state: state,
        }
    }
    /// A client of the venue's demo host that reaches this double.
    pub fn client(&self, environment: Environment, timeout: Duration, maximum: usize) -> Client {
        assert_eq!(
            environment,
            Environment::Demo,
            "doubles serve demo hosts only"
        );
        assert_eq!(self.venue.rest_host(environment), self.host);
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .max_redirects(0)
            .http_status_as_error(false)
            .proxy(None)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .unversioned_rustls_crypto_provider(Arc::new(
                        rustls::crypto::aws_lc_rs::default_provider(),
                    ))
                    .root_certs(ureq::tls::RootCerts::from([
                        ureq::tls::Certificate::from_der(&self.certificate).to_owned(),
                    ]))
                    .build(),
            )
            .build();
        let agent = ureq::Agent::with_parts(
            config,
            ureq::unversioned::transport::DefaultConnector::default(),
            Loopback(self.address),
        );
        Client::with_transport(
            self.venue,
            environment,
            Transport::injected(agent, self.egress.clone()),
            timeout,
            maximum,
        )
        .unwrap()
    }
}

fn serve(
    socket: std::net::TcpStream,
    server: Arc<ServerConfig>,
    seen: &Mutex<Vec<Request>>,
    handler: &Handler,
) {
    let _ = socket.set_read_timeout(Some(Duration::from_secs(10)));
    let raw = socket.try_clone().ok();
    let mut stream = StreamOwned::new(ServerConnection::new(server).unwrap(), socket);
    let Some(request) = read_request(&mut stream) else {
        return;
    };
    seen.lock().unwrap().push(request.clone());
    let reply = handler(&request);
    if let Fault::Delayed(hold) = reply.fault {
        std::thread::sleep(hold);
    }
    if let Fault::Reset = reply.fault {
        if let Some(raw) = raw {
            reset(&raw);
        }
        return;
    }
    let mut head = format!("HTTP/1.1 {} Double\r\n", reply.status);
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        reply.body.len()
    ));
    let _ = stream.write_all(head.as_bytes());
    if let Fault::Truncated = reply.fault {
        let _ = stream.write_all(&reply.body[..reply.body.len() / 2]);
        let _ = stream.flush();
        // An orderly TCP end without TLS close_notify, not a reset: a reset
        // can make a client that reads after it arrives lose the buffered
        // head and body (Linux), turning a half answer into a transport
        // failure depending on scheduling. Whatever the client still sends
        // is drained, so closing does not reset the connection either.
        if let Some(raw) = raw {
            let _ = raw.shutdown(std::net::Shutdown::Write);
            let _ = raw.set_read_timeout(Some(Duration::from_secs(5)));
            let mut sink = [0u8; 1024];
            let mut raw = &raw;
            while matches!(raw.read(&mut sink), Ok(n) if n > 0) {}
        }
        return;
    }
    let _ = stream.write_all(&reply.body);
    let _ = stream.flush();
    stream.conn.send_close_notify();
    let _ = stream.flush();
}
/// Makes the connection end with a TCP reset, not an orderly close, once
/// its descriptors are closed.
fn reset(socket: &std::net::TcpStream) {
    use std::os::fd::AsRawFd;
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: a valid open socket descriptor and a correctly sized option.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&linger as *const libc::linger).cast(),
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        );
    }
    // Both descriptors close when the connection's owners drop.
}

fn read_request(stream: &mut impl Read) -> Option<Request> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head.split("\r\n");
    let mut line = lines.next()?.split(' ');
    let method = line.next()?.to_owned();
    let target = line.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let headers: BTreeMap<String, String> = lines
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        })
        .collect();
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path: path.into(),
        query: query.into(),
        headers,
    })
}

/// Fresh random fake credentials (never read from the environment). The
/// Kraken secret is base64 of random bytes, as its signing decodes it.
pub(crate) fn fake_credentials(venue: Venue) -> Credentials {
    use base64::Engine as _;
    use sha2::{Digest, Sha512};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = format!(
        "{:?}{}{}",
        std::time::SystemTime::now(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let digest = Sha512::digest(seed.as_bytes());
    let key: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    let raw = digest[16..].to_vec();
    let secret = match venue {
        Venue::Binance => raw,
        Venue::Binance => base64::engine::general_purpose::STANDARD
            .encode(&raw)
            .into_bytes(),
    };
    Credentials::new(format!("fake-{key}"), secret).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rest::Query;

    /// The injectable constructor keeps the venue's own host name: the
    /// request carries `Host: demo-fapi.binance.com` and reaches the double
    /// only because resolution and the trust root were replaced. Loopback,
    /// not verified against the live venue.
    #[test]
    fn an_injected_transport_keeps_the_venue_host_name_unverified_live() {
        let double = Double::start(
            Venue::Binance,
            Arc::new(|_| Reply::json(200, r#"{"serverTime": 1499827319559}"#)),
        );
        let client = double.client(Environment::Demo, Duration::from_secs(5), 4096);
        let response = client
            .query(Query::ServerTime, "BTCUSDC", None, 0, None)
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, br#"{"serverTime": 1499827319559}"#);
        let seen = double.requests.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, "/fapi/v1/time");
        assert_eq!(
            seen[0].headers.get("host").map(String::as_str),
            Some("demo-fapi.binance.com")
        );
    }

    /// A truncated answer reaches a client that reads late as what it is:
    /// the head and half the body, then the end of the connection. It used
    /// to end with a TCP reset, and a client scheduled after the reset
    /// arrived lost the buffered answer (`ECONNRESET` instead of a short
    /// body), so the same fault looked like a transport failure on a slow
    /// machine (CI run 43342137303). Loopback, not verified live.
    #[test]
    fn a_truncated_answer_survives_a_client_that_reads_late() {
        use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
        let body = r#"{"serverTime": 1499827319559}"#;
        let double = Double::start(
            Venue::Binance,
            Arc::new(move |_| Reply::json(200, body).with_fault(Fault::Truncated)),
        );
        let mut roots = RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(
                double.certificate.clone(),
            ))
            .unwrap();
        let config = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(double.host).unwrap();
        let socket = std::net::TcpStream::connect(double.address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut stream = StreamOwned::new(
            ClientConnection::new(Arc::new(config), name).unwrap(),
            socket,
        );
        stream
            .write_all(
                format!(
                    "GET /fapi/v1/time HTTP/1.1\r\nhost: {}\r\nconnection: close\r\n\r\n",
                    double.host
                )
                .as_bytes(),
            )
            .unwrap();
        stream.flush().unwrap();
        // Wait until the double has answered, then read: a client that is
        // scheduled late.
        let started = std::time::Instant::now();
        while double.requests.lock().unwrap().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(300));
        let mut received = Vec::new();
        let mut chunk = [0u8; 4096];
        let end = loop {
            match stream.read(&mut chunk) {
                Ok(0) => break None,
                Ok(n) => received.extend_from_slice(&chunk[..n]),
                Err(e) => break Some(e.kind()),
            }
        };
        let text = String::from_utf8_lossy(&received);
        assert!(text.starts_with("HTTP/1.1 200"), "{end:?} {text:?}");
        assert!(text.ends_with(&body[..body.len() / 2]), "{end:?} {text:?}");
        // No close_notify: the TLS layer sees the connection end early.
        assert_eq!(end, Some(std::io::ErrorKind::UnexpectedEof), "{text:?}");
    }

    #[test]
    fn a_double_serves_demo_hosts_only() {
        let double = Double::start(Venue::Binance, Arc::new(|_| Reply::json(200, "{}")));
        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            double.client(Environment::Live, Duration::from_secs(1), 16)
        }));
        assert!(refused.is_err());
    }
}
