use super::*;
use crate::joint::{belief_qvi as b, market::OrderKey};
use serde_json::json;

// Small embedded-chain arithmetic witness. The published close row has a
// constant settlement rate and a signed cash leg, so its value is analytic.
fn fixture() -> Result<(Artifact, JointPosterior)> {
    let field = |v| json!({"intercept":v,"coefficients":[0.0]});
    let zero = field(0.0);
    let flow = |name, cash, marks: Vec<serde_json::Value>| {
        json!({"id":name,
        "hidden_rates":[[zero]],"hidden_wealth":[[zero]],"drift":[zero],"variance":[zero],
        "wealth_rate":[field(cash)],"observations":marks})
    };
    let mode =
        |flows| json!({"resource_rank":0,"flows":flows,"interventions":[],"terminal":[zero]});
    let mark = |name, rate, cash, mode| {
        json!({"label":name,"kernel":[[field(rate)]],"wealth":[[field(cash)]],
        "reset":{"mode":mode,"scale":[1],"shift":[0]}})
    };
    let model: Model = serde_json::from_value(json!({"identity":{"venue":"fixture","account":"none","instrument":"none","settlement_currency":"atoms","rules_version":1,"model_version":1,"mandate_version":1},
        "feature_version":"f","observation_version":"o","calibration_version":"c","hidden_states":1,"dimension":1,"risk_budgets":[],
        "modes":[mode(vec![flow("hold",2.,vec![]), flow("close",-2.,vec![mark("settlement",1.,-4.,1)])]),
        mode(vec![flow("hold",0.,vec![mark("idle",0.,0.,1)])])]})).unwrap();
    let law: b::JointLaw = serde_json::from_value(json!({"schema":b::JOINT_LAW_SCHEMA,"maximum_sweep_jump_error":1e-6,"sweep_marks":[],"path_risk":null,"lot_atoms":1,"request_headroom_axis":null,
        "catalog":[{"name":"partial","signature":"partial","inventory_lots":1,"sides":[[-1,{"Order":{"total_lots":2,"filled_lots":1,"pending":"Resting","reduce_only":true}}]],"commands":[]},
        {"name":"flat","signature":"flat","inventory_lots":0,"sides":[],"commands":[]}],
        "other_events":[{"mode":0,"flow":"close","label":"settlement","destination_slots":[],"destination_commands":[],"effect_guard":[]}],
        "events":[{"sweep":null,"mode":1,"flow":"hold","label":"idle","public_label":null,"completion":null,"fill_legs":[],"destination_slots":[],"destination_commands":[],"effect_guard":[],"priority_guard":[],"price_guard":[]}],
        "maximum_branches":64,"maximum_pending":4,"maximum_observations":64,
        "delivery":{"provenance":{"not_identified":{"reason":"analytical fixture"}},"physical_calibration_sha256":"b".repeat(64),"private_echo_policy":"Reject","private_sizes":[{"quantity_atoms":null,"weight":1}],"hypotheses":[{"initial":[1],"transitions":[[0]],"public_rates":[0],"private_rates":[0]}]},
        "command_activations":[],"local_execution":[],"order_price_fields":[[field(10.)],[]],"command_price_fields":[[],[]],"interventions":[]})).unwrap();
    let mut p = model.joint_prior(
        &law,
        qvi::State {
            mode: 0,
            coordinates: vec![10.],
        },
        b::ThetaMeasure::new(vec![1.])?,
        None,
        0.,
        b::JointExecutionInitial {
            order_keys: vec![Some(b::JointOrderBinding {
                key: b::JointOrderIdentity::Canonical(OrderKey {
                    id: 7,
                    generation: 2,
                }),
                side: -1,
                price_atoms: Some(10),
            })],
            commands: vec![],
            command_effects: vec![],
            order_priority: vec![Some(0)],
            next_priority: 1,
        },
    )?;
    p.branches[0].add_accrued_wealth(12.)?;
    let options = qvi::SparseOptions {
        end: 0.5,
        maximum_states: 512,
        maximum_actions: 4,
        maximum_outcomes: 64,
        maximum_depth: 16,
    };
    let artifact = Artifact::new(ArtifactData {
        lineage: None,
            flat_continuation_v1: None,
            disposal_continuation_v1: None,
            paired_continuation_v1: None,
        time_origin_ns: 0,
        expires_ns: 500_000_000,
        maximum_review_seconds: 0.5,
        baseline_action: "hold".into(),
        joint: JointRuntime {
            recipe: None,
            source_axes: vec![b::JointSourceAxes {
                label: "other:settlement".into(),
                axes: vec![],
            }],
            price_atoms_per_tick: 1,
            law,
            propagation: b::Propagation {
                maximum_step: 0.125,
                maximum_steps: 64,
                tolerance: 1e-7,
            },
            options: options.clone(),
            mark_wealth: Some(JointMarkWealth {
                mark_axis: 0,
                tick_lot_value: 1.,
            }),
            exit: Some(JointExitContract {
                dispose_until: 0.5,
                rules: vec![JointExitRule {
                    mode: 0,
                    action_id: "close".into(),
                }],
                options: options.clone(),
                tail: Some(JointExitTailContract {
                    first_unmodeled_funding_ns: None,
                    maximum_states: 8,
                    maximum_outcomes: 16,
                    maximum_iterations: 32,
                    absolute_tolerance: 1e-8,
                }),
            }),
            rooted_window: RootedWindowContract {
                seconds: 0.125,
                seed: p.clone(),
                options,
            },
        },
        model,
        execution: None,
        contract_hash: None,
        action_evidence_summaries: vec![],
        binding: Binding {
            features: vec![Feature::Inventory],
            mode_signatures: vec!["partial".into(), "flat".into()],
            observation: vec![FeatureObservation::Conditioned],
        },
        adverse_selection_sha256: None,
        action_support: None,
    });
    Ok((artifact, p))
}

