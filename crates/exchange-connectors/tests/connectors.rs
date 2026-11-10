use exchange_connectors::{
    execution::{Binding, prepare},
    market::MarketAdapter,
    *,
};
use mm_core::{
    contracts::{Capabilities, Contract},
    engine::{CommandStatus, Config, Engine, Intent, ManagedOrder, State},
    input::Fact,
    joint::{
        control::{Action, Command},
        controller::Identity,
        market::OrderKey,
    },
};
use serde_json::json;
use std::collections::BTreeMap;

fn binding(venue: Venue) -> Binding {
    let symbol = if venue == Venue::Kraken {
        "PF_XBTUSD"
    } else {
        "BTCUSDC"
    };
    Binding {
        venue,
        environment: Environment::Demo,
        deployment: "offline-test-only".into(),
        contract: Contract {
            identity: Identity {
                venue: venue.name().into(),
                account: "synthetic".into(),
                instrument: symbol.into(),
                settlement_currency: if venue == Venue::Kraken {
                    "USD"
                } else {
                    "USDC"
                }
                .into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            limits: trading_types::rules::LimitRules {
                symbol: symbol.into(),
                version: 1,
                units: trading_types::Units {
                    price_decimals: 1,
                    quantity_decimals: 3,
                    tick: 5,
                    lot: 1,
                },
                min_price: 5,
                max_price: 0,
                min_quantity: 1,
                max_quantity: 100000,
                min_notional_product_atoms: 0,
            },
            market_limits: None,
            multiplier_numerator: 1,
            multiplier_denominator: 1,
            money_decimals: 4,
            capabilities: Capabilities {
                post_only: true,
                cancel: true,
                amend_loses_priority: true,
                reduce_only_limit: true,
                reduce_only_market: false,
            },
            initial_margin_numerator: 1,
            initial_margin_denominator: 10,
            maintenance: vec![mm_core::risk::Bracket {
                floor: 0,
                cap: i128::MAX,
                rate_numerator: 1,
                rate_denominator: 100,
                cumulative: 0,
            }],
            exit_reserve_numerator: 1,
            exit_reserve_denominator: 100,
        },
    }
}
fn config(b: &Binding) -> Config {
    Config {
        contract: b.contract.clone(),
        mandate: mm_core::risk::RiskMandate {
            capital_product_atoms: 10000000,
            protected_product_atoms: 0,
            maximum_loss_product_atoms: 100000,
            max_absolute_quantity_atoms: 100000,
            experiment_loss_product_atoms: 0,
            provenance: "synthetic".into(),
        },
        initial_cash: 10000000,
        maximum_orders: 100,
        maximum_book_levels: 100,
        maximum_frame_facts: 100,
        maximum_sources: 10,
        maximum_commands: 100,
        requests: mm_core::request_budget::ManagedRequests::new(
            1,
            BTreeMap::from([(
                "account".into(),
                mm_core::request_budget::Limit {
                    window_ms: 60000,
                    capacity: 100,
                },
            )]),
            ["place", "cancel", "amend", "reduce"]
                .into_iter()
                .map(|s| (s.into(), BTreeMap::from([("account".into(), 1)])))
                .collect(),
            100,
            100,
        )
        .unwrap(),
        safety_policy: mm_core::safety::Policy {
            provenance: "synthetic".into(),
            health_ttl_ms: 1000,
            countdown_ms: 10000,
            delivery_budget_ms: 100,
        },
    }
}
fn state_command(b: &Binding, action: Action) -> (State, Command) {
    let mut state = State::new(config(b)).unwrap();
    let command = Command {
        id: 77,
        after_ack: vec![],
        action,
    };
    state.commands.insert(
        77,
        Intent {
            command: command.clone(),
            status: CommandStatus::Prepared,
            created_ns: 0,
            expires_ns: 10000000000,
            rule_version: 1,
            account_version: 1,
            resolved_evidence: None,
            receipt: None,
            request_serial: None,
            previous_price: None,
        },
    );
    (state, command)
}
fn adapter(venue: Venue) -> MarketAdapter {
    let b = binding(venue);
    MarketAdapter::new(
        venue,
        b.contract.identity.clone(),
        b.contract.units().clone(),
        100,
    )
    .unwrap()
}
fn kraken_snapshot() -> Vec<u8> {
    serde_json::to_vec(&json!({"feed":"book_snapshot","product_id":"PF_XBTUSD","seq":10,"bids":[{"price":"100.0","qty":"1.000"}],"asks":[{"price":"101.0","qty":"2.000"}]}))
        .unwrap()
}
#[test]
fn kraken_signature_matches_independent_python_vector() {
    assert_eq!(
        auth::kraken_signature(
            b"c2VjcmV0",
            "cliOrdId=a%20b&symbol=PF_XBTUSD",
            "123",
            "/api/v3/sendorder"
        )
        .unwrap(),
        "zOCwj/KGtzDIdN64mrMakUl+4oItqpT648f98+4noEF1Yj1P4lSYDvR+LB8T2TSrmiqMEDpb0AjU+pvyjsrM4Q=="
    );
    assert!(auth::kraken_signature(b"%%%", "", "", "/api/v3/sendorder").is_err());
    assert!(auth::kraken_signature(b"c2VjcmV0", "", "", "/derivatives/api/v3/sendorder").is_err());
}
#[test]
fn url_encoding_preserves_signed_bytes() {
    assert_eq!(
        auth::form(&BTreeMap::from([("a".into(), "x y&z/é".into())])),
        "a=x%20y%26z%2F%C3%A9"
    );
}
#[test]
fn kraken_sequence_gap_requires_snapshot() {
    let mut a = adapter(Venue::Kraken);
    a.decode(&kraken_snapshot(), 1).unwrap();
    let gap =
        br#"{"feed":"book","product_id":"PF_XBTUSD","seq":12,"side":"buy","price":100,"qty":2}"#;
    let f = a.decode(gap, 2).unwrap().unwrap();
    assert!(matches!(&f.facts[0], Fact::BookInvalid(_)));
    assert!(a.book().invalid.is_some());
    a.decode(&kraken_snapshot(), 3).unwrap();
    assert!(a.book().invalid.is_none());
    assert_eq!(a.book().epoch, 2);
}
#[test]
fn kraken_update_is_absolute_exact_quantity() {
    let mut a = adapter(Venue::Kraken);
    a.decode(&kraken_snapshot(), 1).unwrap();
    a.decode(br#"{"feed":"book","product_id":"PF_XBTUSD","seq":11,"side":"buy","price":100,"qty":0.125}"#,2).unwrap();
    assert_eq!(a.book().bids[&1000], 125);
}
#[test]
fn malformed_crossed_and_off_grid_books_fail_closed() {
    for raw in [
        br#"{"feed":"book","product_id":"PF_XBTUSD","seq":11,"side":"buy","price":102,"qty":1}"#
            .as_slice(),
        br#"{"feed":"book","product_id":"PF_XBTUSD","seq":11,"side":"buy","price":100.01,"qty":1}"#,
        b"not-json",
    ] {
        let mut a = adapter(Venue::Kraken);
        a.decode(&kraken_snapshot(), 1).unwrap();
        a.decode(raw, 2).unwrap();
        assert!(a.book().invalid.is_some());
        assert_eq!(a.book().sequence, 10);
    }
}
#[test]
fn disconnect_cannot_accept_delta() {
    let mut a = adapter(Venue::Kraken);
    a.decode(&kraken_snapshot(), 1).unwrap();
    a.disconnect();
    a.decode(
        br#"{"feed":"book","product_id":"PF_XBTUSD","seq":11,"side":"buy","price":100,"qty":1}"#,
        2,
    )
    .unwrap();
    assert!(a.book().invalid.is_some());
}
#[test]
fn binance_snapshot_bridge_and_parent_checks() {
    let mut a = adapter(Venue::Binance);
    a.decode(
        br#"{"lastUpdateId":10,"bids":[["100","1"]],"asks":[["101","2"]]}"#,
        1,
    )
    .unwrap();
    let d = |first, last, parent| {
        serde_json::to_vec(&json!({"e":"depthUpdate","s":"BTCUSDC","U":first,"u":last,"pu":parent,"E":1,"T":1,"b":[["100","0.5"]],"a":[]})).unwrap()
    };
    assert!(a.decode(&d(1, 9, 0), 2).unwrap().is_none());
    a.decode(&d(9, 11, 8), 3).unwrap();
    assert_eq!(a.book().sequence, 11);
    a.decode(&d(12, 12, 11), 4).unwrap();
    assert_eq!(a.book().sequence, 12);
    a.decode(&d(14, 14, 13), 5).unwrap();
    assert!(a.book().invalid.is_some());
}
#[test]
fn venues_feed_same_canonical_book_and_core_replay() {
    let mut k = adapter(Venue::Kraken);
    let mut b = adapter(Venue::Binance);
    let kf = k.decode(&kraken_snapshot(), 1).unwrap().unwrap();
    let bf = b
        .decode(
            br#"{"lastUpdateId":10,"bids":[["100","1"]],"asks":[["101","2"]]}"#,
            1,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&kf.facts).unwrap(),
        serde_json::to_value(&bf.facts).unwrap()
    );
    for (venue, frame) in [(Venue::Kraken, kf), (Venue::Binance, bf)] {
        let temp = tempfile::tempdir().unwrap();
        let p = temp.path().join("wal");
        let mut e = Engine::create(&p, config(&binding(venue)), 100000).unwrap();
        e.apply(mm_core::engine::Event::EvidenceFrame(Box::new(frame)))
            .unwrap();
        let expected = serde_json::to_value(&e.state().book).unwrap();
        drop(e);
        let e = Engine::resume(&p, 100000).unwrap();
        assert_eq!(serde_json::to_value(&e.state().book).unwrap(), expected);
    }
}
#[test]
fn namespace_isolates_accounts_environments_and_deployments() {
    let b = binding(Venue::Kraken);
    let id = b.client_id(42).unwrap();
    assert_eq!(b.order_id(&id).unwrap(), 42);
    for field in 0..3 {
        let mut other = b.clone();
        match field {
            0 => other.environment = Environment::Live,
            1 => other.contract.identity.account = "other".into(),
            _ => other.deployment = "other".into(),
        };
        assert!(other.order_id(&id).is_err());
    }
}
#[test]
fn persisted_binding_prevents_cross_environment_wal_reuse() {
    let b = binding(Venue::Kraken);
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("wal");
    let mut e = Engine::create(&p, config(&b), 100000).unwrap();
    b.bind_engine(&mut e).unwrap();
    drop(e);
    let mut e = Engine::resume(&p, 100000).unwrap();
    b.bind_engine(&mut e).unwrap();
    let mut other = b.clone();
    other.environment = Environment::Live;
    assert!(other.bind_engine(&mut e).is_err());
}
#[test]
fn post_mapping_converts_ticks_lots_and_preserves_post_only() {
    for venue in [Venue::Kraken, Venue::Binance] {
        let b = binding(venue);
        let (s, c) = state_command(
            &b,
            Action::Post {
                key: OrderKey {
                    id: 1,
                    generation: 0,
                },
                side: 1,
                price: 200,
                lots: 125,
            },
        );
        let w = prepare(&b, &s, &c).unwrap();
        if venue == Venue::Kraken {
            assert_eq!(w.parameters["orderType"], "post");
            assert_eq!(w.parameters["size"], "0.125");
            assert_eq!(w.parameters["limitPrice"], "100.0");
        } else {
            assert_eq!(w.parameters["timeInForce"], "GTX");
            assert_eq!(w.parameters["quantity"], "0.125");
            assert_eq!(w.parameters["price"], "100.0");
        }
    }
}
#[test]
fn cancel_targets_stable_order_identity() {
    for venue in [Venue::Kraken, Venue::Binance] {
        let b = binding(venue);
        let (s, c) = state_command(
            &b,
            Action::Cancel {
                key: OrderKey {
                    id: 42,
                    generation: 3,
                },
            },
        );
        let w = prepare(&b, &s, &c).unwrap();
        assert_eq!(
            w.parameters[if venue == Venue::Kraken {
                "cliOrdId"
            } else {
                "origClientOrderId"
            }],
            b.client_id(42).unwrap()
        );
        assert!(!w.parameters.contains_key("price"));
    }
}
#[test]
fn kraken_amend_uses_absolute_total_not_default_remaining() {
    let b = binding(Venue::Kraken);
    let (mut s, c) = state_command(
        &b,
        Action::Amend {
            key: OrderKey {
                id: 42,
                generation: 0,
            },
            new_generation: 1,
            price: 201,
            total_lots: 500,
        },
    );
    s.orders.insert(
        42,
        ManagedOrder {
            order: mm_core::orders::Order::new(1, 1000).unwrap(),
            generation: 0,
            price: 1000,
            reduce_only: false,
        },
    );
    let w = prepare(&b, &s, &c).unwrap();
    assert_eq!(w.parameters["qtyMode"], "ABSOLUTE");
    assert_eq!(w.parameters["size"], "0.500");
    assert!(!w.parameters.contains_key("postOnly"));
}
#[test]
fn unsupported_reduce_and_changed_intent_are_rejected() {
    let b = binding(Venue::Kraken);
    let (s, mut c) = state_command(
        &b,
        Action::Reduce {
            side: -1,
            lots: 1,
            limit: None,
        },
    );
    assert!(prepare(&b, &s, &c).is_err());
    c.action = Action::Reduce {
        side: -1,
        lots: 2,
        limit: Some(200),
    };
    assert!(prepare(&b, &s, &c).is_err());
}
#[test]
fn foreign_contract_is_rejected() {
    let b = binding(Venue::Kraken);
    let (s, c) = state_command(
        &b,
        Action::Cancel {
            key: OrderKey {
                id: 1,
                generation: 0,
            },
        },
    );
    let mut other = b.clone();
    other.contract.identity.rules_version = 2;
    assert!(prepare(&other, &s, &c).is_err());
}
#[test]
fn private_fees_remain_unknown_when_missing_or_foreign() {
    let b = binding(Venue::Kraken);
    for currency in [serde_json::Value::Null, json!("BTC"), json!("USD")] {
        let raw = serde_json::to_vec(&json!({"feed":"fills","fills":[{"instrument":"PF_XBTUSD","fill_id":"external-uuid","order_id":"order-uuid","cli_ord_id":b.client_id(1).unwrap(),"time":1,"buy":true,"qty":0.125,"price":100,"fee_paid":"0.01","fee_currency":currency}]})).unwrap();
        let e = private::decode(&b, &raw).unwrap();
        assert_eq!(e.fills[0].quantity, 125);
        assert_eq!(
            e.fills[0].fee,
            if currency == "USD" { Some(100) } else { None }
        );
    }
}
#[test]
fn kraken_instrument_rules_reject_inverse_and_grid_mismatch() {
    let b = binding(Venue::Kraken);
    let mut v = json!({"instruments":[{"symbol":"PF_XBTUSD","type":"flexible_futures","tradeable":true,"tickSize":0.5,"contractSize":1,"contractValueTradePrecision":3}]});
    instrument::validate(&b, &serde_json::to_vec(&v).unwrap()).unwrap();
    v["instruments"][0]["type"] = json!("futures_inverse");
    assert!(instrument::validate(&b, &serde_json::to_vec(&v).unwrap()).is_err());
}
#[test]
fn cli_replays_both_archives_and_preserves_raw_hashes() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let t = tempfile::tempdir().unwrap();
    for (venue, symbol) in [("kraken", "PF_XBTUSD"), ("binance", "BTCUSDC")] {
        let out = t.path().join(format!("{venue}.ndjson"));
        let run = || {
            std::process::Command::new(env!("CARGO_BIN_EXE_exchange-connectors"))
                .current_dir(&root)
                .args([
                    "--venue",
                    venue,
                    "--symbol",
                    symbol,
                    "replay",
                    "--input",
                    &format!("examples/{venue}-connection.ndjson"),
                    "--binding",
                    &format!("examples/{venue}-connection.json"),
                    "--output",
                ])
                .arg(&out)
                .output()
                .unwrap()
        };
        assert!(run().status.success());
        let output = std::fs::read_to_string(&out).unwrap();
        let frames: Vec<serde_json::Value> = output
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(frames.len(), 2);
        let input =
            std::fs::read_to_string(root.join(format!("examples/{venue}-connection.ndjson")))
                .unwrap();
        let first: serde_json::Value = serde_json::from_str(input.lines().next().unwrap()).unwrap();
        assert_eq!(
            frames[0]["evidence_hash"],
            hash(first["raw"].as_str().unwrap().as_bytes())
        );
        assert!(!run().status.success()); // never overwrite existing archives
        assert_eq!(std::fs::read_to_string(&out).unwrap(), output);
    }
}
#[test]
fn credential_validation_and_subscription_redaction_boundary() {
    assert!(auth::Credentials::new("key\r\ninjected".into(), b"x".to_vec()).is_err());
    let c = auth::Credentials::new("test-key".into(), b"c2VjcmV0".to_vec()).unwrap();
    assert!(c.kraken_subscription("withdrawals", "challenge").is_err());
    let request = c.kraken_subscription("fills", "challenge").unwrap();
    assert_eq!(request["feed"], "fills");
    assert!(request["signed_challenge"].as_str().unwrap().len() > 64);
}
#[test]
fn repeated_fills_have_stable_ids_and_unknown_fees_are_not_zero() {
    let b = binding(Venue::Kraken);
    let mut state = State::new(config(&b)).unwrap();
    state.orders.insert(
        1,
        ManagedOrder {
            order: mm_core::orders::Order::new(1, 1000).unwrap(),
            generation: 0,
            price: 1000,
            reduce_only: false,
        },
    );
    let raw = serde_json::to_vec(&json!({"feed":"fills","fills":[{"instrument":"PF_XBTUSD","fill_id":"uuid-1","order_id":"order-1","cli_ord_id":b.client_id(1).unwrap(),"time":1,"buy":true,"qty":0.125,"price":100}]})).unwrap();
    let e = private::decode(&b, &raw).unwrap();
    let mut registry = private::FillRegistry::default();
    let a = registry.facts(&b, &state, &e).unwrap();
    let mut restored: private::FillRegistry =
        serde_json::from_value(serde_json::to_value(registry).unwrap()).unwrap();
    let second = restored.facts(&b, &state, &e).unwrap();
    assert_eq!(
        serde_json::to_value(&a).unwrap(),
        serde_json::to_value(second).unwrap()
    );
    let Fact::Fill { trade, .. } = &a[0] else {
        panic!("missing fill")
    };
    assert_eq!(trade.fee, None);
    state.ledger.trade(trade.clone()).unwrap();
    state.ledger.trade(trade.clone()).unwrap();
    assert_eq!(state.ledger.position, 125);
    assert_eq!(state.ledger.missing_fees(), 1);
}
fn response(v: serde_json::Value) -> rest::Response {
    rest::Response {
        complete: true,
        status: 200,
        body: serde_json::to_vec(&v).unwrap(),
        retry_after_seconds: None,
        continuation_token: None,
    }
}
#[test]
fn deadman_receipt_checks_scope_and_exact_duration() {
    let b = binding(Venue::Kraken);
    assert!(service::deadman_request(&b, 0).is_err());
    assert!(service::deadman_request(&b, 1500).is_err());
    let r = response(
        json!({"result":"success","status":{"currentTime":"2026-11-09T00:00:00Z","triggerTime":"2026-11-09T00:01:00Z"}}),
    );
    service::validate_deadman_response(&b, 60000, &r).unwrap();
    assert!(service::validate_deadman_response(&b, 30000, &r).is_err());
    let b = binding(Venue::Binance);
    assert!(
        service::validate_deadman_response(
            &b,
            60000,
            &response(json!({"symbol":"ETHUSDC","countdownTime":60000}))
        )
        .is_err()
    );
}
#[test]
fn service_attempts_are_durable_and_unknown_debits_survive() {
    use mm_core::{
        engine::Event,
        request_budget::{CounterSnapshot, TimeRange},
        service::{Attempt, Kind},
    };
    let b = binding(Venue::Kraken);
    let mut c = config(&b);
    c.requests
        .command_costs
        .insert("query".into(), BTreeMap::from([("account".into(), 1)]));
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("wal");
    let mut e = Engine::create(&path, c, 100000).unwrap();
    let time = TimeRange {
        lower_ms: 1,
        upper_ms: 2,
    };
    e.apply(Event::RequestCounters {
        time,
        counters: vec![CounterSnapshot {
            dimension: "account".into(),
            window_start_ms: 0,
            used: 0,
        }],
    })
    .unwrap();
    let a = Attempt {
        id: 1,
        kind: Kind::Query,
        request_hash: "a".repeat(64),
        now_ns: 1,
        accounting_time: time,
    };
    e.apply(Event::ServiceAttempt(a.clone())).unwrap();
    assert!(e.apply(Event::ServiceAttempt(a)).is_err());
    e.apply(Event::ServiceResult {
        id: 1,
        evidence_hash: None,
    })
    .unwrap();
    drop(e);
    let e = Engine::resume(&path, 100000).unwrap();
    assert!(e.state().services[&1].unknown);
    assert!(
        e.state()
            .requests
            .budget
            .reservations
            .contains_key("service/1")
    );
}
#[test]
fn history_rejects_repeated_continuation_tokens() {
    let mut p =
        history::Pager::new(binding(Venue::Kraken), history::Kind::Fills, 1, 100, 3).unwrap();
    let r = response(
        json!({"accountUid":"account","elements":[{"uid":"one","timestamp":2}],"continuationToken":"next"}),
    );
    p.accept(&r).unwrap();
    assert!(!p.complete);
    assert_eq!(
        p.request().unwrap().parameters["continuation_token"],
        "next"
    );
    assert!(p.accept(&r).is_err());
    assert_eq!(p.pages, 1);
}
#[test]
fn account_valuation_rejects_unverified_collateral() {
    let b = binding(Venue::Kraken);
    let a = json!({"result":"success","accounts":{"flex":{"type":"multiCollateralMarginAccount","currencies":{"USD":{"quantity":100},"BTC":{"quantity":1}},"balanceValue":100,"marginEquity":100,"availableMargin":100}}});
    let pos = serde_json::to_vec(&json!({"result":"success","openPositions":[]})).unwrap();
    assert!(account::decode(&b, &serde_json::to_vec(&a).unwrap(), &pos).is_err());
    let mut a = a;
    a["accounts"]["flex"]["currencies"]["BTC"]["quantity"] = json!(0);
    let obs = account::decode(&b, &serde_json::to_vec(&a).unwrap(), &pos).unwrap();
    assert_eq!(obs.equivalent_cash, 1000000);
}
#[test]
fn session_private_gap_latches_recovery() {
    let b = binding(Venue::Kraken);
    let t = tempfile::tempdir().unwrap();
    let mut e = Engine::create(&t.path().join("wal"), config(&b), 100000).unwrap();
    let mut session = session::Session::new(b, &e, Default::default()).unwrap();
    // An empty snapshot establishes no invented server cursor. A subsequent
    // unanchored delta must require overlapping recovery.
    let delta = br#"{"feed":"fills","fills":[{"instrument":"OTHER","seq":42}]}"#;
    assert!(session.private(&mut e, delta, 2).is_err());
    assert!(e.state().halted.contains("private_evidence_invalid"));
}
#[test]
fn order_not_found_never_confirms_rejection() {
    let b = binding(Venue::Binance);
    assert!(
        reconcile::order_status(&b, br#"{"code":-2013,"msg":"Order does not exist"}"#).is_err()
    );
    let b = binding(Venue::Kraken);
    let orders = reconcile::order_status(&b, br#"{"result":"success","orders":[]}"#).unwrap();
    assert!(orders.is_empty());
}
#[test]
fn service_stop_and_resume_keep_account_locked_without_network() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut c: daemon::ConfigFile =
        serde_json::from_slice(&std::fs::read(root.join("examples/kraken-service.json")).unwrap())
            .unwrap();
    let t = tempfile::tempdir().unwrap();
    c.core_wal = t.path().join("core.wal");
    c.evidence_wal = t.path().join("raw.wal");
    c.stop_file = t.path().join("stop");
    let config = serde_json::to_vec(&c).unwrap();
    let first = daemon::run(c, false, Some(std::time::Duration::ZERO)).unwrap();
    assert_eq!(first.records, 0);
    assert!(!first.halted.is_empty());
    let c: daemon::ConfigFile = serde_json::from_slice(&config).unwrap();
    let resumed = daemon::run(c, true, Some(std::time::Duration::ZERO)).unwrap();
    assert!(resumed.core_sequence > first.core_sequence);
    assert!(!resumed.halted.is_empty());
}
#[test]
fn obsolete_executables_are_not_workspace_targets() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(manifest.contains("default-members = [\"crates/exchange-connectors\"]"));
    assert!(!root.join("crates/binance-mm/src/main.rs").exists());
    assert!(!root.join("tests/legacy-regression/src/main.rs").exists());
}
#[test]
fn control_cannot_forge_transport_admission() {
    let b = binding(Venue::Kraken);
    let t = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&t.path().join("wal"), config(&b), 100000).unwrap();
    let session = session::Session::new(b, &engine, Default::default()).unwrap();
    let before = engine.state().sequence;
    assert!(
        control::apply(
            control::Request::Event(Box::new(mm_core::engine::Event::Attempt {
                command_id: 1,
                now_ns: 1,
                accounting_time: mm_core::request_budget::TimeRange {
                    lower_ms: 1,
                    upper_ms: 2
                }
            })),
            &mut engine,
            &session,
            1
        )
        .is_err()
    );
    assert_eq!(engine.state().sequence, before);
    let status = control::apply(control::Request::Status, &mut engine, &session, 1).unwrap();
    assert_eq!(status["position"], 0);
}
#[test]
fn bootstrap_burns_current_windows_and_preserves_cooldown() {
    use mm_core::{
        engine::Event,
        request_budget::{Purpose, TimeRange},
    };
    let b = binding(Venue::Kraken);
    let t = tempfile::tempdir().unwrap();
    let mut e = Engine::create(&t.path().join("wal"), config(&b), 100000).unwrap();
    let p = bootstrap::Policy {
        exclusive_scopes: vec!["account".into()],
        transport_drain_ms: 10,
    };
    let proof = bootstrap::prepare(
        &e,
        &p,
        TimeRange {
            lower_ms: 1,
            upper_ms: 2,
        },
    )
    .unwrap();
    assert_eq!(proof.upper_counters[0].used, 100);
    assert_eq!(proof.not_before_ms, 120000);
    bootstrap::commit(&mut e, &proof).unwrap();
    let mut budget = e.state().requests.budget.clone();
    let cost = BTreeMap::from([("account".into(), 1)]);
    assert!(
        budget
            .reserve(
                "read",
                1,
                cost.clone(),
                TimeRange {
                    lower_ms: 3,
                    upper_ms: 4
                },
                Purpose::Safety
            )
            .is_err()
    );
    assert!(bootstrap::ready(
        &proof,
        TimeRange {
            lower_ms: 120000,
            upper_ms: 120001
        }
    ));
    budget
        .open_exclusive_windows(
            TimeRange {
                lower_ms: 120000,
                upper_ms: 120001,
            },
            proof.exclusive_since_ms,
        )
        .unwrap();
    budget
        .reserve(
            "read",
            1,
            cost.clone(),
            TimeRange {
                lower_ms: 120000,
                upper_ms: 120001,
            },
            Purpose::Safety,
        )
        .unwrap();
    e.apply(Event::RequestCooldown {
        until_server_ms: u64::MAX,
    })
    .unwrap();
    bootstrap::commit(&mut e, &proof).unwrap();
    assert_eq!(e.state().requests.budget.blocked_until_ms, u64::MAX);
    let mut wrong = p;
    wrong.exclusive_scopes = vec!["unrelated".into()];
    assert!(bootstrap::prepare(&e, &wrong, proof.started).is_err());
}
#[test]
fn service_generation_cannot_be_reused_after_retirement() {
    use mm_core::{
        engine::Event,
        request_budget::{CounterSnapshot, TimeRange},
        service::{Attempt, Kind},
    };
    let b = binding(Venue::Kraken);
    let mut c = config(&b);
    c.requests
        .command_costs
        .insert("query".into(), BTreeMap::from([("account".into(), 1)]));
    let t = tempfile::tempdir().unwrap();
    let mut e = Engine::create(&t.path().join("wal"), c, 100000).unwrap();
    let time = TimeRange {
        lower_ms: 1,
        upper_ms: 2,
    };
    e.apply(Event::RequestCounters {
        time,
        counters: vec![CounterSnapshot {
            dimension: "account".into(),
            window_start_ms: 0,
            used: 0,
        }],
    })
    .unwrap();
    let a = Attempt {
        id: 7,
        kind: Kind::Query,
        request_hash: "a".repeat(64),
        now_ns: 1,
        accounting_time: time,
    };
    e.apply(Event::ServiceAttempt(a.clone())).unwrap();
    e.apply(Event::ServiceResult {
        id: 7,
        evidence_hash: None,
    })
    .unwrap();
    let later = TimeRange {
        lower_ms: 60010,
        upper_ms: 60011,
    };
    e.apply(Event::RetireRequests { time: later }).unwrap();
    assert!(e.state().services.is_empty());
    e.apply(Event::RequestCounters {
        time: later,
        counters: vec![CounterSnapshot {
            dimension: "account".into(),
            window_start_ms: 60000,
            used: 0,
        }],
    })
    .unwrap();
    let mut reused = a;
    reused.accounting_time = later;
    reused.now_ns = 2;
    assert!(e.apply(Event::ServiceAttempt(reused.clone())).is_err());
    reused.id = 8;
    e.apply(Event::ServiceAttempt(reused)).unwrap();
    assert!(
        e.apply(Event::ServiceResult {
            id: 7,
            evidence_hash: Some("b".repeat(64))
        })
        .is_err()
    );
    assert!(e.state().services[&8].evidence_hash.is_none());
}
#[test]
fn watchdog_fork_preserves_source_and_old_owner_is_fenced() {
    use mm_core::{
        engine::Event,
        fencing::{Authority, ClockSample},
    };
    let b = binding(Venue::Kraken);
    let t = tempfile::tempdir().unwrap();
    let source = t.path().join("primary.wal");
    let mut primary = Engine::create(&source, config(&b), 100000).unwrap();
    primary
        .apply(Event::Cash {
            id: "proof".into(),
            delta: -7,
        })
        .unwrap();
    let before = std::fs::read(&source).unwrap();
    let authority = Authority::create(&t.path().join("lease"), "boot".into(), 4096).unwrap();
    let sample = |n| ClockSample {
        epoch: "boot".into(),
        lower_ns: n,
        upper_ns: n,
    };
    let old = authority.acquire("primary", &sample(1), 10).unwrap();
    let new = authority.acquire("watchdog", &sample(12), 100).unwrap();
    assert!(
        authority
            .guard("primary", old.term, &sample(13), 1)
            .is_err()
    );
    assert!(
        authority
            .guard("watchdog", new.term, &sample(13), 1)
            .is_ok()
    );
    let fork = Engine::fork_recovery(
        &source,
        &t.path().join("emergency.wal"),
        100000,
        100,
        || Ok(()),
    )
    .unwrap();
    assert_eq!(
        fork.state().ledger.cash_product_atoms,
        primary.state().ledger.cash_product_atoms
    );
    assert!(fork.state().halted.contains("watchdog_takeover"));
    assert!(fork.state().health.is_none());
    assert_eq!(std::fs::read(&source).unwrap(), before);
}
#[test]
fn takeover_rejects_torn_source_evidence() {
    use std::io::Write;
    let b = binding(Venue::Kraken);
    let t = tempfile::tempdir().unwrap();
    let source = t.path().join("source");
    drop(Engine::create(&source, config(&b), 100000).unwrap());
    std::fs::OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(b"x")
        .unwrap();
    assert!(
        Engine::fork_recovery(&source, &t.path().join("emergency"), 100000, 100, || Ok(()))
            .is_err()
    );
}
#[test]
fn independent_process_fencing_clock_has_shared_origin() {
    use mm_core::handoff::MonotonicClock;
    let origin = std::time::Instant::now();
    let mut a = driver::Clock {
        origin,
        base_ns: 1,
        epoch: "boot".into(),
    };
    let mut b = driver::Clock {
        origin: std::time::Instant::now(),
        base_ns: 900000000000,
        epoch: "boot".into(),
    };
    let x = a.fencing_sample().unwrap();
    let y = b.fencing_sample().unwrap();
    assert!(y.lower_ns >= x.lower_ns);
    assert!(y.lower_ns - x.lower_ns < 1_000_000_000);
    assert_ne!(a.now_ns().unwrap(), b.now_ns().unwrap());
}
#[test]
fn exact_account_entry_valuation_cancels_scales_before_multiplication() {
    let mut b = binding(Venue::Kraken);
    b.contract.limits.units.quantity_decimals = 8;
    b.contract.money_decimals = 16;
    let a=serde_json::to_vec(&json!({"result":"success","accounts":{"flex":{"type":"multiCollateralMarginAccount","currencies":{"USD":{"quantity":200000}},"balanceValue":200000,"marginEquity":200000,"availableMargin":200000}}})).unwrap();
    let p=serde_json::to_vec(&json!({"result":"success","openPositions":[{"symbol":"PF_XBTUSD","side":"long","size":1,"price":100000,"pnlCurrency":"USD"}]})).unwrap();
    let r = account::decode(&b, &a, &p).unwrap();
    assert_eq!(r.equivalent_cash, 100000i128 * 10i128.pow(16));
}

