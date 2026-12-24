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
    /// `positions` with `symbol`/`positionSide`/`positionAmt`, only assets
    /// supply `openOrderInitialMargin` on the observed account response), IP weight 5.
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
pub(crate) struct CommandWrite<P = BTreeMap<String, String>> {
    pub command_id: u64,
    /// The durable Attempt this write belongs to.
    pub attempt: u64,
    pub method: WsMethod,
    pub params: P,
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
    /// No signing or write attempted. Consume the peer answer and
    /// revalidate this still-paused permit against the resulting state.
    PeerReady,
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
    /// The broker refused a setup request.
    Budget(String),
}

type RateLimits = crate::Result<crate::binance_request_load::WsWindows>;

// A malformed optional rateLimits block must not turn a known order result
// into Unknown. Defer its typed decode until the answer is correlated.
// Keep result as Value: the durable response and the ledger both consume it.
#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Reply<'a> {
    id: Value,
    status: Value,
    result: Value,
    error: Value,
    retry_after: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, deserialize_with = "present_limits")]
    rate_limits: Option<&'a serde_json::value::RawValue>,
}

fn present_limits<'de, D: serde::Deserializer<'de>>(d: D)
    -> Result<Option<&'de serde_json::value::RawValue>, D::Error>
{
    serde::Deserialize::deserialize(d).map(Some)
}

impl<'a> Reply<'a> {
    fn parse(text: &'a str) -> crate::Result<Self> {
        // serde also accepts positional arrays for structs. Only objects are replies.
        if !text.trim_start().starts_with('{') {
            return Err("expected command response object".into());
        }
        serde_json::from_str(text).map_err(|_| "invalid command response JSON".into())
    }

    fn retry_seconds(&self, error: Option<&Value>) -> Option<u64> {
        // WS retryAfter denotes a server timestamp in milliseconds.
        // Prefer the venue's own timestamp when it accompanies the error.
        self.retry_after
            .map_or_else(|| error?.get("data")?.get("retryAfter")?.as_u64(), |v| v.get().parse::<u64>().ok())
            .and_then(|until| {
                let now = error.and_then(|e| e.get("data")?.get("serverTime")).and_then(Value::as_u64)
                    .or_else(|| crate::rest::system_wall_ms().ok().map(|wall|
                        wall.saturating_sub(crate::rest::BINANCE_RECV_WINDOW_MS)))?;
                Some(until.saturating_sub(now).div_ceil(1000))
            })
    }

    fn limits(&self) -> RateLimits {
        match self.rate_limits {
            Some(rows) => crate::binance_request_load::ws_windows(
                &mut serde_json::Deserializer::from_str(rows.get())),
            None => Ok(BTreeMap::new()),
        }
    }

    fn error(&self) -> Option<&Value> {
        if !self.error.is_null() {
            Some(&self.error)
        } else {
            self.result.get("code").and_then(Value::as_i64)
                .is_some_and(|code| code < 0).then_some(&self.result)
        }
    }
}