#[test]
fn partial_order_continues_across_review_to_published_disposal() -> Result<()> {
    let (artifact, p) = fixture()?;
    let config: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../examples/binance-shadow.json"
    ))
    .unwrap();
    let core = EngineState::new(serde_json::from_value(config["core"].clone()).unwrap())?;
    let decide = |a: &Artifact, p: &JointPosterior| {
        decision(a, &core, &p.branches[0].state, p, p.time, 0, false)
    };
    let (d, plan, _) = decide(&artifact, &p)?;
    assert!(plan.commands.is_empty());
    assert_eq!(d.choice, qvi::Choice::Wait("hold".into()));
    assert_eq!(d.next_review, 0.125);
    // 2/s through T=.5, followed by -2/s for mean one second, then -4.
    assert!((d.value + 5.).abs() < 1e-10, "{:?}", d);
    // Both released rows are compared from the same increment origin on one
    // graph: Keep is the baseline, and closing early loses against it.
    let pair = d.error_report.root_comparison.as_ref().expect("paired root comparison");
    assert_eq!(pair.baseline, "hold");
    let row = |id: &str| pair.candidates.iter().find(|c| c.action == id).expect("compared root row");
    assert_eq!(row("hold").numerical_delta, Some(Interval::point(0.)));
    let close = row("close").represented_delta.expect("enclosed represented difference");
    assert!(close.lower <= -0.34375 && -0.34375 <= close.upper && close.upper - close.lower < 1e-10);
    // No conditioned posterior budget and no calibration: nothing qualifies.
    assert!(row("close").numerical_delta.is_none());
    assert!(pair.candidates.iter().all(|c| c.qualified_delta.is_none()));
    assert!(
        d.error_report
            .omissions
            .iter()
            .any(|o| o.contains("close vs hold: conditioned root posterior error bound unavailable"))
    );
    assert!(d.error_report.full_horizon_path_risk.is_none());
    // Historical accrued wealth changes neither the value nor the report.
    let mut shifted = p.clone();
    shifted.branches[0].add_accrued_wealth(-8.)?;
    let (other, _, _) = decide(&artifact, &shifted)?;
    assert!((d.value - other.value).abs() < 1e-12);
    assert_eq!(d.error_report.omissions, other.error_report.omissions);
    assert_eq!(
        d.error_report.root_comparison.as_ref().map(|pair| &pair.candidates),
        other.error_report.root_comparison.as_ref().map(|pair| &pair.candidates),
    );
    let mut no_tail = artifact.clone();
    no_tail.joint.exit.as_mut().unwrap().tail = None;
    // Without a released tail the cut has no continuation. The refusal keeps
    // its compute classification with the diagnostics appended.
    let refusal = decide(&no_tail, &p).err().expect("missing tail has no continuation");
    assert!(qvi::compute_deadline(&refusal), "{refusal}");
    assert!(refusal.contains("joint exit tail"), "{refusal}");
    Ok(())
}

