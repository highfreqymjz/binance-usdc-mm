//! The ordinary command channel over the Binance USDⓈ-M WebSocket API
//! (`ws-fapi`), transport layer only (final design "Binance 连接";
//! #409 the execution). Ordinary Post/Amend/Cancel leave the process only here: a
//! write that cannot be sent is `NotSent`, never retried over REST and never
//! written twice. The order semantics of a write (GTX, client order ids,
//! modify ids, what an error code means for the order) are the caller's
//! (`execution`/`broker`, `outcome`); this module correlates requests and
//! responses, signs, keeps the one sending connection and its successor, and
//! classifies only what the transport sees.
//!
//! Venue contract, read 2026-12-09 (Binance developer documentation):
//! - <https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-api-general-info>:
//!   endpoint `wss://ws-fapi.binance.com/ws-fapi/v1`; "A single connection
//!   to the API is only valid for 24 hours"; the server pings every 3
//!   minutes and disconnects without a pong within 10 minutes, a pong must
//!   copy the ping's payload; one JSON request per text frame
//!   `{id, method, params}`, the response echoes `id` with `status`,
//!   `result` or `error{code,msg}` and `rateLimits`; no two requests in
//!   flight may share an id; `session.logon` takes Ed25519 keys only and
//!   lets later requests omit `apiKey` and `signature`; a revoked key or
//!   permission answers `{"id":null,"status":401,"error":{"code":-2015,...}}`
//!   and revokes the session; signature payload: every parameter but
//!   `signature`, sorted by name, `name=value` joined by `&`.
//! - <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/New-Order>,
//!   `.../Modify-Order`, `.../Cancel-Order`, `.../Query-Order`:
//!   `order.place`, `order.modify`, `order.cancel`, `order.status`; every
//!   one requires `timestamp` (the documentation never lets a logged-on
//!   session omit it, so every command keeps `timestamp` and `recvWindow`).
//! - <https://developers.binance.com/docs/derivatives/usds-margined-futures/account/websocket-api/Account-Information-V2>,
//!   <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/Position-Info-V2>
//!   (read 2026-12-09): `v2/account.status` and `v2/account.position`,
//!   USER_DATA, IP weight 5 each, the light refresh's account reads
//!   (`service::AsyncReads::poll_ws`); they change no venue state.
//! - <https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/error-code>:
//!   -1007 "Send status unknown; execution status unknown", -1006
//!   "Execution status unknown"; -1003, -1015 and -1008 are rate limits or
//!   overload.
//! The documentation states no response order: responses are matched by
//! id, any number of requests may be in flight and answers may arrive in
//! any order.
//!
//! The caller must call `poll` regularly: it reads answers, flushes
//! frames the nonblocking socket buffered (tungstenite's automatic pongs
//! included) and ends a connection found dead. A frame the socket took,
//! even only into its write buffer, is sent: its write never reports
//! `NotSent`, and a failure that may have let bytes out reports the request
//! `Unknown`.
use super::{ConnectError, Feed};
use crate::auth::Credentials;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

/// Production endpoint of the USDⓈ-M WebSocket API.
pub(crate) const WS_FAPI_HOST: &str = "ws-fapi.binance.com";
pub(crate) const WS_FAPI_PATH: &str = "/ws-fapi/v1";
/// The venue ends a connection after 24 hours (general info).
pub(crate) const CONNECTION_LIFETIME_NS: u64 = 24 * 3_600 * 1_000_000_000;
/// "If the websocket server does not receive a pong frame back from the
/// connection within a 10 minute period, the connection will be
/// disconnected" (general info), and the server pings every 3 minutes.
/// A connection that received no ping for 10 minutes has answered none
/// for 10 minutes: the venue has ended it, whatever the socket shows.
pub(crate) const PONG_DEADLINE_NS: u64 = 10 * 60 * 1_000_000_000;

/// The command a write carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsMethod {
    Place,
    Modify,
    Cancel,
    /// `order.status`: verification of a command whose outcome is unknown.
    Status,
    /// `v2/account.status`, the WebSocket API's Account Information V2:
    /// the same snapshot as REST `GET /fapi/v3/account` (top-level totals,
    /// `assets` with `walletBalance`/`marginBalance`/`availableBalance`,
    /// `positions` with `symbol`/`positionSide`/`positionAmt`), IP weight 5.
    /// A light refresh's account read (`auto_recovery::Refresh`).
    AccountStatus,
    /// `v2/account.position`, Position Information V2: the same rows as
    /// REST `GET /fapi/v3/positionRisk` (only symbols with a position or
    /// open orders), IP weight 5. A light refresh's position read.
    AccountPosition,
}

impl WsMethod {
    pub fn name(self) -> &'static str {
        match self {
            Self::Place => "order.place",
            Self::Modify => "order.modify",
            Self::Cancel => "order.cancel",
            Self::Status => "order.status",
            Self::AccountStatus => "v2/account.status",
            Self::AccountPosition => "v2/account.position",
        }
    }
}

/// One ordinary command write, made by the caller after its durable
/// Attempt. `params` are the command's own parameters; this module adds
/// `timestamp`, `recvWindow` and, without a logged-on session, `apiKey` and
/// `signature`.
#[derive(Debug, Clone)]
pub(crate) struct CommandWrite {
    pub command_id: u64,
    /// The durable Attempt this write belongs to.
    pub attempt: u64,
    pub method: WsMethod,
    pub params: BTreeMap<String, String>,
    /// Monotonic deadline of the write (`execution::write_deadline`): past
    /// it, an unanswered request is reported Unknown.
    pub deadline_ns: u64,
}

/// Where a write went: the connection epoch and the request id the
/// response will carry, and when the frame was handed to the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Handoff {
    pub epoch: u64,
    pub request_id: String,
    pub sent_ns: u64,
}

/// A request the channel makes on its own: the WebSocket handshake (5
/// weight) and `session.logon` (2 weight), both on the WS IP weight
/// (general info). The caller's budget hook prices and admits them before
/// they leave (protection footprint, never IncreaseRisk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupRequest {
    Handshake,
    SessionLogon,
}

/// Admits a setup request before it leaves; Err refuses it.
pub(crate) type SetupBudget = std::sync::Arc<dyn Fn(SetupRequest) -> std::result::Result<crate::broker::Permit, String> + Send + Sync>;

/// Why a write was not sent. Nothing left the process for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotSent {
    /// No connection is ready to send (none yet, or the last one ended).
    NoConnection,
    /// The venue revoked the session's key or permissions (-2015).
    AuthRevoked,
    /// The process egress policy refuses traffic (compliance halt).
    Egress(String),
    /// The write could not be signed or encoded, or a parameter falls
    /// outside the characters the signature payload carries unencoded.
    Invalid(String),
    /// The socket took no byte of the frame (its write buffer was full or
    /// the connection was already closed).
    Transport(String),
    /// The budget hook refused a setup request (`SetupRequest`).
    Budget(String),
}

/// One rate limit the venue reported with a response, verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RateLimit {
    pub kind: String,
    pub interval: String,
    pub interval_num: u64,
    pub limit: u64,
    pub count: u64,
}

/// Why the outcome of a sent request is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnknownCause {
    /// The venue answered -1007 or -1006: execution status unknown.
    Timeout(i64),
    /// The request's deadline passed without an answer. A later answer is
    /// still reported when it arrives.
    DeadlinePassed,
    /// The connection ended with the request unanswered.
    EpochEnded,
    /// A write or read failed, or the connection was found dead, with the
    /// request possibly delivered and unanswered.
    Disconnected,
}

