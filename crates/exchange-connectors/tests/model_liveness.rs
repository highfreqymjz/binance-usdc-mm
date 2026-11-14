//! Released-model liveness under real-looking market motion: support contract,
//! recoverable unavailability, rewarm and restart. Synthetic loopback only.
use exchange_connectors::{
    execution::Binding,
    observation_bridge::{ModelRelease, ReleaseBuild, SupportDomain},
    session::Session,
};
use mm_core::{
    engine::{AccountHealth, Config, Engine, Event},
    joint::{
        control::{Action, Command},
        controller::fingerprint,
        qvi_runtime::mode_signature,
    },
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const WARMUP_NS: u64 = 1_000_000;
/// Index 100.4 in Binance fixture units (tick = 5 atoms of 0.1).
const REFERENCE: f64 = 1004.0 / 5.0;

/// A bounded support inside the released reference axis [150.8, 250.8]
/// ticks (754..1254 atoms at tick 5). Synthetic.
fn bounded_support() -> serde_json::Value {
    let mut support = serde_json::to_value(SupportDomain::default()).unwrap();
    support["maximum_spread_ticks"] = json!(1_000_000);
    support["maximum_order_lots"] = json!(1_000);
    support["maximum_inventory_lots"] = json!(1_000);
    support["minimum_reference"] = json!(755);
    support["maximum_reference"] = json!(1_250);
    support["minimum_official_mark"] = json!(755);
    support["maximum_official_mark"] = json!(1_250);
    support
}

/// Test-only error budget inputs: every declared term 1e-6 with a
/// description that says so. Not an estimate of anything.
fn test_only_errors() -> serde_json::Value {
    let bound = || {
        serde_json::json!({
            "money": 1e-6,
            "evidence_sha256": "e".repeat(64),
            "description": "test-only: synthetic release",
        })
    };
    serde_json::json!({
        "maximum_nodes": 10_000,
        "action_restriction": bound(),
        "belief_compression": bound(),
        "statistical": bound(),
        "structural": bound(),
        "event_tail": bound(),
    })
}

fn fixture() -> (Binding, Config) {
    let example: Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let binding: Binding = serde_json::from_value(example["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(example["core"].clone()).unwrap();
    (binding, config)
}

fn engine_at(dir: &std::path::Path) -> (Engine, Session) {
    engine_with(dir, fixture())
}

fn engine_with(dir: &std::path::Path, (binding, config): (Binding, Config)) -> (Engine, Session) {
    let mut engine = Engine::create(&dir.join("wal"), config, 1 << 20).unwrap();
    let session = Session::new(binding, &engine).unwrap();
    engine
        .apply(Event::EvidenceFrame(Box::new(mm_core::input::Frame {
            run_id: "test".into(),
            identity: engine.state().config.contract.identity.clone(),
            source: "private/test".into(),
            sequence: 1,
            receive_ns: 0,
            wall_time_ns: 0,
            exchange_time_ns: None,
            evidence_hash: "b".repeat(64),
            facts: vec![],
            delivered: None,
            continuous: None,
        })))
        .unwrap();
    (engine, session)
}

/// The example local model extended by one Reference coordinate whose value
/// axis spans ±50 ticks around 100.4. `observation` is the binding contract.
fn program(
    engine: &Engine,
    modes: usize,
    observation: Option<Value>,
    signatures: &[String],
) -> Value {
    fn widen(v: &mut Value) {
        match v {
            Value::Object(m) => {
                for (k, x) in m.iter_mut() {
                    match k.as_str() {
                        "coefficients" => x.as_array_mut().unwrap().push(json!(0.0)),
                        "scale" => x.as_array_mut().unwrap().push(json!(1.0)),
                        "shift" => x.as_array_mut().unwrap().push(json!(0.0)),
                        _ => widen(x),
                    }
                }
                for k in ["drift", "variance"] {
                    if let Some(a) = m.get_mut(k).and_then(|a| a.as_array_mut()) {
                        a.push(json!({"intercept":0,"coefficients":[0.0,0.0],"nonlinear":[]}));
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(widen),
            _ => {}
        }
    }
    let mut p: Value =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    widen(&mut p);
    p["dimension"] = json!(2);
    p["domain"]["axes"].as_array_mut().unwrap().push(json!([
        REFERENCE - 50.0,
        REFERENCE,
        REFERENCE + 50.0
    ]));
    p["domain"]["maximum_nodes"] = json!(100);
    p["domain"]["modes"] = json!(modes);
    let mode = p["modes"][0].clone();
    p["modes"] = Value::Array(vec![mode; modes]);
    p["binding"]["features"] = json!(["Reference"]);
    if let Some(o) = observation {
        p["binding"]["observation"] = o;
    }
    p["binding"]["mode_signatures"] = json!(signatures);
    p["identity"] = serde_json::to_value(&engine.state().config.contract.identity).unwrap();
    p["contract"] = serde_json::to_value(&engine.state().config.contract).unwrap();
    p
}

fn release(program: Value, recovery: Option<Value>) -> ModelRelease {
    let mut build = json!({
        "program": program,
        "initial": {"mode": 0, "coordinates": [0.5, REFERENCE]},
        "prior_evidence_hash": "a".repeat(64),
        "risk_resources": [],
        "support": bounded_support(),
        "batch_labels": {
            "mark+reference": "public_batch",
            "book_snapshot": "public_batch"
        },
        "initial_flow": "keep",
        "maximum_market_age_ns": 100_000_000u64,
        "errors": test_only_errors(),
    });
    if let Some(r) = recovery {
        build["recovery"] = r;
    }
    serde_json::from_value::<ReleaseBuild>(build)
        .unwrap()
        .build()
        .unwrap()
}

fn recovery(maximum_rewarms: u64) -> Value {
    json!({"warmup_ns": WARMUP_NS, "maximum_rewarms": maximum_rewarms, "cancel_ttl_ns": 1_000_000u64})
}

fn conditioned() -> Option<Value> {
    Some(json!(["Conditioned"]))
}

fn snapshot() -> &'static [u8] {
    br#"{"lastUpdateId":10,"bids":[["99.0","1.000"]],"asks":[["101.0","1.000"]]}"#
}

fn mark(index: &str) -> Vec<u8> {
    format!(
        r#"{{"e":"markPriceUpdate","s":"BTCUSDC","p":"100.5","i":"{index}","r":"0","T":1000,"E":100}}"#
    )
    .into_bytes()
}

fn reconcile(engine: &mut Engine, now: u64) {
    engine
        .apply(Event::Reconciliation(Box::new(
            mm_core::recovery::Snapshot {
                identity: engine.state().config.contract.identity.clone(),
                started_ns: now,
                completed_ns: now,
                private_watermarks: BTreeMap::from([("private/test".into(), 1)]),
                complete_orders: true,
                complete_fills: true,
                complete_cash: true,
                position: 0,
                equivalent_cash: engine.state().ledger.cash_product_atoms,
                equivalent_cash_tolerance: 0,
                money_decimals: engine.state().config.contract.money_decimals,
                orders: vec![],
                evidence_hash: "c".repeat(64),
            },
        )))
        .unwrap();
    engine
        .apply(Event::Health(AccountHealth {
            observed_ns: now,
            valid_until_ns: 100_000_000,
            mark_price: 1005,
            equity: 10_000_000,
            free_margin: 10_000_000,
            position_equity: None,
            reconciled_position: 0,
            facts_version: engine
                .state()
                .health
                .as_ref()
                .map_or(0, |h| h.facts_version)
                + 1,
            public_valid_until_ns: 100_000_000,
            private_valid_until_ns: 100_000_000,
            strategy_valid_until_ns: 100_000_000,
            transport_valid_until_ns: 100_000_000,
            book_epoch: engine.state().book.epoch,
            book_sequence: engine.state().book.sequence,
        }))
        .unwrap();
}

fn arm(engine: &mut Engine, now: u64, generation: u64) {
    engine
        .apply(Event::DeadmanRequested { now_ns: now })
        .unwrap();
    engine
        .apply(Event::DeadmanConfirmed {
            now_ns: now,
            generation,
            countdown_ms: 10000,
        })
        .unwrap();
}

/// Account evidence after a mark: the core drops valuation health on new marks.
fn revalue(engine: &mut Engine, session: &mut Session, now: u64) {
    reconcile(engine, now);
    session.refresh_health(engine, now).unwrap();
}

/// Snapshot + first index at 20 ns, reconciled, transported and armed.
fn start(engine: &mut Engine, session: &mut Session, release: ModelRelease) {
    session.configure_model_for_test(engine, release).unwrap();
    session.public_at(engine, snapshot(), 1, 10).unwrap();
    session.public_at(engine, &mark("100.4"), 2, 20).unwrap();
    reconcile(engine, 20);
    session.transport_at(engine, true, 20, 20).unwrap();
    session.refresh_health(engine, 20).unwrap();
    arm(engine, 20, 1);
}

fn reference_coordinate(engine: &Engine) -> f64 {
    engine
        .state()
        .continuous_state
        .as_ref()
        .unwrap()
        .coordinates[1]
}

fn assert_live(engine: &Engine) {
    assert!(
        engine.state().model_fault.is_none(),
        "{:?}",
        engine.state().model_fault
    );
    assert!(
        !engine
            .state()
            .halted
            .contains("model_observation_unsupported")
    );
}

#[test]
fn one_tick_index_move_is_conditioned_not_faulted() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = engine_at(dir.path());
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let release = release(program(&engine, 1, conditioned(), &signatures), None);
    start(&mut engine, &mut session, release);
    assert_eq!(reference_coordinate(&engine), REFERENCE);
    session.tick_model(&mut engine, 1_000_000).unwrap();
    assert_live(&engine);
    assert!(engine.state().last_continuous.is_some());
    // Past the 10 ms review interval, inside the 50 ms released horizon.
    for (index, ns, atoms) in [("100.5", 15_000_000, 1005.0), ("100.4", 30_000_000, 1004.0)] {
        session
            .public_at(&mut engine, &mark(index), ns, ns + 1)
            .unwrap();
        assert_live(&engine);
        assert_eq!(reference_coordinate(&engine), atoms / 5.0);
        revalue(&mut engine, &mut session, ns + 1);
        let decided = engine.state().last_continuous.as_ref().unwrap().now_ns;
        session.tick_model(&mut engine, ns + 12_000_000).unwrap();
        assert_live(&engine);
        assert!(engine.state().last_continuous.as_ref().unwrap().now_ns > decided);
    }
}

#[test]
fn a_release_without_declared_feature_rules_is_refused_at_build() {
    // The legacy implicit rule (exact prediction, zero tolerance) halted on
    // the first real mark update; a release must now declare its rules.
    let dir = tempfile::tempdir().unwrap();
    let (engine, _session) = engine_at(dir.path());
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let build = json!({
        "program": program(&engine, 1, None, &signatures),
        "initial": {"mode": 0, "coordinates": [0.5, REFERENCE]},
        "prior_evidence_hash": "a".repeat(64),
        "risk_resources": [],
        "support": bounded_support(),
        "batch_labels": {"mark+reference": "public_batch"},
        "initial_flow": "keep",
        "maximum_market_age_ns": 100_000_000u64,
        "errors": test_only_errors(),
    });
    let refused = serde_json::from_value::<ReleaseBuild>(build)
        .unwrap()
        .build()
        .unwrap_err();
    assert!(refused.contains("observation rule"), "{refused}");
}

#[test]
fn predicted_feature_uses_released_tolerance_then_snaps() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = engine_at(dir.path());
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let rule = Some(json!([{"Predicted": {"tolerance": 0.5}}]));
    let release = release(program(&engine, 1, rule, &signatures), None);
    start(&mut engine, &mut session, release);
    // 200.8 -> 201.0 ticks: within 0.5, coordinate snaps to the receipt.
    session
        .public_at(&mut engine, &mark("100.5"), 1_000, 1_001)
        .unwrap();
    assert_live(&engine);
    assert_eq!(reference_coordinate(&engine), 201.0);
    // 201.0 -> 201.8 ticks exceeds it; without a recovery contract this latches.
    session
        .public_at(&mut engine, &mark("100.9"), 2_000, 2_001)
        .unwrap();
    assert!(engine.state().model_fault.is_some());
}

#[test]
fn malformed_observation_contract_is_rejected_at_release() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _session) = engine_at(dir.path());
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    for rule in [
        json!(["Conditioned", "Conditioned"]),
        json!([{"Predicted": {"tolerance": -1.0}}]),
    ] {
        let mut build = json!({
            "program": program(&engine, 1, Some(rule), &signatures),
            "initial": {"mode": 0, "coordinates": [0.5, REFERENCE]},
            "prior_evidence_hash": "a".repeat(64),
            "risk_resources": [],
            "support": bounded_support(),
            "batch_labels": {"mark+reference": "public_batch"},
            "initial_flow": "keep",
            "maximum_market_age_ns": 100_000_000u64,
        "errors": test_only_errors(),
        });
        assert!(
            serde_json::from_value::<ReleaseBuild>(build.clone())
                .unwrap()
                .build()
                .is_err()
        );
        build["program"]["binding"]["observation"] = json!(["Conditioned"]);
        build["recovery"] = json!({"warmup_ns": 0, "maximum_rewarms": 1, "cancel_ttl_ns": 1});
        assert!(
            serde_json::from_value::<ReleaseBuild>(build)
                .unwrap()
                .build()
                .is_err()
        );
    }
}

#[test]
fn out_of_support_stops_new_risk_then_rewarms_in_support() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = engine_at(dir.path());
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let release = release(
        program(&engine, 1, conditioned(), &signatures),
        Some(recovery(3)),
    );
    start(&mut engine, &mut session, release);
    // Warm-up after the very first prior: filtering only, no decision.
    session.tick_model(&mut engine, 500_000).unwrap();
    assert!(engine.state().last_continuous.is_none());
    session.tick_model(&mut engine, 1_000_100).unwrap();
    assert!(engine.state().last_continuous.is_some());
    // 130.0 is 1300/5 = 260 ticks, outside the released [150.8, 250.8] axis.
    session
        .public_at(&mut engine, &mark("130.0"), 1_100_000, 1_100_001)
        .unwrap();
    assert_live(&engine);
    // The released support (inside the value axis) rejects it, not the
    // observation contract.
    assert_eq!(
        engine.state().model_unavailable.as_deref(),
        Some("reference price outside released support")
    );
    assert_eq!(engine.state().model_outages, 1);
    assert!(engine.state().continuous_state.is_none());
    assert!(engine.state().last_continuous.is_none());
    session.tick_model(&mut engine, 1_200_000).unwrap();
    assert!(engine.state().continuous_state.is_none());
    assert!(engine.state().last_continuous.is_none());
    // Back inside the released axis: deterministic rewarm, then warm-up.
    session
        .public_at(&mut engine, &mark("100.5"), 1_300_000, 1_300_001)
        .unwrap();
    revalue(&mut engine, &mut session, 1_300_001);
    assert_live(&engine);
    assert!(engine.state().model_unavailable.is_none());
    assert_eq!(reference_coordinate(&engine), 201.0);
    session.tick_model(&mut engine, 1_500_000).unwrap();
    assert!(engine.state().last_continuous.is_none());
    session.tick_model(&mut engine, 2_400_000).unwrap();
    assert_live(&engine);
    assert!(engine.state().last_continuous.is_some());
    assert_eq!(engine.state().model_outages, 1);
}

