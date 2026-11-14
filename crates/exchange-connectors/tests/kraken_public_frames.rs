//! Kraken futures public frames taken verbatim from the official documentation
//! (see archive/kraken/SOURCES.txt). Offline: no network, no credentials.
use exchange_connectors::{Venue, execution::Binding, market::MarketAdapter, session::Session};
use mm_core::{
    engine::{Config, Engine},
    input::Fact,
};
use serde_json::Value;

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../../archive/kraken/protocol/", $name, ".json")).as_slice()
    };
}

fn service(venue: Venue) -> Value {
    serde_json::from_str(if venue == Venue::Kraken {
        include_str!("../../../archive/kraken/examples/kraken-service.json")
    } else {
        include_str!("../../../examples/binance-service.json")
    })
    .unwrap()
}

fn adapter() -> MarketAdapter {
    let binding: Binding =
        serde_json::from_value(service(Venue::Kraken)["binding"].clone()).unwrap();
    MarketAdapter::new(
        Venue::Kraken,
        binding.contract.identity.clone(),
        binding.contract.units().clone(),
        100,
    )
    .unwrap()
}

fn session(venue: Venue) -> (tempfile::TempDir, Engine, Session) {
    let fixture = service(venue);
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::create(&dir.path().join("wal"), config, 1 << 20).unwrap();
    let session = Session::new(binding, &engine, Default::default()).unwrap();
    (dir, engine, session)
}

/// The condition under which the daemon tears the public connection down
/// after a `public` record read at `now`.
fn daemon_would_restart(engine: &Engine, now: u64) -> bool {
    exchange_connectors::daemon::public_resubscribe_required(engine.state(), now)
}

const SECOND: u64 = 1_000_000_000;

#[test]
fn documented_book_frames_build_the_book() {
    let mut a = adapter();
    let frame = a.decode(fixture!("book_snapshot"), 1).unwrap().unwrap();
    let Fact::BookSnapshot(snapshot) = &frame.facts[0] else {
        panic!("expected snapshot")
    };
    assert_eq!(snapshot.sequence, 326_072_249);
    assert_eq!(
        (snapshot.bids[0].price, snapshot.bids[0].quantity),
        (348_925, 6_385_000)
    );
    assert_eq!(
        (snapshot.asks[1].price, snapshot.asks[1].quantity),
        (349_120, 2_300_000)
    );
    // The documented delta belongs to a later sequence: applied directly it is
    // a gap; applied on its parent sequence it is an exact level update.
    let gap = a.decode(fixture!("book"), 2).unwrap().unwrap();
    assert!(matches!(gap.facts[0], Fact::BookInvalid(_)));
    let mut parent: Value = serde_json::from_slice(fixture!("book_snapshot")).unwrap();
    parent["seq"] = 326_094_133u64.into();
    a.decode(&serde_json::to_vec(&parent).unwrap(), 3)
        .unwrap()
        .unwrap();
    let delta = a.decode(fixture!("book"), 4).unwrap().unwrap();
    let Fact::BookDelta(delta) = &delta.facts[0] else {
        panic!("expected delta")
    };
    assert_eq!(delta.sequence, 326_094_134);
    assert_eq!((delta.asks[0].price, delta.asks[0].quantity), (349_810, 0));
    assert!(a.book().invalid.is_none());
}

