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
    let v: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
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
    let spec = exchange_connectors::protocol::metadata::compile(
        &serde_json::to_vec(&exchange_info()).unwrap(),
        "BTCUSDC",
        1,
    )
    .unwrap();
    assert_eq!(spec.time_in_force, ["GTC", "IOC", "FOK", "GTX"]);
    assert!(spec.order_types.iter().any(|t| t == "LIMIT"));
    let market = spec.market_rules.unwrap();
    assert_eq!((market.min_quantity, market.max_quantity), (1, 590_119));
    // PERCENT_PRICE: multiplierUp "1.1500", multiplierDown "0.8500",
    // multiplierDecimal 4 (fixtures/binance/README.md, Filters).
    assert_eq!(
        spec.percent_price,
        Some(mm_core::PriceBand {
            multiplier_up: 11_500,
            multiplier_down: 8_500,
            multiplier_decimals: 4,
        })
    );
    assert!(
        !spec
            .additional_filters
            .iter()
            .any(|f| f["filterType"] == "PERCENT_PRICE")
    );
    check(&binding(caps(true, true, false), None), &exchange_info()).unwrap();
}

/// MAX_NUM_ORDERS (documentation example: limit 200) bounds the configured
/// `maximum_orders`; without the filter nothing is compared.
#[test]
fn maximum_orders_may_not_exceed_the_documented_max_num_orders() {
    let info = exchange_info();
    let spec = exchange_connectors::protocol::metadata::compile(
        &serde_json::to_vec(&info).unwrap(),
        "BTCUSDC",
        1,
    )
    .unwrap();
    assert_eq!(spec.max_num_orders, Some(200));
    assert!(
        !spec
            .additional_filters
            .iter()
            .any(|f| f["filterType"] == "MAX_NUM_ORDERS")
    );
    let b = binding(caps(true, true, false), None);
    let raw = serde_json::to_vec(&info).unwrap();
    instrument::validate_orders(&b, &raw, 200).unwrap();
    let refused = instrument::validate_orders(&b, &raw, 201).unwrap_err();
    assert!(refused.contains("MAX_NUM_ORDERS"), "{refused}");
    let mut unlisted = info.clone();
    unlisted["symbols"][0]["filters"]
        .as_array_mut()
        .unwrap()
        .retain(|f| f["filterType"] != "MAX_NUM_ORDERS");
    instrument::validate_orders(&b, &serde_json::to_vec(&unlisted).unwrap(), 10_000).unwrap();
    for bad in [json!(0), json!("200"), json!(-1), json!(1.5)] {
        let mut v = info.clone();
        v["symbols"][0]["filters"][3]["limit"] = bad;
        assert!(check(&b, &v).is_err());
    }
}

