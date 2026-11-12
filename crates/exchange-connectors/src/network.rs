//! Native TLS/WS transport. Connect on a worker; reactor sockets are nonblocking.
//!
//! Egress policy lives here too: environment proxies are refused, and an HTTP
//! 451/403 from a venue is a sticky compliance halt persisted in the state
//! directory until an operator archives it.
use mio::{Interest, Poll, Token, net::TcpStream};
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream as BlockingTcp, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};
use trading_types::Result;
use tungstenite::{WebSocket, protocol::WebSocketConfig};
pub enum Socket {
    Startup {
        stream: BlockingTcp,
        deadline: Instant,
    },
    Polling(TcpStream),
}
impl Read for Socket {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Startup { stream, deadline } => {
                let left = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|t| !t.is_zero())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "handshake deadline"))?;
                stream.set_read_timeout(Some(left))?;
                stream.read(b)
            }
            Self::Polling(s) => s.read(b),
        }
    }
}
impl Write for Socket {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Self::Startup { stream, deadline } => {
                let left = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|t| !t.is_zero())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "handshake deadline"))?;
                stream.set_write_timeout(Some(left))?;
                stream.write(b)
            }
            Self::Polling(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Startup { stream, .. } => stream.flush(),
            Self::Polling(s) => s.flush(),
        }
    }
}
pub type Feed = WebSocket<StreamOwned<ClientConnection, Socket>>;
pub fn tls_config() -> Result<Arc<ClientConfig>> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Ok(Arc::new(
        ClientConfig::builder_with_provider(
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        )
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ))
}
/// Production WebSocket entry: fixed port 443, process egress policy applied.
/// A compliance or throttle answer ends the attempt; no other address is tried.
pub fn connect(
    host: &str,
    path: &str,
    timeout: Duration,
    max_message: usize,
) -> std::result::Result<Feed, ConnectError> {
    if !path.starts_with('/') || timeout.is_zero() || max_message == 0 {
        return Err(ConnectError::Transport("invalid websocket options".into()));
    }
    let egress = process_egress();
    egress.preflight().map_err(ConnectError::Refused)?;
    let started = Instant::now();
    let config = tls_config().map_err(ConnectError::Transport)?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let owned_host = host.to_owned();
    std::thread::spawn(move || {
        let result = (owned_host.as_str(), 443)
            .to_socket_addrs()
            .map(|rows| rows.collect::<Vec<_>>())
            .map_err(|_| "DNS resolution failed".to_owned());
        let _ = tx.send(result);
    });
    let expired = || ConnectError::Transport("connection deadline expired".into());
    let left = timeout
        .checked_sub(started.elapsed())
        .filter(|t| !t.is_zero())
        .ok_or_else(expired)?;
    let addresses = rx
        .recv_timeout(left)
        .map_err(|_| ConnectError::Transport("DNS deadline expired".into()))?
        .map_err(ConnectError::Transport)?;
    connect_addresses(
        &egress,
        host,
        path,
        addresses,
        config,
        (started, timeout),
        max_message,
    )
}
/// Tries resolved addresses in order under one deadline. Split from `connect`
/// so the halt path can be exercised against loopback.
fn connect_addresses(
    egress: &Egress,
    host: &str,
    path: &str,
    addresses: Vec<SocketAddr>,
    config: Arc<ClientConfig>,
    (started, timeout): (Instant, Duration),
    max_message: usize,
) -> std::result::Result<Feed, ConnectError> {
    let expired = || ConnectError::Transport("connection deadline expired".into());
    let mut last = ConnectError::Transport("no DNS addresses".into());
    for addr in addresses {
        // A halt tripped elsewhere in the process stops the address walk too.
        egress.check().map_err(ConnectError::Refused)?;
        let left = timeout
            .checked_sub(started.elapsed())
            .filter(|t| !t.is_zero())
            .ok_or_else(expired)?;
        match connect_at(host, path, addr, config.clone(), left, max_message) {
            Ok(feed) => return Ok(feed),
            Err(ConnectError::Compliance { status }) => {
                egress.trip("websocket", host, path, status);
                return Err(ConnectError::Compliance { status });
            }
            Err(e @ ConnectError::Throttled { .. }) => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}
pub fn connect_at(
    host: &str,
    path: &str,
    address: SocketAddr,
    config: Arc<ClientConfig>,
    timeout: Duration,
    max_message: usize,
) -> std::result::Result<Feed, ConnectError> {
    fn io(e: impl ToString) -> ConnectError {
        ConnectError::Transport(e.to_string())
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| io("handshake deadline overflow"))?;
    let tcp = BlockingTcp::connect_timeout(&address, timeout).map_err(io)?;
    tcp.set_read_timeout(Some(timeout)).map_err(io)?;
    tcp.set_write_timeout(Some(timeout)).map_err(io)?;
    tcp.set_nodelay(true).map_err(io)?;
    let tls = ClientConnection::new(
        config,
        host.to_owned()
            .try_into()
            .map_err(|e| io(format!("TLS name: {e}")))?,
    )
    .map_err(io)?;
    let stream = StreamOwned::new(
        tls,
        Socket::Startup {
            stream: tcp.try_clone().map_err(io)?,
            deadline,
        },
    );
    let limits = WebSocketConfig::default()
        .write_buffer_size(0)
        .max_message_size(Some(max_message))
        .max_frame_size(Some(max_message));
    let (mut feed, _) = tungstenite::client::client_with_config(
        format!("wss://{host}{path}"),
        stream,
        Some(limits),
    )
    .map_err(|e| match e {
        // Keep the HTTP status: 451/403 and 418/429 must not look like a
        // transient transport failure to the reconnect loop.
        tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response)) => {
            let retry_after_seconds = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse().ok());
            ConnectError::from_handshake_status(response.status().as_u16(), retry_after_seconds)
        }
        _ => io("websocket handshake failed"),
    })?;
    tcp.set_read_timeout(None).map_err(io)?;
    tcp.set_write_timeout(None).map_err(io)?;
    tcp.set_nonblocking(true).map_err(io)?;
    feed.get_mut().sock = Socket::Polling(TcpStream::from_std(tcp));
    Ok(feed)
}
pub fn register(poll: &Poll, feed: &mut Feed, token: Token) -> Result<()> {
    let Socket::Polling(socket) = &mut feed.get_mut().sock else {
        return Err("blocking reactor socket".into());
    };
    poll.registry()
        .register(socket, token, Interest::READABLE | Interest::WRITABLE)
        .map_err(|e| e.to_string())
}
pub fn pending(error: &tungstenite::Error) -> bool {
    matches!(error,tungstenite::Error::Io(e) if e.kind()==io::ErrorKind::WouldBlock)
}
/// Public reads only, bounded and without redirects. Credentials never enter this client.
pub fn public_get(host: &str, path: &str, timeout: Duration, max_body: usize) -> Result<Vec<u8>> {
    if timeout.is_zero()
        || max_body == 0
        || !path.starts_with('/')
        || !matches!(
            host,
            "fapi.binance.com"
                | "demo-fapi.binance.com"
                | "futures.kraken.com"
                | "demo-futures.kraken.com"
        )
    {
        return Err("invalid public REST destination/options".into());
    }
    let egress = process_egress();
    egress.preflight()?;
    let agent = ureq::Agent::new_with_config(agent_config(timeout));
    let mut response = agent
        .get(format!("https://{host}{path}"))
        .call()
        .map_err(|_| "public REST transport failure".to_string())?;
    let status = response.status().as_u16();
    egress.observe("rest", host, path, status)?;
    if status != 200 {
        return Err(format!(
            "public REST HTTP {status}; no automatic bypass or retry"
        ));
    }
    response
        .body_mut()
        .with_config()
        .limit(max_body as u64)
        .read_to_vec()
        .map_err(|e| e.to_string())
}

