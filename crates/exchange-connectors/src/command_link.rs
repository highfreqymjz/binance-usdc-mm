//! The ordinary command path's semantics over the ws-fapi transport (final
//! design "Binance 连接"; transport: `network::command`).
//!
//! An ordinary command (`execution::Wire::Ws`) is handed to the one command
//! connection at the same socket handoff point a REST write uses, after its
//! durable Attempt and under the same authority lease and permit checks
//! (`execution::AsyncDispatch`). Its answer is read back as the response a
//! REST write would have produced, so one set of outcome rules
//! (`outcome::classify`, `execution::settle`) books it: an acceptance, a
//! stated refusal, a throttle, or an unknown outcome the Core keeps until
//! reconciliation proves it. Nothing is resent and nothing falls back to
//! REST.

use crate::network::command::CommandEvent;
use crate::rest::Response;
use std::collections::BTreeMap;

/// The WebSocket API's own request limits, read at deployment (the
/// configuration generator, as it reads the REST windows from
/// exchangeInfo): one handshake (weight 5) and one unsigned read-only
/// `session.status` (weight 2) on the production command endpoint, whose
/// answer carries the venue's `rateLimits` (on by default). Returns the
/// whole answer (status, result and rateLimits; no key material is sent or
/// returned). Err when no answer with rate limits arrives within `timeout`.
pub fn read_ws_rate_limits(timeout: std::time::Duration, max_message: usize) -> crate::Result<serde_json::Value> {
    use crate::network::command::{self, Incoming};
    let deadline = std::time::Instant::now().checked_add(timeout).ok_or("ws-fapi read deadline overflow")?;
    let mut feed = crate::network::command::connect(timeout, max_message).map_err(|error| format!("ws-fapi connect: {error:?}"))?;
    let mut poll = mio::Poll::new().map_err(|e| e.to_string())?;
    crate::network::register(&poll, &mut feed, mio::Token(0))?;
    let mut events = mio::Events::with_capacity(1);
    let request = serde_json::json!({ "id": "limits", "method": crate::binance_request_load::WS_SESSION_STATUS.method }).to_string();
    command::send_text(&mut feed, request).map_err(|error| format!("ws-fapi write: {error:?}"))?;
    command::flush(&mut feed)?;
    let mut pongs = command::command_pongs();
    let answer = loop {
        if std::time::Instant::now() >= deadline {
            command::close(&mut feed);
            return Err("ws-fapi session.status unanswered within the timeout".into());
        }
        match command::receive(&mut feed).map_err(|error| format!("ws-fapi read: {error:?}"))? {
            Some(Incoming::Text(text)) => {
                let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| "non-JSON ws-fapi answer")?;
                if value["id"] == "limits" {
                    break value;
                }
            }
            // The socket answers pings itself (tungstenite queues the pong).
            Some(Incoming::Ping) => {
                if let Err(reason) = pongs.debit(false) {
                    command::abort(&mut feed);
                    return Err(reason);
                }
                command::flush(&mut feed)?;
            }
            Some(Incoming::Closed) => return Err("ws-fapi connection closed before the answer".into()),
            // Nothing waiting: a one-off deployment read, not a hot path.
            None => {
                command::flush(&mut feed)?;
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                crate::network::wait_ready(&mut poll, &mut events, Some(left))?;
            }
        }
    };
    command::close(&mut feed);
    if !answer["rateLimits"].is_array() {
        return Err("ws-fapi answer carries no rateLimits".into());
    }
    Ok(answer)
}

/// What an identity check (`order.status` of an ordinary command whose
/// outcome is unknown, `Driver::verify_identities`) books: the receipt of the
/// order the venue reports when the command is still unknown, the answer is
/// a complete 200 with one valid order record, and that order matches the
/// command (`reconcile::receipt`); None leaves the command to
/// reconciliation — no order, a refusal, an order that does not show the
/// command's effect (an amendment whose order is unchanged), or a command
/// already resolved (nothing is booked twice). `query_started_ns` is when
/// the check was sent. Pure, for the protocol counterexamples.
pub(crate) fn identity_receipt(
    binding: &crate::execution::Binding, state: &mm_core::engine::State, command_id: u64, response: &Response,
    query_started_ns: u64,
) -> Option<mm_core::engine::Receipt> {
    let intent = state.commands.get(&command_id)?;
    if intent.status != mm_core::engine::CommandStatus::Unknown || !response.complete || response.status != 200 {
        return None;
    }
    // order.status describes the order at query time. A Post or Amend
    // may already have filled or expired by then. The immediate write
    // classifier requires a live ACK and would discard such evidence.
    let order = crate::reconcile::order_status(binding, response).ok()?;
    crate::reconcile::receipt(binding, state, command_id, &order, query_started_ns).ok()
}