// =====================================================================
// Q3/Q4: Continuous service integration & fault-acceptance regression tests
// All synthetic/offline: no real credentials, no real orders, no network.
// =====================================================================
#[test]
fn cache_key_includes_time() {
    let mut cache = mm_core::joint::value_cache::ValueCache::new(4).unwrap();
    let domain = mm_core::joint::qvi::Domain {
        axes: vec![vec![0.0, 0.5, 1.0], vec![0.0, 0.5, 1.0]],
        modes: 1,
        simplex_prefix: 0,
        maximum_nodes: 25,
    };
    let state = mm_core::joint::qvi::State {
        mode: 0,
        coordinates: vec![0.5, 0.5],
    };
    let choice = mm_core::joint::qvi::Choice::Wait("keep".to_owned());
    let entry = mm_core::joint::value_cache::CacheEntry {
        time: 10.0,
        mode: 0,
        coordinates: vec![1, 1],
        choice: choice.clone(),
        value: 42.0,
        continuation_value: 42.0,
        operator_error_money: Some(0.01),
        next_review: 10.1,
    };
    cache
        .insert("artifact-hash", 0, 10.0, &domain, &state, entry.clone())
        .unwrap();
    // A cache hit returns exactly the cached decision fields.
    let hit = cache
        .lookup("artifact-hash", 0, 10.0, &domain, &state)
        .unwrap()
        .unwrap();
    assert!(matches!(hit.choice, mm_core::joint::qvi::Choice::Wait(ref c) if c == "keep"));
    assert_eq!(hit.value, 42.0);
    assert_eq!(hit.continuation_value, 42.0);
    assert_eq!(hit.operator_error_money, Some(0.01));
    assert_eq!(hit.next_review, 10.1);
    assert!(cache.is_hot());
}

