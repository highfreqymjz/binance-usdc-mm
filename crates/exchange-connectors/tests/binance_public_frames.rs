//! Binance USDⓈ-M public frames from the official documentation examples
//! (see fixtures/binance/README.md). Offline: no network, no credentials.
//! Documentation samples only; none of this is verified against the venue.
use exchange_connectors::{
    Environment, Venue, execution::Binding, market::MarketAdapter, session::Session,
};
use mm_core::{
    engine::{Config, Engine},
    input::Fact,
};
use serde_json::{Value, json};

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("fixtures/binance/", $name, ".json"))
    };
}

const SYMBOL: &str = "BTCUSDC";
const SECOND: u64 = 1_000_000_000;

/// A documented frame with its symbol replaced by the bound USDC contract,
/// wrapped as a combined-stream message as the worker receives it.
fn combined(raw: &str, stream: &str) -> Vec<u8> {
    let data: Value = serde_json::from_str(
        &raw.replace("BTCUSDT", SYMBOL)
            .replace("BNBUSDT", SYMBOL)
            .replace("BLZUSDT", SYMBOL),
    )
    .unwrap();
    serde_json::to_vec(&json!({"stream": stream, "data": data})).unwrap()
}

/// The example service with a price/quantity grid fine enough for the
/// documentation's sample values (eight decimals, unit tick and lot).
fn service() -> Value {
    let mut v: Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    for part in ["binding", "core"] {
        let contract = v[part]["contract"].as_object_mut().unwrap();
        contract["limits"]["units"] = json!({
            "price_decimals": 8, "quantity_decimals": 8, "tick": 1, "lot": 1
        });
        contract["limits"]["min_price"] = json!(1);
        contract["limits"]["max_quantity"] = json!(1_000_000_000_000_000i64);
        contract["money_decimals"] = json!(16);
    }
    v["core"]["maximum_book_levels"] = json!(20000);
    v
}

fn binding() -> Binding {
    serde_json::from_value(service()["binding"].clone()).unwrap()
}

fn adapter() -> MarketAdapter {
    let b = binding();
    MarketAdapter::new(
        Venue::Binance,
        b.contract.identity.clone(),
        b.contract.units().clone(),
        100,
    )
    .unwrap()
}

/// A snapshot (built here, not documented) whose `lastUpdateId` lies inside
/// the documented delta's `U..u` = 157..160.
fn bridged_snapshot() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "lastUpdateId": 158, "E": 1, "T": 1,
        "bids": [["0.00230000", "5"], ["0.00220000", "5"]],
        "asks": [["0.00270000", "5"], ["0.00280000", "5"]]
    }))
    .unwrap()
}

#[test]
fn routes_follow_the_documented_public_market_split() {
    // https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams:
    // depth and bookTicker are served on /public, aggTrade and markPrice on
    // /market; an unrouted connection only receives /public data.
    for (environment, host) in [
        (Environment::Live, "fstream.binance.com"),
        (Environment::Demo, "demo-fstream.binance.com"),
    ] {
        let routes = Venue::Binance
            .public_websocket_routes(environment, SYMBOL)
            .unwrap();
        assert_eq!(
            routes,
            vec![
                (
                    host,
                    "/public/stream?streams=btcusdc@depth@100ms/btcusdc@bookTicker".to_owned()
                ),
                (
                    host,
                    "/market/stream?streams=btcusdc@aggTrade/btcusdc@markPrice@1s".to_owned()
                ),
            ]
        );
    }
    // The protocol decoder agrees on which route carries which event.
    for (raw, route) in [
        (fixture!("depthUpdate"), "public"),
        (fixture!("bookTicker"), "public"),
        (fixture!("aggTrade"), "market"),
        (fixture!("markPriceUpdate"), "market"),
    ] {
        let raw = combined(raw, "x");
        let other = if route == "public" {
            "market"
        } else {
            "public"
        };
        assert!(exchange_connectors::protocol::market::decode(&raw, SYMBOL, route).is_ok());
        assert!(exchange_connectors::protocol::market::decode(&raw, SYMBOL, other).is_err());
    }
    // Binance public streams remain on their own connection.
    assert_eq!(
        Venue::Binance
            .public_websocket_routes(Environment::Live, "BTCUSDC")
            .unwrap(),
        vec![("fapi.binance.com", "/ws/v1".to_owned())]
    );
}

