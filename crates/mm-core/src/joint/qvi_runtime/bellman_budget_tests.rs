//! Small analytic counterexamples on the real conditional CME/filter path.
use super::*;
use crate::joint::belief_qvi::{
    self as b,
    projection::{ProjectionMode, PropagationRoute},
    *,
};
use crate::joint::parametric::CatalogMode;
use std::sync::Arc;

#[test]
fn escaped_kernel_mass_changes_bellman_wealth_and_risk() -> Result<()> {
    let field = |intercept| Affine {
        intercept,
        coefficients: vec![0.0],
        nonlinear: vec![],
    };
    let z = Interval::point(0.0);
    let flow = |observations| FlowSpec {
        id: "hold".into(),
        scheduled: None,
        hidden_rates: vec![vec![field(0.0)]],
        hidden_wealth: vec![vec![field(0.0)]],
        drift: vec![field(0.0)],
        variance: vec![field(0.0)],
        factors: vec![],
        wealth_rate: vec![field(0.0)],
        observations,
    };
    let mode = |f| Mode {
        resource_rank: 0,
        flows: vec![f],
        interventions: vec![],
        terminal: vec![field(0.0)],
        resolved_boundary: None,
    };
    let model = Model {
        execution_hash: None,
        identity: crate::joint::controller::Identity {
            venue: "numerical-fixture".into(),
            account: "none".into(),
            instrument: "none".into(),
            settlement_currency: "atoms".into(),
            rules_version: 1,
            model_version: 1,
            mandate_version: 1,
        },
        feature_version: "test".into(),
        observation_version: "test".into(),
        calibration_version: "test".into(),
        hidden_states: 1,
        hypotheses: vec![],
        dimension: 1,
        modes: vec![
            mode(flow(vec![MarkedObservation {
                label: "latent".into(),
                kernel: vec![vec![field(0.125)]].into(),
                wealth: vec![vec![field(-4.0)]].into(),
                reset: Reset {
                    mode: 0,
                    scale: vec![1.0],
                    shift: vec![0.0],
                    couplings: vec![],
                },
            }])).into(),
            mode(flow(vec![])).into(),
        ],
        risk_budgets: vec![],
        truncated_axes: vec![],
    };
    let law = JointLaw {
        frontier: vec![],
        maximum_sweep_jump_error: 1e-6,
        intensity_scales: vec![],
            sweep_masses: vec![],
        sweep_marks: vec![],
        path_risk: None,
        lot_atoms: 1,
        request_headroom_axis: None,
        catalog: (0..2)
            .map(|i| CatalogMode {
                name: format!("flat-{i}"),
                signature: format!("flat-{i}"),
                inventory_lots: 0,
                sides: vec![],
                commands: vec![],
            })
            .collect(),
        other_events: Default::default(),
        interventions: Default::default(),
        schema: JOINT_LAW_SCHEMA,
        maximum_branches: 1,
        maximum_pending: 8,
        maximum_observations: 8,
        delivery: NotificationLaw {
            provenance: crate::joint::belief_qvi::LawProvenance::NotIdentified { reason: "analytical fixture".into() },
            physical_calibration_sha256: "b".repeat(64),
            private_echo_policy: PrivateEchoPolicy::Reject,
            private_sizes: vec![NotificationSize {
                quantity_atoms: None,
                weight: 1.0,
            }],
            hypotheses: vec![NotificationPhases {
                initial: vec![1.0],
                transitions: vec![vec![0.0]],
                public_rates: vec![0.0],
                private_rates: vec![0.0],
            }],
        },
        events: vec![PhysicalEventBinding {
            sweep: None,
            mode: 0,
            flow: "hold".into(),
            label: "latent".into(),
            public_label: None,
            completion: None,
            fill_legs: vec![],
            destination_slots: vec![],
            destination_commands: vec![],
            effect_guard: vec![],
            priority_guard: vec![],
            price_guard: vec![],
        }].into(),
        command_activations: Default::default(),
        local_execution: Default::default(),
        order_price_fields: vec![vec![], vec![]],
        command_price_fields: vec![vec![], vec![]],
        cache: Default::default(),
    };
    let propagation = Propagation {
        maximum_step: 0.125,
        maximum_steps: 128,
        tolerance: 1e-10,
    };
    let kernel = JointKernel {
        model: &model,
        law: &law,
        propagation: &propagation,
        maximum_review_seconds: 0.125,
        version_cache: None,
        observation: std::borrow::Cow::Owned(JointObservationMap {
                tick_axes: vec![],
            source_axes: vec![],
            clock_axes: vec![],
            direct_axes: vec![],
            order_relative_axes: vec![],
            quote_edges: vec![],
        }),
        mark_wealth: None,
    };
    let prior = model.joint_prior(
        &law,
        qvi::State {
            mode: 0,
            coordinates: vec![0.0],
        },
        ThetaMeasure::new(vec![1.0])?,
        None,
        0.0,
        JointExecutionInitial {
            order_keys: vec![],
            commands: vec![],
            command_effects: vec![],
            order_priority: vec![],
            next_priority: 0,
        },
    )?;
    let version = qvi::SparseInformationModel::version(&kernel)?;
    let mut transition = kernel.condition_canonical_received_with_projection(
        &prior,
        "hold",
        &JointObservation::NoMessage {
            receive_ns: 125_000_000,
            coverage_complete: true,
        },
        0,
        0,
        &[],
        ProjectionMode::Bounded(None),
        None,
        |_| Ok(()),
    )?;
    let anchor = crate::joint::controller::fingerprint(&transition.posterior)?;
    let error = &mut transition.operator_error;
    error
        .filtered_fsp
        .as_mut()
        .expect("actual conditional FSP")
        .continuation_anchor = Some(anchor.clone());
    let proof = error
        .conditioned_measure(&version, &anchor)?
        .expect("qualified conditioned measure");
    assert!(
        error
            .conditioned_measure(&version, "different endpoint")?
            .is_none()
    );
    assert!(error.conditioned_measure("different K", &anchor)?.is_none());
    let budget = proof.bellman_budget(&transition.posterior)?;
    let escape = 1.0 - (-0.125_f64 * 0.125).exp();
    assert!(budget.omitted_probability_upper >= escape && budget.omitted_probability_upper < 0.017);
    assert!(budget.posterior_tv_upper >= escape && budget.posterior_tv_upper < 0.017);
    let full_range = Interval {
        lower: -5.0,
        upper: 5.0,
    };
    let first = budget.transport_value(Interval::point(1.0), full_range)?;
    let second = budget.transport_value(Interval::point(0.5), full_range)?;
    assert!(first.lower < 1.0 && first.upper > 1.0 && first.lower > second.upper);
    let close = budget.transport_value(Interval::point(0.99), full_range)?;
    assert!(first.lower <= close.upper);
    let dense_packet = qvi::ConditionedBellmanBudget {
        evidence_unit: qvi::BellmanEvidenceUnit::DensityPerSecond,
        normalizer: Interval::point(4.0),
        ..budget
    };
    assert_eq!(
        dense_packet.transport_value(Interval::point(1.0), full_range)?,
        first
    );
    let invalid_mass = qvi::ConditionedBellmanBudget {
        evidence_unit: qvi::BellmanEvidenceUnit::ProbabilityMass,
        ..dense_packet
    };
    assert!(
        invalid_mass
            .transport_value(Interval::point(1.0), full_range)
            .is_err()
    );

    let retained_safe = proof.conditional_path_risk_bound(|_| Ok(Some(z)))?.unwrap();
    assert!(retained_safe.upper >= escape && retained_safe.upper < 0.017);
    assert!(proof.conditional_path_risk_bound(|_| Ok(None))?.is_none());
    assert!(
        proof
            .conditional_value_bound(None, |_| Ok(Some(z)))?
            .is_none()
    );
    let final_wealth = proof
        .conditional_value_bound(Some(Interval::point(-2.0)), |_| Ok(Some(z)))?
        .unwrap();
    let expected = -4.0 * 0.125 * 0.125 - 2.0 * escape;
    assert!(final_wealth.lower <= expected && expected <= final_wealth.upper);
    let mut missing_tail = proof.clone();
    missing_tail.omitted_abs_wealth = None;
    assert!(
        missing_tail
            .conditional_value_bound(Some(z), |_| Ok(Some(z)))?
            .is_none()
    );
    let mut unsupported = error.clone();
    unsupported.propagation_route = Some(PropagationRoute::RoundedGaussianFsp);
    assert!(
        unsupported
            .conditioned_measure(&version, &anchor)?
            .is_none()
    );
    // Exercise the actual live-root QVI entry, not an isolated arithmetic
    // fixture. The nominal window has only one physical branch of capacity;
    // the independently proved all-flat envelope covers the actual T/g.
    let options = qvi::SparseOptions {
        end: 0.25,
        maximum_states: 8,
        maximum_actions: 4,
        maximum_outcomes: 4,
        maximum_depth: 4,
    };
    let artifact = Arc::new(Artifact::new(ArtifactData {
        lineage: None,
            flat_continuation_v1: None,
            disposal_continuation_v1: None,
            paired_continuation_v1: None,
        time_origin_ns: 0,
        joint: JointRuntime {
            recipe: None,
            source_axes: vec![],
            price_atoms_per_tick: 1,
            law,
            propagation,
            options: options.clone(),
            mark_wealth: None,
            exit: Some(JointExitContract {
                dispose_until: options.end,
                rules: vec![],
                options: options.clone(),
                tail: None,
            }),
            rooted_window: RootedWindowContract {
                seconds: 0.125,
                options,
                seed: prior,
            },
        },
        execution: None,
        contract_hash: None,
        model,
        action_evidence_summaries: vec![],
        binding: Binding {
            features: vec![Feature::Inventory],
            mode_signatures: vec!["flat-0".into(), "flat-1".into()],
            observation: vec![FeatureObservation::Conditioned],
        },
        baseline_action: "hold".into(),
        adverse_selection_sha256: None,
        expires_ns: 250_000_000,
        maximum_review_seconds: 0.125,
        action_support: None,
    }));
    let now = 125_000_000;
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../../../../../examples/binance-shadow.json"))
            .map_err(|e| e.to_string())?;
    let mut core = EngineState::new(
        serde_json::from_value(config["core"].clone()).map_err(|e| e.to_string())?,
    )?;
    core.continuous = Some(artifact.clone());
    core.clock_ns = now;
    core.position_confirmed = true;
    core.halted.clear();
    core.health = Some(crate::engine::AccountHealth {
        observed_ns: now,
        valid_until_ns: artifact.expires_ns,
        mark_price: 1,
        equity: 10_000_000,
        free_margin: 10_000_000,
        position_equity: None,
        reconciled_position: 0,
        facts_version: 1,
        public_valid_until_ns: artifact.expires_ns,
        private_valid_until_ns: artifact.expires_ns,
        strategy_valid_until_ns: artifact.expires_ns,
        transport_valid_until_ns: artifact.expires_ns,
        book_epoch: 1,
        book_sequence: 1,
    });
    core.venue_sweep.open_algo_orders = Some(0);
    core.venue_sweep.algo_checked_ns = Some(now);
    core.continuous_likelihood = Some(crate::engine::LikelihoodRecord {
        time: transition.posterior.time,
        flow_id: "hold".into(),
        label: None,
        log_likelihood: transition.log_likelihood,
        batches: 1,
        cumulative: transition.log_likelihood,
        operator_error: transition.operator_error,
        support_projection: transition.support_projection,
    });
    let posterior = transition.posterior;
    let information = model_state_for_test(&posterior);
    // The paired window fits this flat root. It carries the conditioned
    // measure as the root posterior budget. The command-free baseline is a
    // zero self-difference: no absolute executable value and no qualified
    // advantage follow from the measure alone.
    let (decision, plan, _) =
        window::decision(&artifact, &core, &information, &posterior, 0.125, now, false)?;
    assert!(plan.commands.is_empty());
    assert!(matches!(decision.choice, qvi::Choice::Wait(ref id) if id == "hold"));
    assert_eq!(decision.error_report.continuation, qvi::DecisionContinuation::JointRootedWindow);
    let pair = decision
        .error_report
        .root_comparison
        .as_ref()
        .expect("paired QVI consumes the conditioned measure");
    assert_eq!(pair.posterior_budget.as_ref(), Some(&budget));
    assert_eq!(pair.baseline, "hold");
    assert!(pair.candidates.iter().all(|c| c.qualified_delta.is_none()));
    assert!(decision.error_report.filtered_bellman.is_none());
    assert!(decision.error_report.chosen_executable_lower.is_none());
    assert!(decision.error_report.all_safe_policies_upper.is_none());
    assert!(decision.error_report.full_horizon_path_risk.is_none());

    // With one physical branch of capacity the same root exhausts the graph.
    // The independently proved all-flat envelope then covers the actual T/g
    // and integrates the omitted mass into the net wealth bound.
    let mut exhausted = (*artifact).clone();
    exhausted.joint.rooted_window.options.maximum_states = 1;
    let exhausted = Arc::new(exhausted);
    core.continuous = Some(exhausted.clone());
    let (decision, plan, _) =
        window::decision(&exhausted, &core, &information, &posterior, 0.125, now, false)?;
    assert!(plan.commands.is_empty());
    assert!(matches!(decision.choice, qvi::Choice::Wait(ref id) if id == "hold"));
    assert_eq!(
        decision.error_report.continuation,
        qvi::DecisionContinuation::JointStructuralPolicy
    );
    let bounds = decision
        .error_report
        .filtered_bellman
        .expect("QVI consumes the conditioned measure");
    assert_eq!(bounds.measure, budget);
    assert!(bounds.final_wealth.lower <= -0.125 && bounds.final_wealth.upper >= -0.125);
    assert_eq!(
        decision.error_report.chosen_executable_lower,
        Some(bounds.incremental_value.lower)
    );
    assert_eq!(
        decision.error_report.all_safe_policies_upper,
        Some(bounds.incremental_value.upper)
    );
    assert!(decision.error_report.full_horizon_path_risk.is_none());
    // A conditioned value proof alone must never bypass the order gate.
    assert!(core.check_exact_joint_support().is_err());
    let error = &mut core.continuous_likelihood.as_mut().unwrap().operator_error;
    error.filtered_fsp.as_mut().unwrap().omitted_abs_wealth = None;
    match window::decision(&exhausted, &core, &information, &posterior, 0.125, now, false) {
        Ok((decision, _, _)) => {
            assert!(decision.error_report.filtered_bellman.is_none());
            assert!(decision.error_report.chosen_executable_lower.is_none());
        }
        Err(reason) => assert!(qvi::compute_deadline(&reason), "{reason}"),
    }
    // The paired route keeps the probability budget and still claims no
    // executable value without the omitted wealth moment.
    core.continuous = Some(artifact.clone());
    let (decision, _, _) =
        window::decision(&artifact, &core, &information, &posterior, 0.125, now, false)?;
    assert!(decision.error_report.filtered_bellman.is_none());
    assert!(decision.error_report.chosen_executable_lower.is_none());
    assert!(
        decision
            .error_report
            .root_comparison
            .is_some_and(|pair| pair.candidates.iter().all(|c| c.qualified_delta.is_none()))
    );
    Ok(())
}

fn model_state_for_test(posterior: &b::JointPosterior) -> qvi::State {
    qvi::State {
        mode: posterior.known_mode,
        coordinates: posterior.known_coordinates.clone(),
    }
}