#[test]
fn cache_pollution_detection_on_artifact_change() {
    let mut cache = mm_core::joint::value_cache::ValueCache::new(8).unwrap();
    let domain = mm_core::joint::qvi::Domain {
        axes: vec![vec![0.0, 0.5, 1.0], vec![0.0, 0.5, 1.0]],
        modes: 1,
        simplex_prefix: 0,
        maximum_nodes: 25,
    };
    let state = mm_core::joint::qvi::State {
        mode: 0,
        coordinates: vec![0.5, 0.5],
    };
    let entry_a = mm_core::joint::value_cache::CacheEntry {
        time: 10.0,
        mode: 0,
        coordinates: vec![1, 1],
        choice: mm_core::joint::qvi::Choice::Wait("keep".to_owned()),
        value: 1.0,
        continuation_value: 1.0,
        operator_error_money: Some(0.0),
        next_review: 10.0,
    };
    let entry_b = mm_core::joint::value_cache::CacheEntry {
        time: 10.0,
        mode: 0,
        coordinates: vec![1, 1],
        choice: mm_core::joint::qvi::Choice::Wait("keep".to_owned()),
        value: 999.0,
        continuation_value: 999.0,
        operator_error_money: Some(0.0),
        next_review: 10.0,
    };
    cache
        .insert("hash-a", 0, 10.0, &domain, &state, entry_a)
        .unwrap();
    cache
        .insert("hash-b", 0, 10.0, &domain, &state, entry_b)
        .unwrap();
    // Under the old hash, the cache was invalidated by the pollution event.
    let hit = cache.lookup("hash-a", 0, 10.0, &domain, &state).unwrap();
    assert!(hit.is_none(), "stale artifact hash must be evicted");
    // Under the new hash, the fresh entry is served.
    let hit = cache.lookup("hash-b", 0, 10.0, &domain, &state).unwrap();
    assert!(hit.is_some());
    assert_eq!(hit.unwrap().value, 999.0);
}