#[test]
fn documented_snapshot_parses_with_its_update_id() {
    let mut a = adapter();
    let frame = a
        .decode(fixture!("depthSnapshot").as_bytes(), 1)
        .unwrap()
        .unwrap();
    let Fact::BookSnapshot(s) = &frame.facts[0] else {
        panic!("expected snapshot")
    };
    assert_eq!(s.sequence, 1_027_024);
    assert_eq!(
        (s.bids[0].price, s.bids[0].quantity),
        (400_000_000, 43_100_000_000)
    );
    assert_eq!(
        (s.asks[0].price, s.asks[0].quantity),
        (400_000_200, 1_200_000_000)
    );
}

/// https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams/How-to-manage-a-local-order-book-correctly
/// Drop events with `u` < lastUpdateId; the first applied event has
/// `U` <= lastUpdateId <= `u`; every later event has `pu` equal to the
/// previous `u`, otherwise the book must be rebuilt from a snapshot.
#[test]
fn documented_depth_update_bridges_the_snapshot_and_then_chains_on_pu() {
    let mut a = adapter();
    a.decode(&bridged_snapshot(), 1).unwrap().unwrap();
    // An event wholly before the snapshot is dropped, book untouched.
    let mut stale: Value = serde_json::from_str(fixture!("depthUpdate")).unwrap();
    stale["U"] = 150.into();
    stale["u"] = 157.into();
    let stale = combined(&stale.to_string(), "btcusdc@depth@100ms");
    assert!(a.decode(&stale, 2).unwrap().is_none());
    assert!(a.book().invalid.is_none());
    // The documented event (U=157, u=160, pu=149) bridges lastUpdateId=158;
    // its pu is not checked on the first event.
    let first = a
        .decode(&combined(fixture!("depthUpdate"), "btcusdc@depth@100ms"), 3)
        .unwrap()
        .unwrap();
    let Fact::BookDelta(d) = &first.facts[0] else {
        panic!("expected delta, got {:?}", first.facts)
    };
    assert_eq!((d.parent_sequence, d.sequence), (158, 160));
    assert_eq!(
        (d.bids[0].price, d.bids[0].quantity),
        (240_000, 1_000_000_000)
    );
    assert_eq!(
        (d.asks[0].price, d.asks[0].quantity),
        (260_000, 10_000_000_000)
    );
    assert!(a.book().invalid.is_none());
    // Next event chains on pu = 160.
    let mut next: Value = serde_json::from_str(fixture!("depthUpdate")).unwrap();
    next["U"] = 161.into();
    next["u"] = 165.into();
    next["pu"] = 160.into();
    // Removing a level the book does not hold is normal, not an error.
    next["b"] = json!([["0.00100000", "0"]]);
    next["a"] = json!([]);
    let frame = a
        .decode(&combined(&next.to_string(), "btcusdc@depth@100ms"), 4)
        .unwrap()
        .unwrap();
    assert!(matches!(frame.facts[0], Fact::BookDelta(_)));
    assert!(a.book().invalid.is_none());
    // A pu that does not continue the previous u invalidates the book.
    let mut gap = next.clone();
    gap["U"] = 170.into();
    gap["u"] = 171.into();
    gap["pu"] = 169.into();
    let frame = a
        .decode(&combined(&gap.to_string(), "btcusdc@depth@100ms"), 5)
        .unwrap()
        .unwrap();
    assert!(matches!(frame.facts[0], Fact::BookInvalid(_)));
    assert!(a.book().invalid.is_some());
}

#[test]
fn a_first_event_that_starts_after_the_snapshot_is_a_bridge_gap() {
    let mut a = adapter();
    let mut snapshot: Value = serde_json::from_slice(&bridged_snapshot()).unwrap();
    snapshot["lastUpdateId"] = 100.into();
    a.decode(&serde_json::to_vec(&snapshot).unwrap(), 1)
        .unwrap()
        .unwrap();
    let frame = a
        .decode(&combined(fixture!("depthUpdate"), "btcusdc@depth@100ms"), 2)
        .unwrap()
        .unwrap();
    assert!(matches!(frame.facts[0], Fact::BookInvalid(_)));
}

