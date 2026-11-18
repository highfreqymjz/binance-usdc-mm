//! Fixed-input Core/WAL invariants. These checks establish evidence identity
//! and crash recovery only; they do not simulate an exchange or prove economics.
use super::*;
use crate::{input::Fact, learning::PendingMarkout};
use serde_json::Value;

const MAX_RECORD: usize = 1 << 20;

#[test]
fn repeated_observation_and_zero_interval_do_not_create_prediction_samples() {
    use crate::joint::belief_qvi::{JointObservation, JointPosterior, ObservationIdentity};
    let identity = ObservationIdentity {
        source: "fixed-source".into(),
        epoch: 1,
        sequence: 1,
        receive_ns: 10,
        evidence_sha256: "a".repeat(64),
    };
    let prior = JointPosterior {
        known_mode: 0,
        known_order_keys: vec![],
        known_commands: vec![],
        known_coordinates: vec![],
        time: 10.0 / 1e9,
        branches: vec![],
        consumed: vec![identity.clone()],
        confirmed_fills: vec![],
        received_fills: vec![],
        completed_commands: vec![],
        confirmed_completions: vec![],
        terminal_claims: vec![],
    };
    assert!(
        joint_evidence_already_consumed(
            &prior,
            &JointObservation::Side {
                identity: identity.clone()
            },
            0
        )
        .unwrap()
    );
    let mut conflicting = identity.clone();
    conflicting.evidence_sha256 = "b".repeat(64);
    assert!(
        joint_evidence_already_consumed(
            &prior,
            &JointObservation::Side {
                identity: conflicting
            },
            0
        )
        .is_err()
    );
    let mut next = identity;
    next.sequence += 1;
    assert!(
        !joint_evidence_already_consumed(&prior, &JointObservation::Side { identity: next }, 0)
            .unwrap()
    );
    assert!(
        joint_evidence_already_consumed(
            &prior,
            &JointObservation::NoMessage {
                receive_ns: 10,
                coverage_complete: true
            },
            0
        )
        .unwrap()
    );
    assert!(
        !joint_evidence_already_consumed(
            &prior,
            &JointObservation::NoMessage {
                receive_ns: 11,
                coverage_complete: true
            },
            0
        )
        .unwrap()
    );
}

#[test]
fn repeated_model_refilter_covers_the_same_original_prior_and_exact_wal_head() {
    let (_, fixture) =
        crate::checkpoint::decode_checked(include_bytes!("../tests/fixtures/state-v25.ckpt"))
            .unwrap();
    let mut artifact = (**fixture.continuous.as_ref().unwrap()).clone();
    artifact.binding.observation =
        vec![crate::joint::qvi_runtime::FeatureObservation::Predicted { tolerance: 0.0 }];
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(
        &dir.path().join("refilter.wal"),
        fixture.config.clone(),
        MAX_RECORD,
    )
    .unwrap();
    // Multiple zero cash facts create State boundaries different from WAL
    // record numbers, without inventing any trading outcome.
    let event = frame(
        engine.state(),
        1,
        0,
        vec![
            Fact::Cash {
                id: "migration-boundary-a".into(),
                delta: 0,
                residual: 0,
                capital: false,
            },
            Fact::Cash {
                id: "migration-boundary-b".into(),
                delta: 0,
                residual: 0,
                capital: false,
            },
        ],
    );
    engine.apply(event).unwrap();
    engine
        .apply(Event::BookSnapshot(crate::facts::Snapshot {
            epoch: fixture.book.epoch,
            sequence: fixture.book.sequence,
            receive_ns: 0,
            bids: fixture
                .book
                .bids
                .iter()
                .map(|(price, quantity)| crate::facts::Level {
                    price: *price,
                    quantity: *quantity,
                })
                .collect(),
            asks: fixture
                .book
                .asks
                .iter()
                .map(|(price, quantity)| crate::facts::Level {
                    price: *price,
                    quantity: *quantity,
                })
                .collect(),
            coverage: fixture.book.coverage.clone().unwrap(),
        }))
        .unwrap();
    let mark = fixture.official_mark.clone().unwrap();
    engine.apply(Event::OfficialMark(mark.clone())).unwrap();
    engine.apply(Event::ReferencePrice(mark)).unwrap();
    engine
        .apply(Event::InstallContinuous {
            artifact: Box::new(artifact.clone()),
            risk_resources: vec![1.0],
        })
        .unwrap();
    let support = crate::contracts::SupportDomain {
        minimum_spread_ticks: 1,
        maximum_spread_ticks: 10,
        maximum_order_lots: 3,
        maximum_inventory_lots: 3,
        minimum_reference: 5,
        maximum_reference: 1000,
        minimum_official_mark: 5,
        maximum_official_mark: 1000,
        max_step_seconds: 0.001,
        max_steps: 100,
        tolerance: 1e-8,
        maximum_money_projection_error: 1e-9,
    };
    let initial = crate::joint::qvi::State {
        mode: 0,
        coordinates: vec![0.5, 1.0],
    };
    let received =
        crate::contracts::delivered(engine.state(), 0, 0, &support, 100_000_000).unwrap();
    let base = engine
        .apply(Event::ObservedPrior {
            initial: Box::new(initial.clone()),
            flow_id: "keep".into(),
            received: Box::new(received),
            model_hash: crate::joint::controller::fingerprint(&artifact.model).unwrap(),
            evidence_hash: "a".repeat(64),
            now_ns: 0,
        })
        .unwrap();
    for (iteration, now) in [1_000_000_u64, 2_000_000].into_iter().enumerate() {
        engine
            .apply(Event::Trip {
                reason: format!("fixed-migration-audit-{iteration}"),
            })
            .unwrap();
        let before = engine.learning_watermark().unwrap().0;
        let sequence = engine
            .replace_model_refiltered(
                artifact.clone(),
                initial.clone(),
                "keep".into(),
                now,
                &support,
                100_000_000,
            )
            .unwrap();
        assert_eq!(sequence, before + 1);
        engine
            .visit_history_after(before, |row, _, event, _| {
                let Event::ReplaceObservedModel {
                    refiltered: Some(value),
                    ..
                } = event
                else {
                    panic!("expected replacement")
                };
                assert_eq!(row, sequence);
                assert_eq!(value.base_sequence, base);
                assert_eq!(value.last_sequence, before);
                let mut invalid = event.clone();
                if let Event::ReplaceObservedModel {
                    refiltered: Some(value),
                    ..
                } = &mut invalid
                {
                    value.last_sequence -= 1;
                }
                assert!(check_refilter_boundary(&invalid, row).is_err());
                Ok(())
            })
            .unwrap();
    }
    assert_eq!(engine.state().continuous_time, Some(0.002));
    assert_eq!(engine.state().continuous_resources, vec![1.0]);
}