/// What the transport saw of a sent request, or of the session.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CommandEvent {
    /// `after_unknown`: the request had been reported Unknown (deadline)
    /// before this answer arrived.
    Accepted { epoch: u64, request_id: String, command_id: u64, attempt: u64, receive_ns: u64, result: Value, rate_limits: Vec<RateLimit>, after_unknown: bool },
    Rejected { epoch: u64, request_id: String, command_id: u64, attempt: u64, receive_ns: u64, status: u16, code: i64, msg: String, rate_limits: Vec<RateLimit>, after_unknown: bool },
    Throttled { epoch: u64, request_id: String, command_id: u64, attempt: u64, receive_ns: u64, status: u16, code: i64, retry_after_seconds: Option<u64>, rate_limits: Vec<RateLimit>, after_unknown: bool },
    Unknown { epoch: u64, request_id: String, command_id: u64, attempt: u64, cause: UnknownCause },
    /// The session's key or permissions were revoked: nothing is sent again
    /// until the operator acts.
    AuthRevoked { epoch: Option<u64>, receive_ns: u64, code: i64, msg: String },
    /// A connection became the sending one (after its logon, if any), with
    /// the time its handshake and logon took.
    EpochStarted { epoch: u64, receive_ns: u64, setup_ns: u64 },
    /// The answer to the channel's own `session.logon`, with the rate
    /// limits the venue reported, for the caller's budget reconciliation.
    SessionAnswered { receive_ns: u64, status: u16, rate_limits: Vec<RateLimit>, services: [Option<u64>; 2] },
    /// A setup request the budget hook refused: nothing left for it.
    SetupRefused { request: SetupRequest, reason: String },
    /// A connection ended; its unanswered requests were reported Unknown.
    /// `epoch` is None for a successor that never became ready (its logon
    /// was refused or it closed first): it had no epoch and sent nothing.
    EpochEnded { epoch: Option<u64>, receive_ns: u64, reason: String },
}

/// What became of a frame handed to the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Written {
    /// Written through.
    Sent,
    /// Taken into the write buffer (the nonblocking socket would block):
    /// it leaves on a later flush. It is sent.
    Buffered,
}

/// Why a frame write failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WriteError {
    /// No byte of the frame was taken (buffer full, connection already
    /// closed): the write did not happen.
    NotTaken(String),
    /// The failure may have let bytes out: the request may be delivered.
    MaybeWritten(String),
}

/// What the module needs of a WebSocket: nonblocking reads and writes of
/// text frames, a flush of what the socket buffered. `Feed` in production,
/// a loopback mock in tests. Pongs are the transport's own (tungstenite
/// queues one for each ping it reads; `flush` sends it).
pub(crate) trait Transport {
    fn send_text(&mut self, text: &str) -> std::result::Result<Written, WriteError>;
    /// Send what the write buffer holds; a socket that would block is no error.
    fn flush(&mut self) -> std::result::Result<(), String>;
    /// The next frame, or None when none is waiting.
    fn receive(&mut self) -> std::result::Result<Option<Incoming>, String>;
    fn close(&mut self);
    fn abort(&mut self) { self.close(); }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Incoming {
    Text(String),
    Ping(Vec<u8>),
    Closed,
}

impl Transport for Feed {
    fn send_text(&mut self, text: &str) -> std::result::Result<Written, WriteError> {
        match self.send(tungstenite::Message::text(text)) {
            Ok(()) => Ok(Written::Sent),
            // The message is in tungstenite's write buffer; a later flush
            // sends it (tungstenite `WebSocket::send`, `WouldBlock`).
            Err(error) if super::pending(&error) => Ok(Written::Buffered),
            // Refused before anything was buffered.
            Err(error @ (tungstenite::Error::WriteBufferFull(_)
                | tungstenite::Error::AlreadyClosed
                | tungstenite::Error::ConnectionClosed)) => Err(WriteError::NotTaken(error.to_string())),
            Err(error) => Err(WriteError::MaybeWritten(error.to_string())),
        }
    }
    fn flush(&mut self) -> std::result::Result<(), String> {
        match tungstenite::WebSocket::flush(self) {
            Ok(()) => Ok(()),
            Err(error) if super::pending(&error) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
    fn receive(&mut self) -> std::result::Result<Option<Incoming>, String> {
        loop {
            return match self.read() {
                Ok(tungstenite::Message::Text(text)) => Ok(Some(Incoming::Text(text.as_str().to_owned()))),
                Ok(tungstenite::Message::Ping(payload)) => Ok(Some(Incoming::Ping(payload.to_vec()))),
                Ok(tungstenite::Message::Close(_)) => Ok(Some(Incoming::Closed)),
                // Pongs and binary frames carry nothing for this channel.
                Ok(_) => continue,
                Err(error) if super::pending(&error) => Ok(None),
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => Ok(Some(Incoming::Closed)),
                Err(error) => Err(error.to_string()),
            };
        }
    }
    fn close(&mut self) {
        let _ = WebSocketClose::close(self);
    }
    fn abort(&mut self) {
        use std::net::Shutdown;
        let _ = match &self.get_mut().sock {
            super::Socket::Startup { stream, .. } => stream.shutdown(Shutdown::Both),
            super::Socket::Polling(stream) => stream.shutdown(Shutdown::Both),
        };
    }

}

/// `tungstenite::WebSocket::close` under a name that does not collide with
/// `Transport::close`.
trait WebSocketClose {
    fn close(&mut self) -> tungstenite::Result<()>;
}
impl WebSocketClose for Feed {
    fn close(&mut self) -> tungstenite::Result<()> {
        tungstenite::WebSocket::close(self, None)
    }
}

/// Open the production command connection (handshake only; the logon, if
/// any, is the channel's). Blocking: call it off the event thread.
pub(crate) fn connect(timeout: std::time::Duration, max_message: usize) -> std::result::Result<Feed, ConnectError> {
    super::connect(WS_FAPI_HOST, WS_FAPI_PATH, timeout, max_message)
}

/// How requests are authenticated. Key material is held, never printed.
pub(crate) enum Signing {
    /// Every signed request carries `apiKey` and an HMAC-SHA256 hex
    /// `signature` (no session logon: the venue logs on Ed25519 keys only).
    Hmac(std::sync::Arc<Credentials>),
    /// `session.logon` with an Ed25519 key once per connection; later
    /// requests omit `apiKey` and `signature`.
    Ed25519 { api_key: String, signer: Box<dyn rustls::sign::Signer> },
}

impl Signing {
    /// An Ed25519 signer from the PKCS#8 DER of an authorized key. The
    /// caller owns where the key comes from; this module never reads it.
    pub(crate) fn ed25519(api_key: String, pkcs8_der: Vec<u8>) -> std::result::Result<Self, String> {
        let der = rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8_der);
        let key = rustls::crypto::aws_lc_rs::sign::any_eddsa_type(&der).map_err(|error| error.to_string())?;
        let signer = key.choose_scheme(&[rustls::SignatureScheme::ED25519]).ok_or("not an Ed25519 key")?;
        if api_key.is_empty() || !api_key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("invalid API key".into());
        }
        Ok(Self::Ed25519 { api_key, signer })
    }

    fn session(&self) -> bool {
        matches!(self, Self::Ed25519 { .. })
    }
}

/// The signature payload: every parameter, sorted by name, `name=value`
/// joined by `&`, values as sent (general info, signed requests).
fn payload(params: &BTreeMap<String, String>) -> String {
    params.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("&")
}

fn hmac_hex(payload: &str, secret: &[u8]) -> std::result::Result<String, String> {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret).map_err(|error| error.to_string())?;
    mac.update(payload.as_bytes());
    Ok(mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect())
}

/// A request sent and not yet answered.
#[derive(Debug, Clone)]
struct InFlight {
    command_id: u64,
    attempt: u64,
    deadline_ns: u64,
    /// Unknown was reported at the deadline; a later answer is still passed on.
    reported: bool,
}

/// Binance USDⓈ-M WebSocket API: at most five ping/pong frames per
/// second. The command client only responds to venue pings.
#[derive(Default)]
pub(crate) struct CommandPongWindow(VecDeque<std::time::Instant>);

