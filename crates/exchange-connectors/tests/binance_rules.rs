//! Binance exchangeInfo, deadman, commission and server-time examples from the
//! official documentation (fixtures/binance/README.md), with the symbol and
//! assets replaced by a USDC contract. Offline; not verified against the venue.
use exchange_connectors::{execution::Binding, instrument};
use serde_json::{Value, json};

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("fixtures/binance/", $name, ".json"))
    };
}

/// exchangeInfo example (BLZUSDT, USDT) as a BTCUSDC/USDC contract.
fn exchange_info() -> Value {
    serde_json::from_str(
        &fixture!("exchangeInfo")
            .replace("BLZUSDT", "BTCUSDC")
            .replace("\"USDT\"", "\"USDC\""),
    )
    .unwrap()
}

/// The example binding on the documented grid: tickSize 0.0001, stepSize 1,
/// price 0.0001..300, quantity 1..10000000, notional 5.0.
fn binding(capabilities: Value, market: Option<(i64, i64)>) -> Binding {
    let v: Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let mut b = v["binding"].clone();
    let limits = json!({
        "symbol": "BTCUSDC", "version": 1,
        "units": {"price_decimals": 4, "quantity_decimals": 0, "tick": 1, "lot": 1},
        "min_price": 1, "max_price": 3_000_000, "min_quantity": 1,
        "max_quantity": 10_000_000, "min_notional_product_atoms": 50_000
    });
    b["contract"]["limits"] = limits.clone();
    b["contract"]["market_limits"] = market.map_or(Value::Null, |(lo, hi)| {
        let mut m = limits.clone();
        m["min_quantity"] = lo.into();
        m["max_quantity"] = hi.into();
        m
    });
    b["contract"]["capabilities"] = capabilities;
    serde_json::from_value(b).unwrap()
}

fn caps(post: bool, ioc: bool, market: bool) -> Value {
    json!({"post_only": post, "cancel": true, "amend_loses_priority": post,
        "reduce_only_limit": ioc, "reduce_only_market": market})
}

fn check(b: &Binding, info: &Value) -> exchange_connectors::Result<()> {
    instrument::validate(b, &serde_json::to_vec(info).unwrap())
}

#[test]
fn documented_filters_compile_to_the_bound_grid() {
    let spec = binance_protocol::metadata::compile(
        &serde_json::to_vec(&exchange_info()).unwrap(),
        "BTCUSDC",
        1,
    )
    .unwrap();
    assert_eq!(spec.time_in_force, ["GTC", "IOC", "FOK", "GTX"]);
    assert!(spec.order_types.iter().any(|t| t == "LIMIT"));
    let market = spec.market_rules.unwrap();
    assert_eq!((market.min_quantity, market.max_quantity), (1, 590_119));
    // PERCENT_PRICE and MAX_NUM_ORDERS are kept, not enforced here.
    assert!(
        spec.additional_filters
            .iter()
            .any(|f| f["filterType"] == "PERCENT_PRICE")
    );
    check(&binding(caps(true, true, false), None), &exchange_info()).unwrap();
}

#[test]
fn a_symbol_without_the_bound_order_types_refuses_to_start() {
    let b = binding(caps(true, true, false), None);
    let mut no_gtx = exchange_info();
    no_gtx["symbols"][0]["timeInForce"] = json!(["GTC", "IOC", "FOK"]);
    assert!(check(&b, &no_gtx).is_err());
    let mut no_ioc = exchange_info();
    no_ioc["symbols"][0]["timeInForce"] = json!(["GTC", "GTX"]);
    assert!(check(&b, &no_ioc).is_err());
    let mut no_limit = exchange_info();
    no_limit["symbols"][0]["orderTypes"] = json!(["MARKET"]);
    assert!(check(&b, &no_limit).is_err());
    let mut halted = exchange_info();
    halted["symbols"][0]["status"] = json!("SETTLING");
    assert!(check(&b, &halted).is_err());
    let mut other_tick = exchange_info();
    other_tick["symbols"][0]["filters"][0]["tickSize"] = json!("0.0010");
    assert!(check(&b, &other_tick).is_err());
}

#[test]
fn market_reduce_requires_the_documented_market_lot_size() {
    let info = exchange_info();
    check(&binding(caps(true, true, true), Some((1, 590_119))), &info).unwrap();
    assert!(
        check(
            &binding(caps(true, true, true), Some((1, 10_000_000))),
            &info
        )
        .is_err()
    );
    let mut no_market = info.clone();
    no_market["symbols"][0]["orderTypes"] = json!(["LIMIT"]);
    assert!(
        check(
            &binding(caps(true, true, true), Some((1, 590_119))),
            &no_market
        )
        .is_err()
    );
}