/// Why a written request has no booked answer: the Core keeps its command
/// unknown (its risk stays, it is never resent) until private evidence or
/// reconciliation shows what the venue did.
pub(crate) const UNKNOWN_PREFIX: &str = "ws-fapi outcome unknown";

/// Acquisition is stamped at the socket on the same clock as handoff.
/// Waiting for the driver to poll never changes this evidence.
pub(crate) fn timed_response(event: Option<CommandEvent>) -> crate::Result<(Response, u64)> {
    let received = match &event {
        Some(CommandEvent::Accepted { receive_ns, .. }
            | CommandEvent::ErrorResponse { receive_ns, .. }
            | CommandEvent::Throttled { receive_ns, .. }) => Some(*receive_ns),
        _ => None,
    };
    let response = response_of(event)?;
    Ok((response, received.ok_or("command response lacks receive time")?))
}

/// The answer to a ws-fapi request as the response a REST write would have
/// produced: an acceptance as status 200 with the order `result`, a stated
/// refusal or throttle with its status and `{code, msg}`, with the counts
/// its `rateLimits` report. Err: no answer the outcome
/// rules can read (unknown, or the session revoked): the outcome is unknown.
pub(crate) fn response_of(event: Option<CommandEvent>) -> crate::Result<Response> {
    let mut retry_after_seconds = None;
    let (status, body, rate_limits) = match event {
        Some(CommandEvent::Accepted { result, rate_limits, .. }) => (200, result, rate_limits),
        Some(CommandEvent::ErrorResponse { status, code, msg, rate_limits, .. }) => {
            (status, serde_json::json!({ "code": code, "msg": msg }), rate_limits)
        }
        Some(CommandEvent::SessionRestriction { status, code, retry_after_seconds: retry, .. }) => {
            retry_after_seconds = retry;
            (status, serde_json::json!({ "code": code }), Ok(BTreeMap::new()))
        }
        Some(CommandEvent::Throttled { status, code, rate_limits, retry_after_seconds: retry, .. }) => {
            retry_after_seconds = retry;
            (status, serde_json::json!({ "code": code }), rate_limits)
        }
        Some(CommandEvent::Unknown { cause, .. }) => return Err(format!("{UNKNOWN_PREFIX}: {cause:?}")),
        Some(CommandEvent::AuthRevoked { code, .. }) => {
            return Err(format!("{UNKNOWN_PREFIX}: session revoked ({code:?})"));
        }
        Some(other) => return Err(format!("{UNKNOWN_PREFIX}: unexpected event {other:?}")),
        None => return Err(format!("{UNKNOWN_PREFIX}: no answer by the completion deadline")),
    };
    let mut response = Response {
        complete: true,
        status,
        body: serde_json::to_vec(&body).map_err(|error| error.to_string())?,
        retry_after_seconds,
        counters: BTreeMap::new(),
        derived: None,
    };
    // The channel already decoded this result. Keep the serialized bytes as evidence.
    response.derive_json(None, Ok(body));
    // Only valid counters inform usage. Keep the local reservation and
    // preserve correlated results, errors, throttles and restrictions even
    // when the optional usage metadata is malformed.
    if let Ok(windows) = rate_limits {
        response.counters = crate::binance_request_load::ws_counters(&windows);
    }
    Ok(response)
}

#[test]
fn bad_usage_cannot_erase_a_correlated_answer() {
    let result = serde_json::json!({"orderId":42,"status":"NEW"});
    let (ack, at) = timed_response(Some(CommandEvent::Accepted {
        epoch: 1, request_id: "a".into(), command_id: 1, attempt: 1,
        receive_ns: 17, result: result.clone(), rate_limits: Err("invalid number".into()), after_unknown: false,
    })).unwrap();
    assert_eq!((ack.status, at), (200, 17));
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&ack.body).unwrap(), result);
    assert!(ack.counters.is_empty());
    let (limited, _) = timed_response(Some(CommandEvent::Throttled {
        epoch: 1, request_id: "b".into(), command_id: 2, attempt: 1,
        receive_ns: 20, status: 429, code: Some(-1015), retry_after_seconds: Some(4),
        rate_limits: Err("invalid number".into()), after_unknown: false,
    })).unwrap();
    assert_eq!((limited.status, limited.retry_after_seconds), (429, Some(4)));
    assert!(timed_response(None).is_err());
}