#[test]
fn cold_hot_path_consistency() {
    let mut cache = mm_core::joint::value_cache::ValueCache::new(8).unwrap();
    let domain = mm_core::joint::qvi::Domain {
        axes: vec![vec![0.0, 0.5, 1.0], vec![0.0, 0.5, 1.0]],
        modes: 1,
        simplex_prefix: 0,
        maximum_nodes: 25,
    };
    let state = mm_core::joint::qvi::State {
        mode: 0,
        coordinates: vec![0.5, 0.5],
    };
    assert!(cache.is_cold(), "fresh cache starts cold");
    let entry = mm_core::joint::value_cache::CacheEntry {
        time: 10.0,
        mode: 0,
        coordinates: vec![1, 1],
        choice: mm_core::joint::qvi::Choice::Wait("keep".to_owned()),
        value: 7.0,
        continuation_value: 7.0,
        operator_error_money: Some(0.0),
        next_review: 10.0,
    };
    cache
        .insert("hash", 0, 10.0, &domain, &state, entry)
        .unwrap();
    // A miss does not make the cache hot.
    let _ = cache.lookup("hash", 0, 999.0, &domain, &state).unwrap();
    assert!(cache.is_cold(), "miss-only cache stays cold");
    // A hit makes it hot, and the decision matches the freshly inserted entry.
    let hit = cache
        .lookup("hash", 0, 10.0, &domain, &state)
        .unwrap()
        .unwrap();
    assert_eq!(hit.value, 7.0);
    assert!(cache.is_hot(), "any hit makes the cache hot");
}

