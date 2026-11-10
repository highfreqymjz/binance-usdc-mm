use binance_mm::{
    request_budget::{AttemptState, CounterSnapshot, Limit, TimeRange},
    runtime::{Config, DurableEngine, Event},
    safety::{Health, Policy, Reservation},
    transport::{SendClock, Sender, WireIntent, dispatch},
};
use binance_protocol::{Result, Units, rules::LimitRules};
use std::{collections::BTreeMap, path::PathBuf};
fn rules() -> LimitRules {
    LimitRules {
        symbol: "TESTUSDC".into(),
        version: 1,
        units: Units {
            price_decimals: 0,
            quantity_decimals: 0,
            tick: 1,
            lot: 1,
        },
        min_price: 1,
        max_price: 1000,
        min_quantity: 1,
        max_quantity: 100,
        min_notional_product_atoms: 1,
    }
}
fn engine(path: &std::path::Path) -> DurableEngine {
    let mut c: Config =
        serde_json::from_str(include_str!("../fixtures/lifecycle-config.json")).unwrap();
    c.accounting = Some(binance_mm::runtime::Accounting {
        units: rules().units,
        money_scale: 0,
        fee_asset: "USDC".into(),
    });
    let mut e = DurableEngine::create(path, c, 20000).unwrap();
    e.apply(Event::RequestLimits {
        version: 1,
        limits: BTreeMap::from([(
            "account".into(),
            Limit {
                window_ms: 1000,
                capacity: 10,
            },
        )]),
        command_costs: ["place", "cancel", "amend", "reduce"]
            .map(|k| (k.into(), BTreeMap::from([("account".into(), 1)])))
            .into(),
        maximum_reservations: 20,
        maximum_windows: 10,
    })
    .unwrap();
    e.apply(Event::RequestCounters {
        time: TimeRange {
            lower_ms: 100,
            upper_ms: 100,
        },
        snapshots: vec![CounterSnapshot {
            dimension: "account".into(),
            window_start_ms: 0,
            used: 0,
        }],
    })
    .unwrap();
    e.apply(Event::SafetyInstall {
        policy: Policy {
            provenance: "synthetic gate test".into(),
            health_ttl_ms: 1000,
            countdown_ms: 500,
            delivery_budget_ms: 50,
        },
    })
    .unwrap();
    e.apply(Event::SafetyHealth {
        health: Health {
            observed_at_ms: 100,
            public_valid_until_ms: 1000,
            private_valid_until_ms: 1000,
            strategy_valid_until_ms: 1000,
            account_valid_until_ms: 1000,
            transport_valid_until_ms: 1000,
            book_epoch: 1,
            book_sequence: 10,
            mark: 100,
            rules_version: 1,
            isolated_equity: 100000,
            maintenance_and_exit: 1000,
            free_margin: 50000,
        },
    })
    .unwrap();
    e.apply(Event::DeadmanRequest { now_ms: 100 }).unwrap();
    e.apply(Event::DeadmanConfirmed {
        now_ms: 101,
        generation: 1,
        countdown_ms: 500,
    })
    .unwrap();
    e.apply(Event::ReserveRisk {
        client_id: "quote".into(),
        reservation: Reservation {
            loss: 100,
            experiment: 0,
            margin: 100,
        },
    })
    .unwrap();
    e.apply(Event::Prepare {
        client_id: "quote".into(),
        side: 1,
        total: 1,
        rule_version: 1,
    })
    .unwrap();
    e.apply(Event::WirePrepared {
        client_id: "quote".into(),
        generation: 1,
        price: Some(99),
        rules: rules(),
    })
    .unwrap();
    e
}
struct Probe {
    path: PathBuf,
    calls: usize,
    fail: bool,
}
impl Sender for Probe {
    fn maximum_write_delay_ms(&self) -> u64 {
        0
    }
    fn send(&mut self, intent: &WireIntent) -> Result<()> {
        self.calls += 1;
        let state = DurableEngine::recover(&self.path, 20000)?;
        assert_eq!(state.sent.get("quote"), Some(&true));
        let r = &state.requests.as_ref().unwrap().budget.reservations["command/quote/1"];
        assert_eq!(r.state, AttemptState::Unknown);
        assert_eq!(intent.parameters["quantity"], "1");
        assert_eq!(intent.parameters["price"], "99");
        assert_eq!(intent.parameters["timeInForce"], "GTX");
        if self.fail {
            Err("simulated socket failure".into())
        } else {
            Ok(())
        }
    }
}
fn clock() -> SendClock {
    SendClock {
        now_ms: 102,
        server_time: TimeRange {
            lower_ms: 102,
            upper_ms: 110,
        },
        request_version: 1,
    }
}
#[test]
fn socket_observes_one_durable_intent_and_atomic_request_debit() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut e = engine(&p);
    let mut s = Probe {
        path: p,
        calls: 0,
        fail: false,
    };
    dispatch(&mut e, "quote", 1, clock(), &mut s).unwrap();
    assert!(dispatch(&mut e, "quote", 1, clock(), &mut s).is_err());
    assert_eq!(s.calls, 1);
    assert!(
        e.apply(Event::SendAttemptAt {
            client_id: "quote".into(),
            now_ms: 103
        })
        .is_err()
    );
}
#[test]
fn transport_failure_keeps_unknown_debit_and_restart_invalidates_readiness() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut e = engine(&p);
    let mut s = Probe {
        path: p.clone(),
        calls: 0,
        fail: true,
    };
    assert!(dispatch(&mut e, "quote", 1, clock(), &mut s).is_err());
    assert_eq!(
        e.state().requests.as_ref().unwrap().budget.reservations["command/quote/1"].state,
        AttemptState::Unknown
    );
    drop(e);
    let mut resumed = DurableEngine::resume(&p, 20000).unwrap();
    assert!(!resumed.state().requests.as_ref().unwrap().budget.ready);
    assert!(dispatch(&mut resumed, "quote", 1, clock(), &mut s).is_err());
    assert_eq!(s.calls, 1);
}
#[test]
fn denied_send_rolls_back_quota_and_never_calls_socket() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut e = engine(&p);
    e.apply(Event::RequestCooldown {
        until_server_ms: 1000,
    })
    .unwrap();
    let before = serde_json::to_vec(e.state()).unwrap();
    let mut s = Probe {
        path: p,
        calls: 0,
        fail: false,
    };
    assert!(dispatch(&mut e, "quote", 1, clock(), &mut s).is_err());
    assert_eq!(s.calls, 0);
    assert_eq!(before, serde_json::to_vec(e.state()).unwrap());
    assert!(
        e.apply(Event::WirePrepared {
            client_id: "quote".into(),
            generation: 1,
            price: Some(98),
            rules: rules()
        })
        .is_err()
    );
}

