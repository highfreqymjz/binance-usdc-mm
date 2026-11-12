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

fn position_risk(symbol: &str) -> Vec<u8> {
    // Position-Information-V3 one-way example, symbol and margin asset ours.
    serde_json::to_vec(&json!([{
        "symbol": symbol, "positionSide": "BOTH", "positionAmt": "0.030",
        "entryPrice": "100.0", "breakEvenPrice": "100.0", "markPrice": "101.0",
        "unRealizedProfit": "0.0300", "liquidationPrice": "0", "isolatedMargin": "0.3300",
        "notional": "3.0300", "marginAsset": "USDC", "isolatedWallet": "0.3000",
        "initialMargin": "0.3030", "maintMargin": "0.0300", "positionInitialMargin": "0.3030",
        "openOrderInitialMargin": "0", "adl": 2, "bidNotional": "0", "askNotional": "0",
        "updateTime": 1720736417660u64
    }]))
    .unwrap()
}

#[test]
fn account_v3_without_mode_fields_is_valued_from_position_risk() {
    let b = binding();
    // Account-Information-V3 has no canTrade/multiAssetsMargin/isolated.
    let account = serde_json::to_vec(&json!({
        "totalInitialMargin": "0", "assets": [],
        "positions": [
            {"symbol": "BTCUSDC", "positionSide": "BOTH", "positionAmt": "0.030"},
            {"symbol": "ETHUSDC", "positionSide": "BOTH", "positionAmt": "0"}
        ]
    }))
    .unwrap();
    let observation =
        exchange_connectors::account::decode(&b, &account, &position_risk("BTCUSDC")).unwrap();
    assert_eq!(observation.position, 30);
    assert_eq!(observation.wallet, 3000);
    // An open position elsewhere, or a hedge-mode row, still refuses.
    for positions in [
        json!([{"symbol": "ETHUSDC", "positionSide": "BOTH", "positionAmt": "1"}]),
        json!([{"symbol": "BTCUSDC", "positionSide": "LONG", "positionAmt": "0.030"}]),
    ] {
        let account = serde_json::to_vec(&json!({"positions": positions})).unwrap();
        assert!(
            exchange_connectors::account::decode(&b, &account, &position_risk("BTCUSDC")).is_err()
        );
    }
}

#[test]
fn documented_account_and_symbol_config_are_checked_for_supported_modes() {
    let b = binding();
    let one_way = |patch: Value| {
        let mut v: Value = serde_json::from_str(fixture!("accountConfig")).unwrap();
        for (k, x) in patch.as_object().unwrap() {
            v[k] = x.clone();
        }
        serde_json::to_vec(&v).unwrap()
    };
    let symbol = |margin: &str, auto: bool| {
        let mut v: Value = serde_json::from_str(fixture!("symbolConfig")).unwrap();
        v[0]["symbol"] = json!("BTCUSDC");
        v[0]["marginType"] = json!(margin);
        v[0]["isAutoAddMargin"] = json!(auto);
        serde_json::to_vec(&v).unwrap()
    };
    let mode = |a: &[u8], s: &[u8]| exchange_connectors::account::binance_mode(&b, a, s);
    // As documented: dualSidePosition true (hedge mode) and CROSSED margin.
    assert!(
        mode(
            fixture!("accountConfig").as_bytes(),
            fixture!("symbolConfig").as_bytes()
        )
        .is_err()
    );
    let good = one_way(json!({"dualSidePosition": false}));
    assert_eq!(mode(&good, &symbol("ISOLATED", false)).unwrap().len(), 2);
    for (account, symbol) in [
        (one_way(json!({})), symbol("ISOLATED", false)),
        (
            one_way(json!({"dualSidePosition": false, "multiAssetsMargin": true})),
            symbol("ISOLATED", false),
        ),
        (
            one_way(json!({"dualSidePosition": false, "canTrade": false})),
            symbol("ISOLATED", false),
        ),
        (good.clone(), symbol("CROSSED", false)),
        (good.clone(), symbol("ISOLATED", true)),
        (good.clone(), fixture!("symbolConfig").as_bytes().to_vec()),
    ] {
        assert!(mode(&account, &symbol).is_err());
    }
}