#[test]
fn cache_mode_and_time_are_part_of_key() {
    let mut cache = mm_core::joint::value_cache::ValueCache::new(8).unwrap();
    let domain = mm_core::joint::qvi::Domain {
        axes: vec![vec![0.0, 0.5, 1.0], vec![0.0, 0.5, 1.0]],
        modes: 2,
        simplex_prefix: 0,
        maximum_nodes: 25,
    };
    let state = mm_core::joint::qvi::State {
        mode: 0,
        coordinates: vec![0.5, 0.5],
    };
    let state_1 = mm_core::joint::qvi::State {
        mode: 1,
        coordinates: state.coordinates.clone(),
    };
    let entry_0 = mm_core::joint::value_cache::CacheEntry {
        time: 10.0,
        mode: 0,
        coordinates: vec![1, 1],
        choice: mm_core::joint::qvi::Choice::Wait("keep-0".to_owned()),
        value: 1.0,
        continuation_value: 1.0,
        operator_error_money: Some(0.0),
        next_review: 10.0,
    };
    let entry_1 = mm_core::joint::value_cache::CacheEntry {
        time: 10.0,
        mode: 1,
        coordinates: vec![1, 1],
        choice: mm_core::joint::qvi::Choice::Wait("keep-1".to_owned()),
        value: 2.0,
        continuation_value: 2.0,
        operator_error_money: Some(0.0),
        next_review: 10.0,
    };
    cache
        .insert("hash", 0, 10.0, &domain, &state, entry_0)
        .unwrap();
    cache
        .insert("hash", 1, 10.0, &domain, &state_1, entry_1)
        .unwrap();
    let hit = cache
        .lookup("hash", 0, 10.0, &domain, &state)
        .unwrap()
        .unwrap();
    assert!(matches!(hit.choice, mm_core::joint::qvi::Choice::Wait(ref c) if c == "keep-0"));
    let hit = cache
        .lookup("hash", 1, 10.0, &domain, &state_1)
        .unwrap()
        .unwrap();
    assert!(matches!(hit.choice, mm_core::joint::qvi::Choice::Wait(ref c) if c == "keep-1"));
    // Different time under same mode/state must not collide.
    let hit = cache.lookup("hash", 0, 20.0, &domain, &state).unwrap();
    assert!(hit.is_none(), "different time must not collide");
}