/// The bound price band must be the venue's PERCENT_PRICE exactly: another
/// band, none, or one the venue does not list refuses to start.
#[test]
fn the_bound_price_band_must_be_the_documented_percent_price() {
    let info = exchange_info();
    let bound = binding(caps(true, true, false), None);
    check(&bound, &info).unwrap();
    let mut other = bound.clone();
    other.contract.price_band.as_mut().unwrap().multiplier_up = 11_000;
    assert!(check(&other, &info).is_err());
    let mut none = bound.clone();
    none.contract.price_band = None;
    assert!(check(&none, &info).is_err());
    let mut unlisted = info.clone();
    unlisted["symbols"][0]["filters"]
        .as_array_mut()
        .unwrap()
        .retain(|f| f["filterType"] != "PERCENT_PRICE");
    assert!(check(&bound, &unlisted).is_err());
    check(&none, &unlisted).unwrap();
    // The decimal must hold the multipliers exactly, and appear once.
    let mut finer = info.clone();
    finer["symbols"][0]["filters"][5]["multiplierDecimal"] = json!(1);
    assert!(check(&bound, &finer).is_err());
    let mut twice = info.clone();
    let band = twice["symbols"][0]["filters"][5].clone();
    twice["symbols"][0]["filters"]
        .as_array_mut()
        .unwrap()
        .push(band);
    assert!(check(&bound, &twice).is_err());
    let mut string_decimal = info.clone();
    string_decimal["symbols"][0]["filters"][5]["multiplierDecimal"] = json!("4");
    check(&bound, &string_decimal).unwrap();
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

fn service_binding() -> Binding {
    let v: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    serde_json::from_value(v["binding"].clone()).unwrap()
}

/// User-Commission-Rate example: maker 0.0002, taker 0.0004 (2 / 4 bp).
#[test]
fn documented_commission_rate_is_exact_millibp_and_checks_the_schedule() {
    use exchange_connectors::fees::{binance_commission, check_schedule};
    let b = service_binding();
    let raw = fixture!("commissionRate").replace("BTCUSDT", "BTCUSDC");
    assert_eq!(
        binance_commission(&b, raw.as_bytes()).unwrap(),
        (2_000, 4_000)
    );
    assert!(binance_commission(&b, fixture!("commissionRate").as_bytes()).is_err());
    // The example schedule: maker 0, taker 4 bp (promotional, variable).
    let schedule = b.contract.fee_schedule.clone().unwrap();
    assert_eq!(
        (schedule.maker_fee_millibp, schedule.taker_fee_millibp),
        (0, 4_000)
    );
    assert!(schedule.source.contains("commissionRate"));
    check_schedule(&schedule, (0, 4_000)).unwrap();
    // The documented account pays 2 bp maker: the 0 bp schedule is too cheap.
    assert!(check_schedule(&schedule, (2_000, 4_000)).is_err());
    // A taker rate above the schedule's is refused as well.
    assert!(check_schedule(&schedule, (0, 4_500)).is_err());
    // Market-maker rebate tiers are negative maker rates, -0.1 .. -0.5 bp:
    // read exactly, but new risk requires the account maker fee to be
    // exactly zero (final design §1.4, §4.5), so only 0 passes the check.
    for (rate, millibp) in [("-0.00001", -100), ("-0.00005", -500), ("0", 0)] {
        let raw = json!({"symbol":"BTCUSDC","makerCommissionRate":rate,
            "takerCommissionRate":"0.0004","rpiCommissionRate":"0.00005"});
        let actual = binance_commission(&b, raw.to_string().as_bytes()).unwrap();
        assert_eq!(actual, (millibp, 4_000));
        assert_eq!(check_schedule(&schedule, actual).is_ok(), millibp == 0);
    }
    // A rate finer than 1/1000 bp cannot be held exactly: refused.
    let fine = json!({"symbol":"BTCUSDC","makerCommissionRate":"0.000000015",
        "takerCommissionRate":"0.0004"});
    assert!(binance_commission(&b, fine.to_string().as_bytes()).is_err());
}

/// The fee gate with the example's 0 maker fee and a -0.5 bp rebate.
#[test]
fn zero_and_rebate_maker_fees_pass_the_spread_gate_exactly() {
    use mm_core::contracts::{
        half_spread_covers_maker_fee, minimum_profitable_passive_spread_ticks,
    };
    // 0 maker + 100 millibp margin on a 100000.0 bid with a 0.1 tick.
    let tick = 1;
    let bid = 1_000_000;
    assert_eq!(
        minimum_profitable_passive_spread_ticks(-500, tick, bid).unwrap(),
        1
    );
    assert!(half_spread_covers_maker_fee(-500, tick, bid, 1).unwrap());
    let with_margin = minimum_profitable_passive_spread_ticks(100, tick, bid).unwrap();
    assert!(with_margin > 1);
    assert!(!half_spread_covers_maker_fee(100, tick, bid, with_margin - 1).unwrap());
    assert!(half_spread_covers_maker_fee(100, tick, bid, with_margin).unwrap());
}

/// Auto-Cancel-All-Open-Orders example `{"symbol":"BTCUSDT","countdownTime":"100000"}`.
#[test]
fn documented_countdown_reply_confirms_only_the_requested_countdown() {
    use exchange_connectors::service::{deadman_request, validate_deadman_response};
    let b = service_binding();
    let wire = deadman_request(&b, 100_000).unwrap();
    assert_eq!(
        (wire.method.as_str(), wire.path.as_str()),
        ("POST", "/fapi/v1/countdownCancelAll")
    );
    assert_eq!(wire.parameters["symbol"], "BTCUSDC");
    assert_eq!(wire.parameters["countdownTime"], "100000");
    // countdownTime 0 cancels the timer: never sent as a renewal.
    assert!(deadman_request(&b, 0).is_err());
    let reply = |raw: &str, status: u16| exchange_connectors::rest::Response {
        complete: true,
        status,
        body: raw.as_bytes().to_vec(),
        retry_after_seconds: None,
        counters: Default::default(),
    };
    let ours = fixture!("countdownCancelAll").replace("BTCUSDT", "BTCUSDC");
    validate_deadman_response(&b, 100_000, &reply(&ours, 200)).unwrap();
    assert!(validate_deadman_response(&b, 120_000, &reply(&ours, 200)).is_err());
    assert!(validate_deadman_response(&b, 100_000, &reply(&ours, 500)).is_err());
    assert!(
        validate_deadman_response(&b, 100_000, &reply(fixture!("countdownCancelAll"), 200))
            .is_err()
    );
}