impl CommandPongWindow {
    pub(crate) fn admit(&mut self) -> crate::Result<()> {
        let now = std::time::Instant::now();
        while self.0.front().is_some_and(|sent| {
            now.saturating_duration_since(*sent) >= std::time::Duration::from_secs(1)
        }) {
            self.0.pop_front();
        }
        if self.0.len() >= 5 {
            return Err("Binance command connection ping/pong window full".into());
        }
        self.0.push_back(now);
        Ok(())
    }
}

struct Connection<T> {
    /// Assigned when the connection becomes ready to send (after its
    /// handshake and logon): epochs count sending connections only.
    epoch: Option<u64>,
    transport: T,
    in_flight: BTreeMap<String, InFlight>,
    next_sequence: u64,
    /// When the handshake started (monotonic), and when the connection
    /// became ready to send.
    started_ns: u64,
    ready_ns: Option<u64>,
    /// The id of the logon request awaiting its answer.
    logon: Option<String>,
    logon_permit: Option<crate::broker::Permit>,
    handshake_id: Option<u64>,
    /// Why its logon was refused, if it was.
    refused: Option<String>,
    /// The last ping the venue sent, or the handshake start before the
    /// first one (`PONG_DEADLINE_NS`).
    last_ping_ns: u64,
    pongs: CommandPongWindow,
    /// Socket already shut down because a refused automatic pong may be queued.
    aborted: bool,
}

/// The one ordinary command channel of the process: at most one sending
/// connection, at most one successor being set up, and earlier connections
/// still reading their requests in flight.
pub(crate) struct CommandChannel<T> {
    signing: Signing,
    /// The run (process) these request ids belong to: epochs restart at 0
    /// with each process, so the WAL tells requests of different runs apart.
    run: String,
    /// The largest ORDERS limit the venue reported: no more requests than
    /// that can be legitimately unanswered on one connection.
    orders_limit: Option<u64>,
    /// The sending connection.
    current: Option<Connection<T>>,
    /// A successor between its handshake and its readiness (logon).
    pending: Option<Connection<T>>,
    /// Connections that no longer send and read until their requests are
    /// answered or their deadlines pass.
    draining: Vec<Connection<T>>,
    epochs: u64,
    /// Logon requests sent, for their ids (a successor has no epoch yet).
    logons: u64,
    revoked: bool,
    events: VecDeque<CommandEvent>,
    /// Setup time (handshake and logon) of the last ready connection: the
    /// lead a rotation starts with before the venue's 24 hours end.
    last_setup_ns: Option<u64>,
}

