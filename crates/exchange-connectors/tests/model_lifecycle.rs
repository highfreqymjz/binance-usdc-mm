//! The released model keeps deciding through a whole order life cycle in
//! the session: post, acknowledgement, partial fill, complete fill, a new
//! post, its cancel. The release is synthetic (built through the release
//! path with the parametric execution catalog), the private evidence is
//! hand-made and no socket is opened: not verified against any venue.
#[path = "../../mm-core/tests/support/mod.rs"]
mod support;
use exchange_connectors::{execution::Binding, session::Session};
use mm_core::{
    engine::{AccountHealth, CommandStatus, Engine, Event, Receipt},
    input::{Fact, Frame},
    joint::qvi::Choice,
    ledger::Trade,
    request_budget::TimeRange,
};
use std::collections::BTreeMap;

const TIME: TimeRange = TimeRange {
    lower_ms: 0,
    upper_ms: 0,
};

fn setup(dir: &std::path::Path) -> (Engine, Session) {
    let example: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let mut binding: Binding = serde_json::from_value(example["binding"].clone()).unwrap();
    binding.contract.capabilities.post_only = true;
    binding.contract.capabilities.cancel = true;
    let config = support::config();
    let mut engine = Engine::create(&dir.join("wal"), config, 1 << 24).unwrap();
    let session = Session::new(binding, &engine).unwrap();
    engine
        .apply(Event::EvidenceFrame(Box::new(frame(&engine, 1, 0, vec![]))))
        .unwrap();
    engine
        .apply(Event::RequestCounters {
            time: TIME,
            counters: vec![mm_core::request_budget::CounterSnapshot {
                dimension: "account".into(),
                window_start_ms: 0,
                used: 0,
            }],
        })
        .unwrap();
    (engine, session)
}
fn frame(engine: &Engine, sequence: u64, at: u64, facts: Vec<Fact>) -> Frame {
    Frame {
        run_id: "test".into(),
        identity: engine.state().config.contract.identity.clone(),
        source: "private/test".into(),
        sequence,
        receive_ns: at,
        wall_time_ns: at,
        exchange_time_ns: None,
        evidence_hash: format!("{sequence:064x}"),
        facts,
        delivered: None,
        continuous: None,
    }
}
fn health(engine: &mut Engine, now: u64) {
    let until = now + 1_000_000_000;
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
fn reconcile(engine: &mut Engine, now: u64) {
    engine
        .apply(Event::Reconciliation(Box::new(
            mm_core::recovery::Snapshot {
                identity: engine.state().config.contract.identity.clone(),
                started_ns: now,
                completed_ns: now,
                private_watermarks: BTreeMap::from([("private/test".into(), 1)]),
                complete_orders: true,
                complete_fills: true,
                complete_cash: true,
                position: 0,
                equivalent_cash: engine.state().ledger.cash_product_atoms,
                equivalent_cash_tolerance: 0,
                money_decimals: engine.state().config.contract.money_decimals,
                orders: vec![],
                evidence_hash: "c".repeat(64),
            },
        )))
        .unwrap();
    health(engine, now);
}
fn assert_live(engine: &Engine) {
    assert!(
        engine.state().model_fault.is_none(),
        "{:?}",
        engine.state().model_fault
    );
    assert!(
        !engine
            .state()
            .halted
            .contains("model_observation_unsupported")
    );
}
fn choice(engine: &Engine) -> Choice {
    engine
        .state()
        .last_continuous
        .as_ref()
        .unwrap()
        .decision
        .choice
        .clone()
}
fn mode_name(engine: &Engine) -> String {
    let modes = support::catalog().modes(1).unwrap();
    modes[engine.state().continuous_state.as_ref().unwrap().mode]
        .name
        .clone()
}

struct Run {
    engine: Engine,
    session: Session,
    sequence: u64,
    now: u64,
}
impl Run {
    fn advance(&mut self) -> u64 {
        self.now += 1_000_000;
        self.now
    }
    fn private(&mut self, facts: Vec<Fact>) {
        self.sequence += 1;
        let now = self.advance();
        let frame = frame(&self.engine, self.sequence, now, facts);
        self.session
            .canonical(&mut self.engine, frame, now)
            .unwrap();
        assert_live(&self.engine);
    }
    /// Account evidence again (receipts and fills drop it), then a model
    /// tick: the model filters and, when due, decides.
    fn decide(&mut self) -> Choice {
        let now = self.advance();
        health(&mut self.engine, now);
        let decisions = self
            .engine
            .state()
            .last_continuous
            .as_ref()
            .map(|p| p.now_ns);
        let now = self.advance();
        self.session.tick_model(&mut self.engine, now).unwrap();
        assert_live(&self.engine);
        let last = self.engine.state().last_continuous.as_ref().unwrap();
        assert_ne!(Some(last.now_ns), decisions, "the model decided again");
        choice(&self.engine)
    }
    fn send(&mut self, command_id: u64) {
        let now = self.advance();
        self.engine.take_command(command_id, now, TIME).unwrap();
    }
    fn receipt(&mut self, command_id: u64, filled: i64, terminal: bool) {
        self.private(vec![Fact::Receipt(Receipt {
            command_id,
            accepted: true,
            total: 2,
            filled,
            terminal,
            evidence: format!("venue-{command_id}"),
        })]);
    }
    fn fill(&mut self, order_id: u64, id: u64) {
        self.private(vec![Fact::Fill {
            order_id,
            trade: Trade {
                symbol: "BTCUSDC".into(),
                id,
                side: 1,
                quantity: 1,
                price: 990,
                fee: Some(0),
                fee_residual: 0,
            },
        }]);
    }
}

#[test]
fn the_model_decides_through_post_ack_fills_repost_and_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut session) = setup(dir.path());
    let release = support::build(support::program(&support::config())).unwrap();
    session
        .configure_model_for_test(&mut engine, release)
        .unwrap();
    session
        .public_at(
            &mut engine,
            br#"{"lastUpdateId":10,"bids":[["99.0","1.000"]],"asks":[["101.0","1.000"]]}"#,
            1,
            10,
        )
        .unwrap();
    session
        .public_at(
            &mut engine,
            br#"{"e":"markPriceUpdate","s":"BTCUSDC","p":"100.5","i":"100.4","r":"0","T":1000,"E":100}"#,
            2,
            20,
        )
        .unwrap();
    reconcile(&mut engine, 20);
    session.transport_at(&mut engine, true, 20, 20).unwrap();
    session.refresh_health(&mut engine, 20).unwrap();
    engine
        .apply(Event::DeadmanRequested { now_ns: 20 })
        .unwrap();
    engine
        .apply(Event::DeadmanConfirmed {
            now_ns: 20,
            generation: 1,
            countdown_ms: 10_000,
        })
        .unwrap();
    assert_live(&engine);
    assert_eq!(mode_name(&engine), "inv0|bid:empty");
    let mut run = Run {
        engine,
        session,
        sequence: 1,
        now: 20,
    };
    // Post two lots at the bid.
    assert_eq!(run.decide(), Choice::Intervene("post".into()));
    assert_eq!(
        run.engine.state().commands[&1].status,
        CommandStatus::Prepared
    );
    assert_eq!(mode_name(&run.engine), "inv0|bid:0/2-place-prepared");
    run.send(1);
    run.receipt(1, 0, false);
    assert_eq!(mode_name(&run.engine), "inv0|bid:0/2-resting");
    assert_eq!(run.decide(), Choice::Wait("keep".into()));
    // Partial, then complete fill.
    run.fill(1, 1);
    assert_eq!(mode_name(&run.engine), "inv1|bid:1/2-resting");
    assert_eq!(run.decide(), Choice::Wait("keep".into()));
    run.fill(1, 2);
    assert_eq!(mode_name(&run.engine), "inv2|bid:empty");
    assert_eq!(run.engine.state().ledger.position, 2);
    // A new post at the then current bid, acknowledged, then cancelled.
    assert_eq!(run.decide(), Choice::Intervene("post".into()));
    let post = *run.engine.state().commands.keys().next_back().unwrap();
    run.send(post);
    run.receipt(post, 0, false);
    assert_eq!(mode_name(&run.engine), "inv2|bid:0/2-resting");
    assert_eq!(run.decide(), Choice::Intervene("cancel".into()));
    let cancel = *run.engine.state().commands.keys().next_back().unwrap();
    assert_eq!(mode_name(&run.engine), "inv2|bid:0/2-cancel-prepared");
    run.send(cancel);
    run.receipt(cancel, 0, true);
    assert_eq!(mode_name(&run.engine), "inv2|bid:empty");
    // Still deciding after the whole cycle.
    run.decide();
}
