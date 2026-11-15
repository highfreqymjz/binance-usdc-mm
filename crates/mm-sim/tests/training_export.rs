//! The training exporter replays a recording to the same labels, clock and
//! feature values the live session hands the model (audit A2). Synthetic
//! model, documentation-shaped Binance messages and made-up quantities;
//! not verified against a live venue.
use exchange_connectors::{
    execution::Binding,
    observation_bridge::{ReleaseBuild, SupportDomain},
    session::Session,
};
use mm_core::{
    engine::{Config, Engine},
    joint::{
        compile::Program,
        observed_training::score,
        qvi::State as InformationState,
        qvi_runtime::{Feature, FeatureObservation, mode_signature},
    },
    observation::Schema,
};
use mm_sim::training_export::{Exporter, Spec, replay_l2};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn service() -> (Binding, Config) {
    let example: Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    (
        serde_json::from_value(example["binding"].clone()).unwrap(),
        serde_json::from_value(example["core"].clone()).unwrap(),
    )
}
fn schema() -> Schema {
    Schema {
        version: "test-trade-volume-v1".into(),
        trade_lots: vec![2],
        fill_lots: vec![],
        queue_lots: vec![],
        imbalance: vec![],
        external_deviation_ticks: None,
    }
}
fn labels() -> BTreeMap<String, Option<String>> {
    BTreeMap::from([
        (
            "mark+reference".to_string(),
            Some("public_batch".to_string()),
        ),
        ("book_snapshot".into(), Some("public_batch".into())),
        ("ticker".into(), Some("public_batch".into())),
        ("trade|tb=at:v0".into(), Some("trade_small".into())),
        ("trade|tb=at:v1".into(), Some("trade_large".into())),
    ])
}
fn support() -> SupportDomain {
    SupportDomain {
        maximum_spread_ticks: 1_000_000,
        maximum_order_lots: 1_000,
        maximum_inventory_lots: 1_000,
        // 400 ticks of 0.5: inside the reference value axis.
        maximum_reference: 2_000,
        maximum_official_mark: 100_000_000,
        minimum_official_mark: 5,
        ..SupportDomain::default()
    }
}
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
/// The example model with the reference price (in ticks) as a
/// conditioned feature and the two trade labels.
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
    mark["reset"]["scale"]
        .as_array_mut()
        .unwrap()
        .push(json!(1.0));
    mark["reset"]["shift"]
        .as_array_mut()
        .unwrap()
        .push(json!(0.0));
    let base = mark.clone();
    for (label, rate) in [("trade_small", 1.0), ("trade_large", 9.0)] {
        let mut m = base.clone();
        m["label"] = json!(label);
        m["kernel"][1][1]["intercept"] = json!(rate);
        flow["observations"].as_array_mut().unwrap().push(m);
    }
    p["domain"]["axes"] = json!([[0.0, 0.5, 1.0], [0.0, 200.0, 400.0]]);
    p["domain"]["maximum_nodes"] = json!(100);
    p["binding"]["features"] = json!(["Reference"]);
    p["binding"]["observation"] = json!(["Conditioned"]);
    p["expires_ns"] = json!(u64::MAX);
    p["numerical"]["end"] = json!(10.0);
    p["numerical"]["time_step"] = json!(0.1);
    p["numerical"]["maximum_steps"] = json!(100_000);
    let mut p: Program = serde_json::from_value(p).unwrap();
    p.identity = engine.state().config.contract.identity.clone();
    p.contract = Some(engine.state().config.contract.clone());
    p.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    p
}
fn test_only_errors() -> Value {
    let bound = || json!({"money": 1e-6, "evidence_sha256": "e".repeat(64), "description": "test-only: synthetic release"});
    json!({"maximum_nodes": 10_000, "action_restriction": bound(), "belief_compression": bound(),
        "statistical": bound(), "structural": bound(), "event_tail": bound()})
}
fn initial() -> InformationState {
    InformationState {
        mode: 0,
        coordinates: vec![0.5, 0.0],
    }
}
/// (receive_ns, raw) of a short public recording, 10 ms apart.
fn recording() -> Vec<(u64, String)> {
    let trade = |q: &str, a: u64| {
        format!(
            r#"{{"e":"aggTrade","E":5005,"s":"BTCUSDC","a":{a},"p":"101.0","q":"{q}","f":1,"l":1,"T":5005,"m":false}}"#
        )
    };
    let mark = |p: &str, i: &str| {
        format!(
            r#"{{"e":"markPriceUpdate","s":"BTCUSDC","p":"{p}","i":"{i}","r":"0","T":1000,"E":100}}"#
        )
    };
    vec![
        (
            10_000_000,
            r#"{"lastUpdateId":10,"bids":[["99.0","1.000"]],"asks":[["101.0","1.000"]]}"#.into(),
        ),
        (20_000_000, mark("100.5", "100.4")),
        (30_000_000, trade("0.001", 1)),
        (40_000_000, trade("0.005", 2)),
        (50_000_000, mark("100.0", "101.5")),
        (
            60_000_000,
            r#"{"u":11,"s":"BTCUSDC","b":"99.0","B":"1.000","a":"101.0","A":"2.000"}"#.into(),
        ),
        (70_000_000, trade("0.003", 3)),
    ]
}

