//! The online decision adds risk only when the paired advantage over the
//! released baseline action exceeds its error bound. Synthetic example model;
//! the rewards are chosen to exercise the gate, not calibrated to a market.
use mm_core::joint::{
    belief_qvi::{Affine, InterventionSpec, Reset},
    compile::Program,
    control::{Action, Command, Plan},
    market::OrderKey,
    qvi::{Choice, ErrorBudget, ErrorSource, ErrorTerm, Gate, State},
    qvi_runtime::Artifact,
};

/// The example model plus one posting intervention with `reward`.
fn program(reward: f64) -> Program {
    let mut program: Program =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    let mut submitted = program.modes[0].clone();
    submitted.resource_rank = 0;
    program.modes.push(submitted);
    program.domain.modes = 2;
    program.binding.mode_signatures.push("c".repeat(64));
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
                    price: 99,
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
        wealth: Affine {
            intercept: reward,
            coefficients: vec![0.],
            nonlinear: vec![],
        },
    });
    program
}
/// Synthetic numeric values for exercising local Bellman gate arithmetic.
/// These are deliberately not production certificates.
fn errors(interpolation: f64, rest: f64) -> ErrorBudget {
    let positive = |money: f64| money.max(1e-12);
    let empirical = |money: f64| {
        Some(ErrorTerm {
            money: positive(money),
            claim: mm_core::joint::qvi::ErrorClaim::Empirical,
            source: ErrorSource::EmpiricalRebuild {
                evidence_sha256: "e".repeat(64),
                description: "test-only synthetic sensitivity".into(),
            },
        })
    };
    ErrorBudget {
        interpolation: Some(ErrorTerm {
            money: positive(interpolation),
            claim: mm_core::joint::qvi::ErrorClaim::Empirical,
            source: ErrorSource::GridRefinement {
                nodes: 2,
                refined_nodes: 3,
                compared_points: 1,
                observed_change: positive(interpolation),
                factor: 1.0,
            },
        }),
        time_discretization: Some(ErrorTerm {
            money: positive(rest),
            claim: mm_core::joint::qvi::ErrorClaim::Empirical,
            source: ErrorSource::TimeStepHalving {
                time_step: 0.1,
                cfl: 0.5,
                compared_points: 1,
                observed_change: positive(rest),
                factor: 1.0,
            },
        }),
        state_truncation: Some(ErrorTerm {
            money: positive(rest),
            claim: mm_core::joint::qvi::ErrorClaim::Empirical,
            source: ErrorSource::TruncationExtension {
                extended_axes: vec![0],
                compared_points: 1,
                observed_change: positive(rest),
                factor: 1.0,
                exit: None,
            },
        }),
        action_restriction: empirical(rest),
        belief_compression: empirical(rest),
        statistical: empirical(rest),
        structural: empirical(rest),
        event_tail: empirical(rest),
        online_step: Some(ErrorTerm {
            money: positive(rest),
            claim: mm_core::joint::qvi::ErrorClaim::Empirical,
            source: ErrorSource::OnlineStepHalving {
                maximum_review_seconds: 0.01,
                compared_points: 1,
                observed_change: positive(rest),
                factor: 1.0,
            },
        }),
    }
}
fn artifact(reward: f64, error: Option<ErrorBudget>) -> Artifact {
    let program = program(reward);
    let mut artifact = program.compile().unwrap().artifact;
    if let Some(error) = error {
        artifact.value.error = error.clone();
        // The no-new-risk value gets the same test-only budget.
        artifact.restricted_value.as_mut().unwrap().error = error.clone();
        // The gated value is solved for these budgets (as the release does)
        // and gets the same test-only budget of its own.
        artifact.gated_value = artifact.solve_gated(&program.numerical).unwrap();
        if let Some(gated) = artifact.gated_value.as_mut() {
            gated.value.error = error;
        }
    }
    artifact
}
fn decide(artifact: &Artifact) -> mm_core::joint::qvi::Decision {
    let posts = |id: &str| Ok(id == "post");
    let diagnostic_total = |budget: &ErrorBudget| {
        budget
            .terms()
            .into_iter()
            .map(|(_, term)| term.as_ref().map(|term| term.money))
            .collect::<Option<Vec<_>>>()
            .map(|terms| terms.into_iter().sum::<f64>())
    };
    let value_bound = diagnostic_total(&artifact.value.error);
    let restricted = artifact
        .restricted_value
        .as_ref()
        .and_then(|value| diagnostic_total(&value.error).map(|bound| (value, bound)));
    let mut test_gated_value = artifact.value.clone();
    test_gated_value.error = artifact.value.error.clone();
    let gate = Gate {
        baseline: &artifact.baseline_action,
        value_bound,
        restricted,
        // Test-only continuation: this deliberately bypasses the production
        // Release gate, which would require a Proven error budget.
        gated: Some(&test_gated_value),
        increases_risk: &posts,
    };
    artifact
        .value
        .decide(
            &artifact.model,
            0.,
            &State {
                mode: 0,
                coordinates: vec![0.5],
            },
            0.01,
            &gate,
        )
        .unwrap()
}

