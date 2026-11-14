//! End-to-end synthetic released model ingestion; no sockets or credentials.
use exchange_connectors::{
    execution::Binding,
    mm_core::contracts::{ModelRelease, ReleaseBuild, SupportDomain},
    session::Session,
};
use mm_core::{
    engine::{AccountHealth, Config, Engine, Event},
    joint::{
        compile::Program, controller::fingerprint, qvi::State as InformationState,
        qvi_runtime::mode_signature,
    },
};
use std::collections::BTreeMap;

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
fn setup() -> (tempfile::TempDir, Engine, Session, ModelRelease) {
    let example: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let binding: Binding = serde_json::from_value(example["binding"].clone()).unwrap();
    let mut config: Config = serde_json::from_value(example["core"].clone()).unwrap();
    // Expiry below is judged two seconds on.
    config.safety_policy.health_ttl_ms = 1000;
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("wal"), config, 1 << 20).unwrap();
    let session = Session::new(binding, &engine).unwrap();
    let mut program: Program =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    program.identity = engine.state().config.contract.identity.clone();
    program.contract = Some(engine.state().config.contract.clone());
    program.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    let release = ReleaseBuild {
        program,
        initial: InformationState {
            mode: 0,
            coordinates: vec![0.5],
        },
        prior_evidence_hash: "a".repeat(64),
        risk_resources: vec![],
        // Bounded synthetic support (an unbounded one is refused).
        support: SupportDomain {
            maximum_spread_ticks: 1_000_000,
            maximum_order_lots: 1_000,
            maximum_inventory_lots: 1_000,
            maximum_reference: 100_000_000,
            maximum_official_mark: 100_000_000,
            minimum_official_mark: 5,
            ..SupportDomain::default()
        },
        batch_labels: BTreeMap::from([
            ("mark+reference".into(), Some("public_batch".into())),
            ("book_snapshot".into(), Some("public_batch".into())),
        ]),
        initial_flow: "keep".into(),
        maximum_market_age_ns: 100_000_000,
        recovery: None,
        observation_schema: serde_json::from_str(r#"{"version":"test-event-kind"}"#).unwrap(),
        errors: serde_json::from_value(test_only_errors()).unwrap(),
    }
    .build()
    .unwrap();
    // An explicit synthetic private overlap, not a production connectivity claim.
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
    (dir, engine, session, release)
}
fn snapshot() -> &'static [u8] {
    br#"{"lastUpdateId":10,"bids":[["99.0","1.000"]],"asks":[["101.0","1.000"]]}"#
}
fn mark() -> &'static [u8] {
    br#"{"e":"markPriceUpdate","s":"BTCUSDC","p":"100.5","i":"100.4","r":"0","T":1000,"E":100}"#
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
            facts_version: 1,
            public_valid_until_ns: 100_000_000,
            private_valid_until_ns: 100_000_000,
            strategy_valid_until_ns: 100_000_000,
            transport_valid_until_ns: 100_000_000,
            book_epoch: 1,
            book_sequence: 10,
        }))
        .unwrap();
}
fn arm(engine: &mut Engine, now: u64) {
    engine
        .apply(Event::DeadmanRequested { now_ns: now })
        .unwrap();
    engine
        .apply(Event::DeadmanConfirmed {
            now_ns: now,
            generation: 1,
            countdown_ms: 10000,
        })
        .unwrap();
}
#[test]
fn released_model_consumes_real_session_batches_and_no_message_survival() {
    let (dir, mut engine, mut session, release) = setup();
    session
        .configure_model_for_test(&mut engine, release)
        .unwrap();
    session.public_at(&mut engine, snapshot(), 1, 10).unwrap();
    session.public_at(&mut engine, mark(), 2, 20).unwrap();
    assert_eq!(engine.state().continuous_time, Some(20e-9));
    assert_eq!(
        engine
            .state()
            .continuous_state
            .as_ref()
            .unwrap()
            .coordinates[0],
        0.5
    );
    reconcile(&mut engine, 20);
    session.transport_at(&mut engine, true, 20, 20).unwrap();
    session.refresh_health(&mut engine, 20).unwrap();
    arm(&mut engine, 20);
    session.tick_model(&mut engine, 1_000_000).unwrap();
    assert!(
        engine.state().model_fault.is_none(),
        "{:?}",
        engine.state().model_fault
    );
    assert!(engine.state().last_continuous.is_some());
    let prior = engine.state().continuous_state.clone().unwrap();
    session
        .public_at(&mut engine, mark(), 1_000_001, 1_000_002)
        .unwrap();
    assert!(
        engine
            .state()
            .continuous_state
            .as_ref()
            .unwrap()
            .coordinates[0]
            < prior.coordinates[0]
    );
    assert_eq!(
        engine.state().official_mark.as_ref().unwrap().receive_ns,
        1_000_001
    );
    let artifact = fingerprint(&engine.state().continuous).unwrap();
    drop(engine);
    let restored = Engine::resume(&dir.path().join("wal"), 1 << 20).unwrap();
    assert_eq!(fingerprint(&restored.state().continuous).unwrap(), artifact);
    assert!(restored.state().continuous_state.is_none());
    // The posterior is not durable; restart marks it for rewarm. This release
    // has no recovery contract, so the session latches it (model_liveness.rs).
    assert!(restored.state().model_fault.is_none());
    assert!(
        restored
            .state()
            .model_unavailable
            .as_ref()
            .unwrap()
            .contains("rewarm")
    );
}
#[test]
fn unsupported_batch_halts_model_but_preserves_canonical_fact_and_clock() {
    let (_dir, mut engine, mut session, release) = setup();
    session
        .configure_model_for_test(&mut engine, release)
        .unwrap();
    session.public_at(&mut engine, snapshot(), 1, 10).unwrap();
    session.public_at(&mut engine, mark(), 2, 20).unwrap();
    session
        .public_at(
            &mut engine,
            br#"{"u":100,"s":"BTCUSDC","b":"98.0","B":"2","a":"102.0","A":"2"}"#,
            3,
            30,
        )
        .unwrap();
    assert_eq!(engine.state().last_ticker.as_ref().unwrap().receive_ns, 3);
    assert_eq!(engine.state().clock_ns, 30);
    assert!(
        engine
            .state()
            .model_fault
            .as_ref()
            .unwrap()
            .contains("schema")
    );
    assert!(
        engine
            .state()
            .halted
            .contains("model_observation_unsupported")
    );
}
#[test]
fn corrupt_or_incompatible_release_is_rejected_before_install() {
    let (_dir, mut engine, mut session, mut release) = setup();
    release.artifact_hash = "0".repeat(64);
    assert!(session.configure_model(&mut engine, release).is_err());
    assert!(engine.state().continuous.is_none());
}

