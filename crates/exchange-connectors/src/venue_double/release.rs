//! A synthetic model release that posts (test builds only).
//!
//! The checked-in releases only keep flow; this one adds, as in
//! `mm-core/tests/safe_exit.rs`, a path-risk axis and one intervention whose
//! plan is a single post-only order, with a synthetic reward so the
//! controller selects it. Its identity, contract and mode signature are
//! those of the service's binding. It is not a calibrated model and no
//! decision it makes means anything about a market: it only lets the
//! service send a quote through its real admission path. Not verified
//! against the live venue.
use crate::observation_bridge::{ModelRelease, SupportDomain};
use mm_core::{
    engine::Config,
    joint::{
        belief_qvi::{Affine, InterventionSpec, Reset, RiskBudget},
        compile::Program,
        control::{Action, Command, Plan},
        controller::fingerprint,
        market::OrderKey,
        qvi::State,
        qvi_runtime::{Feature, mode_signature},
    },
};
use std::collections::BTreeMap;

/// Adds one path-risk axis to every affine map of the checked-in example.
fn widen(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match k.as_str() {
                    "coefficients" => x.as_array_mut().unwrap().push(serde_json::json!(0.0)),
                    "scale" => x.as_array_mut().unwrap().push(serde_json::json!(1.0)),
                    "shift" => x.as_array_mut().unwrap().push(serde_json::json!(0.0)),
                    _ => widen(x),
                }
            }
            for k in ["drift", "variance"] {
                if let Some(a) = m.get_mut(k).and_then(|a| a.as_array_mut()) {
                    a.push(
                        serde_json::json!({"intercept":0,"coefficients":[0.0,0.0],"nonlinear":[]}),
                    );
                }
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(widen),
        _ => {}
    }
}
fn zero() -> Affine {
    Affine {
        intercept: 0.,
        coefficients: vec![0., 0.],
        nonlinear: vec![],
    }
}

/// A test-only error budget: every term declared as `money`, with a
/// description that says so. Not an estimate of anything.
pub(crate) fn test_only_error_budget(money: f64) -> mm_core::joint::qvi::ErrorBudget {
    let term = || {
        Some(mm_core::joint::qvi::ErrorTerm {
            money,
            source: mm_core::joint::qvi::ErrorSource::Declared {
                evidence_sha256: fingerprint(&"test-only synthetic error budget").unwrap(),
                description: "test-only: declared for a synthetic venue-double release".into(),
            },
        })
    };
    mm_core::joint::qvi::ErrorBudget {
        interpolation: term(),
        time_discretization: term(),
        state_truncation: term(),
        action_restriction: term(),
        belief_compression: term(),
        statistical: term(),
        structural: term(),
        event_tail: term(),
        online_step: term(),
    }
}

/// Batch signatures of the double's frames. Market and account batches
/// carry the example's one observation label; health, request counters
/// and deadman facts are deterministic side evidence.
const MARKET_BATCHES: &[&str] = &[
    "book_snapshot",
    "book_delta",
    "ticker",
    "trade",
    "mark",
    "reference",
    "mark+reference",
    "receipt",
    "fill",
    "fill+receipt",
    "cash",
    "cash+fill+receipt",
];
const SIDE_EVIDENCE: &[&str] = &["", "health"];

