use binance_mm::{
    book::Book,
    ledger::Trade,
    orders::Pending,
    risk::RiskMandate,
    runtime::{CommandOutcome, CommandReceipt, Config, DurableEngine, Event},
    safety::{EmergencyStep, ExitRules, Health, Policy, Reservation, emergency_step},
};
use binance_protocol::{DepthDelta, DepthSnapshot, Units};
fn config() -> Config {
    Config {
        symbol: "TESTUSDC".into(),
        initial_cash: 1_000_000,
        mandate: RiskMandate {
            capital_product_atoms: 1_000_000,
            protected_product_atoms: 900_000,
            maximum_loss_product_atoms: 100_000,
            max_absolute_quantity_atoms: 100,
            experiment_loss_product_atoms: 1000,
            provenance: "synthetic mandate".into(),
        },
        rule_version: 1,
        maximum_orders: 8,
        accounting: None,
    }
}
fn health(now: u64) -> Health {
    Health {
        observed_at_ms: now,
        public_valid_until_ms: now + 1000,
        private_valid_until_ms: now + 1000,
        strategy_valid_until_ms: now + 1000,
        account_valid_until_ms: now + 1000,
        transport_valid_until_ms: now + 1000,
        book_epoch: 1,
        book_sequence: 10,
        mark: 100,
        rules_version: 1,
        isolated_equity: 100_000,
        maintenance_and_exit: 1000,
        free_margin: 50_000,
    }
}
fn engine(path: &std::path::Path) -> DurableEngine {
    let mut e = DurableEngine::create(path, config(), 10000).unwrap();
    e.apply(Event::SafetyInstall {
        policy: Policy {
            provenance: "synthetic timing contract".into(),
            health_ttl_ms: 1000,
            countdown_ms: 500,
            delivery_budget_ms: 50,
        },
    })
    .unwrap();
    e.apply(Event::SafetyHealth {
        health: health(100),
    })
    .unwrap();
    e.apply(Event::DeadmanRequest { now_ms: 100 }).unwrap();
    e.apply(Event::DeadmanConfirmed {
        now_ms: 101,
        generation: 1,
        countdown_ms: 500,
    })
    .unwrap();
    e
}
fn reserve(id: &str, loss: i128, margin: i128) -> Event {
    Event::ReserveRisk {
        client_id: id.into(),
        reservation: Reservation {
            loss,
            margin,
            experiment: 0,
        },
    }
}
fn prepare(id: &str, side: i64, total: i64) -> Event {
    Event::Prepare {
        client_id: id.into(),
        side,
        total,
        rule_version: 1,
    }
}
fn send(id: &str, now: u64) -> Event {
    Event::SendAttemptAt {
        client_id: id.into(),
        now_ms: now,
    }
}
fn confirm(id: &str, generation: u64, total: i64, filled: i64, terminal: bool) -> Event {
    Event::CommandResult {
        client_id: id.into(),
        receipt: CommandReceipt {
            generation,
            outcome: CommandOutcome::Confirmed {
                total,
                filled,
                terminal,
            },
            evidence: "synthetic authoritative response".into(),
        },
    }
}
fn rules() -> ExitRules {
    ExitRules {
        version: 1,
        minimum: 1,
        maximum: 25,
        lot: 1,
        reduce_only_market_verified: true,
    }
}
#[test]
fn each_health_failure_blocks_new_risk_and_deadman_but_not_cancellation() {
    for failure in 0..8 {
        let d = tempfile::tempdir().unwrap();
        let mut e = engine(&d.path().join("wal"));
        e.apply(reserve("a", 100, 10)).unwrap();
        e.apply(prepare("a", 1, 40)).unwrap();
        e.apply(send("a", 102)).unwrap();
        e.apply(confirm("a", 1, 40, 0, false)).unwrap();
        let mut h = health(103);
        match failure {
            0 => h.public_valid_until_ms = 103,
            1 => h.private_valid_until_ms = 103,
            2 => h.strategy_valid_until_ms = 103,
            3 => h.account_valid_until_ms = 103,
            4 => h.transport_valid_until_ms = 103,
            5 => h.isolated_equity = 999,
            6 => h.rules_version = 2,
            _ => h.book_sequence = 0,
        }
        e.apply(Event::SafetyHealth { health: h }).unwrap();
        assert!(
            e.apply(Event::DeadmanRequest { now_ms: 104 }).is_err(),
            "fault={failure}"
        );
        e.apply(reserve("b", 100, 10)).ok();
        assert!(e.apply(prepare("b", -1, 40)).is_err());
        e.apply(Event::BeginCancel {
            client_id: "a".into(),
        })
        .unwrap();
        e.apply(send("a", 104)).unwrap();
        assert_eq!(e.state().orders["a"].remaining_bound(), 40);
    }
}
#[test]
fn send_rechecks_time_deadman_and_clock_regression() {
    let d = tempfile::tempdir().unwrap();
    let mut e = engine(&d.path().join("wal"));
    e.apply(reserve("a", 100, 10)).unwrap();
    e.apply(prepare("a", 1, 40)).unwrap();
    assert!(
        e.apply(Event::SendAttempt {
            client_id: "a".into()
        })
        .is_err()
    );
    assert!(e.apply(send("a", 99)).is_err());
    // Prepared while armed; by actual send the conservative deadman horizon expired.
    assert!(e.apply(send("a", 550)).is_err());
    assert!(!e.state().sent["a"]);
    assert!(e.apply(send("a", 102)).is_err());
    // A fresh health/renewal cycle can grant a new permit, without rewinding.
    e.apply(Event::SafetyHealth {
        health: health(600),
    })
    .unwrap();
    e.apply(Event::DeadmanRequest { now_ms: 600 }).unwrap();
    e.apply(Event::DeadmanConfirmed {
        now_ms: 601,
        generation: 2,
        countdown_ms: 500,
    })
    .unwrap();
    e.apply(send("a", 602)).unwrap();
    e.apply(Event::Timeout {
        client_id: "a".into(),
    })
    .unwrap();
    assert!(e.apply(send("a", 603)).is_err());
    assert_eq!(e.state().orders["a"].remaining_bound(), 40);
}
#[test]
fn deadman_unknown_wrong_ack_and_restart_never_authorize() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("wal");
    let mut e = engine(&path);
    e.apply(Event::DeadmanRequest { now_ms: 120 }).unwrap();
    assert!(!e.state().safety.as_ref().unwrap().armed());
    assert!(e.apply(Event::DeadmanRequest { now_ms: 121 }).is_err());
    assert!(
        e.apply(Event::DeadmanConfirmed {
            now_ms: 122,
            generation: 1,
            countdown_ms: 500
        })
        .is_err()
    );
    assert!(
        e.apply(Event::DeadmanConfirmed {
            now_ms: 122,
            generation: 2,
            countdown_ms: 0
        })
        .is_err()
    );
    assert!(
        e.apply(Event::DeadmanConfirmed {
            now_ms: 170,
            generation: 2,
            countdown_ms: 500
        })
        .is_err()
    );
    drop(e);
    let mut e = DurableEngine::resume(&path, 10000).unwrap();
    assert!(!e.state().safety.as_ref().unwrap().armed());
    assert!(e.apply(Event::DeadmanRequest { now_ms: 1 }).is_err());
    assert!(
        e.apply(Event::DeadmanConfirmed {
            now_ms: 2,
            generation: 2,
            countdown_ms: 500
        })
        .is_err()
    );
}
#[test]
fn shared_risk_reservations_unknowns_and_consumed_budgets_do_not_reset() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("wal");
    let mut e = engine(&path);
    e.apply(reserve("a", 60_000, 30_000)).unwrap();
    assert!(e.apply(reserve("b", 60_000, 10)).is_err());
    assert!(e.apply(reserve("b", 10, 30_000)).is_err());
    e.apply(prepare("a", 1, 40)).unwrap();
    e.apply(send("a", 102)).unwrap();
    e.apply(Event::Timeout {
        client_id: "a".into(),
    })
    .unwrap();
    assert!(
        e.apply(Event::ReleaseRisk {
            client_id: "a".into()
        })
        .is_err()
    );
    e.apply(Event::ChargeExperiment {
        id: "trial-1".into(),
        loss: 1000,
    })
    .unwrap();
    e.apply(Event::ChargeExperiment {
        id: "trial-1".into(),
        loss: 1000,
    })
    .unwrap();
    assert!(
        e.apply(Event::ChargeExperiment {
            id: "trial-1".into(),
            loss: 999
        })
        .is_err()
    );
    e.apply(Event::Cash {
        id: "loss".into(),
        delta: -90_000,
    })
    .unwrap();
    e.apply(Event::SafetyHealth {
        health: health(103),
    })
    .unwrap();
    assert!(e.apply(prepare("b", 1, 1)).is_err());
    e.apply(Event::Cash {
        id: "profit".into(),
        delta: 90_000,
    })
    .unwrap();
    e.apply(Event::SafetyHealth {
        health: health(104),
    })
    .unwrap();
    assert_eq!(e.state().safety.as_ref().unwrap().consumed_loss, 90_000);
    drop(e);
    let e = DurableEngine::resume(&path, 10000).unwrap();
    let s = e.state().safety.as_ref().unwrap();
    assert_eq!(s.consumed_loss, 90_000);
    assert_eq!(s.consumed_experiment, 1000);
    assert_eq!(s.reservations["a"].loss, 60_000);
}
#[test]
fn emergency_ignores_strategy_and_deadman_but_never_duplicates_unknown_exit() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("wal");
    let mut e = engine(&path);
    e.apply(reserve("a", 1000, 100)).unwrap();
    e.apply(prepare("a", 1, 40)).unwrap();
    e.apply(send("a", 102)).unwrap();
    e.apply(Event::SafetyTrip {
        reason: "strategy watchdog expired".into(),
    })
    .unwrap();
    assert_eq!(
        emergency_step(e.state(), &rules()).unwrap(),
        EmergencyStep::Reconcile {
            client_id: "a".into()
        }
    );
    e.apply(Event::Trade {
        client_id: "a".into(),
        trade: Trade {
            symbol: "TESTUSDC".into(),
            id: 1,
            side: 1,
            quantity: 40,
            price: 100,
            fee: Some(0),
        },
    })
    .unwrap();
    e.apply(confirm("a", 1, 40, 40, true)).unwrap();
    assert_eq!(
        emergency_step(e.state(), &rules()).unwrap(),
        EmergencyStep::ReduceOnlyMarket {
            side: -1,
            quantity: 25
        }
    );
    e.apply(Event::PrepareReduce {
        client_id: "exit-1".into(),
        rules: rules(),
    })
    .unwrap();
    e.apply(send("exit-1", 5000)).unwrap();
    drop(e); // Crash after durable send and before ACK: cannot retry the target.
    let mut e = DurableEngine::resume(&path, 10000).unwrap();
    assert_eq!(e.state().orders["exit-1"].pending, Pending::UnknownPlace);
    assert!(e.apply(send("exit-1", 1)).is_err());
    assert!(
        e.apply(Event::PrepareReduce {
            client_id: "exit-2".into(),
            rules: rules()
        })
        .is_err()
    );
    e.apply(Event::Trade {
        client_id: "exit-1".into(),
        trade: Trade {
            symbol: "TESTUSDC".into(),
            id: 2,
            side: -1,
            quantity: 10,
            price: 99,
            fee: None,
        },
    })
    .unwrap();
    e.apply(confirm("exit-1", 1, 25, 10, true)).unwrap();
    assert_eq!(e.state().ledger.position, 30);
    assert_eq!(
        emergency_step(e.state(), &rules()).unwrap(),
        EmergencyStep::ReduceOnlyMarket {
            side: -1,
            quantity: 25
        }
    );
    e.apply(Event::PrivateFault {
        reason: "position evidence conflict".into(),
    })
    .unwrap();
    assert!(matches!(
        emergency_step(e.state(), &rules()).unwrap(),
        EmergencyStep::Blocked(_)
    ));
}
#[test]
fn l2_gap_trips_permit_and_cannot_be_healed_by_strategy_heartbeat() {
    let d = tempfile::tempdir().unwrap();
    let mut e = engine(&d.path().join("wal"));
    let mut book = Book::new(
        "TESTUSDC".into(),
        Units {
            price_decimals: 0,
            quantity_decimals: 0,
            tick: 1,
            lot: 1,
        },
    )
    .unwrap();
    book.snapshot(
        1,
        DepthSnapshot {
            last_update_id: 10,
            bids: vec![["99".into(), "10".into()]],
            asks: vec![["101".into(), "10".into()]],
        },
    )
    .unwrap();
    let mut delta = DepthDelta {
        e: "depthUpdate".into(),
        s: "TESTUSDC".into(),
        first: 9,
        u: 10,
        pu: 8,
        event_ms: 0,
        transaction_ms: 0,
        b: vec![],
        a: vec![],
    };
    book.apply(1, &delta).unwrap();
    e.observe_health(&book, health(102)).unwrap();
    delta.first = 12;
    delta.u = 12;
    delta.pu = 11;
    assert!(book.apply(1, &delta).is_err());
    e.observe_health(&book, health(103)).unwrap();
    assert!(
        e.state()
            .safety
            .as_ref()
            .unwrap()
            .emergency_reason
            .is_some()
    );
    e.apply(Event::SafetyHealth {
        health: health(104),
    })
    .unwrap();
    assert!(e.apply(Event::DeadmanRequest { now_ms: 105 }).is_err());
    assert!(e.apply(prepare("a", 1, 1)).is_err());
}

