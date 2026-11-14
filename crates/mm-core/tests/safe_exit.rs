//! Safe-exit channel regressions driven through the production engine path:
//! every order below is created by the QVI controller decision, admitted with
//! `take_command`, and resolved by receipt/fill events.
use mm_core::{
    engine::{AccountHealth, CommandStatus, Config, Engine, Event, Receipt},
    joint::{
        belief_qvi::{Affine, InterventionSpec, Reset, RiskBudget},
        compile::Program,
        control::{Action, Command, Delivered, Plan},
        identity::fingerprint,
        market::OrderKey,
        qvi::State,
        qvi_runtime::{Feature, mode_signature},
    },
    ledger::Trade,
    request_budget::{CounterSnapshot, TimeRange},
};
use std::collections::BTreeMap;

/// A test-only error budget: every term declared as `money`, with a
/// description that says so. Not an estimate of anything.
fn test_only_error_budget(money: f64) -> mm_core::joint::qvi::ErrorBudget {
    let term = || {
        Some(mm_core::joint::qvi::ErrorTerm {
            money,
            source: mm_core::joint::qvi::ErrorSource::Declared {
                evidence_sha256: fingerprint(&"test-only synthetic error budget").unwrap(),
                description: "test-only: declared for a synthetic safe-exit release".into(),
            },
        })
    };
    mm_core::joint::qvi::ErrorBudget {
        interpolation: term(),
        time_discretization: term(),
        state_truncation: term(),
        action_restriction: term(),
        belief_compression: term(),
        statistical: term(),
        structural: term(),
        event_tail: term(),
        online_step: term(),
    }
}

const MS: u64 = 1_000_000;
const TIME: TimeRange = TimeRange {
    lower_ms: 0,
    upper_ms: 0,
};

fn config(limit: bool, market: bool) -> Config {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let mut config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let caps = &mut config.contract.capabilities;
    caps.post_only = true;
    caps.cancel = true;
    caps.reduce_only_limit = limit;
    caps.reduce_only_market = market;
    if market {
        config.contract.market_limits = Some(config.contract.limits.clone());
    }
    config.contract.fee_schedule = Some(fees(0));
    // Test-only: an explicit neutral (zero displacement) cell for the
    // fixture's join bid; the adverse selection tests below replace it.
    config.fee_gate.adverse_selection = Some(adverse_selection(0));
    config
}

/// Admission table for a join bid on the fixture's balanced touch
/// (495 x 1 / 505 x 1: 2 ticks, or 1 tick once narrowed), displaced by
/// `lower_millibp`.
fn adverse_selection(lower_millibp: i64) -> mm_core::joint::adverse_selection::GateTable {
    use mm_core::joint::adverse_selection::{GateBins, GateCell, GateTable};
    GateTable {
        estimate_sha256: fingerprint(&"test-only adverse selection table").unwrap(),
        bins: GateBins {
            imbalance_permille: vec![-200, 200],
            spread_cap: 4,
        },
        cells: [1, 2]
            .map(|spread_ticks| GateCell {
                side: 1,
                level_ticks: 0,
                spread_ticks,
                imbalance_bin: 1,
                lower_millibp,
            })
            .to_vec(),
    }
}

/// Maker fee in 1/1000 bp for the fixture's account and product.
fn fees(maker_fee_millibp: i64) -> mm_core::contracts::FeeSchedule {
    serde_json::from_value(serde_json::json!({
        "venue": "binance", "instrument": "BTCUSDC", "account": "synthetic",
        "source": "synthetic-only", "version": 1, "effective_ms": 1, "expires_ms": null,
        "maker_fee_millibp": maker_fee_millibp, "taker_fee_millibp": 5000,
        "fee_currency": "USDC", "eligible": true, "rounding_scale": 8
    }))
    .unwrap()
}

/// Adds one path-risk axis to every affine map of the checked-in example.
fn widen(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match k.as_str() {
                    "coefficients" => x.as_array_mut().unwrap().push(serde_json::json!(0.0)),
                    "scale" => x.as_array_mut().unwrap().push(serde_json::json!(1.0)),
                    "shift" => x.as_array_mut().unwrap().push(serde_json::json!(0.0)),
                    _ => widen(x),
                }
            }
            for k in ["drift", "variance"] {
                if let Some(a) = m.get_mut(k).and_then(|a| a.as_array_mut()) {
                    a.push(
                        serde_json::json!({"intercept":0,"coefficients":[0.0,0.0],"nonlinear":[]}),
                    );
                }
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(widen),
        _ => {}
    }
}

fn zero() -> Affine {
    Affine {
        intercept: 0.,
        coefficients: vec![0., 0.],
        nonlinear: vec![],
    }
}

fn health(engine: &Engine, now: u64) -> AccountHealth {
    let until = now + 900 * MS;
    AccountHealth {
        observed_ns: now,
        valid_until_ns: until,
        mark_price: 500,
        equity: 10_000_000,
        free_margin: 10_000_000,
        position_equity: None,
        reconciled_position: engine.state().ledger.position,
        facts_version: engine.state().sequence + 1,
        public_valid_until_ns: until,
        private_valid_until_ns: until,
        strategy_valid_until_ns: until,
        transport_valid_until_ns: until,
        book_epoch: engine.state().book.epoch,
        book_sequence: engine.state().book.sequence,
    }
}

fn snapshot(engine: &Engine, now: u64, orders: Vec<mm_core::recovery::OrderFact>) -> Event {
    Event::Reconciliation(Box::new(mm_core::recovery::Snapshot {
        identity: engine.state().config.contract.identity.clone(),
        started_ns: now,
        completed_ns: now,
        private_watermarks: BTreeMap::from([("private/test".into(), 1)]),
        complete_orders: true,
        complete_fills: true,
        complete_cash: true,
        position: engine.state().ledger.position,
        equivalent_cash: engine.state().ledger.cash_product_atoms,
        equivalent_cash_tolerance: 0,
        money_decimals: engine.state().config.contract.money_decimals,
        orders,
        evidence_hash: "f".repeat(64),
    }))
}

struct Fixture {
    engine: Engine,
    directory: std::path::PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Reconciled, healthy, deadman-armed engine whose controller has just
/// decided a one-lot post-only bid (command 1, order 1) at tick 99, the touch
/// of a 495/505 book (2 ticks wide).
fn decided(name: &str, config: Config) -> Fixture {
    decided_at_mark(name, config, None)
}

/// As `decided`, with an official mark received at 0 before the account
/// health (whose mark of 500 is otherwise taken as the official one).
fn decided_at_mark(name: &str, config: Config, mark: Option<i64>) -> Fixture {
    let (mut f, delivered) = prepared_at_mark(name, config, mark);
    let proposal = f.engine.decide_continuous(delivered, 0).unwrap();
    assert_eq!(proposal.plan.commands.len(), 1);
    f
}
/// As `decided_at_mark`, stopped before the decision: the fixture and the
/// delivery it decides on.
fn prepared_at_mark(name: &str, config: Config, mark: Option<i64>) -> (Fixture, Delivered) {
    let directory = std::env::temp_dir().join(format!(
        "safe-exit-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let mut engine = Engine::create(&directory.join("state.wal"), config, 1_000_000).unwrap();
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
            source: "private/test".into(),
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
        .apply(Event::RequestCounters {
            time: TIME,
            counters: vec![CounterSnapshot {
                dimension: "account".into(),
                window_start_ms: 0,
                used: 0,
            }],
        })
        .unwrap();
    engine.apply(snapshot(&engine, 0, vec![])).unwrap();
    if let Some(price_atoms) = mark {
        engine
            .apply(Event::OfficialMark(mm_core::facts::OfficialMark {
                price_atoms,
                receive_ns: 0,
            }))
            .unwrap();
    }
    let mut account = health(&engine, 0);
    if let Some(price_atoms) = mark {
        account.mark_price = price_atoms;
    }
    engine.apply(Event::Health(account)).unwrap();
    engine.apply(Event::DeadmanRequested { now_ns: 0 }).unwrap();
    engine
        .apply(Event::DeadmanConfirmed {
            now_ns: 0,
            generation: 1,
            countdown_ms: 10_000,
        })
        .unwrap();

    let mut json: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    widen(&mut json);
    json["dimension"] = serde_json::json!(2);
    json["domain"]["axes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!([0.0, 1.0]));
    json["domain"]["maximum_nodes"] = serde_json::json!(100);
    let mut program: Program = serde_json::from_value(json).unwrap();
    program.identity = engine.state().config.contract.identity.clone();
    program.contract = Some(engine.state().config.contract.clone());
    program.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    program.binding.features = vec![Feature::RiskBudget { index: 0 }];
    let mut submitted = program.modes[0].clone();
    submitted.resource_rank = 0;
    program.modes.push(submitted);
    program.domain.modes = 2;
    program.binding.mode_signatures.push("c".repeat(64));
    program.risk_budgets = vec![RiskBudget {
        axis: 1,
        terminal_loss: vec![vec![zero(), zero()], vec![zero(), zero()]],
        minimum: 0.,
        maximum: 1.,
    }];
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
            scale: vec![1., 1.],
            shift: vec![0., 0.],
            couplings: vec![],
        },
        // Synthetic reward so the controller selects the post; not a calibrated model.
        wealth: Affine {
            intercept: 100.,
            coefficients: vec![0., 0.],
            nonlinear: vec![],
        },
    });
    let mut artifact = program.compile().unwrap().artifact;
    artifact.value.error = test_only_error_budget(1e-6);
    // The no-new-risk value the gate compares posts with, same budget.
    if let Some(restricted) = artifact.restricted_value.as_mut() {
        restricted.error = test_only_error_budget(1e-6);
    }
    // The gated value for these budgets (as the release solves it).
    artifact.gated_value = artifact.solve_gated(&program.numerical).unwrap();
    // Û gets the same test-only budget of its own (unknown, no new risk).
    if let Some(gated) = artifact.gated_value.as_mut() {
        gated.value.error = test_only_error_budget(1e-6);
    }
    // A test-only session residual budget D (unknown, no new risk).
    artifact.residual_budget = Some(1.0);
    let model_hash = fingerprint(&artifact.model).unwrap();
    engine.install_continuous(artifact, vec![1.]).unwrap();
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
    engine
        .apply(Event::ObservedPrior {
            initial: Box::new(State {
                mode: 0,
                coordinates: vec![0.5, 1.],
            }),
            received: Box::new(delivered.clone()),
            model_hash,
            evidence_hash: "b".repeat(64),
            now_ns: 0,
        })
        .unwrap();
    (Fixture { engine, directory }, delivered)
}

/// Ruling B, the session residual ledger: the fixture's release posts with
/// an empty ledger; once the ledger Σ ρ_k exceeds the release's budget D it
/// adds no risk (the safe exit, here no post), and with D unknown it adds
/// none either. Then an applied decision adds its residual to the ledger.
#[test]
fn a_residual_ledger_beyond_its_budget_or_an_unknown_budget_adds_no_risk() {
    let (mut f, delivered) = prepared_at_mark("residual-ledger", config(true, true), None);
    let posts = |plan: &mm_core::joint::control::Plan| {
        plan.commands
            .iter()
            .any(|c| matches!(c.action, Action::Post { .. }))
    };
    let state = f.engine.state().clone();
    let artifact = state.continuous.clone().unwrap();
    assert_eq!(artifact.residual_budget, Some(1.0));
    let open = artifact.propose(&state, &delivered, 0).unwrap();
    assert!(posts(&open.plan), "{:?}", open.decision);
    // Spent beyond D: no new risk.
    let mut spent = state.clone();
    spent.continuous_residual = 1.5;
    let latched = artifact.propose(&spent, &delivered, 0).unwrap();
    assert!(!posts(&latched.plan), "{:?}", latched.decision);
    // D unknown: no new risk.
    let mut unknown = (*artifact).clone();
    unknown.residual_budget = None;
    let refused = unknown.propose(&state, &delivered, 0).unwrap();
    assert!(!posts(&refused.plan), "{:?}", refused.decision);
    // The applied decision books its residual.
    let proposal = f.engine.decide_continuous(delivered, 0).unwrap();
    let rho = proposal.decision.residual.unwrap_or(0.0).max(0.0);
    assert_eq!(f.engine.state().continuous_residual, rho);
}
/// As `posted`, with the bid admitted for sending.
fn posted(name: &str, config: Config) -> Fixture {
    let f = decided(name, config);
    assert_eq!(
        f.engine.state().commands[&1].status,
        CommandStatus::Prepared
    );
    f
}

fn receipt(command_id: u64, total: i64, filled: i64, terminal: bool) -> Event {
    Event::Receipt(Receipt {
        command_id,
        accepted: true,
        total,
        filled,
        terminal,
        evidence: format!("order-{command_id}"),
    })
}

fn fill(order_id: u64, id: u64, side: i64, quantity: i64, fee: Option<i128>) -> Event {
    Event::Fill {
        order_id,
        trade: Trade {
            symbol: "BTCUSDC".into(),
            id,
            side,
            quantity,
            price: 495,
            fee,
            fee_residual: 0,
        },
    }
}

/// Long one lot through the controller's bid: admitted, acknowledged as
/// resting, then fully executed by one private fill.
fn long_one(name: &str, config: Config, fee: Option<i128>) -> Fixture {
    let mut f = posted(name, config);
    f.engine.take_command(1, MS, TIME).unwrap();
    f.engine.apply(receipt(1, 1, 0, false)).unwrap();
    f.engine.apply(fill(1, 7, 1, 1, fee)).unwrap();
    assert_eq!(f.engine.state().ledger.position, 1);
    f
}

#[test]
fn controller_bid_reaches_a_filled_long_position() {
    let f = long_one("smoke", config(true, false), Some(0));
    assert_eq!(f.engine.state().orders[&1].order.filled, 1);
}

fn filled_fact(engine: &Engine) -> mm_core::recovery::OrderFact {
    let order = &engine.state().orders[&1];
    mm_core::recovery::OrderFact {
        id: 1,
        generation: order.generation,
        side: 1,
        total: 1,
        filled: 1,
        terminal: true,
    }
}

/// Venue snapshot after the bid was completely filled (Binance FILLED).
fn reconcile_filled(f: &mut Fixture, now: u64) {
    let event = snapshot(&f.engine, now, vec![filled_fact(&f.engine)]);
    f.engine.apply(event).unwrap();
}

fn next_id(engine: &Engine) -> u64 {
    engine
        .state()
        .commands
        .keys()
        .next_back()
        .copied()
        .unwrap_or(0)
        + 1
}

/// The scheduler's emergency step and, as JSON, the exit it reports.
fn emergency(engine: &Engine, now: u64) -> (Plan, serde_json::Value) {
    let work = engine.next_work(now, next_id(engine)).unwrap();
    let json = serde_json::to_value(&work).unwrap();
    match work {
        mm_core::engine::Work::Emergency { plan, .. } => (plan, json["Emergency"]["exit"].clone()),
        other => panic!("expected an emergency step, got {other:?}"),
    }
}

/// Journals the emergency plan and admits its first command for sending.
fn send_first(f: &mut Fixture, plan: Plan, now: u64) -> u64 {
    let id = plan.commands[0].id;
    f.engine
        .apply(Event::Prepare {
            plan,
            now_ns: now,
            expires_ns: now + 1_000 * MS,
        })
        .unwrap();
    f.engine.take_command(id, now + 1, TIME).unwrap();
    assert_eq!(
        f.engine.state().commands[&id].status,
        CommandStatus::Attempted
    );
    id
}

fn assert_reduce(plan: &Plan, limit: Option<i64>) {
    assert_eq!(plan.commands.len(), 1, "{plan:?}");
    assert!(
        matches!(plan.commands[0].action, Action::Reduce { side: -1, lots: 1, limit: l } if l == limit),
        "{plan:?}"
    );
}

// g3-27: the controller's bid rests, then one private fill completes it. The
// order must close in that event, and the venue's FILLED record must agree.
#[test]
fn completely_filled_resting_order_is_terminal_and_reconciles() {
    let mut f = long_one("filled", config(false, true), Some(0));
    assert!(f.engine.state().orders[&1].order.terminal);
    reconcile_filled(&mut f, 2 * MS);
    let report = f.engine.state().recovery.as_ref().unwrap();
    assert!(report.issues.is_empty(), "{:?}", report.issues);
    assert!(f.engine.state().halted.is_empty());
}

// g2-05: an unresolved fee blocks new risk, not the reduce-only exit.
#[test]
fn missing_fee_does_not_block_loss_limit_reduce() {
    let mut f = long_one("fee", config(false, true), None);
    assert_eq!(f.engine.state().ledger.missing_fees(), 1);
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    reconcile_filled(&mut f, 2 * MS);
    assert!(
        f.engine
            .state()
            .recovery
            .as_ref()
            .unwrap()
            .issues
            .contains(&"unresolved_fees".into())
    );
    let (plan, _) = emergency(&f.engine, 3 * MS);
    assert_reduce(&plan, None);
    send_first(&mut f, plan, 3 * MS);
}

// g3-04: account facts showing an exhausted margin/loss budget are accepted
// as evidence, latch a reduce-tier halt, and the reduce can still be sent
// without any remaining budget.
#[test]
fn exhausted_budget_health_is_accepted_and_reduce_still_sends() {
    let mut f = long_one("budget", config(false, true), Some(0));
    reconcile_filled(&mut f, 2 * MS);
    let mut h = health(&f.engine, 2 * MS);
    h.equity = 0;
    f.engine.apply(Event::Health(h)).unwrap();
    assert!(f.engine.state().halted.contains("risk_budget_exceeded"));
    let (plan, _) = emergency(&f.engine, 3 * MS);
    assert_reduce(&plan, None);
    send_first(&mut f, plan, 3 * MS);
}

// g3-04: any trip clears safety.health; the emergency cancel of a resting
// order must still pass admission instead of stopping the driver.
#[test]
fn emergency_cancel_needs_no_safety_health() {
    let mut f = posted("cancel", config(false, false));
    f.engine.take_command(1, MS, TIME).unwrap();
    f.engine.apply(receipt(1, 1, 0, false)).unwrap();
    f.engine
        .apply(Event::Trip {
            reason: "private_connection_lost".into(),
        })
        .unwrap();
    assert!(f.engine.state().safety.health.is_none());
    let (plan, _) = emergency(&f.engine, 2 * MS);
    assert!(matches!(
        plan.commands.as_slice(),
        [Command {
            action: Action::Cancel {
                key: OrderKey { id: 1, .. }
            },
            ..
        }]
    ));
    send_first(&mut f, plan, 2 * MS);
}

// g6-23: a model fault (as after a restart or an unsupported observation)
// stops new risk and cancels; it never sends a market order on inventory.
#[test]
fn model_fault_cancels_only_and_reports_residual() {
    let mut f = long_one("model", config(false, true), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "model_observation_unsupported".into(),
        })
        .unwrap();
    reconcile_filled(&mut f, 2 * MS);
    let (plan, exit) = emergency(&f.engine, 3 * MS);
    assert!(plan.commands.is_empty(), "{plan:?}");
    assert_eq!(exit["tier"], "CancelOnly");
    assert_eq!(exit["residual_position"], 1);
    assert_eq!(exit["residual_reason"], "cancel_only_tier");
}