/// A release for the core `config` whose one intervention posts `lots` at
/// `price` ticks on `side` (order 1, generation 1).
pub(crate) fn posting(config: &Config, side: i8, price: i64, lots: i64) -> ModelRelease {
    let dir = tempfile::tempdir().unwrap();
    let engine =
        mm_core::engine::Engine::create(&dir.path().join("wal"), config.clone(), 1 << 20).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../examples/observed-local-model.json"
    ))
    .unwrap();
    widen(&mut json);
    json["dimension"] = serde_json::json!(2);
    json["domain"]["axes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!([0.0, 1.0]));
    json["domain"]["maximum_nodes"] = serde_json::json!(100);
    // The value function covers the first 60 s of the run's kernel clock
    // (the example covers 50 ms); the CFL bound shortens the steps.
    json["numerical"]["end"] = serde_json::json!(60.0);
    json["numerical"]["time_step"] = serde_json::json!(0.1);
    json["numerical"]["maximum_steps"] = serde_json::json!(2_000);
    // Valid for the whole run (the example expires after one second).
    json["expires_ns"] = serde_json::json!(1_000_000_000_000_000_000u64);
    let mut program: Program = serde_json::from_value(json).unwrap();
    program.identity = config.contract.identity.clone();
    program.contract = Some(config.contract.clone());
    program.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    program.binding.features = vec![Feature::RiskBudget { index: 0 }];
    let mut submitted = program.modes[0].clone();
    submitted.resource_rank = 0;
    // Observations in the submitted mode keep it (the example resets to 0).
    for flow in &mut submitted.flows {
        for observation in &mut flow.observations {
            observation.reset.mode = 1;
        }
    }
    program.modes.push(submitted);
    program.domain.modes = 2;
    // The mode the post resets to is the execution state right after the
    // post is prepared: order 1 placed-pending, command 1 prepared
    // (`qvi_runtime::mode_signature`). Any later execution state (attempt,
    // receipt, fill) has no released mode, so the model's next observation
    // after the attempt is unsupported: a model fault that halts new risk.
    let units = config.contract.units();
    program.binding.mode_signatures.push(
        fingerprint(&(
            0i64,
            vec![(
                1u64,
                1u64,
                price * units.tick,
                lots * units.lot,
                0i64,
                false,
                mm_core::orders::Pending::Place,
                false,
            )],
            vec![(1u64, mm_core::engine::CommandStatus::Prepared)],
        ))
        .unwrap(),
    );
    program.risk_budgets = vec![RiskBudget {
        axis: 1,
        terminal_loss: vec![vec![zero(), zero()], vec![zero(), zero()]],
        minimum: 0.,
        maximum: 1.,
    }];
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
                    side,
                    price,
                    lots,
                },
            }],
        },
        reset: Reset {
            mode: 1,
            scale: vec![1., 1.],
            shift: vec![0., 0.],
            couplings: vec![],
        },
        // Synthetic reward so the controller selects the post.
        wealth: Affine {
            intercept: 100.,
            coefficients: vec![0., 0.],
            nonlinear: vec![],
        },
    });
    let mut artifact = program.compile().unwrap().artifact;
    // Test-only declared error budget (tiny next to the synthetic reward).
    artifact.value.error = test_only_error_budget(1e-6);
    // The no-new-risk value the gate compares posts with, same budget.
    if let Some(restricted) = artifact.restricted_value.as_mut() {
        restricted.error = test_only_error_budget(1e-6);
    }
    // The gated value for these budgets (as the release solves it).
    artifact.gated_value = artifact.solve_gated(&program.numerical).unwrap();
    // Û gets the same test-only budget of its own (unknown, no new risk).
    if let Some(gated) = artifact.gated_value.as_mut() {
        gated.value.error = test_only_error_budget(1e-6);
    }
    let release = ModelRelease {
        schema_version: 1,
        artifact_hash: fingerprint(&artifact).unwrap(),
        artifact,
        initial: State {
            mode: 0,
            coordinates: vec![0.5, 1.],
        },
        prior_evidence_hash: "b".repeat(64),
        risk_resources: vec![1.],
        // Bounded synthetic support (an unbounded one is refused).
        support: SupportDomain {
            maximum_spread_ticks: 1_000_000,
            maximum_order_lots: 1_000,
            maximum_inventory_lots: 1_000,
            maximum_reference: 1 << 40,
            maximum_official_mark: 1 << 40,
            minimum_official_mark: config.contract.limits.min_price.max(1),
            ..SupportDomain::default()
        },
        batch_labels: MARKET_BATCHES
            .iter()
            .map(|s| ((*s).to_owned(), Some("public_batch".to_owned())))
            .chain(SIDE_EVIDENCE.iter().map(|s| ((*s).to_owned(), None)))
            .collect::<BTreeMap<_, _>>(),
        initial_flow: "keep".into(),
        maximum_market_age_ns: 3_000_000_000,
        recovery: None,
        observation_schema: None,
    };
    release.validate().unwrap();
    release
}