#[test]
fn state_history_uses_outer_commit_boundaries_not_nested_fact_sequences() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("core.wal"), config(), MAX_RECORD).unwrap();
    let event = frame(
        engine.state(),
        1,
        10,
        vec![
            Fact::Cash {
                id: "boundary-a".into(),
                delta: 0,
                residual: 0,
                capital: false,
            },
            Fact::Cash {
                id: "boundary-b".into(),
                delta: 0,
                residual: 0,
                capital: false,
            },
        ],
    );
    let row = engine.apply(event).unwrap();
    let boundary = engine.state().sequence;
    assert_ne!(row, boundary);
    let next_row = engine.apply(cash("following-boundary")).unwrap();
    let mut visited = Vec::new();
    let base = engine
        .visit_state_history_after(boundary, |sequence, before, _, after| {
            visited.push((sequence, before.sequence, after.sequence));
            Ok(())
        })
        .unwrap();
    assert_eq!(base.sequence, boundary);
    assert_eq!(visited, vec![(next_row, boundary, boundary + 1)]);
    assert!(
        engine
            .visit_state_history_after(boundary - 1, |_, _, _, _| {
                panic!("internal fact boundary cannot emit history")
            })
            .unwrap_err()
            .contains("not a committed WAL boundary")
    );
}

#[test]
fn delayed_authority_preserves_receipt_and_ttl_without_reversing_core_clock() {
    let mut state = State::new(config()).unwrap();
    state.clock_ns = 200;
    let value = crate::input::AuthorityObservation {
        endpoint: "/fapi/v1/time".into(),
        evidence_hash: "a".repeat(64),
        contract_sha256: crate::joint::controller::fingerprint(&state.config.contract).unwrap(),
        receive_ns: 100,
        wall_time_ns: Some(100),
        valid_until_ns: Some(150),
        clock_offset_ms: Some((0, 1)),
        accounting_time_policy: None,
        rate_limits: Default::default(),
    };
    state
        .apply_inner(&Event::AuthorityObservation(value.clone()))
        .unwrap();
    assert_eq!(state.clock_ns, 200);
    assert_eq!(state.authority_sources[&value.endpoint], value);
    let mut stale = value.clone();
    stale.receive_ns -= 1;
    assert!(
        state
            .apply_inner(&Event::AuthorityObservation(stale))
            .is_err()
    );
    let mut conflict = value.clone();
    conflict.evidence_hash = "b".repeat(64);
    assert!(
        state
            .apply_inner(&Event::AuthorityObservation(conflict))
            .is_err()
    );
    state
        .apply_inner(&Event::AuthorityUnavailable {
            endpoint: value.endpoint.clone(),
            reason: "recorded HTTP failure".into(),
            now_ns: 120,
        })
        .unwrap();
    assert_eq!(state.clock_ns, 200);
    assert!(!state.authority_sources.contains_key(&value.endpoint));
}

fn config() -> Config {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    serde_json::from_value(fixture["core"].clone()).unwrap()
}
fn cash(id: &str) -> Event {
    Event::Cash {
        id: id.into(),
        delta: 0,
        residual: 0,
        capital: false,
    }
}
fn apply_evidence(
    state: &mut State,
    event: Event,
    pending: &mut Vec<PendingMarkout>,
) -> Vec<Value> {
    let before = state.clone();
    state.apply_inner(&event).unwrap();
    crate::learning::records(&before, &event, state, pending)
}
fn frame(state: &State, sequence: u64, receive_ns: u64, facts: Vec<Fact>) -> Event {
    Event::EvidenceApplied {
        frame: Box::new(crate::input::Frame {
            epoch: 1,
            run_id: "fixed-core-invariant".into(),
            identity: state.config.contract.identity.clone(),
            source: "fixed-private-evidence".into(),
            sequence,
            receive_ns,
            wall_time_ns: 0,
            exchange_time_ns: None,
            evidence_hash: format!("{sequence:064x}"),
            facts,
            delivered: None,
            continuous: None,
        }),
        applied_ns: receive_ns,
        public_transport: false,
        joint: None,
    }
}
fn order(state: &mut State, id: u64) {
    state.orders.insert(
        id,
        ManagedOrder {
            order: Order::new(1, 3).unwrap(),
            generation: 1,
            price: 1_000_000,
            reduce_only: false,
        },
    );
}
fn trade(id: u64, fee: Option<i128>) -> Trade {
    Trade {
        symbol: "BTCUSDC".into(),
        id,
        side: 1,
        quantity: 1,
        price: 1_000_000,
        fee,
        fee_residual: 0,
    }
}
fn kind<'a>(records: &'a [Value], name: &str) -> Vec<&'a Value> {
    records.iter().filter(|r| r["kind"] == name).collect()
}