/// A full-depth snapshot covers its deepest levels, not just its best ones:
/// the first delta after it may take out the best bid or ask (seen live on
/// PF_ZECUSD, where it invalidated the book and forced a resubscription).
#[test]
fn the_first_delta_may_remove_the_best_level_of_the_snapshot() {
    let snapshot = br#"{"feed":"book_snapshot","product_id":"PF_XBTUSD","timestamp":1,"seq":10,"tickSize":null,"bids":[{"price":100.0,"qty":1.0},{"price":99.5,"qty":2.0},{"price":99.0,"qty":3.0}],"asks":[{"price":100.5,"qty":1.0},{"price":101.0,"qty":2.0},{"price":101.5,"qty":3.0}]}"#;
    for (delta, side) in [
        (
            br#"{"feed":"book","product_id":"PF_XBTUSD","side":"sell","seq":11,"price":100.5,"qty":0.0,"timestamp":2}"#.as_slice(),
            "ask",
        ),
        (
            br#"{"feed":"book","product_id":"PF_XBTUSD","side":"buy","seq":11,"price":100.0,"qty":0.0,"timestamp":2}"#.as_slice(),
            "bid",
        ),
    ] {
        let mut a = adapter();
        let frame = a.decode(snapshot, 1).unwrap().unwrap();
        let Fact::BookSnapshot(s) = &frame.facts[0] else {
            panic!("expected snapshot")
        };
        assert_eq!((s.coverage.bid_floor, s.coverage.ask_ceiling), (990, 1015));
        let frame = a.decode(delta, 2).unwrap().unwrap();
        assert!(
            matches!(frame.facts[0], Fact::BookDelta(_)),
            "removing the best {side} invalidated the book: {:?}",
            frame.facts
        );
        assert!(a.book().invalid.is_none(), "{side}");
    }
}

#[test]
fn documented_ticker_yields_mark_and_index_without_touching_the_book() {
    let mut a = adapter();
    a.decode(fixture!("book_snapshot"), 1).unwrap().unwrap();
    let frame = a.decode(fixture!("ticker"), 2).unwrap().unwrap();
    assert!(a.book().invalid.is_none());
    assert_eq!(a.book().sequence, 326_072_249);
    // markPrice 21979.68641534714 and index 21984.54 on a 0.1 price atom.
    match frame.facts.as_slice() {
        [Fact::OfficialMark(mark), Fact::ReferencePrice(index)] => {
            assert_eq!((mark.price_atoms, mark.receive_ns), (219_797, 2));
            assert_eq!((index.price_atoms, index.receive_ns), (219_845, 2));
        }
        other => panic!("unexpected ticker facts: {other:?}"),
    }
}

#[test]
fn documented_trade_yields_one_taker_print() {
    let mut a = adapter();
    a.decode(fixture!("book_snapshot"), 1).unwrap().unwrap();
    let frame = a.decode(fixture!("trade"), 2).unwrap().unwrap();
    assert!(a.book().invalid.is_none());
    match frame.facts.as_slice() {
        [Fact::PublicTrade(trade)] => {
            assert_eq!(trade.trade_id, (1_612_266_317_519 << 20) + 653_355);
            assert_eq!(trade.side, -1);
            assert_eq!((trade.price, trade.quantity), (349_695, 15_000_000));
        }
        other => panic!("unexpected trade facts: {other:?}"),
    }
}

#[test]
fn acknowledgements_history_and_heartbeats_are_ignored_safely() {
    let mut a = adapter();
    a.decode(fixture!("book_snapshot"), 1).unwrap().unwrap();
    for raw in [
        fixture!("book_subscribed"),
        fixture!("trade_subscribed"),
        fixture!("ticker_subscribed"),
        fixture!("heartbeat_subscribed"),
        fixture!("heartbeat"),
        fixture!("trade_snapshot"),
        br#"{"feed":"ticker_lite","product_id":"PF_XBTUSD","bid":1.0,"ask":2.0}"#.as_slice(),
    ] {
        assert!(a.decode(raw, 2).unwrap().is_none());
        assert!(a.book().invalid.is_none());
    }
}