#[test]
fn typed_reply_keeps_order_and_restrictions_independent_of_limits() {
    assert!(Reply::parse(r#"["a",200,{},null,null,[]]"#).is_err());
    let throttle = Reply::parse(r#"{"status":429,"error":{"code":-1003,"data":{"retryAfter":2001,"serverTime":1000}}}"#).unwrap();
    assert_eq!(throttle.retry_seconds(throttle.error()), Some(2));
    for raw in ["null", "{}", "[false]", "[1]"] {
        let text = format!(r#"{{"id":"a","status":200,"result":{{"orderId":7}},"rateLimits":{raw}}}"#);
        let reply: Reply = serde_json::from_str(&text).unwrap();
        assert!(reply.limits().is_err());
        assert_eq!(reply.result["orderId"], 7);
    }
    let reply: Reply = serde_json::from_str(r#"{"status":200,"result":{"code":-1003}}"#).unwrap();
    assert_eq!(reply.error().unwrap()["code"], -1003);
    assert!(reply.limits().unwrap().is_empty());
    let reply: Reply = serde_json::from_str(r#"{"rateLimits":[{"rateLimitType":"ORDERS","interval":"SECOND","intervalNum":10,"limit":300,"count":7}]}"#).unwrap();
    assert_eq!(reply.limits().unwrap()["x-mbx-order-count-10s"].1, Some(7));
}


/// Why the outcome of a sent request is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnknownCause {
    /// A success envelope with neither a result nor a venue error.
    InvalidResponse,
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
    Accepted { epoch: u64, request_id: String, command_id: u64, attempt: u64, receive_ns: u64, result: Value, rate_limits: RateLimits, after_unknown: bool },
    /// Includes -1007 and -1006. Their counters are evidence, but the
    /// execution outcome remains unknown to the order classifier.
    ErrorResponse { epoch: u64, request_id: String, command_id: u64, attempt: u64, receive_ns: u64, status: u16, code: Option<i64>, msg: Option<String>, rate_limits: RateLimits, after_unknown: bool },
    Throttled { epoch: u64, request_id: String, command_id: u64, attempt: u64, receive_ns: u64, status: u16, code: Option<i64>, retry_after_seconds: Option<u64>, rate_limits: RateLimits, after_unknown: bool },
    Unknown { epoch: u64, request_id: String, command_id: u64, attempt: u64, cause: UnknownCause },
    /// Account-wide evidence without a matching request. Never used to
    /// settle a command, attribute counters or release a reservation.
    SessionRestriction { receive_ns: u64, status: u16, code: Option<i64>, retry_after_seconds: Option<u64> },
    /// The session's key or permissions were revoked: nothing is sent again
    /// until the operator acts.
    AuthRevoked { epoch: Option<u64>, receive_ns: u64, code: Option<i64>, msg: Option<String> },
    /// A connection became the sending one (after its logon, if any), with
    /// the time its handshake and logon took.
    EpochStarted { epoch: u64, receive_ns: u64, setup_ns: u64 },
    /// The answer to the channel's own `session.logon`, with the rate
    /// limits the venue reported, for the caller's budget reconciliation.
    SessionAnswered { receive_ns: u64, status: u16, code: Option<i64>, rate_limits: RateLimits, services: [u64; 2] },
    /// A setup request the budget hook refused: nothing left for it.
    SetupRefused { request: mm_core::service::Kind, reason: String },
    /// A connection ended; its unanswered requests were reported Unknown.
    /// `epoch` is None for a successor that never became ready (its logon
    /// was refused or it closed first): it had no epoch and sent nothing.
    EpochEnded { epoch: Option<u64>, receive_ns: u64, reason: String },
}

// Account-wide cooldowns and restrictions only. System overload (-1008)
// remains an order outcome unless the status itself imposes a cooldown.
fn account_limit(status: u16, code: Option<i64>) -> bool {
    crate::outcome::rate_limited(status, code)
        || code.as_ref().is_some_and(crate::outcome::is_account_restricted)
}

impl CommandEvent {
    fn pending_restriction(&self) -> bool {
        match self {
            Self::SessionRestriction { .. } => true,
            Self::Throttled { status, code, .. }
            | Self::SessionAnswered { status, code, .. }
            | Self::ErrorResponse { status, code, .. } => account_limit(*status, *code),
            _ => false,
        }
    }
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Incoming {
    Text(tungstenite::Utf8Bytes),
    Ping,
    Closed,
}

pub(crate) fn send_text(feed: &mut Feed, text: String) -> std::result::Result<(), WriteError> {
    match feed.send(tungstenite::Message::text(text)) {
        Ok(()) => Ok(()),
        // The message is in tungstenite's write buffer; a later flush
        // sends it (tungstenite `WebSocket::send`, `WouldBlock`).
        Err(error) if super::pending(&error) => Ok(()),
        // Refused before anything was buffered.
        Err(error @ (tungstenite::Error::WriteBufferFull(_)
            | tungstenite::Error::AlreadyClosed
            | tungstenite::Error::ConnectionClosed)) => Err(WriteError::NotTaken(error.to_string())),
        Err(error) => Err(WriteError::MaybeWritten(error.to_string())),
    }
}
pub(crate) fn flush(feed: &mut Feed) -> std::result::Result<(), String> {
    match tungstenite::WebSocket::flush(feed) {
        Ok(()) => Ok(()),
        Err(error) if super::pending(&error) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}
pub(crate) fn receive(feed: &mut Feed) -> std::result::Result<Option<Incoming>, String> {
    loop {
        return match feed.read() {
            Ok(tungstenite::Message::Text(text)) => Ok(Some(Incoming::Text(text))),
            Ok(tungstenite::Message::Ping(_)) => Ok(Some(Incoming::Ping)),
            Ok(tungstenite::Message::Close(_)) => Ok(Some(Incoming::Closed)),
            // Pongs and binary frames carry nothing for this channel.
            Ok(_) => continue,
            Err(error) if super::pending(&error) => Ok(None),
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => Ok(Some(Incoming::Closed)),
            Err(error) => Err(error.to_string()),
        };
    }
}
pub(crate) fn close(feed: &mut Feed) {
    let _ = tungstenite::WebSocket::close(feed, None);
}
pub(crate) fn abort(feed: &mut Feed) {
    use std::net::Shutdown;
    let _ = match &feed.get_mut().sock {
        super::Socket::Startup { stream, .. } => stream.shutdown(Shutdown::Both),
        super::Socket::Polling(stream) => stream.shutdown(Shutdown::Both),
    };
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

/// A request sent and not yet answered.
#[derive(Debug, Clone)]
struct InFlight {
    command_id: u64,
    attempt: u64,
    deadline_ns: u64,
    /// Unknown was reported at the deadline; a later answer is still passed on.
    reported: bool,
}

impl InFlight {
    fn report_unknown(&mut self, events: &mut VecDeque<CommandEvent>, epoch: u64,
                      id: impl Into<String>, cause: UnknownCause) {
        if !self.reported {
            self.reported = true;
            events.push_back(CommandEvent::Unknown {
                epoch, request_id: id.into(), command_id: self.command_id, attempt: self.attempt, cause,
            });
        }
    }

    fn expire(&mut self, events: &mut VecDeque<CommandEvent>, epoch: u64, id: &str, now_ns: u64) {
        if now_ns >= self.deadline_ns {
            self.report_unknown(events, epoch, id, UnknownCause::DeadlinePassed);
        }
    }
}

#[test]
fn late_invalid_answer_does_not_repeat_unknown() {
    let mut request = InFlight { command_id: 7, attempt: 2, deadline_ns: 10, reported: false };
    let mut events = VecDeque::new();
    request.expire(&mut events, 1, "a", 9);
    assert!(events.is_empty());
    request.expire(&mut events, 1, "a", 10);
    request.expire(&mut events, 1, "a", 11);
    request.report_unknown(&mut events, 1, "a", UnknownCause::InvalidResponse);
    assert_eq!(events.len(), 1);
    assert!(matches!(events.front(), Some(CommandEvent::Unknown {
        cause: UnknownCause::DeadlinePassed, command_id: 7, attempt: 2, ..
    })));
}

/// Binance USDⓈ-M WebSocket API: at most five ping/pong frames per
/// second. The command client only responds to venue pings.
pub(crate) fn command_pongs() -> crate::broker::MessageWindow {
    crate::broker::MessageWindow::new(mm_core::request_budget::Limit { window_ms: 1_000, capacity: 5 })
}

struct Connection {
    /// Assigned when the connection becomes ready to send (after its
    /// handshake and logon): epochs count sending connections only.
    epoch: Option<u64>,
    transport: Feed,
    in_flight: BTreeMap<String, InFlight>,
    next_sequence: u64,
    /// When the handshake started (monotonic).
    started_ns: u64,
    /// Logon request, handshake, admission and monotonic response deadline.
    logon: Option<(String, u64, crate::broker::Permit, u64)>,
    /// The last ping the venue sent, or the handshake start before the
    /// first one (`PONG_DEADLINE_NS`).
    last_ping_ns: u64,
    pongs: crate::broker::MessageWindow,
    /// Socket already shut down because a refused automatic pong may be queued.
    aborted: bool,
}

/// The one ordinary command channel of the process: at most one sending
/// connection, at most one successor being set up, and earlier connections
/// still reading their requests in flight.
pub(crate) struct CommandChannel {
    signing: Signing,
    /// The run (process) these request ids belong to: epochs restart at 0
    /// with each process, so the WAL tells requests of different runs apart.
    run: String,
    /// The largest ORDERS limit the venue reported: no more requests than
    /// that can be legitimately unanswered on one connection.
    orders_limit: Option<u64>,
    /// Sending connection and its measured setup time, used to schedule rotation.
    current: Option<(Connection, u64)>,
    /// A successor between its handshake and its readiness (logon).
    pending: Option<Connection>,
    /// Connections that no longer send and read until their requests are
    /// answered or their deadlines pass.
    draining: Vec<Connection>,
    epochs: u64,
    /// Logon requests sent, for their ids (a successor has no epoch yet).
    logons: u64,
    revoked: bool,
    events: VecDeque<CommandEvent>,
}

impl CommandChannel {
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
        })
    }

    /// Adopt a connection whose handshake started at `started_ns` and just
    /// completed. With an Ed25519 key it logs on first and sends nothing
    /// before the logon is answered; otherwise it is ready at once. When it
    /// becomes ready it takes over sending and the earlier connection
    /// drains. `wall_ms`: UTC milliseconds for the logon timestamp.
    pub(crate) fn adopt(&mut self, mut transport: Feed, started_ns: u64, now_ns: u64, wall_ms: u64,
        logon_timeout: std::time::Duration, handshake_id: u64, logon_permit: Option<crate::broker::Permit>) -> std::result::Result<(), NotSent> {
        if self.revoked {
            close(&mut transport);
            return Err(NotSent::AuthRevoked);
        }
        if let Some(mut earlier) = self.pending.take() {
            close(&mut earlier.transport);
        }
        let mut connection = Connection { epoch: None, transport, in_flight: BTreeMap::new(), next_sequence: 0, started_ns, logon: None, last_ping_ns: started_ns, pongs: command_pongs(), aborted: false };
        match &self.signing {
            Signing::Ed25519 { api_key, signer } => {
                let fields = BTreeMap::new();
                let mut params = WireParams::new(&fields, wall_ms, None)?;
                params.api_key = Some(api_key);
                let signature = signer.sign(params.payload().as_bytes()).map_err(|error| NotSent::Invalid(error.to_string()))?;
                use base64::Engine;
                params.signature = Some(base64::engine::general_purpose::STANDARD.encode(signature));
                let id = format!("{}-logon-{}", self.run, self.logons);
                self.logons += 1;
                let frame = frame(&id, "session.logon", params)?;
                let permit = logon_permit.ok_or_else(|| NotSent::Budget("missing session logon permit".into()))?;
                let deadline_ns = u64::try_from(logon_timeout.as_nanos()).ok()
                    .and_then(|timeout| now_ns.checked_add(timeout))
                    .ok_or_else(|| NotSent::Invalid("session logon deadline overflow".into()))?;
                permit.check().map_err(NotSent::Budget)?;
                match send_text(&mut connection.transport, frame) {
                    Ok(_) => {}
                    Err(WriteError::NotTaken(error) | WriteError::MaybeWritten(error)) => {
                        close(&mut connection.transport);
                        return Err(NotSent::Transport(error));
                    }
                }
                connection.logon = Some((id, handshake_id, permit, deadline_ns));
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
        let Some((current, setup_ns)) = &self.current else { return false };
        if self.pending.is_some() {
            return false;
        }
        // The successor's setup, measured on the last one, and the time the
        // latest deadline in flight still needs on this one: requests sent
        // before the hand-over are answered before the venue ends it.
        let in_flight = current.in_flight.values().map(|request| request.deadline_ns.saturating_sub(now_ns)).max().unwrap_or(0);
        let lead = setup_ns.saturating_add(in_flight);
        now_ns.saturating_add(lead) >= current.started_ns.saturating_add(CONNECTION_LIFETIME_NS)
    }

    fn ready(&mut self, mut connection: Connection, now_ns: u64) {
        let epoch = self.epochs;
        self.epochs += 1;
        connection.epoch = Some(epoch);
        let setup_ns = now_ns.saturating_sub(connection.started_ns);
        self.events.push_back(CommandEvent::EpochStarted { epoch, receive_ns: now_ns, setup_ns });
        if let Some((earlier, _)) = self.current.replace((connection, setup_ns)) {
            // The earlier connection sends nothing more and reads its
            // requests in flight.
            self.draining.push(earlier);
        }
    }

    fn send_with_clock(&mut self, write: CommandWrite<impl CommandFields>, wall_ms: u64, clock: impl FnOnce() -> std::result::Result<u64, NotSent>) -> std::result::Result<Handoff, NotSent> {
        if self.revoked {
            return Err(NotSent::AuthRevoked);
        }
        super::process_egress().check().map_err(NotSent::Egress)?;
        let mut params = WireParams::new(&write.params, wall_ms, Some(crate::rest::BINANCE_RECV_WINDOW_MS))?;
        if let Signing::Hmac(credentials) = &self.signing {
            params.api_key = Some(&credentials.key);
            params.signature = Some(crate::auth::ws_hmac(
                params.fields.fields(), params.api_key, params.recv_window, params.timestamp, &credentials.secret,
            ).map_err(NotSent::Invalid)?);
        }
        let Some((connection, _)) = self.current.as_mut() else { return Err(NotSent::NoConnection) };
        let epoch = connection.epoch.expect("a sending connection has its epoch");
        let request_id = format!("{}-{epoch}-{}", self.run, connection.next_sequence);
        let text = frame(&request_id, write.method.name(), params)?;
        let now_ns = clock()?;
        if now_ns >= write.deadline_ns {
            return Err(NotSent::Invalid("command deadline expired before socket handoff".into()));
        }
        let written = send_text(&mut connection.transport, text);
        if let Err(WriteError::NotTaken(error)) = written {
            // Nothing was taken: the write did not happen. A closed
            // connection ends; a full buffer keeps it.
            if !connection.transport.can_write()
                && let Some((ended, _)) = self.current.take()
            {
                self.end(ended, now_ns, "closed before handoff".into(), UnknownCause::Disconnected);
            }
            return Err(NotSent::Transport(error));
        }
        connection.next_sequence += 1;
        connection.in_flight.insert(request_id.clone(), InFlight {
            command_id: write.command_id, attempt: write.attempt, deadline_ns: write.deadline_ns, reported: false,
        });
        if let Err(WriteError::MaybeWritten(error)) = written {
            // The frame may have left: it is sent, its outcome unknown, and
            // the connection ends (nothing of this write is retried here).
            if let Some((ended, _)) = self.current.take() {
                self.end(ended, now_ns, format!("write failed: {error}"), UnknownCause::Disconnected);
            }
        }
        Ok(Handoff { epoch, request_id, sent_ns: now_ns })
    }

    /// Read every connection, answer pings, report answers, deadlines and
    /// ended connections. Events are appended to `out` in arrival order.
    fn poll(&mut self, clock: &crate::driver::Clock, out: &mut Vec<CommandEvent>) -> crate::Result<()> {
        let now_ns = clock.now_ns()?;
        if let Some(mut pending) = self.pending.take() {
            match self.read(&mut pending, clock) {
                Ok(()) if self.revoked => self.end(pending, now_ns, "session revoked during logon".into(), UnknownCause::EpochEnded),
                Ok(()) if pending.logon.is_none() => self.ready(pending, now_ns),
                Ok(()) => match Self::alive(&pending, now_ns, None) {
                    Ok(()) => self.pending = Some(pending),
                    Err(reason) => self.end(pending, now_ns, reason, UnknownCause::EpochEnded),
                },
                Err(reason) => self.end(pending, now_ns, reason, UnknownCause::EpochEnded),
            }
        }
        if let Some((mut current, setup_ns)) = self.current.take() {
            // Readiness and the timer can wake the same poll. An answer
            // first observed at or past its deadline is already late.
            self.expire(&mut current, now_ns);
            match self.read(&mut current, clock).and_then(|()| Self::alive(&current, now_ns, self.orders_limit)) {
                Ok(()) => self.current = Some((current, setup_ns)),
                Err(reason) => self.end(current, now_ns, reason, UnknownCause::Disconnected),
            }
        }
        let draining = std::mem::take(&mut self.draining);
        for mut connection in draining {
            self.expire(&mut connection, now_ns);
            match self.read(&mut connection, clock).and_then(|()| Self::alive(&connection, now_ns, None)) {
                Ok(()) => {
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
        Ok(())
    }

    /// Report requests past their deadline once; keep them for a late answer.
    fn expire(&mut self, connection: &mut Connection, now_ns: u64) {
        let Some(epoch) = connection.epoch else { return };
        for (request_id, request) in &mut connection.in_flight {
            request.expire(&mut self.events, epoch, request_id, now_ns);
        }
    }

    /// Whether a connection is still alive: a ping within the venue's pong
    /// deadline, and (on the sending one) no more requests unanswered than
    /// the ORDERS limit the venue reported admits.
    fn alive(connection: &Connection, now_ns: u64, orders_limit: Option<u64>) -> std::result::Result<(), String> {
        if connection.logon.as_ref().is_some_and(|(_, _, _, deadline)| now_ns >= *deadline) {
            return Err("session logon timed out".into());
        }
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
    fn read(&mut self, connection: &mut Connection, clock: &crate::driver::Clock) -> std::result::Result<(), String> {
        loop {
            match receive(&mut connection.transport)? {
                None => break,
                Some(Incoming::Closed) => return Err("closed by the venue".into()),
                Some(Incoming::Ping) => {
                    if let Err(reason) = connection.pongs.debit(false) {
                        abort(&mut connection.transport);
                        connection.aborted = true;
                        return Err(reason);
                    }
                    connection.last_ping_ns = clock.now_ns()?;
                }
                Some(Incoming::Text(text)) => self.answer(connection, &text, clock.now_ns()?)?,
            }
        }
        flush(&mut connection.transport)
    }

    /// One response frame.
    fn answer(&mut self, connection: &mut Connection, text: &str, now_ns: u64) -> crate::Result<()> {
        let response = Reply::parse(text)?;
        let status = response.status.as_u64().and_then(|s| u16::try_from(s).ok());
        let error = response.error();
        let code = error.and_then(|e| e.get("code")).and_then(Value::as_i64);
        let retry_after_seconds = response.retry_seconds(error);
        let msg = error.and_then(|e| e.get("msg")).and_then(Value::as_str).map(str::to_owned);
        if code == Some(-2015) || status == Some(401) {
            self.revoked = true;
            self.events.push_back(CommandEvent::AuthRevoked { epoch: connection.epoch, receive_ns: now_ns, code, msg: msg.clone() });
        }
        let id = response.id.as_str();
        let logon = connection.logon.as_ref().is_some_and(|(pending, ..)| Some(pending.as_str()) == id);
        let Some(status) = status.filter(|s| (100..600).contains(s)) else {
            // Leave malformed replies pending for the connection's Unknown handling.
            return if logon || id.is_some_and(|id| connection.in_flight.contains_key(id)) {
                Err("invalid command response status".into())
            } else {
                Ok(())
            };
        };
        if let Some((_, handshake, permit, deadline_ns)) = connection.logon.take_if(|_| logon) {
            let rate_limits = response.limits();
            let services = [handshake, permit.id()];
            let throttle = if code.is_some_and(crate::outcome::rate_limit_code) && status != 418 { 429 } else { status };
            let accepted = status == 200 && error.is_none() && response.result.is_object();
            permit.finish(accepted, Some(throttle), retry_after_seconds);
            self.events.push_back(CommandEvent::SessionAnswered { receive_ns: now_ns, status, code, rate_limits, services });
            if !accepted {
                return Err(format!("logon refused: {code:?} {msg:?}"));
            }
            if now_ns >= deadline_ns {
                return Err("late session logon answer".into());
            }
            return Ok(());
        }
        let Some((epoch, (id, mut request))) = connection.epoch.and_then(|epoch| {
            connection.in_flight.remove_entry(id?).map(|entry| (epoch, entry))
        }) else {
            if account_limit(status, code) {
                self.events.push_back(CommandEvent::SessionRestriction {
                    receive_ns: now_ns, status, code, retry_after_seconds,
                });
            }
            return Ok(());
        };
        let rate_limits = response.limits();
        let throttled = crate::outcome::rate_limited(status, code) || code == Some(-1008);
        // A batch of readable frames can span several request deadlines.
        // Preserve a late answer for restrictions, after notifying its waiter.
        request.expire(&mut self.events, epoch, &id, now_ns);
        let (request_id, command_id, attempt, after_unknown) = (id, request.command_id, request.attempt, request.reported);
        if let Ok(windows) = &rate_limits
            && let Some(limit) = windows.iter().filter(|(name, _)| name.starts_with("x-mbx-order-count-"))
                .filter_map(|(_, (limit, used))| used.map(|_| limit.capacity)).max()
        {
            self.orders_limit = Some(self.orders_limit.map_or(limit, |known| known.max(limit)));
        }
        let event = match (status, code, !response.result.is_null()) {
            (200, None, true) if error.is_none() => CommandEvent::Accepted {
                epoch, request_id, command_id, attempt, receive_ns: now_ns,
                result: response.result, rate_limits, after_unknown,
            },
            (200, None, _) => {
                request.report_unknown(&mut self.events, epoch, request_id, UnknownCause::InvalidResponse);
                return Ok(());
            }
            _ if throttled => CommandEvent::Throttled {
                epoch, request_id, command_id, attempt, receive_ns: now_ns, status, code, retry_after_seconds, rate_limits, after_unknown,
            },
            (_, code, _) => CommandEvent::ErrorResponse {
                epoch, request_id, command_id, attempt, receive_ns: now_ns, status, code, msg, rate_limits, after_unknown,
            },
        };
        self.events.push_back(event);
        Ok(())
    }

    /// End a connection: its unanswered requests are Unknown with `cause`.
    fn end(&mut self, mut connection: Connection, now_ns: u64, reason: String, cause: UnknownCause) {
        if !connection.aborted {
            close(&mut connection.transport);
        }
        if let Some(epoch) = connection.epoch {
            for (request_id, mut request) in std::mem::take(&mut connection.in_flight) {
                request.report_unknown(&mut self.events, epoch, request_id, cause);
            }
        }
        self.events.push_back(CommandEvent::EpochEnded { epoch: connection.epoch, receive_ns: now_ns, reason });
    }
}

pub(crate) trait CommandFields {
    fn fields(&self) -> impl Iterator<Item = (&str, &str)> + Clone;
}

impl CommandFields for BTreeMap<String, String> {
    fn fields(&self) -> impl Iterator<Item = (&str, &str)> + Clone {
        self.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// Borrow the durable command through serialization. Only the transport
/// owns the volatile fields. The signature never includes itself.
struct WireParams<'a, P> {
    fields: &'a P,
    timestamp: i64,
    recv_window: Option<i64>,
    api_key: Option<&'a str>,
    signature: Option<String>,
}

impl<'a, P: CommandFields> WireParams<'a, P> {
    fn new(params: &'a P, wall_ms: u64, window: Option<u64>) -> Result<Self, NotSent> {
        // The signature payload carries names and values unencoded: every
        // command parameter is plain (client order ids are 34 [a-z0-9]
        // characters, prices and quantities decimals, the rest names and
        // integers), and anything else is refused rather than signed.
        let plain = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        let mut previous = None;
        for (name, value) in params.fields() {
            if matches!(name, "timestamp" | "recvWindow" | "apiKey" | "signature") {
                return Err(NotSent::Invalid(format!("{name} is added by the channel")));
            }
            if !plain(name) || !plain(value) {
                return Err(NotSent::Invalid(format!("parameter {name} is not plain")));
            }
            if previous.is_some_and(|last| last >= name) {
                return Err(NotSent::Invalid("unsorted or duplicate command fields".into()));
            }
            previous = Some(name);
        }
        let integer = |n| i64::try_from(n).map_err(|_| NotSent::Invalid("command time overflow".into()));
        Ok(Self { fields: params, timestamp: integer(wall_ms)?, recv_window: window.map(integer).transpose()?,
            api_key: None, signature: None })
    }

    fn payload(&self) -> String {
        crate::auth::ws_payload(self.fields.fields(), self.api_key, self.recv_window, self.timestamp)
    }
}

impl<P: CommandFields> serde::Serialize for WireParams<'_, P> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error, SerializeMap};
        let mut map = serializer.serialize_map(None)?;
        for (name, value) in self.fields.fields() {
            if name == "modifyId" {
                let id = value.parse::<i64>().map_err(|_| S::Error::custom("invalid modifyId"))?;
                if value.starts_with('+') || value.starts_with("-0") || (value.len() > 1 && value.starts_with('0')) {
                    return Err(S::Error::custom("noncanonical modifyId"));
                }
                map.serialize_entry(name, &id)?;
            } else {
                map.serialize_entry(name, value)?;
            }
        }
        map.serialize_entry("timestamp", &self.timestamp)?;
        if let Some(window) = self.recv_window { map.serialize_entry("recvWindow", &window)?; }
        if let Some(key) = self.api_key { map.serialize_entry("apiKey", key)?; }
        if let Some(signature) = &self.signature { map.serialize_entry("signature", signature)?; }
        map.end()
    }
}

fn frame<P: CommandFields>(id: &str, method: &str, params: WireParams<'_, P>) -> Result<String, NotSent> {
    #[derive(serde::Serialize)]
    #[serde(bound(serialize = "P: CommandFields"))]
    struct Request<'a, P> {
        id: &'a str,
        method: &'a str,
        params: WireParams<'a, P>,
    }
    serde_json::to_string(&Request { id, method, params })
        .map_err(|error| NotSent::Invalid(error.to_string()))
}

#[test]
fn command_frame_preserves_signed_types() {
    let mut fields: BTreeMap<String, String> = BTreeMap::from([
        ("price".into(), "1.2300".into()), ("quantity".into(), "2".into()), ("modifyId".into(), "42".into()),
    ]);
    for now in [123, 124] {
        let mut params = WireParams::new(&fields, now, Some(5000)).unwrap();
        params.api_key = Some("test");
        params.signature = Some("sample".into());
        assert_eq!(params.payload(), format!("apiKey=test&modifyId=42&price=1.2300&quantity=2&recvWindow=5000&timestamp={now}"));
        let text = frame("a", "order.modify", params).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), serde_json::json!({
            "id":"a","method":"order.modify","params":{"timestamp":now,"price":"1.2300","quantity":"2",
                "recvWindow":5000,"modifyId":42,"apiKey":"test","signature":"sample"}
        }));
    }
    fields.insert("modifyId".into(), "042".into());
    assert!(frame("a","order.modify",WireParams::new(&fields,123,Some(5000)).unwrap()).is_err());
    fields.insert("timestamp".into(), "123".into());
    assert!(WireParams::new(&fields,123,None).is_err());
}

/// The next instant (monotonic ns) the channel has something to do without
/// a frame arriving: the earliest unreported deadline in flight, the pong
/// deadline of a connection, or the rotation of the sending one.
impl CommandChannel {
    /// `rotation`: whether the rotation time counts (not while a successor
    /// is being connected, a retry is waiting or the channel is halted:
    /// a rotation time already past would otherwise spin the IO thread).
    pub(crate) fn next_wake(&self, rotation: bool) -> Option<u64> {
        let connections = self.current.iter().map(|(connection, _)| connection).chain(&self.draining).chain(&self.pending);
        let mut next: Option<u64> = None;
        let mut at = |ns: u64| next = Some(next.map_or(ns, |known| known.min(ns)));
        // HMAC adoption and failed writes can queue events outside poll.
        if !self.events.is_empty() {
            at(0);
        }
        for connection in connections {
            if let Some((_, _, _, deadline)) = &connection.logon {
                at(*deadline);
            }
            at(connection.last_ping_ns.saturating_add(PONG_DEADLINE_NS).saturating_add(1));
            for request in connection.in_flight.values().filter(|request| !request.reported) {
                at(request.deadline_ns);
            }
        }
        if let Some((current, setup_ns)) = &self.current
            && self.pending.is_none()
            && rotation
        {
            at(current.started_ns.saturating_add(CONNECTION_LIFETIME_NS).saturating_sub(*setup_ns));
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
    channel: CommandChannel,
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
    clock: crate::driver::Clock,
}

const INTERRUPT: mio::Token = mio::Token(0);

impl CommandIo {
    /// Start the IO thread. `clock`: the Core's monotonic ns (the domain of
    /// `CommandWrite::deadline_ns`); `waker`: woken whenever events arrive.
    pub(crate) fn start(
        signing: Signing,
        run: &str,
        policy: ConnectPolicy,
        clock: crate::driver::Clock,
        waker: crate::wake::Waker,
        broker: std::sync::Arc<crate::broker::Broker>,
    ) -> std::result::Result<Self, String> {
        let channel = CommandChannel::new(signing, run)?;
        let poll = mio::Poll::new().map_err(|error| error.to_string())?;
        let interrupt = std::sync::Arc::new(mio::Waker::new(poll.registry(), INTERRUPT).map_err(|error| error.to_string())?);
        let shared = std::sync::Arc::new((
            std::sync::Mutex::new(Shared { channel, waiting: BTreeMap::new(), session: VecDeque::new(), halted: None }),
            std::sync::Condvar::new(),
        ));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (thread_shared, thread_stop, thread_clock) = (std::sync::Arc::clone(&shared), std::sync::Arc::clone(&stop), clock.clone());
        std::thread::Builder::new()
            .name("ws-fapi-commands".into())
            .spawn({
                let interrupt = std::sync::Arc::clone(&interrupt);
                move || {
                    crate::model_lifecycle::placement::leave_event_core();
                    if let Err(reason) = io_loop(
                        poll, &thread_shared, thread_stop, thread_clock, policy, &waker, broker, interrupt,
                    ) {
                        thread_shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                            .halted.get_or_insert(reason);
                        // The driver reads the same failing clock on its next turn.
                        waker.wake();
                    }
                }
            })
            .map_err(|error| format!("command IO thread: {error}"))?;
        Ok(Self { shared, stop, interrupt, clock })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reads leave the admission thread before handoff. Reacquire the
    /// same term before locking the channel, never across the response wait.
    pub(crate) fn send_read(&self, write: CommandWrite, authority: &mm_core::fencing::Authority,
        owner: &str, term: u64, permit: impl FnOnce() -> crate::Result<()>,
    ) -> std::result::Result<Handoff, NotSent> {
        if !matches!(write.method, WsMethod::Status | WsMethod::AccountStatus | WsMethod::AccountPosition) {
            return Err(NotSent::Invalid("mutating method on read channel".into()));
        }
        // Keep file I/O outside the channel mutex, as for order writes.
        let sample = self.clock.fencing_sample().map_err(NotSent::Invalid)?;
        let guard = authority.guard(owner, term, &sample, 0).map_err(NotSent::Invalid)?;
        let result = self.send_validated(write, None, || {
            let now = self.clock.fencing_sample()?;
            if now.epoch != guard.lease.epoch || now.lower_ns < sample.upper_ns || now.upper_ns >= guard.lease.valid_until_ns {
                return Err("read authority expired before socket handoff".into());
            }
            // Keep queued reads revocable through lock contention and signing.
            permit()?;
            self.clock.now_ns()
        });
        guard.finish();
        result
    }

    /// Revalidate the caller's authority window after locking and signing,
    /// immediately before the transport takes the frame.
    pub(crate) fn send_validated(
        &self, write: CommandWrite<impl CommandFields>, sibling: Option<&(u64, Handoff)>,
        validate: impl FnOnce() -> crate::Result<u64>,
    ) -> std::result::Result<Handoff, NotSent> {
        let mut shared = self.lock();
        if let Some(reason) = &shared.halted {
            return Err(NotSent::Transport(reason.clone()));
        }
        // The IO thread may have received a reply since the service
        // thread's last poll. Keep this check and the write under one
        // lock, so no already-received resolution can be skipped.
        let prior = if let Some((command_id, handoff)) = sibling {
            if shared.waiting.get(&handoff.request_id).is_some_and(Option::is_some) {
                return Err(NotSent::PeerReady);
            }
            let pending = shared.channel.current.as_ref()
                .filter(|(connection, _)| connection.epoch == Some(handoff.epoch))
                .and_then(|(connection, _)| connection.in_flight.get(&handoff.request_id))
                .filter(|pending| !pending.reported && pending.command_id == *command_id
                    && pending.command_id != write.command_id
                    && shared.waiting.get(&handoff.request_id).is_some_and(Option::is_none))
                .ok_or_else(|| NotSent::Invalid("joint command no longer pending on this connection".into()))?;
            Some((handoff.sent_ns, pending.deadline_ns))
        } else { None };
        // A late account restriction may have arrived after the driver
        // drained session events. Do not pass it on the way to the socket.
        if shared.session.iter().chain(shared.waiting.values().flatten())
            .any(CommandEvent::pending_restriction)
        {
            return Err(NotSent::Budget("pending command session restriction".into()));
        }
        let wall_ms = crate::rest::system_wall_ms().map_err(NotSent::Invalid)?;
        let handoff = shared.channel.send_with_clock(write, wall_ms, || {
            // The validator samples after fencing. Use the same instant for
            // quote validity, sibling expiry and the recorded frame handoff.
            let now = validate().map_err(NotSent::Invalid)?;
            if prior.is_some_and(|(sent, deadline)| now < sent || now >= deadline) {
                return Err(NotSent::Invalid("joint handoff outside sibling window".into()));
            }
            Ok(now)
        });
        if let Ok(sent) = &handoff {
            shared.waiting.insert(sent.request_id.clone(), None);
        }
        // A refused write on a closed socket may also have retired an
        // epoch and queued Unknown for other requests on the socket.
        let wake = handoff.is_ok() || !shared.channel.events.is_empty();
        drop(shared);
        if wake { let _ = self.interrupt.wake(); }
        handoff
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

    /// Check for an answer and retire an expired waiter under one lock.
    /// An answer racing expiry either returns here or reaches the session
    /// queue, so even a late throttle reaches the account owner.
    pub(crate) fn take(&self, handoff: &Handoff, expired: bool) -> Option<CommandEvent> {
        let mut shared = self.lock();
        if expired || shared.waiting.get(&handoff.request_id).is_some_and(Option::is_some) {
            return shared.waiting.remove(&handoff.request_id).flatten();
        }
        None
    }

    /// A terminal poll failure can leave an adopted socket without an
    /// EpochEnded event. It cannot carry any further requests.
    pub(crate) fn halted(&self) -> bool {
        self.lock().halted.is_some()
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
    shared: &std::sync::Arc<(std::sync::Mutex<Shared>, std::sync::Condvar)>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    clock: crate::driver::Clock,
    policy: ConnectPolicy,
    waker: &crate::wake::Waker,
    broker: std::sync::Arc<crate::broker::Broker>,
    interrupt: std::sync::Arc<mio::Waker>,
) -> crate::Result<()> {
    type Handshake = std::sync::mpsc::Receiver<std::result::Result<
        (Feed, u64, Option<crate::broker::Permit>), ConnectError>>;
    let session = shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).channel.signing.session();
    let (lock, arrived) = shared.as_ref();
    let lock = || lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // The interrupt waker remains registered even with no connections.
    let mut event_slots = 1;
    let mut events = mio::Events::with_capacity(event_slots);
    let mut next_token = 1usize;
    let mut failures = 0u32;
    // The handshake in progress (its start), and when a retry may start.
    let mut connecting: Option<(u64, Handshake)> = None;
    let mut retry_at: Option<u64> = None;
    let deadline = |now: u64, delay: std::time::Duration| {
        let ns = u64::try_from(delay.as_nanos()).map_err(|_| "command retry delay overflow")?;
        now.checked_add(ns).ok_or("command retry deadline overflow")
    };
    let back_off = |error: Option<&ConnectError>, now_ns: u64, failures: &mut u32, retry_at: &mut Option<u64>| -> Option<String> {
        match super::reconnect_delay(error, *failures) {
            Some(delay) => {
                let at = match deadline(now_ns, delay) {
                    Ok(at) => at,
                    Err(reason) => return Some(reason.to_owned()),
                };
                *failures = failures.saturating_add(1);
                *retry_at = Some(at);
                None
            }
            None => Some(error.map_or_else(|| "reconnecting ruled out".to_owned(), ToString::to_string)),
        }
    };
    while !stop.load(std::sync::atomic::Ordering::Acquire) {
        let now_ns = clock.now_ns()?;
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
                        let adopted_ns = clock.now_ns()?;
                        let adopted = crate::rest::system_wall_ms().map_err(NotSent::Invalid)
                            .and_then(|wall_ms| lock().channel.adopt(feed, started_ns, adopted_ns, wall_ms, policy.timeout, id, permit));
                        match adopted {
                            // Ed25519 setup only succeeds after session.logon.
                            Ok(()) if !session => failures = 0,
                            Ok(()) => {}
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
                        let refused_ns = clock.now_ns()?;
                        let delay = super::reconnect_delay(None, 0).ok_or("no admission retry interval")?;
                        retry_at = Some(deadline(refused_ns, delay)?);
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
        // A temporary change in rotation demand cannot cancel a venue
        // cooldown. Retire only an elapsed timer to avoid zero-time polling.
        if halted || (!want && retry_at.is_some_and(|at| now_ns >= at)) {
            retry_at = None;
        }
        if want && !halted && connecting.is_none() && retry_at.is_none_or(|at| now_ns >= at) {
            retry_at = None;
            // Never wait for the Trader's durable admission on the poll
            // thread or under its channel mutex. The old epoch still serves.
            let (sender, receiver) = std::sync::mpsc::channel();
            let wake = std::sync::Arc::clone(&interrupt);
            let broker = std::sync::Arc::clone(&broker);
            let events = std::sync::Arc::clone(shared);
            let notify = waker.clone();
            let spawned = std::thread::Builder::new().name("ws-fapi-connect".into()).spawn(move || {
                crate::model_lifecycle::placement::leave_event_core();
                let admit = |request| broker.authorize(request).map_err(|reason| {
                    events.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                        .session.push_back(CommandEvent::SetupRefused { request, reason: reason.clone() });
                    notify.wake();
                    ConnectError::Transport(reason)
                });
                let result = admit(mm_core::service::Kind::WsCommandHandshake).and_then(|permit| {
                    let id = permit.id();
                    let result = permit.check().map_err(ConnectError::Transport).and_then(|_| connect(policy.timeout, policy.max_message));
                    let throttle = result.as_ref().err().and_then(ConnectError::throttle);
                    permit.finish(result.is_ok(), throttle.map(|t| t.0), throttle.and_then(|t| t.1));
                    let feed = result?;
                    let logon = session.then(|| admit(mm_core::service::Kind::WsCommandLogon)).transpose()?;
                    Ok((feed, id, logon))
                });
                let _ = sender.send(result);
                let _ = wake.wake();
            });
            match spawned {
                Ok(_) => connecting = Some((clock.now_ns()?, receiver)),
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
        let (mut next, registered) = {
            let shared = lock();
            let channel = &shared.channel;
            let sockets = channel.draining.len() + usize::from(channel.current.is_some())
                + usize::from(channel.pending.is_some());
            (channel.next_wake(rotation), sockets + 1)
        };
        if registered > event_slots {
            event_slots = registered;
            events = mio::Events::with_capacity(event_slots);
        }
        if let Some(at) = retry_at {
            next = Some(next.map_or(at, |known| known.min(at)));
        }
        let before_poll = clock.now_ns()?;
        let timeout = next.map(|at| std::time::Duration::from_nanos(at.saturating_sub(before_poll)));
        super::wait_ready(&mut poll, &mut events, timeout)?;
        let mut out = Vec::new();
        let mut shared = lock();
        shared.channel.poll(&clock, &mut out)?;
        if shared.channel.revoked {
            shared.halted.get_or_insert_with(|| "command session revoked".into());
        } else if session {
            // A refused, disconnected or unanswered logon ends before it
            // owns an epoch. Back off exactly as for a failed handshake.
            for event in &out {
                match event {
                    CommandEvent::EpochStarted { .. } => failures = 0,
                    CommandEvent::EpochEnded { epoch: None, .. } => {
                        if let Some(reason) = back_off(None, clock.now_ns()?, &mut failures, &mut retry_at) {
                            shared.halted.get_or_insert(reason);
                        }
                    }
                    _ => {}
                }
            }
        }
        if out.is_empty() {
            continue;
        }
        for event in out {
            let id = match &event {
                CommandEvent::Accepted { request_id, .. }
                | CommandEvent::ErrorResponse { request_id, .. }
                | CommandEvent::Throttled { request_id, .. }
                | CommandEvent::Unknown { request_id, .. } => Some(request_id),
                _ => None,
            };
            match id.and_then(|id| shared.waiting.get_mut(id).filter(|slot| slot.is_none())) {
                Some(slot) => *slot = Some(event),
                None => shared.session.push_back(event),
            }
        }
        drop(shared);
        arrived.notify_all();
        waker.wake();
    }
    Ok(())
}