#[test]
fn private_terminal_books_each_execution_once_and_keeps_missing_fills_unknown() {
    use crate::joint::market::OrderKey;
    for (filled, status) in [(1, "EXPIRED"), (3, "FILLED"), (0, "REJECTED")] {
        let mut state = State::new(config()).unwrap();
        order(&mut state, 7);
        state.orders.get_mut(&7).unwrap().order.pending = Pending::None;
        let mut facts = Vec::new();
        if filled > 0 {
            let mut execution = trade(11, Some(2));
            execution.quantity = filled;
            facts.push(Fact::Fill {
                order_id: 7,
                trade: execution,
            });
        }
        facts.push(Fact::OrderTerminal {
            order: OrderKey {
                id: 7,
                generation: 1,
            },
            total: 3,
            filled,
            status: status.into(),
            receipt: None,
        });
        let event = frame(&state, 1, 10, facts);
        let mut pending = Vec::new();
        let records = apply_evidence(&mut state, event.clone(), &mut pending);
        assert!(state.orders[&7].order.terminal);
        assert_eq!(state.ledger.position, filled);
        assert_eq!(kind(&records, "fill").len(), usize::from(filled > 0));
        let ledger = serde_json::to_value(&state.ledger).unwrap();
        assert!(apply_evidence(&mut state, event, &mut pending).is_empty());
        assert_eq!(serde_json::to_value(&state.ledger).unwrap(), ledger);
    }
    let mut state = State::new(config()).unwrap();
    order(&mut state, 7);
    state.orders.get_mut(&7).unwrap().order.pending = Pending::UnknownPlace;
    let event = frame(
        &state,
        1,
        10,
        vec![Fact::OrderTerminal {
            order: OrderKey {
                id: 7,
                generation: 1,
            },
            total: 3,
            filled: 2,
            status: "EXPIRED".into(),
            receipt: None,
        }],
    );
    state.apply_inner(&event).unwrap();
    assert_eq!(state.ledger.position, 0);
    assert!(!state.orders[&7].order.terminal);
    assert_eq!(state.orders[&7].order.pending, Pending::UnknownPlace);
    assert_eq!(state.orders[&7].order.remaining_bound(), 3);
    assert!(state.model_unavailable.is_some());
    assert_eq!(state.source_sequences["fixed-private-evidence"].0, 1);
}

#[test]
fn zero_fill_terminal_rejection_resolves_placement_without_refunding_attempt() {
    use crate::request_budget::{CounterSnapshot, Purpose, TimeRange};
    let mut state = State::new(config()).unwrap();
    order(&mut state, 7);
    state.orders.get_mut(&7).unwrap().reduce_only = true;
    let time = TimeRange {
        lower_ms: 1,
        upper_ms: 1,
    };
    state
        .requests
        .budget
        .reconcile(
            time,
            &[CounterSnapshot {
                dimension: "account".into(),
                window_start_ms: 0,
                used: 0,
            }],
        )
        .unwrap();
    let serial = state
        .requests
        .budget
        .reserve(
            "core/7",
            1,
            BTreeMap::from([("account".into(), 1)]),
            time,
            Purpose::Safety,
        )
        .unwrap();
    state
        .requests
        .budget
        .begin_attempt("core/7", 1, serial, time)
        .unwrap();
    state.commands.insert(
        7,
        Intent {
            decision_certificate: None,
            command: Command {
                id: 7,
                after_ack: vec![],
                action: Action::Reduce {
                    side: 1,
                    lots: 3,
                    limit: Some(200_000),
                },
            },
            status: CommandStatus::Attempted,
            created_ns: 1,
            attempted_ns: Some(1),
            expires_ns: 100,
            rule_version: 1,
            account_version: 1,
            resolved_evidence: None,
            receipt: None,
            request_serial: Some(serial),
            previous_price: None,
        },
    );
    let receipt = Receipt {
        command_id: 7,
        outcome: ReceiptOutcome::Rejected,
        total: 3,
        filled: 0,
        terminal: true,
        evidence: format!("{:064x}", 1),
    };
    let event = frame(
        &state,
        1,
        10,
        vec![Fact::OrderTerminal {
            order: crate::joint::market::OrderKey {
                id: 7,
                generation: 1,
            },
            total: 3,
            filled: 0,
            status: "REJECTED".into(),
            receipt: Some(receipt),
        }],
    );
    state.apply_inner(&event).unwrap();
    assert!(state.orders[&7].order.terminal);
    assert_eq!(state.orders[&7].order.pending, Pending::None);
    assert_eq!(state.commands[&7].status, CommandStatus::Rejected);
    assert_eq!(state.ledger.position, 0);
    assert_eq!(state.requests.budget.usage["account"][&0].attempted, 1);
    state.apply_inner(&event).unwrap();
    assert_eq!(state.requests.budget.usage["account"][&0].attempted, 1);
}

fn attempted_terminal_command(state: &mut State, action: Action) {
    use crate::request_budget::{CounterSnapshot, Purpose, TimeRange};
    let time = TimeRange {
        lower_ms: 1,
        upper_ms: 1,
    };
    state
        .requests
        .budget
        .reconcile(
            time,
            &[CounterSnapshot {
                dimension: "account".into(),
                window_start_ms: 0,
                used: 0,
            }],
        )
        .unwrap();
    let serial = state
        .requests
        .budget
        .reserve(
            "core/7",
            1,
            BTreeMap::from([("account".into(), 1)]),
            time,
            Purpose::Safety,
        )
        .unwrap();
    state
        .requests
        .budget
        .begin_attempt("core/7", 1, serial, time)
        .unwrap();
    state.commands.insert(
        7,
        Intent {
            decision_certificate: None,
            command: Command {
                id: 7,
                after_ack: vec![],
                action,
            },
            status: CommandStatus::Attempted,
            created_ns: 1,
            attempted_ns: Some(1),
            expires_ns: 100,
            rule_version: 1,
            account_version: 1,
            resolved_evidence: None,
            receipt: None,
            request_serial: Some(serial),
            previous_price: None,
        },
    );
}