/// The 1000-level REST snapshot is partial depth. A delta adding a level
/// below the snapshot's deepest bid does not make the gap between them known.
#[test]
fn deltas_beyond_the_partial_snapshot_do_not_extend_known_depth() {
    let mut a = adapter();
    a.decode(&bridged_snapshot(), 1).unwrap().unwrap();
    let mut deep: Value = serde_json::from_str(fixture!("depthUpdate")).unwrap();
    deep["b"] = json!([["0.00100000", "7"]]);
    deep["a"] = json!([["0.00500000", "7"]]);
    a.decode(&combined(&deep.to_string(), "s"), 2)
        .unwrap()
        .unwrap();
    let c = a.book().coverage.clone().unwrap();
    assert_eq!((c.bid_floor, c.ask_ceiling), (220_000, 280_000));
    // Removing every known bid above the floor, leaving only the deep
    // level, leaves no best bid inside known depth: rebuild required.
    let mut empty: Value = serde_json::from_str(fixture!("depthUpdate")).unwrap();
    empty["U"] = 161.into();
    empty["u"] = 162.into();
    empty["pu"] = 160.into();
    empty["b"] = json!([["0.00230000", "0"], ["0.00220000", "0"]]);
    empty["a"] = json!([]);
    let frame = a
        .decode(&combined(&empty.to_string(), "s"), 3)
        .unwrap()
        .unwrap();
    assert!(
        matches!(frame.facts[0], Fact::BookInvalid(_)),
        "{:?}",
        frame.facts
    );
}

#[test]
fn ticker_trade_and_mark_frames_never_invalidate_the_book() {
    let mut a = adapter();
    a.decode(&bridged_snapshot(), 1).unwrap().unwrap();
    let ticker = a
        .decode(&combined(fixture!("bookTicker"), "btcusdc@bookTicker"), 2)
        .unwrap()
        .unwrap();
    assert!(matches!(ticker.facts.as_slice(), [Fact::Ticker(_)]));
    let trade = a
        .decode(&combined(fixture!("aggTrade"), "btcusdc@aggTrade"), 3)
        .unwrap()
        .unwrap();
    match trade.facts.as_slice() {
        [Fact::PublicTrade(t)] => {
            assert_eq!(t.trade_id, 5_933_014);
            // m=true: the buyer is the maker, so the taker sold.
            assert_eq!(t.side, -1);
            assert_eq!((t.price, t.quantity), (100_000, 10_000_000_000));
        }
        other => panic!("unexpected trade facts: {other:?}"),
    }
    let mark = a
        .decode(
            &combined(fixture!("markPriceUpdate"), "btcusdc@markPrice@1s"),
            4,
        )
        .unwrap()
        .unwrap();
    match mark.facts.as_slice() {
        [Fact::OfficialMark(m), Fact::ReferencePrice(i)] => {
            assert_eq!(m.price_atoms, 1_179_415_000_000);
            assert_eq!(i.price_atoms, 1_178_462_659_091);
        }
        other => panic!("unexpected mark facts: {other:?}"),
    }
    assert!(a.book().invalid.is_none());
    assert_eq!(a.book().sequence, 158);
    // A malformed non-book frame is reported and leaves the book valid.
    let mut bad: Value = serde_json::from_str(fixture!("markPriceUpdate")).unwrap();
    bad.as_object_mut().unwrap().remove("p");
    assert!(a.decode(&combined(&bad.to_string(), "s"), 5).is_err());
    assert!(a.book().invalid.is_none());
}

#[test]
fn documented_frames_through_the_session_keep_the_public_connection() {
    let fixture = service();
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("wal"), config, 1 << 20).unwrap();
    let mut session = Session::new(binding, &engine, Default::default()).unwrap();
    session
        .public(&mut engine, &bridged_snapshot(), SECOND)
        .unwrap();
    for (offset, raw) in [
        (1, combined(fixture!("bookTicker"), "a")),
        (2, combined(fixture!("depthUpdate"), "b")),
        (3, combined(fixture!("aggTrade"), "c")),
        (4, combined(fixture!("markPriceUpdate"), "d")),
        (5, combined(fixture!("bookTicker"), "e")),
    ] {
        let now = SECOND + offset;
        session.public(&mut engine, &raw, now).unwrap();
        assert!(
            !exchange_connectors::daemon::public_resubscribe_required(engine.state(), now),
            "frame {offset}: {:?}",
            engine.state().book.invalid
        );
    }
    assert_eq!(engine.state().book.sequence, 160);
}
