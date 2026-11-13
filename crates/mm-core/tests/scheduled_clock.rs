//! A scheduled batch law fed with jittered receive times. Synthetic model
//! and timestamps (not a recording); not verified against a live venue.
use mm_core::{
    engine::{Config, Engine, Event},
    joint::{
        belief_qvi::{Propagation, ScheduledLaw},
        compile::Program,
        control::Delivered,
        controller::fingerprint,
        qvi::State,
        qvi_runtime::mode_signature,
    },
};
use std::collections::BTreeMap;

fn config() -> Config {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    serde_json::from_value(fixture["core"].clone()).unwrap()
}
fn delivered(engine: &Engine, time: f64) -> Delivered {
    Delivered {
        time,
        bids: BTreeMap::new(),
        asks: BTreeMap::new(),
        reference: 100.,
        inventory: 0,
        cash: engine.state().ledger.cash_product_atoms as f64
            / 10_f64.powi(i32::from(engine.state().config.contract.money_decimals)),
        remaining: BTreeMap::new(),
        acknowledged: Default::default(),
        cumulative_fills: BTreeMap::new(),
        order_generations: BTreeMap::new(),
        terminal_orders: Default::default(),
        market_source_time: time,
    }
}
fn ns(seconds: f64) -> u64 {
    (seconds * 1e9).round() as u64
}

/// The example model with its observation turned into a 100 ms batch law
/// (two labels) that tolerates `jitter` seconds of receive jitter.
fn program(engine: &Engine, jitter: f64) -> Program {
    let mut p: Program =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    p.identity = engine.state().config.contract.identity.clone();
    p.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    let flow = &mut p.modes[0].flows[0];
    let mark = flow.observations.remove(0);
    let mut empty = mark.clone();
    empty.label = "empty_batch".into();
    for row in &mut empty.wealth {
        for w in row {
            w.intercept = 0.;
        }
    }
    flow.scheduled = Some(ScheduledLaw {
        interval: 0.1,
        receipt_jitter_seconds: jitter,
        observations: vec![mark, empty],
    });
    p.numerical.end = 10.0;
    p.numerical.time_step = 0.1;
    p.numerical.maximum_steps = 1_000;
    p.maximum_review_seconds = 0.1;
    p.expires_ns = u64::MAX;
    p
}

fn engine(dir: &std::path::Path, jitter: f64) -> Engine {
    let mut engine = Engine::create(&dir.join("wal"), config(), 1 << 22).unwrap();
    let artifact = program(&engine, jitter).compile().unwrap().artifact;
    let model_hash = fingerprint(&artifact.model).unwrap();
    engine.install_continuous(artifact, vec![]).unwrap();
    let start = delivered(&engine, 1.0);
    engine
        .apply(Event::ObservedPrior {
            initial: Box::new(State {
                mode: 0,
                coordinates: vec![0.5],
            }),
            received: Box::new(start),
            model_hash,
            evidence_hash: "b".repeat(64),
            now_ns: ns(1.0),
        })
        .unwrap();
    engine
}
fn evidence(engine: &mut Engine, time: f64, label: Option<&str>) -> mm_core::Result<()> {
    let received = delivered(engine, time);
    engine
        .apply(Event::ContinuousEvidence {
            flow_id: "keep".into(),
            label: label.map(str::to_owned),
            received,
            options: Propagation {
                maximum_step: 0.01,
                maximum_steps: 100,
                tolerance: 1e-6,
            },
            now_ns: None,
            log_likelihood: None,
        })
        .map(|_| ())
}

#[test]
fn jittered_receipts_and_side_evidence_do_not_trip_the_batch_clock() {
    let dir = tempfile::tempdir().unwrap();
    // The tolerance applies to the gap between consecutive receipts: 4 ms of
    // jitter per receipt moves a gap by up to 8 ms.
    let mut engine = engine(dir.path(), 0.01);
    // Receive-time jitter of up to 4 ms around a 100 ms exchange cadence,
    // with deterministic side evidence (no label) between batches.
    let jitter = [0.003, -0.002, 0.004, -0.004, 0.0, 0.001, -0.003, 0.002];
    let mut last = 1.0;
    for i in 1..=40 {
        let time = 1.0 + 0.1 * i as f64 + jitter[i % jitter.len()];
        evidence(&mut engine, (last + time) / 2.0, None).unwrap();
        let label = if i % 3 == 0 {
            "empty_batch"
        } else {
            "public_batch"
        };
        evidence(&mut engine, time, Some(label)).unwrap_or_else(|e| panic!("batch {i}: {e}"));
        last = time;
    }
    let posterior = engine.state().continuous_state.as_ref().unwrap();
    assert!(posterior.coordinates[0] > 0.0 && posterior.coordinates[0] < 1.0);
}

