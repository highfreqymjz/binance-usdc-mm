//! Quantized batch content reaches the posterior (audit A5). Synthetic
//! model, documentation-shaped Binance messages and made-up quantities: it
//! shows the information path, not a calibrated law, and is not verified
//! against a live venue.
use exchange_connectors::{
    execution::Binding,
    mm_core::contracts::{ModelRelease, ReleaseBuild, SupportDomain},
    session::Session,
};
use mm_core::{
    engine::{Config, Engine},
    joint::{compile::Program, qvi::State as InformationState, qvi_runtime::mode_signature},
    observation::Schema,
};
use std::collections::BTreeMap;

fn test_only_errors() -> serde_json::Value {
    let bound = || {
        serde_json::json!({
            "money": 1e-6,
            "evidence_sha256": "e".repeat(64),
            "description": "test-only: synthetic release",
        })
    };
    serde_json::json!({
        "maximum_nodes": 10_000,
        "action_restriction": bound(),
        "belief_compression": bound(),
        "statistical": bound(),
        "structural": bound(),
        "event_tail": bound(),
    })
}

/// Trades of 1 lot fall in bin 0, of 2 or more in bin 1.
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

/// The example model with two trade labels: a small trade is equally likely
/// in both hidden states, a large one nine times likelier in state 1.
fn setup(schema: Option<Schema>) -> (tempfile::TempDir, Engine, Session, ModelRelease) {
    let example: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let binding: Binding = serde_json::from_value(example["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(example["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::create(&dir.path().join("wal"), config, 1 << 20).unwrap();
    let session = Session::new(binding, &engine).unwrap();
    let mut program: Program =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    program.identity = engine.state().config.contract.identity.clone();
    program.contract = Some(engine.state().config.contract.clone());
    program.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    let observations = &mut program.modes[0].flows[0].observations;
    for (label, rate) in [("trade_small", 1.0), ("trade_large", 9.0)] {
        let mut mark = observations[0].clone();
        mark.label = label.into();
        mark.kernel[0][0].intercept = 1.0;
        mark.kernel[1][1].intercept = rate;
        observations.push(mark);
    }
    let mut labels = BTreeMap::from([
        (
            "mark+reference".to_string(),
            Some("public_batch".to_string()),
        ),
        ("book_snapshot".into(), Some("public_batch".into())),
    ]);
    if schema.is_some() {
        labels.insert("trade|tb=at:v0".into(), Some("trade_small".into()));
        labels.insert("trade|tb=at:v1".into(), Some("trade_large".into()));
    } else {
        labels.insert("trade".into(), Some("trade_small".into()));
    }
    let release = ReleaseBuild {
        program,
        initial: InformationState {
            mode: 0,
            coordinates: vec![0.5],
        },
        prior_evidence_hash: "a".repeat(64),
        risk_resources: vec![],
        support: SupportDomain {
            maximum_spread_ticks: 1_000_000,
            maximum_order_lots: 1_000,
            maximum_inventory_lots: 1_000,
            maximum_reference: 100_000_000,
            maximum_official_mark: 100_000_000,
            minimum_official_mark: 5,
            ..SupportDomain::default()
        },
        batch_labels: labels,
        initial_flow: "keep".into(),
        maximum_market_age_ns: 100_000_000,
        recovery: None,
        errors: serde_json::from_value(test_only_errors()).unwrap(),
        observation_schema: schema.unwrap_or_else(|| {
            serde_json::from_str(r#"{"version":"test-event-kind"}"#).unwrap()
        }),
    }
    .build()
    .unwrap();
    (dir, engine, session, release)
}

fn trade(quantity: &str) -> Vec<u8> {
    format!(
        r#"{{"e":"aggTrade","E":5005,"s":"BTCUSDC","a":7,"p":"101.0","q":"{quantity}","f":1,"l":1,"T":5005,"m":false}}"#
    )
    .into_bytes()
}

/// Posterior probability of hidden state 0 after one trade of `quantity`.
fn posterior_after(schema: Option<Schema>, quantity: &str) -> f64 {
    let (_dir, mut engine, mut session, release) = setup(schema);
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
    session
        .public_at(&mut engine, &trade(quantity), 30, 30)
        .unwrap();
    assert!(
        engine.state().model_fault.is_none(),
        "{:?}",
        engine.state().model_fault
    );
    let record = engine.state().continuous_likelihood.clone().unwrap();
    assert_eq!(record.time, 30e-9);
    engine
        .state()
        .continuous_state
        .as_ref()
        .unwrap()
        .coordinates[0]
}

#[test]
fn batches_of_the_same_types_but_different_volume_move_the_posterior_differently() {
    let small = posterior_after(Some(schema()), "0.001");
    let large = posterior_after(Some(schema()), "0.005");
    assert!(
        large < small - 0.1,
        "small trade posterior {small}, large trade posterior {large}"
    );
    // Without a schema the label is the fact type alone: the volume cannot
    // reach the posterior.
    let coarse_small = posterior_after(None, "0.001");
    let coarse_large = posterior_after(None, "0.005");
    assert_eq!(coarse_small, coarse_large);
}

#[test]
fn an_unlisted_quantized_signature_is_refused_not_relabelled() {
    let (_dir, mut engine, mut session, release) = setup(Some(schema()));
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
    // A sell print below the bid ("thru") is not in the released schema.
    let through = br#"{"e":"aggTrade","E":5005,"s":"BTCUSDC","a":7,"p":"98.5","q":"0.001","f":1,"l":1,"T":5005,"m":true}"#;
    session.public_at(&mut engine, through, 30, 30).unwrap();
    let fault = engine.state().model_fault.clone().unwrap();
    assert!(fault.contains("observation schema"), "{fault}");
}
