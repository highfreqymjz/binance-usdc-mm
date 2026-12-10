//! The ordinary command channel over the Binance USDⓈ-M WebSocket API
//! (`ws-fapi`), transport layer only (final design, R4 最终收尾 row 12;
//! #409 A4). Ordinary Post/Amend/Cancel leave the process only here: a
//! write that cannot be sent is `NotSent`, never retried over REST and never
//! written twice. The order semantics of a write (GTX, client order ids,
//! modify ids, what an error code means for the order) are the caller's
//! (A0, `execution`/`broker`, `outcome`); this module correlates requests and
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
//! - <https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/error-code>:
//!   -1007 "Send status unknown; execution status unknown", -1006
//!   "Execution status unknown"; -1003, -1015 and -1008 are rate limits or
//!   overload.
//! The documentation states no response order: responses are matched by
//! id, any number of requests may be in flight and answers may arrive in
//! any order.
use super::{ConnectError, Feed};
use crate::auth::Credentials;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

/// Production endpoint of the USDⓈ-M WebSocket API.
pub(crate) const WS_FAPI_HOST: &str = "ws-fapi.binance.com";
pub(crate) const WS_FAPI_PATH: &str = "/ws-fapi/v1";
/// The venue ends a connection after 24 hours (general info).
pub(crate) const CONNECTION_LIFETIME_NS: u64 = 24 * 3_600 * 1_000_000_000;

/// The command a write carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WsMethod {
    Place,
    Modify,
    Cancel,
    /// `order.status`: verification of a command whose outcome is unknown.
    Status,
}

impl WsMethod {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Place => "order.place",
            Self::Modify => "order.modify",
            Self::Cancel => "order.cancel",
            Self::Status => "order.status",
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

/// Why a write was not sent. Nothing left the process for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotSent {
    /// No connection is ready to send (none yet, or the last one ended).
    NoConnection,
    /// The venue revoked the session's key or permissions (-2015).
    AuthRevoked,
    /// The process egress policy refuses traffic (compliance halt).
    Egress(String),
    /// The write could not be signed or encoded.
    Invalid(String),
    /// The frame could not be written; the connection is ended.
    Transport(String),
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
}

/// What the transport saw of a sent request, or of the session.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CommandEvent {
    Accepted { epoch: u64, request_id: String, command_id: u64, attempt: u64, receive_ns: u64, result: Value, rate_limits: Vec<RateLimit> },
    Rejected { epoch: u64, request_id: String, command_id: u64, attempt: u64, receive_ns: u64, status: u16, code: i64, msg: String, rate_limits: Vec<RateLimit> },
    Throttled { epoch: u64, request_id: String, command_id: u64, attempt: u64, receive_ns: u64, status: u16, code: i64, rate_limits: Vec<RateLimit> },
    Unknown { epoch: u64, request_id: String, command_id: u64, attempt: u64, cause: UnknownCause },
    /// The session's key or permissions were revoked: nothing is sent again
    /// until the operator acts.
    AuthRevoked { epoch: Option<u64>, receive_ns: u64, code: i64, msg: String },
    /// A connection became the sending one (after its logon, if any), with
    /// the time its handshake and logon took.
    EpochStarted { epoch: u64, receive_ns: u64, setup_ns: u64 },
    /// A connection ended; its unanswered requests were reported Unknown.
    /// `epoch` is None for a successor that never became ready (its logon
    /// was refused or it closed first): it had no epoch and sent nothing.
    EpochEnded { epoch: Option<u64>, receive_ns: u64, reason: String },
}