#[test]
fn unregistered_batch_is_recoverable_and_outages_are_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = engine_at(dir.path());
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let release = release(
        program(&engine, 1, conditioned(), &signatures),
        Some(recovery(1)),
    );
    start(&mut engine, &mut session, release);
    let ticker = br#"{"u":100,"s":"BTCUSDC","b":"98.0","B":"2","a":"102.0","A":"2"}"#;
    session.public_at(&mut engine, ticker, 30, 30).unwrap();
    assert_live(&engine);
    assert!(
        engine
            .state()
            .model_unavailable
            .as_ref()
            .unwrap()
            .contains("schema")
    );
    // Next supported batch rewarms.
    session
        .public_at(&mut engine, &mark("100.4"), 40, 40)
        .unwrap();
    assert!(engine.state().continuous_state.is_some());
    // The second outage exceeds the released bound and latches.
    session.public_at(&mut engine, ticker, 50, 50).unwrap();
    assert!(
        engine
            .state()
            .model_fault
            .as_ref()
            .unwrap()
            .contains("bound")
    );
    assert!(
        engine
            .state()
            .halted
            .contains("model_observation_unsupported")
    );
}

#[test]
fn restart_rewarms_posterior_without_latching() {
    let dir = tempfile::tempdir().unwrap();
    let artifact;
    {
        let (mut engine, mut session) = engine_at(dir.path());
        let signatures = vec![mode_signature(engine.state()).unwrap()];
        let release = release(
            program(&engine, 1, conditioned(), &signatures),
            Some(recovery(3)),
        );
        start(&mut engine, &mut session, release);
        session.tick_model(&mut engine, 1_000_100).unwrap();
        assert!(engine.state().last_continuous.is_some());
        artifact = fingerprint(&engine.state().continuous).unwrap();
    }
    let mut engine = Engine::resume(&dir.path().join("wal"), 1 << 20).unwrap();
    assert_eq!(fingerprint(&engine.state().continuous).unwrap(), artifact);
    assert_live(&engine);
    assert!(engine.state().continuous_state.is_none());
    assert!(
        engine
            .state()
            .model_unavailable
            .as_ref()
            .unwrap()
            .contains("rewarm")
    );
    let (binding, _) = fixture();
    let mut session = Session::new(binding, &engine).unwrap();
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let again = release(
        program(&engine, 1, conditioned(), &signatures),
        Some(recovery(3)),
    );
    session
        .configure_model_for_test(&mut engine, again)
        .unwrap();
    let t = engine.state().clock_ns + 10;
    session.public_at(&mut engine, snapshot(), t, t).unwrap();
    session
        .public_at(&mut engine, &mark("100.5"), t + 1, t + 1)
        .unwrap();
    assert_live(&engine);
    assert!(engine.state().continuous_state.is_some());
    assert!(engine.state().model_unavailable.is_none());
    reconcile(&mut engine, t + 1);
    session
        .transport_at(&mut engine, true, t + 1, t + 1)
        .unwrap();
    session.refresh_health(&mut engine, t + 1).unwrap();
    arm(&mut engine, t + 1, 2);
    session.tick_model(&mut engine, t + 100).unwrap();
    assert!(
        engine.state().last_continuous.is_none(),
        "warm-up after restart"
    );
    session.tick_model(&mut engine, t + 1 + WARMUP_NS).unwrap();
    assert_live(&engine);
    assert!(engine.state().last_continuous.is_some());
}

