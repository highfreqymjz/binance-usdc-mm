//! Independent review test (not by the catalog author): random legal order
//! event sequences through the real engine. Every state the engine reaches
//! must have an execution signature in the release's finite catalog, and the
//! model must keep deciding without a fault or an unsupported observation.
//! Synthetic release and hand-made evidence: not verified against any venue.
#![allow(dead_code)]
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

struct Walk(u64);
impl Walk {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

impl Core {
    fn signature_in_catalog(&self) -> bool {
        let state = self.engine.state();
        let artifact = state.continuous.as_ref().unwrap();
        let execution = artifact.execution.as_ref().unwrap();
        let signature = execution
            .signature(state, &artifact.binding.features)
            .unwrap();
        support::catalog()
            .modes(1)
            .unwrap()
            .iter()
            .any(|m| m.signature == signature)
    }
    fn live(&self) -> bool {
        let state = self.engine.state();
        state.model_fault.is_none() && !state.halted.contains("model_observation_unsupported")
    }
    fn unresolved(&self) -> Vec<(u64, mm_core::engine::Intent)> {
        self.engine
            .state()
            .commands
            .iter()
            .filter(|(_, i)| {
                matches!(
                    i.status,
                    mm_core::engine::CommandStatus::Prepared
                        | mm_core::engine::CommandStatus::Attempted
                )
            })
            .map(|(k, v)| (*k, v.clone()))
            .collect()
    }
}

/// One random legal venue step: send what is prepared, or answer an
/// attempted command (acknowledge, confirm a cancel), or fill one lot of a
/// live order (also before its acknowledgement or racing a cancel).
fn venue_step(core: &mut Core, walk: &mut Walk, trade: &mut u64) -> String {
    use mm_core::engine::CommandStatus::{Attempted, Prepared};
    use mm_core::joint::control::Action;
    let unresolved = core.unresolved();
    if let Some((id, _)) = unresolved.iter().find(|(_, i)| i.status == Prepared) {
        core.send(*id);
        return format!("send {id}");
    }
    let live: Vec<(u64, i64)> = core
        .engine
        .state()
        .orders
        .iter()
        .filter(|(_, o)| !o.order.terminal)
        .map(|(id, o)| (*id, o.order.filled))
        .collect();
    let choice = walk.next(3);
    if choice == 0
        && let Some((order, filled)) = live.first()
        && *filled < support::ORDER_LOTS
    {
        *trade += 1;
        core.fill(*order, *trade);
        return format!("fill {order} -> {}", filled + 1);
    }
    if choice == 1
        && let Some((id, intent)) = unresolved.iter().find(|(_, i)| i.status == Attempted)
    {
        let (order_filled, terminal) = match &intent.command.action {
            Action::Post { key, .. } => {
                let f = core
                    .engine
                    .state()
                    .orders
                    .get(&key.id)
                    .map_or(0, |o| o.order.filled);
                (f, f == support::ORDER_LOTS)
            }
            Action::Cancel { key } => {
                let f = core
                    .engine
                    .state()
                    .orders
                    .get(&key.id)
                    .map_or(0, |o| o.order.filled);
                (f, true)
            }
            _ => return "other".into(),
        };
        core.receipt(*id, order_filled, terminal);
        return format!("receipt {id} filled {order_filled} terminal {terminal}");
    }
    // Nothing from the venue for a while: the decision's review falls due.
    core.now += 150 * MS;
    "idle".into()
}

#[test]
fn random_legal_order_sequences_stay_inside_the_catalog_and_keep_deciding() {
    let release = support::build(support::program(&support::config())).unwrap();
    let mut failures = Vec::new();
    let mut visited = std::collections::BTreeSet::new();
    for seed in 1..=16u64 {
        let mut core = Core::new(release.clone());
        let mut walk = Walk(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut trade = 1_000;
        let mut log = Vec::new();
        for _ in 0..40 {
            let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                venue_step(&mut core, &mut walk, &mut trade)
            }));
            let step = match step {
                Ok(s) => s,
                Err(_) => {
                    failures.push(format!("seed {seed}: venue step panicked after {log:?}"));
                    break;
                }
            };
            log.push(step);
            if core.signature_in_catalog() && core.live() {
                visited.insert(core.mode_name());
            }
            if !core.signature_in_catalog() {
                failures.push(format!(
                    "seed {seed}: signature outside catalog after {log:?}"
                ));
                break;
            }
            if !core.live() {
                failures.push(format!("seed {seed}: model not live after {log:?}"));
                break;
            }
            // Health is not refreshed while a command is in flight (kernel
            // rule), so the harness decides only between commands.
            if core
                .unresolved()
                .iter()
                .any(|(_, i)| i.status == mm_core::engine::CommandStatus::Attempted)
            {
                continue;
            }
            let decided = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| core.decide()));
            match decided {
                Ok(choice) => log.push(format!("decide {choice:?}")),
                Err(_) => {
                    let review = core
                        .engine
                        .state()
                        .last_continuous
                        .as_ref()
                        .map(|l| (l.decision.time, l.decision.next_review));
                    failures.push(format!(
                        "seed {seed}: decide panicked after {log:?}; last (time, next_review) {review:?}"
                    ));
                    break;
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    eprintln!("visited execution modes: {visited:?}");
    // The walk reaches fills before an acknowledgement, fills racing a
    // cancel and the inventory ceiling, not only the scripted life cycle.
    assert!(visited.len() >= 8, "{visited:?}");
}