fn early_report(state: &mut State, receipt: Option<Receipt>) {
    state
        .record_terminal_report(
            TerminalReport {
                order: crate::joint::market::OrderKey {
                    id: 7,
                    generation: 1,
                },
                total: 3,
                filled: 2,
                status: "EXPIRED".into(),
                receipt,
                evidence: "a".repeat(64),
            },
            false,
        )
        .unwrap();
}

#[test]
fn early_terminal_then_ack_then_fills_preserves_receipt_and_recovers() {
    let mut state = State::new(config()).unwrap();
    order(&mut state, 7);
    state.orders.get_mut(&7).unwrap().reduce_only = true;
    attempted_terminal_command(
        &mut state,
        Action::Reduce {
            side: 1,
            lots: 3,
            limit: Some(200_000),
        },
    );
    let terminal = Receipt {
        command_id: 7,
        outcome: ReceiptOutcome::Accepted,
        total: 3,
        filled: 2,
        terminal: true,
        evidence: "a".repeat(64),
    };
    early_report(&mut state, Some(terminal));
    let ack = Receipt {
        command_id: 7,
        outcome: ReceiptOutcome::Accepted,
        total: 3,
        filled: 0,
        terminal: false,
        evidence: "b".repeat(64),
    };
    state.apply_inner(&Event::Receipt(ack.clone())).unwrap();
    assert_eq!(state.commands[&7].status, CommandStatus::Confirmed);
    assert!(!state.orders[&7].order.terminal);
    let bytes = crate::checkpoint::encode(&state, state.sequence, [0; 32]).unwrap();
    state = crate::checkpoint::decode_checked(&bytes).unwrap().1;
    for id in [11, 12] {
        state
            .apply_inner(&Event::Fill {
                order_id: 7,
                trade: trade(id, Some(0)),
            })
            .unwrap();
    }
    assert_eq!(state.ledger.position, 2);
    assert!(state.orders[&7].order.terminal);
    assert_eq!(state.orders[&7].order.remaining_bound(), 0);
    assert_eq!(state.commands[&7].receipt.as_ref(), Some(&ack));
    assert_eq!(state.requests.budget.usage["account"][&0].attempted, 1);
}

#[test]
fn terminal_and_fills_wait_for_amend_rejection_without_releasing_debt() {
    for receipt_first in [false, true] {
        let mut state = State::new(config()).unwrap();
        order(&mut state, 7);
        state.orders.get_mut(&7).unwrap().order.pending = Pending::UnknownAmend { new_total: 4 };
        attempted_terminal_command(
            &mut state,
            Action::Amend {
                key: crate::joint::market::OrderKey {
                    id: 7,
                    generation: 1,
                },
                new_generation: 2,
                price: 200_001,
                total_lots: 4,
            },
        );
        early_report(&mut state, None);
        let rejected = Event::Receipt(Receipt {
            command_id: 7,
            outcome: ReceiptOutcome::Rejected,
            total: 3,
            filled: 0,
            terminal: false,
            evidence: "b".repeat(64),
        });
        if receipt_first {
            state.apply_inner(&rejected).unwrap();
        }
        for id in [11, 12] {
            state
                .apply_inner(&Event::Fill {
                    order_id: 7,
                    trade: trade(id, Some(0)),
                })
                .unwrap();
        }
        if !receipt_first {
            assert!(!state.orders[&7].order.terminal);
            assert_eq!(state.orders[&7].order.remaining_bound(), 2);
            state.apply_inner(&rejected).unwrap();
        }
        assert_eq!(state.commands[&7].status, CommandStatus::Rejected);
        assert_eq!(state.orders[&7].generation, 1);
        assert!(state.orders[&7].order.terminal);
        assert_eq!(state.ledger.position, 2);
    }
}

#[test]
fn accepted_amend_never_rolls_back_fill_to_fit_an_old_terminal_claim() {
    let mut state = State::new(config()).unwrap();
    order(&mut state, 7);
    state.orders.get_mut(&7).unwrap().order.pending = Pending::UnknownAmend { new_total: 4 };
    attempted_terminal_command(
        &mut state,
        Action::Amend {
            key: crate::joint::market::OrderKey {
                id: 7,
                generation: 1,
            },
            new_generation: 2,
            price: 200_001,
            total_lots: 4,
        },
    );
    early_report(&mut state, None);
    state
        .apply_inner(&Event::Receipt(Receipt {
            command_id: 7,
            outcome: ReceiptOutcome::Accepted,
            total: 4,
            filled: 0,
            terminal: false,
            evidence: "b".repeat(64),
        }))
        .unwrap();
    state
        .apply_inner(&Event::Fill {
            order_id: 7,
            trade: trade(11, Some(0)),
        })
        .unwrap();
    assert_eq!(state.orders[&7].generation, 2);
    assert_eq!(state.commands[&7].status, CommandStatus::Confirmed);
    assert_eq!(state.ledger.position, 1);
    assert!(!state.orders[&7].order.terminal);
    assert_eq!(state.orders[&7].order.remaining_bound(), 3);
    assert!(state.halted.contains("account_refresh_required"));
    assert!(
        state
            .model_fault
            .as_ref()
            .is_some_and(|s| s.contains("terminal settlement"))
    );
}