#[test]
fn refusal_diagnostics_keep_their_support_and_compute_classification() {
    for support in [
        qvi::OUTSIDE_SUPPORT, qvi::TIME_OUTSIDE_SUPPORT, qvi::RISK_OUTSIDE_SUPPORT,
        qvi::CROSSES_UNSUPPORTED,
    ] {
        assert!(qvi::outside_value_support(support));
        assert!(qvi::outside_value_support(&format!("{support}: no Core-bound joint root action; scope")));
        assert!(!qvi::outside_value_support(&format!("{support}; scope")));
        assert!(!qvi::outside_value_support(&format!("{support} and a nonfinite state")));
        assert!(!qvi::compute_deadline(support));
    }
    assert!(qvi::compute_deadline(&format!("{}: hold: missing tail | scope", qvi::COMPUTE_DEADLINE)));
    assert!(!qvi::compute_deadline(&format!("{}; hold: missing tail", qvi::COMPUTE_DEADLINE)));
    assert!(!qvi::outside_value_support(qvi::COMPUTE_DEADLINE));
}

#[test]
fn endpoint_keeps_history_once_and_requires_identified_tail() -> Result<()> {
    let (a, mut p) = fixture()?;
    let hash = a.value_hash()?;
    let k = a.current_joint_kernel_version()?;
    let v = a.forecast_endpoint_value(&hash, &k, &p)?;
    assert!((v.incremental_estimate + 5.).abs() < 1e-10);
    // The bound is the enclosed final wealth less the wealth already accrued
    // on the stage, so the 12 units of history enter exactly once.
    assert_eq!(v.stage.accrued_wealth, Interval::point(12.));
    assert!(v.incremental_bound.is_some_and(|b| b.lower <= -5. && -5. <= b.upper && b.upper - b.lower < 1e-10));
    assert!(v.modeled_final_wealth.is_some_and(|w| w.lower <= 7. && w.upper >= 7.));
    assert!(a.forecast_endpoint_value("other-g", &k, &p).is_err());
    assert!(a.forecast_endpoint_value(&hash, "other-k", &p).is_err());
    p.time = 0.5;
    let tail = a.forecast_endpoint_value(&hash, &k, &p)?;
    let enclosure = tail.incremental_bound.unwrap();
    assert!(enclosure.lower <= -6. && enclosure.upper >= -6.);
    let mut claim = p.clone();
    claim.terminal_claims.push(b::KnownTerminalClaim {
        order: p.known_order_keys[0].clone().unwrap(),
        total_atoms: 2,
        filled_atoms: 1,
        accounted_atoms: 0,
    });
    assert!(a.forecast_endpoint_value(&hash, &k, &claim).is_err());
    Ok(())
}