impl<T: Transport> CommandChannel<T> {
    /// `run`: an identifier of this process run (the service identity, for
    /// example), ASCII letters and digits only.
    pub(crate) fn new(signing: Signing, run: &str) -> std::result::Result<Self, String> {
        if run.is_empty() || !run.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err("invalid run identifier".into());
        }
        Ok(Self {
            signing,
            run: run.to_owned(),
            orders_limit: None,
            current: None,
            pending: None,
            draining: Vec::new(),
            epochs: 0,
            logons: 0,
            revoked: false,
            events: VecDeque::new(),
            last_setup_ns: None,
        })
    }

    /// Requests in flight on every connection.
    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.current.iter().chain(&self.draining).map(|connection| connection.in_flight.len()).sum()
    }

    /// The epoch of the sending connection.
    #[cfg(test)]
    fn epoch(&self) -> Option<u64> {
        self.current.as_ref().and_then(|connection| connection.epoch)
    }

    /// Adopt a connection whose handshake started at `started_ns` and just
    /// completed. With an Ed25519 key it logs on first and sends nothing
    /// before the logon is answered; otherwise it is ready at once. When it
    /// becomes ready it takes over sending and the earlier connection
    /// drains. `wall_ms`: UTC milliseconds for the logon timestamp.
    pub(crate) fn adopt(&mut self, mut transport: T, started_ns: u64, now_ns: u64, wall_ms: u64,
        handshake_id: Option<u64>, logon_permit: Option<crate::broker::Permit>) -> std::result::Result<(), NotSent> {
        if self.revoked {
            transport.close();
            return Err(NotSent::AuthRevoked);
        }
        if let Some(mut earlier) = self.pending.take() {
            earlier.transport.close();
        }
        let mut connection = Connection { epoch: None, transport, in_flight: BTreeMap::new(), next_sequence: 0, started_ns, ready_ns: None, logon: None, logon_permit, handshake_id, refused: None, last_ping_ns: started_ns, pongs: CommandPongWindow::default(), aborted: false };
        match &self.signing {
            Signing::Ed25519 { api_key, signer } => {
                let mut params = BTreeMap::from([
                    ("apiKey".to_owned(), api_key.clone()),
                    ("timestamp".to_owned(), wall_ms.to_string()),
                ]);
                let signature = signer.sign(payload(&params).as_bytes()).map_err(|error| NotSent::Invalid(error.to_string()))?;
                use base64::Engine;
                params.insert("signature".into(), base64::engine::general_purpose::STANDARD.encode(signature));
                let id = format!("{}-logon-{}", self.run, self.logons);
                self.logons += 1;
                let frame = frame(&id, "session.logon", &params);
                if let Some(permit) = &connection.logon_permit {
                    permit.check().map_err(NotSent::Budget)?;
                }
                match connection.transport.send_text(&frame) {
                    Ok(_) => {}
                    Err(WriteError::NotTaken(error) | WriteError::MaybeWritten(error)) => {
                        connection.transport.close();
                        return Err(NotSent::Transport(error));
                    }
                }
                connection.logon = Some(id);
                self.pending = Some(connection);
            }
            Signing::Hmac(_) => self.ready(connection, now_ns),
        }
        Ok(())
    }

    /// Whether the sending connection should be replaced now: the venue
    /// ends it 24 hours after its handshake, and a successor needs the
    /// setup time measured on the last one (the first one's when no other).
    pub(crate) fn rotation_due(&self, now_ns: u64) -> bool {
        let Some(current) = &self.current else { return false };
        if self.pending.is_some() {
            return false;
        }
        // The successor's setup, measured on the last one, and the time the
        // latest deadline in flight still needs on this one: requests sent
        // before the hand-over are answered before the venue ends it.
        let in_flight = current.in_flight.values().map(|request| request.deadline_ns.saturating_sub(now_ns)).max().unwrap_or(0);
        let lead = self.last_setup_ns.unwrap_or(0).saturating_add(in_flight);
        now_ns.saturating_add(lead) >= current.started_ns.saturating_add(CONNECTION_LIFETIME_NS)
    }

    fn ready(&mut self, mut connection: Connection<T>, now_ns: u64) {
        let epoch = self.epochs;
        self.epochs += 1;
        connection.epoch = Some(epoch);
        connection.ready_ns = Some(now_ns);
        let setup_ns = now_ns.saturating_sub(connection.started_ns);
        self.last_setup_ns = Some(setup_ns);
        self.events.push_back(CommandEvent::EpochStarted { epoch, receive_ns: now_ns, setup_ns });
        if let Some(earlier) = self.current.replace(connection) {
            // The earlier connection sends nothing more and reads its
            // requests in flight.
            self.draining.push(earlier);
        }
    }

    /// Send one write on the sending connection. Never blocks on the venue
    /// and never falls back to REST.
    #[cfg(test)]
    pub(crate) fn send(&mut self, write: CommandWrite, now_ns: u64, wall_ms: u64) -> std::result::Result<Handoff, NotSent> {
        self.send_with_clock(write, wall_ms, || Ok(now_ns))
    }

    fn send_with_clock(&mut self, write: CommandWrite, wall_ms: u64, clock: impl FnOnce() -> std::result::Result<u64, NotSent>) -> std::result::Result<Handoff, NotSent> {
        if self.revoked {
            return Err(NotSent::AuthRevoked);
        }
        super::process_egress().check().map_err(NotSent::Egress)?;
        let mut params = write.params;
        for reserved in ["timestamp", "recvWindow", "apiKey", "signature"] {
            if params.contains_key(reserved) {
                return Err(NotSent::Invalid(format!("{reserved} is added by the channel")));
            }
        }
        // The signature payload carries names and values unencoded: every
        // command parameter is plain (client order ids are 34 [a-z0-9]
        // characters, prices and quantities decimals, the rest names and
        // integers), and anything else is refused rather than signed.
        let plain = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if let Some((name, _)) = params.iter().find(|(name, value)| !plain(name) || !plain(value)) {
            return Err(NotSent::Invalid(format!("parameter {name} is not plain")));
        }
        params.insert("timestamp".into(), wall_ms.to_string());
        params.insert("recvWindow".into(), crate::rest::BINANCE_RECV_WINDOW_MS.to_string());
        if let Signing::Hmac(credentials) = &self.signing {
            params.insert("apiKey".into(), credentials.key.clone());
            let signature = hmac_hex(&payload(&params), &credentials.secret).map_err(NotSent::Invalid)?;
            params.insert("signature".into(), signature);
        }
        let Some(connection) = self.current.as_mut() else { return Err(NotSent::NoConnection) };
        let epoch = connection.epoch.expect("a sending connection has its epoch");
        let request_id = format!("{}-{epoch}-{}", self.run, connection.next_sequence);
        let text = frame(&request_id, write.method.name(), &params);
        let now_ns = clock()?;
        if now_ns >= write.deadline_ns {
            return Err(NotSent::Invalid("command deadline expired before socket handoff".into()));
        }
        let written = connection.transport.send_text(&text);
        if let Err(WriteError::NotTaken(error)) = written {
            // Nothing was taken: the write did not happen. A closed
            // connection ends; a full buffer keeps it.
            return Err(NotSent::Transport(error));
        }
        connection.next_sequence += 1;
        connection.in_flight.insert(request_id.clone(), InFlight {
            command_id: write.command_id, attempt: write.attempt, deadline_ns: write.deadline_ns, reported: false,
        });
        if let Err(WriteError::MaybeWritten(error)) = written {
            // The frame may have left: it is sent, its outcome unknown, and
            // the connection ends (nothing of this write is retried here).
            if let Some(ended) = self.current.take() {
                self.end(ended, now_ns, format!("write failed: {error}"), UnknownCause::Disconnected);
            }
        }
        Ok(Handoff { epoch, request_id, sent_ns: now_ns })
    }

    /// Read every connection, answer pings, report answers, deadlines and
    /// ended connections. Events are appended to `out` in arrival order.
    pub(crate) fn poll(&mut self, now_ns: u64, out: &mut Vec<CommandEvent>) {
        if let Some(mut pending) = self.pending.take() {
            match self.read(&mut pending, now_ns) {
                Ok(()) if self.revoked => self.end(pending, now_ns, "session revoked during logon".into(), UnknownCause::EpochEnded),
                Ok(()) if pending.refused.is_some() => {
                    let reason = pending.refused.take().unwrap_or_default();
                    self.end(pending, now_ns, reason, UnknownCause::EpochEnded);
                }
                Ok(()) if pending.logon.is_none() => self.ready(pending, now_ns),
                Ok(()) => match Self::alive(&pending, now_ns, None) {
                    Ok(()) => self.pending = Some(pending),
                    Err(reason) => self.end(pending, now_ns, reason, UnknownCause::EpochEnded),
                },
                Err(reason) => self.end(pending, now_ns, reason, UnknownCause::EpochEnded),
            }
        }
        if let Some(mut current) = self.current.take() {
            match self.read(&mut current, now_ns).and_then(|()| Self::alive(&current, now_ns, self.orders_limit)) {
                Ok(()) => {
                    self.expire(&mut current, now_ns);
                    self.current = Some(current);
                }
                Err(reason) => self.end(current, now_ns, reason, UnknownCause::Disconnected),
            }
        }
        let draining = std::mem::take(&mut self.draining);
        for mut connection in draining {
            match self.read(&mut connection, now_ns).and_then(|()| Self::alive(&connection, now_ns, None)) {
                Ok(()) => {
                    self.expire(&mut connection, now_ns);
                    // Done once every request is answered or past its deadline.
                    if connection.in_flight.values().all(|request| request.reported) {
                        self.end(connection, now_ns, "rotated: requests in flight settled".into(), UnknownCause::EpochEnded);
                    } else {
                        self.draining.push(connection);
                    }
                }
                Err(reason) => self.end(connection, now_ns, reason, UnknownCause::Disconnected),
            }
        }
        out.extend(self.events.drain(..));
    }

    /// Report requests past their deadline once; keep them for a late answer.
    fn expire(&mut self, connection: &mut Connection<T>, now_ns: u64) {
        let Some(epoch) = connection.epoch else { return };
        for (request_id, request) in &mut connection.in_flight {
            if !request.reported && request.deadline_ns <= now_ns {
                request.reported = true;
                self.events.push_back(CommandEvent::Unknown {
                    epoch, request_id: request_id.clone(), command_id: request.command_id,
                    attempt: request.attempt, cause: UnknownCause::DeadlinePassed,
                });
            }
        }
    }

    /// Whether a connection is still alive: a ping within the venue's pong
    /// deadline, and (on the sending one) no more requests unanswered than
    /// the ORDERS limit the venue reported admits.
    fn alive(connection: &Connection<T>, now_ns: u64, orders_limit: Option<u64>) -> std::result::Result<(), String> {
        if now_ns.saturating_sub(connection.last_ping_ns) > PONG_DEADLINE_NS {
            return Err("no ping from the venue within its 10-minute pong deadline: the connection is dead".into());
        }
        if let Some(limit) = orders_limit
            && connection.in_flight.len() as u64 > limit
        {
            return Err(format!("{} requests unanswered, above the ORDERS limit {limit}", connection.in_flight.len()));
        }
        Ok(())
    }

    /// Read what one connection has waiting, then flush what its socket
    /// buffered (a command frame that would have blocked, automatic pongs).
    fn read(&mut self, connection: &mut Connection<T>, now_ns: u64) -> std::result::Result<(), String> {
        loop {
            match connection.transport.receive()? {
                None => break,
                Some(Incoming::Closed) => return Err("closed by the venue".into()),
                Some(Incoming::Ping(_)) => {
                    if let Err(reason) = connection.pongs.admit() {
                        connection.transport.abort();
                        connection.aborted = true;
                        return Err(reason);
                    }
                    connection.last_ping_ns = now_ns;
                }
                Some(Incoming::Text(text)) => self.answer(connection, &text, now_ns),
            }
        }
        connection.transport.flush()
    }

    /// One response frame.
    fn answer(&mut self, connection: &mut Connection<T>, text: &str, now_ns: u64) {
        let Ok(response) = serde_json::from_str::<Value>(text) else { return };
        let status = response.get("status").and_then(Value::as_u64).and_then(|s| u16::try_from(s).ok()).unwrap_or(0);
        let rate_limits = rate_limits(&response);
        let error = response.get("error");
        let code = error.and_then(|e| e.get("code")).and_then(Value::as_i64);
        // WS retryAfter denotes a server timestamp in milliseconds.
        // Prefer the venue's own timestamp when it accompanies the error.
        let retry_after_seconds = response.get("retryAfter")
            .or_else(|| error?.get("data")?.get("retryAfter"))
            .and_then(Value::as_u64).and_then(|until| {
                let now = error.and_then(|e| e.get("data")?.get("serverTime")).and_then(Value::as_u64)
                    .or_else(|| crate::rest::system_wall_ms().ok().map(|wall|
                        wall.saturating_sub(crate::rest::BINANCE_RECV_WINDOW_MS)))?;
                Some(until.saturating_sub(now).div_ceil(1000))
            });
        let msg = error.and_then(|e| e.get("msg")).and_then(Value::as_str).unwrap_or_default().to_owned();
        if code == Some(-2015) || status == 401 {
            self.revoked = true;
            self.events.push_back(CommandEvent::AuthRevoked { epoch: connection.epoch, receive_ns: now_ns, code: code.unwrap_or(0), msg: msg.clone() });
        }
        let Some(id) = response.get("id").and_then(Value::as_str).map(str::to_owned) else { return };
        if connection.logon.as_deref() == Some(id.as_str()) {
            connection.logon = None;
            let permit = connection.logon_permit.take();
            let services = [connection.handshake_id.take(), permit.as_ref().map(crate::broker::Permit::id)];
            let throttle = if status != 418 && matches!(code, Some(-1003 | -1015 | -1008)) { 429 } else { status };
            crate::broker::finish(permit, status == 200, Some(throttle), retry_after_seconds);
            self.events.push_back(CommandEvent::SessionAnswered { receive_ns: now_ns, status, rate_limits: rate_limits.clone(), services });
            if status != 200 {
                // A refused logon leaves nothing to send on: `poll` ends it.
                connection.refused = Some(format!("logon refused: {code:?} {msg}"));
            }
            return;
        }
        let Some(epoch) = connection.epoch else { return };
        let Some(request) = connection.in_flight.remove(&id) else { return };
        let (request_id, command_id, attempt, after_unknown) = (id, request.command_id, request.attempt, request.reported);
        if let Some(limit) = rate_limits.iter().filter(|limit| limit.kind == "ORDERS").map(|limit| limit.limit).max() {
            self.orders_limit = Some(self.orders_limit.map_or(limit, |known| known.max(limit)));
        }
        let event = match (status, code) {
            (200, _) => CommandEvent::Accepted {
                epoch, request_id, command_id, attempt, receive_ns: now_ns,
                result: response.get("result").cloned().unwrap_or(Value::Null), rate_limits, after_unknown,
            },
            (_, Some(code @ (-1007 | -1006))) => CommandEvent::Unknown { epoch, request_id, command_id, attempt, cause: UnknownCause::Timeout(code) },
            (418 | 429, code) | (_, code @ Some(-1003 | -1015 | -1008)) => CommandEvent::Throttled {
                epoch, request_id, command_id, attempt, receive_ns: now_ns, status, code: code.unwrap_or(0), retry_after_seconds, rate_limits, after_unknown,
            },
            (_, code) => CommandEvent::Rejected {
                epoch, request_id, command_id, attempt, receive_ns: now_ns, status, code: code.unwrap_or(0), msg, rate_limits, after_unknown,
            },
        };
        self.events.push_back(event);
    }

    /// End a connection: its unanswered requests are Unknown with `cause`.
    fn end(&mut self, mut connection: Connection<T>, now_ns: u64, reason: String, cause: UnknownCause) {
        if !connection.aborted {
            connection.transport.close();
        }
        for (request_id, request) in std::mem::take(&mut connection.in_flight) {
            if let Some(epoch) = connection.epoch
                && !request.reported
            {
                self.events.push_back(CommandEvent::Unknown {
                    epoch, request_id, command_id: request.command_id, attempt: request.attempt, cause,
                });
            }
        }
        self.events.push_back(CommandEvent::EpochEnded { epoch: connection.epoch, receive_ns: now_ns, reason });
    }
}