#[test]
fn amendment_cancellation_preserves_old_generation_and_waits_for_real_fills() {
    for terminal_first in [false, true] {
        let mut state = State::new(config()).unwrap();
        order(&mut state, 7);
        let old_price = state.orders[&7].price;
        let key = crate::joint::market::OrderKey {
            id: 7,
            generation: 1,
        };
        state.orders.get_mut(&7).unwrap().order.pending = Pending::UnknownAmend { new_total: 1 };
        attempted_terminal_command(
            &mut state,
            Action::Amend {
                key: key.clone(),
                new_generation: 2,
                price: 200_001,
                total_lots: 1,
            },
        );
        state.commands.get_mut(&7).unwrap().previous_price = Some(old_price);
        state.orders.get_mut(&7).unwrap().price = old_price + state.config.contract.units().tick;
        let receipt = Receipt {
            command_id: 7,
            outcome: ReceiptOutcome::AmendCancelled,
            total: 3,
            filled: 2,
            terminal: true,
            evidence: "c".repeat(64),
        };
        let report = TerminalReport {
            order: key,
            total: 3,
            filled: 2,
            status: "CANCELED".into(),
            receipt: Some(receipt.clone()),
            evidence: "c".repeat(64),
        };
        if terminal_first {
            state.record_terminal_report(report.clone(), false).unwrap();
            assert_eq!(state.ledger.position, 0);
            assert_eq!(state.commands[&7].status, CommandStatus::Attempted);
            assert!(!state.orders[&7].order.terminal);
            let bytes = crate::checkpoint::encode(&state, state.sequence, [3; 32]).unwrap();
            state = crate::checkpoint::decode_checked(&bytes).unwrap().1;
        }
        for id in [11, 12] {
            state
                .apply_inner(&Event::Fill {
                    order_id: 7,
                    trade: trade(id, Some(0)),
                })
                .unwrap();
        }
        if !terminal_first {
            state.record_terminal_report(report.clone(), false).unwrap();
        }
        let cash = state.ledger.cash_product_atoms;
        state.record_terminal_report(report, false).unwrap();
        state.apply_inner(&Event::Receipt(receipt)).unwrap();
        assert_eq!(state.ledger.position, 2);
        assert_eq!(state.ledger.cash_product_atoms, cash);
        assert_eq!(state.orders[&7].generation, 1);
        assert_eq!(state.orders[&7].price, old_price);
        assert_eq!(state.orders[&7].order.total, 3);
        assert!(state.orders[&7].order.terminal);
        assert_eq!(state.commands[&7].status, CommandStatus::Confirmed);
        assert_eq!(state.orders[&7].order.remaining_bound(), 0);
        assert_eq!(state.requests.budget.usage["account"][&0].attempted, 1);
    }
}

#[test]
fn framed_execution_charges_exposure_across_receive_and_apply_delay() {
    for (before, side, receive, expected) in [(0, 1, 110, 90), (1, -1, 110, 10), (0, 1, 90, 110)] {
        let mut state = State::new(config()).unwrap();
        state.clock_ns = 100;
        state.ledger.position = before;
        state.config.mandate.max_exposure_atom_ns = Some(expected);
        order(&mut state, 7);
        state.orders.get_mut(&7).unwrap().order.side = side;
        let mut execution = trade(11, Some(0));
        execution.side = side;
        let mut event = frame(
            &state,
            1,
            receive,
            vec![Fact::Fill {
                order_id: 7,
                trade: execution,
            }],
        );
        if let Event::EvidenceApplied { applied_ns, .. } = &mut event {
            *applied_ns = 200;
        }
        state.apply_inner(&event).unwrap();
        assert_eq!(state.clock_ns, 200);
        assert_eq!(state.exposure_atom_ns, expected);
        assert!(state.halted.contains(EXPOSURE_BUDGET_HALT));
        let after = state.ledger.position;
        state.apply_inner(&event).unwrap();
        assert_eq!(state.exposure_atom_ns, expected);
        assert_eq!(state.ledger.position, after);
    }
}

#[test]
fn conflicting_terminal_in_same_frame_cannot_erase_a_real_fill_from_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("terminal-conflict.wal");
    let mut engine = Engine::create(&path, config(), MAX_RECORD).unwrap();
    // Fixed canonical starting state, pinned by the real checkpoint codec.
    order(&mut engine.state, 7);
    engine.state.orders.get_mut(&7).unwrap().order.pending = Pending::None;
    early_report(&mut engine.state, None);
    for id in [11, 12] {
        engine
            .state
            .apply_inner(&Event::Fill {
                order_id: 7,
                trade: trade(id, Some(0)),
            })
            .unwrap();
    }
    engine.checkpoint().unwrap();
    let event = frame(
        engine.state(),
        1,
        10,
        vec![
            Fact::Fill {
                order_id: 7,
                trade: trade(13, Some(0)),
            },
            Fact::OrderTerminal {
                order: crate::joint::market::OrderKey {
                    id: 7,
                    generation: 1,
                },
                total: 3,
                filled: 3,
                status: "FILLED".into(),
                receipt: None,
            },
        ],
    );
    engine.apply(event.clone()).unwrap();
    assert_eq!(engine.state().ledger.position, 3);
    assert_eq!(engine.state().terminal_reports[&7].filled, 2);
    assert!(
        engine
            .state()
            .model_fault
            .as_ref()
            .unwrap()
            .contains("terminal evidence conflict")
    );
    assert!(engine.state().halted.contains("account_refresh_required"));
    let cash = engine.state().ledger.cash_product_atoms;
    engine.apply(event).unwrap();
    assert_eq!(engine.state().ledger.cash_product_atoms, cash);
    drop(engine);
    let recovered = Engine::resume(&path, MAX_RECORD).unwrap();
    assert_eq!(recovered.state().ledger.position, 3);
    assert_eq!(recovered.state().ledger.cash_product_atoms, cash);
    assert_eq!(recovered.state().terminal_reports[&7].filled, 2);
    assert!(
        recovered
            .state()
            .halted
            .contains("account_refresh_required")
    );
}

#[test]
fn current_checkpoint_requires_each_state_field_and_explicit_nullable_risk() {
    let state = State::new(config()).unwrap();
    let current = serde_json::to_value(&state).unwrap();
    for field in current.as_object().unwrap().keys() {
        let mut missing = current.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<State>(missing).is_err(),
            "missing {field} accepted"
        );
    }
    assert_eq!(STATE_VERSION, 25);
    let bytes = crate::checkpoint::encode(&state, 1, [7; 32]).unwrap();
    let (header, decoded) = crate::checkpoint::decode_checked(&bytes).unwrap();
    assert_eq!(header.state_version, STATE_VERSION);
    assert_eq!(
        crate::checkpoint::digest(&state).unwrap(),
        crate::checkpoint::digest(&decoded).unwrap()
    );
}