/// Shared REST agent settings: bounded, no redirects, and never an environment
/// proxy (ureq's default config would read ALL_PROXY/HTTPS_PROXY/HTTP_PROXY).
pub fn agent_config(timeout: Duration) -> ureq::config::Config {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(None)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .unversioned_rustls_crypto_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .build(),
        )
        .build()
}

const PROXY_VARIABLES: [&str; 6] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
];
/// Signed REST and the direct WebSocket must leave through the same route, so
/// any proxy variable refuses startup. NO_PROXY alone is harmless. The value is
/// not echoed: it may embed proxy credentials.
pub fn reject_proxy_environment() -> Result<()> {
    for name in PROXY_VARIABLES {
        if std::env::var_os(name).is_some_and(|v| !v.is_empty()) {
            return Err(format!(
                "environment proxy {name} is set; refusing to start: exchange egress must be direct. Unset it and restart"
            ));
        }
    }
    Ok(())
}

/// Why a WebSocket connect did not produce a feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// Handshake answered 451 or 403: legal/WAF denial. Sticky halt, never retried.
    Compliance {
        status: u16,
    },
    /// Handshake answered 418 or 429: ban or rate limit.
    Throttled {
        status: u16,
        retry_after_seconds: Option<u64>,
    },
    /// Refused locally before any DNS or connect (proxy variable, standing halt).
    Refused(String),
    Transport(String),
}
impl ConnectError {
    pub fn from_handshake_status(status: u16, retry_after_seconds: Option<u64>) -> Self {
        match status {
            451 | 403 => Self::Compliance { status },
            418 | 429 => Self::Throttled {
                status,
                retry_after_seconds,
            },
            _ => Self::Transport(format!("websocket handshake HTTP {status}")),
        }
    }
    /// Status and Retry-After for the request-budget cooldown, when throttled.
    pub fn throttle(&self) -> Option<(u16, Option<u64>)> {
        match self {
            Self::Throttled {
                status,
                retry_after_seconds,
            } => Some((*status, *retry_after_seconds)),
            _ => None,
        }
    }
}
impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Compliance { status } => write!(
                f,
                "compliance halt: websocket handshake HTTP {status}; no reconnect"
            ),
            Self::Throttled { status, .. } => {
                write!(f, "websocket handshake HTTP {status}; throttled")
            }
            Self::Refused(reason) | Self::Transport(reason) => f.write_str(reason),
        }
    }
}
impl From<ConnectError> for String {
    fn from(e: ConnectError) -> Self {
        e.to_string()
    }
}

