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

use crate::network::command::{CommandEvent, CommandWrite, Handoff, NotSent, RateLimit};
use crate::rest::Response;
use std::collections::BTreeMap;

/// The command connection as the order writer sees it: a nonblocking send
/// and a nonblocking take of one request's answer. Implemented over the transport's
/// IO owner, which reads the connection and routes each answer to the
/// request it belongs to.
pub(crate) trait CommandSender: Send + Sync {
    /// Validate the dispatch window at the transport's handoff boundary.
    fn send_validated(
        &self, write: CommandWrite, validate: &mut dyn FnMut() -> crate::Result<()>,
    ) -> std::result::Result<Handoff, NotSent>;
    /// The answer to `handoff` if it has come, without waiting.
    fn take(&self, handoff: &Handoff) -> Option<CommandEvent>;
    /// Stop awaiting `handoff`: a later answer goes to the session queue.
    fn abandon(&self, handoff: &Handoff);
}

impl CommandSender for crate::network::command::CommandIo {
    fn send_validated(
        &self, write: CommandWrite, validate: &mut dyn FnMut() -> crate::Result<()>,
    ) -> std::result::Result<Handoff, NotSent> {
        crate::network::command::CommandIo::send_validated(self, write, validate)
    }
    fn take(&self, handoff: &Handoff) -> Option<CommandEvent> {
        crate::network::command::CommandIo::take(self, handoff)
    }
    fn abandon(&self, handoff: &Handoff) {
        crate::network::command::CommandIo::abandon(self, handoff)
    }
}

/// The ws-fapi request of a durable ordinary command (`execution::prepare`
/// on the ws path): its method and parameters, the REST parameters of the
/// same command plus `newOrderRespType=ACK` on a place. None: the command
/// is protective and goes by REST. A pure function for the protocol
/// counterexamples (tests only).
#[cfg(test)]
pub(crate) fn ws_request(
    binding: &crate::execution::Binding, state: &mm_core::engine::State, command: &mm_core::joint::control::Command,
) -> crate::Result<Option<(crate::network::command::WsMethod, BTreeMap<String, String>)>> {
    Ok(match crate::execution::prepare(binding, state, command)? {
        crate::execution::Wire::Ws { method, params } => Some((method, params)),
        crate::execution::Wire::Rest(_) => None,
    })
}

/// What the Core books of a ws-fapi answer to command `id` (pure; the
/// dispatch applies it): the command's receipt when the answer proves an
/// acceptance or a refusal (`execution::receipt_of`, the REST rules), Err
/// with the reason when the outcome is unknown and the command stays
/// unknown until reconciliation. For the protocol counterexamples (tests
/// only).
#[cfg(test)]
pub(crate) fn ws_receipt(
    binding: &crate::execution::Binding, state: &mm_core::engine::State, id: u64, event: Option<CommandEvent>,
) -> crate::Result<mm_core::engine::Receipt> {
    let response = response_of(event)?;
    let evidence = crate::hash(&serde_json::to_vec(&response).map_err(|error| error.to_string())?);
    crate::execution::receipt_of(binding, state, id, &response, &evidence)
}

/// The WebSocket API's own request limits, read at deployment (the
/// configuration generator, as it reads the REST windows from
/// exchangeInfo): one handshake (weight 5) and one unsigned read-only
/// `session.status` (weight 2) on the production command endpoint, whose
/// answer carries the venue's `rateLimits` (on by default). Returns the
/// whole answer (status, result and rateLimits; no key material is sent or
/// returned). Err when no answer with rate limits arrives within `timeout`.
pub fn read_ws_rate_limits(timeout: std::time::Duration, max_message: usize) -> crate::Result<serde_json::Value> {
    use crate::network::command::{CommandPongWindow, Incoming, Transport};
    let deadline = std::time::Instant::now().checked_add(timeout).ok_or("ws-fapi read deadline overflow")?;
    let mut feed = crate::network::command::connect(timeout, max_message).map_err(|error| format!("ws-fapi connect: {error:?}"))?;
    let request = serde_json::json!({ "id": "limits", "method": "session.status" }).to_string();
    Transport::send_text(&mut feed, &request).map_err(|error| format!("ws-fapi write: {error:?}"))?;
    Transport::flush(&mut feed)?;
    let mut pongs = CommandPongWindow::default();
    let answer = loop {
        if std::time::Instant::now() >= deadline {
            Transport::close(&mut feed);
            return Err("ws-fapi session.status unanswered within the timeout".into());
        }
        match Transport::receive(&mut feed).map_err(|error| format!("ws-fapi read: {error:?}"))? {
            Some(Incoming::Text(text)) => {
                let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| "non-JSON ws-fapi answer")?;
                if value["id"] == "limits" {
                    break value;
                }
            }
            // The socket answers pings itself (tungstenite queues the pong).
            Some(Incoming::Ping(_)) => {
                if let Err(reason) = pongs.admit() {
                    Transport::abort(&mut feed);
                    return Err(reason);
                }
                Transport::flush(&mut feed)?;
            }
            Some(Incoming::Closed) => return Err("ws-fapi connection closed before the answer".into()),
            // Nothing waiting: a one-off deployment read, not a hot path.
            None => {
                Transport::flush(&mut feed)?;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    };
    Transport::close(&mut feed);
    if !answer["rateLimits"].is_array() {
        return Err("ws-fapi answer carries no rateLimits".into());
    }
    // The same parser the runtime calibrates with.
    crate::binance_request_load::parse_ws_rate_limits(&answer["rateLimits"])?;
    Ok(answer)
}

/// What an identity check (`order.status` of an ordinary command whose
/// outcome is unknown, `Driver::verify_identities`) books: the receipt of the
/// order the venue reports when the command is still unknown, the answer is
/// a 200 with an order the outcome rules accept, and that order matches the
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
    if intent.status != mm_core::engine::CommandStatus::Unknown || response.status != 200 {
        return None;
    }
    match crate::outcome::classify(binding, crate::outcome::Operation::of(&intent.command.action), response) {
        crate::outcome::Verdict::Accepted(order) => crate::reconcile::receipt(binding, state, command_id, &order, query_started_ns).ok(),
        _ => None,
    }
}