#[test]
fn installed_joint_contract_rejects_money_tick_and_disposal_policy_tampering() {
    let mut state = State::new(config()).unwrap();
    let (mut artifact, _) = crate::joint::qvi_runtime::runtime_invariants::terminal_fixture();
    artifact.model.identity = state.config.contract.identity.clone();
    artifact.contract_hash =
        Some(crate::joint::controller::fingerprint(&state.config.contract).unwrap());
    let units = state.config.contract.units();
    let tick = units.tick;
    let money = state
        .config
        .contract
        .notional(units.tick, units.lot)
        .unwrap() as f64
        / 10_f64.powi(i32::from(state.config.contract.money_decimals));
    let runtime = artifact.joint.as_mut().unwrap();
    runtime.price_atoms_per_tick = tick;
    runtime.mark_wealth = Some(crate::joint::belief_qvi::JointMarkWealth {
        mark_axis: 0,
        tick_lot_value: money,
    });
    state.config.mandate.exit_policy = Some(artifact.approved_exit_policy_identity().unwrap());
    state.check_artifact_contract(&artifact).unwrap();
    let mut wrong = artifact.clone();
    wrong
        .joint
        .as_mut()
        .unwrap()
        .mark_wealth
        .as_mut()
        .unwrap()
        .tick_lot_value *= 10.0;
    assert!(
        state
            .check_artifact_contract(&wrong)
            .unwrap_err()
            .contains("wealth units")
    );
    let mut wrong = artifact.clone();
    wrong.joint.as_mut().unwrap().price_atoms_per_tick += 1;
    assert!(
        state
            .check_artifact_contract(&wrong)
            .unwrap_err()
            .contains("price units")
    );
    let mut wrong = artifact.clone();
    wrong
        .joint
        .as_mut()
        .unwrap()
        .exit
        .as_mut()
        .unwrap()
        .dispose_until += 1.0;
    wrong
        .joint
        .as_mut()
        .unwrap()
        .exit
        .as_mut()
        .unwrap()
        .options
        .end += 1.0;
    assert!(
        state
            .check_artifact_contract(&wrong)
            .unwrap_err()
            .contains("disposal policy")
    );
}

#[test]
fn installed_kernel_freezes_then_scores_the_actual_next_observation_once() {
    use crate::joint::{belief_qvi::JointObservation, parametric::Execution};
    let dir = tempfile::tempdir().unwrap();
    let mut engine =
        Engine::create(&dir.path().join("producer.wal"), config(), MAX_RECORD).unwrap();
    let now = 1_000_000_000;
    engine
        .apply(Event::BookSnapshot(crate::facts::Snapshot {
            epoch: 1,
            sequence: 1,
            receive_ns: now,
            bids: vec![crate::facts::Level {
                price: 100,
                quantity: 1,
            }],
            asks: vec![crate::facts::Level {
                price: 105,
                quantity: 1,
            }],
            coverage: crate::facts::Coverage {
                bid_floor: 100,
                ask_ceiling: 105,
            },
        }))
        .unwrap();
    let mark = crate::facts::OfficialMark {
        price_atoms: 100,
        receive_ns: now,
    };
    engine.apply(Event::OfficialMark(mark.clone())).unwrap();
    engine.apply(Event::ReferencePrice(mark)).unwrap();
    let support = crate::contracts::SupportDomain {
        minimum_spread_ticks: 1,
        maximum_spread_ticks: 10,
        maximum_order_lots: 3,
        maximum_inventory_lots: 3,
        minimum_reference: 5,
        maximum_reference: 1000,
        minimum_official_mark: 5,
        maximum_official_mark: 1000,
        max_step_seconds: 0.1,
        max_steps: 100,
        tolerance: 1e-8,
        maximum_money_projection_error: 1e-9,
    };
    let received =
        crate::contracts::delivered(engine.state(), 0, now, &support, 2_000_000_000).unwrap();
    let (mut artifact, mut posterior) =
        crate::joint::qvi_runtime::runtime_invariants::terminal_fixture();
    artifact.model.identity = engine.state().config.contract.identity.clone();
    artifact.contract_hash =
        Some(crate::joint::controller::fingerprint(&engine.state().config.contract).unwrap());
    artifact.execution = Some(Execution {
        maximum_slots: 1,
        catalog: Some(crate::joint::parametric::Catalog {
            sides: vec![1],
            order_lots: vec![1],
            minimum_inventory_lots: 0,
            maximum_inventory_lots: 0,
            gaps: vec![],
            structured_modes: vec![crate::joint::parametric::CatalogState {
                commands: vec![],
                inventory_lots: 0,
                sides: vec![(1, crate::joint::parametric::SideState::Empty)],
            }],
        }),
        ..Execution::default()
    });
    artifact.model.execution_hash =
        Some(crate::joint::controller::fingerprint(artifact.execution.as_ref().unwrap()).unwrap());
    let signature = artifact.execution_signature(engine.state()).unwrap();
    artifact.binding.mode_signatures = vec![signature.clone()];
    artifact.expires_ns = 2_000_000_000;
    let dimension = artifact.model.dimension;
    let runtime = artifact.joint.as_mut().unwrap();
    runtime.price_atoms_per_tick = engine.state().config.contract.units().tick;
    runtime.options.end = 2.0;
    runtime.options.maximum_depth = 32;
    runtime.law.catalog[0].signature = signature;
    runtime.law.catalog[0].sides = vec![(1, crate::joint::parametric::SideState::Empty)];
    runtime.law.order_price_fields[0] = vec![crate::joint::belief_qvi::Affine {
        intercept: 0.0,
        coefficients: vec![0.0; dimension],
        nonlinear: vec![],
    }];
    runtime.law.events[0].destination_slots = vec![None];
    posterior.known_order_keys = vec![None];
    posterior.known_coordinates[0] = received.cash;
    for branch in &mut posterior.branches {
        branch.state.coordinates[0] = received.cash;
        branch.order_keys = vec![None];
        branch.order_priority = vec![None];
    }
    let information = artifact.model.known_projection(&posterior).unwrap();
    let continuation = artifact
        .compile_joint_continuation(1.0, &posterior)
        .unwrap();
    artifact.joint.as_mut().unwrap().continuation = Some(continuation);
    artifact.validate().unwrap();
    let model_hash = crate::joint::controller::fingerprint(&artifact.model).unwrap();
    engine
        .apply(Event::InstallContinuous {
            artifact: Box::new(artifact),
            risk_resources: vec![],
        })
        .unwrap();
    engine
        .apply(Event::ObservedPrior {
            initial: Box::new(information),
            flow_id: "wait".into(),
            received: Box::new(received),
            model_hash,
            evidence_hash: "a".repeat(64),
            now_ns: now,
        })
        .unwrap();
    let installed = engine.state().continuous.as_ref().unwrap().clone();
    let initial_records = engine.take_learning();
    let frozen = kind(&initial_records, "prediction_frozen");
    assert_eq!(frozen.len(), 1);
    assert_eq!(kind(&initial_records, "prediction_model").len(), 2);
    let predictor = frozen[0]["predictor_sha256"].clone();
    let observation = crate::input::JointFrame {
        observation: JointObservation::NoMessage {
            receive_ns: now + 10_000_000,
            coverage_complete: true,
        },
        flow_id: "wait".into(),
        support,
        maximum_market_age_ns: 2_000_000_000,
    };
    let event = Event::JointEvidence {
        observation: Box::new(observation),
        now_ns: now + 10_000_000,
    };
    engine.apply(event.clone()).unwrap();
    let records = engine.take_learning();
    let scored = kind(&records, "prediction_scored");
    assert_eq!(scored.len(), 1);
    assert_eq!(scored[0]["predictor_sha256"], predictor);
    assert_eq!(scored[0]["batches_before"], 0);
    assert_eq!(scored[0]["batches_after"], 1);
    assert_eq!(kind(&records, "prediction_frozen").len(), 1);
    assert!(kind(&records, "learning_gap").is_empty());
    assert!(Arc::ptr_eq(
        &installed,
        engine.state().continuous.as_ref().unwrap()
    ));
    engine.apply(event).unwrap();
    assert!(kind(&engine.take_learning(), "prediction_scored").is_empty());
}

