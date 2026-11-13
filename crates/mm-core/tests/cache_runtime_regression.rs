//! Independent regressions for exact-state memoization and deterministic admission.
use mm_core::{
    engine::{AccountHealth, Config, Engine, Event, State as EngineState},
    joint::{
        certificate::{Basis, Bound, Contract},
        compile::Program,
        control::{Action, Command, Delivered},
        controller::fingerprint,
        market::OrderKey,
        qvi::{Choice, Domain, State},
        qvi_runtime::{Artifact, mode_signature},
        value_cache::{CacheEntry, ValueCache},
    },
};
use std::collections::BTreeMap;

fn domain() -> Domain {
    Domain {
        axes: vec![vec![0., 1.]],
        modes: 2,
        simplex_prefix: 0,
        maximum_nodes: 4,
    }
}
fn state(x: f64) -> State {
    State {
        mode: 0,
        coordinates: vec![x],
    }
}
fn entry() -> CacheEntry {
    CacheEntry {
        time: 0.,
        mode: 0,
        coordinates: vec![],
        choice: Choice::Wait("keep".into()),
        value: 1.,
        continuation_value: 1.,
        operator_error_money: None,
        next_review: 0.1,
    }
}
fn config() -> Config {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    serde_json::from_value(fixture["core"].clone()).unwrap()
}
fn health() -> AccountHealth {
    AccountHealth {
        observed_ns: 0,
        valid_until_ns: 1_000_000_000,
        mark_price: 500,
        equity: 10_000_000,
        free_margin: 10_000_000,
        position_equity: None,
        reconciled_position: 0,
        facts_version: 1,
        public_valid_until_ns: 1_000_000_000,
        private_valid_until_ns: 1_000_000_000,
        strategy_valid_until_ns: 1_000_000_000,
        transport_valid_until_ns: 1_000_000_000,
        book_epoch: 1,
        book_sequence: 1,
    }
}
fn fixture(increases_risk: bool) -> (Artifact, EngineState, Delivered) {
    let mut engine = EngineState::new(config()).unwrap();
    let mut program: Program =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    program.identity = engine.config.contract.identity.clone();
    program.binding.mode_signatures = vec![mode_signature(&engine).unwrap()];
    if increases_risk {
        use mm_core::joint::{
            belief_qvi::{Affine, InterventionSpec, Reset},
            control::Plan,
        };
        let mut submitted = program.modes[0].clone();
        submitted.resource_rank = 0;
        program.modes.push(submitted);
        program.domain.modes = 2;
        program.binding.mode_signatures.push("c".repeat(64));
        program.modes[0].interventions.push(InterventionSpec {
            id: "post".into(),
            plan: Plan {
                commands: vec![Command {
                    id: 1,
                    after_ack: vec![],
                    action: Action::Post {
                        key: OrderKey {
                            id: 1,
                            generation: 1,
                        },
                        side: 1,
                        price: 99,
                        lots: 1,
                    },
                }],
            },
            reset: Reset {
                mode: 1,
                scale: vec![1.],
                shift: vec![0.],
                couplings: vec![],
            },
            // Synthetic reward ensures the candidate is selected; this is not a calibrated trading model.
            wealth: Affine {
                intercept: 100.,
                coefficients: vec![0.],
                nonlinear: vec![],
            },
        });
    }
    let artifact = program.compile().unwrap().artifact;
    engine.continuous_state = Some(state(0.5));
    engine.continuous_time = Some(0.);
    engine.health = Some(health());
    let delivered = Delivered {
        time: 0.,
        bids: BTreeMap::new(),
        asks: BTreeMap::new(),
        reference: 100.,
        inventory: 0,
        cash: 1000.,
        remaining: BTreeMap::new(),
        acknowledged: Default::default(),
        cumulative_fills: BTreeMap::new(),
        order_generations: BTreeMap::new(),
        terminal_orders: Default::default(),
        market_source_time: 0.,
    };
    (artifact, engine, delivered)
}

