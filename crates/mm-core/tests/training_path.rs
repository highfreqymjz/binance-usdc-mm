//! Training and inference read the same information (audit B3): offline
//! scoring of a sequence conditions on the received features exactly as the
//! live kernel does, so its per-batch log-likelihoods equal the kernel's.
//! Synthetic model and made-up reference prices; not verified against a
//! live venue.
use mm_core::{
    engine::{Config, Engine, Event},
    joint::{
        belief_qvi::Propagation,
        compile::Program,
        control::Delivered,
        controller::fingerprint,
        observed_training::{Received, Sequence, score},
        qvi::State,
        qvi_runtime::mode_signature,
    },
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn config() -> Config {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    serde_json::from_value(fixture["core"].clone()).unwrap()
}
fn delivered(engine: &Engine, time: f64, reference: f64) -> Delivered {
    Delivered {
        time,
        bids: BTreeMap::new(),
        asks: BTreeMap::new(),
        reference,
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
/// Appends a zero coefficient to every affine field.
fn widen(v: &mut Value) {
    match v {
        Value::Object(map) => {
            if let Some(Value::Array(c)) = map.get_mut("coefficients") {
                c.push(json!(0.0));
            }
            for (_, x) in map.iter_mut() {
                widen(x);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(widen),
        _ => {}
    }
}
/// The example model with one bound feature, the reference price
/// (conditioned on receipt): hidden state 1 emits batches at a rate that
/// grows with the reference, so the likelihood of a batch depends on the
/// reference received before it.
fn program(engine: &Engine) -> Program {
    let mut p: Value =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    widen(&mut p);
    p["dimension"] = json!(2);
    let zero = json!({"intercept": 0.0, "coefficients": [0.0, 0.0], "nonlinear": []});
    let flow = &mut p["modes"][0]["flows"][0];
    flow["drift"].as_array_mut().unwrap().push(zero.clone());
    flow["variance"].as_array_mut().unwrap().push(zero);
    let mark = &mut flow["observations"][0];
    mark["kernel"][1][1]["coefficients"][1] = json!(0.05);
    mark["reset"]["scale"]
        .as_array_mut()
        .unwrap()
        .push(json!(1.0));
    mark["reset"]["shift"]
        .as_array_mut()
        .unwrap()
        .push(json!(0.0));
    p["domain"]["axes"] = json!([[0.0, 0.5, 1.0], [80.0, 100.0, 120.0]]);
    p["domain"]["maximum_nodes"] = json!(100);
    p["binding"]["features"] = json!(["Reference"]);
    p["binding"]["observation"] = json!(["Conditioned"]);
    p["expires_ns"] = json!(u64::MAX);
    p["numerical"]["end"] = json!(10.0);
    p["numerical"]["time_step"] = json!(0.1);
    p["numerical"]["maximum_steps"] = json!(1000);
    let mut p: Program = serde_json::from_value(p).unwrap();
    p.identity = engine.state().config.contract.identity.clone();
    p.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    p
}
fn options() -> Propagation {
    Propagation {
        maximum_step: 0.01,
        maximum_steps: 1000,
        tolerance: 1e-9,
    }
}

#[test]
fn conditioned_feature_diffusion_is_rejected_without_an_observed_path_likelihood() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::create(&dir.path().join("wal"), config(), 1 << 22).unwrap();
    let mut program = program(&engine);
    program.modes[0].flows[0].variance[1].intercept = 0.25;
    let artifact = program.compile().unwrap().artifact;
    let error = artifact.validate().unwrap_err();
    assert!(
        error.contains("conditioned feature axis 0 has stochastic dynamics"),
        "{error}"
    );
}

#[test]
fn offline_per_batch_log_likelihood_equals_the_live_kernel() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("wal"), config(), 1 << 22).unwrap();
    let artifact = program(&engine).compile().unwrap().artifact;
    let model = artifact.model.clone();
    let rules = artifact.observation_rules();
    let model_hash = fingerprint(&artifact.model).unwrap();
    engine.install_continuous(artifact, vec![]).unwrap();
    // Released prior before conditioning; the reference coordinate is a
    // placeholder the first receipt overwrites.
    let template = State {
        mode: 0,
        coordinates: vec![0.5, 0.0],
    };
    let start = delivered(&engine, 1.0, 100.0);
    let artifact = engine.state().continuous.clone().unwrap();
    let initial_features = artifact.observed_features(engine.state(), &start).unwrap();
    let prior = artifact
        .condition(engine.state(), &template, &start)
        .unwrap();
    engine
        .apply(Event::ObservedPrior {
            initial: Box::new(prior),
            received: Box::new(start),
            model_hash,
            evidence_hash: "b".repeat(64),
            now_ns: ns(1.0),
        })
        .unwrap();
    let batches = [
        (1.2, 112.0, Some("public_batch")),
        (1.5, 90.0, None),
        (1.6, 85.0, Some("public_batch")),
        (2.0, 118.0, Some("public_batch")),
        (2.1, 95.0, None),
    ];
    let mut online = Vec::new();
    let mut received = Vec::new();
    for (time, reference, label) in batches {
        let d = delivered(&engine, time, reference);
        engine
            .apply(Event::ContinuousEvidence {
                flow_id: "keep".into(),
                label: label.map(str::to_owned),
                received: d.clone(),
                options: options(),
                now_ns: None,
                log_likelihood: None,
            })
            .unwrap();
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
            features: artifact.observed_features(engine.state(), &d).unwrap(),
        });
    }
    let sequence = Sequence {
        initial: template,
        start: 1.0,
        received,
        observation: rules,
        initial_features,
    };
    let offline = score(&model, std::slice::from_ref(&sequence), &options(), 100).unwrap();
    assert_eq!(offline.per_interval.len(), online.len());
    for (i, (a, b)) in offline.per_interval.iter().zip(&online).enumerate() {
        assert!((a - b).abs() <= 1e-12, "batch {i}: offline {a}, online {b}");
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
    // The legacy path (no features) scores a different likelihood: the
    // reference never reaches it.
    let mut legacy = sequence;
    legacy.initial_features.clear();
    legacy.observation.clear();
    legacy.initial.coordinates[1] = 100.0;
    for r in &mut legacy.received {
        r.features.clear();
    }
    let legacy = score(&model, &[legacy], &options(), 100).unwrap();
    assert!(
        (legacy.log_likelihood - offline.log_likelihood).abs() > 1e-6,
        "legacy {} vs conditioned {}",
        legacy.log_likelihood,
        offline.log_likelihood
    );
}

#[test]
fn a_program_fit_improves_the_held_out_likelihood_over_its_template() {
    use mm_core::joint::{
        fitting::{FITTED, ProgramFitRequest, fit_program},
        numeric::FitOptions,
        observed_training::{Constraint, RateField, Transition},
    };
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::create(&dir.path().join("wal"), config(), 1 << 22).unwrap();
    let mut program: Program =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    program.identity = engine.state().config.contract.identity.clone();
    // Events every 0.1 s: rate 10, far from the template's 1 and 3.
    let received = (1..=200)
        .map(|i| Received {
            end: i as f64 * 0.1,
            flow: "keep".into(),
            label: Some("public_batch".into()),
            features: vec![],
        })
        .collect();
    let data = vec![Sequence {
        initial: State {
            mode: 0,
            coordinates: vec![0.5],
        },
        start: 0.0,
        received,
        observation: vec![],
        initial_features: vec![],
    }];
    let field = |source, destination| RateField {
        constraint: Constraint::Nonnegative,
        mode: 0,
        flow: "keep".into(),
        transition: Transition::Received {
            label: "public_batch".into(),
            source,
            destination,
        },
        coefficient: None,
    };
    let fit = fit_program(&ProgramFitRequest {
        program,
        data,
        parameters: vec![field(0, 0), field(1, 1)],
        propagation: options(),
        maximum_intervals: 1000,
        options: FitOptions {
            iterations: 200,
            initial_step: 0.5,
            parameter_tolerance: 1e-3,
            objective_tolerance: 0.0,
        },
        ridge: 0.0,
        holdout_fraction: 0.25,
        split_time: None,
    })
    .unwrap();
    assert_eq!(fit.status, FITTED);
    assert_eq!((fit.train_records, fit.holdout_records), (150, 50));
    let (fitted, template) = (
        fit.holdout_log_likelihood.unwrap(),
        fit.holdout_template_log_likelihood.unwrap(),
    );
    assert!(
        fitted > template + 10.0,
        "fitted {fitted}, template {template}"
    );
    let labels = &fit.holdout_labels["public_batch"];
    assert_eq!(labels.observed, 50);
    assert!((labels.expected - 50.0).abs() < 1e-9);
}