/// Why a written request has no booked answer: the Core keeps its command
/// unknown (its risk stays, it is never resent) until private evidence or
/// reconciliation shows what the venue did.
pub(crate) const UNKNOWN_PREFIX: &str = "ws-fapi outcome unknown";

/// The answer to a ws-fapi request as the response a REST write would have
/// produced: an acceptance as status 200 with the order `result`, a stated
/// refusal or throttle with its status and `{code, msg}`, with the counts
/// its `rateLimits` report (`counters_of`). Err: no answer the outcome
/// rules can read (unknown, or the session revoked): the outcome is unknown.
pub(crate) fn response_of(event: Option<CommandEvent>) -> crate::Result<Response> {
    let mut retry_after_seconds = None;
    let (status, body, rate_limits) = match event {
        Some(CommandEvent::Accepted { result, rate_limits, .. }) => (200, result, rate_limits),
        Some(CommandEvent::Rejected { status, code, msg, rate_limits, .. }) => {
            (status, serde_json::json!({ "code": code, "msg": msg }), rate_limits)
        }
        Some(CommandEvent::Throttled { status, code, rate_limits, retry_after_seconds: retry, .. }) => {
            retry_after_seconds = retry;
            (status, serde_json::json!({ "code": code }), rate_limits)
        }
        Some(CommandEvent::Unknown { cause, .. }) => return Err(format!("{UNKNOWN_PREFIX}: {cause:?}")),
        Some(CommandEvent::AuthRevoked { code, .. }) => {
            return Err(format!("{UNKNOWN_PREFIX}: session revoked ({code})"));
        }
        Some(other) => return Err(format!("{UNKNOWN_PREFIX}: unexpected event {other:?}")),
        None => return Err(format!("{UNKNOWN_PREFIX}: no answer by the completion deadline")),
    };
    Ok(Response {
        complete: true,
        status,
        body: serde_json::to_vec(&body).map_err(|error| error.to_string())?,
        retry_after_seconds,
        counters: counters_of(&rate_limits)?,
        derived: None,
    })
}

/// The venue's counts in `rate_limits`, by the counter dimension the budget
/// books them under (`binance_request_load::parse_ws_rate_limits`): the
/// WebSocket API's own weight pool, and the account order counts shared
/// with REST.
pub(crate) fn counters_of(rate_limits: &[RateLimit]) -> crate::Result<BTreeMap<String, u64>> {
    let rows: Vec<serde_json::Value> = rate_limits.iter().map(|limit| serde_json::json!({
        "rateLimitType": limit.kind, "interval": limit.interval, "intervalNum": limit.interval_num,
        "limit": limit.limit, "count": limit.count,
    })).collect();
    Ok(crate::binance_request_load::parse_ws_rate_limits(&serde_json::Value::Array(rows))?
        .into_iter().map(|(dimension, (_, count))| (dimension, count)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::command::UnknownCause;

    fn limits() -> Vec<RateLimit> {
        vec![
            RateLimit { kind: "ORDERS".into(), interval: "SECOND".into(), interval_num: 10, limit: 300, count: 2 },
            RateLimit { kind: "REQUEST_WEIGHT".into(), interval: "MINUTE".into(), interval_num: 1, limit: 2400, count: 7 },
        ]
    }

    /// An acceptance reads as a REST 200 with its order; a refusal as its
    /// status and code; the order count and the WebSocket API's own weight
    /// are counted in their own dimensions; an unknown answer is no response.
    #[test]
    fn answers_read_as_rest_responses() {
        let accepted = response_of(Some(CommandEvent::Accepted {
            epoch: 0, request_id: "0-1".into(), command_id: 9, attempt: 4, receive_ns: 1, after_unknown: false,
            result: serde_json::json!({ "orderId": 1, "status": "NEW" }), rate_limits: limits(),
        })).unwrap();
        assert_eq!(accepted.status, 200);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&accepted.body).unwrap()["status"], "NEW");
        assert_eq!(accepted.counters, BTreeMap::from([
            ("x-mbx-order-count-10s".to_string(), 2), ("ws-fapi-used-weight-1m".to_string(), 7),
        ]));
        let rejected = response_of(Some(CommandEvent::Rejected {
            epoch: 0, request_id: "0-2".into(), command_id: 9, attempt: 4, receive_ns: 1, after_unknown: false,
            status: 400, code: -5022, msg: "post only".into(), rate_limits: Vec::new(),
        })).unwrap();
        assert_eq!((rejected.status, serde_json::from_slice::<serde_json::Value>(&rejected.body).unwrap()["code"].as_i64()), (400, Some(-5022)));
        let unknown = response_of(Some(CommandEvent::Unknown {
            epoch: 0, request_id: "0-3".into(), command_id: 9, attempt: 4, cause: UnknownCause::Timeout(-1007),
        }));
        assert!(unknown.unwrap_err().starts_with(UNKNOWN_PREFIX));
        assert!(response_of(None).unwrap_err().starts_with(UNKNOWN_PREFIX));
    }
}