#[test]
fn legacy_release_without_recovery_contract_still_latches_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (mut engine, mut session) = engine_at(dir.path());
        let signatures = vec![mode_signature(engine.state()).unwrap()];
        let release = release(program(&engine, 1, conditioned(), &signatures), None);
        start(&mut engine, &mut session, release);
    }
    let mut engine = Engine::resume(&dir.path().join("wal"), 1 << 20).unwrap();
    let (binding, _) = fixture();
    let mut session = Session::new(binding, &engine).unwrap();
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let again = release(program(&engine, 1, conditioned(), &signatures), None);
    session
        .configure_model_for_test(&mut engine, again)
        .unwrap();
    let t = engine.state().clock_ns + 10;
    session.public_at(&mut engine, snapshot(), t, t).unwrap();
    assert!(engine.state().model_fault.is_some());
    assert!(
        engine
            .state()
            .halted
            .contains("model_observation_unsupported")
    );
}

/// g6-34: the mode signature binds command status, which changes at durable
/// handoff (Prepared -> Attempted) outside any model transition. One Intervene
/// reset cannot match both states, so the next observation leaves the mode
/// support. That must be a recoverable outage that rewarms into the released
/// mode matching the authoritative state, never a latch.
#[test]
fn command_state_change_rewarms_into_registered_mode() {
    use mm_core::engine::{CommandStatus, Intent};
    let with_command = |state: &mm_core::engine::State, status| {
        let mut state = state.clone();
        state.commands.insert(
            1,
            Intent {
                command: Command {
                    id: 1,
                    after_ack: vec![],
                    action: Action::Reduce {
                        side: -1,
                        lots: 1,
                        limit: Some(202),
                    },
                },
                status,
                created_ns: 30,
                expires_ns: 50_000_000,
                rule_version: 1,
                account_version: 1,
                resolved_evidence: None,
                receipt: None,
                request_serial: None,
                previous_price: None,
            },
        );
        state
    };
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = engine_at(dir.path());
    let flat = mode_signature(engine.state()).unwrap();
    let prepared = mode_signature(&with_command(engine.state(), CommandStatus::Prepared)).unwrap();
    let attempted =
        mode_signature(&with_command(engine.state(), CommandStatus::Attempted)).unwrap();
    assert_ne!(prepared, attempted);
    let release = release(
        program(&engine, 2, conditioned(), &[flat, attempted]),
        Some(recovery(3)),
    );
    let support = release.support.clone();
    start(&mut engine, &mut session, release);
    let posterior = engine.state().continuous_state.clone().unwrap();
    assert_eq!(posterior.mode, 0);
    let artifact = engine.state().continuous.clone().unwrap();
    let state = with_command(engine.state(), CommandStatus::Attempted);
    let delivered =
        exchange_connectors::observation_bridge::delivered(&state, 20, &support, 100_000_000)
            .unwrap();
    let error = artifact
        .check_received(&state, &posterior, &delivered)
        .unwrap_err();
    assert!(error.contains("mode"), "{error}");
    let rewarmed = artifact.rewarm(&state, &posterior, &delivered).unwrap();
    assert_eq!(rewarmed.mode, 1);
    artifact
        .check_received(&state, &rewarmed, &delivered)
        .unwrap();
    // A state no released mode describes stays unavailable.
    let prepared_state = with_command(engine.state(), CommandStatus::Prepared);
    assert!(
        artifact
            .rewarm(&prepared_state, &posterior, &delivered)
            .is_err()
    );
}