#[test]
fn bundle_stage_counts_joint_mass_once_and_keeps_unknown_risk_mass() -> Result<()> {
    use crate::risk::{PathInterval, PathRiskInitial, PathRiskState};
    let (mut a, p) = fixture()?;
    let contract = risk_contract();
    let t = 0.125;
    let mut hit = p.branches[0].clone();
    hit.mass = 0.25;
    hit.path_risk = Some(PathRiskState::new(
        &contract,
        PathRiskInitial {
            at_seconds: t,
            quantity_atoms: 1,
            wealth: PathInterval::point(0.),
            holding_age_seconds: None,
            exposure_atom_seconds: None,
            margin_buffer: None,
        },
    )?);
    let mut unknown = p.branches[0].clone();
    unknown.mass = 0.75;
    unknown.path_risk = Some(PathRiskState::without_account(&contract, t, 1)?);
    unknown.add_accrued_wealth(-8.)?;
    a.joint.law.path_risk = Some(contract);
    let kernel = a.joint_kernel(&a.joint);
    let mut bundle = kernel.bundle_outcome(
        &{
            let mut root = p.clone();
            root.branches[0].path_risk = Some(PathRiskState::without_account(
                a.joint.law.path_risk.as_ref().unwrap(),
                0.,
                1,
            )?);
            root
        },
        &[],
        "hold",
        125_000_000,
        1,
    )?;
    bundle.cells = vec![hit, unknown]
        .into_iter()
        .map(|branch| b::outcome::BundleCell {
            paths: vec![],
            inventory_lots: 1,
            branch,
        })
        .collect();
    let mut forecast = super::super::action_outcome::ActionOrderForecast {
        sequence: 1,
        clock_ns: 0,
        source_mode: 0,
        action_id: "hold".into(),
        horizon_ns: 125_000_000,
        value_hash: a.value_hash()?,
        evidence_reference: None,
        assumed_attempts: vec![],
        outcome: bundle,
    };
    let v = a.forecast_bundle_stage(&forecast)?;
    assert!(v.accrued_wealth.lower <= 6. && v.accrued_wealth.upper >= 6.);
    let risk = v.prefix_path_risk.unwrap();
    assert!((risk.lower - 0.25).abs() < 1e-12 && risk.upper == 1.);
    forecast.outcome.cells.pop();
    assert!(a.forecast_bundle_stage(&forecast).is_err());
    Ok(())
}

fn risk_contract() -> crate::risk::PathRiskContract {
    serde_json::from_value(json!({"mandate":{"capital_product_atoms":100,"protected_product_atoms":1,"maximum_loss_product_atoms":90,"max_absolute_quantity_atoms":10,"experiment_loss_product_atoms":1,"provenance":"fixture","expires_ns":500000000,"quote_sides":{"bid":true,"ask":true},"max_gross_quantity_atoms":10,"max_holding_ns":1000000000,"max_exposure_atom_ns":10000000000u64,"exit_policy":"close"},"time_origin_ns":0,"initial_cash_product_atoms":100,"money_decimals":0})).unwrap()
}