#[test]
fn canonical_fill_fee_cash_and_markout_evidence_is_exactly_once() {
    let mut state = State::new(config()).unwrap();
    order(&mut state, 7);
    let mut pending = Vec::new();
    let fill = Fact::Fill {
        order_id: 7,
        trade: trade(11, None),
    };
    let event = frame(&state, 1, 10, vec![fill.clone(), fill]);
    let records = apply_evidence(&mut state, event.clone(), &mut pending);
    assert_eq!(kind(&records, "fill").len(), 1);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].filled_ns, 10);
    assert!(apply_evidence(&mut state, event, &mut pending).is_empty());

    let fee = Fact::Fill {
        order_id: 7,
        trade: trade(11, Some(2)),
    };
    let event = frame(&state, 2, 20, vec![fee.clone(), fee]);
    let records = apply_evidence(&mut state, event, &mut pending);
    assert!(kind(&records, "fill").is_empty());
    assert_eq!(kind(&records, "fill_fee").len(), 1);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].filled_ns, 10);
    assert!(
        apply_evidence(
            &mut state,
            Event::Fill {
                order_id: 7,
                trade: trade(11, Some(2)),
            },
            &mut pending
        )
        .is_empty()
    );

    let mark = Event::OfficialMark(crate::facts::OfficialMark {
        price_atoms: 1_000_005,
        receive_ns: 1_000_000_010,
    });
    let records = apply_evidence(&mut state, mark.clone(), &mut pending);
    let labels = kind(&records, "markout");
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0]["horizon_s"], 1);
    assert_eq!(labels[0]["observation_delay_ns"], 0);
    assert!(apply_evidence(&mut state, mark, &mut pending).is_empty());

    let funding = Fact::Cash {
        id: "fixed-zero-funding".into(),
        delta: 0,
        residual: 0,
        capital: false,
    };
    let transfer = Fact::Cash {
        id: "fixed-transfer".into(),
        delta: 7,
        residual: -2,
        capital: true,
    };
    let event = frame(
        &state,
        3,
        1_000_000_020,
        vec![funding.clone(), funding, transfer.clone(), transfer],
    );
    let records = apply_evidence(&mut state, event.clone(), &mut pending);
    assert_eq!(kind(&records, "cash").len(), 2);
    assert_eq!(
        state.ledger.recorded_cash("fixed-zero-funding"),
        Some((0, 0, false))
    );
    assert_eq!(
        state.ledger.recorded_cash("fixed-transfer"),
        Some((7, -2, true))
    );
    assert!(apply_evidence(&mut state, event, &mut pending).is_empty());
    assert!(apply_evidence(&mut state, cash("fixed-zero-funding"), &mut pending).is_empty());

    // A direct Core Fill has no physical receive timestamp. It is retained
    // financially, with explicitly unavailable labels rather than a fake clock.
    order(&mut state, 8);
    let records = apply_evidence(
        &mut state,
        Event::Fill {
            order_id: 8,
            trade: trade(12, None),
        },
        &mut pending,
    );
    assert_eq!(kind(&records, "fill").len(), 1);
    assert_eq!(kind(&records, "markout_unavailable").len(), 4);
    assert_eq!(pending.len(), 1);
    let records = apply_evidence(
        &mut state,
        Event::Fill {
            order_id: 8,
            trade: trade(12, Some(3)),
        },
        &mut pending,
    );
    assert_eq!(kind(&records, "fill_fee").len(), 1);
    assert!(kind(&records, "markout_unavailable").is_empty());

    let records = apply_evidence(&mut state, Event::Restart, &mut pending);
    assert_eq!(kind(&records, "markout_unavailable").len(), 3);
    assert!(pending.is_empty());
}