#[test]
fn only_book_faults_invalidate_the_book() {
    let mut a = adapter();
    a.decode(fixture!("book_snapshot"), 1).unwrap().unwrap();
    // A malformed non-book frame is reported, and the book stays valid.
    let mut ticker: Value = serde_json::from_slice(fixture!("ticker")).unwrap();
    ticker.as_object_mut().unwrap().remove("markPrice");
    assert!(a.decode(&serde_json::to_vec(&ticker).unwrap(), 2).is_err());
    let mut trade: Value = serde_json::from_slice(fixture!("trade")).unwrap();
    trade["side"] = "both".into();
    assert!(a.decode(&serde_json::to_vec(&trade).unwrap(), 2).is_err());
    assert!(a.book().invalid.is_none());
    // A rejected subscription and a foreign product still do.
    for raw in [
        fixture!("error").to_vec(),
        String::from_utf8(fixture!("ticker").to_vec())
            .unwrap()
            .replace("PF_XBTUSD", "PF_ETHUSD")
            .into_bytes(),
    ] {
        let mut a = adapter();
        a.decode(fixture!("book_snapshot"), 1).unwrap().unwrap();
        let frame = a.decode(&raw, 2).unwrap().unwrap();
        assert!(matches!(frame.facts[0], Fact::BookInvalid(_)));
        assert!(a.book().invalid.is_some());
    }
}

#[test]
fn ticker_and_trade_after_snapshot_keep_the_public_connection() {
    let (_dir, mut engine, mut session) = session(Venue::Kraken);
    session
        .public(&mut engine, fixture!("book_snapshot"), SECOND)
        .unwrap();
    for (offset, raw) in [
        (1, fixture!("trade_subscribed")),
        (2, fixture!("trade_snapshot")),
        (3, fixture!("ticker_subscribed")),
        (4, fixture!("ticker")),
        (5, fixture!("trade")),
    ] {
        let now = SECOND + offset;
        session.public(&mut engine, raw, now).unwrap();
        assert!(!daemon_would_restart(&engine, now), "frame {offset}");
    }
    let state = engine.state();
    assert_eq!(state.official_mark.as_ref().unwrap().price_atoms, 219_797);
    assert_eq!(state.reference_price.as_ref().unwrap().price_atoms, 219_845);
    assert_eq!(
        state.last_public_trade.as_ref().unwrap().trade_id,
        (1_612_266_317_519 << 20) + 653_355
    );
    let health = state.system_health.as_ref().unwrap();
    assert!(health.reference.is_healthy(SECOND + 5));
    assert!(health.trade.is_healthy(SECOND + 5));
}

#[test]
fn quiet_book_with_live_connection_is_not_restarted() {
    // Kraken: five seconds without a depth change, then a ticker.
    let (_dir, mut engine, mut session) = session(Venue::Kraken);
    session
        .public(&mut engine, fixture!("book_snapshot"), SECOND)
        .unwrap();
    let later = 6 * SECOND;
    session
        .public(&mut engine, fixture!("ticker"), later)
        .unwrap();
    assert!(!daemon_would_restart(&engine, later));
    // A frame that commits nothing still proves the connection alive.
    let later = 12 * SECOND;
    session
        .public(&mut engine, fixture!("trade_snapshot"), later)
        .unwrap();
    assert!(!daemon_would_restart(&engine, later));
    // A transport heartbeat alone keeps the book usable at the next tick.
    let later = 18 * SECOND;
    session.transport(&mut engine, false, later).unwrap();
    session.tick_model(&mut engine, later).unwrap();
    assert!(
        engine
            .state()
            .system_health
            .as_ref()
            .unwrap()
            .book
            .is_healthy(later)
    );
    // Without any frame the book does go stale after the health TTL.
    let ttl = engine.state().config.safety_policy.health_ttl_ms * 1_000_000;
    let silent = later + ttl + SECOND;
    session.tick_model(&mut engine, silent).unwrap();
    assert!(
        !engine
            .state()
            .system_health
            .as_ref()
            .unwrap()
            .book
            .is_healthy(silent)
    );

    // Binance: depth silent for five seconds, then the 1 s mark stream.
    let (_dir, mut engine, mut session) = self::session(Venue::Binance);
    session
        .public(
            &mut engine,
            br#"{"lastUpdateId":10,"bids":[["100.0","1.000"]],"asks":[["101.0","1.000"]]}"#,
            SECOND,
        )
        .unwrap();
    let later = 6 * SECOND;
    session
        .public(
            &mut engine,
            br#"{"e":"markPriceUpdate","s":"BTCUSDC","p":"100.51234567","i":"100.44999999","r":"0.0001","T":1000,"E":100}"#,
            later,
        )
        .unwrap();
    assert!(!daemon_would_restart(&engine, later));
    assert_eq!(
        engine.state().official_mark.as_ref().unwrap().price_atoms,
        1005
    );
    assert_eq!(
        engine.state().reference_price.as_ref().unwrap().price_atoms,
        1004
    );
}