#[test]
fn identical_input_sequence_replays_to_identical_state() {
    let run = || {
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, mut session) = engine_at(dir.path());
        let signatures = vec![mode_signature(engine.state()).unwrap()];
        let release = release(
            program(&engine, 1, conditioned(), &signatures),
            Some(recovery(3)),
        );
        start(&mut engine, &mut session, release);
        session.tick_model(&mut engine, 1_000_100).unwrap();
        for (index, ns) in [
            ("130.0", 1_100_000),
            ("100.5", 1_300_000),
            ("100.4", 1_400_000),
        ] {
            session
                .public_at(&mut engine, &mark(index), ns, ns + 1)
                .unwrap();
            revalue(&mut engine, &mut session, ns + 1);
            session.tick_model(&mut engine, ns + 50_000).unwrap();
        }
        session.tick_model(&mut engine, 2_400_000).unwrap();
        let wal = std::fs::read(dir.path().join("wal")).unwrap();
        (fingerprint(engine.state()).unwrap(), wal)
    };
    let (a, wal_a) = run();
    let (b, wal_b) = run();
    assert_eq!(a, b);
    assert_eq!(wal_a, wal_b);
}

// Integration of model liveness with safe-exit gating: a model outage is not a
// halt, so the latched emergency plan is empty. The session must still
// withdraw a resting quote through the cancel lane, and only cancel.
#[test]
fn model_outage_withdraws_a_resting_quote_through_the_session() {
    use mm_core::{
        engine::{CommandStatus, ManagedOrder},
        joint::market::OrderKey,
        orders::{Order, Pending},
    };
    let dir = tempfile::tempdir().unwrap();
    // The example contract declares no cancel capability; this venue can cancel.
    let (mut binding, mut config) = fixture();
    binding.contract.capabilities.cancel = true;
    config.contract.capabilities.cancel = true;
    let (mut engine, mut session) = engine_with(dir.path(), (binding.clone(), config));
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let release = release(
        program(&engine, 1, conditioned(), &signatures),
        Some(recovery(3)),
    );
    start(&mut engine, &mut session, release.clone());
    session.tick_model(&mut engine, 1_000_100).unwrap();
    assert!(engine.state().last_continuous.is_some());
    // A confirmed resting bid the synthetic model cannot have produced.
    let mut state = engine.state().clone();
    let mut order = Order::new(1, 1).unwrap();
    order.pending = Pending::None;
    state.orders.insert(
        7,
        ManagedOrder {
            order,
            generation: 1,
            price: 990,
            reduce_only: false,
        },
    );
    drop(session);
    drop(engine);
    let mut engine = Engine::from_state(&dir.path().join("wal2"), state, 1 << 20).unwrap();
    let mut session = Session::new(binding, &engine).unwrap();
    session
        .configure_model_for_test(&mut engine, release)
        .unwrap();
    assert!(engine.state().commands.is_empty());
    // 130.0 is outside the released value axis: a recoverable outage.
    session
        .public_at(&mut engine, &mark("130.0"), 1_100_000, 1_100_001)
        .unwrap();
    assert_live(&engine);
    assert!(engine.state().model_unavailable.is_some());
    assert!(
        engine.state().halted.is_empty(),
        "{:?}",
        engine.state().halted
    );
    let facts_version = engine
        .state()
        .health
        .as_ref()
        .map_or(0, |h| h.facts_version)
        + 1;
    engine
        .apply(Event::Health(AccountHealth {
            observed_ns: 1_100_002,
            valid_until_ns: 100_000_000,
            mark_price: 1005,
            equity: 10_000_000,
            free_margin: 10_000_000,
            position_equity: None,
            reconciled_position: 0,
            facts_version,
            public_valid_until_ns: 100_000_000,
            private_valid_until_ns: 100_000_000,
            strategy_valid_until_ns: 100_000_000,
            transport_valid_until_ns: 100_000_000,
            book_epoch: engine.state().book.epoch,
            book_sequence: engine.state().book.sequence,
        }))
        .unwrap();
    session.tick_model(&mut engine, 1_200_000).unwrap();
    let prepared: Vec<_> = engine
        .state()
        .commands
        .values()
        .filter(|i| i.status == CommandStatus::Prepared)
        .map(|i| i.command.action.clone())
        .collect();
    assert!(
        matches!(
            prepared.as_slice(),
            [Action::Cancel {
                key: OrderKey {
                    id: 7,
                    generation: 1
                }
            }]
        ),
        "{prepared:?}"
    );
}