#[test]
fn ledger_overflow_and_conflicting_late_fees_are_atomic() {
    use binance_mm::ledger::Ledger;
    let mut ledger = Ledger::new("TESTUSDC".into(), i128::MIN);
    let t = Trade {
        symbol: "TESTUSDC".into(),
        id: 1,
        side: 1,
        quantity: 1,
        price: 1,
        fee: None,
    };
    let before = ledger.clone();
    assert!(ledger.trade(t.clone()).is_err());
    assert_eq!(ledger, before);
    let mut ledger = Ledger::new("TESTUSDC".into(), 1000);
    ledger.trade(t.clone()).unwrap();
    let mut full = t.clone();
    full.fee = Some(3);
    ledger.trade(full.clone()).unwrap();
    let before = ledger.clone();
    full.fee = Some(4);
    assert!(ledger.trade(full).is_err());
    assert_eq!(ledger, before);
    assert_eq!(ledger.trade(t).unwrap(), 0);
    assert_eq!(ledger.position, 1);
    assert_eq!(ledger.cash_product_atoms, 996);
}

#[test]
fn every_crash_cut_in_a_send_record_either_rejects_wal_or_preserves_unknown() {
    use binance_mm::journal::Journal;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("source");
    let copy = d.path().join("cut");
    let mut e = DurableEngine::create(&path, config(), 10000).unwrap();
    e.apply(prepare("a", 1, 40)).unwrap();
    let prefix_len = std::fs::metadata(&path).unwrap().len() as usize;
    e.apply(Event::SendAttempt {
        client_id: "a".into(),
    })
    .unwrap();
    drop(e);
    let bytes = std::fs::read(&path).unwrap();
    for cut in prefix_len + 1..bytes.len() {
        std::fs::write(&copy, &bytes[..cut]).unwrap();
        assert!(Journal::read(&copy, 10000).is_err(), "cut={cut}");
        assert!(DurableEngine::resume(&copy, 10000).is_err(), "cut={cut}");
        assert_eq!(std::fs::read(&copy).unwrap(), &bytes[..cut]);
    }
    let state = DurableEngine::recover(&path, 10000).unwrap();
    assert_eq!(state.orders["a"].pending, Pending::UnknownPlace);
    assert_eq!(state.orders["a"].remaining_bound(), 40);
}