#[test]
fn neighboring_continuous_states_do_not_reuse_actions() {
    let mut cache = ValueCache::new(2).unwrap();
    cache
        .insert("h", 0, 0., &domain(), &state(0.1), entry())
        .unwrap();
    assert!(
        cache
            .lookup("h", 0, 0., &domain(), &state(0.4))
            .unwrap()
            .is_none()
    );
    assert!(
        cache
            .lookup("h", 0, 0., &domain(), &state(0.1))
            .unwrap()
            .is_some()
    );
    assert!(cache.lookup("h", 1, 0., &domain(), &state(0.1)).is_err());
}

#[test]
fn repeated_insert_and_eviction_bound_both_map_and_fifo() {
    let mut cache = ValueCache::new(2).unwrap();
    for _ in 0..100 {
        cache
            .insert("h", 0, 0., &domain(), &state(0.1), entry())
            .unwrap();
    }
    for t in 1..100 {
        cache
            .insert("h", 0, t as f64, &domain(), &state(0.1), entry())
            .unwrap();
    }
    assert_eq!(cache.stats().entries, 2);
    let serialized = serde_json::to_value(cache).unwrap();
    assert_eq!(serialized["order"].as_array().unwrap().len(), 2);
}

#[test]
fn hot_cold_disabled_and_deserialized_artifacts_have_identical_proposals() {
    let (mut artifact, engine, delivered) = fixture(false);
    let identity = fingerprint(&artifact).unwrap();
    let cold = artifact.propose(&engine, &delivered, 0).unwrap();
    let hot = artifact.propose(&engine, &delivered, 0).unwrap();
    // Proposals no longer consult or fill the cache (the gate needs the
    // paired advantage, which an entry does not carry).
    assert!(!artifact.value_cache.as_ref().unwrap().is_hot());
    assert_eq!(fingerprint(&artifact).unwrap(), identity);
    assert_eq!(fingerprint(&cold).unwrap(), fingerprint(&hot).unwrap());
    let serialized = serde_json::to_value(&artifact).unwrap();
    assert!(serialized.get("value_cache").is_none());
    let mut restored: Artifact = serde_json::from_value(serialized).unwrap();
    assert!(restored.value_cache.is_none());
    assert_eq!(
        fingerprint(&restored.propose(&engine, &delivered, 0).unwrap()).unwrap(),
        fingerprint(&cold).unwrap()
    );
    artifact.value_cache = None;
    assert_eq!(
        fingerprint(&artifact.propose(&engine, &delivered, 0).unwrap()).unwrap(),
        fingerprint(&cold).unwrap()
    );
}

#[test]
fn hot_cache_does_not_bypass_missing_health_or_risk_contract() {
    // Missing health is refused whatever the cache holds.
    let (mut artifact, mut engine, delivered) = fixture(false);
    engine.health = None;
    let cold_error = artifact.propose(&engine, &delivered, 0).unwrap_err();
    assert_eq!(
        artifact.propose(&engine, &delivered, 0).unwrap_err(),
        cold_error
    );
    artifact.value_cache = None;
    assert_eq!(
        artifact.propose(&engine, &delivered, 0).unwrap_err(),
        cold_error
    );
    assert!(cold_error.contains("account reconciliation missing"));
    // With unknown value errors the risk-increasing post is never chosen:
    // the decision gate falls back to the baseline.
    let (mut artifact, engine, delivered) = fixture(true);
    assert!(artifact.has_unknown_value_error());
    let proposal = artifact.propose(&engine, &delivered, 0).unwrap();
    assert!(matches!(&proposal.decision.choice, Choice::Wait(id) if id == "keep"));
    assert!(proposal.plan.commands.is_empty());
}