#[test]
fn a_small_advantage_under_a_large_interpolation_error_keeps() {
    // 5 USDC interpolation error, 0.01 USDC synthetic reward.
    let artifact = artifact(0.01, Some(errors(5.0, 1e-9)));
    let decision = decide(&artifact);
    assert!(matches!(&decision.choice, Choice::Wait(id) if id == "keep"));
    // The same post is chosen once the bound is small: the error decided.
    let tight = self::artifact(0.01, Some(errors(1e-12, 1e-12)));
    let decision = decide(&tight);
    assert!(
        matches!(&decision.choice, Choice::Intervene(id) if id == "post"),
        "{decision:?}"
    );
}

#[test]
fn an_advantage_well_above_the_error_posts_and_reports_it() {
    let artifact = artifact(100.0, Some(errors(1e-6, 1e-6)));
    let decision = decide(&artifact);
    assert!(
        matches!(&decision.choice, Choice::Intervene(id) if id == "post"),
        "{decision:?}"
    );
    let advantage = decision.advantage.unwrap();
    let epsilon = decision.epsilon_a.unwrap();
    // The advantage is over the no-new-risk value (never posting), so it is
    // of the order of the reward, not of one review step.
    assert!(advantage > epsilon, "{advantage} vs {epsilon}");
    assert!(advantage > 50.0, "{advantage}");
    // Nine terms of 1e-6 in each of the two budgets (value and restricted).
    assert!((epsilon - 2.0 * 9e-6).abs() < 1e-12, "{epsilon}");
}

#[test]
fn unknown_errors_never_add_risk() {
    let artifact = artifact(100.0, None);
    assert!(artifact.has_unknown_value_error());
    let decision = decide(&artifact);
    assert!(matches!(&decision.choice, Choice::Wait(id) if id == "keep"));
    assert_eq!(decision.epsilon_a, None);
}

#[test]
fn a_tie_with_the_baseline_keeps() {
    // A second flow identical to keep, listed before it: both have exactly
    // the same value; the baseline must win the tie.
    let mut program = program(0.0);
    for mode in &mut program.modes {
        let mut twin = mode.flows[0].clone();
        twin.id = "twin".into();
        mode.flows.insert(0, twin);
    }
    let artifact = program.compile().unwrap().artifact;
    let never = |_: &str| Ok(false);
    let decision = artifact
        .value
        .decide(
            &artifact.model,
            0.,
            &State {
                mode: 1,
                coordinates: vec![0.5],
            },
            0.01,
            &Gate {
                baseline: "keep",
                value_bound: None,
                restricted: None,
                gated: None,
                increases_risk: &never,
            },
        )
        .unwrap();
    assert!(
        matches!(&decision.choice, Choice::Wait(id) if id == "keep"),
        "{:?}",
        decision.choice
    );
}

#[test]
fn the_baseline_action_is_declared_by_the_release_and_must_exist() {
    let artifact = artifact(1.0, None);
    assert_eq!(artifact.baseline_action, "keep");
    let mut absent = program(1.0);
    absent.baseline_action = "Keep".into();
    assert!(absent.compile().is_err());
}

#[test]
fn a_scheduled_batch_longer_than_the_review_bound_is_refused_at_build() {
    use mm_core::joint::belief_qvi::ScheduledLaw;
    let mut program = program(1.0);
    for mode in &mut program.modes {
        let flow = &mut mode.flows[0];
        let observations = std::mem::take(&mut flow.observations);
        flow.scheduled = Some(ScheduledLaw {
            interval: 0.02,
            receipt_jitter_seconds: 0.001,
            observations,
        });
    }
    program.maximum_review_seconds = 0.01;
    let refused = program.compile().unwrap_err();
    assert!(refused.contains("review"), "{refused}");
}

/// The gated value Û carries its own error budget (fourth solver round,
/// item 2); while any of its terms is unknown no new risk is admitted, as
/// for the value and the restricted value.
#[test]
fn a_gated_value_with_empirical_budget_admits_no_new_risk() {
    let artifact = artifact(100.0, Some(errors(1e-6, 1e-6)));
    let posts = |id: &str| Ok(id == "post");
    let gate = artifact.gate(&posts);
    assert!(gate.value_bound.is_none());
    assert!(gate.restricted.is_none());
    assert!(gate.gated.is_none());
    let decision = artifact
        .value
        .decide(
            &artifact.model,
            0.,
            &State {
                mode: 0,
                coordinates: vec![0.5],
            },
            0.01,
            &gate,
        )
        .unwrap();
    assert!(
        matches!(&decision.choice, Choice::Wait(id) if id == "keep"),
        "{decision:?}"
    );
    assert!(artifact.validate().is_ok());
}

