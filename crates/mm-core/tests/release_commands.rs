//! A release that can send a command must name its execution modes through
//! the parametric catalog. The legacy mode signature hashes every order ever
//! placed (identity, generation, absolute price), so after the first fill the
//! state leaves the released modes and the model halts.
use mm_core::{
    contracts::{ReleaseBuild, SupportDomain},
    engine::{Config, Engine},
    joint::{
        belief_qvi::{Affine, InterventionSpec, Reset},
        compile::Program,
        control::{Action, Command, Plan},
        market::OrderKey,
        qvi::State,
        qvi_runtime::mode_signature,
    },
};
use std::collections::BTreeMap;

fn bound() -> serde_json::Value {
    serde_json::json!({
        "money": 1e-6,
        "evidence_sha256": "e".repeat(64),
        "description": "test-only: synthetic release",
    })
}

#[test]
fn a_release_that_can_post_without_the_execution_catalog_is_refused() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::create(&dir.path().join("wal"), config, 1 << 20).unwrap();
    let mut program: Program =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    program.identity = engine.state().config.contract.identity.clone();
    program.contract = Some(engine.state().config.contract.clone());
    program.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    let mut submitted = program.modes[0].clone();
    submitted.resource_rank = 0;
    program.modes.push(submitted);
    program.domain.modes = 2;
    program.binding.mode_signatures.push("c".repeat(64));
    let zero = Affine {
        intercept: 0.,
        coefficients: vec![0.],
        nonlinear: vec![],
    };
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
                    price: 198,
                    lots: 1,
                },
            }],
        },
        reset: Reset {
            mode: 1,
            scale: vec![1.],
            shift: vec![0.],
            couplings: vec![],
        },
        wealth: zero,
    });
    let refused = ReleaseBuild {
        program,
        initial: State {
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
        batch_labels: BTreeMap::from([("mark+reference".into(), Some("public_batch".into()))]),
        initial_flow: "keep".into(),
        maximum_market_age_ns: 100_000_000,
        recovery: None,
        observation_schema: serde_json::from_str(r#"{"version":"test-event-kind"}"#).unwrap(),
        errors: serde_json::from_value(serde_json::json!({
            "maximum_nodes": 10_000,
            "action_restriction": bound(),
            "belief_compression": bound(),
            "statistical": bound(),
            "structural": bound(),
            "event_tail": bound(),
        }))
        .unwrap(),
    }
    .build()
    .unwrap_err();
    assert!(refused.contains("execution catalog"), "{refused}");
}