fn frame(id: &str, method: &str, params: &BTreeMap<String, String>) -> String {
    serde_json::json!({ "id": id, "method": method, "params": params }).to_string()
}

fn rate_limits(response: &Value) -> Vec<RateLimit> {
    response.get("rateLimits").and_then(Value::as_array).map(|rows| {
        rows.iter().filter_map(|row| Some(RateLimit {
            kind: row.get("rateLimitType")?.as_str()?.to_owned(),
            interval: row.get("interval")?.as_str()?.to_owned(),
            interval_num: row.get("intervalNum")?.as_u64()?,
            limit: row.get("limit")?.as_u64()?,
            count: row.get("count")?.as_u64()?,
        })).collect()
    }).unwrap_or_default()
}

/// The next instant (monotonic ns) the channel has something to do without
/// a frame arriving: the earliest unreported deadline in flight, the pong
/// deadline of a connection, or the rotation of the sending one.
impl<T: Transport> CommandChannel<T> {
    /// `rotation`: whether the rotation time counts (not while a successor
    /// is being connected, a retry is waiting or the channel is halted:
    /// a rotation time already past would otherwise spin the IO thread).
    pub(crate) fn next_wake(&self, rotation: bool) -> Option<u64> {
        let connections = self.current.iter().chain(&self.draining).chain(&self.pending);
        let mut next: Option<u64> = None;
        let mut at = |ns: u64| next = Some(next.map_or(ns, |known| known.min(ns)));
        for connection in connections {
            at(connection.last_ping_ns.saturating_add(PONG_DEADLINE_NS).saturating_add(1));
            for request in connection.in_flight.values().filter(|request| !request.reported) {
                at(request.deadline_ns);
            }
        }
        if let Some(current) = &self.current
            && self.pending.is_none()
            && rotation
        {
            let lead = self.last_setup_ns.unwrap_or(0);
            at(current.started_ns.saturating_add(CONNECTION_LIFETIME_NS).saturating_sub(lead));
        }
        next
    }

    /// Whether a successor or a sending connection exists.
    fn connected(&self) -> bool {
        self.current.is_some() || self.pending.is_some()
    }
}

/// How the IO thread opens connections.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConnectPolicy {
    pub timeout: std::time::Duration,
    pub max_message: usize,
}

/// What the IO thread and the writers share.
struct Shared {
    channel: CommandChannel<Feed>,
    /// The first event of each request a writer waits for, by request id;
    /// None until it arrives.
    waiting: BTreeMap<String, Option<CommandEvent>>,
    /// Session events (epochs, revocation) and request events no writer
    /// waits for any more (a late answer after Unknown), for the caller's
    /// run log, oldest first.
    session: VecDeque<CommandEvent>,
    /// The connect policy refused reconnecting (compliance, 418): nothing
    /// is connected again in this run.
    halted: Option<String>,
}

/// The ordinary command channel on an IO thread of its own:
/// the thread owns the connections, waits for frames without spinning
/// (mio readiness, with a timeout at the channel's next deadline, pong
/// deadline or rotation), delivers each request's first event to its
/// waiting writer and wakes the service thread. Writers send on their own
/// thread under a short lock. Connecting, rotation and reconnects happen
/// only on the IO thread.
pub(crate) struct CommandIo {
    shared: std::sync::Arc<(std::sync::Mutex<Shared>, std::sync::Condvar)>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    interrupt: std::sync::Arc<mio::Waker>,
    clock: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
}

const INTERRUPT: mio::Token = mio::Token(0);