/// What the module needs of a WebSocket: nonblocking reads, text frames,
/// pongs. `Feed` in production, a loopback mock in tests.
pub(crate) trait Transport {
    fn send_text(&mut self, text: &str) -> std::result::Result<(), String>;
    /// The next frame, or None when none is waiting.
    fn receive(&mut self) -> std::result::Result<Option<Incoming>, String>;
    fn pong(&mut self, payload: Vec<u8>) -> std::result::Result<(), String>;
    fn close(&mut self);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Incoming {
    Text(String),
    Ping(Vec<u8>),
    Closed,
}

impl Transport for Feed {
    fn send_text(&mut self, text: &str) -> std::result::Result<(), String> {
        self.send(tungstenite::Message::text(text)).map_err(|error| error.to_string())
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
    fn pong(&mut self, payload: Vec<u8>) -> std::result::Result<(), String> {
        self.send(tungstenite::Message::Pong(payload.into())).map_err(|error| error.to_string())
    }
    fn close(&mut self) {
        let _ = WebSocketClose::close(self);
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
    /// Why its logon was refused, if it was.
    refused: Option<String>,
}

/// The one ordinary command channel of the process: at most one sending
/// connection, at most one successor being set up, and earlier connections
/// still reading their requests in flight.
pub(crate) struct CommandChannel<T> {
    signing: Signing,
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
    pub(crate) fn new(signing: Signing) -> Self {
        Self {
            signing,
            current: None,
            pending: None,
            draining: Vec::new(),
            epochs: 0,
            logons: 0,
            revoked: false,
            events: VecDeque::new(),
            last_setup_ns: None,
        }
    }

    /// The epoch of the sending connection.
    pub(crate) fn epoch(&self) -> Option<u64> {
        self.current.as_ref().and_then(|connection| connection.epoch)
    }

    /// Adopt a connection whose handshake started at `started_ns` and just
    /// completed. With an Ed25519 key it logs on first and sends nothing
    /// before the logon is answered; otherwise it is ready at once. When it
    /// becomes ready it takes over sending and the earlier connection
    /// drains. `wall_ms`: UTC milliseconds for the logon timestamp.
    pub(crate) fn adopt(&mut self, mut transport: T, started_ns: u64, now_ns: u64, wall_ms: u64) -> std::result::Result<(), NotSent> {
        if self.revoked {
            transport.close();
            return Err(NotSent::AuthRevoked);
        }
        if let Some(mut earlier) = self.pending.take() {
            earlier.transport.close();
        }
        let mut connection = Connection { epoch: None, transport, in_flight: BTreeMap::new(), next_sequence: 0, started_ns, ready_ns: None, logon: None, refused: None };
        match &self.signing {
            Signing::Ed25519 { api_key, signer } => {
                let mut params = BTreeMap::from([
                    ("apiKey".to_owned(), api_key.clone()),
                    ("timestamp".to_owned(), wall_ms.to_string()),
                ]);
                let signature = signer.sign(payload(&params).as_bytes()).map_err(|error| NotSent::Invalid(error.to_string()))?;
                use base64::Engine;
                params.insert("signature".into(), base64::engine::general_purpose::STANDARD.encode(signature));
                let id = format!("logon-{}", self.logons);
                self.logons += 1;
                let frame = frame(&id, "session.logon", &params);
                connection.transport.send_text(&frame).map_err(NotSent::Transport)?;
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
        let lead = self.last_setup_ns.unwrap_or(0);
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
    pub(crate) fn send(&mut self, write: CommandWrite, now_ns: u64, wall_ms: u64) -> std::result::Result<Handoff, NotSent> {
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
        params.insert("timestamp".into(), wall_ms.to_string());
        params.insert("recvWindow".into(), crate::rest::BINANCE_RECV_WINDOW_MS.to_string());
        if let Signing::Hmac(credentials) = &self.signing {
            params.insert("apiKey".into(), credentials.key.clone());
            let signature = hmac_hex(&payload(&params), &credentials.secret).map_err(NotSent::Invalid)?;
            params.insert("signature".into(), signature);
        }
        let Some(connection) = self.current.as_mut() else { return Err(NotSent::NoConnection) };
        let epoch = connection.epoch.expect("a sending connection has its epoch");
        let request_id = format!("{epoch}-{}", connection.next_sequence);
        let text = frame(&request_id, write.method.name(), &params);
        if let Err(error) = connection.transport.send_text(&text) {
            // The frame may have been partly written: the connection ends,
            // and nothing of this write is retried here.
            if let Some(ended) = self.current.take() {
                self.end(ended, now_ns, format!("write failed: {error}"));
            }
            return Err(NotSent::Transport(error));
        }
        connection.next_sequence += 1;
        connection.in_flight.insert(request_id.clone(), InFlight {
            command_id: write.command_id, attempt: write.attempt, deadline_ns: write.deadline_ns, reported: false,
        });
        Ok(Handoff { epoch, request_id, sent_ns: now_ns })
    }

    /// Read every connection, answer pings, report answers, deadlines and
    /// ended connections. Events are appended to `out` in arrival order.
    pub(crate) fn poll(&mut self, now_ns: u64, out: &mut Vec<CommandEvent>) {
        if let Some(mut pending) = self.pending.take() {
            match self.read(&mut pending, now_ns) {
                Ok(()) if self.revoked => self.end(pending, now_ns, "session revoked during logon".into()),
                Ok(()) if pending.refused.is_some() => {
                    let reason = pending.refused.take().unwrap_or_default();
                    self.end(pending, now_ns, reason);
                }
                Ok(()) if pending.logon.is_none() => self.ready(pending, now_ns),
                Ok(()) => self.pending = Some(pending),
                Err(reason) => self.end(pending, now_ns, reason),
            }
        }
        if let Some(mut current) = self.current.take() {
            match self.read(&mut current, now_ns) {
                Ok(()) => {
                    self.expire(&mut current, now_ns);
                    self.current = Some(current);
                }
                Err(reason) => self.end(current, now_ns, reason),
            }
        }
        let draining = std::mem::take(&mut self.draining);
        for mut connection in draining {
            match self.read(&mut connection, now_ns) {
                Ok(()) => {
                    self.expire(&mut connection, now_ns);
                    // Done once every request is answered or past its deadline.
                    if connection.in_flight.values().all(|request| request.reported) {
                        self.end(connection, now_ns, "rotated: requests in flight settled".into());
                    } else {
                        self.draining.push(connection);
                    }
                }
                Err(reason) => self.end(connection, now_ns, reason),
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

    /// Read what one connection has waiting.
    fn read(&mut self, connection: &mut Connection<T>, now_ns: u64) -> std::result::Result<(), String> {
        loop {
            match connection.transport.receive()? {
                None => return Ok(()),
                Some(Incoming::Closed) => return Err("closed by the venue".into()),
                Some(Incoming::Ping(payload)) => connection.transport.pong(payload)?,
                Some(Incoming::Text(text)) => self.answer(connection, &text, now_ns),
            }
        }
    }

    /// One response frame.
    fn answer(&mut self, connection: &mut Connection<T>, text: &str, now_ns: u64) {
        let Ok(response) = serde_json::from_str::<Value>(text) else { return };
        let status = response.get("status").and_then(Value::as_u64).and_then(|s| u16::try_from(s).ok()).unwrap_or(0);
        let rate_limits = rate_limits(&response);
        let error = response.get("error");
        let code = error.and_then(|e| e.get("code")).and_then(Value::as_i64);
        let msg = error.and_then(|e| e.get("msg")).and_then(Value::as_str).unwrap_or_default().to_owned();
        if code == Some(-2015) || status == 401 {
            self.revoked = true;
            self.events.push_back(CommandEvent::AuthRevoked { epoch: connection.epoch, receive_ns: now_ns, code: code.unwrap_or(0), msg: msg.clone() });
        }
        let Some(id) = response.get("id").and_then(Value::as_str).map(str::to_owned) else { return };
        if connection.logon.as_deref() == Some(id.as_str()) {
            connection.logon = None;
            if status != 200 {
                // A refused logon leaves nothing to send on: `poll` ends it.
                connection.refused = Some(format!("logon refused: {code:?} {msg}"));
            }
            return;
        }
        let Some(epoch) = connection.epoch else { return };
        let Some(request) = connection.in_flight.remove(&id) else { return };
        let (request_id, command_id, attempt) = (id, request.command_id, request.attempt);
        let event = match (status, code) {
            (200, _) => CommandEvent::Accepted {
                epoch, request_id, command_id, attempt, receive_ns: now_ns,
                result: response.get("result").cloned().unwrap_or(Value::Null), rate_limits,
            },
            (_, Some(code @ (-1007 | -1006))) => CommandEvent::Unknown { epoch, request_id, command_id, attempt, cause: UnknownCause::Timeout(code) },
            (418 | 429, code) | (_, code @ Some(-1003 | -1015 | -1008)) => CommandEvent::Throttled {
                epoch, request_id, command_id, attempt, receive_ns: now_ns, status, code: code.unwrap_or(0), rate_limits,
            },
            (_, code) => CommandEvent::Rejected {
                epoch, request_id, command_id, attempt, receive_ns: now_ns, status, code: code.unwrap_or(0), msg, rate_limits,
            },
        };
        self.events.push_back(event);
    }

    /// End a connection: its unanswered requests are Unknown.
    fn end(&mut self, mut connection: Connection<T>, now_ns: u64, reason: String) {
        connection.transport.close();
        for (request_id, request) in std::mem::take(&mut connection.in_flight) {
            if let Some(epoch) = connection.epoch
                && !request.reported
            {
                self.events.push_back(CommandEvent::Unknown {
                    epoch, request_id, command_id: request.command_id, attempt: request.attempt,
                    cause: UnknownCause::EpochEnded,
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
    }
    impl Transport for Mock {
        fn send_text(&mut self, text: &str) -> std::result::Result<(), String> {
            self.sent.borrow_mut().push(text.to_owned());
            Ok(())
        }
        fn receive(&mut self) -> std::result::Result<Option<Incoming>, String> {
            Ok(self.incoming.borrow_mut().pop_front())
        }
        fn pong(&mut self, _: Vec<u8>) -> std::result::Result<(), String> {
            Ok(())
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
        let mut channel = CommandChannel::new(hmac());
        channel.adopt(mock.clone(), 0, 10, 1_000).unwrap();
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
        assert!(matches!(&events[1], CommandEvent::Accepted { attempt: 2, rate_limits, .. } if rate_limits.len() == 1));
        assert!(matches!(&events[2], CommandEvent::Rejected { attempt: 1, code: -5022, .. }));
    }

    /// A request past its deadline is reported Unknown once; its late
    /// answer still arrives; -1007 is Unknown, not a rejection.
    #[test]
    fn a_deadline_reports_unknown_once_and_a_late_answer_still_arrives() {
        let mock = Mock::default();
        let mut channel = CommandChannel::new(hmac());
        channel.adopt(mock.clone(), 0, 0, 1_000).unwrap();
        let late = channel.send(write(1, 100), 10, 1_000).unwrap();
        let timed_out = channel.send(write(2, 1_000), 10, 1_000).unwrap();
        let events = poll(&mut channel, 200);
        assert!(events.iter().any(|event| matches!(event, CommandEvent::Unknown { attempt: 1, cause: UnknownCause::DeadlinePassed, .. })));
        assert!(poll(&mut channel, 300).is_empty());
        mock.answer(serde_json::json!({ "id": late.request_id, "status": 200, "result": {} }));
        mock.answer(serde_json::json!({ "id": timed_out.request_id, "status": 408, "error": { "code": -1007, "msg": "timeout" } }));
        let events = poll(&mut channel, 400);
        assert!(matches!(&events[0], CommandEvent::Accepted { attempt: 1, .. }));
        assert!(matches!(&events[1], CommandEvent::Unknown { attempt: 2, cause: UnknownCause::Timeout(-1007), .. }));
    }

    /// A successor takes over sending; the earlier connection only reads:
    /// its answered request is reported under its own epoch, the one never
    /// answered is Unknown when it closes, and it ends.
    #[test]
    fn rotation_drains_the_earlier_epoch() {
        let (old, new) = (Mock::default(), Mock::default());
        let mut channel = CommandChannel::new(hmac());
        channel.adopt(old.clone(), 0, 0, 1_000).unwrap();
        let answered = channel.send(write(1, 10_000), 1, 1_000).unwrap();
        let unanswered = channel.send(write(2, 10_000), 1, 1_000).unwrap();
        channel.adopt(new.clone(), 5, 6, 1_000).unwrap();
        let moved = channel.send(write(3, 10_000), 7, 1_000).unwrap();
        assert_eq!((answered.epoch, unanswered.epoch, moved.epoch), (0, 0, 1));
        assert_eq!(new.sent.borrow().len(), 1);
        assert_eq!(old.sent.borrow().len(), 2);
        old.answer(serde_json::json!({ "id": answered.request_id, "status": 200, "result": {} }));
        old.incoming.borrow_mut().push_back(Incoming::Closed);
        let events = poll(&mut channel, 20);
        assert!(events.iter().any(|event| matches!(event, CommandEvent::Accepted { epoch: 0, attempt: 1, .. })));
        assert!(events.iter().any(|event| matches!(event, CommandEvent::Unknown { epoch: 0, attempt: 2, cause: UnknownCause::EpochEnded, .. })));
        assert!(events.iter().any(|event| matches!(event, CommandEvent::EpochEnded { epoch: Some(0), .. })));
        assert!(*old.closed.borrow());
        assert_eq!(channel.epoch(), Some(1));
    }

    /// -2015 revokes the session: nothing is sent again.
    #[test]
    fn auth_revoked_stops_sending() {
        let mock = Mock::default();
        let mut channel = CommandChannel::new(hmac());
        channel.adopt(mock.clone(), 0, 0, 1_000).unwrap();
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
        let mut channel = CommandChannel::new(Signing::ed25519("test-key".into(), der).unwrap());
        channel.adopt(mock.clone(), 0, 0, 1_000).unwrap();
        let logon: Value = serde_json::from_str(&mock.sent.borrow()[0]).unwrap();
        assert_eq!(logon["method"], "session.logon");
        assert!(logon["params"]["signature"].is_string());
        assert_eq!(channel.send(write(1, 1_000), 1, 1_000), Err(NotSent::NoConnection));
        mock.answer(serde_json::json!({ "id": logon["id"], "status": 200, "result": { "apiKey": "test-key" } }));
        let events = poll(&mut channel, 5);
        assert!(matches!(&events[0], CommandEvent::EpochStarted { epoch: 0, setup_ns: 5, .. }));
        channel.send(write(1, 1_000), 6, 1_000).unwrap();
        let command: Value = serde_json::from_str(&mock.sent.borrow()[1]).unwrap();
        assert!(command["params"].get("signature").is_none() && command["params"].get("apiKey").is_none());
        assert!(command["params"].get("timestamp").is_some() && command["params"].get("recvWindow").is_some());
    }
}
