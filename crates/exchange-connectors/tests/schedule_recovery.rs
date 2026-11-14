//! Private stream integrity, shutdown/restart, and fault handling tests for C #54.
//! No network or account credentials required.

use exchange_connectors::{
    Environment, Venue, execution::Binding, reconcile::Coverage, session::Session,
};
use mm_core::{
    contracts::{Capabilities, Contract},
    engine::{Config, Engine, Event},
    joint::identity::Identity,
    request_budget::{Limit, ManagedRequests},
    risk::RiskMandate,
    safety::Policy,
};
use serde_json::json;
use std::collections::BTreeMap;
use tempfile::TempDir;
use trading_types::Units;

const EVIDENCE_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn kraken_binding() -> Binding {
    Binding {
        venue: Venue::Kraken,
        environment: Environment::Demo,
        deployment: "synthetic-test-only".into(),
        contract: Contract {
            identity: Identity {
                venue: "kraken".into(),
                account: "synthetic".into(),
                instrument: "PF_XBTUSD".into(),
                settlement_currency: "USD".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            limits: trading_types::rules::LimitRules {
                symbol: "PF_XBTUSD".into(),
                version: 1,
                units: Units {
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

fn kraken_config(b: &Binding) -> Config {
    Config {
        contract: b.contract.clone(),
        mandate: RiskMandate {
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
        requests: ManagedRequests::new(
            1,
            BTreeMap::from([(
                "account".into(),
                Limit {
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
        safety_policy: Policy {
            provenance: "synthetic".into(),
            health_ttl_ms: 1000,
            countdown_ms: 10000,
            delivery_budget_ms: 100,
            renewal_interval_ms: None,
        },
        fee_gate: Default::default(),
        price_band_gate: Default::default(),
        experiment: None,
    }
}

fn setup() -> (TempDir, Engine, Session) {
    let binding = kraken_binding();
    let config = kraken_config(&binding);
    let dir = TempDir::new().unwrap();
    let engine = Engine::create(&dir.path().join("core.wal"), config, 1 << 20).unwrap();
    let session = Session::new(binding, &engine, Default::default()).unwrap();
    (dir, engine, session)
}

/// fills_snapshot with a non-matching instrument: the sequence anchor is set
/// but facts() skips the fill, so no managed order is required.
fn fills_snapshot_other(seq: u64) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "feed": "fills_snapshot",
        "fills": [{
            "seq": seq,
            "fill_id": "f1",
            "order_id": "o1",
            "instrument": "OTHER_SYMBOL",
            "buy": true,
            "qty": "1.000",
            "price": "100.000",
            "fee_paid": "1.00",
            "fee_currency": "USD",
            "time": 1000
        }]
    }))
    .unwrap()
}

/// fills with the matching instrument, including all fields private::decode
/// requires. The gap/unanchored check trips before facts() is reached, so no
/// managed order is required.
fn fills_matching(seq: u64) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "feed": "fills",
        "fills": [{
            "seq": seq,
            "fill_id": "f2",
            "order_id": "o2",
            "instrument": "PF_XBTUSD",
            "buy": true,
            "qty": "1.000",
            "price": "100.000",
            "fee_paid": "1.00",
            "fee_currency": "USD",
            "time": 1001
        }]
    }))
    .unwrap()
}

#[test]
fn private_fills_gap_trips_engine() {
    let (_dir, mut engine, mut session) = setup();

    // Anchor the private sequence with a snapshot (non-matching instrument so
    // facts() skips it and no managed order is required).
    session
        .private(&mut engine, &fills_snapshot_other(100), 10)
        .unwrap();
    assert!(
        engine
            .state()
            .source_sequences
            .contains_key("private/fills")
    );

    // A jump (100 to 103) is accepted: Kraken does not document `seq` as
    // consecutive. A sequence not above the anchor trips before facts().
    let result = session.private(&mut engine, &fills_matching(100), 12);
    assert!(result.is_err());
    assert!(engine.state().halted.contains("private_stream_gap"));
    assert!(engine.state().halted.contains("private_evidence_invalid"));
}

#[test]
fn private_fills_unanchored_trips_engine() {
    let (_dir, mut engine, mut session) = setup();

    // No prior snapshot: first fills message is unanchored, tripped before facts().
    let result = session.private(&mut engine, &fills_matching(101), 10);
    assert!(result.is_err());
    assert!(
        engine
            .state()
            .halted
            .contains("private_sequence_unanchored")
    );
    assert!(engine.state().halted.contains("private_evidence_invalid"));
}

#[test]
fn recover_clears_private_trips() {
    let (_dir, mut engine, mut session) = setup();

    // Anchor, then a sequence that does not increase.
    session
        .private(&mut engine, &fills_snapshot_other(100), 10)
        .unwrap();
    let _ = session.private(&mut engine, &fills_matching(99), 12);
    assert!(engine.state().halted.contains("private_stream_gap"));

    // Reconciliation with valid coverage clears the trips.
    let coverage = Coverage {
        started_ns: 10,
        completed_ns: 12,
        private_watermarks: BTreeMap::from([("private/fills".into(), 1)]),
        fills_complete: true,
        cash_complete: true,
        orders_complete: true,
        equivalent_cash: 10000000,
        equivalent_cash_tolerance: 0,
        position: 0,
        evidence_hashes: vec![EVIDENCE_HASH.into()],
    };
    let report = session.recover(&mut engine, coverage, &[]).unwrap();
    assert!(report.issues.is_empty());
    assert!(!engine.state().halted.contains("private_stream_gap"));
    assert!(!engine.state().halted.contains("private_evidence_invalid"));
}

#[test]
fn disconnect_private_clears_sequences_and_trips() {
    let (_dir, mut engine, mut session) = setup();

    // Anchor the private sequence with a snapshot.
    session
        .private(&mut engine, &fills_snapshot_other(100), 10)
        .unwrap();

    // Disconnect the private stream: clears sequences and trips.
    session.disconnect(&mut engine, true).unwrap();
    assert!(engine.state().halted.contains("private_connection_lost"));
    assert!(session.transport_deadlines(1000).is_none());

    // Sequences were cleared: a fills message now trips unanchored.
    let result = session.private(&mut engine, &fills_matching(102), 12);
    assert!(result.is_err());
    assert!(
        engine
            .state()
            .halted
            .contains("private_sequence_unanchored")
    );
}

#[test]
fn resume_preserves_position_and_locks_safety() {
    let dir = TempDir::new().unwrap();
    let binding = kraken_binding();
    let config = kraken_config(&binding);

    let wal_path = dir.path().join("core.wal");
    let mut engine = Engine::create(&wal_path, config.clone(), 1 << 20).unwrap();
    binding.bind_engine(&mut engine).unwrap();

    let pos_before = engine.state().ledger.position;

    // Apply a trip to verify it is replayed across resume.
    engine
        .apply(Event::Trip {
            reason: "test_trip".into(),
        })
        .unwrap();
    let seq_after_trip = engine.state().sequence;

    drop(engine);

    let resumed = Engine::resume(&wal_path, 1 << 20).unwrap();

    // Position preserved across WAL replay.
    assert_eq!(resumed.state().ledger.position, pos_before);

    // Replayed trip is present.
    assert!(resumed.state().halted.contains("test_trip"));

    // Resume applies Restart, locking the account behind reconciliation_required.
    assert!(resumed.state().halted.contains("reconciliation_required"));

    // Sequence advances due to the Restart event applied on resume.
    assert!(resumed.state().sequence > seq_after_trip);
}

/// After a clean stop of a service with account access, its
/// `shutdown_requested` halt is cleared by the first complete
/// reconciliation, and only when the service says the stop was clean.
#[test]
fn a_clean_stop_halt_is_cleared_only_by_a_complete_reconciliation_when_expected() {
    let coverage = || Coverage {
        started_ns: 10,
        completed_ns: 12,
        private_watermarks: BTreeMap::from([("private/fills".into(), 1)]),
        fills_complete: true,
        cash_complete: true,
        orders_complete: true,
        equivalent_cash: 10000000,
        equivalent_cash_tolerance: 0,
        position: 0,
        evidence_hashes: vec![EVIDENCE_HASH.into()],
    };
    for expected in [false, true] {
        let (_dir, mut engine, mut session) = setup();
        engine
            .apply(Event::Trip {
                reason: "shutdown_requested".into(),
            })
            .unwrap();
        engine.apply(Event::Restart).unwrap();
        session.set_clear_shutdown_on_reconcile(expected);
        session
            .private(&mut engine, &fills_snapshot_other(100), 10)
            .unwrap();
        let report = session.recover(&mut engine, coverage(), &[]).unwrap();
        assert!(report.issues.is_empty());
        assert_eq!(
            engine.state().halted.contains("shutdown_requested"),
            !expected,
            "expected={expected}"
        );
    }
}