#[test]
fn permit_expiring_during_bounded_transport_never_reaches_socket() {
    struct Slow;
    impl Sender for Slow {
        fn maximum_write_delay_ms(&self) -> u64 {
            5000
        }
        fn send(&mut self, _: &WireIntent) -> Result<()> {
            panic!("expired permit reached transport")
        }
    }
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut e = engine(&p);
    assert!(dispatch(&mut e, "quote", 1, clock(), &mut Slow).is_err());
    assert_eq!(
        e.state().requests.as_ref().unwrap().budget.reservations["command/quote/1"].state,
        AttemptState::Unknown
    );
}
#[test]
fn confirmed_command_resolves_transport_accounting_without_refund() {
    use binance_mm::runtime::{CommandOutcome, CommandReceipt};
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut e = engine(&p);
    let mut s = Probe {
        path: p,
        calls: 0,
        fail: false,
    };
    dispatch(&mut e, "quote", 1, clock(), &mut s).unwrap();
    e.apply(Event::CommandResult {
        client_id: "quote".into(),
        receipt: CommandReceipt {
            generation: 1,
            outcome: CommandOutcome::Confirmed {
                total: 1,
                filled: 0,
                terminal: false,
            },
            evidence: "synthetic authoritative order evidence".into(),
        },
    })
    .unwrap();
    let b = &e.state().requests.as_ref().unwrap().budget;
    assert_eq!(
        b.reservations["command/quote/1"].state,
        AttemptState::Resolved
    );
    assert_eq!(b.usage["account"][&0].upper_bound().unwrap(), 1);
    e.apply(Event::RequestRetire {
        time: TimeRange {
            lower_ms: 2000,
            upper_ms: 2000,
        },
    })
    .unwrap();
    assert!(
        e.state()
            .requests
            .as_ref()
            .unwrap()
            .budget
            .reservations
            .is_empty()
    );
    e.apply(Event::BeginCancel {
        client_id: "quote".into(),
    })
    .unwrap();
    e.apply(Event::WirePrepared {
        client_id: "quote".into(),
        generation: 2,
        price: None,
        rules: rules(),
    })
    .unwrap();
    assert_eq!(e.state().wire_intents["quote"].method, "DELETE");
    assert_eq!(
        e.state().wire_intents["quote"].parameters["origClientOrderId"],
        "quote"
    );
}