#[test]
fn disconnect_still_invalidates_until_a_fresh_snapshot() {
    let (_dir, mut engine, mut session) = session(Venue::Kraken);
    session
        .public(&mut engine, fixture!("book_snapshot"), SECOND)
        .unwrap();
    session.disconnect(&mut engine, false).unwrap();
    session.transport(&mut engine, false, SECOND + 1).unwrap();
    session.tick_model(&mut engine, SECOND + 1).unwrap();
    assert!(daemon_would_restart(&engine, SECOND + 1));
    session
        .public(&mut engine, fixture!("book_snapshot"), SECOND + 2)
        .unwrap();
    assert!(!daemon_would_restart(&engine, SECOND + 2));
}

#[test]
fn kraken_trades_after_a_reconnect_are_not_identifier_regressions() {
    // `seq` numbers the messages of one subscription; a new connection may
    // start it lower than the last trade seen on the old one.
    let (_dir, mut engine, mut session) = session(Venue::Kraken);
    session
        .public(&mut engine, fixture!("book_snapshot"), SECOND)
        .unwrap();
    session
        .public(&mut engine, fixture!("trade"), SECOND + 1)
        .unwrap();
    let first = engine.state().last_public_trade.clone().unwrap();
    session.disconnect(&mut engine, false).unwrap();
    session
        .public(&mut engine, fixture!("book_snapshot"), 2 * SECOND)
        .unwrap();
    let mut later: Value = serde_json::from_slice(fixture!("trade")).unwrap();
    later["seq"] = 7u64.into();
    later["time"] = 1_612_266_318_000u64.into();
    session
        .public(
            &mut engine,
            &serde_json::to_vec(&later).unwrap(),
            2 * SECOND + 1,
        )
        .unwrap();
    let second = engine.state().last_public_trade.clone().unwrap();
    assert!(second.trade_id > first.trade_id);
    assert_eq!(second.receive_ns, 2 * SECOND + 1);
}

#[test]
fn binance_first_delta_ending_at_the_snapshot_keeps_the_bridge() {
    // Futures rule: the first applied event has U <= lastUpdateId <= u. An
    // event with u == lastUpdateId is fully inside the snapshot; the next one
    // continues from it with pu == lastUpdateId.
    let (_dir, mut engine, mut session) = session(Venue::Binance);
    session
        .public(
            &mut engine,
            br#"{"lastUpdateId":10,"bids":[["100.0","1.000"]],"asks":[["101.0","1.000"]]}"#,
            SECOND,
        )
        .unwrap();
    for (offset, (first, last, parent)) in
        [(5u64, 10u64, 4u64), (11, 12, 10)].into_iter().enumerate()
    {
        let raw = serde_json::to_vec(&serde_json::json!({
            "e":"depthUpdate","s":"BTCUSDC","U":first,"u":last,"pu":parent,
            "E":1,"T":1,"b":[["100.0","2.000"]],"a":[]
        }))
        .unwrap();
        let now = SECOND + 1 + offset as u64;
        session.public(&mut engine, &raw, now).unwrap();
        assert!(!daemon_would_restart(&engine, now), "delta {last}");
    }
    assert_eq!(engine.state().book.sequence, 12);
}