#[test]
fn exported_labels_clock_and_features_match_the_live_session() {
    let (binding, config) = service();
    let dir = tempfile::tempdir().unwrap();
    // Online: the live Session observation path with an explicitly test-only release.
    let mut engine = Engine::create(&dir.path().join("wal"), config.clone(), 1 << 22).unwrap();
    let mut session = Session::new(binding.clone(), &engine).unwrap();
    let release = ReleaseBuild {
        program: program(&engine),
        initial: initial(),
        prior_evidence_hash: "a".repeat(64),
        calibration_evidence: None,
        risk_resources: vec![],
        support: support(),
        batch_labels: labels(),
        initial_flow: "keep".into(),
        maximum_market_age_ns: 100_000_000,
        recovery: None,
        errors: serde_json::from_value(test_only_errors()).unwrap(),
        observation_schema: Some(schema()),
    }
    .build()
    .unwrap();
    let model = release.artifact.model.clone();
    session
        .configure_model_for_test(&mut engine, release)
        .unwrap();
    let mut prior = None;
    let mut online = Vec::new();
    for (receive_ns, raw) in recording() {
        session
            .public_at(&mut engine, raw.as_bytes(), receive_ns, receive_ns)
            .unwrap();
        assert!(
            engine.state().model_fault.is_none(),
            "{:?}",
            engine.state().model_fault
        );
        let state = engine.state();
        if prior.is_none() && state.continuous_state.is_some() {
            prior = state.continuous_time;
            continue;
        }
        if let Some(r) = &state.continuous_likelihood
            && online
                .last()
                .is_none_or(|(t, ..): &(f64, _, _, _)| *t != r.time)
        {
            online.push((
                r.time,
                r.label.clone(),
                r.log_likelihood,
                state.continuous_state.as_ref().unwrap().coordinates[1],
            ));
        }
    }
    assert_eq!(online.len(), 5, "{online:?}");

    // Offline: the exporter on the same recording, as record_l2.py lines.
    let spec = Spec {
        features: vec![Feature::Reference],
        observation: vec![FeatureObservation::Conditioned],
        initial: initial(),
        initial_flow: "keep".into(),
        support: support(),
        maximum_market_age_ns: 100_000_000,
        schema: Some(schema()),
        batch_labels: Some(labels()),
    };
    let mut exporter = Exporter::new(binding, config, spec, &dir.path().join("export")).unwrap();
    let lines: String = recording()
        .into_iter()
        .map(|(m, raw)| format!("{{\"c\":1,\"w\":{m},\"m\":{m},\"r\":{raw}}}\n"))
        .collect();
    replay_l2(&mut exporter, lines.as_bytes(), "BTCUSDC", None).unwrap();
    let dataset = exporter.finish("l2_recording", "BTCUSDC", vec![]).unwrap();
    assert_eq!(dataset.sequences.len(), 1, "{:?}", dataset.breaks);
    let sequence = &dataset.sequences[0];
    assert_eq!(Some(sequence.start), prior);
    assert_eq!(sequence.received.len(), online.len());
    for (r, (time, label, _, reference)) in sequence.received.iter().zip(&online) {
        assert_eq!(r.end, *time);
        assert_eq!(&r.label, label);
        assert_eq!(r.flow, "keep");
        assert_eq!(r.features, vec![Some(*reference)]);
    }
    // And the exported sequence scores the live per-batch log-likelihoods.
    let propagation = support().propagation();
    let scored = score(&model, &dataset.sequences, &propagation, 1000).unwrap();
    for (a, (_, _, b, _)) in scored.per_interval.iter().zip(&online) {
        assert!((a - b).abs() <= 1e-12, "offline {a}, online {b}");
    }
    // 1 lot in bin 0; 5 and 3 lots in bin 1.
    assert_eq!(dataset.signatures.get("trade|tb=at:v0"), Some(&1));
    assert_eq!(dataset.signatures.get("trade|tb=at:v1"), Some(&2));
}