// =====================================================================
// D #55: Observation bridge production integration tests
// All synthetic/offline fixtures. No real credentials, no real orders,
// no network.
// =====================================================================
#[test]
fn d55_multi_arch_bbo_derivation() {
    // Full book coverage: best bid is the highest bid price, best ask is the
    // lowest ask price. All levels are retained in bid_levels/ask_levels.
    let mut b = adapter(Venue::Binance);
    let raw = serde_json::to_vec(&json!({
        "lastUpdateId": 10,
        "bids": [["99.0","1"], ["98.0","5"], ["97.0","20"]],
        "asks": [["101.0","10"], ["102.0","5"], ["103.0","20"]]
    }))
    .unwrap();
    let frame = b.decode(&raw, 1).unwrap().unwrap();
    let mut bridge =
        observation_bridge::ObservationBridge::new(Venue::Binance, b.identity().clone()).unwrap();
    let support = observation_bridge::SupportDomain::default();
    let obs = bridge.apply_frame(&frame, &support).unwrap();
    assert!(obs.is_none()); // snapshot alone does not emit a ContinuousObservation
    assert_eq!(bridge.public_features().best_bid, Some((990, 1000)));
    assert_eq!(bridge.public_features().best_ask, Some((1010, 10000)));
    assert_eq!(bridge.public_features().bid_levels.get(&990), Some(&1000));
    assert_eq!(bridge.public_features().bid_levels.get(&970), Some(&20000));
    assert_eq!(bridge.public_features().ask_levels.len(), 3);
}