// A finite policy-fold counterexample. Both candidates reach the very same
// leaves; swapping only their observable probabilities must move BOTH results.
#[test]
fn selected_row_weights_both_wealth_and_first_hit() -> Result<()> {
    use crate::risk::{PathInterval, PathRiskInitial, PathRiskState};
    let (mut a, root) = fixture()?;
    let contract = risk_contract();
    a.joint.law.path_risk = Some(contract.clone());
    let make_leaf = |cash, hit| -> Result<JointPosterior> {
        let mut p = root.clone();
        p.time = a.joint.options.end;
        p.known_mode = 1;
        p.known_order_keys.clear();
        let b = &mut p.branches[0];
        b.state.mode = 1;
        b.order_keys.clear();
        b.order_priority.clear();
        b.add_accrued_wealth(cash)?;
        b.path_risk = Some(if hit {
            PathRiskState::new(
                &contract,
                PathRiskInitial {
                    at_seconds: p.time,
                    quantity_atoms: 0,
                    wealth: PathInterval::point(0.),
                    holding_age_seconds: Some(PathInterval::point(0.)),
                    exposure_atom_seconds: None,
                    margin_buffer: None,
                },
            )?
        } else {
            PathRiskState::without_account(&contract, p.time, 0)?
        });
        Ok(p)
    };
    let scope = ActionScope {
        source_mode: 0,
        bindings: Default::default(),
        order: vec![],
        omissions: vec![],
    };
    let policy = WindowPolicy {
        artifact: &a,
        runtime: &a.joint,
        contract: a.joint.exit.as_ref().unwrap(),
        window: &a.joint.rooted_window,
        end: 0.125,
        scope: &scope,
        root: a.joint_kernel(&a.joint).state_key(0., &root)?,
        forced_review: None,
        track_inventory: true,
        prefix_checks: None,
        continuation_budget: Default::default(),
        root_omissions: Default::default(),
    };
    let restricted = |value| {
        Some(qvi::SparseRestricted {
            value,
            policy_error: Some(0.),
            error: Some(0.),
        })
    };
    let action = |id: &str, p: f64| qvi::SparseActionValue {
        id: id.into(),
        value: 0.,
        error: None,
        lower: None,
        upper: None,
        policy_error: None,
        restricted: restricted(0.),
        maximum_expected_reviews: 1.,
        successors: vec![1, 2],
        edge_weights: vec![Interval::point(p), Interval::point(1. - p)],
    };
    let node = |state: JointPosterior, actions| {
        let payoff = crate::joint::belief_qvi::joint_wealth(&state);
        qvi::SparseNode {
            time: state.time,
            state,
            value: 0.,
            error: None,
            choice: None,
            actions,
            maximum_expected_reviews: 0.,
            restricted: restricted(payoff),
        }
    };
    let make_graph = |actions: Vec<qvi::SparseActionValue>| -> Result<qvi::SparseSolution<JointPosterior>> {
        Ok(qvi::SparseSolution {
            model_version: policy.version()?,
            start: 0.,
            end: 0.5,
            root: 0,
            nodes: vec![
                node(root.clone(), actions),
                node(make_leaf(-8., true)?, vec![]),
                node(make_leaf(0., false)?, vec![]),
            ],
        })
    };
    let graph = make_graph(vec![action("hold", 0.25), action("close", 0.75)])?;
    let risk_by_root_action = represented_root_risk(&policy, &graph, true)?;
    for (id, cash, hit) in [("hold", 10., 0.25), ("close", 6., 0.75)] {
        use crate::risk::PathRiskBoundary::{Margin, ProtectedWealth};
        let mut items = [Margin, ProtectedWealth].map(|boundary| crate::joint::wealth::ForecastBoundaryRisk {
            boundary, probability: Some(Interval::point(0.)),
        });
        let mut unknown = false;
        // The fold follows the selected root row, so each alternative is
        // folded on a graph whose root offers only that action.
        let selected = make_graph(vec![action(id, hit)])?;
        let (wealth, risk) =
            fold_inventory_with_terminal(&policy, &selected, &mut items, &mut unknown, &mut None)?;
        let wealth = wealth.expect("enclosed leaf payoffs");
        assert!(unknown);
        assert_eq!(items[0].probability.unwrap(), Interval { lower: 0., upper: 1. });
        assert!((items[1].probability.unwrap().lower - hit).abs() < 1e-12);
        assert!(
            wealth.lower <= cash && cash <= wealth.upper && wealth.upper - wealth.lower < 1e-10
        );
        let risk = risk.unwrap();
        assert!((risk.lower - hit).abs() < 1e-12 && risk.upper == 1.);
        let compared = risk_by_root_action.get(id).expect("missing compared root action");
        assert!((compared.lower - hit).abs() < 1e-12 && compared.upper == 1.);
    }
    Ok(())
}

#[test]
fn forced_silent_flow_waits_for_requested_review() -> Result<()> {
    let (mut a, mut p) = fixture()?;
    // A deliberately inferior silent flow. Its mesh has three substeps before
    // review. Only the last is a decision opportunity.
    let mut slow = a.model.modes[0].flows[0].clone();
    slow.id = "slow".into();
    slow.wealth_rate[0].intercept = -2.;
    a.model.modes[0].flows.push(slow);
    let hash = a.value_hash()?;
    let k = a.current_joint_kernel_version()?;
    let eval = |p: &JointPosterior| a.forecast_action_value(&hash, &k, p, "slow", 375_000_000);
    let v = eval(&p)?;
    // -.75 before the review, +.25 after review, -6 from g.
    assert!((v.incremental_estimate + 6.5).abs() < 1e-10);
    assert!((v.modeled_final_estimate - 5.5).abs() < 1e-10);
    assert!(v.modeled_final_wealth.is_some_and(|w| w.lower <= 5.5 && w.upper >= 5.5));
    assert_eq!(v.modeled_boundary_risk.len(), 6);
    assert!(v.modeled_boundary_risk.iter().all(|r| r.probability.is_none()));
    assert!(v.unsupported_reasons.iter().any(|r| r.contains("risk contract")));
    p.branches[0].add_accrued_wealth(-3.)?;
    assert!((eval(&p)?.modeled_final_estimate - 2.5).abs() < 1e-10);
    assert!(a.forecast_action_value(&hash, &k, &p, "missing", 1).is_err());
    assert!(a.forecast_action_value(&hash, &k, &p, "hold", 0).is_err());
    Ok(())
}

