//! Binance USDⓈ-M user-data and account examples from the official
//! documentation (fixtures/binance/README.md). Offline: no network, no
//! credentials. Documentation samples only; not verified against the venue.
use exchange_connectors::{execution::Binding, private, reconcile, stream};
use serde_json::{Value, json};

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("fixtures/binance/", $name, ".json"))
    };
}

fn binding() -> Binding {
    let v: Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    serde_json::from_value(v["binding"].clone()).unwrap()
}

/// The documented ORDER_TRADE_UPDATE on the bound symbol and client id.
fn order_update(b: &Binding) -> Value {
    let mut v: Value = serde_json::from_str(fixture!("ORDER_TRADE_UPDATE")).unwrap();
    v["o"]["s"] = json!("BTCUSDC");
    v["o"]["c"] = json!(b.client_id(7).unwrap());
    v
}

#[test]
fn listen_key_expiry_ends_the_private_subscription() {
    let raw: Value = serde_json::from_str(fixture!("listenKeyExpired")).unwrap();
    assert!(stream::subscription_ended(&raw));
    assert!(stream::subscription_ended(
        &json!({"stream": "x", "data": raw})
    ));
    assert!(!stream::subscription_ended(
        &serde_json::from_str(fixture!("ORDER_TRADE_UPDATE")).unwrap()
    ));
}

#[test]
fn documented_order_update_is_refused_outside_one_way_mode() {
    let b = binding();
    // As documented: another symbol.
    assert!(private::decode(&b, fixture!("ORDER_TRADE_UPDATE").as_bytes()).is_err());
    // On our symbol, the example's `ps` LONG is a hedge-mode order.
    let v = order_update(&b);
    assert_eq!(v["o"]["ps"], "LONG");
    let error = private::decode(&b, &serde_json::to_vec(&v).unwrap())
        .err()
        .unwrap();
    assert!(error.contains("one-way"), "{error}");
}

#[test]
fn documented_order_update_in_one_way_mode_yields_order_and_fill() {
    let b = binding();
    let mut v = order_update(&b);
    v["o"]["ps"] = json!("BOTH");
    // The documented example is a NEW conditional order: no execution.
    let new = private::decode(&b, &serde_json::to_vec(&v).unwrap()).unwrap();
    assert!(new.fills.is_empty());
    assert_eq!(new.orders.len(), 1);
    assert_eq!(new.orders[0].exchange_order_id, "8886774");
    assert_eq!((new.orders[0].side, new.orders[0].total), (-1, 1));
    assert!(!new.orders[0].terminal);
    // The same event as a TRADE execution (values ours, fields documented).
    v["o"]["x"] = json!("TRADE");
    v["o"]["X"] = json!("FILLED");
    v["o"]["l"] = json!("0.001");
    v["o"]["z"] = json!("0.001");
    v["o"]["L"] = json!("7103.0");
    v["o"]["t"] = json!(123456);
    v["o"]["N"] = json!("USDC");
    v["o"]["n"] = json!("0.0028");
    let trade = private::decode(&b, &serde_json::to_vec(&v).unwrap()).unwrap();
    let [fill] = trade.fills.as_slice() else {
        panic!("expected one fill")
    };
    assert_eq!(fill.external_id, "123456");
    assert_eq!((fill.quantity, fill.price, fill.fee), (1, 71030, Some(28)));
    assert!(trade.orders[0].terminal);
    // Stream and REST name the same execution identically (tradeId dedupe).
    assert_eq!(
        private::trade_identity(&b, "BTCUSDC", "123456").unwrap(),
        private::trade_identity(&b, "BTCUSDC", &fill.external_id).unwrap()
    );
}

#[test]
fn documented_new_order_reply_is_refused_outside_one_way_mode() {
    let b = binding();
    let mut v: Value = serde_json::from_str(fixture!("newOrder")).unwrap();
    v["symbol"] = json!("BTCUSDC");
    v["clientOrderId"] = json!(b.client_id(7).unwrap());
    v["price"] = json!("100.0");
    v["origQty"] = json!("0.010");
    // positionSide SHORT, as documented.
    assert!(reconcile::order_status(&b, &serde_json::to_vec(&v).unwrap()).is_err());
    v["positionSide"] = json!("BOTH");
    let [order] = reconcile::order_status(&b, &serde_json::to_vec(&v).unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!((order.side, order.total, order.filled), (1, 10, 0));
    assert!(!order.terminal);
}