const THROTTLE_FLOOR_SECONDS: u64 = 60;
const THROTTLE_CEILING_SECONDS: u64 = 3600;
/// Wait before the next stream attempt; `None` means stop reconnecting.
/// 451/403 and local refusals never retry. 418 is an IP ban: stop. 429 waits
/// for Retry-After, at least a minute, and gives up if asked to wait over an hour.
pub fn reconnect_delay(failure: Option<&ConnectError>, attempt: u32) -> Option<Duration> {
    match failure {
        Some(ConnectError::Compliance { .. } | ConnectError::Refused(_)) => None,
        Some(ConnectError::Throttled { status: 418, .. }) => None,
        Some(ConnectError::Throttled {
            retry_after_seconds,
            ..
        }) => {
            let wait = retry_after_seconds
                .unwrap_or(THROTTLE_FLOOR_SECONDS)
                .max(THROTTLE_FLOOR_SECONDS);
            (wait <= THROTTLE_CEILING_SECONDS).then(|| Duration::from_secs(wait))
        }
        Some(ConnectError::Transport(_)) | None => Some(Duration::from_millis(
            (250u64.saturating_mul(1u64 << attempt.min(6))).min(10000),
        )),
    }
}

pub const HALT_FILE: &str = "compliance_halt.json";
const HALT_VERSION: u32 = 1;
const HALT_MAXIMUM_BYTES: u64 = 1 << 20;
const RESIDUAL_RISK: &str = "No cancel or flatten was attempted after the signal. Resting orders are covered only by a venue dead-man timer that was already armed; open positions stay open until an operator acts through a permitted channel.";