/// Warm released model with one confirmed resting bid (order 7) that the
/// synthetic model cannot have produced; the venue can cancel.
/// `health_ttl_ms` short enough for the book to go stale inside the released
/// model horizon.
fn resting_quote(dir: &std::path::Path, health_ttl_ms: u64) -> (Engine, Session) {
    use mm_core::{
        engine::ManagedOrder,
        orders::{Order, Pending},
    };
    let (mut binding, mut config) = fixture();
    binding.contract.capabilities.cancel = true;
    config.contract.capabilities.cancel = true;
    config.safety_policy.health_ttl_ms = health_ttl_ms;
    let (mut engine, mut session) = engine_with(dir, (binding.clone(), config));
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let release = release(
        program(&engine, 1, conditioned(), &signatures),
        Some(recovery(3)),
    );
    start(&mut engine, &mut session, release.clone());
    session.tick_model(&mut engine, 1_000_100).unwrap();
    assert!(engine.state().last_continuous.is_some());
    let mut state = engine.state().clone();
    let mut order = Order::new(1, 1).unwrap();
    order.pending = Pending::None;
    state.orders.insert(
        7,
        ManagedOrder {
            order,
            generation: 1,
            price: 990,
            reduce_only: false,
        },
    );
    drop(session);
    drop(engine);
    let mut engine = Engine::from_state(&dir.join("wal2"), state, 1 << 20).unwrap();
    let mut session = Session::new(binding, &engine).unwrap();
    session
        .configure_model_for_test(&mut engine, release)
        .unwrap();
    assert!(engine.state().commands.is_empty());
    (engine, session)
}

