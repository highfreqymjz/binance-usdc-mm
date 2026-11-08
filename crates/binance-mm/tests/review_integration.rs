use binance_mm::{
    orders::exposure_of,
    request_budget::{Costs, CounterSnapshot, Limit, Purpose, RequestBudget, TimeRange},
    runtime::{CommandOutcome, CommandReceipt, Config, Event, State},
    safety::Policy,
};
use std::collections::BTreeMap;
fn state() -> State {
    let config: Config =
        serde_json::from_str(include_str!("../../../examples/lifecycle-config.json")).unwrap();
    State::new(config).unwrap()
}
fn result(id: &str, generation: u64, outcome: CommandOutcome) -> Event {
    Event::CommandResult {
        client_id: id.into(),
        receipt: CommandReceipt {
            generation,
            outcome,
            evidence: "synthetic reviewed receipt".into(),
        },
    }
}
fn active_matches_all(s: &State) {
    let all: Vec<_> = s
        .orders
        .iter()
        .filter(|(_, o)| !o.terminal)
        .map(|(id, _)| id.clone())
        .collect();
    let active: Vec<_> = s.active_orders().map(|(id, _)| id.clone()).collect();
    assert_eq!(all, active);
    assert_eq!(
        exposure_of(s.ledger.position, s.orders.values()).unwrap(),
        exposure_of(s.ledger.position, s.active_orders().map(|(_, o)| o)).unwrap()
    );
}
#[test]
fn persistent_state_roundtrip_preserves_safety_generations_and_receipts() {
    let mut s = state();
    s.apply(&Event::SafetyInstall {
        policy: Policy {
            provenance: "synthetic integration".into(),
            health_ttl_ms: 100,
            countdown_ms: 1000,
            delivery_budget_ms: 10,
        },
    })
    .unwrap();
    s.apply(&Event::SafetyTrip {
        reason: "review roundtrip".into(),
    })
    .unwrap();
    s.command_generations.insert("synthetic".into(), 4);
    s.command_receipts.insert(
        "synthetic".into(),
        CommandReceipt {
            generation: 4,
            outcome: CommandOutcome::Rejected,
            evidence: "synthetic receipt".into(),
        },
    );
    s.reduce_only_orders.insert("synthetic".into());
    let wire = serde_json::to_vec(&s).unwrap();
    let restored: State = serde_json::from_slice(&wire).unwrap();
    assert_eq!(wire, serde_json::to_vec(&restored).unwrap());
    assert_eq!(
        restored.safety.unwrap().emergency_reason.as_deref(),
        Some("review roundtrip")
    );
    assert_eq!(restored.command_generations["synthetic"], 4);
}
#[test]
fn every_new_terminal_command_transition_updates_active_index() {
    let mut s = state();
    for id in ["rejected", "cancelled"] {
        s.apply(&Event::Prepare {
            client_id: id.into(),
            side: 1,
            total: 10,
            rule_version: 1,
        })
        .unwrap();
        s.apply(&Event::SendAttempt {
            client_id: id.into(),
        })
        .unwrap();
        active_matches_all(&s);
        if id == "rejected" {
            s.apply(&result(id, 1, CommandOutcome::Rejected)).unwrap();
        } else {
            s.apply(&result(
                id,
                1,
                CommandOutcome::Confirmed {
                    total: 10,
                    filled: 0,
                    terminal: false,
                },
            ))
            .unwrap();
            s.apply(&Event::BeginCancel {
                client_id: id.into(),
            })
            .unwrap();
            s.apply(&Event::SendAttempt {
                client_id: id.into(),
            })
            .unwrap();
            s.apply(&result(
                id,
                2,
                CommandOutcome::Confirmed {
                    total: 10,
                    filled: 0,
                    terminal: true,
                },
            ))
            .unwrap();
        }
        active_matches_all(&s);
        let restored: State = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        active_matches_all(&restored);
    }
    assert_eq!(s.active_orders().count(), 0);
}
#[test]
fn malformed_restored_budget_cannot_omit_debits_or_window_dimensions() {
    let mut b = RequestBudget::new(
        1,
        BTreeMap::from([(
            "ip".into(),
            Limit {
                window_ms: 1000,
                capacity: 10,
            },
        )]),
        10,
        3,
    )
    .unwrap();
    let t = TimeRange {
        lower_ms: 0,
        upper_ms: 0,
    };
    let counters = vec![CounterSnapshot {
        dimension: "ip".into(),
        window_start_ms: 0,
        used: 0,
    }];
    b.reconcile(t, &counters).unwrap();
    b.reserve(
        "q",
        1,
        Costs::from([("ip".into(), 5)]),
        TimeRange {
            lower_ms: 0,
            upper_ms: 100,
        },
        Purpose::Safety,
    )
    .unwrap();
    for case in 0..4 {
        let mut json = serde_json::to_value(&b).unwrap();
        match case {
            0 => json["usage"] = serde_json::json!({}),
            1 => json["reservations"]["q"]["windows"] = serde_json::json!({}),
            2 => json["reservations"]["q"]["costs"] = serde_json::json!({"unknown":5}),
            _ => json["limits"]["ip"]["window_ms"] = serde_json::json!(0),
        }
        let mut restored: RequestBudget = serde_json::from_value(json).unwrap();
        assert!(restored.reconcile(t, &counters).is_err(), "case={case}");
        assert!(!restored.ready);
    }
}
#[test]
fn zero_jump_ctmc_cannot_return_infinite_reward_as_success() {
    use binance_mm::joint::ctmc::SparseGenerator;
    let generator = SparseGenerator {
        states: vec![],
        rows: vec![BTreeMap::new()],
        outside: 0,
        reward_rates: vec![1e308],
    };
    assert!(generator.propagate(1e308, 1e-8, 10).is_err());
    let valid = generator.propagate(0.0, 1e-8, 10).unwrap();
    assert_eq!(valid.expected_reward, 0.0);
}