/// Content of `compliance_halt.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltSignal {
    pub version: u32,
    pub software: String,
    pub signal: String,
    pub status: u16,
    pub transport: String,
    pub host: String,
    pub path: String,
    pub local_unix_ms: u64,
    pub local_time_utc: String,
    pub pid: u32,
    pub residual_risk: String,
}

/// Sticky compliance state. Production shares one per process (`process_egress`).
#[derive(Debug, Default)]
pub struct Egress {
    state_dir: OnceLock<PathBuf>,
    halted: OnceLock<String>,
    write: Mutex<()>,
}
impl Egress {
    pub fn new() -> Self {
        Self::default()
    }
    /// Startup gate, before any DNS or connect and before WALs are created.
    /// The first armed directory receives the halt file; every armed directory
    /// is checked for a standing one.
    pub fn arm(&self, state_dir: &Path) -> Result<()> {
        reject_proxy_environment()?;
        self.check()?;
        halt_file_refusal(state_dir)?;
        let _ = self.state_dir.set(state_dir.to_path_buf());
        self.preflight()
    }
    /// Gate for creating a client or opening a socket.
    pub fn preflight(&self) -> Result<()> {
        reject_proxy_environment()?;
        self.check()?;
        self.state_dir
            .get()
            .map_or(Ok(()), |d| halt_file_refusal(d))
    }
    /// In-memory gate for the request path: no syscall.
    pub fn check(&self) -> Result<()> {
        self.halted.get().map_or(Ok(()), |n| Err(n.clone()))
    }
    pub fn halt_notice(&self) -> Option<&str> {
        self.halted.get().map(String::as_str)
    }
    /// Feed every HTTP status seen on the wire through here. 451/403 trips the
    /// halt and is returned as an error so callers treat the outcome as unknown.
    pub fn observe(&self, transport: &str, host: &str, path: &str, status: u16) -> Result<()> {
        if matches!(status, 451 | 403) {
            return Err(self.trip(transport, host, path, status));
        }
        Ok(())
    }
    /// First signal wins; later ones return the same notice.
    pub fn trip(&self, transport: &str, host: &str, path: &str, status: u16) -> String {
        let _guard = self.write.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(notice) = self.halted.get() {
            return notice.clone();
        }
        let now = time::OffsetDateTime::now_utc();
        let path = redact_path(path);
        let signal = HaltSignal {
            version: HALT_VERSION,
            software: concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION")).into(),
            signal: format!("http_{status}"),
            status,
            transport: transport.into(),
            host: host.into(),
            path: path.clone(),
            local_unix_ms: u64::try_from(now.unix_timestamp_nanos() / 1_000_000).unwrap_or(0),
            local_time_utc: format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                now.year(),
                u8::from(now.month()),
                now.day(),
                now.hour(),
                now.minute(),
                now.second()
            ),
            pid: std::process::id(),
            residual_risk: RESIDUAL_RISK.into(),
        };
        let record = match self.state_dir.get() {
            Some(dir) => match persist_halt(dir, &signal) {
                Ok(file) => format!("recorded in {}", file.display()),
                Err(e) => format!("NOT persisted ({e}); do not restart"),
            },
            None => "NOT persisted (no state directory armed); do not restart".into(),
        };
        let notice = format!(
            "compliance halt: HTTP {status} from {host} ({transport} {path}); {record}. No reconnect or alternate route. {RESIDUAL_RISK}"
        );
        let _ = self.halted.set(notice.clone());
        notice
    }
}