fn prepared(engine: &Engine) -> Vec<Action> {
    engine
        .state()
        .commands
        .values()
        .filter(|i| i.status == mm_core::engine::CommandStatus::Prepared)
        .map(|i| i.command.action.clone())
        .collect()
}

fn assert_one_cancel_of_the_quote(engine: &Engine) {
    use mm_core::joint::market::OrderKey;
    let actions = prepared(engine);
    assert!(
        matches!(
            actions.as_slice(),
            [Action::Cancel {
                key: OrderKey {
                    id: 7,
                    generation: 1
                }
            }]
        ),
        "{actions:?}"
    );
    // Only cancels, never a reduce, and no halt was latched for it.
    assert!(
        engine
            .state()
            .commands
            .values()
            .all(|i| matches!(i.command.action, Action::Cancel { .. }))
    );
    assert!(
        engine.state().halted.is_empty(),
        "{:?}",
        engine.state().halted
    );
}

// Review finding: `observe_model` returned before `cancel_resting` whenever
// the book was unhealthy or the reference/mark absent, so a model outage that
// met a stale book backlog left the quote resting unmanaged.
#[test]
fn model_outage_with_a_stale_book_still_withdraws_the_quote() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = resting_quote(dir.path(), 5);
    session
        .public_at(&mut engine, &mark("130.0"), 1_100_000, 1_100_001)
        .unwrap();
    assert!(engine.state().model_unavailable.is_some());
    // The outage's withdrawal lapses unsent (the 1 ms released lifetime).
    assert_one_cancel_of_the_quote(&engine);
    engine
        .apply(Event::ExpireUnsent { now_ns: 2_100_001 })
        .unwrap();
    assert!(prepared(&engine).is_empty());
    // 10 ms without a book frame: past the 5 ms health TTL, inside the horizon.
    let late = 10_000_000;
    session.tick_model(&mut engine, late).unwrap();
    assert!(
        !engine
            .state()
            .system_health
            .as_ref()
            .unwrap()
            .book
            .is_healthy(late)
    );
    assert!(engine.state().model_unavailable.is_some());
    assert_one_cancel_of_the_quote(&engine);
    let id = *engine.state().commands.keys().next_back().unwrap();
    // Not triggered again while that cancel is outstanding.
    session.tick_model(&mut engine, late + 1_000).unwrap();
    assert_one_cancel_of_the_quote(&engine);
    // The scheduler sends it ahead of any book or health refresh.
    assert!(engine.state().safety_sendable(id, late + 2_000));
    assert_eq!(engine.state().commands.len(), 2);
}

