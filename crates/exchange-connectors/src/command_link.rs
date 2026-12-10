//! The ordinary command path's semantics over the ws-fapi transport (final
//! design R4 closing line 12; transport: `network::command`, A4).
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
/// and a wait for one request's answer. Implemented over the transport's
/// IO owner (A4), which reads the connection and routes each answer to the
/// request it belongs to.
pub(crate) trait CommandSender: Send + Sync {
    /// Hand `write` to the sending connection now.
    fn send(&self, write: CommandWrite) -> std::result::Result<Handoff, NotSent>;
    /// The answer to `handoff`, waiting until `until` at most; None when
    /// none came by then.
    fn wait(&self, handoff: &Handoff, until: std::time::Instant) -> Option<CommandEvent>;
}

/// Why a written request has no booked answer: the Core keeps its command
/// unknown (its risk stays, it is never resent) until private evidence or
/// reconciliation shows what the venue did.
pub(crate) const UNKNOWN_PREFIX: &str = "ws-fapi outcome unknown";

/// The answer to a ws-fapi request as the response a REST write would have
/// produced: an acceptance as status 200 with the order `result`, a stated
/// refusal or throttle with its status and `{code, msg}`. The ORDERS rate
/// limits it reports are the account's order counters, shared with REST
/// (`x-mbx-order-count-<n><unit>`); the connection's request weight is not
/// REST's and is not booked as it. Err: no answer the outcome rules can
/// read (unknown, or the session revoked): the outcome is unknown.
pub(crate) fn response_of(event: Option<CommandEvent>) -> crate::Result<Response> {
    let (status, body, rate_limits) = match event {
        Some(CommandEvent::Accepted { result, rate_limits, .. }) => (200, result, rate_limits),
        Some(CommandEvent::Rejected { status, code, msg, rate_limits, .. }) => {
            (status, serde_json::json!({ "code": code, "msg": msg }), rate_limits)
        }
        Some(CommandEvent::Throttled { status, code, rate_limits, .. }) => {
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
        retry_after_seconds: None,
        counters: order_counters(&rate_limits),
        derived: None,
    })
}

/// The account order counters among `rate_limits`, by the REST header name
/// the budget books them under.
fn order_counters(rate_limits: &[RateLimit]) -> BTreeMap<String, u64> {
    rate_limits.iter()
        .filter(|limit| limit.kind == "ORDERS")
        .filter_map(|limit| {
            let unit = match limit.interval.as_str() {
                "SECOND" => "s",
                "MINUTE" => "m",
                "HOUR" => "h",
                "DAY" => "d",
                _ => return None,
            };
            Some((format!("x-mbx-order-count-{}{unit}", limit.interval_num), limit.count))
        })
        .collect()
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
    /// status and code; the account order counter is booked, the
    /// connection's request weight is not; an unknown answer is no response.
    #[test]
    fn answers_read_as_rest_responses() {
        let accepted = response_of(Some(CommandEvent::Accepted {
            epoch: 0, request_id: "0-1".into(), command_id: 9, attempt: 4, receive_ns: 1,
            result: serde_json::json!({ "orderId": 1, "status": "NEW" }), rate_limits: limits(),
        })).unwrap();
        assert_eq!(accepted.status, 200);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&accepted.body).unwrap()["status"], "NEW");
        assert_eq!(accepted.counters, BTreeMap::from([("x-mbx-order-count-10s".to_string(), 2)]));
        let rejected = response_of(Some(CommandEvent::Rejected {
            epoch: 0, request_id: "0-2".into(), command_id: 9, attempt: 4, receive_ns: 1,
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