static PROCESS_EGRESS: LazyLock<Arc<Egress>> = LazyLock::new(|| Arc::new(Egress::new()));
pub fn process_egress() -> Arc<Egress> {
    PROCESS_EGRESS.clone()
}
/// Arm the process-wide egress policy; call first in every networked entry point.
pub fn arm(state_dir: &Path) -> Result<()> {
    PROCESS_EGRESS.arm(state_dir)
}
pub fn halt_notice() -> Option<String> {
    PROCESS_EGRESS.halt_notice().map(str::to_owned)
}
/// Exit status of a process whose stream worker stopped on a venue throttle
/// it does not wait out in-process (HTTP 418, or a 429 whose `Retry-After`
/// is past the in-process ceiling): EX_TEMPFAIL. The systemd units list it in
/// `RestartPreventExitStatus`, because an automatic restart would connect
/// again before the venue's limit has lifted.
pub const THROTTLE_STOP_EXIT: i32 = 75;
static THROTTLE_STOP: OnceLock<String> = OnceLock::new();
/// Records, process-wide and sticky (first notice wins), that a stream worker
/// stopped on a venue throttle (`THROTTLE_STOP_EXIT`).
pub fn note_throttle_stop(reason: &str) {
    let _ = THROTTLE_STOP.set(reason.to_owned());
}
/// The first throttle stop of this process, if any.
pub fn throttle_stop() -> Option<String> {
    THROTTLE_STOP.get().cloned()
}
/// Exit status of a failed process: `THROTTLE_STOP_EXIT` after a throttle
/// stop, 1 otherwise.
pub fn exit_code() -> i32 {
    if THROTTLE_STOP.get().is_some() {
        THROTTLE_STOP_EXIT
    } else {
        1
    }
}