#[test]
fn a_signature_the_release_does_not_list_ends_the_sequence() {
    let (binding, config) = service();
    let dir = tempfile::tempdir().unwrap();
    let mut map = labels();
    map.remove("ticker");
    let spec = Spec {
        features: vec![Feature::Reference],
        observation: vec![FeatureObservation::Conditioned],
        initial: initial(),
        initial_flow: "keep".into(),
        support: support(),
        maximum_market_age_ns: 100_000_000,
        schema: Some(schema()),
        batch_labels: Some(map),
    };
    let mut exporter = Exporter::new(binding, config, spec, &dir.path().join("export")).unwrap();
    for (m, raw) in recording() {
        exporter.public(raw.as_bytes(), m).unwrap();
    }
    let dataset = exporter.finish("l2_recording", "BTCUSDC", vec![]).unwrap();
    assert_eq!(
        dataset
            .breaks
            .get("received batch outside released observation schema"),
        Some(&1)
    );
    // Before the ticker: a prior and 3 records. The last trade starts a new
    // prior that receives no record, and an empty sequence is dropped.
    assert_eq!(dataset.sequences.len(), 1);
    assert_eq!(dataset.sequences[0].received.len(), 3);
}

#[test]
fn an_evidence_wal_replays_like_its_recording_and_private_runs_are_refused() {
    let (binding, config) = service();
    let dir = tempfile::tempdir().unwrap();
    let record = |kind: &str, receive_ns: u64, raw: Option<String>| {
        json!({"Input": exchange_connectors::stream::Record {
            venue: binding.venue,
            environment: binding.environment,
            symbol: "BTCUSDC".into(),
            connection: 1,
            receive_ns,
            kind: kind.into(),
            payload: Value::Null,
            raw,
        }})
    };
    let wal = dir.path().join("evidence.wal");
    let mut journal = mm_core::journal::Journal::create(&wal, 1 << 20).unwrap();
    journal
        .append(&json!({"Initialize": {"binding_hash": "0"}}))
        .unwrap();
    for (m, raw) in recording() {
        journal.append(&record("public", m, Some(raw))).unwrap();
    }
    drop(journal);
    let spec = || Spec {
        features: vec![Feature::Reference],
        observation: vec![FeatureObservation::Conditioned],
        initial: initial(),
        initial_flow: "keep".into(),
        support: support(),
        maximum_market_age_ns: 100_000_000,
        schema: Some(schema()),
        batch_labels: Some(labels()),
    };
    let mut exporter = Exporter::new(
        binding.clone(),
        config.clone(),
        spec(),
        &dir.path().join("a"),
    )
    .unwrap();
    let inputs =
        mm_sim::training_export::replay_evidence_wal(&mut exporter, &wal, 1 << 20, None).unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].sha256.len(), 64);
    let from_wal = exporter.finish("evidence_wal", "BTCUSDC", inputs).unwrap();
    let mut exporter = Exporter::new(
        binding.clone(),
        config.clone(),
        spec(),
        &dir.path().join("b"),
    )
    .unwrap();
    for (m, raw) in recording() {
        exporter.public(raw.as_bytes(), m).unwrap();
    }
    let direct = exporter.finish("l2_recording", "BTCUSDC", vec![]).unwrap();
    assert_eq!(
        serde_json::to_value(&from_wal.sequences).unwrap(),
        serde_json::to_value(&direct.sequences).unwrap()
    );

    let private = dir.path().join("private.wal");
    let mut journal = mm_core::journal::Journal::create(&private, 1 << 20).unwrap();
    journal
        .append(&record("private", 10, Some("{}".into())))
        .unwrap();
    drop(journal);
    let mut exporter = Exporter::new(binding, config, spec(), &dir.path().join("c")).unwrap();
    let refused =
        mm_sim::training_export::replay_evidence_wal(&mut exporter, &private, 1 << 20, None)
            .unwrap_err();
    assert!(refused.contains("private"), "{refused}");
}