#[test]
fn forced_flow_reoptimizes_at_visible_settlement_and_stops_at_t() -> Result<()> {
    let (mut a, p) = fixture()?;
    // `close` is unavailable in the settled mode. Its visible receipt opens
    // the flat mode's hold row, including when the receipt coincides with T.
    a.model.modes[1].flows[0].wealth_rate[0].intercept = 3.;
    let hash = a.value_hash()?;
    let k = a.current_joint_kernel_version()?;
    let value = a.forecast_action_value(&hash, &k, &p, "close", 750_000_000)?;
    let dt = 0.125_f64;
    let receipt = -(-dt).exp_m1();
    let mut expected = 0.;
    let mut silent = 1.;
    for i in 1..=4 {
        let t = i as f64 * dt;
        expected += silent * receipt * (-2. * t - 4. + 3. * (0.5 - t));
        silent *= (-dt).exp();
    }
    expected += silent * (-1. - 6.);
    assert!((value.incremental_estimate - expected).abs() < 1e-10, "{value:?} vs {expected}");
    // The cash function on receipt has slope -5. Endpoint settlement can
    // lose at most 5 * dt per received path relative to its actual time.
    let exact = -7.5 + 3.0 * (-0.5_f64).exp();
    let timing_loss = exact - value.incremental_estimate;
    assert!(timing_loss >= 0.0 && timing_loss <= 5.0 * dt * -(-0.5_f64).exp_m1());
    if let Some(bound) = value.incremental_bound {
        assert!(bound.lower <= exact && exact <= bound.upper);
    }
    let total = expected + 12.;
    assert!((value.modeled_final_estimate - total).abs() < 1e-10);
    assert!(value.modeled_final_wealth.is_some_and(|w| w.lower <= total && total <= w.upper));
    Ok(())
}

#[test]
fn silent_review_uses_one_policy_for_both_hidden_prices() -> Result<()> {
    let (mut a, mut p) = fixture()?;
    p.known_mode = 1;
    p.known_order_keys.clear();
    let mut left = p.branches[0].clone();
    left.mass = 0.5;
    left.state.mode = 1;
    left.order_keys.clear();
    left.order_priority.clear();
    let mut right = left.clone();
    left.state.coordinates[0] = 9.;
    right.state.coordinates[0] = 11.;
    p.branches = vec![left.clone(), right.clone()].into();
    // Neither latent price is delivered. Two suffix flows prefer opposite
    // atoms. Acting on the hidden price would invent +.25 expected wealth.
    for sign in [-1., 1.] {
        let mut flow = a.model.modes[1].flows[0].clone();
        flow.id = format!("slope{sign}");
        flow.observations.clear();
        flow.wealth_rate[0].intercept = -10. * sign;
        flow.wealth_rate[0].coefficients[0] = sign;
        a.model.modes[1].flows.push(flow);
    }
    let hash = a.value_hash()?;
    let k = a.current_joint_kernel_version()?;
    let eval = |p: &JointPosterior| a.forecast_action_value(&hash, &k, p, "hold", 250_000_000);
    let value = eval(&p)?;
    assert!(value.incremental_estimate.abs() < 1e-10);
    for mut observed in [left, right] {
        observed.mass = 1.;
        p.known_coordinates.clone_from(&observed.state.coordinates);
        p.branches = vec![observed].into();
        assert!((eval(&p)?.incremental_estimate - 0.25).abs() < 1e-10);
    }
    Ok(())
}