// A warm model whose book went stale cannot be confirmed usable either.
#[test]
fn stale_book_withdraws_the_quote_of_a_warm_model() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = resting_quote(dir.path(), 5);
    assert!(engine.state().model_unavailable.is_none());
    assert!(engine.state().continuous_state.is_some());
    let late = 10_000_000;
    session.tick_model(&mut engine, late).unwrap();
    assert!(engine.state().model_unavailable.is_none());
    assert_one_cancel_of_the_quote(&engine);
}

// A lost public connection invalidates the book: same withdrawal.
#[test]
fn lost_public_connection_withdraws_the_quote() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = resting_quote(dir.path(), 1000);
    session.disconnect(&mut engine, false).unwrap();
    assert!(engine.state().book.invalid.is_some());
    session.tick_model(&mut engine, 1_200_000).unwrap();
    assert_one_cancel_of_the_quote(&engine);
}

// The fee schedule's validity is checked against the wall clock while the
// service runs. Once it has expired, new quotes are held and the resting one
// is withdrawn through the model-outage cancel lane (cancels only, no halt).
// Nothing brings quoting back in this run: neither a recovered model input
// nor time; only a restart with a schedule in effect.
#[test]
fn an_expired_fee_schedule_holds_new_quotes_and_withdraws_the_resting_one() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = resting_quote(dir.path(), 1000);
    assert!(engine.state().continuous_state.is_some());
    let reason = "fee schedule expired at 1700000000000 ms";
    assert!(
        session
            .expire_fee_schedule(&mut engine, reason, 1_100_000)
            .unwrap()
    );
    assert!(
        !session
            .expire_fee_schedule(&mut engine, reason, 1_100_001)
            .unwrap(),
        "latched once"
    );
    assert_eq!(engine.state().model_unavailable.as_deref(), Some(reason));
    assert!(engine.state().continuous_state.is_none());
    session.tick_model(&mut engine, 1_200_000).unwrap();
    assert_one_cancel_of_the_quote(&engine);
    // Model inputs in support again would rewarm an ordinary outage.
    session
        .public_at(&mut engine, &mark("100.5"), 1_300_000, 1_300_001)
        .unwrap();
    session.tick_model(&mut engine, 5_000_000).unwrap();
    assert_live(&engine);
    assert_eq!(engine.state().model_unavailable.as_deref(), Some(reason));
    assert!(engine.state().continuous_state.is_none());
    assert!(engine.state().last_continuous.is_none());
    assert!(
        prepared(&engine)
            .iter()
            .all(|a| matches!(a, Action::Cancel { .. }))
    );
}

