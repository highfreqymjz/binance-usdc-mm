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
use crate::{Venue, decimal, execution::Binding, hash, private::Order, rest::Response};
use mm_core::joint::control::Action;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Place,
    Amend,
    Cancel,
}
impl Operation {
    pub fn of(action: &Action) -> Self {
        match action {
            Action::Post { .. } | Action::Reduce { .. } => Self::Place,
            Action::Amend { .. } => Self::Amend,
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

/// Kraken `sendStatus.status` values documented as "the order was not placed".
/// `clientOrderIdAlreadyExist` is deliberately absent: the id may belong to an
/// earlier delivery of this same command. Enum members the page lists without
/// a description are absent as well.
const KRAKEN_NOT_PLACED: &[&str] = &[
    "invalidOrderType",
    "invalidSide",
    "invalidSize",
    "invalidPrice",
    "insufficientAvailableFunds",
    "selfFill",
    "tooManySmallOrders",
    "maxPositionViolation",
    "marketSuspended",
    "marketInactive",
    "clientOrderIdTooLong",
    "clientOrderIdTooBig",
    "outsidePriceCollar",
    "postWouldExecute",
    "iocWouldNotExecute",
    "wouldCauseLiquidation",
    "wouldNotReducePosition",
    "makerProtectionOrderLimitExceeded",
    "wouldProcessAfterSpecifiedTime",
    "invalidDomainConfiguration",
    "marketIsCancelOnly",
];
/// Kraken `editStatus.status` refusals that leave the order as it was.
/// Absent on purpose: `filled` and `orderForEdit*` (the order is not what we
/// think), `postWouldExecute` (the page says the order "is cancelled") and
/// `iocWouldNotExecute` (the rest was "removed from the book").
const KRAKEN_NOT_EDITED: &[&str] = &[
    "invalidSize",
    "invalidPrice",
    "insufficientAvailableFunds",
    "makerProtectionOrderLimitExceeded",
    "selfFill",
    "tooManySmallOrders",
    "outsidePriceCollar",
    "wouldNotReducePosition",
    "editAlreadyHeld",
    "marketIsCancelOnly",
];
/// Kraken top-level `error` values that refuse the request before any order
/// processing. Only the rate limit is documented as such
/// (<https://docs.kraken.com/api/docs/guides/futures-rate-limits>); the other
/// enum members have no description and stay unknown.
const KRAKEN_REQUEST_REFUSED: &[&str] = &["apiLimitExceeded"];

/// Binance codes that mean "this request was refused", valid for any write.
/// -1003/-1015 rate limits, -1021 timestamp outside recvWindow, -1102/-1111
/// malformed parameter or precision. Only with a 4xx status.
const BINANCE_REQUEST_REFUSED: &[i64] = &[-1003, -1015, -1021, -1102, -1111];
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

/// Refusals of a reduce-only order that say it would not reduce the venue's
/// position: the venue's inventory is not the ledger's. Kraken
/// `wouldNotReducePosition`; Binance -2022 ReduceOnly rejected, -2024 position
/// not sufficient, -4118 reduce-only margin check failed.
const NOT_REDUCING: &[&str] = &[
    "kraken:sendStatus:wouldNotReducePosition",
    "binance:-2022",
    "binance:-2024",
    "binance:-4118",
];
/// Whether a `Verdict::NotExecuted` rule disputes the position.
pub fn disputes_position(rule: &str) -> bool {
    NOT_REDUCING.contains(&rule)
}

pub fn classify(binding: &Binding, operation: Operation, response: &Response) -> Verdict {
    if !response.complete {
        return Verdict::Unknown("incomplete response".into());
    }
    let Ok(body) = serde_json::from_slice::<Value>(&response.body) else {
        return Verdict::Unknown("response is not JSON".into());
    };
    if !body.is_object() {
        return Verdict::Unknown("response is not a JSON object".into());
    }
    let evidence = hash(&response.body);
    binance(binding, operation, response.status, &body, evidence)
}

fn binance(binding: &Binding, operation: Operation, status: u16, v: &Value, h: String) -> Verdict {
    if let Some(code) = v.get("code") {
        let Some(code) = code.as_i64() else {
            return Verdict::Unknown("binance error code is not an integer".into());
        };
        let listed = BINANCE_REQUEST_REFUSED.contains(&code)
            || match operation {
                Operation::Place => BINANCE_NOT_PLACED.contains(&code),
                Operation::Amend => BINANCE_NOT_AMENDED.contains(&code),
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
    let Ok(bytes) = serde_json::to_vec(v) else {
        return Verdict::Unknown("binance order unreadable".into());
    };
    match crate::reconcile::order_status(binding, &bytes).as_deref() {
        Ok([order]) if order.terminal == (operation == Operation::Cancel) => {
            let mut order = order.clone();
            order.evidence_hash = h;
            Verdict::Accepted(order)
        }
        Ok(_) => Verdict::Unknown("binance order state does not match the command".into()),
        Err(e) => Verdict::Unknown(format!("binance order unreadable: {e}")),
    }
}

#[cfg(test)]
mod tests {
    //! Bodies are the official examples (send/edit/cancel order pages, the
    //! Binance error-code and order pages) with our instrument, client id,
    //! price and quantity substituted.
    use super::*;
    use crate::execution::outcome_tests::{POST, binding};
    use serde_json::json;

    #[derive(Debug, PartialEq)]
    enum Want {
        Accepted,
        NotExecuted,
        Unknown,
    }
    use Want::*;
    fn run(venue: Venue, cases: &[(&str, Operation, u16, Value, Want)]) {
        let b = binding(venue);
        for (name, op, status, body, want) in cases {
            let response = Response {
                continuation_token: None,
                complete: true,
                status: *status,
                body: serde_json::to_vec(body).unwrap(),
                retry_after_seconds: None,
                counters: Default::default(),
            };
            let got = match classify(&b, *op, &response) {
                Verdict::Accepted(_) => Accepted,
                Verdict::NotExecuted(_) => NotExecuted,
                Verdict::Unknown(_) => Unknown,
            };
            assert_eq!(&got, want, "{name}");
        }
    }

    fn b_order(status: &str, price: &str) -> Value {
        let b = binding(Venue::Binance);
        json!({"clientOrderId":b.client_id(POST).unwrap(),"cumQty":"0","cumQuote":"0","executedQty":"0",
            "orderId":22542179,"avgPrice":"0.00000","origQty":"0.001","price":price,"reduceOnly":false,
            "side":"BUY","positionSide":"BOTH","status":status,"stopPrice":"0","closePosition":false,
            "symbol":"BTCUSDC","timeInForce":"GTX","type":"LIMIT","origType":"LIMIT","updateTime":1566818724722u64})
    }
    fn b_error(code: i64, msg: &str) -> Value {
        json!({"code":code,"msg":msg})
    }

    #[test]
    fn binance_rules() {
        use Operation::*;
        run(
            Venue::Binance,
            &[
                (
                    "new order NEW",
                    Place,
                    200,
                    b_order("NEW", "49.5"),
                    Accepted,
                ),
                (
                    "new order already FILLED",
                    Place,
                    200,
                    b_order("FILLED", "49.5"),
                    Unknown,
                ),
                (
                    "-5022 GTX",
                    Place,
                    400,
                    b_error(
                        -5022,
                        "Due to the order could not be executed as maker, the Post Only order will be rejected.",
                    ),
                    NotExecuted,
                ),
                (
                    "-2010",
                    Place,
                    400,
                    b_error(-2010, "NEW_ORDER_REJECTED"),
                    NotExecuted,
                ),
                (
                    "-2019 margin",
                    Place,
                    400,
                    b_error(-2019, "Margin is insufficient."),
                    NotExecuted,
                ),
                (
                    "-4014 tick",
                    Place,
                    400,
                    b_error(-4014, "Price not increased by tick size."),
                    NotExecuted,
                ),
                (
                    "-4164 notional",
                    Place,
                    400,
                    b_error(
                        -4164,
                        "Order's notional must be no smaller than 5.0 (unless you choose reduce only)",
                    ),
                    NotExecuted,
                ),
                (
                    "-2022 reduce only",
                    Place,
                    400,
                    b_error(-2022, "ReduceOnly Order is rejected."),
                    NotExecuted,
                ),
                (
                    "-1021 timestamp",
                    Place,
                    400,
                    b_error(
                        -1021,
                        "Timestamp for this request is outside of the recvWindow.",
                    ),
                    NotExecuted,
                ),
                (
                    "-1015 rate limit",
                    Place,
                    429,
                    b_error(-1015, "Too many new orders."),
                    NotExecuted,
                ),
                (
                    "-1008 throttled",
                    Place,
                    503,
                    b_error(-1008, "Request throttled by system-level protection."),
                    NotExecuted,
                ),
                (
                    "-1008 not on 503",
                    Place,
                    400,
                    b_error(-1008, "Server is currently overloaded with other requests."),
                    Unknown,
                ),
                (
                    "-1007 timeout",
                    Place,
                    408,
                    b_error(-1007, "Timeout waiting for response from backend server."),
                    Unknown,
                ),
                (
                    "-4116 duplicate client id",
                    Place,
                    400,
                    b_error(-4116, "clientOrderId is duplicated"),
                    Unknown,
                ),
                (
                    "-5028 ME recvWindow",
                    Place,
                    400,
                    b_error(
                        -5028,
                        "Timestamp for this request is outside of the ME recvWindow.",
                    ),
                    Unknown,
                ),
                (
                    "listed code on 5xx",
                    Place,
                    500,
                    b_error(-2010, "NEW_ORDER_REJECTED"),
                    Unknown,
                ),
                (
                    "503 unknown error",
                    Place,
                    503,
                    b_error(
                        -1000,
                        "Unknown error, please check your request or try again later.",
                    ),
                    Unknown,
                ),
                (
                    "-2015 key",
                    Place,
                    401,
                    b_error(-2015, "Invalid API-key, IP, or permissions for action."),
                    Unknown,
                ),
                (
                    "code not integer",
                    Place,
                    400,
                    json!({"code":"-5022","msg":""}),
                    Unknown,
                ),
                (
                    // New-Order example: positionSide SHORT is a hedge-mode
                    // order. The bound one-way contract never sends one, so
                    // the reply does not prove this command.
                    "hedge-mode position side",
                    Place,
                    200,
                    {
                        let mut o = b_order("NEW", "49.5");
                        o["positionSide"] = json!("SHORT");
                        o
                    },
                    Unknown,
                ),
                (
                    "-1006 unexpected response on 4xx",
                    Place,
                    400,
                    b_error(
                        -1006,
                        "An unexpected response was received from the message bus. Execution status unknown.",
                    ),
                    Unknown,
                ),
                (
                    "-1007 timeout on 4xx",
                    Place,
                    400,
                    b_error(
                        -1007,
                        "Timeout waiting for response from backend server. Send status unknown; execution status unknown.",
                    ),
                    Unknown,
                ),
                (
                    "-5028 matching-engine recvWindow",
                    Place,
                    400,
                    b_error(
                        -5028,
                        "Timestamp for this request is outside of the ME recvWindow.",
                    ),
                    Unknown,
                ),
                (
                    "-2013 on cancel is not absence",
                    Cancel,
                    400,
                    b_error(-2013, "Order does not exist."),
                    Unknown,
                ),
                ("bare 502", Place, 502, json!({}), Unknown),
                (
                    "foreign symbol",
                    Place,
                    200,
                    {
                        let mut o = b_order("NEW", "49.5");
                        o["symbol"] = json!("ETHUSDC");
                        o
                    },
                    Unknown,
                ),
                ("modify NEW", Amend, 200, b_order("NEW", "50.0"), Accepted),
                (
                    "modify -4014",
                    Amend,
                    400,
                    b_error(-4014, "Price not increased by tick size."),
                    NotExecuted,
                ),
                (
                    "modify -5027 same order",
                    Amend,
                    400,
                    b_error(-5027, "No need to modify the order."),
                    NotExecuted,
                ),
                (
                    "modify -5022 cancels the order",
                    Amend,
                    400,
                    b_error(
                        -5022,
                        "Due to the order could not be executed as maker, the Post Only order will be rejected.",
                    ),
                    Unknown,
                ),
                (
                    "modify -2013",
                    Amend,
                    400,
                    b_error(-2013, "Order does not exist."),
                    Unknown,
                ),
                (
                    "cancel CANCELED",
                    Cancel,
                    200,
                    b_order("CANCELED", "49.5"),
                    Accepted,
                ),
                (
                    "cancel -2011",
                    Cancel,
                    400,
                    b_error(-2011, "Unknown order sent."),
                    Unknown,
                ),
                (
                    "cancel -2013",
                    Cancel,
                    400,
                    b_error(-2013, "Order does not exist."),
                    Unknown,
                ),
                (
                    "cancel -1003 rate limit",
                    Cancel,
                    429,
                    b_error(
                        -1003,
                        "Too many requests; current limit is 2400 requests per minute.",
                    ),
                    NotExecuted,
                ),
            ],
        );
    }
}