#[test]
fn production_admission_refuses_the_synthetic_fixture_before_install() {
    let (_dir, mut engine, mut session, release) = setup();
    let error = session.configure_model(&mut engine, release).unwrap_err();
    assert!(error.contains("program.memory is empty"), "{error}");
    assert!(engine.state().continuous.is_none());
}

#[test]
fn production_health_is_derived_from_received_facts_and_expires_independently() {
    use mm_core::health::FeedStatus;
    let (_dir, mut engine, mut session, _release) = setup();
    session.public_at(&mut engine, snapshot(), 1, 10).unwrap();
    let h = engine.state().system_health.as_ref().unwrap();
    assert_eq!(h.book.status, FeedStatus::Healthy);
    assert_eq!(h.book.last_receive_ns, Some(1));
    assert_eq!(h.reference.status, FeedStatus::Missing);
    assert_eq!(h.account.status, FeedStatus::Missing);
    assert_eq!(h.private.status, FeedStatus::Missing);
    assert_eq!(h.model.status, FeedStatus::Missing);
    session.public_at(&mut engine, mark(), 2, 20).unwrap();
    assert_eq!(
        engine
            .state()
            .system_health
            .as_ref()
            .unwrap()
            .reference
            .status,
        FeedStatus::Healthy
    );
    session.refresh_health(&mut engine, 2_000_000_000).unwrap();
    let h = engine.state().system_health.as_ref().unwrap();
    assert_eq!(h.book.status, FeedStatus::Stale);
    assert_eq!(h.reference.status, FeedStatus::Stale);
    assert_eq!(h.account.status, FeedStatus::Missing);
    assert!(!h.risk_usable(2_000_000_000));
}