// Where an ordinary outage rewarms (`out_of_support_stops_new_risk_then_
// rewarms_in_support`), an expired fee schedule keeps the model held.
#[test]
fn an_expired_fee_schedule_is_not_rewarmed_by_model_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = engine_at(dir.path());
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let release = release(
        program(&engine, 1, conditioned(), &signatures),
        Some(recovery(3)),
    );
    start(&mut engine, &mut session, release);
    session.tick_model(&mut engine, 1_000_100).unwrap();
    assert!(engine.state().last_continuous.is_some());
    let reason = "fee schedule expired";
    session
        .expire_fee_schedule(&mut engine, reason, 1_100_000)
        .unwrap();
    session
        .public_at(&mut engine, &mark("100.5"), 1_300_000, 1_300_001)
        .unwrap();
    revalue(&mut engine, &mut session, 1_300_001);
    session.tick_model(&mut engine, 2_400_000).unwrap();
    session.tick_model(&mut engine, 4_000_000).unwrap();
    assert_live(&engine);
    assert_eq!(engine.state().model_unavailable.as_deref(), Some(reason));
    assert!(engine.state().continuous_state.is_none());
    assert!(engine.state().last_continuous.is_none());
    assert!(engine.state().commands.is_empty());
}

#[test]
fn a_support_wider_than_the_value_domain_is_refused_at_build() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _session) = engine_at(dir.path());
    let signatures = vec![mode_signature(engine.state()).unwrap()];
    let mut support = bounded_support();
    // 1300 atoms = 260 ticks, beyond the released [150.8, 250.8] axis.
    support["maximum_reference"] = json!(1_300);
    let build = json!({
        "program": program(&engine, 1, conditioned(), &signatures),
        "initial": {"mode": 0, "coordinates": [0.5, REFERENCE]},
        "prior_evidence_hash": "a".repeat(64),
        "risk_resources": [],
        "support": support,
        "batch_labels": {"mark+reference": "public_batch"},
        "initial_flow": "keep",
        "maximum_market_age_ns": 100_000_000u64,
        "errors": test_only_errors(),
    });
    let refused = serde_json::from_value::<ReleaseBuild>(build)
        .unwrap()
        .build()
        .unwrap_err();
    assert!(refused.contains("value domain"), "{refused}");
}