#[test]
fn a_missed_batch_or_jitter_beyond_the_declared_tolerance_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = engine(dir.path(), 0.01);
    evidence(&mut engine, 1.1, Some("public_batch")).unwrap();
    // 20 ms late: outside the 10 ms tolerance.
    let late = evidence(&mut engine, 1.22, Some("public_batch")).unwrap_err();
    assert!(late.contains("scheduled"), "{late}");
    // A whole batch missed.
    let missed = evidence(&mut engine, 1.3, Some("public_batch")).unwrap_err();
    assert!(missed.contains("scheduled"), "{missed}");
}

/// Independent review check (not by the batch-clock author): the same
/// jittered scheduled sequence with side evidence, scored offline through
/// `observed_training::score`, gives the kernel's per-batch log-likelihoods
/// and final posterior. Synthetic model and timestamps.
#[test]
fn offline_scoring_of_a_jittered_scheduled_sequence_equals_the_kernel() {
    use mm_core::joint::observed_training::{Received, Sequence, score};
    let dir = tempfile::tempdir().unwrap();
    let mut engine = engine(dir.path(), 0.01);
    let model = engine.state().continuous.as_ref().unwrap().model.clone();
    let jitter = [0.004, -0.003, 0.0, 0.002, -0.004, 0.001];
    let mut last = 1.0;
    let mut online = Vec::new();
    let mut received = Vec::new();
    let mut record = |engine: &mut Engine, time: f64, label: Option<&str>| {
        evidence(engine, time, label).unwrap_or_else(|e| panic!("{time}: {e}"));
        online.push(
            engine
                .state()
                .continuous_likelihood
                .as_ref()
                .unwrap()
                .log_likelihood,
        );
        received.push(Received {
            end: time,
            flow: "keep".into(),
            label: label.map(str::to_owned),
            features: vec![],
        });
    };
    for i in 1..=24 {
        let time = 1.0 + 0.1 * i as f64 + jitter[i % jitter.len()];
        if i % 2 == 0 {
            record(&mut engine, (last + time) / 2.0, None);
        }
        let label = if i % 4 == 0 {
            "empty_batch"
        } else {
            "public_batch"
        };
        record(&mut engine, time, Some(label));
        last = time;
    }
    let labels: Vec<bool> = received.iter().map(|r| r.label.is_some()).collect();
    let sequence = Sequence {
        initial: State {
            mode: 0,
            coordinates: vec![0.5],
        },
        start: 1.0,
        received,
        observation: vec![],
        initial_features: vec![],
    };
    let offline = score(
        &model,
        &[sequence],
        &Propagation {
            maximum_step: 0.01,
            maximum_steps: 100,
            tolerance: 1e-6,
        },
        1_000,
    )
    .unwrap();
    assert_eq!(offline.per_interval.len(), online.len());
    for (i, (a, b)) in offline.per_interval.iter().zip(&online).enumerate() {
        assert!(
            (a - b).abs() <= 1e-12,
            "record {i}: offline {a}, online {b}"
        );
    }
    // Side evidence carries no batch step on either side.
    for (labelled, l) in labels.iter().zip(&online) {
        assert_eq!(*l == 0.0, !labelled);
    }
    assert_eq!(
        offline.final_states[0].coordinates,
        engine
            .state()
            .continuous_state
            .as_ref()
            .unwrap()
            .coordinates
    );
}

/// Independent review test: a declared receipt jitter must stay below half
/// the batch interval (a wider tolerance could not tell a missed batch from
/// a late one), and must be a finite nonnegative number.
#[test]
fn a_jitter_tolerance_of_half_the_interval_or_more_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::create(&dir.path().join("wal"), config(), 1 << 22).unwrap();
    assert!(program(&engine, 0.049).compile().is_ok());
    for jitter in [0.05, 0.08, -0.001, f64::NAN] {
        assert!(program(&engine, jitter).compile().is_err(), "{jitter}");
    }
}
