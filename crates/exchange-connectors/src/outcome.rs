//! What the exchange said about one order write: accepted, definitely not
//! executed, or unknown. Decided from documented status/code fields only,
//! never from HTTP status alone or from message text. Anything not listed
//! here stays unknown and keeps its reserved risk.
//!
//! Sources:
//! - Binance send order: <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/New-Order>
//! - Binance edit order: <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/Modify-Order>
//! - Binance cancel order: <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/Cancel-Order>
//! - Binance rate limits: <https://developers.binance.com/docs/derivatives/usds-margined-futures/general-info>
//! - Binance HTTP return codes: <https://developers.binance.com/docs/derivatives/usds-margined-futures/general-info>
//! - Binance error codes: <https://developers.binance.com/docs/derivatives/usds-margined-futures/error-code>
//! - Binance new/modify/cancel order: <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/New-Order>,
//!   `.../Modify-Order`, `.../Cancel-Order`
use crate::{execution::Binding, private::Order};
use mm_core::joint::control::Action;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Place,
    Amend { modify_id: u64 },
    Cancel,
}
impl Operation {
    pub fn of(action: &Action, command_id: u64) -> Self {
        match action {
            Action::Post { .. } | Action::Reduce { .. } => Self::Place,
            Action::Amend { .. } => Self::Amend { modify_id: command_id },
            Action::Cancel { .. } => Self::Cancel,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Verdict {
    /// The exchange reports the command took effect and returned the order.
    Accepted(Order),
    /// The exchange reports the command changed nothing. Carries the rule name.
    NotExecuted(String),
    /// Everything else. Never retried, never released.
    Unknown(String),
}

/// Shared REST and WebSocket cooldown. System overload (-1008) alone
/// is an order outcome, not an account-wide cooldown.
pub(crate) fn rate_limit_code(code: i64) -> bool {
    matches!(code, -1003 | -1015)
}

pub(crate) fn rate_limited(status: u16, code: Option<i64>) -> bool {
    matches!(status, 418 | 429) || code.is_some_and(rate_limit_code)
}

/// Additional 4xx refusals for any write: -1021 outside recvWindow,
/// -1102/-1111 malformed parameter or precision.
const BINANCE_REQUEST_REFUSED: &[i64] = &[-1021, -1102, -1111];
/// Binance new-order rejections (POST /fapi/v1/order).
/// -1116/-1117 invalid order type/side, -2010 NEW_ORDER_REJECTED, -2018/-2019 balance/margin insufficient,
/// -2020 unable to fill, -2022 ReduceOnly rejected, -2024 position not
/// sufficient, -2025 max open orders, -4001..-4005/-4013/-4014/-4016/-4023/
/// -4024/-4164 price, quantity and notional filters, -4015 client id length,
/// -4118 reduce-only margin check, -4131 market order PERCENT_PRICE,
/// -4400 quantitative rules, -5021 FOK rejected, -5022 GTX (post only)
/// rejected. -4116 duplicated client order id is absent: the id may belong to
/// an earlier delivery of this command. -1007 TIMEOUT, -5028 (matching-engine
/// recvWindow, undocumented outcome) and every key/permission code stay unknown.
const BINANCE_NOT_PLACED: &[i64] = &[
    -1116, -1117, -2010, -2018, -2019, -2020, -2022, -2024, -2025, -4001, -4002, -4003, -4004,
    -4005, -4013, -4014, -4015, -4016, -4023, -4024, -4118, -4131, -4164, -4400, -5021, -5022,
];
/// Binance modify-order refusals (PUT /fapi/v1/order). Filters as above,
/// -5024 symbol not trading, -5025 limit only, -5026 modify limit exceeded,
/// -5027 no need to modify, -5029 notional, -5043 pending modification.
/// Modify-Order says a filter failure leaves "the order ... as it is", but a
/// GTX that would execute, or a quantity at or below executedQty, cancels it:
/// so -5022, -2013/-2011 (no such order) and anything else stay unknown.
const BINANCE_NOT_AMENDED: &[i64] = &[
    -4001, -4002, -4003, -4004, -4005, -4013, -4014, -4016, -4023, -4024, -4164, -5024, -5025,
    -5026, -5027, -5029, -5043,
];
/// -1008: "System overload; 100% failure", sent with HTTP 503 for new orders
/// only. Every other 5xx is unknown.
const BINANCE_THROTTLED: i64 = -1008;

/// Binance codes that say the account itself is restricted, whatever the
/// write: -2017 API keys locked, -4109 inactive account, -4192 cooling-off
/// period, -4402 regional compliance restriction. Every write fails while
/// they hold, so the account's trading health is gone, not only this
/// command's outcome (final design §2: as a locked apiTradingStatus).
const BINANCE_ACCOUNT_RESTRICTED: &[i64] = &[-2017, -4109, -4192, -4402];

/// The halt an account-restricted write answer sets. The operator verifies
/// that the restriction ended and releases it before a fresh reconciliation.
pub use mm_core::engine::ACCOUNT_RESTRICTED_HALT;

/// Restriction code in the already parsed body of a complete response.
pub(crate) fn account_restriction(body: &Value) -> Option<i64> {
    body.get("code")?.as_i64().filter(is_account_restricted)
}

pub(crate) fn is_account_restricted(code: &i64) -> bool {
    BINANCE_ACCOUNT_RESTRICTED.contains(code)
}

/// Only timely complete responses are classified. The caller has already
/// journaled the envelope and parsed the body for budget accounting.
pub(crate) fn classify(
    binding: &Binding, operation: Operation, status: u16, body: Option<&Value>, evidence_hash: &str,
) -> Verdict {
    let Some(v) = body else {
        return Verdict::Unknown("response is not JSON".into());
    };
    if !v.is_object() {
        return Verdict::Unknown("response is not a JSON object".into());
    }
    if let Some(code) = v.get("code") {
        let Some(code) = code.as_i64() else {
            return Verdict::Unknown("binance error code is not an integer".into());
        };
        let listed = rate_limit_code(code) || BINANCE_REQUEST_REFUSED.contains(&code)
            || match operation {
                Operation::Place => BINANCE_NOT_PLACED.contains(&code),
                Operation::Amend { .. } => BINANCE_NOT_AMENDED.contains(&code),
                Operation::Cancel => false,
            };
        let throttled = code == BINANCE_THROTTLED && status == 503 && operation == Operation::Place;
        return if (listed && (400..500).contains(&status)) || throttled {
            Verdict::NotExecuted(format!("binance:{code}"))
        } else {
            Verdict::Unknown(format!("binance code {code} http {status}"))
        };
    }
    if !(200..300).contains(&status) {
        return Verdict::Unknown(format!("binance http {status}"));
    }
    // order.modify echoes the supplied modifyId. The client order id
    // alone is stable across all generations of the order.
    if let Operation::Amend { modify_id } = operation
        && v.get("modifyId").and_then(Value::as_u64) != Some(modify_id)
    {
        return Verdict::Unknown("amendment acknowledgement lacks matching modifyId".into());
    }
    match crate::reconcile::order_row(binding, v, evidence_hash.to_owned()) {
        Ok(mut order) if order.terminal == (operation == Operation::Cancel) => {
            // Only the direct, unfilled placement ACK identifies entry by updateTime.
            if operation == Operation::Place && order.filled == 0 && v.get("time").is_none() {
                order.placed_ms = order.updated_ms.filter(|&ms| ms > 0);
            }
            Verdict::Accepted(order)
        }
        Ok(_) => Verdict::Unknown("binance order state does not match the command".into()),
        Err(e) => Verdict::Unknown(format!("binance order unreadable: {e}")),
    }
}
