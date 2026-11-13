//! Core WAL byte budget: past the soft watermark the engine latches a halt and
//! refuses risk, while reconciliation and halt records keep a reserve.
use mm_core::{
    engine::{AccountHealth, Config, Engine, Event, WAL_BUDGET_HALT, Work},
    joint::{compile::Program, qvi_runtime::mode_signature},
    journal::{Class, Journal},
};
use std::{collections::BTreeMap, path::Path};

const MAXIMUM: u64 = 64 * 1024;
const SOFT: u64 = 24 * 1024;
const RESERVED: u64 = 8 * 1024;
/// Record capacity; the halt latches one maximum frame before the watermark.
const RECORD: usize = 8 * 1024;

fn config() -> Config {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let mut config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    // The byte arithmetic below was laid out on this record size, and on a
    // genesis record without the example's fee schedule.
    config.safety_policy.health_ttl_ms = 1000;
    config.contract.fee_schedule = None;
    config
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

fn mark(receive_ns: u64) -> Event {
    Event::OfficialMark(mm_core::facts::OfficialMark {
        price_atoms: 500,
        receive_ns,
    })
}

fn length(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

fn reconciled(path: &Path) -> Engine {
    let mut engine = Engine::create(path, config(), RECORD).unwrap();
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
    engine
}

fn artifact(engine: &Engine) -> mm_core::joint::qvi_runtime::Artifact {
    let mut program: Program =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    program.identity = engine.state().config.contract.identity.clone();
    program.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    program.compile().unwrap().artifact
}

fn payloads(path: &Path) -> Vec<serde_json::Value> {
    Journal::read(path, 1_000_000)
        .unwrap()
        .into_iter()
        .map(|record| record.payload)
        .collect()
}

#[test]
fn engine_classifies_market_data_risk_and_halts() {
    let dir = tempfile::tempdir().unwrap();
    let engine = reconciled(&dir.path().join("core.wal"));
    let identity = engine.state().config.contract.identity.clone();
    let frame = |source: &str, facts| mm_core::input::Frame {
        run_id: "test".into(),
        identity: identity.clone(),
        source: source.into(),
        sequence: 2,
        receive_ns: 1,
        wall_time_ns: 1,
        exchange_time_ns: None,
        evidence_hash: "a".repeat(64),
        facts,
        delivered: None,
        continuous: None,
    };
    let public = vec![mm_core::input::Fact::OfficialMark(
        mm_core::facts::OfficialMark {
            price_atoms: 500,
            receive_ns: 1,
        },
    )];
    let cases = [
        (mark(1), Class::Routine),
        (
            Event::EvidenceApplied {
                frame: Box::new(frame("public_book", public.clone())),
                applied_ns: 1,
                public_transport: false,
            },
            Class::Routine,
        ),
        // Private provenance or any private fact keeps a frame in the reserve.
        (
            Event::EvidenceApplied {
                frame: Box::new(frame("private/orders", public)),
                applied_ns: 1,
                public_transport: false,
            },
            Class::Safety,
        ),
        (
            Event::EvidenceFrame(Box::new(frame(
                "public_book",
                vec![mm_core::input::Fact::Cash {
                    id: "c".into(),
                    delta: 1,
                    residual: 0,
                    capital: false,
                }],
            ))),
            Class::Safety,
        ),
        (Event::Trip { reason: "x".into() }, Class::Safety),
        (Event::Health(health()), Class::Safety),
        (
            Event::ClearTrip {
                reason: "x".into(),
                reconciliation_hash: "h".into(),
            },
            Class::Safety,
        ),
        // Clearing the budget halt would re-enable risk.
        (
            Event::ClearTrip {
                reason: WAL_BUDGET_HALT.into(),
                reconciliation_hash: "h".into(),
            },
            Class::Risk,
        ),
        (
            Event::InstallContinuous {
                artifact: Box::new(artifact(&engine)),
                risk_resources: vec![],
            },
            Class::Risk,
        ),
    ];
    for (index, (event, class)) in cases.iter().enumerate() {
        assert_eq!(engine.journal_class(event), *class, "case {index}");
    }
}

#[test]
fn soft_watermark_latches_halt_refuses_risk_and_keeps_reserve_for_safety() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("core.wal");
    let mut engine = reconciled(&path);
    engine.set_journal_maximum_bytes(MAXIMUM).unwrap();
    engine.set_journal_reserves(SOFT, RESERVED).unwrap();
    let artifact = artifact(&engine);

    // While a maximum-size Risk record still fits nothing changes.
    let latch = MAXIMUM - SOFT - RECORD as u64 - 36;
    let mut clock = 1;
    while length(&path) <= latch {
        assert!(!engine.state().halted.contains(WAL_BUDGET_HALT));
        engine.apply(mark(clock)).unwrap();
        clock += 1;
    }
    // The halt latches before the watermark itself, so no Risk record is ever
    // refused for budget while risk is still enabled.
    assert!(length(&path) <= MAXIMUM - SOFT);

    // The next event is preceded by a durable halt.
    let before = payloads(&path).len();
    engine.apply(mark(clock)).unwrap();
    clock += 1;
    assert!(engine.state().halted.contains(WAL_BUDGET_HALT));
    let rows = payloads(&path);
    assert_eq!(rows.len(), before + 2);
    assert_eq!(
        rows[before],
        serde_json::json!({"Trip": {"reason": WAL_BUDGET_HALT}})
    );
    // The scheduler turns to the exit path.
    assert!(matches!(
        engine.next_work(clock, 1).unwrap(),
        Work::Emergency { .. }
    ));

    // Past the watermark itself Risk is refused without writing anything.
    while length(&path) <= MAXIMUM - SOFT {
        engine.apply(mark(clock)).unwrap();
        clock += 1;
    }
    let size = length(&path);
    let refused = engine
        .install_continuous(artifact.clone(), vec![])
        .unwrap_err();
    assert!(refused.contains("soft"), "{refused}");
    assert_eq!(length(&path), size);

    // Routine records continue until the safety reserve.
    let refused = loop {
        let size = length(&path);
        match engine.apply(mark(clock)) {
            Ok(_) => clock += 1,
            Err(refused) => {
                assert_eq!(length(&path), size);
                break refused;
            }
        }
    };
    assert!(refused.contains("reserve"), "{refused}");
    assert!(length(&path) <= MAXIMUM - RESERVED);

    // Halt records may use the reserve.
    let mut admitted = 0;
    let refused = loop {
        let size = length(&path);
        let event = Event::Trip {
            reason: format!("operator_{admitted}"),
        };
        match engine.apply(event) {
            Ok(_) => admitted += 1,
            Err(refused) => {
                assert_eq!(length(&path), size);
                break refused;
            }
        }
    };
    assert_eq!(refused, "journal total byte budget exceeded");
    assert!(admitted >= 16, "reserve admitted only {admitted} records");
    assert!(length(&path) <= MAXIMUM);

    // At the hard limit every class is refused and the writer stays usable.
    let size = length(&path);
    assert!(engine.apply(mark(clock)).is_err());
    assert!(
        engine
            .apply(Event::Trip {
                reason: "final".into()
            })
            .is_err()
    );
    assert_eq!(length(&path), size);
    drop(engine);

    // The halt is durable. Resuming appends its own record before any
    // budget is set, and a budget the journal already exceeds is refused
    // explicitly rather than silently re-opened. Whether the old budget is
    // the one refused depends on whether that record still fitted in the few
    // bytes the last refused record left, so the check is on the bytes.
    let mut engine = Engine::resume(&path, RECORD).unwrap();
    assert!(engine.state().halted.contains(WAL_BUDGET_HALT));
    let held = length(&path);
    assert!(held > size, "resume appended nothing");
    assert_eq!(
        engine.set_journal_maximum_bytes(MAXIMUM).is_err(),
        held > MAXIMUM
    );
    assert_eq!(
        engine.set_journal_maximum_bytes(held - 1).unwrap_err(),
        "journal already exceeds byte budget"
    );
    engine
        .set_journal_maximum_bytes(MAXIMUM + RESERVED)
        .unwrap();
    engine.set_journal_reserves(SOFT, RESERVED).unwrap();
    assert!(engine.install_continuous(artifact, vec![]).is_err());
    engine
        .apply(Event::Trip {
            reason: "after_resume".into(),
        })
        .unwrap();
}

#[test]
fn reserves_without_budget_or_out_of_order_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("core.wal"), config(), 1_000_000).unwrap();
    assert!(engine.set_journal_reserves(SOFT, RESERVED).is_err());
    engine.set_journal_maximum_bytes(MAXIMUM).unwrap();
    assert!(engine.set_journal_reserves(RESERVED, SOFT).is_err());
    assert!(engine.set_journal_reserves(MAXIMUM + 1, RESERVED).is_err());
    engine.set_journal_reserves(SOFT, RESERVED).unwrap();
    assert!(engine.set_journal_maximum_bytes(SOFT - 1).is_err());
}