#[test]
fn learning_recovers_wal_crash_gap_and_rejects_mismatched_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("core.wal");
    let mut engine = Engine::create(&path, config(), MAX_RECORD).unwrap();
    let at = engine.apply(cash("already-durable")).unwrap();
    let cursor = engine.learning_watermark().unwrap();
    assert_eq!(cursor.0, at); // Journal::head is NEXT; external cursor is LAST.
    assert_eq!(kind(&engine.take_learning(), "cash").len(), 1);
    engine.apply(cash("missed-after-core-commit")).unwrap();
    engine.apply(cash("missed-after-core-commit")).unwrap();
    // Dropping the process loses its undrained outbox, but not canonical WAL.
    drop(engine);
    let mut engine = Engine::resume(&path, MAX_RECORD).unwrap();
    let head = engine.learning_watermark().unwrap();
    let mut recovered = Vec::new();
    let mut through = None;
    let pending = engine
        .recover_learning(
            Some((cursor.0, &cursor.1)),
            Vec::new(),
            |records, sequence, hash| {
                recovered.extend_from_slice(records);
                through = Some((sequence, hash.to_string()));
                Ok(())
            },
        )
        .unwrap();
    assert!(pending.is_empty());
    assert_eq!(through, Some(head.clone()));
    let cash = kind(&recovered, "cash");
    assert_eq!(cash.len(), 1);
    assert_eq!(cash[0]["id"], "missed-after-core-commit");
    assert!(engine.take_learning().is_empty());
    engine
        .recover_learning(Some((head.0, &head.1)), Vec::new(), |_, _, _| {
            panic!("an already durable interval was emitted twice")
        })
        .unwrap();
    assert!(
        engine
            .recover_learning(
                Some((cursor.0, &"f".repeat(64))),
                Vec::new(),
                |_, _, _| panic!("wrong chain must be rejected before publication")
            )
            .is_err()
    );
    assert!(
        engine
            .recover_learning(Some((head.0 + 1, &head.1)), Vec::new(), |_, _, _| panic!(
                "future cursor must be rejected before publication"
            ))
            .is_err()
    );
}

#[test]
fn learning_recovery_respects_exact_checkpoint_cursor_after_archival() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("core.wal");
    let mut engine = Engine::create(&path, config(), MAX_RECORD).unwrap();
    engine.journal.set_segment_bytes(Some(400)).unwrap();
    for id in 0..8 {
        engine.apply(cash(&format!("before-{id}"))).unwrap();
    }
    let cursor = engine.learning_watermark().unwrap();
    let state_boundary = engine.state().sequence;
    let checkpoint = engine.checkpoint().unwrap();
    assert_eq!(checkpoint.sequence, cursor.0);
    engine.apply(cash("after-checkpoint")).unwrap();
    assert!(!engine.journal.archive_through(cursor.0).unwrap().is_empty());
    assert!(crate::journal::gap(&path).unwrap().is_some());
    drop(engine);
    let mut engine = Engine::resume(&path, MAX_RECORD).unwrap();
    let mut state_history_rows = Vec::new();
    assert_eq!(
        engine
            .visit_state_history_after(state_boundary, |row, _, _, _| {
                state_history_rows.push(row);
                Ok(())
            })
            .unwrap()
            .sequence,
        state_boundary
    );
    assert_eq!(state_history_rows, vec![cursor.0 + 1, cursor.0 + 2]);
    let head = engine.learning_watermark().unwrap();
    let mut recovered = Vec::new();
    let mut through = None;
    engine
        .recover_learning(
            Some((cursor.0, &cursor.1)),
            Vec::new(),
            |records, sequence, hash| {
                recovered.extend_from_slice(records);
                through = Some((sequence, hash.to_string()));
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(through, Some(head));
    let cash = kind(&recovered, "cash");
    assert_eq!(cash.len(), 1);
    assert_eq!(cash[0]["id"], "after-checkpoint");
    assert!(
        engine
            .recover_learning(
                Some((cursor.0, &"f".repeat(64))),
                Vec::new(),
                |_, _, _| panic!("checkpoint hash mismatch must not publish")
            )
            .is_err()
    );
    assert!(
        engine
            .recover_learning(None, Vec::new(), |_, _, _| Ok(()))
            .is_err()
    );
}

#[test]
fn recovery_batches_cover_empty_events_and_keep_outbox_on_sink_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("core.wal");
    let mut engine = Engine::create(&path, config(), MAX_RECORD).unwrap();
    for id in 0..260 {
        engine.apply(cash(&format!("cash-{id}"))).unwrap();
    }
    let retained = engine.learning.len();
    assert_eq!(retained, 260);
    assert!(
        engine
            .recover_learning(None, Vec::new(), |_, _, _| Err("fixed sink failure".into()))
            .is_err()
    );
    assert_eq!(engine.learning.len(), retained);
    let head = engine.learning_watermark().unwrap();
    let mut batches = Vec::new();
    engine
        .recover_learning(None, Vec::new(), |records, sequence, hash| {
            batches.push((records.len(), sequence, hash.to_string()));
            Ok(())
        })
        .unwrap();
    assert_eq!(batches.len(), 2);
    // Initialization is a WAL row with zero learning records, still covered.
    assert_eq!(batches[0].0, 255);
    assert_eq!(batches[0].1, 256);
    assert_eq!(batches[1].0, 5);
    assert_eq!((batches[1].1, batches[1].2.clone()), head);
    assert!(engine.learning.is_empty());
}