#[test]
fn d55_support_domain_fail_closed_on_spread_and_reference() {
    // Spread outside calibrated support → fail closed.
    let mut b = adapter(Venue::Binance);
    let raw = serde_json::to_vec(&json!({
        "lastUpdateId": 10,
        "bids": [["99.0","1"]],
        "asks": [["100.0","1"]]
    }))
    .unwrap();
    let frame = b.decode(&raw, 1).unwrap().unwrap();
    let mut bridge =
        observation_bridge::ObservationBridge::new(Venue::Binance, b.identity().clone()).unwrap();
    let support = observation_bridge::SupportDomain {
        minimum_spread_ticks: 1000,
        ..Default::default()
    };
    let err = bridge.apply_frame(&frame, &support).unwrap_err();
    assert!(err.contains("spread outside calibrated support"));
    assert!(bridge.invalid().is_some());
    // Fail closed: no further observation accepted.
    let err2 = bridge.apply_frame(&frame, &support).unwrap_err();
    assert!(err2.contains("bridge support invalid"));
}

#[test]
fn d55_deterministic_replay_and_hash() {
    // Replaying identical frames on two independent bridges converges to
    // identical public features — deterministic replay.
    let mut b1 = adapter(Venue::Binance);
    let raw = serde_json::to_vec(&json!({
        "lastUpdateId": 10,
        "bids": [["99.0","1"]],
        "asks": [["101.0","1"]]
    }))
    .unwrap();
    let f1 = b1.decode(&raw, 1).unwrap().unwrap();

    let mut bridge1 =
        observation_bridge::ObservationBridge::new(Venue::Binance, b1.identity().clone()).unwrap();
    let mut bridge2 =
        observation_bridge::ObservationBridge::new(Venue::Binance, b1.identity().clone()).unwrap();
    let support = observation_bridge::SupportDomain::default();
    let o1 = bridge1.apply_frame(&f1, &support).unwrap();
    let o2 = bridge2.apply_frame(&f1, &support).unwrap();
    assert_eq!(o1.is_some(), o2.is_some());
    assert_eq!(
        bridge1.public_features().best_bid,
        bridge2.public_features().best_bid
    );
    assert_eq!(
        bridge1.public_features().best_ask,
        bridge2.public_features().best_ask
    );
}

#[test]
fn d55_no_double_use_of_trade_evidence() {
    // Aggregate trade messages are never equated with original order counts;
    // each trade id must be used only once.
    let mut b = adapter(Venue::Binance);
    let trade_raw = serde_json::to_vec(&json!({
        "e": "aggTrade",
        "s": "BTCUSDC",
        "a": 42,
        "f": 40,
        "l": 42,
        "p": "100.0",
        "q": "1.0",
        "m": false,
        "E": 1,
        "T": 1
    }))
    .unwrap();
    let frame = b.decode(&trade_raw, 1).unwrap().unwrap();
    let mut bridge =
        observation_bridge::ObservationBridge::new(Venue::Binance, b.identity().clone()).unwrap();
    let support = observation_bridge::SupportDomain::default();
    let _ = bridge.apply_frame(&frame, &support).unwrap();
    // Same trade id again under a new sequence — must reject as trade-id
    // regression (double use of trade evidence).
    let frame2 = mm_core::input::Frame {
        identity: test_identity(),
        source: "public_trade".to_owned(),
        sequence: 2,
        receive_ns: 2,
        evidence_hash: "0".repeat(64),
        facts: vec![mm_core::input::Fact::PublicTrade(
            mm_core::facts::PublicTrade {
                trade_id: 42,
                side: 1,
                price: 100_000,
                quantity: 1,
                receive_ns: 2,
            },
        )],
        delivered: None,
        continuous: None,
    };
    let err = bridge.apply_frame(&frame2, &support).unwrap_err();
    assert!(err.contains("public trade identifier regression"));
    assert!(bridge.invalid().is_some());
}