#[test]
fn frozen_core_action_shares_partial_order_stage_and_fixed_exit() -> Result<()> {
    let (artifact, posterior) = fixture()?;
    let config: serde_json::Value = serde_json::from_str(include_str!("../../../../../../examples/binance-shadow.json")).unwrap();
    let mut core = EngineState::new(serde_json::from_value(config["core"].clone()).unwrap())?;
    core.continuous_state = Some(posterior.branches[0].state.clone());
    core.continuous_joint = Some(posterior);
    core.continuous = Some(std::sync::Arc::new(artifact));
    let before = controller::fingerprint(&core)?;
    let result = super::super::action_outcome::forecast_order_action(&core, "hold", 125_000_000)?;
    let forecast = result.forecast?;
    let continuation = result.continuation?;
    let stage = core.continuous.as_ref().unwrap().forecast_bundle_stage(&forecast)?;
    assert_eq!(forecast.outcome.orders[0].key, b::JointOrderIdentity::Canonical(OrderKey { id:7, generation:2 }));
    assert_eq!(forecast.outcome.predictions[0].fill_probability, 0.);
    assert!(forecast.outcome.cells.iter().all(|cell| cell.inventory_lots == 1));
    assert!(stage.accrued_wealth.lower <= 12.25 && 12.25 <= stage.accrued_wealth.upper);
    assert!((continuation.modeled_final_estimate - 7.).abs() < 1e-10);
    assert!(continuation.incremental_bound.is_none());
    assert_eq!(controller::fingerprint(&core)?, before);
    Ok(())
}

#[test]
fn markout_horizon_uses_the_adaptive_review_clock() -> Result<()> {
    let (mut artifact, posterior) = fixture()?;
    let mut slow = artifact.model.modes[0].flows[0].clone();
    slow.id = "slow".into();
    slow.wealth_rate[0].intercept = -2.;
    artifact.model.modes[0].flows.push(slow);
    artifact.joint.rooted_window.seconds = 0.5;
    artifact.joint.rooted_window.options.maximum_actions = 3;
    let config: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../examples/binance-shadow.json"
    )).unwrap();
    let mut core = EngineState::new(serde_json::from_value(config["core"].clone()).unwrap())?;
    core.continuous_state = Some(posterior.branches[0].state.clone());
    core.continuous_joint = Some(posterior);
    core.continuous = Some(std::sync::Arc::new(artifact));
    let run = |id, h| super::super::action_outcome::forecast_order_action(&core, id, h);
    let a = run("slow", 125_000_000)?;
    let b = run("slow", 250_000_000)?;
    assert_eq!((a.review_seconds, b.review_seconds), (0.5, 0.5));
    assert_eq!(a.forecast?.outcome.step_end_times.last(), Some(&0.125));
    assert_eq!(b.forecast?.outcome.step_end_times.last(), Some(&0.25));
    assert_eq!(a.continuation?.modeled_final_estimate, b.continuation?.modeled_final_estimate);
    Ok(())
}

#[test]
fn paired_value_bound_requires_an_enclosed_comparison() -> Result<()> {
    let pair = PairedWealthEvidence {
        policy_sha256: String::new(),
        baseline: "keep".into(),
        candidate: "post".into(),
        coordinates: vec![],
        payoff_range: Interval { lower: -4.0, upper: 6.0 },
        calibration_error: Some(Interval { lower: -0.5, upper: 0.25 }),
        path_risk: None,
    };
    let budget = qvi::ConditionedBellmanBudget {
        evidence_unit: qvi::BellmanEvidenceUnit::ProbabilityMass,
        normalizer: Interval::point(0.5),
        posterior_tv_upper: 0.1,
        omitted_probability_upper: 0.1,
    };
    let nominal = Some(Interval::point(2.0));
    let (numerical, qualified) = paired_value_bound(nominal, Some(budget), Some(&pair))?;
    assert!(numerical.unwrap().lower <= 1.0);
    assert!((qualified.unwrap().lower - 0.5).abs() < 1e-12);
    assert_eq!(paired_value_bound(None, Some(budget), Some(&pair))?, (None, None));
    assert_eq!(paired_value_bound(nominal, Some(budget), None)?, (None, None));
    assert_eq!(paired_value_bound(Some(Interval::point(7.0)), Some(budget), Some(&pair))?, (None, None));
    Ok(())
}