// g3-28: with only the reduce-only limit capability the exit is a limit at
// the observed touch (bid 495 atoms = tick 99), not an unsupported market.
#[test]
fn limit_only_contract_exits_with_touch_limit() {
    let mut f = long_one("limit", config(true, false), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    reconcile_filled(&mut f, 2 * MS);
    let (plan, _) = emergency(&f.engine, 3 * MS);
    assert_reduce(&plan, Some(99));
    send_first(&mut f, plan, 3 * MS);
}

// g3-28: without any reduce capability the emergency keeps the cancelled
// state and reports the residual; scheduling it is not an error.
#[test]
fn missing_reduce_capability_reports_residual_without_error() {
    let mut f = long_one("nocap", config(false, false), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    reconcile_filled(&mut f, 2 * MS);
    let (plan, exit) = emergency(&f.engine, 3 * MS);
    assert!(plan.commands.is_empty(), "{plan:?}");
    assert_eq!(exit["tier"], "Reduce");
    assert_eq!(exit["residual_position"], 1);
    assert_eq!(exit["residual_reason"], "no_reduce_capability");
}

#[test]
fn startup_requires_cancel_and_one_reduce_form() {
    assert!(config(false, false).contract.validate_safe_exit().is_err());
    assert!(config(true, false).contract.validate_safe_exit().is_ok());
    assert!(config(false, true).contract.validate_safe_exit().is_ok());
    let mut market_without_rules = config(false, true);
    market_without_rules.contract.market_limits = None;
    assert!(market_without_rules.contract.validate_safe_exit().is_err());
}

// Operator flattening is explicit; shutdown and unknown reasons only cancel.
#[test]
fn only_declared_risk_triggers_reduce() {
    for (event, tier) in [
        (
            Event::Trip {
                reason: "shutdown_requested".into(),
            },
            "CancelOnly",
        ),
        (
            Event::Trip {
                reason: "operator".into(),
            },
            "CancelOnly",
        ),
        (
            Event::TripReduce {
                reason: "operator".into(),
            },
            "Reduce",
        ),
        (
            Event::Trip {
                reason: "watchdog_takeover".into(),
            },
            "Reduce",
        ),
    ] {
        let mut f = long_one("tier", config(false, true), Some(0));
        f.engine.apply(event).unwrap();
        reconcile_filled(&mut f, 2 * MS);
        let (plan, exit) = emergency(&f.engine, 3 * MS);
        assert_eq!(exit["tier"], tier);
        assert_eq!(plan.commands.is_empty(), tier == "CancelOnly");
    }
}

// The kernel journals the emergency with its tier and reasons, and refuses a
// plan or exit it did not derive itself.
#[test]
fn safe_exit_event_must_match_kernel_derivation() {
    let mut f = long_one("event", config(false, true), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    reconcile_filled(&mut f, 2 * MS);
    let (exit, plan) = f
        .engine
        .state()
        .exit_plan(3 * MS, next_id(&f.engine))
        .unwrap()
        .unwrap();
    assert_eq!(exit.reasons, vec!["mark_loss_limit".to_string()]);
    let mut forged = exit.clone();
    forged.tier = mm_core::engine::ExitTier::CancelOnly;
    let apply = |f: &mut Fixture, exit| {
        f.engine.apply(Event::SafeExit {
            exit,
            plan: plan.clone(),
            now_ns: 3 * MS,
            expires_ns: 1_000 * MS,
        })
    };
    assert!(apply(&mut f, forged).is_err());
    apply(&mut f, exit).unwrap();
}

// A trip after the reduce was prepared makes the position unconfirmed; the
// prepared reduce is no longer sendable, so a driver waits instead of failing.
#[test]
fn prepared_reduce_is_held_after_a_new_trip() {
    let mut f = long_one("held", config(false, true), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    reconcile_filled(&mut f, 2 * MS);
    let (plan, _) = emergency(&f.engine, 3 * MS);
    let id = plan.commands[0].id;
    f.engine
        .apply(Event::Prepare {
            plan,
            now_ns: 3 * MS,
            expires_ns: 1_000 * MS,
        })
        .unwrap();
    assert!(f.engine.state().safety_sendable(id, 3 * MS));
    f.engine
        .apply(Event::Trip {
            reason: "private_connection_lost".into(),
        })
        .unwrap();
    assert!(!f.engine.state().safety_sendable(id, 3 * MS));
    assert!(f.engine.take_command(id, 3 * MS, TIME).is_err());
}

// Reduce-only admission never grows absolute inventory: an oversize or
// same-direction reduce is refused even though the halt itself allows exits,
// and new risk stays refused.
#[test]
fn reduce_cannot_cross_zero_or_add_risk() {
    let mut f = long_one("bounds", config(false, true), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    reconcile_filled(&mut f, 2 * MS);
    let id = next_id(&f.engine);
    let prepare = |f: &mut Fixture, action| {
        f.engine.apply(Event::Prepare {
            plan: Plan {
                commands: vec![Command {
                    id,
                    after_ack: vec![],
                    action,
                }],
            },
            now_ns: 3 * MS,
            expires_ns: 1_000 * MS,
        })
    };
    for action in [
        Action::Reduce {
            side: -1,
            lots: 2,
            limit: None,
        },
        Action::Reduce {
            side: 1,
            lots: 1,
            limit: None,
        },
        Action::Post {
            key: OrderKey {
                id: 9,
                generation: 1,
            },
            side: -1,
            price: 101,
            lots: 1,
        },
    ] {
        assert!(prepare(&mut f, action.clone()).is_err(), "{action:?}");
    }
    prepare(
        &mut f,
        Action::Reduce {
            side: -1,
            lots: 1,
            limit: None,
        },
    )
    .unwrap();
}

// A trip may hide fills: without a fresh complete snapshot the exit only
// cancels and asks for reconciliation; it never reduces a guessed position.
#[test]
fn unreconciled_trip_waits_for_snapshot_before_reducing() {
    let mut f = long_one("unconfirmed", config(false, true), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    assert!(!f.engine.state().position_confirmed);
    let work = f.engine.next_work(3 * MS, next_id(&f.engine)).unwrap();
    assert!(matches!(work, mm_core::engine::Work::Reconcile), "{work:?}");
    let (_, plan) = f
        .engine
        .state()
        .exit_plan(3 * MS, next_id(&f.engine))
        .unwrap()
        .unwrap();
    assert!(plan.commands.is_empty(), "{plan:?}");
}

// The venue still shows quantity live on an own order the kernel closed: a
// reduce could self-match it, so the position is not treated as confirmed.
#[test]
fn venue_live_quantity_unknown_to_kernel_blocks_reduce() {
    let mut f = long_one("hidden", config(false, true), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    let mut fact = filled_fact(&f.engine);
    fact.total = 2;
    fact.terminal = false;
    let event = snapshot(&f.engine, 2 * MS, vec![fact]);
    f.engine.apply(event).unwrap();
    assert!(!f.engine.state().position_confirmed);
    let work = f.engine.next_work(3 * MS, next_id(&f.engine)).unwrap();
    assert!(matches!(work, mm_core::engine::Work::Reconcile), "{work:?}");
}

// A rejected upsizing amend leaves the old total; if executions already
// reached it the order is closed rather than left live with nothing left.
#[test]
fn rejected_amend_closes_an_order_filled_to_its_old_total() {
    let mut order = mm_core::orders::Order::new(1, 2).unwrap();
    order.reconcile(2, 0, false).unwrap();
    order
        .begin(mm_core::orders::Pending::Amend { new_total: 3 })
        .unwrap();
    order.fill(1, 2).unwrap();
    order.close_if_filled();
    assert!(!order.terminal);
    order.reject_command().unwrap();
    assert!(order.terminal);
    assert_eq!(order.remaining_bound(), 0);
}

// Integration of model liveness with the safe-exit tiers: a model outage is
// not a halt, so the latched emergency stays empty and never reduces, yet the
// resting quote must still be cancellable through the kernel's cancel set.
#[test]
fn model_outage_cancels_resting_order_without_latching_an_emergency() {
    let mut f = posted("outage", config(true, true));
    f.engine.take_command(1, MS, TIME).unwrap();
    f.engine.apply(receipt(1, 1, 0, false)).unwrap();
    f.engine
        .apply(Event::ModelUnavailable {
            reason: "continuous state outside value support".into(),
            now_ns: 2 * MS,
        })
        .unwrap();
    let state = f.engine.state();
    assert!(state.halted.is_empty(), "{:?}", state.halted);
    assert!(state.model_unavailable.is_some());
    assert!(
        state
            .exit_plan(2 * MS, next_id(&f.engine))
            .unwrap()
            .is_none()
    );
    assert!(
        f.engine
            .emergency_plan(next_id(&f.engine))
            .unwrap()
            .commands
            .is_empty()
    );
    let cancels = state.resting_cancels(next_id(&f.engine)).unwrap();
    assert!(
        matches!(
            cancels.as_slice(),
            [Command {
                action: Action::Cancel {
                    key: OrderKey { id: 1, .. }
                },
                ..
            }]
        ),
        "{cancels:?}"
    );
    send_first(&mut f, Plan { commands: cancels }, 2 * MS);
    // The cancel is now pending: nothing further is offered until reconciled.
    assert!(
        f.engine
            .state()
            .resting_cancels(next_id(&f.engine))
            .unwrap()
            .is_empty()
    );
}

// An unsent post abandoned by the outage leaves no live order to cancel.
#[test]
fn model_outage_abandons_unsent_post_and_leaves_nothing_to_cancel() {
    let mut f = posted("outage-unsent", config(true, true));
    f.engine
        .apply(Event::ModelUnavailable {
            reason: "unregistered batch".into(),
            now_ns: MS,
        })
        .unwrap();
    let state = f.engine.state();
    assert_eq!(state.commands[&1].status, CommandStatus::Abandoned);
    assert!(state.orders[&1].order.terminal);
    assert!(
        state
            .resting_cancels(next_id(&f.engine))
            .unwrap()
            .is_empty()
    );
}

fn refuse_reduce(f: &mut Fixture, id: u64, now: u64) {
    f.engine
        .apply(Event::Receipt(Receipt {
            command_id: id,
            accepted: false,
            total: 0,
            filled: 0,
            terminal: false,
            evidence: format!("refused-{id}"),
        }))
        .unwrap();
    f.engine
        .apply(Event::ReduceRefused {
            command_id: id,
            now_ns: now,
        })
        .unwrap();
}

// Integration finding: a reduce refused as "would not reduce position" was
// released at once and planned again next turn, resent every round. The
// refusal now casts doubt on the position: reconcile first, back off, and stop
// reducing after a bounded number of refusals.
#[test]
fn reduce_refused_as_not_reducing_reconciles_backs_off_then_trips() {
    use mm_core::engine::{
        MAXIMUM_REDUCE_REFUSALS, REDUCE_REFUSAL_BACKOFF_NS, REDUCE_REFUSED_HALT,
    };
    let mut f = long_one("refused", config(false, true), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    let mut now = 2 * MS;
    reconcile_filled(&mut f, now);
    for refusal in 1..=MAXIMUM_REDUCE_REFUSALS {
        now += MS;
        let (plan, _) = emergency(&f.engine, now);
        assert_reduce(&plan, None);
        let id = send_first(&mut f, plan, now);
        refuse_reduce(&mut f, id, now + 2);
        assert_eq!(f.engine.state().reduce_refusals, refusal);
        assert!(!f.engine.state().position_confirmed);
        if refusal == MAXIMUM_REDUCE_REFUSALS {
            break;
        }
        // Not resent before an account snapshot.
        let work = f.engine.next_work(now + 3, next_id(&f.engine)).unwrap();
        assert!(matches!(work, mm_core::engine::Work::Reconcile), "{work:?}");
        reconcile_filled(&mut f, now + 3);
        assert!(f.engine.state().position_confirmed);
        // Nor inside the backoff after it.
        let (_, plan) = f
            .engine
            .state()
            .exit_plan(now + 4, next_id(&f.engine))
            .unwrap()
            .unwrap();
        assert!(plan.commands.is_empty(), "{plan:?}");
        let (plan, exit) = emergency(&f.engine, now + 4);
        assert!(plan.commands.is_empty());
        assert_eq!(exit["residual_reason"], "reduce_refusal_backoff");
        now += 2 + (REDUCE_REFUSAL_BACKOFF_NS << (refusal - 1));
    }
    assert!(f.engine.state().halted.contains(REDUCE_REFUSED_HALT));
    // Reconciled again, no reduce is ever planned: cancel-only from here.
    now += 10 * REDUCE_REFUSAL_BACKOFF_NS;
    reconcile_filled(&mut f, now);
    let (plan, exit) = emergency(&f.engine, now + 1);
    assert!(plan.commands.is_empty(), "{plan:?}");
    assert_eq!(exit["residual_reason"], "reduce_refused_repeatedly");
    assert_eq!(exit["residual_position"], 1);
    // Review: the refusal count only reset on an accepted reduce, which can
    // never be planned once the count is at its bound, so the exit stayed
    // locked even after the operator cleared the halt on a complete
    // reconciliation (and across restarts, since the count is replayed).
    let hash = f
        .engine
        .state()
        .recovery
        .as_ref()
        .unwrap()
        .snapshot_hash
        .clone();
    f.engine
        .apply(Event::ClearTrip {
            reason: REDUCE_REFUSED_HALT.into(),
            reconciliation_hash: hash,
        })
        .unwrap();
    assert_eq!(f.engine.state().reduce_refusals, 0);
    let (plan, _) = emergency(&f.engine, now + 2);
    assert_reduce(&plan, None);
}

// The event only follows the refusal receipt of a reduce.
#[test]
fn reduce_refusal_event_requires_a_rejected_reduce() {
    let mut f = long_one("refusal-guard", config(false, true), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    reconcile_filled(&mut f, 2 * MS);
    let (plan, _) = emergency(&f.engine, 3 * MS);
    let id = send_first(&mut f, plan, 3 * MS);
    // Still attempted: not a refusal.
    assert!(
        f.engine
            .apply(Event::ReduceRefused {
                command_id: id,
                now_ns: 3 * MS + 2,
            })
            .is_err()
    );
    // The controller's filled bid is not a reduce.
    assert!(
        f.engine
            .apply(Event::ReduceRefused {
                command_id: 1,
                now_ns: 3 * MS + 2,
            })
            .is_err()
    );
    assert_eq!(f.engine.state().reduce_refusals, 0);
}

/// The controller's bid was decided but is not admitted: it waits, is never
/// sendable, books no order and lapses unsent.
fn assert_quote_withheld(f: &mut Fixture) {
    let intent = &f.engine.state().commands[&1];
    assert_eq!(intent.status, CommandStatus::Waiting);
    assert!(!f.engine.state().orders.contains_key(&1));
    assert!(f.engine.take_command(1, MS, TIME).is_err());
    let expires = f.engine.state().commands[&1].expires_ns;
    f.engine
        .apply(Event::ExpireUnsent { now_ns: expires })
        .unwrap();
    assert_eq!(
        f.engine.state().commands[&1].status,
        CommandStatus::Abandoned
    );
}

// #61 static fee gate on quote admission: half of the 2-tick touch spread is
// 5 atoms on a 495 bid, about 101 bp. A maker fee above that withholds it.
#[test]
fn quote_whose_half_spread_does_not_cover_the_maker_fee_is_withheld() {
    let mut config = config(false, true);
    config.contract.fee_schedule = Some(fees(110_000));
    assert_quote_withheld(&mut decided("fee-gate", config));
    // A smaller fee admits the same decision.
    let mut config = quoting_config();
    config.contract.fee_schedule = Some(fees(90_000));
    posted("fee-gate-ok", config);
}

// The configured margin is added to the fee before the comparison.
#[test]
fn fee_gate_margin_is_configurable() {
    let mut config = quoting_config();
    config.contract.fee_schedule = Some(fees(50_000));
    config.fee_gate.safety_margin_millibp = 60_000;
    assert_quote_withheld(&mut decided("fee-margin", config));
    let mut config = quoting_config();
    config.contract.fee_schedule = Some(fees(50_000));
    config.fee_gate.safety_margin_millibp = 40_000;
    posted("fee-margin-ok", config);
}

// Default on: without an eligible schedule the fee cannot be checked, so no
// quote is admitted. Disabled explicitly, the gate admits it.
#[test]
fn fee_gate_is_on_by_default_and_needs_an_eligible_schedule() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let default: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    assert!(default.fee_gate.enabled);
    let mut config = quoting_config();
    config.contract.fee_schedule = None;
    assert_quote_withheld(&mut decided("fee-none", config));
    let mut config = quoting_config();
    config.contract.fee_schedule.as_mut().unwrap().eligible = false;
    assert_quote_withheld(&mut decided("fee-ineligible", config));
    let mut config = quoting_config();
    config.contract.fee_schedule = None;
    config.fee_gate.enabled = false;
    posted("fee-off", config);
}

// Audit C3: the fee gate also subtracts the conservative post-fill
// displacement of the quote's cell. With the Kraken public baseline (a join
// fill moves -2.43 bp against the order; a standard 2 bp maker fee) a join
// on a 1-tick touch earns about 0.025 bp of half spread on BTC and must be
// refused. On the fixture's 2-tick touch (101 bp half spread) the same
// numbers scaled to the spread are used: a displacement that eats the half
// spread net of the fee withholds the quote.
#[test]
fn the_fee_gate_refuses_a_quote_whose_cell_loses_to_adverse_selection() {
    use mm_core::contracts::half_spread_covers_maker_fee;
    // Kraken baseline on PF_XBTUSD-like units: tick 1 (atoms of 0.5 USD
    // would only halve it), bid 100,000, 1-tick touch: fee 2 bp + margin
    // 0.1 bp - (-2.43 bp) = 4.53 bp effective per leg.
    let effective = 2_000 + 100 + 2_430;
    assert!(!half_spread_covers_maker_fee(effective, 1, 100_000, 1).unwrap());
    // Without the displacement the 1-tick spread already fails the 2 bp fee;
    // with a rebate it would pass the old gate and fails only with C3.
    assert!(half_spread_covers_maker_fee(-1_000 + 100, 1, 100_000, 1).unwrap());
    assert!(!half_spread_covers_maker_fee(-1_000 + 100 + 2_430, 1, 100_000, 1).unwrap());
    // In the kernel: maker fee 90 bp passes the 101 bp half spread alone...
    let mut config = quoting_config();
    config.contract.fee_schedule = Some(fees(90_000));
    posted("as-neutral", config);
    // ... but not once the cell's fill moves 15 bp against the order.
    let mut config = quoting_config();
    config.contract.fee_schedule = Some(fees(90_000));
    config.fee_gate.adverse_selection = Some(adverse_selection(-15_000));
    assert_quote_withheld(&mut decided("as-adverse", config));
    // A favourable cell admits a quote the fee alone would refuse
    // (110 bp fee, 101 bp half spread, +20 bp displacement).
    let mut config = quoting_config();
    config.contract.fee_schedule = Some(fees(110_000));
    config.fee_gate.adverse_selection = Some(adverse_selection(20_000));
    posted("as-favourable", config);
}

// Unknown adverse selection adds no risk: no table, or no cell for the
// quote, withholds it.
#[test]
fn a_quote_without_an_adverse_selection_estimate_is_withheld() {
    let mut config = quoting_config();
    config.fee_gate.adverse_selection = None;
    assert_quote_withheld(&mut decided("as-none", config));
    let mut config = quoting_config();
    let mut table = adverse_selection(0);
    table.cells.retain(|c| c.spread_ticks != 2);
    config.fee_gate.adverse_selection = Some(table);
    assert_quote_withheld(&mut decided("as-other-cell", config));
}

/// The bid of `posted` with the touch narrowed after its admission: an ask
/// at 500 joins the 495/505 book, so the half spread is half a tick (about
/// 50 bp on 495). Health and the book stay valid.
fn narrowed(name: &str, maker_fee_millibp: i64) -> Fixture {
    let mut config = quoting_config();
    config.contract.fee_schedule = Some(fees(maker_fee_millibp));
    let mut f = posted(name, config);
    let now = f.engine.state().clock_ns;
    f.engine
        .apply(Event::BookDelta(mm_core::facts::Delta {
            epoch: 1,
            parent_sequence: 1,
            sequence: 2,
            receive_ns: now,
            bids: vec![],
            asks: vec![mm_core::facts::Level {
                price: 500,
                quantity: 1,
            }],
        }))
        .unwrap();
    assert!(f.engine.state().book.invalid.is_none());
    assert!(f.engine.state().health.is_some());
    f
}

// Review 2 §7: the fee gate only ran at activation, so a quote prepared on a
// wide book was still sent after the touch narrowed. It is checked again at
// the send: the attempt is refused, and the scheduler withdraws the quote.
#[test]
fn a_prepared_quote_is_withdrawn_once_the_spread_no_longer_covers_the_fee() {
    let mut f = narrowed("fee-recheck", 90_000);
    let refused = f.engine.take_command(1, MS, TIME).unwrap_err();
    assert!(refused.contains("maker fee"), "{refused}");
    assert_eq!(
        f.engine.state().commands[&1].status,
        CommandStatus::Prepared
    );
    let work = f.engine.next_work(MS, 2).unwrap();
    assert!(
        matches!(work, mm_core::engine::Work::Withdraw { command_id: 1 }),
        "{work:?}"
    );
    f.engine
        .apply(Event::WithdrawUnsent {
            command_id: 1,
            now_ns: MS,
        })
        .unwrap();
    let intent = &f.engine.state().commands[&1];
    assert_eq!(intent.status, CommandStatus::Abandoned);
    assert!(f.engine.state().orders[&1].order.terminal);
    // Nothing is left to send.
    assert!(f.engine.take_command(1, MS, TIME).is_err());
}

// The withdrawal is a replayed fact: it is refused while the quote still
// covers its fee, so the WAL cannot withdraw an admissible quote.
#[test]
fn a_quote_that_still_covers_its_fee_cannot_be_withdrawn() {
    let mut f = narrowed("fee-recheck-ok", 40_000);
    assert!(
        f.engine
            .apply(Event::WithdrawUnsent {
                command_id: 1,
                now_ns: MS,
            })
            .is_err()
    );
    assert!(matches!(
        f.engine.next_work(MS, 2).unwrap(),
        mm_core::engine::Work::Submit { command_id: 1 }
    ));
    f.engine.take_command(1, MS, TIME).unwrap();
}

fn quoting_config() -> Config {
    config(false, true)
}

// ---- Deadman renewal interval -------------------------------------------------
// The venue cancels every order once its countdown, restarted by each
// renewal it receives, runs out. Example policy: countdown 10 s, delivery
// budget 100 ms, so renewals are due (10000 − 100) / 3 = 3300 ms after the
// latest attempt, confirmed or lost. Driven on an injected clock.

const COUNTDOWN_MS: u64 = 10_000;
const STEP_MS: u64 = 100;

/// Reconciled, healthy engine without a model or a deadman renewal.
fn unrenewed(name: &str) -> Fixture {
    let directory = std::env::temp_dir().join(format!(
        "safe-exit-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let mut config = quoting_config();
    config.contract.price_band = None;
    let mut engine = Engine::create(&directory.join("state.wal"), config, RECORD).unwrap();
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
            source: "private/test".into(),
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
        .apply(Event::RequestCounters {
            time: TIME,
            counters: vec![CounterSnapshot {
                dimension: "account".into(),
                window_start_ms: 0,
                used: 0,
            }],
        })
        .unwrap();
    engine.apply(snapshot(&engine, 0, vec![])).unwrap();
    Fixture { engine, directory }
}

/// The venue's side: its countdown ends `COUNTDOWN_MS` after the latest
/// renewal it received (taken as received when requested, the earliest).
#[derive(Default)]
struct Venue {
    expires_ms: Option<u64>,
    cancelled_at_ms: Option<u64>,
    attempts: Vec<u64>,
    /// Times at which a prepared quote could not have been sent.
    unarmed_ms: Vec<u64>,
}

/// Runs the scheduler every `STEP_MS` over [from_ms, until_ms): account
/// health refreshed, a due renewal requested and, unless its attempt
/// number (1-based) is in `lost`, confirmed at once.
fn drive(f: &mut Fixture, venue: &mut Venue, from_ms: u64, until_ms: u64, lost: &[usize]) {
    for t in (from_ms..until_ms).step_by(STEP_MS as usize) {
        let now = t * MS;
        if venue.cancelled_at_ms.is_none() && venue.expires_ms.is_some_and(|e| t >= e) {
            venue.cancelled_at_ms = Some(t);
        }
        f.engine
            .apply(Event::Health(health(&f.engine, now)))
            .unwrap();
        let work = f.engine.next_work(now, 1).unwrap();
        if matches!(work, mm_core::engine::Work::RenewDeadman) {
            venue.attempts.push(t);
            f.engine
                .apply(Event::DeadmanRequested { now_ns: now })
                .unwrap();
            if !lost.contains(&venue.attempts.len()) {
                let generation = f.engine.state().safety.renewal_generation;
                f.engine
                    .apply(Event::DeadmanConfirmed {
                        now_ns: now,
                        generation,
                        countdown_ms: COUNTDOWN_MS,
                    })
                    .unwrap();
                venue.expires_ms = Some(t + COUNTDOWN_MS);
            }
        } else {
            assert!(
                matches!(work, mm_core::engine::Work::WaitUntil { .. }),
                "{work:?}"
            );
        }
        if !f.engine.state().safety.armed() {
            venue.unarmed_ms.push(t);
        }
    }
}

#[test]
fn renewals_are_due_one_interval_after_the_latest_attempt() {
    let mut f = unrenewed("dm-normal");
    let policy = &f.engine.state().safety.policy;
    // The example spells out the default.
    assert_eq!(
        policy.renewal_interval_ms,
        Some(policy.default_interval_ms())
    );
    assert_eq!(policy.renewal_interval_ms(), 3_300);
    let mut venue = Venue::default();
    drive(&mut f, &mut venue, 0, 30_000, &[]);
    assert_eq!(venue.cancelled_at_ms, None);
    let expected: Vec<u64> = (0..30_000).step_by(3_300).collect();
    assert_eq!(venue.attempts, expected);
    // Armed from the first confirmation on.
    assert!(venue.unarmed_ms.is_empty(), "{:?}", venue.unarmed_ms);
}

#[test]
fn one_or_two_lost_renewals_do_not_let_the_countdown_run_out() {
    for lost in [&[2][..], &[2, 3], &[5, 6], &[2, 4, 6, 8]] {
        let mut f = unrenewed("dm-lost");
        let mut venue = Venue::default();
        drive(&mut f, &mut venue, 0, 40_000, lost);
        assert_eq!(venue.cancelled_at_ms, None, "lost {lost:?}");
        assert!(
            venue.unarmed_ms.is_empty(),
            "lost {lost:?}: {:?}",
            venue.unarmed_ms
        );
        // A lost attempt is retried on the interval, not hammered.
        assert!(
            venue.attempts.windows(2).all(|w| w[1] - w[0] == 3_300),
            "{:?}",
            venue.attempts
        );
    }
}

// Three lost in a row: the third retry would be sent at 13200, after the
// countdown of the renewal at 0 ran out at 10000. From 9900 (one delivery
// budget before its end) nothing that adds risk may be sent, exactly as
// when a confirmed countdown simply runs out unrenewed; the next confirmed
// renewal arms again.
#[test]
fn three_lost_renewals_expire_like_an_unrenewed_countdown() {
    let mut f = unrenewed("dm-three");
    let mut venue = Venue::default();
    drive(&mut f, &mut venue, 0, 20_000, &[2, 3, 4]);
    assert_eq!(
        venue.attempts,
        [0, 3_300, 6_600, 9_900, 13_200, 16_500, 19_800]
    );
    assert_eq!(venue.cancelled_at_ms, Some(10_000));
    let unarmed: Vec<u64> = (9_900..13_200).step_by(STEP_MS as usize).collect();
    assert_eq!(venue.unarmed_ms, unarmed);

    // The same countdown left unrenewed after 0.
    let mut reference = unrenewed("dm-unrenewed");
    reference
        .engine
        .apply(Event::Health(health(&reference.engine, 0)))
        .unwrap();
    reference
        .engine
        .apply(Event::DeadmanRequested { now_ns: 0 })
        .unwrap();
    reference
        .engine
        .apply(Event::DeadmanConfirmed {
            now_ns: 0,
            generation: 1,
            countdown_ms: COUNTDOWN_MS,
        })
        .unwrap();
    for t in [9_899, 9_900, 10_000, 13_199] {
        let mut a = f.engine.state().safety.clone();
        let mut b = reference.engine.state().safety.clone();
        a.clock_ms = t;
        b.clock_ms = t;
        // `f` was renewed again at 13200; its armed window as of before then.
        a.confirmed = Some(mm_core::safety::Renewal {
            generation: 1,
            requested_at_ms: 0,
            confirmed_at_ms: Some(0),
        });
        assert_eq!(a.armed(), b.armed(), "t={t}");
        assert_eq!(a.armed(), t < 9_900, "t={t}");
    }
}

// While an attempt is in flight (inside its delivery budget) no other is
// requested; once past it, the attempt is lost and the next is due one
// interval after it.
#[test]
fn a_renewal_in_flight_is_not_repeated() {
    let mut f = unrenewed("dm-flight");
    f.engine.apply(Event::Health(health(&f.engine, 0))).unwrap();
    f.engine
        .apply(Event::DeadmanRequested { now_ns: 0 })
        .unwrap();
    let mut safety = f.engine.state().safety.clone();
    assert!(safety.renewal_in_flight() && !safety.renewal_due());
    assert!(matches!(
        f.engine.next_work(50 * MS, 1).unwrap(),
        mm_core::engine::Work::WaitUntil { at_ns } if at_ns == 100 * MS
    ));
    f.engine
        .apply(Event::Health(health(&f.engine, 50 * MS)))
        .unwrap();
    assert!(
        f.engine
            .apply(Event::DeadmanRequested { now_ns: 50 * MS })
            .unwrap_err()
            .contains("in flight")
    );
    // A late ACK is refused: the attempt is lost.
    assert!(
        f.engine
            .apply(Event::DeadmanConfirmed {
                now_ns: 100 * MS,
                generation: 1,
                countdown_ms: COUNTDOWN_MS,
            })
            .is_err()
    );
    safety.clock_ms = 100;
    assert!(!safety.renewal_in_flight() && !safety.renewal_due());
    assert_eq!(safety.renewal_due_at_ms(), 3_300);
    f.engine
        .apply(Event::Health(health(&f.engine, 3_300 * MS)))
        .unwrap();
    assert!(matches!(
        f.engine.next_work(3_300 * MS, 1).unwrap(),
        mm_core::engine::Work::RenewDeadman
    ));
}

#[test]
fn the_renewal_interval_must_survive_two_lost_renewals() {
    let policy = |interval: Option<u64>| mm_core::safety::Policy {
        provenance: "synthetic".into(),
        health_ttl_ms: 1_000,
        countdown_ms: COUNTDOWN_MS,
        delivery_budget_ms: 100,
        renewal_interval_ms: interval,
    };
    // 3 × 3300 + 100 = 10000: the third retry is confirmed by the end.
    policy(Some(3_300)).validate().unwrap();
    assert!(policy(Some(3_301)).validate().is_err());
    assert!(policy(Some(0)).validate().is_err());
    policy(None).validate().unwrap();
    assert_eq!(policy(None).renewal_interval_ms(), 3_300);
    // Kraken's whole-second countdowns: 60 s with a 1 s budget.
    let mut kraken = policy(None);
    kraken.countdown_ms = 60_000;
    kraken.delivery_budget_ms = 1_000;
    assert_eq!(kraken.renewal_interval_ms(), 19_666);
    kraken.validate().unwrap();
}

// ---- Venue price band (Binance PERCENT_PRICE) ---------------------------------
// The controller's bid is at 495 atoms (tick 99 of 5 atoms). With a band, a
// post or amend is admitted and sent only inside mark × [down, up], narrowed
// by the margin, against a mark at most `maximum_mark_age_ms` old.

fn banded(up: i64, margin_bp: u32) -> Config {
    let mut config = quoting_config();
    config.contract.price_band = Some(mm_core::PriceBand {
        multiplier_up: up,
        multiplier_down: 8_500,
        multiplier_decimals: 4,
    });
    config.price_band_gate.safety_margin_bp = margin_bp;
    config
}

// Inclusive at the edge: 450 × 1.1 = 495 admits the 495 bid; 449 × 1.1 =
// 493.9 withholds it.
#[test]
fn a_bid_above_mark_times_multiplier_up_is_withheld() {
    posted_at_mark("band-edge", banded(11_000, 0), 450);
    let mut f = decided_at_mark("band-over", banded(11_000, 0), Some(449));
    assert_quote_withheld(&mut f);
}

// The margin narrows the band: 450 × 1.1 × (1 − 10 bp) = 494.505 < 495.
#[test]
fn the_price_band_margin_withholds_a_bid_at_the_edge() {
    let mut f = decided_at_mark("band-margin", banded(11_000, 10), Some(450));
    assert_quote_withheld(&mut f);
    posted_at_mark("band-margin-ok", banded(11_000, 9), 451);
    // The checked-in default is 10 bp and 3 s.
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let default: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    assert_eq!(default.price_band_gate, Default::default());
    assert_eq!(default.price_band_gate.safety_margin_bp, 10);
    assert_eq!(default.price_band_gate.maximum_mark_age_ms, 3_000);
}

fn posted_at_mark(name: &str, config: Config, mark: i64) -> Fixture {
    let f = decided_at_mark(name, config, Some(mark));
    assert_eq!(
        f.engine.state().commands[&1].status,
        CommandStatus::Prepared
    );
    f
}

// Sells are bound below by mark × down, amends by the side of their order.
#[test]
fn sells_and_amends_are_checked_against_their_side_of_the_band() {
    let f = posted_at_mark("band-sides", banded(11_000, 0), 500);
    let state = f.engine.state();
    let sell = |price| Action::Post {
        key: OrderKey {
            id: 9,
            generation: 1,
        },
        side: -1,
        price,
        lots: 1,
    };
    // 500 × 0.85 = 425 atoms = 85 ticks.
    state.price_band_gate(&sell(85), 0).unwrap();
    assert!(state.price_band_gate(&sell(84), 0).is_err());
    assert!(state.quote_gate(&sell(84), 0).is_err());
    // Order 1 is a bid: 500 × 1.1 = 550 atoms = 110 ticks.
    let amend = |price| Action::Amend {
        key: OrderKey {
            id: 1,
            generation: 1,
        },
        new_generation: 2,
        price,
        total_lots: 1,
    };
    state.price_band_gate(&amend(110), 0).unwrap();
    assert!(state.price_band_gate(&amend(111), 0).is_err());
    // Cancels and reduces are never gated.
    state
        .price_band_gate(
            &Action::Reduce {
                side: 1,
                lots: 1,
                limit: Some(1_000),
            },
            0,
        )
        .unwrap();
}

/// A band with marks of at most 1 ms: the bid is admitted at 0 on the
/// health's mark of 500 (well inside), then the mark ages.
fn aging(name: &str, band: bool) -> Fixture {
    let mut config = banded(11_500, 10);
    if !band {
        config.contract.price_band = None;
    }
    config.price_band_gate.maximum_mark_age_ms = 1;
    posted(name, config)
}

// A mark older than the bound holds the send and the scheduler withdraws
// the quote; at exactly the bound it is still sent.
#[test]
fn a_stale_official_mark_holds_the_quote_and_it_is_withdrawn() {
    let mut f = aging("band-fresh", true);
    f.engine.take_command(1, MS, TIME).unwrap();
    let mut f = aging("band-stale", true);
    let refused = f.engine.take_command(1, 2 * MS, TIME).unwrap_err();
    assert!(refused.contains("official mark too old"), "{refused}");
    assert_eq!(
        f.engine.state().commands[&1].status,
        CommandStatus::Prepared
    );
    let work = f.engine.next_work(2 * MS, 2).unwrap();
    assert!(
        matches!(work, mm_core::engine::Work::Withdraw { command_id: 1 }),
        "{work:?}"
    );
    // The withdrawal is a replayed fact, refused while the mark is fresh.
    assert!(
        f.engine
            .apply(Event::WithdrawUnsent {
                command_id: 1,
                now_ns: MS,
            })
            .is_err()
    );
    f.engine
        .apply(Event::WithdrawUnsent {
            command_id: 1,
            now_ns: 2 * MS,
        })
        .unwrap();
    assert_eq!(
        f.engine.state().commands[&1].status,
        CommandStatus::Abandoned
    );
    assert!(f.engine.state().orders[&1].order.terminal);
    // A fresh mark lets the next quote through again.
    f.engine
        .apply(Event::OfficialMark(mm_core::facts::OfficialMark {
            price_atoms: 500,
            receive_ns: 2 * MS,
        }))
        .unwrap();
    assert!(
        f.engine
            .state()
            .quote_gate(&f.engine.state().commands[&1].command.action, 2 * MS)
            .is_ok()
    );
    // Replayed, the withdrawal is the same fact with the same reason; a
    // checkpoint at the last record resumes to the full replay's state.
    f.engine.commit_pending().unwrap();
    let copy = crash_copy(&f, "band-replay");
    let full = full_replay(&f, &copy.0);
    let wal = copy.0.join("state.wal");
    let records = mm_core::journal::Journal::read(&wal, RECORD).unwrap().len() as u64;
    Engine::write_checkpoint_offline(&wal, RECORD, records).unwrap();
    let r = resumed(&copy.0);
    assert_eq!(r.origin.checkpoint, Some(records));
    assert_eq!(digest(&r.engine), full);
    let intent = &r.engine.state().commands[&1];
    assert_eq!(intent.status, CommandStatus::Abandoned);
    assert!(
        intent
            .resolved_evidence
            .as_deref()
            .is_some_and(|e| e.contains("official mark too old")),
        "{intent:?}"
    );
}

// Without a band (Kraken) neither the mark's age nor its level holds a quote.
#[test]
fn a_contract_without_a_price_band_is_not_gated() {
    let mut f = aging("band-none", false);
    f.engine.take_command(1, 2 * MS, TIME).unwrap();
    let mut config = quoting_config();
    config.contract.price_band = None;
    posted_at_mark("band-none-low-mark", config, 1);
}

// An invalid band or gate is refused when the kernel is created.
#[test]
fn an_invalid_price_band_or_gate_is_refused() {
    let dir = std::env::temp_dir().join(format!("band-invalid-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let mut config = banded(9_999, 0);
    assert!(Engine::create(&dir.join("a.wal"), config.clone(), RECORD).is_err());
    config = banded(11_500, 10_000);
    assert!(Engine::create(&dir.join("b.wal"), config.clone(), RECORD).is_err());
    config = banded(11_500, 10);
    config.price_band_gate.maximum_mark_age_ms = 0;
    assert!(Engine::create(&dir.join("c.wal"), config, RECORD).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---- Kernel checkpoints ------------------------------------------------------
// The script below covers a model release, a decided and filled post, a trip,
// reconciliations, refused reduces with backoff and request accounting, so
// the checkpointed state carries orders, commands, ledger, posterior and
// request readiness.

const RECORD: usize = 1_000_000;

fn exercised(name: &str) -> Fixture {
    let mut f = long_one(name, config(false, true), Some(0));
    f.engine
        .apply(Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    let mut now = 2 * MS;
    reconcile_filled(&mut f, now);
    for refusal in 1..=2u32 {
        now += MS;
        let (plan, _) = emergency(&f.engine, now);
        let id = send_first(&mut f, plan, now);
        refuse_reduce(&mut f, id, now + 2);
        reconcile_filled(&mut f, now + 3);
        now += 2 + (mm_core::engine::REDUCE_REFUSAL_BACKOFF_NS << (refusal - 1));
    }
    f
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A fresh directory beside the fixture's; removed on drop.
struct Scratch(std::path::PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn scratch(f: &Fixture, name: &str) -> Scratch {
    let mut dir = f.directory.clone().into_os_string();
    dir.push(format!("-{name}"));
    let dir = std::path::PathBuf::from(dir);
    let _ = std::fs::remove_dir_all(&dir);
    Scratch(dir)
}
/// What a power loss would leave: every file as it is now. Nothing is
/// pending, so the copy is the durable state.
fn crash_copy(f: &Fixture, name: &str) -> Scratch {
    let dir = scratch(f, name);
    copy_dir(&f.directory, &dir.0);
    dir
}

fn files(dir: &std::path::Path, part: &str) -> Vec<std::path::PathBuf> {
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().contains(part))
        .collect();
    found.sort();
    found
}

fn resumed(dir: &std::path::Path) -> mm_core::engine::Resumed {
    Engine::resume_report(
        &dir.join("state.wal"),
        RECORD,
        mm_core::journal::TailPolicy::Strict,
    )
    .unwrap()
}

fn digest(engine: &Engine) -> String {
    mm_core::checkpoint::digest(engine.state()).unwrap()
}

fn checkpointing(f: &mut Fixture) {
    f.engine.set_journal_segment_bytes(Some(4096)).unwrap();
    f.engine
        .set_checkpoint_policy(Some(mm_core::engine::CheckpointPolicy {
            every_records: 1,
            every_bytes: 1,
            retained: 2,
            maximum_bytes: mm_core::engine::DEFAULT_CHECKPOINT_BYTES,
        }))
        .unwrap();
}

/// More history after the fixture, spread over several segments.
fn more_history(f: &mut Fixture) {
    let mut now = f.engine.state().clock_ns + mm_core::engine::REDUCE_REFUSAL_BACKOFF_NS;
    for _ in 0..12 {
        now += MS;
        reconcile_filled(f, now);
    }
    f.engine.commit_pending().unwrap();
}

/// Kernel state a full replay of `dir` rebuilds, checkpoints ignored.
fn full_replay(f: &Fixture, dir: &std::path::Path) -> String {
    let copy = scratch(f, "full-replay");
    copy_dir(dir, &copy.0);
    for stale in files(&copy.0, ".ckpt") {
        std::fs::remove_file(stale).unwrap();
    }
    let r = resumed(&copy.0);
    assert_eq!(r.origin.checkpoint, None);
    digest(&r.engine)
}

#[test]
fn checkpoint_plus_tail_replay_equals_full_replay_at_every_record() {
    let f = exercised("ckpt-equal");
    f.engine.state();
    let wal = f.directory.join("state.wal");
    let records = mm_core::journal::Journal::read(&wal, RECORD).unwrap().len() as u64;
    assert!(records > 20, "{records}");
    let full = crash_copy(&f, "full");
    let reference = resumed(&full.0);
    assert_eq!(reference.origin.checkpoint, None);
    let expected = digest(&reference.engine);
    let expected_json = serde_json::to_value(reference.engine.state()).unwrap();
    drop(reference);
    for through in 1..=records {
        let dir = scratch(&f, &format!("at-{through}"));
        std::fs::create_dir(&dir.0).unwrap();
        std::fs::copy(&wal, dir.0.join("state.wal")).unwrap();
        Engine::write_checkpoint_offline(&dir.0.join("state.wal"), RECORD, through).unwrap();
        let r = resumed(&dir.0);
        assert_eq!(r.origin.checkpoint, Some(through), "through={through}");
        assert_eq!(r.origin.replayed, records - through, "through={through}");
        assert!(r.origin.rejected.is_empty(), "{:?}", r.origin.rejected);
        assert_eq!(digest(&r.engine), expected, "through={through}");
        assert_eq!(
            serde_json::to_value(r.engine.state()).unwrap(),
            expected_json,
            "through={through}"
        );
    }
}

#[test]
fn a_crash_at_any_checkpoint_step_resumes_to_the_same_state() {
    use mm_core::checkpoint::Step;
    let steps = [
        Step::Created,
        Step::Partial,
        Step::Written,
        Step::Synced,
        Step::Renamed,
        Step::DirectorySynced,
        Step::Pruned,
        Step::Archived,
    ];
    for (index, crash) in steps.into_iter().enumerate() {
        let mut f = exercised(&format!("ckpt-crash-{index}"));
        checkpointing(&mut f);
        let oldest = f.engine.checkpoint().unwrap();
        assert!(
            oldest.archived.is_empty(),
            "two checkpoints before archiving"
        );
        more_history(&mut f);
        let first = f.engine.checkpoint().unwrap();
        assert!(first.archived.is_empty(), "nothing before the oldest yet");
        more_history(&mut f);
        let expected = full_replay(&f, &f.directory);
        let outcome = f.engine.checkpoint_with(&mut |step| {
            if step == crash {
                Err(format!("injected crash after {step:?}"))
            } else {
                Ok(())
            }
        });
        assert!(outcome.unwrap_err().contains("injected crash"));
        let crashed = crash_copy(&f, "crashed");
        if crash == Step::Archived {
            assert!(
                std::fs::read_dir(crashed.0.join("archive"))
                    .unwrap()
                    .count()
                    > 0,
                "the second checkpoint archived segments"
            );
        }
        let r = resumed(&crashed.0);
        assert_eq!(digest(&r.engine), expected, "crash after {crash:?}");
        // From Renamed on, the new checkpoint has its name and is used.
        let newest = if index >= 4 {
            r.origin.checkpoint > Some(first.sequence)
        } else {
            r.origin.checkpoint == Some(first.sequence)
        };
        assert!(newest, "crash after {crash:?}: {:?}", r.origin);
        assert!(r.origin.rejected.is_empty(), "{:?}", r.origin.rejected);
        // The next checkpoint replaces a stale temporary file.
        let mut engine = r.engine;
        engine
            .set_checkpoint_policy(Some(mm_core::engine::CheckpointPolicy {
                every_records: 1,
                every_bytes: 1,
                retained: 2,
                maximum_bytes: mm_core::engine::DEFAULT_CHECKPOINT_BYTES,
            }))
            .unwrap();
        engine.checkpoint().unwrap();
        drop(engine);
        let r = resumed(&crashed.0);
        assert!(r.origin.rejected.is_empty(), "{:?}", r.origin.rejected);
    }
}

#[test]
fn a_damaged_or_foreign_checkpoint_falls_back_and_never_starts_unverified() {
    let mut f = exercised("ckpt-damage");
    checkpointing(&mut f);
    f.engine.checkpoint().unwrap();
    more_history(&mut f);
    let first = f.engine.checkpoint().unwrap();
    more_history(&mut f);
    let second = f.engine.checkpoint().unwrap();
    assert!(!second.archived.is_empty(), "segments archived");
    let base = crash_copy(&f, "base");
    let expected = {
        // A resume appends a Restart: never resume `base` itself.
        let probe = scratch(&f, "probe");
        copy_dir(&base.0, &probe.0);
        let r = resumed(&probe.0);
        assert_eq!(r.origin.checkpoint, Some(second.sequence));
        assert_eq!(r.origin.replayed, 0);
        digest(&r.engine)
    };
    let newest = |dir: &std::path::Path| {
        mm_core::checkpoint::list(&dir.join("state.wal")).unwrap()[0]
            .1
            .clone()
    };
    let damage = |label: &str, edit: &dyn Fn(&std::path::Path)| {
        let dir = scratch(&f, label);
        copy_dir(&base.0, &dir.0);
        edit(&dir.0);
        let r = resumed(&dir.0);
        assert_eq!(r.origin.checkpoint, Some(first.sequence), "{label}");
        assert_eq!(
            r.origin.rejected.len(),
            1,
            "{label}: {:?}",
            r.origin.rejected
        );
        assert_eq!(digest(&r.engine), expected, "{label}");
    };
    damage("truncated", &|dir| {
        let path = newest(dir);
        let length = std::fs::metadata(&path).unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(length / 2)
            .unwrap();
    });
    damage("flipped", &|dir| {
        let path = newest(dir);
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        std::fs::write(&path, bytes).unwrap();
    });
    damage("foreign-chain", &|dir| {
        // Well-formed and self-consistent, but not this chain's hash.
        let path = newest(dir);
        let checkpoint = mm_core::checkpoint::load(&path).unwrap();
        let bytes =
            mm_core::checkpoint::encode(&checkpoint.state, checkpoint.header.sequence, [9; 32])
                .unwrap();
        std::fs::write(&path, bytes).unwrap();
    });
    damage("renamed", &|dir| {
        let path = newest(dir);
        let other = mm_core::checkpoint::path(&dir.join("state.wal"), second.sequence + 1);
        std::fs::rename(&path, &other).unwrap();
    });
    damage("drifted", &|dir| {
        // Hashes all agree, but the state does not reproduce its bytes (a
        // field this build does not know): never trusted.
        use sha2::{Digest, Sha256};
        let path = newest(dir);
        let bytes = std::fs::read(&path).unwrap();
        let length = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let mut header: serde_json::Value =
            serde_json::from_slice(&bytes[12..12 + length]).unwrap();
        let body = &bytes[12 + length..bytes.len() - 32];
        let mut drifted = body[..body.len() - 1].to_vec();
        drifted.extend_from_slice(b",\"unknown_field\":1}");
        let hex = |b: &[u8]| -> String { b.iter().map(|x| format!("{x:02x}")).collect() };
        header["state_bytes"] = drifted.len().into();
        header["state_sha256"] = hex(&Sha256::digest(&drifted)).into();
        let head = serde_json::to_vec(&header).unwrap();
        let mut out = b"BMMCKP01".to_vec();
        out.extend_from_slice(&(head.len() as u32).to_le_bytes());
        out.extend_from_slice(&head);
        out.extend_from_slice(&drifted);
        let checksum = Sha256::digest(&out);
        out.extend_from_slice(&checksum);
        std::fs::write(&path, out).unwrap();
    });
    // A foreign chain hash with records after it: the first tail record
    // does not continue it.
    {
        let dir = scratch(&f, "foreign-tail");
        copy_dir(&base.0, &dir.0);
        drop(resumed(&dir.0)); // appends a Restart after the newest checkpoint
        let reference = scratch(&f, "foreign-tail-reference");
        copy_dir(&dir.0, &reference.0);
        let expected = digest(&resumed(&reference.0).engine);
        let path = newest(&dir.0);
        let checkpoint = mm_core::checkpoint::load(&path).unwrap();
        let bytes =
            mm_core::checkpoint::encode(&checkpoint.state, checkpoint.header.sequence, [9; 32])
                .unwrap();
        std::fs::write(&path, bytes).unwrap();
        let r = resumed(&dir.0);
        assert_eq!(r.origin.checkpoint, Some(first.sequence));
        assert_eq!(r.origin.rejected.len(), 1, "{:?}", r.origin.rejected);
        assert!(
            r.origin.rejected[0].contains("chain"),
            "{:?}",
            r.origin.rejected
        );
        assert_eq!(digest(&r.engine), expected);
    }
    // Segments are archived: with every checkpoint damaged nothing can be
    // verified, and the engine refuses to start.
    let dir = scratch(&f, "all-damaged");
    copy_dir(&base.0, &dir.0);
    for (_, path) in mm_core::checkpoint::list(&dir.0.join("state.wal")).unwrap() {
        std::fs::write(path, b"BMMCKP01 damaged").unwrap();
    }
    let refused = Engine::resume(&dir.0.join("state.wal"), RECORD)
        .err()
        .unwrap();
    assert!(refused.contains("missing"), "{refused}");
}

#[test]
fn a_takeover_fork_of_an_archived_journal_starts_from_its_checkpoint() {
    let mut f = exercised("ckpt-fork");
    checkpointing(&mut f);
    for _ in 0..3 {
        more_history(&mut f);
        f.engine.checkpoint().unwrap();
    }
    more_history(&mut f);
    let source = crash_copy(&f, "source");
    assert!(std::fs::read_dir(source.0.join("archive")).unwrap().count() > 0);
    let expected = {
        let probe = scratch(&f, "probe");
        copy_dir(&source.0, &probe.0);
        let mut engine = resumed(&probe.0).engine;
        engine
            .apply(Event::Trip {
                reason: "watchdog_takeover".into(),
            })
            .unwrap();
        digest(&engine)
    };
    let target = scratch(&f, "target");
    std::fs::create_dir(&target.0).unwrap();
    let fork = Engine::fork_recovery(
        &source.0.join("state.wal"),
        &target.0.join("state.wal"),
        RECORD,
        10_000,
        || Ok(()),
    )
    .unwrap();
    assert_eq!(digest(&fork), expected);
    let forked = serde_json::to_value(fork.state()).unwrap();
    drop(fork);
    // The fork resumes on its own: its chain starts after the checkpoint.
    let again = resumed(&target.0);
    assert!(again.origin.checkpoint.is_some(), "{:?}", again.origin);
    assert!(again.origin.rejected.is_empty());
    assert_eq!(
        again.engine.state().sequence,
        forked["sequence"].as_u64().unwrap() + 1
    );
    drop(again);
    // Without a checkpoint to verify, an archived source cannot be forked.
    let damaged = scratch(&f, "damaged");
    copy_dir(&source.0, &damaged.0);
    for (_, path) in mm_core::checkpoint::list(&damaged.0.join("state.wal")).unwrap() {
        std::fs::remove_file(path).unwrap();
    }
    let elsewhere = scratch(&f, "elsewhere");
    std::fs::create_dir(&elsewhere.0).unwrap();
    let refused = Engine::fork_recovery(
        &damaged.0.join("state.wal"),
        &elsewhere.0.join("state.wal"),
        RECORD,
        10_000,
        || Ok(()),
    )
    .err()
    .unwrap();
    assert!(refused.contains("missing"), "{refused}");
}

#[test]
fn core_segments_are_archived_only_once_the_retained_checkpoints_exist() {
    let mut f = exercised("ckpt-retained");
    checkpointing(&mut f);
    more_history(&mut f);
    let one = f.engine.checkpoint().unwrap();
    assert!(
        one.archived.is_empty(),
        "one checkpoint of two retained archives nothing"
    );
    more_history(&mut f);
    let two = f.engine.checkpoint().unwrap();
    assert!(!two.archived.is_empty());
    // Only what the older one covers, so either can still be resumed from.
    let rows = mm_core::journal::Journal::read(&f.directory.join("state.wal"), RECORD).unwrap();
    assert!(rows.iter().any(|r| r.sequence == one.sequence + 1));
}

/// A checkpoint taken without a policy (an operator's manual call) keeps
/// every earlier checkpoint and archives nothing: only a configured
/// retention may make a full replay impossible.
#[test]
fn a_checkpoint_without_a_policy_removes_and_archives_nothing() {
    let mut f = exercised("ckpt-no-policy");
    f.engine.set_journal_segment_bytes(Some(4096)).unwrap();
    let mut reports = Vec::new();
    for _ in 0..3 {
        more_history(&mut f);
        reports.push(f.engine.checkpoint().unwrap());
    }
    for report in &reports {
        assert!(report.archived.is_empty(), "{report:?}");
        assert!(report.removed.is_empty(), "{report:?}");
    }
    let wal = f.directory.join("state.wal");
    assert_eq!(mm_core::checkpoint::list(&wal).unwrap().len(), 3);
    assert!(
        std::fs::read_dir(f.directory.join("archive"))
            .map(|d| d.count())
            .unwrap_or(0)
            == 0
    );
    // Every record is still in place: a full replay needs no checkpoint.
    let expected = full_replay(&f, &f.directory);
    let copy = crash_copy(&f, "no-policy");
    assert_eq!(digest(&resumed(&copy.0).engine), expected);
}

// ---- Checkpoint hygiene -----------------------------------------------------

fn stale(path: &std::path::Path) {
    std::fs::write(path, b"BMMCKP01 interrupted").unwrap();
}

/// A write interrupted by a crash leaves `<wal>.ckpt<seq>.tmp`. A resume or
/// the next checkpoint deletes it, but never a temporary file another
/// writer holds (an offline checkpoint in progress) and never another
/// journal's.
#[test]
fn stale_checkpoint_temporaries_are_removed_unless_another_writer_holds_them() {
    let mut f = exercised("ckpt-tmp");
    checkpointing(&mut f);
    f.engine.checkpoint().unwrap();
    more_history(&mut f);
    let dir = crash_copy(&f, "tmp");
    let wal = dir.0.join("state.wal");
    let mut ours = mm_core::checkpoint::path(&wal, 5).into_os_string();
    ours.push(".tmp");
    let ours = std::path::PathBuf::from(ours);
    stale(&ours);
    let held = dir.0.join("state.wal.ckpt00000000000000000006.tmp");
    stale(&held);
    let lock = std::fs::OpenOptions::new().write(true).open(&held).unwrap();
    lock.try_lock().unwrap();
    let foreign = dir.0.join("other.wal.ckpt00000000000000000005.tmp");
    stale(&foreign);
    let odd = dir.0.join("state.wal.ckpt5.tmp");
    stale(&odd);
    let r = resumed(&dir.0);
    assert_eq!(r.origin.removed_temporaries, vec![ours.clone()]);
    assert!(!ours.exists());
    assert!(held.exists(), "another writer's file is left alone");
    assert!(foreign.exists() && odd.exists());
    // Once released, the next checkpoint takes it.
    drop(lock);
    let mut engine = r.engine;
    checkpointing_engine(&mut engine);
    let report = engine.checkpoint().unwrap();
    assert_eq!(report.removed_temporaries, vec![held.clone()]);
    assert!(!held.exists());
}

fn checkpointing_engine(engine: &mut Engine) {
    engine
        .set_checkpoint_policy(Some(mm_core::engine::CheckpointPolicy {
            every_records: 1,
            every_bytes: 1,
            retained: 2,
            maximum_bytes: mm_core::engine::DEFAULT_CHECKPOINT_BYTES,
        }))
        .unwrap();
}

/// A checkpoint a resume refused is renamed `*.rejected`: kept for the
/// operator, never tried again.
#[test]
fn a_refused_checkpoint_is_quarantined_and_not_tried_again() {
    let mut f = exercised("ckpt-quarantine");
    checkpointing(&mut f);
    f.engine.checkpoint().unwrap();
    more_history(&mut f);
    let first = f.engine.checkpoint().unwrap();
    more_history(&mut f);
    let second = f.engine.checkpoint().unwrap();
    let dir = crash_copy(&f, "quarantine");
    let mut bytes = std::fs::read(&second.path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    let damaged = dir.0.join(second.path.file_name().unwrap());
    std::fs::write(&damaged, bytes).unwrap();
    let r = resumed(&dir.0);
    assert_eq!(r.origin.checkpoint, Some(first.sequence));
    assert_eq!(r.origin.rejected.len(), 1, "{:?}", r.origin.rejected);
    let mut moved = damaged.clone().into_os_string();
    moved.push(".rejected");
    assert_eq!(
        r.origin.quarantined,
        vec![std::path::PathBuf::from(moved.clone())]
    );
    assert!(!damaged.exists() && std::path::Path::new(&moved).exists());
    drop(r);
    let again = resumed(&dir.0);
    assert!(
        again.origin.rejected.is_empty(),
        "{:?}",
        again.origin.rejected
    );
    assert!(again.origin.quarantined.is_empty());
    assert_eq!(again.origin.checkpoint, Some(first.sequence));
}

/// Checkpoint files count against the core journal's byte budget: the
/// kept ones, quarantined ones, and room for the next temporary file.
#[test]
fn checkpoint_files_count_against_the_journal_budget() {
    let mut f = exercised("ckpt-budget");
    checkpointing(&mut f);
    let one = f.engine.checkpoint().unwrap();
    more_history(&mut f);
    let two = f.engine.checkpoint().unwrap();
    let (_, companion) = f.engine.journal_budget_bytes();
    assert_eq!(companion, one.bytes + 2 * two.bytes);
    let (wal, _) = f.engine.journal_budget_bytes();
    // A budget the journal fits but not with its checkpoints is refused.
    assert!(
        f.engine
            .set_journal_maximum_bytes(wal + companion - 1)
            .is_err()
    );
    f.engine
        .set_journal_maximum_bytes(wal + companion + 1_000_000)
        .unwrap();
    // A state above the checkpoint bound is not checkpointed.
    f.engine
        .set_checkpoint_policy(Some(mm_core::engine::CheckpointPolicy {
            every_records: 1,
            every_bytes: 1,
            retained: 2,
            maximum_bytes: two.bytes / 2,
        }))
        .unwrap();
    let refused = f.engine.checkpoint().unwrap_err();
    assert!(refused.contains("exceeds its bound"), "{refused}");
}

// ---- State structure version -----------------------------------------------

/// Rebuild the checkpoint `bytes` with header field `key` set to `value`,
/// checksums and all: intact, but claiming something else.
fn with_header(bytes: &[u8], key: &str, value: serde_json::Value) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let length = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let mut header: serde_json::Value = serde_json::from_slice(&bytes[12..12 + length]).unwrap();
    header[key] = value;
    let body = &bytes[12 + length..bytes.len() - 32];
    let head = serde_json::to_vec(&header).unwrap();
    let mut out = b"BMMCKP01".to_vec();
    out.extend_from_slice(&(head.len() as u32).to_le_bytes());
    out.extend_from_slice(&head);
    out.extend_from_slice(body);
    let checksum = Sha256::digest(&out);
    out.extend_from_slice(&checksum);
    out
}

/// The pinned checkpoint of the state structure this source was written for.
const STATE_FIXTURE_VERSION: u32 = 15;
const STATE_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v15.ckpt");
/// The checkpoint pinned for version 14 (the release-by-hash line's; the
/// residual-ledger line's version 14 was never released), kept to show it
/// is refused as another structure.
const STATE_FIXTURE_V14: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v14.ckpt");
/// The checkpoint pinned for version 13 (before an installed artifact was
/// checkpointed as its hash only), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V13: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v13.ckpt");
/// The checkpoint pinned for version 12 (before a held post carried its
/// size in the execution signature), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V12: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v12.ckpt");
/// The checkpoint pinned for version 11 (before the gated value was solved
/// with eroded admissions), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V11: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v11.ckpt");
/// The checkpoint pinned for version 10 (before the continuous artifact
/// could carry the gated value), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V10: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v10.ckpt");
/// The checkpoint pinned for version 9 (before the error budget carried
/// the online step term), kept to show it is refused as another structure.
const STATE_FIXTURE_V9: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v9.ckpt");
/// The checkpoint pinned for version 7 (before the model error budget
/// carried a source for every term), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V7: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v7.ckpt");
/// The checkpoint pinned for version 6 (before the ledger could carry a cash
/// event's rounding residual), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V6: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v6.ckpt");
/// The checkpoint pinned for version 5 (before the deadman renewal
/// interval), kept to show it is refused as another structure.
const STATE_FIXTURE_V5: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v5.ckpt");
/// The checkpoint pinned for version 4 (before a ledger trade could carry
/// its fee rounding residual), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V4: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v4.ckpt");
/// The checkpoint pinned for version 3 (before the kernel configuration
/// carried the price band gate), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v3.ckpt");
/// The checkpoint pinned for version 2 (before the request budget carried
/// its throttle policy and streak), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V2: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v2.ckpt");
/// The checkpoint pinned for version 1, kept to show how an older one is refused.
const STATE_FIXTURE_V1: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v1.ckpt");

/// Writes the pinned checkpoint of the exercised fixture. Run it only when
/// `STATE_VERSION` is bumped, as `state-v<N>.ckpt` for the new version
/// (`STATE_FIXTURE` and `STATE_FIXTURE_VERSION` then name it).
#[test]
#[ignore]
fn write_state_fixture() {
    let mut f = exercised("ckpt-fixture");
    let report = f.engine.checkpoint().unwrap();
    std::fs::copy(&report.path, STATE_FIXTURE).unwrap();
}

/// A checkpoint of the exercised fixture (orders, commands, ledger,
/// posterior, request accounting) written by a binary of
/// `STATE_FIXTURE_VERSION`. It must decode as long as `STATE_VERSION` is
/// that version: a change to what `State` serializes makes the round-trip
/// check fail here, and then `STATE_VERSION` must be bumped (old checkpoints
/// are then refused as incompatible, with a clear error, instead of as
/// damaged) and a new fixture pinned.
#[test]
fn the_pinned_state_checkpoint_decodes_or_the_state_version_was_bumped() {
    // The checkpoint names the fixture's artifact by hash: building the
    // fixture registers that artifact in this process, as loading the
    // release file does in the service.
    let _ = exercised("ckpt-pinned-decode");
    let bytes = std::fs::read(STATE_FIXTURE).unwrap();
    match mm_core::checkpoint::decode_checked(&bytes) {
        Ok((header, _)) => {
            assert_eq!(header.state_version, STATE_FIXTURE_VERSION);
            assert_eq!(mm_core::engine::STATE_VERSION, STATE_FIXTURE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Incompatible {
            found, expected, ..
        }) => {
            assert_eq!(found, STATE_FIXTURE_VERSION);
            assert!(expected > STATE_FIXTURE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Invalid(reason)) => panic!(
            "State no longer reads its version {STATE_FIXTURE_VERSION} checkpoints ({reason}): \
             bump engine::STATE_VERSION and pin a new fixture"
        ),
    }
}

/// The checkpoint pinned for version 1 (before `qvi::Decision` carried
/// `advantage` and `epsilon_a`) is refused as of another structure, never
/// as damaged.
#[test]
fn a_version_1_checkpoint_is_refused_as_incompatible_not_as_damaged() {
    let bytes = std::fs::read(STATE_FIXTURE_V1).unwrap();
    match mm_core::checkpoint::decode_checked(&bytes) {
        Err(mm_core::checkpoint::Refusal::Incompatible {
            found, expected, ..
        }) => {
            assert_eq!(found, 1);
            assert_eq!(expected, mm_core::engine::STATE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Invalid(reason)) => {
            panic!("a version 1 checkpoint was refused as damaged: {reason}")
        }
        Ok(_) => panic!("a version 1 checkpoint was read as the current version"),
    }
    // Version 1 left the field out, so binaries older than it read it.
    let length = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let header: serde_json::Value = serde_json::from_slice(&bytes[12..12 + length]).unwrap();
    assert!(header.get("state_version").is_none(), "{header}");
}

/// The checkpoint pinned for version 2 is refused as of another structure,
/// never as damaged.
#[test]
fn a_version_2_checkpoint_is_refused_as_incompatible_not_as_damaged() {
    let bytes = std::fs::read(STATE_FIXTURE_V2).unwrap();
    match mm_core::checkpoint::decode_checked(&bytes) {
        Err(mm_core::checkpoint::Refusal::Incompatible {
            found, expected, ..
        }) => {
            assert_eq!(found, 2);
            assert_eq!(expected, mm_core::engine::STATE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Invalid(reason)) => {
            panic!("a version 2 checkpoint was refused as damaged: {reason}")
        }
        Ok(_) => panic!("a version 2 checkpoint was read as the current version"),
    }
}

/// The checkpoints pinned for versions 3 to 7 are refused as of another
/// structure or semantics, never as damaged.
#[test]
fn a_version_3_to_7_checkpoint_is_refused_as_incompatible_not_as_damaged() {
    refused_as_incompatible(STATE_FIXTURE_V3, 3);
    refused_as_incompatible(STATE_FIXTURE_V4, 4);
    refused_as_incompatible(STATE_FIXTURE_V5, 5);
    refused_as_incompatible(STATE_FIXTURE_V6, 6);
    refused_as_incompatible(STATE_FIXTURE_V7, 7);
    refused_as_incompatible(STATE_FIXTURE_V9, 9);
    refused_as_incompatible(STATE_FIXTURE_V10, 10);
    refused_as_incompatible(STATE_FIXTURE_V11, 11);
    refused_as_incompatible(STATE_FIXTURE_V12, 12);
    refused_as_incompatible(STATE_FIXTURE_V13, 13);
    refused_as_incompatible(STATE_FIXTURE_V14, 14);
}
fn refused_as_incompatible(path: &str, version: u32) {
    let bytes = std::fs::read(path).unwrap();
    match mm_core::checkpoint::decode_checked(&bytes) {
        Err(mm_core::checkpoint::Refusal::Incompatible {
            found, expected, ..
        }) => {
            assert_eq!(found, version);
            assert_eq!(expected, mm_core::engine::STATE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Invalid(reason)) => {
            panic!("a version {version} checkpoint was refused as damaged: {reason}")
        }
        Ok(_) => panic!("a version {version} checkpoint was read as the current version"),
    }
}

/// A checkpoint of another state structure version is refused as
/// incompatible, never quarantined; with archived segments the refusal says
/// that a full replay is needed and which segments it lacks; with them put
/// back the full replay runs.
#[test]
fn an_incompatible_checkpoint_names_the_full_replay_and_its_segments() {
    let mut f = exercised("ckpt-version");
    checkpointing(&mut f);
    f.engine.checkpoint().unwrap();
    more_history(&mut f);
    f.engine.checkpoint().unwrap();
    more_history(&mut f);
    let last = f.engine.checkpoint().unwrap();
    assert!(!last.archived.is_empty());
    let expected = full_replay_with_archive(&f);
    let dir = crash_copy(&f, "version");
    let wal = dir.0.join("state.wal");
    // A structure version this binary does not read.
    let other = mm_core::engine::STATE_VERSION + 1;
    for (_, path) in mm_core::checkpoint::list(&wal).unwrap() {
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, with_header(&bytes, "state_version", other.into())).unwrap();
    }
    let refused = Engine::resume(&wal, RECORD).err().unwrap();
    assert!(
        refused.contains(&format!("state version {other}")),
        "{refused}"
    );
    assert!(
        refused.contains(&format!(
            "this binary reads state version {}",
            mm_core::engine::STATE_VERSION
        )),
        "{refused}"
    );
    assert!(
        refused.contains("full replay needs state.wal.seg000001"),
        "{refused}"
    );
    assert!(refused.contains("missing: none"), "{refused}");
    assert_eq!(
        mm_core::checkpoint::list(&wal).unwrap().len(),
        2,
        "not quarantined"
    );
    // Segments back in place: the full replay rebuilds the state.
    for entry in std::fs::read_dir(dir.0.join("archive")).unwrap() {
        let entry = entry.unwrap();
        std::fs::rename(entry.path(), dir.0.join(entry.file_name())).unwrap();
    }
    let r = resumed(&dir.0);
    assert_eq!(r.origin.checkpoint, None);
    assert_eq!(r.origin.rejected.len(), 2);
    assert!(r.origin.quarantined.is_empty());
    assert!(
        r.origin.rejected[0].contains("incompatible")
            || r.origin.rejected[0].contains(&format!("state version {other}"))
    );
    assert_eq!(digest(&r.engine), expected);
}

/// The state a full replay of every record (archive put back) rebuilds.
fn full_replay_with_archive(f: &Fixture) -> String {
    let copy = scratch(f, "full-archive");
    copy_dir(&f.directory, &copy.0);
    for stale in files(&copy.0, ".ckpt") {
        std::fs::remove_file(stale).unwrap();
    }
    if let Ok(archive) = std::fs::read_dir(copy.0.join("archive")) {
        for entry in archive {
            let entry = entry.unwrap();
            std::fs::rename(entry.path(), copy.0.join(entry.file_name())).unwrap();
        }
    }
    let r = resumed(&copy.0);
    assert_eq!(r.origin.checkpoint, None);
    digest(&r.engine)
}

/// Offline verification reports each checkpoint, replays each to the chain
/// head and, with every segment in place, compares them with a full replay.
#[test]
fn offline_verification_reports_every_checkpoint_against_the_chain() {
    use mm_core::engine::CheckStatus;
    let mut f = exercised("ckpt-verify");
    checkpointing(&mut f);
    f.engine.checkpoint().unwrap();
    more_history(&mut f);
    f.engine.checkpoint().unwrap();
    more_history(&mut f);
    let dir = crash_copy(&f, "verify");
    let wal = dir.0.join("state.wal");
    let report = Engine::verify_offline(&wal, RECORD, true).unwrap();
    assert!(report.gap.is_none());
    assert!(report.consistent && report.resumable, "{report:?}");
    assert_eq!(report.checkpoints.len(), 2);
    for check in &report.checkpoints {
        assert_eq!(check.status, CheckStatus::Verified, "{check:?}");
        assert_eq!(check.full_replay_digest, check.digest);
        assert_eq!(check.head_digest, report.full_replay);
    }
    // Damage one; the other still verifies, and nothing was changed.
    let newest = report.checkpoints[0].path.clone();
    let mut bytes = std::fs::read(&newest).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    std::fs::write(&newest, &bytes).unwrap();
    let report = Engine::verify_offline(&wal, RECORD, false).unwrap();
    assert_eq!(report.checkpoints[0].status, CheckStatus::Invalid);
    assert_eq!(report.checkpoints[1].status, CheckStatus::Verified);
    assert!(report.resumable && report.consistent);
    assert!(newest.exists(), "read-only");
    // A checkpoint of a foreign chain does not verify.
    let checkpoint = mm_core::checkpoint::load(&report.checkpoints[1].path).unwrap();
    std::fs::write(
        &report.checkpoints[1].path,
        mm_core::checkpoint::encode(&checkpoint.state, checkpoint.header.sequence, [9; 32])
            .unwrap(),
    )
    .unwrap();
    let report = Engine::verify_offline(&wal, RECORD, false).unwrap();
    assert_eq!(report.checkpoints[1].status, CheckStatus::NotInChain);
    assert!(report.resumable, "every segment is in place");
}

/// An offline checkpoint of an archived journal starts from the newest
/// checkpoint that continues the chain, and resumes like any other.
#[test]
fn an_offline_checkpoint_of_an_archived_journal_starts_from_a_checkpoint() {
    let mut f = exercised("ckpt-offline-base");
    checkpointing(&mut f);
    for _ in 0..3 {
        more_history(&mut f);
        f.engine.checkpoint().unwrap();
    }
    more_history(&mut f);
    let dir = crash_copy(&f, "offline-base");
    let wal = dir.0.join("state.wal");
    assert!(mm_core::journal::gap(&wal).unwrap().is_some());
    let newest = mm_core::checkpoint::list(&wal).unwrap()[0].0;
    let written = Engine::write_checkpoint_offline_report(&wal, RECORD, None).unwrap();
    assert_eq!(written.base, Some(newest));
    assert!(written.sequence > newest && written.replayed > 0);
    let expected = {
        let probe = scratch(&f, "offline-probe");
        copy_dir(&dir.0, &probe.0);
        std::fs::remove_file(probe.0.join(written.path.file_name().unwrap())).unwrap();
        digest(&resumed(&probe.0).engine)
    };
    let r = resumed(&dir.0);
    assert_eq!(r.origin.checkpoint, Some(written.sequence));
    assert_eq!(r.origin.replayed, 0);
    assert_eq!(digest(&r.engine), expected);
    drop(r);
    // Without any usable checkpoint the archived journal cannot be.
    let bare = scratch(&f, "offline-bare");
    copy_dir(&f.directory, &bare.0);
    for (_, path) in mm_core::checkpoint::list(&bare.0.join("state.wal")).unwrap() {
        std::fs::remove_file(path).unwrap();
    }
    let refused = Engine::write_checkpoint_offline_report(&bare.0.join("state.wal"), RECORD, None)
        .unwrap_err();
    assert!(refused.contains("full replay needs"), "{refused}");
}

// ---- Clean shutdown -----------------------------------------------------------

/// The clean-stop clear of a service without account access: refused while
/// the kernel holds any exposure or no shutdown halt is latched.
#[test]
fn a_clean_shutdown_clear_needs_the_halt_and_no_exposure() {
    let clear = Event::ClearCleanShutdown {
        evidence_sequence: 7,
    };
    let mut f = exercised("clean-shutdown-exposed");
    assert_ne!(f.engine.state().ledger.position, 0);
    f.engine
        .apply(Event::Trip {
            reason: "shutdown_requested".into(),
        })
        .unwrap();
    f.engine.apply(Event::Restart).unwrap();
    assert!(f.engine.apply(clear.clone()).is_err(), "a position is held");
    assert!(f.engine.state().halted.contains("shutdown_requested"));
    let directory = std::env::temp_dir().join(format!("safe-exit-clean-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let mut flat = Engine::create(&directory.join("flat.wal"), quoting_config(), RECORD).unwrap();
    assert!(flat.apply(clear.clone()).is_err(), "no halt latched");
    flat.apply(Event::Trip {
        reason: "shutdown_requested".into(),
    })
    .unwrap();
    flat.apply(Event::Restart).unwrap();
    flat.apply(clear).unwrap();
    assert!(!flat.state().halted.contains("shutdown_requested"));
    assert!(flat.state().halted.contains("reconciliation_required"));
    // Replays like any other record.
    let digest_before = digest(&flat);
    drop(flat);
    let replayed = Engine::resume_report(
        &directory.join("flat.wal"),
        RECORD,
        mm_core::journal::TailPolicy::Strict,
    )
    .unwrap();
    assert!(
        !replayed
            .engine
            .state()
            .halted
            .contains("shutdown_requested")
    );
    let _ = digest_before;
    let _ = std::fs::remove_dir_all(&directory);
}

/// Time the kernel clock did not see (host sleep): health is dropped, the
/// position unconfirmed and a confirmed deadman taken as possibly expired,
/// so nothing is posted before a fresh renewal.
#[test]
fn a_clock_discontinuity_drops_health_and_the_confirmed_deadman() {
    let mut f = decided("clock-jump", quoting_config());
    assert!(f.engine.state().safety.armed());
    f.engine
        .apply(Event::ClockDiscontinuity {
            mono_gap_ns: 1_000_000,
            wall_gap_ns: 3_600_000_000_000,
        })
        .unwrap();
    let state = f.engine.state();
    assert!(!state.safety.armed());
    assert!(state.safety.renewal.is_none());
    assert!(state.health.is_none() && state.safety.health.is_none());
    assert!(!state.position_confirmed);
    let now = state.clock_ns;
    assert!(!matches!(
        f.engine.next_work(now, 100).unwrap(),
        mm_core::engine::Work::Submit { .. } | mm_core::engine::Work::DecideContinuous { .. }
    ));
}

/// Archive retention deletes archived core segments only while the
/// retained number of checkpoints, verified against this chain and each
/// covering every archived record, are on disk and valid: once the
/// segments are gone, recovery rests on them alone.
#[test]
fn archived_segments_are_pruned_only_while_the_retained_checkpoints_are_valid() {
    let limit = mm_core::journal::ArchiveLimit {
        maximum_bytes: None,
        maximum_segments: Some(0),
    };
    let archive = |f: &Fixture| {
        std::fs::read_dir(f.directory.join("archive"))
            .map(|d| d.count())
            .unwrap_or(0)
    };
    let mut f = exercised("ckpt-prune-guard");
    // No policy: nothing is pruned.
    assert!(f.engine.prune_archive(limit).unwrap().is_err());
    checkpointing(&mut f);
    f.engine.checkpoint().unwrap();
    more_history(&mut f);
    f.engine.checkpoint().unwrap();
    more_history(&mut f);
    let last = f.engine.checkpoint().unwrap();
    assert!(!last.archived.is_empty());
    let archived = archive(&f);
    // One of the two retained checkpoints damaged: archive kept.
    let kept = mm_core::checkpoint::list(&f.directory.join("state.wal")).unwrap();
    assert_eq!(kept.len(), 2);
    let original = std::fs::read(&kept[1].1).unwrap();
    std::fs::write(&kept[1].1, b"BMMCKP01 damaged").unwrap();
    let withheld = f.engine.prune_archive(limit).unwrap().unwrap_err();
    assert!(withheld.contains("1 of 2"), "{withheld}");
    assert_eq!(archive(&f), archived);
    // Missing altogether: still kept.
    std::fs::remove_file(&kept[1].1).unwrap();
    assert!(f.engine.prune_archive(limit).unwrap().is_err());
    assert_eq!(archive(&f), archived);
    // Both valid again: pruned, and the chain still resumes from them.
    std::fs::write(&kept[1].1, original).unwrap();
    let pruned = f.engine.prune_archive(limit).unwrap().unwrap();
    assert_eq!(pruned.len(), archived);
    assert_eq!(archive(&f), 0);
    f.engine.commit_pending().unwrap();
    let copy = crash_copy(&f, "pruned");
    let r = resumed(&copy.0);
    assert_eq!(r.origin.checkpoint, Some(last.sequence));
}

/// A fee the venue reports with more decimals than the money unit is booked
/// rounded to the atom, with the exact difference (`fee_residual`, 1e-18
/// money units). Reconciliation compares the account's equivalent cash with
/// the ledger's exact cash (booked minus the residual), within the account's
/// stated tolerance: so the rounding is neither lost nor allowed to grow
/// with the number of fills.
#[test]
fn reconciliation_uses_the_exact_fee_behind_a_rounded_one() {
    let mut f = posted("residual", config(false, true));
    let md = f.engine.state().config.contract.money_decimals;
    let atom = 10i128.pow(u32::from(18 - md));
    // The reported fee is 0.4 atom above the booked 2 atoms.
    let residual = atom * 4 / 10;
    f.engine.take_command(1, MS, TIME).unwrap();
    f.engine.apply(receipt(1, 1, 0, false)).unwrap();
    f.engine
        .apply(Event::Fill {
            order_id: 1,
            trade: Trade {
                symbol: "BTCUSDC".into(),
                id: 7,
                side: 1,
                quantity: 1,
                price: 495,
                fee: Some(2),
                fee_residual: residual,
            },
        })
        .unwrap();
    assert_eq!(f.engine.state().ledger.fee_residual(), residual);
    let booked = f.engine.state().ledger.cash_product_atoms;
    let reconcile = |f: &mut Fixture, cash: i128, tolerance: i128| {
        let mut event = snapshot(&f.engine, 2 * MS, vec![filled_fact(&f.engine)]);
        if let Event::Reconciliation(s) = &mut event {
            s.equivalent_cash = cash;
            s.equivalent_cash_tolerance = tolerance;
        }
        f.engine.apply(event).unwrap();
        f.engine.state().recovery.as_ref().unwrap().issues.clone()
    };
    // Exact cash is booked - 0.4 atom: an account reporting the booked
    // atoms exactly (no tolerance) disagrees with it.
    let issues = reconcile(&mut f, booked, 0);
    assert!(
        issues.contains(&"equivalent_cash_difference".to_string()),
        "{issues:?}"
    );
    // Within one atom of tolerance it agrees; two atoms off it does not.
    assert!(reconcile(&mut f, booked, 1).is_empty());
    assert!(reconcile(&mut f, booked - 1, 1).is_empty());
    assert!(!reconcile(&mut f, booked + 2, 1).is_empty());
    assert!(!reconcile(&mut f, booked, -1).is_empty());

    // The residual survives a round trip (recounted on deserialization).
    let ledger = &f.engine.state().ledger;
    let back: mm_core::ledger::Ledger =
        serde_json::from_str(&serde_json::to_string(ledger).unwrap()).unwrap();
    assert_eq!(back.fee_residual(), residual);

    // The same execution reported with another residual is a conflict.
    let mut ledger = back;
    let conflict = ledger.trade(Trade {
        symbol: "BTCUSDC".into(),
        id: 7,
        side: 1,
        quantity: 1,
        price: 495,
        fee: Some(2),
        fee_residual: residual - 1,
    });
    assert!(conflict.is_err());
}

// Audit 2026-11-11 (P3): an order the venue closed on its own (deadman
// countdown, liquidation, administrative cancel) had no kernel event, so it
// stayed live and every reconciliation reported `order_difference`. The
// venue's final record closes it; a command still pending, a generation or
// quantity mismatch, or executions not yet booked are refused.
#[test]
fn an_order_the_venue_closed_is_closed_and_then_reconciles() {
    let mut f = posted("venue-closed", config(false, false));
    f.engine.take_command(1, MS, TIME).unwrap();
    f.engine.apply(receipt(1, 1, 0, false)).unwrap();
    let generation = f.engine.state().orders[&1].generation;
    let closed = |generation, total, filled| Event::OrderClosed {
        order_id: 1,
        generation,
        total,
        filled,
        evidence: "a".repeat(64),
    };
    let fact = |engine: &Engine, terminal| mm_core::recovery::OrderFact {
        id: 1,
        generation: engine.state().orders[&1].generation,
        side: 1,
        total: 1,
        filled: 0,
        terminal,
    };
    // Before: the venue's terminal record is a difference.
    let event = snapshot(&f.engine, 2 * MS, vec![fact(&f.engine, true)]);
    f.engine.apply(event).unwrap();
    let issues = &f.engine.state().recovery.as_ref().unwrap().issues;
    assert!(issues.contains(&"order_difference:1".into()), "{issues:?}");
    assert!(f.engine.apply(closed(generation + 1, 1, 0)).is_err());
    assert!(f.engine.apply(closed(generation, 2, 0)).is_err());
    assert!(
        f.engine.apply(closed(generation, 1, 1)).is_err(),
        "an unbooked execution"
    );
    f.engine.apply(closed(generation, 1, 0)).unwrap();
    assert!(f.engine.state().orders[&1].order.terminal);
    // Idempotent on replay of the same evidence.
    f.engine.apply(closed(generation, 1, 0)).unwrap();
    let event = snapshot(&f.engine, 3 * MS, vec![fact(&f.engine, true)]);
    f.engine.apply(event).unwrap();
    let report = f.engine.state().recovery.as_ref().unwrap();
    assert!(report.issues.is_empty(), "{:?}", report.issues);
}

#[test]
fn an_order_with_a_pending_cancel_is_not_closed_by_venue_evidence() {
    let mut f = posted("venue-closed-pending", config(false, false));
    f.engine.take_command(1, MS, TIME).unwrap();
    f.engine.apply(receipt(1, 1, 0, false)).unwrap();
    f.engine
        .apply(Event::Trip {
            reason: "private_connection_lost".into(),
        })
        .unwrap();
    let (plan, _) = emergency(&f.engine, 2 * MS);
    send_first(&mut f, plan, 2 * MS);
    let order = &f.engine.state().orders[&1];
    assert_ne!(order.order.pending, mm_core::orders::Pending::None);
    let generation = order.generation;
    assert!(
        f.engine
            .apply(Event::OrderClosed {
                order_id: 1,
                generation,
                total: 1,
                filled: 0,
                evidence: "a".repeat(64),
            })
            .is_err()
    );
}

// Review 6 (fee rounding): loss limits and consumed loss read the booked
// cash, which a fixed fee rate can round the same way on every fill. They
// now read the exact cash (booked minus the accumulated residual), rounded
// down to an atom.
#[test]
fn consumed_loss_and_marked_wealth_use_the_exact_cash() {
    let mut f = posted("exact-cash", config(false, true));
    f.engine.take_command(1, MS, TIME).unwrap();
    f.engine.apply(receipt(1, 1, 0, false)).unwrap();
    // A maker rebate of 0.914 atom, booked as 1 atom with the 0.086 atom
    // difference (1e-18 units) kept as its residual.
    f.engine
        .apply(Event::Fill {
            order_id: 1,
            trade: Trade {
                symbol: "BTCUSDC".into(),
                id: 7,
                side: 1,
                quantity: 1,
                price: 495,
                fee: Some(-1),
                fee_residual: 86 * 10i128.pow(11),
            },
        })
        .unwrap();
    let state = f.engine.state();
    let decimals = state.config.contract.money_decimals;
    assert_eq!(decimals, 4, "the residual above is for 4 decimals");
    let booked = state.ledger.wealth(400).unwrap();
    let exact = state.ledger.risk_wealth(400, decimals).unwrap();
    assert_eq!(exact, booked - 1);
    let mut h = health(&f.engine, 2 * MS);
    h.mark_price = 400;
    f.engine.apply(Event::Health(h)).unwrap();
    let state = f.engine.state();
    assert_eq!(
        state.safety.consumed_loss,
        state.config.initial_cash - exact,
        "booked would give {}",
        state.config.initial_cash - booked
    );
}

fn capital(id: &str, delta: i128, capital: bool) -> Event {
    Event::Cash {
        id: id.into(),
        delta,
        residual: 0,
        capital,
    }
}

// Independent review of P10 (wealth): account facts measure the consumed
// loss on trading wealth. A 25 USDC withdrawal from the 1000 USDC session
// (loss limit 10 USDC) consumes nothing and latches no halt.
#[test]
fn a_withdrawal_is_not_consumed_loss_in_account_facts() {
    let mut f = long_one("p10-withdrawal", config(false, true), Some(0));
    f.engine
        .apply(capital("binance:income:TRANSFER:1", -250_000, true))
        .unwrap();
    reconcile_filled(&mut f, 2 * MS);
    f.engine
        .apply(Event::Health(health(&f.engine, 2 * MS)))
        .unwrap();
    let state = f.engine.state();
    assert_eq!(state.safety.consumed_loss, 0);
    assert!(state.halted.is_empty(), "{:?}", state.halted);
}

// 9 USDC lost, 30 USDC paid in, 2 USDC more lost: 11 USDC of trading loss
// is consumed and the budget halt latches, deposit or not.
#[test]
fn a_deposit_does_not_hide_consumed_loss_in_account_facts() {
    let mut f = long_one("p10-deposit", config(false, true), Some(0));
    for event in [
        capital("binance:income:FUNDING_FEE:1", -90_000, false),
        capital("binance:income:TRANSFER:2", 300_000, true),
        capital("binance:income:FUNDING_FEE:3", -20_000, false),
    ] {
        f.engine.apply(event).unwrap();
    }
    reconcile_filled(&mut f, 2 * MS);
    f.engine
        .apply(Event::Health(health(&f.engine, 2 * MS)))
        .unwrap();
    let state = f.engine.state();
    let gain = state.ledger.wealth(500).unwrap() - state.ledger.wealth(495).unwrap();
    assert_eq!(state.safety.consumed_loss, 110_000 - gain);
    assert!(state.halted.contains("risk_budget_exceeded"));
}

// Independent review of P10 (isolated margin): account facts judge an
// isolated position on its own equity against maintenance plus the exit
// reserve, however large the account equity.
#[test]
fn account_facts_judge_an_isolated_position_on_its_own_equity() {
    for (short, halts) in [(1, true), (0, false)] {
        let mut f = long_one(
            &format!("p10-isolated-{short}"),
            config(false, true),
            Some(0),
        );
        reconcile_filled(&mut f, 2 * MS);
        let contract = &f.engine.state().config.contract;
        let needed = contract
            .maintenance_and_exit(contract.notional(500, 1).unwrap())
            .unwrap();
        assert!(needed > 0);
        let mut h = health(&f.engine, 2 * MS);
        assert!(h.equity > 100 * needed);
        h.position_equity = Some(needed - short);
        f.engine.apply(Event::Health(h)).unwrap();
        assert_eq!(
            f.engine.state().halted.contains("risk_budget_exceeded"),
            halts,
            "{short}"
        );
    }
}

// ---- Market frames and account health (FINAL_SYSTEM_DESIGN 15.6.1) ----------
// A public ticker, trade or mark is not account evidence: it leaves the
// account health in place (it expires on its own deadline). What depends on
// the mark (loss limit, margin, price band) is judged at the latest mark.

/// `long_one` with a fresh account health at `now`: mark 500, free margin
/// `free_margin`, valid for 900 ms. No price band, a loss limit of 50 money
/// atoms (0.005 USDC: one lot loses one atom per mark atom).
fn long_one_healthy(name: &str, now: u64, free_margin: i128) -> Fixture {
    let mut config = config(true, false);
    config.contract.price_band = None;
    config.mandate.maximum_loss_product_atoms = 50;
    let mut f = long_one(name, config, Some(0));
    let mut h = health(&f.engine, now);
    h.free_margin = free_margin;
    f.engine.apply(Event::Health(h)).unwrap();
    assert!(f.engine.state().health.is_some() && f.engine.state().safety.health.is_some());
    f
}

/// Flat, reconciled engine without a model or a deadman renewal (so one
/// is due at once), with a fresh account health at `now` valid for 900 ms.
fn flat_healthy(name: &str, now: u64) -> Fixture {
    let mut f = unrenewed(name);
    let h = health(&f.engine, now);
    f.engine.apply(Event::Health(h)).unwrap();
    f
}

/// A one-lot bid (command and order 2) at tick 99 (495, the touch).
fn bid_two() -> Plan {
    Plan {
        commands: vec![Command {
            id: 2,
            after_ack: vec![],
            action: Action::Post {
                key: OrderKey {
                    id: 2,
                    generation: 1,
                },
                side: 1,
                price: 99,
                lots: 1,
            },
        }],
    }
}

/// Whether the kernel admits the new bid at `now` (prepares it for sending).
fn admits_bid(engine: &Engine, now: u64) -> bool {
    engine
        .state()
        .preview_plan(&bid_two(), now, now + 500 * MS)
        .is_ok_and(|s| s.commands[&2].status == CommandStatus::Prepared)
}

fn market_frames(f: &mut Fixture, at: u64, mark: i64, trade_id: u64) {
    f.engine
        .apply(Event::Ticker(mm_core::facts::Ticker {
            bid: 495,
            bid_quantity: 1,
            ask: 505,
            ask_quantity: 1,
            receive_ns: at,
        }))
        .unwrap();
    f.engine
        .apply(Event::PublicTrade(mm_core::facts::PublicTrade {
            trade_id,
            side: 1,
            price: 500,
            quantity: 1,
            receive_ns: at + 1,
        }))
        .unwrap();
    f.engine
        .apply(Event::ReferencePrice(mm_core::facts::OfficialMark {
            price_atoms: 500,
            receive_ns: at + 2,
        }))
        .unwrap();
    f.engine
        .apply(Event::OfficialMark(mm_core::facts::OfficialMark {
            price_atoms: mark,
            receive_ns: at + 3,
        }))
        .unwrap();
}

/// (a) Ticker, trade, reference and an unchanged mark leave the account
/// health in place, and a due deadman renewal is scheduled (before this
/// fix every one of them cleared it, so the scheduler only offered
/// `RefreshHealth` and renewals starved under dense market data).
#[test]
fn market_frames_keep_account_health_and_a_due_renewal_is_scheduled() {
    let now = 10 * MS;
    let mut f = flat_healthy("market-keeps-health", now);
    for i in 0..20 {
        market_frames(&mut f, now + 10 * i * MS, 500, i + 1);
        let state = f.engine.state();
        assert!(
            state.health.is_some(),
            "frame {i} cleared the account health"
        );
        assert!(state.safety.health.is_some());
        assert!(state.halted.is_empty(), "{:?}", state.halted);
    }
    let at = f.engine.state().clock_ns;
    let work = f.engine.next_work(at, 3).unwrap();
    assert!(
        matches!(work, mm_core::engine::Work::RenewDeadman),
        "{work:?}"
    );
    assert!(admits_bid(&f.engine, at));
}

/// (b) A mark that moves the long position past the loss limit after the
/// account health still refuses new risk: the loss is judged at the new
/// mark, not the health's.
#[test]
fn a_mark_past_the_loss_limit_refuses_new_risk_after_market_frames() {
    let now = 10 * MS;
    let mut f = long_one_healthy("mark-loss", now, 10_000_000);
    assert!(admits_bid(&f.engine, now + MS));
    // Bought at 495: at 440 the lot has lost 55 > 50.
    market_frames(&mut f, now + 2 * MS, 440, 1);
    let state = f.engine.state();
    assert!(
        state.halted.contains("mark_loss_limit"),
        "{:?}",
        state.halted
    );
    assert!(!admits_bid(&f.engine, now + 3 * MS));
    assert!(
        state.safety.consumed_loss >= 55,
        "{}",
        state.safety.consumed_loss
    );
}

/// The margin a second lot needs at a mark: both lots at the higher of the
/// bid (495) and the mark, less what the held lot already needs.
fn bid_margin(engine: &Engine, mark: i64) -> i128 {
    let contract = &engine.state().config.contract;
    let reachable = contract
        .required_margin(contract.notional(mark.max(495), 2).unwrap())
        .unwrap();
    let held = contract
        .required_margin(contract.notional(mark, 1).unwrap())
        .unwrap();
    reachable - held
}

/// (b) Free margin that just covers the bid at the health's mark does not
/// cover it once an adverse mark (within the loss limit) arrives: the
/// account's free margin is reduced by the mark-to-market loss since the
/// health and the margin is recomputed at the new mark. A favourable mark
/// is never credited.
#[test]
fn an_adverse_mark_within_the_loss_limit_still_refuses_a_bid_free_margin_cannot_cover() {
    let now = 10 * MS;
    let probe = long_one_healthy("mark-margin-probe", now, 10_000_000);
    let needed = bid_margin(&probe.engine, 500);
    drop(probe);
    let mut f = long_one_healthy("mark-margin", now, needed);
    assert!(admits_bid(&f.engine, now + MS));
    let mut short = long_one_healthy("mark-margin-short", now, needed - 1);
    assert!(!admits_bid(&short.engine, now + MS));
    // A favourable mark (the lot gains) adds no margin.
    market_frames(&mut short, now + 2 * MS, 540, 1);
    assert!(short.engine.state().halted.is_empty());
    assert!(!admits_bid(&short.engine, now + 3 * MS));
    // Adverse by 30 atoms: a 25-atom loss on a lot bought at 495.
    market_frames(&mut f, now + 2 * MS, 470, 1);
    let state = f.engine.state();
    assert!(state.halted.is_empty(), "{:?}", state.halted);
    assert!(state.health.is_some());
    assert!(!admits_bid(&f.engine, now + 3 * MS));
    // Back at the health's mark the snapshot's free margin applies again.
    market_frames(&mut f, now + 4 * MS, 500, 2);
    assert!(admits_bid(&f.engine, now + 5 * MS));
}

/// (b) The safety interlock's view of the account (which the deadman
/// renewal requires) is re-marked too: a mark whose margin the account's
/// equity cannot carry makes the process unhealthy, and an exhausted margin
/// budget latches a halt, as with an account health at that mark.
#[test]
fn the_safety_interlock_is_re_marked_by_an_official_mark() {
    let now = 10 * MS;
    let mut f = long_one_healthy("mark-safety", now, 10_000_000);
    let rules = f.engine.state().config.contract.identity.rules_version;
    assert!(f.engine.state().safety.healthy(rules));
    market_frames(&mut f, now + MS, 470, 1);
    let state = f.engine.state();
    let h = state.safety.health.as_ref().unwrap();
    assert_eq!(h.mark, 470);
    let contract = &state.config.contract;
    assert_eq!(
        h.maintenance_and_exit,
        contract
            .required_margin(contract.notional(470, 1).unwrap())
            .unwrap()
    );
    assert_eq!(h.isolated_equity, 10_000_000 - 30);
    assert_eq!(h.free_margin, 10_000_000 - 30);
}

/// (c) The account health still expires on its own deadline, market frames
/// or not: then the scheduler asks for fresh health and new risk waits.
#[test]
fn account_health_expires_on_its_own_deadline_despite_market_frames() {
    let now = 10 * MS;
    let mut f = flat_healthy("health-expires", now);
    let until = f.engine.state().health.as_ref().unwrap().valid_until_ns;
    let ttl = f.engine.state().config.safety_policy.health_ttl_ms * MS;
    let mut at = now + MS;
    let mut id = 1;
    while at + 10 * MS < until {
        market_frames(&mut f, at, 500, id);
        at += 50 * MS;
        id += 1;
    }
    assert!(f.engine.state().health.is_some());
    assert!(admits_bid(&f.engine, until - MS));
    assert!(!matches!(
        f.engine.next_work(until - MS, 3).unwrap(),
        mm_core::engine::Work::RefreshHealth
    ));
    let work = f.engine.next_work(until, 3).unwrap();
    assert!(
        matches!(work, mm_core::engine::Work::RefreshHealth),
        "{work:?}"
    );
    assert!(!admits_bid(&f.engine, until));
    let account = mm_core::health::account(f.engine.state(), ttl, until).unwrap();
    assert_eq!(account.status, mm_core::health::FeedStatus::Stale);
}

// ---- Reconciliation of unsent and attempted placements ---------------------

fn issues(engine: &Engine) -> Vec<String> {
    engine.state().recovery.as_ref().unwrap().issues.clone()
}

/// A prepared bid that was never sent (no send attempt recorded) cannot be
/// at the venue: a venue listing without it is not a missing order, and the
/// reconciliation completes.
#[test]
fn a_prepared_never_sent_order_is_not_missing_from_the_venue() {
    let mut f = posted("unsent-not-missing", config(true, false));
    let state = f.engine.state();
    assert_eq!(state.commands[&1].status, CommandStatus::Prepared);
    assert!(state.commands[&1].request_serial.is_none());
    f.engine.apply(snapshot(&f.engine, MS, vec![])).unwrap();
    assert!(issues(&f.engine).is_empty(), "{:?}", issues(&f.engine));
    let state = f.engine.state();
    assert!(!state.halted.contains("reconciliation_required"));
    assert!(state.position_confirmed);
    // Still prepared, and still sendable once health is fresh again.
    assert_eq!(state.commands[&1].status, CommandStatus::Prepared);
}

/// A bid whose send attempt is durable may have reached the venue, whether
/// its outcome is still awaited or already unknown: a venue listing without
/// it keeps it as possibly live (missing and unresolved), and reconciliation
/// stays required.
#[test]
fn an_attempted_or_unknown_placement_is_still_taken_as_possibly_live() {
    for timed_out in [false, true] {
        let mut f = posted(
            &format!("attempted-missing-{timed_out}"),
            config(true, false),
        );
        f.engine.take_command(1, MS, TIME).unwrap();
        assert_eq!(
            f.engine.state().commands[&1].status,
            CommandStatus::Attempted
        );
        if timed_out {
            f.engine.apply(Event::Timeout { command_id: 1 }).unwrap();
            assert_eq!(f.engine.state().commands[&1].status, CommandStatus::Unknown);
        }
        f.engine.apply(snapshot(&f.engine, 2 * MS, vec![])).unwrap();
        let found = issues(&f.engine);
        assert!(
            found.contains(&"missing_known_order:1".to_string()),
            "{found:?}"
        );
        assert!(
            found.contains(&"unresolved_command:1".to_string()),
            "{found:?}"
        );
        assert!(f.engine.state().halted.contains("reconciliation_required"));
    }
}

// ---- WebSocket admission during a REST throttle or ban cooldown -----------
// Binance's limits and IP bans (HTTP 429/418) are on requests to the REST
// API (USDⓈ-M futures General Info, "LIMITS"): nothing there forbids frames
// on an already established WebSocket connection. A message on an open
// connection (a ping) is still charged to its own budget but not refused
// by the cooldown, so the cooldown does not end the public and private
// streams; a new connection waits for the cooldown to end.

fn ws_attempt(engine: &Engine, kind: mm_core::service::Kind, at_ms: u64) -> Event {
    Event::ServiceAttempt(mm_core::service::Attempt {
        id: engine.state().last_service_id + 1,
        kind,
        request_hash: "a".repeat(64),
        now_ns: engine.state().clock_ns,
        accounting_time: mm_core::request_budget::TimeRange {
            lower_ms: at_ms,
            upper_ms: at_ms,
        },
    })
}

#[test]
fn a_rest_cooldown_refuses_new_connections_but_not_messages_on_open_ones() {
    let mut f = unrenewed("ws-cooldown");
    let mut config = f.engine.state().config.clone();
    for kind in ["ws_connect", "ws_message", "public_read", "listen_key"] {
        config
            .requests
            .command_costs
            .insert(kind.into(), BTreeMap::from([("account".into(), 1)]));
    }
    let directory = f.directory.join("ws");
    std::fs::create_dir(&directory).unwrap();
    let mut engine = Engine::create(&directory.join("state.wal"), config, RECORD).unwrap();
    engine
        .apply(Event::RequestCounters {
            time: TIME,
            counters: vec![CounterSnapshot {
                dimension: "account".into(),
                window_start_ms: 0,
                used: 0,
            }],
        })
        .unwrap();
    f.engine = engine;
    use mm_core::service::Kind;
    f.engine
        .apply(Event::RequestThrottled {
            upper_server_ms: 0,
            retry_after_ms: Some(10_000),
            ban: true,
        })
        .unwrap();
    assert_eq!(f.engine.state().requests.budget.blocked_until_ms, 10_000);
    // A ping on an open connection goes; a new connection and a REST read
    // do not.
    f.engine
        .apply(ws_attempt(&f.engine, Kind::WsMessage, 5_000))
        .unwrap();
    for kind in [
        Kind::WsConnect,
        Kind::Query,
        Kind::PublicRead,
        Kind::ListenKey,
    ] {
        assert_eq!(
            f.engine
                .apply(ws_attempt(&f.engine, kind, 5_000))
                .unwrap_err(),
            "venue throttle/ban cooldown active",
            "{kind:?}"
        );
    }
    // Once the cooldown has ended a connection may be opened again.
    f.engine
        .apply(ws_attempt(&f.engine, Kind::WsConnect, 10_000))
        .unwrap();
}
