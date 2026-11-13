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
    _dir: tempfile::TempDir,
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
            _dir: dir,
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
        })
        .unwrap_err();
    assert!(refused.contains("baseline"), "{refused}");
    core.engine
        .apply(Event::ContinuousEvidence {
            flow_id: "keep".into(),
            label,
            received,
            options,
        })
        .unwrap();
}