#[test]
fn continuous_engine_decision_and_wal_replay_ignore_ephemeral_cache() {
    let (artifact, _, delivered) = fixture(false);
    let directory = std::env::temp_dir().join(format!(
        "cache-replay-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("state.wal");
    let mut engine = Engine::create(&path, config(), 1_000_000).unwrap();
    engine
        .apply(Event::BookSnapshot(mm_core::facts::Snapshot {
            epoch: 1,
            sequence: 1,
            receive_ns: 0,
            bids: vec![mm_core::facts::Level {
                price: 495,
                quantity: 1,
            }],
            asks: vec![mm_core::facts::Level {
                price: 505,
                quantity: 1,
            }],
            coverage: mm_core::facts::Coverage {
                bid_floor: 495,
                ask_ceiling: 505,
            },
        }))
        .unwrap();
    engine
        .apply(Event::EvidenceFrame(Box::new(mm_core::input::Frame {
            run_id: "test".into(),
            identity: engine.state().config.contract.identity.clone(),
            source: "private:test".into(),
            sequence: 1,
            receive_ns: 0,
            wall_time_ns: 0,
            exchange_time_ns: None,
            evidence_hash: "e".repeat(64),
            facts: vec![],
            delivered: None,
            continuous: None,
        })))
        .unwrap();
    engine
        .apply(Event::Reconciliation(Box::new(
            mm_core::recovery::Snapshot {
                identity: engine.state().config.contract.identity.clone(),
                started_ns: 0,
                completed_ns: 0,
                private_watermarks: BTreeMap::from([("private:test".into(), 1)]),
                complete_orders: true,
                complete_fills: true,
                complete_cash: true,
                position: 0,
                equivalent_cash: engine.state().ledger.cash_product_atoms,
                equivalent_cash_tolerance: 0,
                money_decimals: engine.state().config.contract.money_decimals,
                orders: vec![],
                evidence_hash: "f".repeat(64),
            },
        )))
        .unwrap();
    engine.apply(Event::Health(health())).unwrap();
    let model_hash = fingerprint(&artifact.model).unwrap();
    engine.install_continuous(artifact, vec![]).unwrap();
    engine
        .apply(Event::ObservedPrior {
            initial: Box::new(state(0.5)),
            received: Box::new(delivered.clone()),
            model_hash,
            evidence_hash: "b".repeat(64),
            now_ns: 0,
        })
        .unwrap();
    engine.decide_continuous(delivered, 0).unwrap();
    assert!(engine.state().last_continuous.is_some());
    let cash = engine.state().ledger.cash_product_atoms;
    drop(engine);
    let resumed = Engine::resume(&path, 1_000_000).unwrap();
    assert_eq!(resumed.state().ledger.cash_product_atoms, cash);
    drop(resumed);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn nonzero_tail_error_is_included_in_rigorous_certificate() {
    let hash = "a".repeat(64);
    let bound = |money| {
        Some(Bound {
            money,
            basis: Basis::Analytic {
                argument_hash: hash.clone(),
            },
        })
    };
    let contract = Contract {
        information_hash: hash.clone(),
        model_hash: hash.clone(),
        observation_hash: hash.clone(),
        domain_hash: hash.clone(),
        action_mapping_hash: hash.clone(),
        terminal_hash: hash.clone(),
        risk_hash: hash.clone(),
        expires_ns: 1,
        terminal: bound(2.),
        operators: vec![bound(3.)],
        policy_suboptimality: bound(7.),
        scope_gap: bound(11.),
        event_tail: bound(100.),
        path_error: bound(5.),
        nonexpansive_argument: Some(hash.clone()),
        implementable_policy_argument: Some(hash),
        maximum_stages: Some(1),
    };
    let certificate = contract.certificate().unwrap();
    assert!(certificate.rigorous);
    assert_eq!(certificate.value_error, Some(110.));
    assert_eq!(certificate.lifted_policy_regret, Some(238.));
    let mut unknown = contract;
    unknown.event_tail = None;
    assert!(!unknown.certificate().unwrap().rigorous);
    assert_eq!(unknown.certificate().unwrap().value_error, None);
}