impl CommandIo {
    /// Start the IO thread. `clock`: the Core's monotonic ns (the domain of
    /// `CommandWrite::deadline_ns`); `waker`: woken whenever events arrive.
    pub(crate) fn start(
        signing: Signing,
        run: &str,
        policy: ConnectPolicy,
        clock: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
        waker: crate::wake::Waker,
        setup_budget: SetupBudget,
    ) -> std::result::Result<Self, String> {
        let channel = CommandChannel::new(signing, run)?;
        let poll = mio::Poll::new().map_err(|error| error.to_string())?;
        let interrupt = std::sync::Arc::new(mio::Waker::new(poll.registry(), INTERRUPT).map_err(|error| error.to_string())?);
        let shared = std::sync::Arc::new((
            std::sync::Mutex::new(Shared { channel, waiting: BTreeMap::new(), session: VecDeque::new(), halted: None }),
            std::sync::Condvar::new(),
        ));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (thread_shared, thread_stop, thread_clock) = (std::sync::Arc::clone(&shared), std::sync::Arc::clone(&stop), std::sync::Arc::clone(&clock));
        std::thread::Builder::new()
            .name("ws-fapi-commands".into())
            .spawn({
                let interrupt = std::sync::Arc::clone(&interrupt);
                move || {
                    crate::model_lifecycle::placement::leave_event_core();
                    io_loop(poll, thread_shared, thread_stop, thread_clock, policy, waker, setup_budget, interrupt)
                }
            })
            .map_err(|error| format!("command IO thread: {error}"))?;
        Ok(Self { shared, stop, interrupt, clock })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Send one write on the caller's thread (see `CommandChannel::send`);
    /// its first event is then awaited with `wait`. The caller must call
    /// `wait` for every Handoff (an event never awaited stays in the
    /// waiting table), and admits the write first: the ORDERS and weight
    /// of an ordinary command are the Core's request budget (its kind,
    /// `Intent::cost_kind`, priced by the configured `command_costs` that
    /// `validate_capability_costs` checks), charged at the Attempt before
    /// `send`; this channel keeps no balance of its own.
    pub(crate) fn send(&self, write: CommandWrite) -> std::result::Result<Handoff, NotSent> {
        self.send_validated(write, &mut || Ok(()))
    }

    /// Revalidate the caller's authority window after locking and signing,
    /// immediately before the transport takes the frame.
    pub(crate) fn send_validated(
        &self, write: CommandWrite, validate: &mut dyn FnMut() -> crate::Result<()>,
    ) -> std::result::Result<Handoff, NotSent> {
        let mut shared = self.lock();
        let wall_ms = crate::rest::system_wall_ms().map_err(NotSent::Invalid)?;
        let handoff = shared.channel.send_with_clock(write, wall_ms, || {
            validate().map_err(NotSent::Invalid)?;
            Ok((self.clock)())
        })?;
        shared.waiting.insert(handoff.request_id.clone(), None);
        drop(shared);
        // The IO thread recomputes its next deadline with this request.
        let _ = self.interrupt.wake();
        Ok(handoff)
    }

    /// The first event of the request `handoff` names, waiting until
    /// `until` at the latest. Later events of the same request (an answer
    /// after Unknown) go to `take_session_event`.
    pub(crate) fn wait(&self, handoff: &Handoff, until: std::time::Instant) -> Option<CommandEvent> {
        let (lock, arrived) = &*self.shared;
        let mut shared = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(slot) = shared.waiting.get_mut(&handoff.request_id)
                && let Some(event) = slot.take()
            {
                shared.waiting.remove(&handoff.request_id);
                return Some(event);
            }
            let Some(left) = until.checked_duration_since(std::time::Instant::now()).filter(|left| !left.is_zero()) else {
                // The writer stops waiting: a later event of this request
                // goes to the session queue.
                shared.waiting.remove(&handoff.request_id);
                return None;
            };
            shared = arrived.wait_timeout(shared, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
    }

    /// The first event of the request `handoff` names if it has arrived,
    /// without waiting (the service thread's poll of an ordinary write).
    pub(crate) fn take(&self, handoff: &Handoff) -> Option<CommandEvent> {
        let mut shared = self.lock();
        let event = shared.waiting.get_mut(&handoff.request_id).and_then(Option::take)?;
        shared.waiting.remove(&handoff.request_id);
        Some(event)
    }

    /// Stop awaiting `handoff`: a later event of the request goes to the
    /// session queue.
    pub(crate) fn abandon(&self, handoff: &Handoff) {
        self.lock().waiting.remove(&handoff.request_id);
    }

    /// The next session event (epoch started or ended, revocation, late
    /// answers), oldest first.
    pub(crate) fn take_session_event(&self) -> Option<CommandEvent> {
        self.lock().session.pop_front()
    }
}

impl Drop for CommandIo {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.interrupt.wake();
    }
}

/// The IO thread: connect when no connection exists, rotate when due, wait
/// for readiness or the next deadline, read, deliver. It never blocks or
/// sleeps while a connection may be sending: handshakes run on a helper
/// thread that interrupts the poll when done, and a back-off is a time the
/// poll wakes at, not a sleep (#821 C1).
#[allow(clippy::too_many_arguments)]
fn io_loop(
    mut poll: mio::Poll,
    shared: std::sync::Arc<(std::sync::Mutex<Shared>, std::sync::Condvar)>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    clock: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
    policy: ConnectPolicy,
    waker: crate::wake::Waker,
    setup_budget: SetupBudget,
    interrupt: std::sync::Arc<mio::Waker>,
) {
    type Handshake = std::sync::mpsc::Receiver<std::result::Result<
        (Feed, u64, Option<crate::broker::Permit>), ConnectError>>;
    let session = shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).channel.signing.session();
    let (lock, arrived) = &*shared;
    let lock = || lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut events = mio::Events::with_capacity(8);
    let mut next_token = 1usize;
    let mut failures = 0u32;
    // The handshake in progress (its start), and when a retry may start.
    let mut connecting: Option<(u64, Handshake)> = None;
    let mut retry_at: Option<u64> = None;
    // A failure waits `network::reconnect_delay`; a failure that rules
    // reconnecting out (compliance, 418) halts the channel (#821 C2: only
    // those and a revoked key halt).
    let back_off = |error: Option<&ConnectError>, now_ns: u64, failures: &mut u32, retry_at: &mut Option<u64>| -> Option<String> {
        match super::reconnect_delay(error, *failures) {
            Some(delay) => {
                *failures = failures.saturating_add(1);
                *retry_at = Some(now_ns.saturating_add(u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX)));
                None
            }
            None => Some(error.map_or_else(|| "reconnecting ruled out".to_owned(), ToString::to_string)),
        }
    };
    while !stop.load(std::sync::atomic::Ordering::Acquire) {
        let now_ns = clock();
        // A handshake that finished on its helper thread.
        if let Some((started_ns, handshake)) = &connecting {
            let started_ns = *started_ns;
            let finished = match handshake.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err(ConnectError::Transport("handshake thread ended".into())))
                }
            };
            if let Some(result) = finished {
                connecting = None;
                let registered = result.and_then(|(mut feed, id, permit)| {
                    super::register(&poll, &mut feed, mio::Token(next_token)).map_err(ConnectError::Transport)?;
                    Ok((feed, id, permit))
                });
                match registered {
                    Ok((feed, id, permit)) => {
                        next_token += 1;
                        let wall_ms = crate::rest::system_wall_ms().unwrap_or(0);
                        let adopted = lock().channel.adopt(feed, started_ns, clock(), wall_ms, Some(id), permit);
                        match adopted {
                            Ok(()) => failures = 0,
                            Err(NotSent::AuthRevoked) => {
                                lock().halted.get_or_insert_with(|| "API key revoked (-2015)".into());
                            }
                            // A refused logon budget or a failed logon write
                            // retries after its back-off.
                            Err(_) => {
                                if let Some(reason) = back_off(None, now_ns, &mut failures, &mut retry_at) {
                                    lock().halted.get_or_insert(reason);
                                }
                            }
                        }
                    }
                    Err(ConnectError::Transport(reason)) if crate::driver::budget_refused(&reason) => {
                        // No network failure. Recheck at the ordinary first
                        // retry interval without growing the outage backoff.
                        retry_at = super::reconnect_delay(None, 0).map(|delay|
                            clock().saturating_add(u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX)));
                    }
                    Err(error) => {
                        if let Some(reason) = back_off(Some(&error), now_ns, &mut failures, &mut retry_at) {
                            lock().halted.get_or_insert(reason);
                        }
                    }
                }
            }
        }
        let (want, halted) = {
            let shared = lock();
            (!shared.channel.connected() || shared.channel.rotation_due(now_ns), shared.halted.is_some())
        };
        // A retry no connection needs any more (the rotation stopped being
        // due once its requests were answered) is dropped: a retry time
        // already past would otherwise keep the poll timeout at zero.
        if !want {
            retry_at = None;
        }
        if want && !halted && connecting.is_none() && retry_at.is_none_or(|at| now_ns >= at) {
            retry_at = None;
            // Never wait for the Trader's durable admission on the poll
            // thread or under its channel mutex. The old epoch still serves.
            let (sender, receiver) = std::sync::mpsc::channel();
            let wake = std::sync::Arc::clone(&interrupt);
            let budget = std::sync::Arc::clone(&setup_budget);
            let events = std::sync::Arc::clone(&shared);
            let notify = waker.clone();
            let spawned = std::thread::Builder::new().name("ws-fapi-connect".into()).spawn(move || {
                crate::model_lifecycle::placement::leave_event_core();
                let admit = |request| budget(request).map_err(|reason| {
                    events.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                        .session.push_back(CommandEvent::SetupRefused { request, reason: reason.clone() });
                    notify.wake();
                    ConnectError::Transport(reason)
                });
                let result = admit(SetupRequest::Handshake).and_then(|permit| {
                    let id = permit.id();
                    let result = permit.check().map_err(ConnectError::Transport).and_then(|_| connect_feed(policy));
                    let throttle = result.as_ref().err().and_then(ConnectError::throttle);
                    permit.finish(result.is_ok(), throttle.map(|t| t.0), throttle.and_then(|t| t.1));
                    let feed = result?;
                    let logon = session.then(|| admit(SetupRequest::SessionLogon)).transpose()?;
                    Ok((feed, id, logon))
                });
                let _ = sender.send(result);
                let _ = wake.wake();
            });
            match spawned {
                Ok(_) => connecting = Some((clock(), receiver)),
                Err(error) => {
                    let error = ConnectError::Transport(format!("handshake thread: {error}"));
                    if let Some(reason) = back_off(Some(&error), now_ns, &mut failures, &mut retry_at) {
                        lock().halted.get_or_insert(reason);
                    }
                }
            }
        }
        // Wake at the channel's next deadline, the retry time, or a frame.
        let rotation = !halted && connecting.is_none() && retry_at.is_none();
        let mut next = lock().channel.next_wake(rotation);
        if let Some(at) = retry_at {
            next = Some(next.map_or(at, |known| known.min(at)));
        }
        let timeout = next.map(|at| std::time::Duration::from_nanos(at.saturating_sub(clock())));
        if poll.poll(&mut events, timeout).is_err() {
            continue;
        }
        let mut out = Vec::new();
        let mut shared = lock();
        shared.channel.poll(clock(), &mut out);
        if out.is_empty() {
            continue;
        }
        for event in out {
            let id = match &event {
                CommandEvent::Accepted { request_id, .. }
                | CommandEvent::Rejected { request_id, .. }
                | CommandEvent::Throttled { request_id, .. }
                | CommandEvent::Unknown { request_id, .. } => Some(request_id.clone()),
                _ => None,
            };
            match id.and_then(|id| shared.waiting.get_mut(&id).filter(|slot| slot.is_none())) {
                Some(slot) => *slot = Some(event),
                None => shared.session.push_back(event),
            }
        }
        drop(shared);
        arrived.notify_all();
        waker.wake();
    }
}

