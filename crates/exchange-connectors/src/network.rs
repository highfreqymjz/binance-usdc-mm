//! Native TLS/WS transport. Connect on a worker; reactor sockets are nonblocking.
use mio::{Interest, Poll, Token, net::TcpStream};
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream as BlockingTcp, ToSocketAddrs},
    sync::Arc,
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
pub fn connect(host: &str, path: &str, timeout: Duration, max_message: usize) -> Result<Feed> {
    if !path.starts_with('/') || timeout.is_zero() || max_message == 0 {
        return Err("invalid websocket options".into());
    }
    let started = Instant::now();
    let config = tls_config()?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let owned_host = host.to_owned();
    std::thread::spawn(move || {
        let result = (owned_host.as_str(), 443)
            .to_socket_addrs()
            .map(|rows| rows.collect::<Vec<_>>())
            .map_err(|_| "DNS resolution failed".to_owned());
        let _ = tx.send(result);
    });
    let left = timeout
        .checked_sub(started.elapsed())
        .filter(|t| !t.is_zero())
        .ok_or("connection deadline expired")?;
    let addresses = rx
        .recv_timeout(left)
        .map_err(|_| "DNS deadline expired")??;
    let mut last = "no DNS addresses".to_string();
    for addr in addresses {
        let left = timeout
            .checked_sub(started.elapsed())
            .filter(|t| !t.is_zero())
            .ok_or("connection deadline expired")?;
        match connect_at(host, path, addr, config.clone(), left, max_message) {
            Ok(feed) => return Ok(feed),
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
) -> Result<Feed> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or("handshake deadline overflow")?;
    let tcp = BlockingTcp::connect_timeout(&address, timeout).map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    tcp.set_nodelay(true).map_err(|e| e.to_string())?;
    let tls = ClientConnection::new(
        config,
        host.to_owned()
            .try_into()
            .map_err(|e| format!("TLS name: {e}"))?,
    )
    .map_err(|e| e.to_string())?;
    let stream = StreamOwned::new(
        tls,
        Socket::Startup {
            stream: tcp.try_clone().map_err(|e| e.to_string())?,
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
    .map_err(|_| "websocket handshake failed".to_string())?;
    tcp.set_read_timeout(None).map_err(|e| e.to_string())?;
    tcp.set_write_timeout(None).map_err(|e| e.to_string())?;
    tcp.set_nonblocking(true).map_err(|e| e.to_string())?;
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
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .unversioned_rustls_crypto_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .build(),
        )
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut response = agent
        .get(format!("https://{host}{path}"))
        .call()
        .map_err(|_| "public REST transport failure".to_string())?;
    let status = response.status().as_u16();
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