/// Queries can carry signatures and the Binance private path is the listen key.
fn redact_path(path: &str) -> String {
    let path = path.split('?').next().unwrap_or_default();
    if path.starts_with("/private/ws/") {
        "/private/ws/<redacted>".into()
    } else {
        path.into()
    }
}
fn sync_directory(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| format!("state directory sync: {e}"))
}
/// temp file -> fsync -> rename -> fsync directory. An existing file is kept:
/// it is the first signal and the one an operator must review.
fn persist_halt(dir: &Path, signal: &HaltSignal) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    let target = dir.join(HALT_FILE);
    if std::fs::symlink_metadata(&target).is_ok() {
        return Ok(target);
    }
    let mut bytes = serde_json::to_vec_pretty(signal).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    let temporary = dir.join(format!(".{HALT_FILE}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let written = (|| -> io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &target)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("halt file write: {e}"));
    }
    sync_directory(dir)?;
    Ok(target)
}
fn read_halt(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(HALT_MAXIMUM_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}
/// Errors when `state_dir` holds a halt file, or when its absence cannot be proven.
pub fn halt_file_refusal(state_dir: &Path) -> Result<()> {
    let path = state_dir.join(HALT_FILE);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "cannot rule out a compliance halt at {}: {e}; refusing to start",
            path.display()
        )),
        Ok(_) => {
            let digest = read_halt(&path).map_or_else(|_| "unreadable".into(), |b| crate::hash(&b));
            Err(format!(
                "compliance halt file {} is present (sha256 {digest}); refusing all network I/O. After review, archive it with: clear-compliance-halt --state-dir {} --sha256 <digest>",
                path.display(),
                state_dir.display()
            ))
        }
    }
}
/// Operator release: the caller must name the exact file content by SHA-256.
/// The file is renamed inside the state directory, never deleted.
pub fn clear_halt(state_dir: &Path, sha256: &str) -> Result<PathBuf> {
    let path = state_dir.join(HALT_FILE);
    let bytes = read_halt(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let digest = crate::hash(&bytes);
    if !sha256.trim().eq_ignore_ascii_case(&digest) {
        return Err("sha256 does not match the compliance halt file; nothing was cleared".into());
    }
    let cleared_ms = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
    let archive = state_dir.join(format!(
        "compliance_halt.cleared-{cleared_ms}-{}.json",
        &digest[..12]
    ));
    if std::fs::symlink_metadata(&archive).is_ok() {
        return Err("archive name already exists; nothing was cleared".into());
    }
    std::fs::rename(&path, &archive).map_err(|e| format!("halt file archive: {e}"))?;
    sync_directory(state_dir)?;
    Ok(archive)
}

#[cfg(test)]
mod connect_tests {
    //! The production address walk against a loopback TLS edge that refuses
    //! every WebSocket upgrade with a fixed status.
    use super::*;
    use rustls::{RootCertStore, ServerConfig, ServerConnection, pki_types::PrivatePkcs8KeyDer};
    use std::{
        net::TcpListener,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn edge(status: u16) -> (SocketAddr, Arc<ClientConfig>, Arc<AtomicUsize>) {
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
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(socket) = socket else { break };
                count.fetch_add(1, Ordering::SeqCst);
                let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                let stream =
                    StreamOwned::new(ServerConnection::new(server.clone()).unwrap(), socket);
                #[allow(clippy::result_large_err)]
                let _ = tungstenite::accept_hdr(
                    stream,
                    move |_: &tungstenite::handshake::server::Request,
                          _: tungstenite::handshake::server::Response| {
                        Err(tungstenite::http::Response::builder()
                            .status(status)
                            .body(None)
                            .unwrap())
                    },
                );
            }
        });
        (address, client, accepted)
    }
    fn walk(
        egress: &Egress,
        status: u16,
        path: &str,
    ) -> (std::result::Result<Feed, ConnectError>, usize) {
        let (address, config, accepted) = edge(status);
        let result = connect_addresses(
            egress,
            "localhost",
            path,
            vec![address, address],
            config,
            (Instant::now(), Duration::from_secs(5)),
            65536,
        );
        (result, accepted.load(Ordering::SeqCst))
    }

    #[test]
    fn websocket_451_403_trip_the_halt_and_stop_the_address_walk() {
        for status in [451u16, 403] {
            let state = tempfile::tempdir().unwrap();
            let egress = Egress::new();
            egress.arm(state.path()).unwrap();
            let (result, accepted) = walk(&egress, status, "/private/ws/listen-key?x=1");
            assert_eq!(result.err(), Some(ConnectError::Compliance { status }));
            assert_eq!(accepted, 1, "{status}: a second address was tried");
            let notice = egress.halt_notice().unwrap().to_owned();
            assert!(notice.contains(&format!("HTTP {status} from localhost")));
            let signal: HaltSignal =
                serde_json::from_slice(&std::fs::read(state.path().join(HALT_FILE)).unwrap())
                    .unwrap();
            assert_eq!(
                (
                    signal.status,
                    signal.transport.as_str(),
                    signal.path.as_str()
                ),
                (status, "websocket", "/private/ws/<redacted>")
            );
            // Sticky in process: the next walk is refused before any connect.
            let (result, accepted) = walk(&egress, 101, "/ws/v1");
            assert_eq!(result.err(), Some(ConnectError::Refused(notice)));
            assert_eq!(accepted, 0);
            assert!(egress.preflight().is_err());
        }
    }

    #[test]
    fn websocket_throttle_stops_the_walk_without_halting() {
        for status in [418u16, 429] {
            let state = tempfile::tempdir().unwrap();
            let egress = Egress::new();
            egress.arm(state.path()).unwrap();
            let (result, accepted) = walk(&egress, status, "/ws/v1");
            assert!(matches!(
                result.err(),
                Some(ConnectError::Throttled { status: s, .. }) if s == status
            ));
            assert_eq!(accepted, 1, "{status}: a second address was tried");
            assert!(egress.halt_notice().is_none());
            assert!(!state.path().join(HALT_FILE).exists());
        }
        // An ordinary refusal still falls through to the next address.
        let egress = Egress::new();
        let (result, accepted) = walk(&egress, 500, "/ws/v1");
        assert!(matches!(result.err(), Some(ConnectError::Transport(t)) if t.contains("500")));
        assert_eq!(accepted, 2);
        assert!(egress.halt_notice().is_none());
    }
}
