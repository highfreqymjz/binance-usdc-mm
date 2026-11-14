//! A two-sided quote-edge release (the builder `calibrate-edge-release`
//! uses, `release_template::program`) driven through a whole order life by
//! a test-only simulated venue at the kernel boundary: post, acknowledgement,
//! partial fill, complete fill, a new decision, and a cancel after the mark
//! moves through the resting order. The kernel's own calls are used
//! (`decide_continuous`, `take_command`, receipts and fills as kernel
//! events, the session's labelling functions); the venue is a few lines of
//! test code that answers each sent command.
//!
//! Not production evidence and not verified against any venue: the fitted
//! numbers are synthetic (`release_template::tests::fitted`), the three
//! error terms public data cannot estimate are declared test-only bounds,
//! and the adverse selection is set favourable (test-only) so that the
//! model posts at all. The daemon-level loopback scenario stays blocked
//! (`driver_e2e_tests`: market frames clear account health).
use crate::release_template::{self, tests as template};
use mm_core::{
    contracts::{ModelRelease, delivered},
    engine::{AccountHealth, Config, Engine, Event, Work},
    joint::{control::Action, qvi::Choice},
    request_budget::{CounterSnapshot, TimeRange},
};
use std::collections::BTreeMap;

const TIME: TimeRange = TimeRange {
    lower_ms: 0,
    upper_ms: 0,
};
const MS: u64 = 1_000_000;
/// Two-lot orders: one partial fill state.
const LOTS: i64 = 2;

