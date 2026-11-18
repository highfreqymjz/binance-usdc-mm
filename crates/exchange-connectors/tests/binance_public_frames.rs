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

#[cfg(feature = "offline-tools")]
fn observation_tap() -> exchange_connectors::session::ObservationTap {
    exchange_connectors::session::ObservationTap {
        schema: mm_core::observation::Schema {
            version: "documented-protocol-fixture".into(),
            trade_lots: vec![1, 2],
            fill_lots: vec![1, 2],
            queue_lots: vec![1, 2],
            imbalance: vec![0.0],
            external_deviation_ticks: None,
        },
        batches: vec![],
    }
}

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
    let mut v: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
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
        *b.contract.units(),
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
    assert!(matches!(
        ticker.facts.as_slice(),
        [Fact::Ticker(_), Fact::PublicObservation(_)]
    ));
    let trade = a
        .decode(&combined(fixture!("aggTrade"), "btcusdc@aggTrade"), 3)
        .unwrap()
        .unwrap();
    match trade.facts.as_slice() {
        [Fact::PublicTrade(t), Fact::PublicObservation(_)] => {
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
        [
            Fact::OfficialMark(m),
            Fact::ReferencePrice(i),
            Fact::FundingForecast(f),
            Fact::PublicObservation(source),
        ] => {
            assert_eq!(m.price_atoms, 1_179_415_000_000);
            assert_eq!(i.price_atoms, 1_178_462_659_091);
            assert_eq!(f.next_funding_ms, 1_562_306_400_000);
            assert_eq!(source.event_ms, Some(f.event_ms));
            assert_eq!(source.transaction_ms, None);
            assert_eq!(mark.exchange_time_ns, Some(f.event_ms * 1_000_000));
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
    let mut session = Session::new(binding, &engine).unwrap();
    session
        .public(&mut engine, &bridged_snapshot(), SECOND)
        .unwrap();
    assert!(
        !engine
            .state()
            .system_health
            .as_ref()
            .unwrap()
            .book
            .is_healthy(SECOND)
    );
    assert!(!exchange_connectors::daemon::public_resubscribe_required(
        engine.state(),
        SECOND
    ));
    assert!(exchange_connectors::daemon::public_resubscribe_required(
        engine.state(),
        SECOND + engine.state().config.safety_policy.health_ttl_ms * 1_000_000
    ));
    for (offset, raw) in [
        (1, combined(fixture!("depthUpdate"), "b")),
        (2, combined(fixture!("bookTicker"), "a")),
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

/// Fixed protocol evidence through the production Session/Core/WAL boundary:
/// re-delivery, restart and a conflicting exchange identity are not new facts.
#[test]
fn native_identity_survives_redelivery_restart_and_rejects_conflicts() {
    let fixture = service();
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("causal.wal");
    let mut engine = Engine::create(&path, config, 1 << 20).unwrap();
    let mut session = Session::new(binding.clone(), &engine).unwrap();
    let first = combined(fixture!("aggTrade"), "original-wrapper");
    session
        .public_provenance_at(
            &mut engine,
            &first,
            SECOND,
            SECOND + 10,
            Some(7),
            Some(1_700_000_000_000_000_000),
        )
        .unwrap();
    let source = &engine.state().public_sources["public/aggTrade"];
    assert_eq!(source.last.as_ref().unwrap().connection, Some(7));
    assert_eq!(
        source.last.as_ref().unwrap().environment.as_deref(),
        Some("demo")
    );
    assert!(source.history_incomplete);
    let original: Value = serde_json::from_str(fixture!("aggTrade")).unwrap();
    let mut next = original.clone();
    next["a"] = (original["a"].as_u64().unwrap() + 1).into();
    session
        .public(
            &mut engine,
            &combined(&next.to_string(), "next"),
            SECOND + 20,
        )
        .unwrap();
    let sequence = engine.state().sequence;
    let sources = serde_json::to_value(&engine.state().public_sources).unwrap();
    assert!(
        session
            .public(
                &mut engine,
                &combined(fixture!("aggTrade"), "other-wrapper"),
                SECOND + 30
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(engine.state().sequence, sequence);
    assert_eq!(
        serde_json::to_value(&engine.state().public_sources).unwrap(),
        sources
    );
    engine.checkpoint().unwrap();
    drop(session);
    drop(engine);
    let mut engine = Engine::resume(&path, 1 << 20).unwrap();
    let mut session = Session::new(binding, &engine).unwrap();
    let sequence = engine.state().sequence;
    let resumed = serde_json::to_value(&engine.state().public_sources).unwrap();
    let source = &resumed["public/aggTrade"];
    assert_eq!(source["gap"], "process_restart");
    assert_eq!(source["history_incomplete"], true);
    for field in ["last", "native_sequence", "recent", "order"] {
        assert_eq!(source[field], sources["public/aggTrade"][field], "{field}");
    }
    assert!(
        session
            .public(&mut engine, &first, SECOND + 40)
            .unwrap()
            .is_none()
    );
    assert_eq!(engine.state().sequence, sequence);
    assert_eq!(
        serde_json::to_value(&engine.state().public_sources).unwrap(),
        resumed
    );
    let trade = serde_json::to_value(&engine.state().last_public_trade).unwrap();
    let mut conflict = original;
    conflict["q"] = "101".into();
    assert!(
        session
            .public(
                &mut engine,
                &combined(&conflict.to_string(), "conflict"),
                SECOND + 50
            )
            .is_err()
    );
    assert_eq!(
        serde_json::to_value(&engine.state().last_public_trade).unwrap(),
        trade
    );
    assert!(
        engine
            .state()
            .model_fault
            .as_ref()
            .unwrap()
            .contains("conflicting payload")
    );
    assert_eq!(engine.state().ledger.position, 0);
}

#[test]
fn duplicate_trade_on_new_connection_invalidates_book_before_deduplication() {
    let fixture = service();
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("connection.wal"), config, 1 << 20).unwrap();
    let mut session = Session::new(binding, &engine).unwrap();
    for (raw, at) in [
        (bridged_snapshot(), SECOND),
        (combined(fixture!("depthUpdate"), "depth"), SECOND + 1),
        (combined(fixture!("aggTrade"), "trade"), SECOND + 2),
    ] {
        session
            .public_provenance_at(&mut engine, &raw, at, at, Some(1), None)
            .unwrap();
    }
    assert!(engine.state().book.invalid.is_none());
    let trade = combined(fixture!("aggTrade"), "trade");
    let latest = serde_json::to_value(&engine.state().last_public_trade).unwrap();
    assert!(
        session
            .public_provenance_at(&mut engine, &trade, SECOND + 3, SECOND + 3, Some(2), None)
            .unwrap()
            .is_none()
    );
    assert!(engine.state().book.invalid.is_some());
    assert_eq!(
        serde_json::to_value(&engine.state().last_public_trade).unwrap(),
        latest
    );
    assert!(
        session
            .public_provenance_at(&mut engine, &trade, SECOND + 4, SECOND + 4, Some(1), None)
            .is_err()
    );
}

#[test]
fn a_trade_gap_closes_only_after_backfill_and_a_new_missing_id_reopens_it() {
    use mm_core::input::PublicGap;
    let fixture = service();
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("gaps.wal"), config, 1 << 20).unwrap();
    let mut session = Session::new(binding, &engine).unwrap();
    let mut trade: Value = serde_json::from_str(fixture!("aggTrade")).unwrap();
    for (offset, increment) in [(0, 0), (1, 2), (2, 3)] {
        trade["a"] = (5_933_014u64 + increment).into();
        session
            .public_provenance_at(
                &mut engine,
                &combined(&trade.to_string(), "trades"),
                SECOND + offset,
                SECOND + offset,
                Some(1),
                None,
            )
            .unwrap();
    }
    assert_eq!(
        engine.state().public_sources["public/aggTrade"].gap,
        Some(PublicGap::AggregateTradeGap)
    );
    let latest = serde_json::to_value(&engine.state().last_public_trade).unwrap();
    trade["a"] = 5_933_015u64.into();
    let historical = combined(&trade.to_string(), "backfill");
    #[cfg(feature = "offline-tools")]
    session.set_observation_tap(Some(observation_tap()));
    session
        .public(&mut engine, &historical, SECOND + 3)
        .unwrap();
    #[cfg(feature = "offline-tools")]
    {
        let batches = session.take_tapped();
        assert_eq!(batches.len(), 1);
        assert!(batches[0].training_exclusion.is_some());
    }
    assert_eq!(
        serde_json::to_value(&engine.state().last_public_trade).unwrap(),
        latest
    );
    assert_eq!(engine.state().public_sources["public/aggTrade"].gap, None);
    assert!(
        engine.state().public_sources["public/aggTrade"]
            .missing_native_sequences
            .is_empty()
    );
    assert_eq!(
        engine.state().public_sources["public/aggTrade"].native_sequence,
        Some(5_933_017)
    );
    let seq = engine.state().sequence;
    assert!(
        session
            .public(&mut engine, &historical, SECOND + 4)
            .unwrap()
            .is_none()
    );
    assert_eq!(engine.state().sequence, seq);
    trade["a"] = 5_933_019u64.into();
    session
        .public_provenance_at(
            &mut engine,
            &combined(&trade.to_string(), "trades"),
            SECOND + 3,
            SECOND + 3,
            Some(2),
            None,
        )
        .unwrap();
    let source = &engine.state().public_sources["public/aggTrade"];
    assert_eq!(source.gap, Some(PublicGap::AggregateTradeGap));
    assert_eq!(
        source
            .missing_native_sequences
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![5_933_018]
    );
    assert_eq!(source.epoch, 2);
    assert!(source.history_incomplete);
    assert!(engine.state().book.invalid.is_some());
    assert_eq!(engine.state().ledger.position, 0);
}

#[test]
fn funding_forecast_and_clock_evidence_do_not_book_cash_or_training_events() {
    let fixture = service();
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("funding.wal"), config, 1 << 20).unwrap();
    let mut session = Session::new(binding, &engine).unwrap();
    #[cfg(feature = "offline-tools")]
    session.set_observation_tap(Some(observation_tap()));
    let before = serde_json::to_value(&engine.state().ledger).unwrap();
    session
        .public(
            &mut engine,
            &combined(fixture!("markPriceUpdate"), "marks"),
            SECOND,
        )
        .unwrap();
    let funding = engine.state().funding_forecast.as_ref().unwrap();
    assert_eq!((funding.rate_atoms, funding.rate_scale), (38167, 8));
    assert_eq!(
        serde_json::to_value(&engine.state().ledger).unwrap(),
        before
    );
    #[cfg(feature = "offline-tools")]
    assert_eq!(session.take_tapped().len(), 1);
    session
        .official_at_with_validity(
            &mut engine,
            "/fapi/v1/time",
            fixture!("serverTime").as_bytes(),
            SECOND + 1,
            None,
            Some((-5, 8)),
            None,
        )
        .unwrap();
    let clock = &engine.state().authority_sources["/fapi/v1/time"];
    assert_eq!(clock.clock_offset_ms, Some((-5, 8)));
    assert_eq!(clock.valid_until_ns, None);
    assert_eq!(clock.wall_time_ns, None);
    #[cfg(feature = "offline-tools")]
    {
        let batches = session.take_tapped();
        assert!(!batches.is_empty());
        assert!(
            batches
                .iter()
                .all(|batch| batch.training_exclusion.is_some())
        );
    }
    engine
        .apply(mm_core::engine::Event::AuthorityUnavailable {
            endpoint: "/fapi/v1/time".into(),
            reason: "fixed unavailable response".into(),
            now_ns: SECOND + 2,
        })
        .unwrap();
    assert!(
        !engine
            .state()
            .authority_sources
            .contains_key("/fapi/v1/time")
    );
    assert!(
        engine
            .state()
            .authority_faults
            .contains_key("/fapi/v1/time")
    );
    session
        .official_at_with_validity(
            &mut engine,
            "/fapi/v1/time",
            fixture!("serverTime").as_bytes(),
            SECOND + 3,
            None,
            Some((-4, 7)),
            None,
        )
        .unwrap();
    assert!(engine.state().authority_faults.is_empty());
    assert_eq!(
        serde_json::to_value(&engine.state().ledger).unwrap(),
        before
    );
}

#[test]
fn repeated_depth_can_reconstruct_a_new_snapshot_without_relearning_the_events() {
    let fixture = service();
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("bridge.wal"), config, 1 << 20).unwrap();
    let mut session = Session::new(binding, &engine).unwrap();
    session
        .public(&mut engine, &bridged_snapshot(), SECOND)
        .unwrap();
    let first = combined(fixture!("depthUpdate"), "depth");
    session.public(&mut engine, &first, SECOND + 1).unwrap();
    let mut next: Value = serde_json::from_str(fixture!("depthUpdate")).unwrap();
    next["U"] = 161.into();
    next["u"] = 161.into();
    next["pu"] = 160.into();
    let second = combined(&next.to_string(), "depth");
    session.public(&mut engine, &second, SECOND + 2).unwrap();
    let bids = engine.state().book.bids.clone();
    let asks = engine.state().book.asks.clone();
    session
        .disconnect_public(&mut engine, "fixed protocol reconnect")
        .unwrap();
    session
        .public(&mut engine, &bridged_snapshot(), SECOND + 3)
        .unwrap();
    #[cfg(feature = "offline-tools")]
    session.set_observation_tap(Some(observation_tap()));
    session.public(&mut engine, &first, SECOND + 4).unwrap();
    assert_eq!(engine.state().book.sequence, 160);
    assert!(!exchange_connectors::daemon::public_resubscribe_required(
        engine.state(),
        SECOND + 4
    ));
    assert!(
        !engine
            .state()
            .system_health
            .as_ref()
            .unwrap()
            .book
            .is_healthy(SECOND + 4)
    );
    session.public(&mut engine, &second, SECOND + 5).unwrap();
    assert_eq!(engine.state().book.sequence, 161);
    assert_eq!(engine.state().book.bids, bids);
    assert_eq!(engine.state().book.asks, asks);
    assert!(engine.state().public_sources["public/depth"].gap.is_none());
    assert!(engine.state().public_sources["public/depth"].history_incomplete);
    assert!(
        engine
            .state()
            .system_health
            .as_ref()
            .unwrap()
            .book
            .is_healthy(SECOND + 5)
    );
    #[cfg(feature = "offline-tools")]
    {
        let batches = session.take_tapped();
        assert!(!batches.is_empty());
        assert!(
            batches
                .iter()
                .all(|batch| batch.training_exclusion.is_some())
        );
    }
}
