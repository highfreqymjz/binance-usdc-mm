//! The released model through an order life cycle at the core level, with
//! the same mm-core calls the session makes (`Artifact::observation_label`,
//! `Artifact::evidence_flow`, `Engine::next_work`, `decide_continuous`).
//! Synthetic release and hand-made evidence: not verified against any venue.
mod support;
use mm_core::{
    contracts::{ModelRelease, delivered},
    engine::{AccountHealth, Engine, Event, Work},
    joint::qvi::Choice,
    request_budget::{CounterSnapshot, TimeRange},
};
use std::collections::BTreeMap;

const TIME: TimeRange = TimeRange {
    lower_ms: 0,
    upper_ms: 0,
};
const MS: u64 = 1_000_000;

pub struct Core {
    pub engine: Engine,
    pub release: ModelRelease,
    pub now: u64,
    dir: tempfile::TempDir,
}
/// The default catalog release, built once per test binary.
fn release() -> ModelRelease {
    static RELEASE: std::sync::OnceLock<ModelRelease> = std::sync::OnceLock::new();
    RELEASE
        .get_or_init(|| support::build(support::program(&support::config())).unwrap())
        .clone()
}
fn health(engine: &mut Engine, now: u64) {
    let until = now + 1_000 * MS;
    let state = engine.state();
    let health = AccountHealth {
        observed_ns: now,
        valid_until_ns: until,
        mark_price: 1005,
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
impl Core {
    pub fn new(release: ModelRelease) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut engine =
            Engine::create(&dir.path().join("wal"), support::config(), 1 << 24).unwrap();
        engine
            .apply(Event::BookSnapshot(mm_core::facts::Snapshot {
                epoch: 1,
                sequence: 1,
                receive_ns: 0,
                bids: vec![mm_core::facts::Level {
                    price: 990,
                    quantity: 1_000,
                }],
                asks: vec![mm_core::facts::Level {
                    price: 1010,
                    quantity: 1_000,
                }],
                coverage: mm_core::facts::Coverage {
                    bid_floor: 990,
                    ask_ceiling: 1010,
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
                price_atoms: 1005,
                receive_ns: 0,
            }),
            Event::ReferencePrice(mm_core::facts::OfficialMark {
                price_atoms: 1004,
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
            dir,
        }
    }
    pub fn tick(&mut self) -> u64 {
        self.now += MS;
        self.now
    }
    /// The evidence event the session would apply for a batch whose
    /// released base label is `base`.
    pub fn evidence(&mut self, base: Option<&str>) -> Event {
        let now = self.tick();
        let state = self.engine.state();
        let artifact = state.continuous.as_ref().unwrap();
        Event::ContinuousEvidence {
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
        }
    }
    /// Health again, the session's model step, and the decision when due.
    pub fn decide(&mut self) -> Option<Choice> {
        let now = self.tick();
        health(&mut self.engine, now);
        let event = self.evidence(None);
        self.engine.apply(event).unwrap();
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
                Some(proposal.decision.choice)
            }
            _ => None,
        }
    }
}

#[test]
fn after_an_intervention_evidence_is_conditioned_on_the_baseline() {
    let config = support::config();
    let mut program = support::program(&config);
    support::with_idle_flow(&mut program);
    let mut core = Core::new(support::build(program).unwrap());
    assert_eq!(core.decide(), Some(Choice::Intervene("post".into())));
    // The session conditions on the baseline, not the initial flow ...
    let state = core.engine.state();
    let artifact = state.continuous.as_ref().unwrap();
    assert_eq!(artifact.evidence_flow(state, "idle"), "keep");
    // ... and the kernel refuses any other flow, even one the mode has.
    let Event::ContinuousEvidence {
        label,
        received,
        options,
        ..
    } = core.evidence(Some(support::MARKET))
    else {
        unreachable!()
    };
    let refused = core
        .engine
        .apply(Event::ContinuousEvidence {
            flow_id: "idle".into(),
            label: label.clone(),
            received: received.clone(),
            options: options.clone(),
            now_ns: None,
            log_likelihood: None,
        })
        .unwrap_err();
    assert!(refused.contains("baseline"), "{refused}");
    core.engine
        .apply(Event::ContinuousEvidence {
            flow_id: "keep".into(),
            label,
            received,
            options,
            now_ns: None,
            log_likelihood: None,
        })
        .unwrap();
}

#[test]
fn each_batch_log_likelihood_is_written_to_the_journal() {
    let mut core = Core::new(release());
    let mut expected = Vec::new();
    for _ in 0..3 {
        let event = core.evidence(Some(support::MARKET));
        core.engine.apply(event).unwrap();
        // The empty bid at inventory 0: public (0.2/s) and unchanged
        // private (0.05/s) batches only; 1 ms of survival, then the mark.
        expected.push(-0.25 * 0.001 + 0.2_f64.ln());
    }
    let record = core.engine.state().continuous_likelihood.clone().unwrap();
    assert_eq!(record.batches, 3);
    assert_eq!(record.label.as_deref(), Some(support::MARKET));
    assert!((record.log_likelihood - expected[2]).abs() < 1e-6);
    assert!((record.cumulative - expected.iter().sum::<f64>()).abs() < 1e-6);
    // Offline: the journal alone gives the per-batch series.
    let reader =
        mm_core::journal::FileReader::open(&core.dir.path().join("wal"), 1 << 24, None).unwrap();
    let series: Vec<f64> = reader
        .map(|r| r.unwrap().payload)
        .filter_map(|p| p.get("ContinuousEvidence")?.get("log_likelihood")?.as_f64())
        .collect();
    assert_eq!(series.len(), 3);
    for (got, want) in series.iter().zip(&expected) {
        assert!((got - want).abs() < 1e-6, "{got} {want}");
    }
    // The records name the canonical book instead of copying it (design
    // 15.4): the depth is rebuilt from the replayed state.
    let reader =
        mm_core::journal::FileReader::open(&core.dir.path().join("wal"), 1 << 24, None).unwrap();
    let evidence: Vec<serde_json::Value> = reader
        .map(|r| r.unwrap().payload)
        .filter_map(|p| p.get("ContinuousEvidence").cloned())
        .collect();
    assert_eq!(evidence.len(), 3);
    for e in &evidence {
        assert_eq!(e["received"]["book_from_state"], true, "{e}");
        assert!(e["received"].get("bids").is_none() && e["received"].get("asks").is_none());
    }
    // Replay from record 1 rebuilds the same whole state (an offline
    // checkpoint is the replayed state; a resume then adds its own restart
    // steps), and the same likelihood record.
    let live = serde_json::to_value(core.engine.state()).unwrap();
    drop(core.engine);
    let wal = core.dir.path().join("wal");
    let written = Engine::write_checkpoint_offline_report(&wal, 1 << 24, None).unwrap();
    let replayed = mm_core::checkpoint::load(&written.path).unwrap().state;
    assert_eq!(serde_json::to_value(&replayed).unwrap(), live);
    let resumed = Engine::resume(&wal, 1 << 24).unwrap();
    assert_eq!(resumed.state().continuous_likelihood, Some(record));
}

impl Core {
    fn mode_name(&self) -> String {
        let modes = support::catalog().modes(1).unwrap();
        modes[self.engine.state().continuous_state.as_ref().unwrap().mode]
            .name
            .clone()
    }
    /// A private fact, then the evidence the session applies for it.
    fn private(&mut self, fact: Event) {
        self.engine.apply(fact).unwrap();
        let event = self.evidence(Some(support::PRIVATE));
        self.engine.apply(event).unwrap();
        self.assert_live();
    }
    fn assert_live(&self) {
        let state = self.engine.state();
        assert!(state.model_fault.is_none(), "{:?}", state.model_fault);
        assert!(!state.halted.contains("model_observation_unsupported"));
    }
    fn receipt(&mut self, command_id: u64, filled: i64, terminal: bool) {
        self.private(Event::Receipt(mm_core::engine::Receipt {
            command_id,
            accepted: true,
            total: 2,
            filled,
            terminal,
            evidence: format!("venue-{command_id}"),
        }));
    }
    fn fill(&mut self, order_id: u64, id: u64) {
        self.private(Event::Fill {
            order_id,
            trade: mm_core::ledger::Trade {
                symbol: "BTCUSDC".into(),
                id,
                side: 1,
                quantity: 1,
                price: 990,
                fee: Some(0),
                fee_residual: 0,
            },
        });
    }
    fn send(&mut self, command_id: u64) {
        let now = self.tick();
        self.engine.take_command(command_id, now, TIME).unwrap();
    }
    fn last_command(&self) -> u64 {
        *self.engine.state().commands.keys().next_back().unwrap()
    }
}

#[test]
fn a_release_built_on_the_release_path_decides_through_a_whole_order_life() {
    use mm_core::joint::control::Action;
    let mut core = Core::new(release());
    assert_eq!(core.mode_name(), "inv0|bid:empty");
    // Post two lots at the bid (198 ticks), a fresh order and command.
    assert_eq!(core.decide(), Some(Choice::Intervene("post".into())));
    let post = core.last_command();
    let command = core.engine.state().commands[&post].command.clone();
    assert!(matches!(
        command.action,
        Action::Post {
            side: 1,
            price: 198,
            lots: 2,
            ..
        }
    ));
    let Action::Post { key, .. } = command.action else {
        unreachable!()
    };
    assert_eq!(core.mode_name(), "inv0|bid:0/2-place-prepared");
    // Sent, then acknowledged as resting.
    core.send(post);
    core.receipt(post, 0, false);
    assert_eq!(core.mode_name(), "inv0|bid:0/2-resting");
    assert_eq!(core.decide(), Some(Choice::Wait("keep".into())));
    // Partial fill.
    core.fill(key.id, 1);
    assert_eq!(core.mode_name(), "inv1|bid:1/2-resting");
    assert_eq!(core.decide(), Some(Choice::Wait("keep".into())));
    // Complete fill: the order drops out of the mode.
    core.fill(key.id, 2);
    assert_eq!(core.mode_name(), "inv2|bid:empty");
    assert_eq!(core.engine.state().ledger.position, 2);
    // A new post: another order identity, same catalog shape.
    assert_eq!(core.decide(), Some(Choice::Intervene("post".into())));
    let repost = core.last_command();
    let Action::Post { key: second, .. } =
        core.engine.state().commands[&repost].command.action.clone()
    else {
        panic!("expected a post");
    };
    assert_ne!(second.id, key.id);
    assert_eq!(core.mode_name(), "inv2|bid:0/2-place-prepared");
    core.send(repost);
    core.receipt(repost, 0, false);
    assert_eq!(core.mode_name(), "inv2|bid:0/2-resting");
    // Cancelled, sent, confirmed.
    assert_eq!(core.decide(), Some(Choice::Intervene("cancel".into())));
    let cancel = core.last_command();
    assert!(matches!(
        &core.engine.state().commands[&cancel].command.action,
        Action::Cancel { key: k } if k.id == second.id
    ));
    assert_eq!(core.mode_name(), "inv2|bid:0/2-cancel-prepared");
    core.send(cancel);
    core.receipt(cancel, 0, true);
    assert_eq!(core.mode_name(), "inv2|bid:empty");
    // The model still decides after the whole cycle.
    assert!(core.decide().is_some());
    core.assert_live();
    // Every evidence (5 private batches, 6 model ticks) left its
    // log-likelihood.
    let record = core.engine.state().continuous_likelihood.as_ref().unwrap();
    assert_eq!(record.batches, 11, "{record:?}");
    assert!(record.cumulative.is_finite());
}