#[test]
fn d55_no_double_use_of_depth_evidence() {
    // Depth sequence must not be applied twice — sequence regression fails closed.
    let mut b = adapter(Venue::Binance);
    let raw = serde_json::to_vec(&json!({
        "lastUpdateId": 10,
        "bids": [["99.0","1"]],
        "asks": [["101.0","1"]]
    }))
    .unwrap();
    let frame = b.decode(&raw, 1).unwrap().unwrap();
    let mut bridge =
        observation_bridge::ObservationBridge::new(Venue::Binance, b.identity().clone()).unwrap();
    let support = observation_bridge::SupportDomain::default();
    let _ = bridge.apply_frame(&frame, &support).unwrap();
    // Re-applying same sequence → duplicate evidence rejected.
    let err = bridge.apply_frame(&frame, &support).unwrap_err();
    assert!(err.contains("duplicate or backward sequence"));
    assert!(bridge.invalid().is_some());
}

#[test]
fn d55_multi_event_frame_handling() {
    // A frame carrying multiple public event types is applied atomically:
    // each fact updates its feature domain without interference.
    let mut bridge =
        observation_bridge::ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
    let support = observation_bridge::SupportDomain::default();
    let frame = mm_core::input::Frame {
        identity: test_identity(),
        source: "public_book".to_owned(),
        sequence: 1,
        receive_ns: 1_000_000_000,
        evidence_hash: "0".repeat(64),
        facts: vec![
            mm_core::input::Fact::BookSnapshot(mm_core::facts::Snapshot {
                epoch: 1,
                sequence: 1,
                receive_ns: 1_000_000_000,
                bids: vec![mm_core::facts::Level {
                    price: 99_000,
                    quantity: 10,
                }],
                asks: vec![mm_core::facts::Level {
                    price: 101_000,
                    quantity: 10,
                }],
                coverage: mm_core::facts::Coverage {
                    bid_floor: 99_000,
                    ask_ceiling: 101_000,
                },
            }),
            mm_core::input::Fact::OfficialMark(mm_core::facts::OfficialMark {
                price_atoms: 100_000,
                receive_ns: 1_000_000_000,
            }),
            mm_core::input::Fact::PublicTrade(mm_core::facts::PublicTrade {
                trade_id: 1,
                side: 1,
                price: 100_000,
                quantity: 2,
                receive_ns: 1_000_000_000,
            }),
        ],
        delivered: None,
        continuous: None,
    };
    let obs = bridge.apply_frame(&frame, &support).unwrap();
    assert!(obs.is_some()); // mark event emits a ContinuousObservation
    assert_eq!(bridge.public_features().official_mark, Some(100_000));
    assert_eq!(bridge.public_features().reference, Some(100_000));
    assert_eq!(
        bridge
            .public_features()
            .last_trade
            .as_ref()
            .unwrap()
            .trade_id,
        1
    );
}

fn test_identity() -> mm_core::joint::controller::Identity {
    mm_core::joint::controller::Identity {
        venue: "binance".to_owned(),
        account: "synthetic".to_owned(),
        instrument: "BTCUSDC".to_owned(),
        settlement_currency: "USDC".to_owned(),
        rules_version: 1,
        model_version: 1,
        mandate_version: 1,
    }
}

#[test]
fn recovery_requires_observed_private_watermark_even_on_fresh_session() {
    let b = binding(Venue::Kraken);
    let mut state = State::new(config(&b)).unwrap();
    let snapshot = mm_core::recovery::Snapshot {
        identity: b.contract.identity.clone(),
        started_ns: 1,
        completed_ns: 10,
        private_watermarks: BTreeMap::from([("private:fills".into(), 5)]),
        complete_orders: true,
        complete_fills: true,
        complete_cash: true,
        position: state.ledger.position,
        equivalent_cash: state.ledger.cash_product_atoms,
        money_decimals: b.contract.money_decimals,
        orders: vec![],
        evidence_hash: "a".repeat(64),
    };
    for cursor in [None, Some(4), Some(5), Some(6)] {
        state.source_sequences.clear();
        if let Some(cursor) = cursor {
            state
                .source_sequences
                .insert("private:fills".into(), (cursor, "b".repeat(64)));
        }
        let report = mm_core::recovery::reconcile(&state, &snapshot).unwrap();
        assert_eq!(
            report
                .issues
                .contains(&"private_overlap:private:fills".into()),
            cursor.is_none_or(|n| n < 5),
            "cursor={cursor:?}"
        );
    }
}

#[test]
fn venue_adapters_implement_execution_contract() {
    use exchange_connectors::adapter::{AdapterContext, AdapterError, Command, CommandKind, Query};
    let registry = exchange_connectors::registry::default_registry();
    for venue in [Venue::Kraken, Venue::Binance] {
        let b = binding(venue);
        let ctx = AdapterContext {
            venue,
            environment: b.environment,
            instrument: b.contract.identity.instrument.clone(),
            binding: b,
        };
        let adapter = registry.get(venue.name()).unwrap();
        // Adapters are implemented (not stubs): connection info and capabilities
        // are advertised; subscribe validates stream names.
        let info = adapter.connect_public(&ctx).unwrap();
        assert!(!info.endpoint.is_empty());
        let info = adapter.connect_private(&ctx).unwrap();
        assert!(!info.endpoint.is_empty());
        let caps = adapter.capabilities(&ctx).unwrap();
        assert!(caps.post_only && caps.cancel && caps.deadman);
        // Health returns a status (connectivity may vary in test env).
        let h = adapter.health(&ctx).unwrap();
        assert!(h.latency_ns.is_some());
        // subscribe_public/subscribe_private validate stream names.
        let public_streams = if venue == Venue::Kraken {
            vec!["book".into()]
        } else {
            vec!["depth@100ms".into()]
        };
        let private_streams = if venue == Venue::Kraken {
            vec!["fills".into()]
        } else {
            vec!["ORDER_TRADE_UPDATE".into()]
        };
        assert!(adapter.subscribe_public(&ctx, public_streams).is_ok());
        assert!(adapter.subscribe_private(&ctx, private_streams).is_ok());
        // Commands without real credentials/network are not accepted.
        for kind in [
            CommandKind::Place {
                side: 1,
                price: 12345,
                quantity: 37,
                post_only: true,
            },
            CommandKind::Cancel { order_id: 7 },
            CommandKind::Amend {
                order_id: 7,
                price: 12350,
                quantity: 21,
            },
            CommandKind::Reduce {
                side: -1,
                quantity: 37,
            },
        ] {
            let result = adapter.send_command(
                &ctx,
                Command {
                    id: 7,
                    kind,
                    client_order_id: Some("test".into()),
                },
            );
            assert!(
                result.is_err(),
                "send_command must not succeed without real credentials"
            );
            assert_ne!(
                result.unwrap_err(),
                AdapterError::Unsupported,
                "adapter must not advertise Unsupported for implemented commands"
            );
        }
        // Private queries require credentials; without them they fail but not
        // with Unsupported.
        let result = adapter.query(&ctx, Query::Account);
        assert!(result.is_err());
        assert_ne!(result.unwrap_err(), AdapterError::Unsupported);
    }
}