#[test]
fn fixed_disposal_value_does_not_require_identified_path_history() -> Result<()> {
    let (mut artifact, mut state) = fixture()?;
    let risk: crate::risk::PathRiskContract = serde_json::from_value(json!({
        "mandate": {
            "capital_product_atoms": 100,
            "protected_product_atoms": 10,
            "maximum_loss_product_atoms": 90,
            "max_absolute_quantity_atoms": 4,
            "experiment_loss_product_atoms": 0,
            "provenance": "arithmetic fixture",
            "expires_ns": 500_000_000,
            "quote_sides": {"bid": true, "ask": true},
            "max_gross_quantity_atoms": 4,
            "max_holding_ns": 2_000_000_000u64,
            "max_exposure_atom_ns": 8_000_000_000u64,
            "exit_policy": "fixture"
        },
        "time_origin_ns": 0,
        "initial_cash_product_atoms": 100,
        "money_decimals": 0
    })).map_err(|error| error.to_string())?;
    state.time = artifact.joint.options.end;
    state.branches[0].path_risk = Some(crate::risk::PathRiskState::new(&risk, crate::risk::PathRiskInitial {
        at_seconds: state.time,
        quantity_atoms: 1,
        wealth: Interval::point(100.0),
        holding_age_seconds: None,
        exposure_atom_seconds: None,
        margin_buffer: None,
    })?);
    artifact.joint.law.path_risk = Some(risk);
    // A stationary mark allows the fixed g to price -2/s until settlement
    // and -4 once. Passive risk history does not change those flows.
    let policy = JointExitPolicy {
        artifact: &artifact,
        kernel: artifact.joint_kernel(&artifact.joint),
        contract: artifact.joint.exit.as_ref().unwrap(),
    };
    let value = continuation_bound::disposal_leaf(&policy, state.time, &state)?.unwrap();
    assert!((value.value + 6.0).abs() < 1e-10);
    assert!(value.error.is_some());
    assert_ne!(continuation_bound::inventory_path_risk(&artifact.joint.law, &state, false)?, Some(Interval::point(0.0)));

    // A settlement row that also moves the official mark requires the
    // marked physical jump reward, which this tail extractor cannot price.
    artifact.model.modes[0].flows[1].observations[0].reset.shift[0] = 1.0;
    let policy = JointExitPolicy {
        artifact: &artifact,
        kernel: artifact.joint_kernel(&artifact.joint),
        contract: artifact.joint.exit.as_ref().unwrap(),
    };
    assert!(continuation_bound::disposal_leaf(&policy, state.time, &state)?.is_none());
    Ok(())
}

#[test]
fn stochastic_disposal_with_inventory_needs_funding_beyond_numerical_cut() -> Result<()> {
    let (mut artifact, mut posterior) = fixture()?;
    posterior.time = artifact.value_terminal_time()?;
    let previous_policy = artifact.approved_exit_policy_identity()?;
    artifact.joint.exit.as_mut().unwrap().tail.as_mut().unwrap().first_unmodeled_funding_ns = Some(1_000_000_000);
    assert_ne!(previous_policy, artifact.approved_exit_policy_identity()?);
    let hash = artifact.value_hash()?;
    let version = artifact.current_joint_kernel_version()?;
    assert!(artifact.forecast_endpoint_value(&hash, &version, &posterior).is_err());
    // Once the position is settled and its order is gone there is no future funding exposure.
    posterior.known_mode = 1;
    posterior.known_order_keys.clear();
    for branch in &mut posterior.branches {
        branch.state.mode = 1;
        branch.order_keys.clear();
        branch.order_priority.clear();
    }
    assert_eq!(artifact.forecast_endpoint_value(&hash, &version, &posterior)?.incremental_estimate, 0.);
    Ok(())
}

#[test]
fn omitted_root_row_with_an_action_id_keeps_the_compute_classification() {
    let mut omissions = RootOmissions::default();
    omissions.record_action("post@review1", qvi::OUTSIDE_SUPPORT);
    assert!(!qvi::compute_deadline(&omissions.missing_baseline()));
    let reason = format!("{}: state budget", qvi::COMPUTE_DEADLINE);
    omissions.record_action("keep@review1", &reason);
    assert!(qvi::compute_deadline(&omissions.missing_baseline()));
    assert_eq!(omissions.diagnostics[1], format!("keep@review1: {reason}"));
}