#[test]
fn empirical_or_unknown_release_errors_cannot_authorize_production_risk() {
    let artifact = artifact(100.0, Some(errors(1e-9, 1e-9)));
    let posts = |id: &str| Ok(id == "post");
    let gate = artifact.gate(&posts);
    assert!(gate.value_bound.is_none());
    assert!(gate.restricted.is_none());
    assert!(gate.gated.is_none());
}

#[test]
fn a_proven_truncation_zero_cannot_be_reused_as_a_statistical_proof() {
    let mut budget = errors(1e-9, 1e-9);
    budget.statistical = Some(ErrorTerm {
        money: 0.0,
        claim: mm_core::joint::qvi::ErrorClaim::Proven,
        source: ErrorSource::TruncationExtension {
            extended_axes: vec![],
            compared_points: 0,
            observed_change: 0.0,
            factor: 1.0,
            exit: None,
        },
    });
    let refused = budget.validate().unwrap_err();
    assert!(refused.contains("statistical"), "{refused}");
}

/// Fourth solver round, item 4: whether an axis's mesh ends are an
/// artificial truncation follows from its feature type (price-like and
/// Hawkes memory axes), and a release cannot declare it otherwise.
#[test]
fn the_truncation_class_of_an_axis_follows_its_feature_type() {
    use mm_core::joint::qvi_runtime::Feature;
    for feature in [
        Feature::Reference,
        Feature::MarkPrice,
        Feature::BestBid,
        Feature::BestAsk,
        Feature::SlotPrice { side: 1, index: 0 },
        Feature::OrderPrice { order_id: 1 },
        Feature::ObservedMemory {
            channel: 0,
            basis: 0,
        },
    ] {
        assert!(feature.truncated(), "{feature:?}");
    }
    for feature in [
        Feature::Inventory,
        Feature::SlotUnfilledLots { side: 1, index: 0 },
        Feature::OrderUnfilledLots { order_id: 1 },
        Feature::RemainingRequests,
        Feature::RiskBudget { index: 0 },
        Feature::Cash,
        Feature::Time,
        Feature::MarketAge,
        Feature::MarkReceiptAge,
        Feature::IntentAge { command_id: 1 },
    ] {
        assert!(!feature.truncated(), "{feature:?}");
    }
    let mut artifact = artifact(1.0, None);
    artifact.validate().unwrap();
    let last = artifact.model.dimension - 1;
    artifact.model.truncated_axes = if artifact.model.truncated_axes.is_empty() {
        vec![last]
    } else {
        vec![]
    };
    let refused = artifact.validate().unwrap_err();
    assert!(refused.contains("truncated"), "{refused}");
}

#[test]
fn a_tie_with_a_later_twin_also_keeps() {
    let mut program = program(0.0);
    for mode in &mut program.modes {
        let mut twin = mode.flows[0].clone();
        twin.id = "twin".into();
        mode.flows.push(twin);
    }
    let artifact = program.compile().unwrap().artifact;
    let never = |_: &str| Ok(false);
    let decision = artifact
        .value
        .decide(
            &artifact.model,
            0.,
            &State {
                mode: 1,
                coordinates: vec![0.5],
            },
            0.01,
            &Gate {
                baseline: "keep",
                value_bound: None,
                restricted: None,
                gated: None,
                increases_risk: &never,
            },
        )
        .unwrap();
    assert!(
        matches!(&decision.choice, Choice::Wait(id) if id == "keep"),
        "{:?}",
        decision.choice
    );
}

#[test]
fn an_advantage_exactly_at_the_bound_keeps() {
    let probe = artifact(100.0, Some(errors(1e-9, 1e-9)));
    let advantage = decide(&probe).advantage.unwrap();
    // Budget total = advantage / 2 exactly, so epsilon = advantage.
    let at_bound = artifact(100.0, Some(errors(advantage / 2.0, 0.0)));
    let decision = decide(&at_bound);
    assert!((decision.epsilon_a.unwrap() - advantage).abs() < 1e-10);
    assert!(
        matches!(&decision.choice, Choice::Wait(id) if id == "keep"),
        "{decision:?}"
    );
    // Just below the bound, the same post passes.
    let below = artifact(100.0, Some(errors(advantage / 2.0 * (1.0 - 1e-9), 0.0)));
    assert!(matches!(&decide(&below).choice, Choice::Intervene(id) if id == "post"));
}