fn template(engine: &Engine) -> ReleaseBuild {
    ReleaseBuild {
        program: program(engine),
        initial: initial(),
        prior_evidence_hash: "0".repeat(64),
        calibration_evidence: None,
        risk_resources: vec![],
        support: support(),
        batch_labels: labels(),
        initial_flow: "keep".into(),
        maximum_market_age_ns: 100_000_000,
        recovery: None,
        errors: serde_json::from_value(test_only_errors()).unwrap(),
        observation_schema: Some(schema()),
    }
}
fn exported(dir: &std::path::Path) -> Vec<u8> {
    let (binding, config) = service();
    let spec = Spec {
        features: vec![Feature::Reference],
        observation: vec![FeatureObservation::Conditioned],
        initial: initial(),
        initial_flow: "keep".into(),
        support: support(),
        maximum_market_age_ns: 100_000_000,
        schema: Some(schema()),
        batch_labels: Some(labels()),
    };
    let mut exporter = Exporter::new(binding, config, spec, &dir.join("export")).unwrap();
    for (m, raw) in recording() {
        exporter.public(raw.as_bytes(), m).unwrap();
    }
    serde_json::to_vec(&exporter.finish("l2_recording", "BTCUSDC", vec![]).unwrap()).unwrap()
}

#[test]
fn a_calibrated_release_binds_its_dataset_and_builds_without_hand_copied_numbers() {
    use mm_core::joint::{
        numeric::FitOptions,
        observed_training::{Constraint, RateField, Transition},
    };
    use mm_sim::release_calibration::{ObservedPlan, Plan, calibrate};
    let dir = tempfile::tempdir().unwrap();
    let bytes = exported(dir.path());
    let (_, config) = service();
    let engine = Engine::create(&dir.path().join("wal"), config, 1 << 22).unwrap();
    let mut plan = Plan {
        template: template(&engine),
        holdout_fraction: 0.4,
        diffusion: vec![mm_sim::release_calibration::DiffusionTarget {
            feature: 0,
            apply_to: vec![],
        }],
        mean_reverting: vec![],
        hawkes: None,
        latency: vec![mm_sim::release_calibration::LatencyPlan {
            name: "send_ack".into(),
            prior: mm_core::joint::latency::Hazard {
                knots: vec![0.0],
                log_rates: vec![0.0],
                coefficients: vec![],
            },
            samples: vec![],
            ridge: 0.0,
            options: FitOptions {
                iterations: 10,
                initial_step: 0.5,
                parameter_tolerance: 1e-3,
                objective_tolerance: 0.0,
            },
        }],
        observed: Some(ObservedPlan {
            parameters: vec![RateField {
                constraint: Constraint::Nonnegative,
                mode: 0,
                flow: "keep".into(),
                transition: Transition::Received {
                    label: "trade_large".into(),
                    source: 1,
                    destination: 1,
                },
                coefficient: None,
            }],
            options: FitOptions {
                iterations: 50,
                initial_step: 0.5,
                parameter_tolerance: 1e-2,
                objective_tolerance: 0.0,
            },
            ridge: 0.0,
            maximum_intervals: 1000,
        }),
    };
    let refused = calibrate(&plan, &bytes).unwrap_err();
    assert!(
        refused.contains("delay hazard send_ack: no data"),
        "{refused}"
    );
    let mut caller_supplied_latency = plan.clone();
    caller_supplied_latency.latency[0]
        .samples
        .push(mm_core::joint::latency::Sample {
            features: vec![],
            censor: mm_core::joint::latency::Censor::Exact(0.01),
            entry: 0.0,
            weight: 1.0,
        });
    let refused = calibrate(&caller_supplied_latency, &bytes).unwrap_err();
    assert!(refused.contains("embedded in the plan"), "{refused}");

    // This public-only capture cannot calibrate our own send/ACK lifecycle.
    // A plan which requests that fit is refused; omitting the unsupported fit
    // allows the other observed targets to be exercised in this test-only
    // pipeline fixture without implying that the execution latency is known.
    plan.latency.clear();
    let (build, report) = calibrate(&plan, &bytes).unwrap();
    let digest: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&bytes).into();
    let hash = mm_core::journal::hex(&digest);
    assert_eq!(build.prior_evidence_hash, hash);
    assert!(
        build
            .program
            .calibration_version
            .starts_with(&format!("fit-v5:dataset={}", &hash[..16])),
        "{}",
        build.program.calibration_version
    );
    assert!(
        report
            .caveats
            .iter()
            .any(|caveat| caveat.contains("no delay hazard was declared")),
        "{:?}",
        report.caveats
    );
    let observed = report.observed.as_ref().unwrap();
    assert_eq!(observed.status, "fitted");
    assert!(observed.holdout_log_likelihood.is_some());
    mm_sim::release_calibration::verify_calibration(&plan, &bytes, &build, &report).unwrap();
    let mut altered = build.clone();
    altered.prior_evidence_hash = "f".repeat(64);
    assert!(
        mm_sim::release_calibration::verify_calibration(&plan, &bytes, &altered, &report).is_err()
    );
    let release = build.build().unwrap();
    assert_eq!(release.prior_evidence_hash, hash);

    // A template with another observation contract is refused.
    let mut other = plan;
    other.template.batch_labels.remove("ticker");
    let refused = calibrate(&other, &bytes).unwrap_err();
    assert!(refused.contains("observation contract"), "{refused}");
}