fn connect_feed(policy: ConnectPolicy) -> std::result::Result<Feed, ConnectError> {
    connect(policy.timeout, policy.max_message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    /// A loopback transport: frames the test queues, frames the channel sent.
    #[derive(Clone, Default)]
    struct Mock {
        incoming: Rc<RefCell<VecDeque<Incoming>>>,
        sent: Rc<RefCell<Vec<String>>>,
        closed: Rc<RefCell<bool>>,
        /// The next write's outcome (Sent when None).
        next_write: Rc<RefCell<Option<std::result::Result<Written, WriteError>>>>,
        flushes: Rc<RefCell<u64>>,
    }
    impl Transport for Mock {
        fn send_text(&mut self, text: &str) -> std::result::Result<Written, WriteError> {
            let outcome = self.next_write.borrow_mut().take().unwrap_or(Ok(Written::Sent));
            if !matches!(outcome, Err(WriteError::NotTaken(_))) {
                self.sent.borrow_mut().push(text.to_owned());
            }
            outcome
        }
        fn flush(&mut self) -> std::result::Result<(), String> {
            *self.flushes.borrow_mut() += 1;
            Ok(())
        }
        fn receive(&mut self) -> std::result::Result<Option<Incoming>, String> {
            Ok(self.incoming.borrow_mut().pop_front())
        }
        fn close(&mut self) {
            *self.closed.borrow_mut() = true;
        }
    }
    impl Mock {
        fn answer(&self, value: Value) {
            self.incoming.borrow_mut().push_back(Incoming::Text(value.to_string()));
        }
    }

    fn hmac() -> Signing {
        Signing::Hmac(std::sync::Arc::new(Credentials::new("test-key".into(), b"test-secret".to_vec()).unwrap()))
    }

    fn write(attempt: u64, deadline_ns: u64) -> CommandWrite {
        CommandWrite {
            command_id: attempt,
            attempt,
            method: WsMethod::Place,
            params: BTreeMap::from([("symbol".to_owned(), "SOLUSDC".to_owned())]),
            deadline_ns,
        }
    }

    fn poll(channel: &mut CommandChannel<Mock>, now_ns: u64) -> Vec<CommandEvent> {
        let mut out = Vec::new();
        channel.poll(now_ns, &mut out);
        out
    }

    /// Two requests in flight, answered in the reverse order: each answer
    /// reaches its own attempt; every signed frame carries the timestamp,
    /// recvWindow, apiKey and an HMAC signature.
    #[test]
    fn out_of_order_answers_reach_their_own_attempts() {
        let mock = Mock::default();
        let mut channel = CommandChannel::new(hmac(), "run1").unwrap();
        channel.adopt(mock.clone(), 0, 10, 1_000, None, None).unwrap();
        let first = channel.send(write(1, 1_000), 20, 1_000).unwrap();
        let second = channel.send(write(2, 1_000), 30, 1_000).unwrap();
        assert_eq!((first.epoch, second.epoch), (0, 0));
        assert_ne!(first.request_id, second.request_id);
        for frame in mock.sent.borrow().iter() {
            let params = &serde_json::from_str::<Value>(frame).unwrap()["params"];
            for name in ["timestamp", "recvWindow", "apiKey", "signature"] {
                assert!(params.get(name).is_some(), "{name}");
            }
        }
        mock.answer(serde_json::json!({ "id": second.request_id, "status": 200, "result": { "orderId": 2 },
            "rateLimits": [{ "rateLimitType": "ORDERS", "interval": "SECOND", "intervalNum": 10, "limit": 300, "count": 1 }] }));
        mock.answer(serde_json::json!({ "id": first.request_id, "status": 400, "error": { "code": -5022, "msg": "GTX" } }));
        let events = poll(&mut channel, 40);
        assert!(matches!(&events[0], CommandEvent::EpochStarted { epoch: 0, .. }));
        assert!(matches!(&events[1], CommandEvent::Accepted { attempt: 2, rate_limits, after_unknown: false, .. } if rate_limits.len() == 1));
        assert!(matches!(&events[2], CommandEvent::Rejected { attempt: 1, code: -5022, .. }));
    }

    /// A request past its deadline is reported Unknown once; its late
    /// answer still arrives; -1007 is Unknown, not a rejection.
    #[test]
    fn a_deadline_reports_unknown_once_and_a_late_answer_still_arrives() {
        let mock = Mock::default();
        let mut channel = CommandChannel::new(hmac(), "run1").unwrap();
        channel.adopt(mock.clone(), 0, 0, 1_000, None, None).unwrap();
        let late = channel.send(write(1, 100), 10, 1_000).unwrap();
        let timed_out = channel.send(write(2, 1_000), 10, 1_000).unwrap();
        let events = poll(&mut channel, 200);
        assert!(events.iter().any(|event| matches!(event, CommandEvent::Unknown { attempt: 1, cause: UnknownCause::DeadlinePassed, .. })));
        assert!(poll(&mut channel, 300).is_empty());
        mock.answer(serde_json::json!({ "id": late.request_id, "status": 200, "result": {} }));
        mock.answer(serde_json::json!({ "id": timed_out.request_id, "status": 408, "error": { "code": -1007, "msg": "timeout" } }));
        let events = poll(&mut channel, 400);
        assert!(matches!(&events[0], CommandEvent::Accepted { attempt: 1, after_unknown: true, .. }));
        assert!(matches!(&events[1], CommandEvent::Unknown { attempt: 2, cause: UnknownCause::Timeout(-1007), .. }));
    }

    /// A successor takes over sending; the earlier connection only reads:
    /// its answered request is reported under its own epoch, the one never
    /// answered is Unknown when it closes, and it ends.
    #[test]
    fn rotation_drains_the_earlier_epoch() {
        let (old, new) = (Mock::default(), Mock::default());
        let mut channel = CommandChannel::new(hmac(), "run1").unwrap();
        channel.adopt(old.clone(), 0, 0, 1_000, None, None).unwrap();
        let answered = channel.send(write(1, 10_000), 1, 1_000).unwrap();
        let unanswered = channel.send(write(2, 10_000), 1, 1_000).unwrap();
        channel.adopt(new.clone(), 5, 6, 1_000, None, None).unwrap();
        let moved = channel.send(write(3, 10_000), 7, 1_000).unwrap();
        assert_eq!((answered.epoch, unanswered.epoch, moved.epoch), (0, 0, 1));
        assert_eq!(new.sent.borrow().len(), 1);
        assert_eq!(old.sent.borrow().len(), 2);
        old.answer(serde_json::json!({ "id": answered.request_id, "status": 200, "result": {} }));
        old.incoming.borrow_mut().push_back(Incoming::Closed);
        let events = poll(&mut channel, 20);
        assert!(events.iter().any(|event| matches!(event, CommandEvent::Accepted { epoch: 0, attempt: 1, .. })));
        assert!(events.iter().any(|event| matches!(event, CommandEvent::Unknown { epoch: 0, attempt: 2, cause: UnknownCause::Disconnected, .. })));
        assert!(events.iter().any(|event| matches!(event, CommandEvent::EpochEnded { epoch: Some(0), .. })));
        assert!(*old.closed.borrow());
        assert_eq!(channel.epoch(), Some(1));
    }

    /// -2015 revokes the session: nothing is sent again.
    #[test]
    fn auth_revoked_stops_sending() {
        let mock = Mock::default();
        let mut channel = CommandChannel::new(hmac(), "run1").unwrap();
        channel.adopt(mock.clone(), 0, 0, 1_000, None, None).unwrap();
        mock.answer(serde_json::json!({ "id": null, "status": 401, "error": { "code": -2015, "msg": "Invalid API-key, IP, or permissions for action." } }));
        let events = poll(&mut channel, 10);
        assert!(events.iter().any(|event| matches!(event, CommandEvent::AuthRevoked { code: -2015, .. })));
        assert_eq!(channel.send(write(1, 1_000), 20, 1_000), Err(NotSent::AuthRevoked));
        assert!(mock.sent.borrow().is_empty());
    }

    /// With an Ed25519 key the connection logs on first: nothing is sent
    /// before the logon is answered, its epoch starts then, and later
    /// commands omit apiKey and signature but keep the timestamp.
    #[test]
    fn an_ed25519_session_sends_after_its_logon() {
        // RFC 8410 §10.3 example private key (PKCS#8), a test fixture.
        let der: Vec<u8> = (0..48).map(|i| u8::from_str_radix(
            &"302e020100300506032b657004220420d4ee72dbf913584ad5b6d8f1f769f8ad3afe7c28cbf1d4fbe097a88f44755842"[2 * i..2 * i + 2], 16,
        ).unwrap()).collect();
        let mock = Mock::default();
        let mut channel = CommandChannel::new(Signing::ed25519("test-key".into(), der).unwrap(), "run1").unwrap();
        channel.adopt(mock.clone(), 0, 0, 1_000, None, None).unwrap();
        let logon: Value = serde_json::from_str(&mock.sent.borrow()[0]).unwrap();
        assert_eq!(logon["method"], "session.logon");
        assert!(logon["params"]["signature"].is_string());
        assert_eq!(channel.send(write(1, 1_000), 1, 1_000), Err(NotSent::NoConnection));
        mock.answer(serde_json::json!({ "id": logon["id"], "status": 200, "result": { "apiKey": "test-key" } }));
        let events = poll(&mut channel, 5);
        assert!(events.iter().any(|event| matches!(event, CommandEvent::EpochStarted { epoch: 0, setup_ns: 5, .. })));
        channel.send(write(1, 1_000), 6, 1_000).unwrap();
        let command: Value = serde_json::from_str(&mock.sent.borrow()[1]).unwrap();
        assert!(command["params"].get("signature").is_none() && command["params"].get("apiKey").is_none());
        assert!(command["params"].get("timestamp").is_some() && command["params"].get("recvWindow").is_some());
    }

    /// #821 B1: a frame the nonblocking socket buffered (WouldBlock) is
    /// sent: Handoff, in flight, flushed by the next poll. One that may
    /// have left before a write error is sent too, then Unknown when the
    /// connection ends; only a frame the socket did not take is NotSent.
    #[test]
    fn a_buffered_or_maybe_written_frame_is_sent_and_only_an_untaken_one_is_not() {
        let mock = Mock::default();
        let mut channel = CommandChannel::new(hmac(), "run1").unwrap();
        channel.adopt(mock.clone(), 0, 0, 1_000, None, None).unwrap();
        *mock.next_write.borrow_mut() = Some(Ok(Written::Buffered));
        let buffered = channel.send(write(1, 10_000), 1, 1_000).unwrap();
        assert_eq!(channel.in_flight(), 1);
        poll(&mut channel, 2);
        assert!(*mock.flushes.borrow() >= 1);
        *mock.next_write.borrow_mut() = Some(Err(WriteError::NotTaken("buffer full".into())));
        assert!(matches!(channel.send(write(2, 10_000), 3, 1_000), Err(NotSent::Transport(_))));
        assert_eq!(channel.in_flight(), 1);
        *mock.next_write.borrow_mut() = Some(Err(WriteError::MaybeWritten("reset".into())));
        let maybe = channel.send(write(3, 10_000), 4, 1_000).unwrap();
        let events = poll(&mut channel, 5);
        for (attempt, handoff) in [(1, &buffered), (3, &maybe)] {
            assert!(events.iter().any(|event| matches!(event,
                CommandEvent::Unknown { attempt: a, request_id, cause: UnknownCause::Disconnected, .. }
                    if *a == attempt && *request_id == handoff.request_id)));
        }
        assert_eq!(channel.epoch(), None);
        assert_eq!(channel.send(write(4, 10_000), 6, 1_000), Err(NotSent::NoConnection));
    }

    /// #821 B2: no ping from the venue within its 10-minute pong deadline
    /// ends the sending connection; a ping keeps it alive. Request ids carry
    /// the run identifier.
    #[test]
    fn a_connection_without_pings_past_the_pong_deadline_is_dead() {
        let mock = Mock::default();
        let mut channel = CommandChannel::new(hmac(), "run1").unwrap();
        channel.adopt(mock.clone(), 0, 0, 1_000, None, None).unwrap();
        let sent = channel.send(write(1, u64::MAX), 1, 1_000).unwrap();
        assert!(sent.request_id.starts_with("run1-0-"));
        mock.incoming.borrow_mut().push_back(Incoming::Ping(Vec::new()));
        poll(&mut channel, PONG_DEADLINE_NS);
        assert_eq!(channel.epoch(), Some(0));
        let events = poll(&mut channel, 2 * PONG_DEADLINE_NS + 1);
        assert!(events.iter().any(|event| matches!(event, CommandEvent::Unknown { attempt: 1, cause: UnknownCause::Disconnected, .. })));
        assert_eq!(channel.epoch(), None);
    }

    /// A parameter the signature payload would carry encoded is refused.
    #[test]
    fn a_parameter_outside_the_plain_characters_is_refused() {
        let mock = Mock::default();
        let mut channel = CommandChannel::new(hmac(), "run1").unwrap();
        channel.adopt(mock.clone(), 0, 0, 1_000, None, None).unwrap();
        let mut bad = write(1, 1_000);
        bad.params.insert("newClientOrderId".into(), "a:b".into());
        assert!(matches!(channel.send(bad, 1, 1_000), Err(NotSent::Invalid(_))));
        assert!(mock.sent.borrow().is_empty());
    }
}