fn release() -> ModelRelease {
    let mut fitted = template::fitted(0.5);
    // Test-only: a join edge of 1.5 ticks, no exit distance or drift
    // charge, so that posting is worth more than waiting.
    for e in &mut fitted.empty_edge {
        e.theta = 1.5;
    }
    for f in fitted.fill.iter_mut().flat_map(|f| f.laws.iter_mut()) {
        f.join_edge = 1.5;
    }
    for c in &mut fitted.close_ticks {
        c.ticks_per_lot = 0.0;
    }
    fitted.mark_drift_bound = 0.0;
    let mut input = template::input(LOTS);
    // Test-only: the 0.4 s horizon's doubling error is of the order of the
    // value itself; declared tiny here so that the gate can admit a post.
    input.errors.event_tail = serde_json::from_value(serde_json::json!({
        "money": 1e-9, "evidence_sha256": "e".repeat(64),
        "description": "test-only: simulated-venue end-to-end"}))
    .unwrap();
    let mut built = release_template::program(&input, &fitted).unwrap();
    // Test-only, like the zero close cost: no fill before the closing
    // cancel's confirmation, so that posting is worth more than waiting.
    if let Some(a) = built.build.program.edge_accounting.as_mut() {
        a.pending.fill_rate_per_second = 0.0;
    }
    template::with_adverse(built, 5.0).build().unwrap()
}
fn config(release: &ModelRelease) -> Config {
    use mm_core::joint::adverse_selection::{GateBins, GateCell, GateTable};
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let mut config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    config.contract = release.program.contract.clone().unwrap();
    // Test-only admission table naming the release's (test-only) estimate.
    config.fee_gate.adverse_selection = Some(GateTable {
        estimate_sha256: "a".repeat(64),
        bins: GateBins {
            imbalance_permille: vec![],
            spread_cap: 1,
        },
        cells: [1, -1]
            .into_iter()
            .map(|side| GateCell {
                side,
                level_ticks: 0,
                spread_ticks: 1,
                imbalance_bin: 0,
                lower_millibp: 0,
            })
            .collect(),
    });
    config
}
fn health(engine: &mut Engine, now: u64) {
    let until = now + 1_000 * MS;
    let state = engine.state();
    let health = AccountHealth {
        observed_ns: now,
        valid_until_ns: until,
        mark_price: state.official_mark.as_ref().unwrap().price_atoms,
        equity: 10_000_000,
        free_margin: 10_000_000,
        position_equity: None,
        reconciled_position: state.ledger.position,
        facts_version: state.health.as_ref().map_or(0, |h| h.facts_version) + state.sequence + 1,
        public_valid_until_ns: until,
        private_valid_until_ns: until,
        strategy_valid_until_ns: until,
        transport_valid_until_ns: until,
        book_epoch: state.book.epoch,
        book_sequence: state.book.sequence,
    };
    engine.apply(Event::Health(health)).unwrap();
}
/// The kernel and the test-only venue.
struct Sim {
    engine: Engine,
    release: ModelRelease,
    now: u64,
    trade: u64,
    _dir: tempfile::TempDir,
}
impl Sim {
    fn new() -> Self {
        let release = release();
        let dir = tempfile::tempdir().unwrap();
        let mut engine =
            Engine::create(&dir.path().join("wal"), config(&release), 1 << 26).unwrap();
        // Touch 995 / 1010 atoms (199 / 202 ticks of 5), mark 1003 (200.6).
        engine
            .apply(Event::BookSnapshot(mm_core::facts::Snapshot {
                epoch: 1,
                sequence: 1,
                receive_ns: 0,
                bids: vec![mm_core::facts::Level {
                    price: 995,
                    quantity: 1_000,
                }],
                asks: vec![mm_core::facts::Level {
                    price: 1010,
                    quantity: 1_000,
                }],
                coverage: mm_core::facts::Coverage {
                    bid_floor: 900,
                    ask_ceiling: 1100,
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
        for event in [
            Event::OfficialMark(mm_core::facts::OfficialMark {
                price_atoms: 1003,
                receive_ns: 0,
            }),
            Event::ReferencePrice(mm_core::facts::OfficialMark {
                price_atoms: 1003,
                receive_ns: 0,
            }),
        ] {
            engine.apply(event).unwrap();
        }
        engine
            .apply(Event::Reconciliation(Box::new(
                mm_core::recovery::Snapshot {
                    identity: engine.state().config.contract.identity.clone(),
                    started_ns: 0,
                    completed_ns: 0,
                    private_watermarks: BTreeMap::from([("private/test".into(), 1)]),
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
        health(&mut engine, 0);
        engine.apply(Event::DeadmanRequested { now_ns: 0 }).unwrap();
        engine
            .apply(Event::DeadmanConfirmed {
                now_ns: 0,
                generation: 1,
                countdown_ms: 10_000,
            })
            .unwrap();
        engine
            .install_continuous(release.artifact.clone(), release.risk_resources.clone())
            .unwrap();
        let now = MS;
        let received = delivered(
            engine.state(),
            now,
            &release.support,
            release.maximum_market_age_ns,
        )
        .unwrap();
        let artifact = engine.state().continuous.clone().unwrap();
        let initial = artifact
            .condition(engine.state(), &release.initial, &received)
            .unwrap();
        engine
            .apply(Event::ObservedPrior {
                initial: Box::new(initial),
                received: Box::new(received),
                model_hash: mm_core::joint::controller::fingerprint(&artifact.model).unwrap(),
                evidence_hash: release.prior_evidence_hash.clone(),
                now_ns: now,
            })
            .unwrap();
        Self {
            engine,
            release,
            now,
            trade: 0,
            _dir: dir,
        }
    }
    fn tick(&mut self) -> u64 {
        self.now += MS;
        self.now
    }
    /// The evidence the session applies for a batch with base label `base`.
    fn evidence(&mut self, base: Option<&str>) {
        let now = self.tick();
        let state = self.engine.state();
        let artifact = state.continuous.as_ref().unwrap();
        let event = Event::ContinuousEvidence {
            flow_id: artifact.evidence_flow(state, &self.release.initial_flow),
            label: artifact.observation_label(state, base).unwrap(),
            received: delivered(
                state,
                now,
                &self.release.support,
                self.release.maximum_market_age_ns,
            )
            .unwrap(),
            options: self.release.support.propagation(),
            now_ns: None,
            log_likelihood: None,
        };
        self.engine.apply(event).unwrap();
        self.assert_live();
    }
    fn assert_live(&self) {
        let state = self.engine.state();
        assert!(state.model_fault.is_none(), "{:?}", state.model_fault);
        assert!(!state.halted.contains("model_observation_unsupported"));
    }
    /// Health, the model step, and the decision when due.
    fn decide(&mut self) -> Option<Choice> {
        let now = self.tick();
        health(&mut self.engine, now);
        self.evidence(None);
        let next = *self
            .engine
            .state()
            .commands
            .keys()
            .next_back()
            .unwrap_or(&0)
            + 1;
        match self.engine.next_work(self.now, next).unwrap() {
            Work::DecideContinuous { .. } => {
                let received = delivered(
                    self.engine.state(),
                    self.now,
                    &self.release.support,
                    self.release.maximum_market_age_ns,
                )
                .unwrap();
                let proposal = self.engine.decide_continuous(received, self.now).unwrap();
                eprintln!(
                    "decision {:?} value {} continuation {} advantage {:?} epsilon {:?} state {:?}",
                    proposal.decision.choice,
                    proposal.decision.value,
                    proposal.decision.continuation_value,
                    proposal.decision.advantage,
                    proposal.decision.epsilon_a,
                    proposal.decision.state
                );
                Some(proposal.decision.choice)
            }
            _ => None,
        }
    }
    fn mode(&self) -> String {
        let catalog = self
            .release
            .artifact
            .execution
            .as_ref()
            .unwrap()
            .catalog
            .clone()
            .unwrap();
        let modes = catalog
            .modes(self.engine.state().config.contract.units().lot)
            .unwrap();
        modes[self.engine.state().continuous_state.as_ref().unwrap().mode]
            .name
            .clone()
    }
    fn last_command(&self) -> u64 {
        *self.engine.state().commands.keys().next_back().unwrap()
    }
    // ---- The test-only venue: it answers what the kernel sent. ----
    fn send(&mut self, command_id: u64) {
        let now = self.tick();
        self.engine.take_command(command_id, now, TIME).unwrap();
    }
    fn private(&mut self, fact: Event) {
        self.engine.apply(fact).unwrap();
        self.evidence(Some(release_template::PRIVATE));
    }
    fn acknowledge(&mut self, command_id: u64, filled: i64, terminal: bool) {
        self.private(Event::Receipt(mm_core::engine::Receipt {
            command_id,
            accepted: true,
            total: LOTS,
            filled,
            terminal,
            evidence: format!("sim-{command_id}"),
        }));
    }
    fn fill(&mut self, order_id: u64, side: i64, price: i64, lots: i64) {
        self.trade += 1;
        self.private(Event::Fill {
            order_id,
            trade: mm_core::ledger::Trade {
                symbol: self
                    .engine
                    .state()
                    .config
                    .contract
                    .identity
                    .instrument
                    .clone(),
                id: self.trade,
                side,
                quantity: lots,
                price,
                fee: Some(0),
                fee_residual: 0,
            },
        });
    }
    fn mark(&mut self, atoms: i64) {
        let now = self.tick();
        self.engine
            .apply(Event::OfficialMark(mm_core::facts::OfficialMark {
                price_atoms: atoms,
                receive_ns: now,
            }))
            .unwrap();
        self.evidence(Some(release_template::MARKET));
    }
}

/// Builds a 980-mode release (two-lot orders, inventory ±2) with every
/// error re-solve: minutes even in a release build, far longer in a debug
/// one. Run it with
/// `cargo test --release -p exchange-connectors --lib -- --ignored e2e_sim_edge_release`.
#[test]
#[ignore = "slow: builds a 980-mode release; run with --release --ignored"]
fn e2e_sim_edge_release_posts_fills_partly_then_fully_redecides_and_cancels_unverified_live() {
    let mut sim = Sim::new();
    for (name, term) in sim.release.artifact.value.error.terms() {
        eprintln!("{name}: {:?}", term.as_ref().map(|t| t.money));
    }
    if let Ok(path) = std::env::var("SIM_RELEASE_OUT") {
        std::fs::write(path, serde_json::to_vec(&sim.release).unwrap()).unwrap();
    }
    assert_eq!(sim.mode(), "inv0|bid:empty|ask:empty");
    // Post at the touch: the first decision with a favourable edge.
    let choice = sim.decide();
    assert!(
        matches!(&choice, Some(Choice::Intervene(id)) if id.starts_with("post")),
        "{choice:?}"
    );
    let post = sim.last_command();
    let Action::Post {
        key, side, price, ..
    } = sim.engine.state().commands[&post].command.action.clone()
    else {
        panic!("expected a post");
    };
    // The book's touch on that side, in ticks (199 bid, 202 ask).
    assert_eq!(price, if side > 0 { 199 } else { 202 });
    let name = if side > 0 { "bid" } else { "ask" };
    assert!(
        sim.mode().contains(&format!("{name}:0/2-place-prepared")),
        "{}",
        sim.mode()
    );
    // Sent and acknowledged as resting.
    sim.send(post);
    sim.acknowledge(post, 0, false);
    assert!(
        sim.mode().contains(&format!("{name}:0/2-resting")),
        "{}",
        sim.mode()
    );
    let _ = sim.decide();
    // Partial fill, then a decision in the partial mode.
    sim.fill(key.id, i64::from(side), price * 5, 1);
    assert!(
        sim.mode().contains(&format!("{name}:1/2-resting")),
        "{}",
        sim.mode()
    );
    let _ = sim.decide();
    sim.assert_live();
    // Complete fill: the order drops out and the inventory is two lots.
    sim.fill(key.id, i64::from(side), price * 5, 1);
    assert_eq!(sim.engine.state().ledger.position, i64::from(side) * LOTS);
    assert!(
        sim.mode().contains(&format!("{name}:empty")),
        "{}",
        sim.mode()
    );
    // The model decides again after the fill. At the inventory limit it
    // can only quote the other side.
    let mut reposted = None;
    for _ in 0..5 {
        if let Some(Choice::Intervene(id)) = sim.decide()
            && id.starts_with("post")
        {
            reposted = Some(sim.last_command());
            break;
        }
    }
    let repost = reposted.expect("a new post after the complete fill");
    let Action::Post {
        key: second,
        side: other,
        ..
    } = sim.engine.state().commands[&repost].command.action.clone()
    else {
        panic!("expected a post");
    };
    assert_eq!(other, -side, "only the reducing side has room");
    assert_ne!(second.id, key.id);
    sim.send(repost);
    sim.acknowledge(repost, 0, false);
    let other_name = if other > 0 { "bid" } else { "ask" };
    assert!(
        sim.mode().contains(&format!("{other_name}:0/2-resting")),
        "{}",
        sim.mode()
    );
    // The mark moves through the resting order (its edge turns negative):
    // the model cancels it.
    sim.mark(if other > 0 { 990 } else { 1014 });
    let mut cancelled = None;
    for _ in 0..5 {
        if let Some(Choice::Intervene(id)) = sim.decide()
            && id.starts_with("cancel")
        {
            cancelled = Some(sim.last_command());
            break;
        }
    }
    let cancel = cancelled.expect("a cancel once the edge turned against the order");
    assert!(matches!(
        &sim.engine.state().commands[&cancel].command.action,
        Action::Cancel { key: k } if k.id == second.id
    ));
    sim.send(cancel);
    sim.acknowledge(cancel, 0, true);
    assert!(
        sim.mode().contains(&format!("{other_name}:empty")),
        "{}",
        sim.mode()
    );
    // Still deciding after the whole cycle.
    assert!(sim.decide().is_some() || sim.decide().is_some());
    sim.assert_live();
}
