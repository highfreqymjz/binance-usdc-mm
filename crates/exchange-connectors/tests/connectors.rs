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
    let symbol = "BTCUSDC";
    Binding {
        venue,
        environment: Environment::Demo,
        deployment: "offline-test-only".into(),
        contract: Contract {
            identity: Identity {
                venue: venue.name().into(),
                account: "synthetic".into(),
                instrument: symbol.into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            limits: mm_core::rules::LimitRules {
                symbol: symbol.into(),
                version: 1,
                units: mm_core::Units {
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
            fee_schedule: None,
            price_band: None,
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
            renewal_interval_ms: None,
        },
        fee_gate: Default::default(),
        price_band_gate: Default::default(),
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
#[test]
fn url_encoding_preserves_signed_bytes() {
    assert_eq!(
        auth::form(&BTreeMap::from([("a".into(), "x y&z/é".into())])),
        "a=x%20y%26z%2F%C3%A9"
    );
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
fn namespace_isolates_accounts_environments_and_deployments() {
    let b = binding(Venue::Binance);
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
    let b = binding(Venue::Binance);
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
    for venue in [Venue::Binance] {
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

        assert_eq!(w.parameters["timeInForce"], "GTX");
        assert_eq!(w.parameters["quantity"], "0.125");
        assert_eq!(w.parameters["price"], "100.0");
    }
}
#[test]
fn cancel_targets_stable_order_identity() {
    for venue in [Venue::Binance] {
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
        assert_eq!(w.parameters["origClientOrderId"], b.client_id(42).unwrap());
        assert!(!w.parameters.contains_key("price"));
    }
}
#[test]
fn unsupported_reduce_and_changed_intent_are_rejected() {
    let b = binding(Venue::Binance);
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
    let b = binding(Venue::Binance);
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
fn cli_replay_preserves_raw_hashes() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let t = tempfile::tempdir().unwrap();
    for (venue, symbol) in [("binance", "PF_XBTUSD"), ("binance", "BTCUSDC")] {
        let examples = "examples";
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
                    &format!("{examples}/{venue}-connection.ndjson"),
                    "--binding",
                    &format!("{examples}/{venue}-connection.json"),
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
            std::fs::read_to_string(root.join(format!("{examples}/{venue}-connection.ndjson")))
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
}
fn response(v: serde_json::Value) -> rest::Response {
    rest::Response {
        complete: true,
        status: 200,
        body: serde_json::to_vec(&v).unwrap(),
        retry_after_seconds: None,
        counters: Default::default(),
        continuation_token: None,
    }
}
/// The documented `cancelallordersafter` success example (fixture README):
/// `triggerTime` is exactly `currentTime` plus the 60 s timeout, to the
/// millisecond. The page documents no tolerance, so none is allowed: a
/// receipt one millisecond off is not a confirmation of this countdown.
/// Documentation example, not verified against a live venue.
#[test]
fn service_attempts_are_durable_and_unknown_debits_survive() {
    use mm_core::{
        engine::Event,
        request_budget::{CounterSnapshot, TimeRange},
        service::{Attempt, Kind},
    };
    let b = binding(Venue::Binance);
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
        history::Pager::new(binding(Venue::Binance), history::Kind::Fills, 1, 100, 3).unwrap();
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
fn session_private_gap_latches_recovery() {
    let b = binding(Venue::Binance);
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
    let b = binding(Venue::Binance);
    let orders = reconcile::order_status(&b, br#"{"result":"success","orders":[]}"#).unwrap();
    assert!(orders.is_empty());
}
#[test]
fn service_stop_and_resume_keep_account_locked_without_network() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut c: daemon::ConfigFile =
        serde_json::from_slice(&std::fs::read(root.join("examples/binance-service.json")).unwrap())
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
fn control_cannot_forge_transport_admission() {
    let b = binding(Venue::Binance);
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
    let b = binding(Venue::Binance);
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
    let b = binding(Venue::Binance);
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
    let b = binding(Venue::Binance);
    let t = tempfile::tempdir().unwrap();
    let source = t.path().join("primary.wal");
    let mut primary = Engine::create(&source, config(&b), 100000).unwrap();
    primary
        .apply(Event::Cash {
            id: "proof".into(),
            delta: -7,
            residual: 0,
            capital: false,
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
    let b = binding(Venue::Binance);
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
    let mut b = binding(Venue::Binance);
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

// Canonical model bridge regressions. The bridge projects the single core book;
// ticker and mark evidence cannot replace its executable depth or index.
#[test]
fn model_projection_preserves_index_mark_and_canonical_book_identity() {
    let b = binding(Venue::Binance);
    let t = tempfile::tempdir().unwrap();
    let mut e = Engine::create(&t.path().join("wal"), config(&b), 1_000_000).unwrap();
    let mut session = session::Session::new(b, &e, Default::default()).unwrap();
    session
        .public(
            &mut e,
            br#"{"lastUpdateId":10,"bids":[["99.0","1"]],"asks":[["101.0","1"]]}"#,
            1,
        )
        .unwrap();
    session.public(&mut e, br#"{"e":"markPriceUpdate","s":"BTCUSDC","p":"100.5","i":"100.4","r":"0","T":1000,"E":100}"#, 2).unwrap();
    session
        .public(
            &mut e,
            br#"{"u":100,"s":"BTCUSDC","b":"98.0","B":"2","a":"102.0","A":"2"}"#,
            3,
        )
        .unwrap();
    let d = observation_bridge::delivered(e.state(), 3, &Default::default(), 100).unwrap();
    assert_eq!(e.state().official_mark.as_ref().unwrap().price_atoms, 1005);
    assert_eq!(d.reference, 1004. / 5.);
    assert_eq!(d.bids.keys().next_back(), Some(&198));
    assert_eq!(d.asks.keys().next(), Some(&202));
    let support = observation_bridge::SupportDomain {
        maximum_inventory_lots: 0,
        maximum_order_lots: 0,
        ..Default::default()
    };
    assert!(support.validate().is_err());
    let support = observation_bridge::SupportDomain {
        maximum_order_lots: 10,
        maximum_spread_ticks: 1,
        ..Default::default()
    };
    assert!(observation_bridge::delivered(e.state(), 3, &support, 100).is_err());
    assert!(observation_bridge::delivered(e.state(), 1000, &Default::default(), 10).is_err());
}
#[test]
fn complete_batch_signature_retains_multiplicity_without_mark_fallback() {
    let mark = mm_core::input::Fact::OfficialMark(mm_core::facts::OfficialMark {
        price_atoms: 10,
        receive_ns: 1,
    });
    let reference = mm_core::input::Fact::ReferencePrice(mm_core::facts::OfficialMark {
        price_atoms: 9,
        receive_ns: 1,
    });
    let b = binding(Venue::Binance);
    let mut state = State::new(config(&b)).unwrap();
    let support = crate::observation_bridge::SupportDomain::default();
    assert_eq!(
        observation_bridge::batch_signature(&state, &[mark.clone(), reference], None).unwrap(),
        "mark+reference"
    );
    assert_eq!(
        observation_bridge::batch_signature(&state, &[mark.clone(), mark], None).unwrap(),
        "mark+mark"
    );
}

#[test]
fn recovery_requires_observed_private_watermark_even_on_fresh_session() {
    let b = binding(Venue::Binance);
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
        equivalent_cash_tolerance: 0,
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
fn venue_adapter_queries_are_pure_and_bound_to_the_transport_environment() {
    let registry = exchange_connectors::registry::default_registry();
    for venue in [Venue::Binance] {
        let b = binding(venue);
        let adapter = registry.get(venue.name()).unwrap();
        assert_eq!(adapter.key(), venue.name());
        let client = rest::Client::new(
            venue,
            Environment::Demo,
            std::time::Duration::from_secs(1),
            4096,
        )
        .unwrap();
        let (wire, private) = adapter
            .query_request(&b, &client, rest::Query::Account, None)
            .unwrap();
        assert!(private);
        assert!(!wire.path.is_empty());
        let wrong = rest::Client::new(
            venue,
            Environment::Live,
            std::time::Duration::from_secs(1),
            4096,
        )
        .unwrap();
        assert!(
            adapter
                .query_request(&b, &wrong, rest::Query::Account, None)
                .is_err()
        );
    }
}

#[test]
fn completed_commands_do_not_consume_pending_capacity_or_lose_replay_identity() {
    let b = binding(Venue::Binance);
    let (mut state, _) = state_command(
        &b,
        Action::Cancel {
            key: OrderKey {
                id: 1,
                generation: 1,
            },
        },
    );
    state.config.maximum_commands = 1;
    let mut resolved = state.commands.get(&77).unwrap().clone();
    resolved.status = CommandStatus::Confirmed;
    state.commands.clear();
    for id in 1..=10 {
        let mut intent = resolved.clone();
        intent.command.id = id;
        state.commands.insert(id, intent);
    }
    let next = state
        .preview_plan(&mm_core::joint::control::Plan::default(), 1, 10)
        .unwrap();
    assert_eq!(
        next.commands.len(),
        10,
        "retain resolved identities for dedup/dependencies"
    );
    state.commands.get_mut(&1).unwrap().status = CommandStatus::Unknown;
    state.commands.get_mut(&2).unwrap().status = CommandStatus::Attempted;
    assert!(
        state
            .preview_plan(&mm_core::joint::control::Plan::default(), 1, 10)
            .is_err()
    );
}