#[test]
fn excitation_marks_come_from_the_recorded_quantities_of_each_label() {
    use mm_sim::{
        release_calibration::{HawkesChannelPlan, label_mark_quantities},
        training_export::Dataset,
    };
    let dir = tempfile::tempdir().unwrap();
    let dataset: Dataset = serde_json::from_slice(&exported(dir.path())).unwrap();
    let channels = [HawkesChannelPlan {
        kind: mm_core::joint::hawkes::EventKind::ConsumeAsk,
        aggressor_side: 1,
    }];
    let marks = label_mark_quantities(
        &dataset,
        &[
            ("trade_small".into(), 0),
            ("trade_large".into(), 0),
            ("public_batch".into(), 0),
        ],
        &channels,
        None,
    );
    // One 1-lot trade; trade_large mixes 5 and 3 lots, so a fixed label
    // quantity cannot stand in for event-wise mark updates.
    assert_eq!((marks[0].quantity, marks[0].records), (1, 1));
    assert_eq!(marks[1].status, "ambiguous_mark");
    assert_eq!(marks[1].quantity, 0);
    assert_eq!(marks[1].records, 2);
    assert_eq!(marks[2].status, "no_data");
    // Held-out records do not shape the mark: with the split before the
    // second large trade only the first one counts.
    let large: Vec<f64> = dataset
        .sequences
        .iter()
        .flat_map(|s| s.received.iter())
        .filter(|r| r.label.as_deref() == Some("trade_large"))
        .map(|r| r.end)
        .collect();
    assert_eq!(large.len(), 2);
    let marks = label_mark_quantities(
        &dataset,
        &[("trade_large".into(), 0)],
        &channels,
        Some(large[0]),
    );
    assert_eq!(marks[0].records, 1);
    assert!(marks[0].quantity == 5 || marks[0].quantity == 3);
}

/// `calibrate` fits the Hawkes law with the dataset's own timestamp
/// resolution and the plan's execution latency (they set the decay cap
/// 1 / max(resolution, latency)). The recording's receive times are
/// multiples of 10 ms, so the resolution is 0.01 s, not a nanosecond.
#[test]
fn the_hawkes_fit_takes_the_dataset_resolution_and_the_plan_latency() {
    use mm_core::joint::numeric::FitOptions;
    use mm_sim::{
        release_calibration::{
            HawkesChannelPlan, HawkesPlan, hawkes_request, timestamp_resolution,
        },
        training_export::Dataset,
    };
    let dir = tempfile::tempdir().unwrap();
    let dataset: Dataset = serde_json::from_slice(&exported(dir.path())).unwrap();
    let plan = HawkesPlan {
        memory: 0,
        channels: vec![HawkesChannelPlan {
            kind: mm_core::joint::hawkes::EventKind::ConsumeAsk,
            aggressor_side: 1,
        }],
        mark_edges: vec![1],
        cap_multiple: 4.0,
        options: FitOptions {
            iterations: 10,
            initial_step: 0.5,
            parameter_tolerance: 1e-3,
            objective_tolerance: 0.0,
        },
        execution_latency_seconds: 0.25,
    };
    let request = hawkes_request(&plan, &dataset, 0.4).unwrap();
    let times: Vec<f64> = dataset
        .sequences
        .iter()
        .flat_map(|s| std::iter::once(s.start).chain(s.received.iter().map(|r| r.end)))
        .collect();
    assert!(times.len() > 2);
    assert_eq!(
        request.time_resolution,
        timestamp_resolution(&times).unwrap()
    );
    assert_eq!(request.time_resolution, 0.01);
    assert_eq!(request.execution_latency, 0.25);
    assert_eq!(request.holdout_fraction, 0.4);
    assert_eq!(request.cap_multiple, 4.0);
    // Three buy-aggressor trades of the recording, each a ConsumeAsk event.
    let events: usize = request.windows.iter().map(|w| w.events.len()).sum();
    assert_eq!(events, 3);
}