#[test]
fn emergency_dust_unverified_capability_and_external_position_fail_closed() {
    let d = tempfile::tempdir().unwrap();
    let mut e = engine(&d.path().join("wal"));
    e.apply(reserve("a", 1000, 100)).unwrap();
    e.apply(prepare("a", -1, 3)).unwrap();
    e.apply(send("a", 102)).unwrap();
    e.apply(Event::Trade {
        client_id: "a".into(),
        trade: Trade {
            symbol: "TESTUSDC".into(),
            id: 1,
            side: -1,
            quantity: 3,
            price: 100,
            fee: Some(0),
        },
    })
    .unwrap();
    e.apply(confirm("a", 1, 3, 3, true)).unwrap();
    assert_eq!(
        emergency_step(e.state(), &rules()).unwrap(),
        EmergencyStep::ReduceOnlyMarket {
            side: 1,
            quantity: 3
        }
    );
    let mut r = rules();
    r.reduce_only_market_verified = false;
    assert!(matches!(
        emergency_step(e.state(), &r).unwrap(),
        EmergencyStep::Blocked(_)
    ));
    r.reduce_only_market_verified = true;
    r.minimum = 5;
    r.lot = 5;
    assert!(matches!(
        emergency_step(e.state(), &r).unwrap(),
        EmergencyStep::Blocked(_)
    ));
    e.apply(Event::PrivateFault {
        reason: "unknown external position".into(),
    })
    .unwrap();
    assert!(matches!(
        emergency_step(e.state(), &rules()).unwrap(),
        EmergencyStep::Blocked(_)
    ));
}
