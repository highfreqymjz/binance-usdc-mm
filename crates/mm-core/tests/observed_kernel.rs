use mm_core::joint::{
    belief_qvi::{Affine, FlowSpec, MarkedObservation, Propagation, Reset},
    compile::{ModeSpec, Program},
    control::Plan,
    controller::Identity,
    qvi::{Domain, InformationModel, Options, State},
    qvi_runtime::Binding,
};
fn constant(value: f64) -> Affine {
    Affine {
        intercept: value,
        coefficients: vec![0.],
        nonlinear: vec![],
    }
}
fn program() -> Program {
    let zero = constant(0.);
    Program {
        execution: None,
        contract: None,
        identity: Identity {
            venue: "synthetic".into(),
            account: "test".into(),
            instrument: "local-queue".into(),
            settlement_currency: "USDC".into(),
            rules_version: 1,
            model_version: 1,
            mandate_version: 1,
        },
        feature_version: "local-v1".into(),
        observation_version: "received-batch-v1".into(),
        calibration_version: "synthetic-test-only".into(),
        dimension: 1,
        hidden_states: 2,
        modes: vec![ModeSpec {
            resource_rank: 1,
            flows: vec![FlowSpec {
                scheduled: None,
                id: "keep".into(),
                plan: Plan::default(),
                hidden_rates: vec![vec![zero.clone(); 2]; 2],
                hidden_wealth: vec![vec![zero.clone(); 2]; 2],
                drift: vec![zero.clone()],
                variance: vec![zero.clone()],
                wealth_rate: vec![zero.clone(); 2],
                observations: vec![MarkedObservation {
                    label: "public_batch".into(),
                    kernel: vec![
                        vec![constant(1.), zero.clone()],
                        vec![zero.clone(), constant(3.)],
                    ],
                    wealth: vec![vec![constant(2.); 2], vec![constant(-2.); 2]],
                    reset: Reset {
                        couplings: vec![],
                        mode: 0,
                        scale: vec![1.],
                        shift: vec![0.],
                    },
                }],
            }],
            interventions: vec![],
            terminal: vec![zero.clone(); 2],
            resolved_boundary: None,
        }],
        risk_budgets: vec![],
        memory: vec![],
        joint_wealth: vec![],
        adverse_selection: None,
        domain: Domain {
            axes: vec![vec![0., 0.5, 1.]],
            modes: 1,
            simplex_prefix: 1,
            maximum_nodes: 10,
        },
        numerical: Options {
            start: 0.,
            end: 0.05,
            time_step: 0.01,
            maximum_steps: 100,
            maximum_actions: 10,
            maximum_branches: 100,
            cfl: 0.5,
        },
        refinement: None,
        binding: Binding {
            features: vec![],
            mode_signatures: vec!["a".repeat(64)],
            observation: vec![],
        },
        baseline_action: "keep".into(),
        expires_ns: 1_000_000_000,
        maximum_review_seconds: 0.01,
        edge_wealth: vec![],
        edge_accounting: None,
        edge_taper: vec![],
        clock: None,
    }
}
#[test]
fn local_joint_mark_preserves_price_fill_dependence_and_updates_only_received_information() {
    let model = program().model().unwrap();
    let state = State {
        mode: 0,
        coordinates: vec![0.5],
    };
    let flows = model.flows(0., &state).unwrap();
    assert_eq!(flows[0].jumps.len(), 1);
    assert_eq!(flows[0].jumps[0].intensity, 2.);
    // E[reward | received mark] = (.5*1*2 + .5*3*(-2))/2 = -1.
    assert_eq!(flows[0].jumps[0].wealth_change, -1.);
    let next = model.observe(&state, "keep", "public_batch").unwrap();
    assert_eq!(next.coordinates[0], 0.25);
    assert!(
        model
            .observe(&state, "keep", "unreceived_private_fill")
            .is_err()
    );
}
#[test]
fn local_no_notification_posterior_matches_analytic_survival() {
    let model = program().model().unwrap();
    let state = State {
        mode: 0,
        coordinates: vec![0.5],
    };
    let next = model
        .survive(
            &state,
            "keep",
            0.,
            0.5,
            &Propagation {
                maximum_step: 0.02,
                maximum_steps: 1000,
                tolerance: 1e-10,
            },
        )
        .unwrap();
    let expected = (-0.5_f64).exp() / ((-0.5_f64).exp() + (-1.5_f64).exp());
    assert!((next.coordinates[0] - expected).abs() < 1e-8);
}
#[test]
fn observed_law_compiles_without_full_market_queue_or_event_history() {
    let p = program();
    let compiled = p.compile().unwrap();
    compiled.artifact.validate().unwrap();
    let mut old = serde_json::to_value(p).unwrap();
    old["queue"] = serde_json::json!([]);
    assert!(serde_json::from_value::<Program>(old).is_err());
}

#[test]
fn observed_likelihood_matches_mixture_survival_and_mark_density() {
    let model = program().model().unwrap();
    let initial = State {
        mode: 0,
        coordinates: vec![0.5],
    };
    let (posterior, log_survival) = model
        .survive_with_log_likelihood(
            &initial,
            "keep",
            0.,
            0.5,
            &Propagation {
                maximum_step: 0.02,
                maximum_steps: 1000,
                tolerance: 1e-10,
            },
        )
        .unwrap();
    let expected_survival = 0.5 * (-0.5_f64).exp() + 0.5 * (-1.5_f64).exp();
    assert!((log_survival - expected_survival.ln()).abs() < 1e-8);
    let (_, log_event) = model
        .observe_with_log_likelihood(&posterior, "keep", "public_batch")
        .unwrap();
    let expected_density = 0.5 * (-0.5_f64).exp() + 1.5 * (-1.5_f64).exp();
    assert!((log_survival + log_event - expected_density.ln()).abs() < 1e-8);
}

#[test]
fn observed_fit_recovers_poisson_rate_from_events_and_censoring() {
    use mm_core::joint::{
        numeric::FitOptions,
        observed_training::{self, RateField, Received, Sequence, Transition},
    };
    let mut model = program().model().unwrap();
    model.hidden_states = 1;
    let flow = &mut model.modes[0].flows[0];
    flow.hidden_rates = vec![vec![constant(0.)]];
    flow.hidden_wealth = vec![vec![constant(0.)]];
    flow.wealth_rate = vec![constant(0.)];
    flow.observations[0].kernel = vec![vec![constant(0.4)]];
    flow.observations[0].wealth = vec![vec![constant(0.)]];
    model.modes[0].terminal = vec![constant(0.)];
    let mut received = (1..=10)
        .map(|i| Received {
            end: i as f64 * 0.5,
            flow: "keep".into(),
            label: Some("public_batch".into()),
            features: vec![],
        })
        .collect::<Vec<_>>();
    received.push(Received {
        end: 5.5,
        flow: "keep".into(),
        label: None,
        features: vec![],
    });
    let request = observed_training::Request {
        initial: model,
        data: vec![Sequence {
            initial: State {
                mode: 0,
                coordinates: vec![0.],
            },
            start: 0.,
            received,
            observation: vec![],
            initial_features: vec![],
        }],
        parameters: vec![RateField {
            constraint: mm_core::joint::observed_training::Constraint::Nonnegative,
            mode: 0,
            flow: "keep".into(),
            transition: Transition::Received {
                label: "public_batch".into(),
                source: 0,
                destination: 0,
            },
            coefficient: None,
        }],
        propagation: Propagation {
            maximum_step: 0.1,
            maximum_steps: 100,
            tolerance: 1e-9,
        },
        maximum_intervals: 11,
        options: FitOptions {
            iterations: 100,
            initial_step: 0.5,
            parameter_tolerance: 1e-6,
            objective_tolerance: 1e-12,
        },
        ridge: 0.,
        scheduled_pseudocount: 0.,
    };
    let fitted = observed_training::fit(&request).unwrap();
    let rate = fitted.model.modes[0].flows[0].observations[0].kernel[0][0].intercept;
    assert!((rate - 10. / 5.5).abs() < 1e-4);
    assert!((fitted.training_score.log_likelihood - (10. * rate.ln() - rate * 5.5)).abs() < 1e-7);
    assert_eq!(fitted.training_score.events, 10);
    assert_eq!(fitted.training_score.intervals, 11);
    let mut too_small = request.clone();
    too_small.maximum_intervals = 10;
    assert!(observed_training::fit(&too_small).is_err());
    let mut duplicate = request;
    duplicate.parameters.push(duplicate.parameters[0].clone());
    assert!(observed_training::fit(&duplicate).is_err());
}

#[test]
fn survival_does_not_invent_an_unreceived_diffusion_path() {
    let mut model = program().model().unwrap();
    model.modes[0].flows[0].variance[0] = constant(0.1);
    assert!(
        model
            .survive(
                &State {
                    mode: 0,
                    coordinates: vec![0.5]
                },
                "keep",
                0.,
                0.1,
                &Propagation {
                    maximum_step: 0.01,
                    maximum_steps: 100,
                    tolerance: 1e-8
                }
            )
            .is_err()
    );
}

#[test]
fn engine_initializes_local_belief_without_full_market_posterior_and_persists_evidence() {
    use mm_core::{
        engine::{Config, Engine, Event},
        joint::{control::Delivered, controller::fingerprint, qvi_runtime::mode_signature},
    };
    use std::collections::BTreeMap;
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-connection.json")).unwrap();
    let config = Config {
        contract: serde_json::from_value(fixture["contract"].clone()).unwrap(),
        mandate: mm_core::risk::RiskMandate {
            capital_product_atoms: 1_000_000,
            protected_product_atoms: 0,
            maximum_loss_product_atoms: 100_000,
            max_absolute_quantity_atoms: 100,
            experiment_loss_product_atoms: 0,
            provenance: "synthetic".into(),
        },
        initial_cash: 1_000_000,
        maximum_orders: 100,
        maximum_book_levels: 100,
        maximum_frame_facts: 100,
        maximum_sources: 10,
        maximum_commands: 100,
        requests: mm_core::request_budget::ManagedRequests::new(
            1,
            BTreeMap::from([(
                "account".into(),
                mm_core::request_budget::Limit {
                    window_ms: 60_000,
                    capacity: 100,
                },
            )]),
            ["place", "cancel", "amend", "reduce"]
                .into_iter()
                .map(|s| (s.into(), BTreeMap::from([("account".into(), 1)])))
                .collect(),
            100,
            100,
        )
        .unwrap(),
        safety_policy: mm_core::safety::Policy {
            provenance: "synthetic".into(),
            health_ttl_ms: 1000,
            countdown_ms: 10_000,
            delivery_budget_ms: 100,
            renewal_interval_ms: None,
        },
        fee_gate: Default::default(),
        price_band_gate: Default::default(),
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("local-prior-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("state.wal");
    let mut engine = Engine::create(&path, config.clone(), 1_000_000).unwrap();
    let mut p = program();
    p.identity = config.contract.identity;
    p.binding.mode_signatures = vec![mode_signature(engine.state()).unwrap()];
    let domain = mm_core::joint::mpc::Domain {
        rules: engine.state().config.contract.limits.clone(),
        command_id_start: 1,
        slots: vec![mm_core::joint::mpc::Slot {
            side: 1,
            existing: None,
            replacement_id: 1,
            minimum_price_tick: 99,
            maximum_price_tick: 100,
            maximum_lots: 1,
        }],
    };
    let source_sequence = engine.state().sequence;
    let binding =
        mm_core::actions::bind(&mut p, 0, engine.state(), &domain, (0, 100_000_000), 100).unwrap();
    assert_eq!(binding.legal.core_sequence, source_sequence);
    assert_eq!(engine.state().sequence, source_sequence);
    assert!(
        binding
            .legal
            .candidates
            .iter()
            .all(|c| c.plan.commands.is_empty())
    );
    assert!(binding.attached.is_empty());
    let artifact = p.compile().unwrap().artifact;
    let model_hash = fingerprint(&artifact.model).unwrap();
    engine.install_continuous(artifact, vec![]).unwrap();
    let delivered = Delivered {
        time: 0.,
        bids: BTreeMap::new(),
        asks: BTreeMap::new(),
        reference: 100.,
        inventory: 0,
        cash: 100.,
        remaining: BTreeMap::new(),
        acknowledged: Default::default(),
        cumulative_fills: BTreeMap::new(),
        order_generations: BTreeMap::new(),
        terminal_orders: Default::default(),
        market_source_time: 0.,
    };
    let prior = Event::ObservedPrior {
        initial: Box::new(State {
            mode: 0,
            coordinates: vec![0.5],
        }),
        received: Box::new(delivered.clone()),
        model_hash,
        evidence_hash: "b".repeat(64),
        now_ns: 0,
    };
    engine.apply(prior.clone()).unwrap();
    let sequence = engine.state().sequence;
    assert!(
        serde_json::to_value(engine.state())
            .unwrap()
            .get("posterior")
            .is_none()
    );
    assert_eq!(
        engine
            .state()
            .continuous_state
            .as_ref()
            .unwrap()
            .coordinates[0],
        0.5
    );
    assert!(engine.apply(prior).is_err());
    assert_eq!(engine.state().sequence, sequence);
    let mut next = delivered;
    next.time = 0.01;
    next.market_source_time = 0.01;
    let mut fabricated = next.clone();
    fabricated.bids.insert(99, 1);
    assert!(
        engine
            .apply(Event::ContinuousEvidence {
                flow_id: "keep".into(),
                label: Some("public_batch".into()),
                received: fabricated,
                options: Propagation {
                    maximum_step: 0.01,
                    maximum_steps: 100,
                    tolerance: 1e-10
                },
                now_ns: None,
                log_likelihood: None,
            })
            .is_err()
    );
    assert_eq!(engine.state().sequence, sequence);
    let mut fabricated = next.clone();
    fabricated.cash += 1.;
    assert!(
        engine
            .apply(Event::ContinuousEvidence {
                flow_id: "keep".into(),
                label: Some("public_batch".into()),
                received: fabricated,
                options: Propagation {
                    maximum_step: 0.01,
                    maximum_steps: 100,
                    tolerance: 1e-10
                },
                now_ns: None,
                log_likelihood: None,
            })
            .is_err()
    );
    assert_eq!(engine.state().sequence, sequence);
    engine
        .apply(Event::ContinuousEvidence {
            flow_id: "keep".into(),
            label: Some("public_batch".into()),
            received: next.clone(),
            options: Propagation {
                maximum_step: 0.01,
                maximum_steps: 100,
                tolerance: 1e-10,
            },
            now_ns: None,
            log_likelihood: None,
        })
        .unwrap();
    assert!(
        engine
            .state()
            .continuous_state
            .as_ref()
            .unwrap()
            .coordinates[0]
            < 0.3
    );
    let mut refreshed = p.clone();
    refreshed.identity.model_version = 2;
    refreshed.modes[0].flows[0].observations[0].kernel[1][1] = constant(6.);
    let updated = refreshed.compile().unwrap().artifact;
    let (initial, _) = updated
        .model
        .receive(
            &State {
                mode: 0,
                coordinates: vec![0.5],
            },
            "keep",
            0.,
            0.01,
            Some("public_batch"),
            &Propagation {
                maximum_step: 0.01,
                maximum_steps: 100,
                tolerance: 1e-10,
            },
        )
        .unwrap();
    let replacement = Event::ReplaceObservedModel {
        artifact: Box::new(updated),
        initial: Box::new(initial),
        received: Box::new(next.clone()),
        previous_artifact_hash: fingerprint(engine.state().continuous.as_ref().unwrap()).unwrap(),
        evidence_hash: "c".repeat(64),
        expected_sequence: engine.state().sequence,
        now_ns: 10_000_000,
    };
    let mut invalid = replacement.clone();
    if let Event::ReplaceObservedModel { artifact, .. } = &mut invalid {
        artifact.value.slices[0].time += 0.01;
    }
    assert!(engine.apply(invalid).is_err());
    engine.apply(replacement.clone()).unwrap();
    assert_eq!(
        engine
            .state()
            .continuous
            .as_ref()
            .unwrap()
            .model
            .identity
            .model_version,
        2
    );
    assert_eq!(engine.state().config.contract.identity.model_version, 1);
    assert_eq!(engine.state().ledger.cash_product_atoms, 1_000_000);
    assert!(engine.apply(replacement).is_err());
    let mut factual = next;
    factual.time = 0.02;
    factual.market_source_time = 0.02;
    factual.cash = 100.1;
    let frame = mm_core::input::Frame {
        run_id: "test".into(),
        identity: engine.state().config.contract.identity.clone(),
        source: "canonical-test".into(),
        sequence: 1,
        receive_ns: 20_000_000,
        wall_time_ns: 20_000_000,
        exchange_time_ns: None,
        evidence_hash: "d".repeat(64),
        facts: vec![mm_core::input::Fact::Cash {
            id: "actual-deposit".into(),
            delta: 1000,
            residual: 0,
            capital: false,
        }],
        delivered: Some(factual),
        continuous: Some(mm_core::input::ContinuousObservation {
            flow_id: "keep".into(),
            label: Some("outside-model-support".into()),
            options: Propagation {
                maximum_step: 0.01,
                maximum_steps: 100,
                tolerance: 1e-10,
            },
        }),
    };
    engine.apply(Event::EvidenceFrame(Box::new(frame))).unwrap();
    assert_eq!(engine.state().ledger.cash_product_atoms, 1_001_000);
    assert!(engine.state().model_fault.is_some());
    assert!(
        engine
            .state()
            .halted
            .contains("model_observation_unsupported")
    );
    assert_eq!(engine.state().source_sequences["canonical-test"].0, 1);
    engine
        .apply(Event::OfficialMark(mm_core::facts::OfficialMark {
            price_atoms: 500,
            receive_ns: 21_000_000,
        }))
        .unwrap();
    engine
        .apply(Event::BookInvalid {
            reason: "test-disconnect".into(),
        })
        .unwrap();
    assert_eq!(
        engine.state().official_mark.as_ref().unwrap().price_atoms,
        500
    );
    assert!(engine.state().health.is_none());
    assert!(
        engine
            .apply(Event::OfficialMark(mm_core::facts::OfficialMark {
                price_atoms: 499,
                receive_ns: 20_000_000
            }))
            .is_err()
    );
    let status = mm_core::status::snapshot(engine.state(), 21_000_000).unwrap();
    assert_eq!(status.model_version, Some(2));
    assert!(status.model_fault.is_some());
    assert!(status.unknown_model_errors.contains(&"statistical".into()));
    assert_eq!(status.marked_wealth, Some(1_001_000));
    drop(engine);
    let resumed = Engine::resume(&path, 1_000_000).unwrap();
    assert_eq!(resumed.state().ledger.cash_product_atoms, 1_001_000);
    assert!(resumed.state().continuous_state.is_none());
    assert!(resumed.state().halted.contains("reconciliation_required"));
    drop(resumed);
    std::fs::remove_dir_all(directory).unwrap();
}

fn scheduled_program() -> Program {
    use mm_core::joint::belief_qvi::ScheduledLaw;
    let mut p = program();
    let flow = &mut p.modes[0].flows[0];
    let mark = flow.observations.remove(0);
    let mut empty = mark.clone();
    empty.label = "empty_batch".into();
    empty.kernel = vec![
        vec![constant(3.), constant(0.)],
        vec![constant(0.), constant(1.)],
    ];
    empty.wealth = vec![vec![constant(0.); 2]; 2];
    flow.scheduled = Some(ScheduledLaw {
        interval: 0.02,
        receipt_jitter_seconds: 0.0,
        observations: vec![mark, empty],
    });
    p.numerical.end = 0.04;
    p.maximum_review_seconds = 0.02;
    p
}
#[test]
fn scheduled_batch_is_a_joint_probability_law_with_no_poisson_clock() {
    let p = scheduled_program();
    let model = p.model().unwrap();
    let state = State {
        mode: 0,
        coordinates: vec![0.5],
    };
    let options = Propagation {
        maximum_step: 0.01,
        maximum_steps: 100,
        tolerance: 1e-9,
    };
    let (next, log_probability) = model
        .receive(&state, "keep", 0., 0.02, Some("public_batch"), &options)
        .unwrap();
    assert_eq!(next.coordinates[0], 0.25);
    assert!((log_probability - 0.5_f64.ln()).abs() < 1e-12);
    assert!(model.survive(&state, "keep", 0., 0.02, &options).is_err());
    assert!(
        model
            .receive(&state, "keep", 0., 0.01, Some("public_batch"), &options)
            .is_err()
    );
    assert!(
        model
            .receive(&state, "keep", 0., 0.02, None, &options)
            .is_err()
    );
    assert!(model.flows(0., &state).unwrap().is_empty());
    let actions = model.batches(0., &state).unwrap();
    assert_eq!(actions.len(), 1);
    assert!((actions[0].outcomes.iter().map(|o| o.0 * o.2).sum::<f64>() + 0.5).abs() < 1e-12);
    let artifact = p.compile().unwrap().artifact;
    let decision = artifact
        .value
        .decide(
            &artifact.model,
            0.,
            &state,
            0.02,
            &mm_core::joint::qvi::Gate {
                baseline: &artifact.baseline_action,
                value_bound: None,
                restricted: None,
                gated: None,
                increases_risk: &|_: &str| Ok(false),
                residual_room: f64::INFINITY,
            },
        )
        .unwrap();
    assert!((decision.value + 1.).abs() < 1e-10);
    assert_eq!(decision.next_review, 0.02);
}
#[test]
fn scheduled_batch_rejects_missing_support_and_double_physical_updates() {
    let mut p = scheduled_program();
    p.modes[0].flows[0].hidden_rates[0][1] = constant(1.);
    let model = p.model().unwrap();
    assert!(
        model
            .batches(
                0.,
                &State {
                    mode: 0,
                    coordinates: vec![0.5]
                }
            )
            .is_err()
    );
    let mut p = scheduled_program();
    for mark in &mut p.modes[0].flows[0].scheduled.as_mut().unwrap().observations {
        mark.kernel[1] = vec![constant(0.); 2];
    }
    let model = p.model().unwrap();
    assert!(
        model
            .batches(
                0.,
                &State {
                    mode: 0,
                    coordinates: vec![1.]
                }
            )
            .is_err()
    );
}

#[test]
fn checked_in_observed_program_compiles_without_structural_market_bridge() {
    let program: Program =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    assert!(program.calibration_version.starts_with("synthetic"));
    program.compile().unwrap().artifact.validate().unwrap();
}

#[test]
fn observed_fitting_supports_scheduled_categories_without_arrival_density() {
    use mm_core::joint::{
        numeric::FitOptions,
        observed_training::{self, RateField, Received, Sequence, Transition},
    };
    let mut model = scheduled_program().model().unwrap();
    model.hidden_states = 1;
    let flow = &mut model.modes[0].flows[0];
    flow.hidden_rates = vec![vec![constant(0.)]];
    flow.hidden_wealth = vec![vec![constant(0.)]];
    flow.wealth_rate = vec![constant(0.)];
    for mark in &mut flow.scheduled.as_mut().unwrap().observations {
        mark.kernel = vec![vec![constant(1.)]];
        mark.wealth = vec![vec![constant(0.)]];
    }
    model.modes[0].terminal = vec![constant(0.)];
    let data = vec![Sequence {
        initial: State {
            mode: 0,
            coordinates: vec![0.],
        },
        start: 0.,
        received: (1..=4)
            .map(|i| Received {
                end: i as f64 * 0.02,
                flow: "keep".into(),
                label: Some(
                    if i == 4 {
                        "empty_batch"
                    } else {
                        "public_batch"
                    }
                    .into(),
                ),
                features: vec![],
            })
            .collect(),
        observation: vec![],
        initial_features: vec![],
    }];
    let fitted = observed_training::fit(&observed_training::Request {
        initial: model,
        data,
        parameters: vec![RateField {
            constraint: mm_core::joint::observed_training::Constraint::Nonnegative,
            mode: 0,
            flow: "keep".into(),
            transition: Transition::Scheduled {
                label: "public_batch".into(),
                source: 0,
                destination: 0,
            },
            coefficient: None,
        }],
        propagation: Propagation {
            maximum_step: 0.01,
            maximum_steps: 100,
            tolerance: 1e-9,
        },
        maximum_intervals: 4,
        options: FitOptions {
            iterations: 100,
            initial_step: 0.5,
            parameter_tolerance: 1e-6,
            objective_tolerance: 1e-12,
        },
        ridge: 0.,
        scheduled_pseudocount: 0.,
    })
    .unwrap();
    let weight = fitted.model.modes[0].flows[0]
        .scheduled
        .as_ref()
        .unwrap()
        .observations[0]
        .kernel[0][0]
        .intercept;
    assert!((weight - 3.).abs() < 1e-3);
    assert!(
        (fitted.training_score.log_likelihood - (3. * 0.75_f64.ln() + 0.25_f64.ln())).abs() < 1e-8
    );
}

#[test]
fn unknown_value_error_is_preserved_and_invalid_claims_are_rejected() {
    let mut artifact = program().compile().unwrap().artifact;
    assert!(artifact.has_unknown_value_error());
    use mm_core::joint::qvi::{ErrorSource, ErrorTerm};
    let declared = |money: f64, hash: &str| {
        Some(ErrorTerm {
            money,
            source: ErrorSource::Declared {
                evidence_sha256: hash.into(),
                description: "test-only".into(),
            },
        })
    };
    let hash = "a".repeat(64);
    artifact.value.error.statistical = declared(0.5, &hash);
    artifact.validate().unwrap();
    for invalid in [
        declared(f64::NAN, &hash),
        declared(-0.1, &hash),
        // A declared zero is an unknown written as zero.
        declared(0.0, &hash),
        // No inspectable evidence.
        declared(0.5, ""),
    ] {
        artifact.value.error.statistical = invalid;
        assert!(artifact.validate().is_err());
    }
    // A computed estimate may not claim less than factor * measured change.
    artifact.value.error.statistical = Some(ErrorTerm {
        money: 0.1,
        source: ErrorSource::GridRefinement {
            nodes: 3,
            refined_nodes: 5,
            compared_points: 5,
            observed_change: 0.1,
            factor: 2.0,
        },
    });
    assert!(artifact.validate().is_err());
}

#[test]
fn local_economics_compiler_checks_fill_conservation_and_official_mark_units() {
    use mm_core::joint::{
        compile::{JointWealthAttachment, LocalPath},
        qvi_runtime::Feature,
        wealth::{FillLeg, LinearWealth},
    };
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-connection.json")).unwrap();
    let contract: mm_core::contracts::Contract =
        serde_json::from_value(fixture["contract"].clone()).unwrap();
    let unit = contract
        .notional(contract.units().tick, contract.units().lot)
        .unwrap() as f64
        / 10_f64.powi(i32::from(contract.money_decimals));
    let mut contract = contract;
    // Synthetic fee schedule (maker 0, taker 5 bp); not a venue's rates.
    contract.fee_schedule = Some(
        serde_json::from_value(serde_json::json!({
            "venue": "binance", "instrument": "BTCUSDC", "account": "synthetic",
            "source": "synthetic-only", "version": 1, "effective_ms": 1, "expires_ms": null,
            "maker_fee_millibp": 0, "taker_fee_millibp": 5000,
            "fee_currency": "USDC", "eligible": true, "rounding_scale": 8
        }))
        .unwrap(),
    );
    let mut p = program();
    p.identity = contract.identity.clone();
    p.contract = Some(contract);
    p.dimension = 2;
    p.binding.features = vec![Feature::MarkPrice];
    let c = |v| Affine {
        intercept: v,
        coefficients: vec![0., 0.],
        nonlinear: vec![],
    };
    let flow = &mut p.modes[0].flows[0];
    flow.hidden_rates = vec![vec![c(0.); 2]; 2];
    flow.hidden_wealth = vec![vec![c(0.); 2]; 2];
    flow.drift = vec![c(0.); 2];
    flow.variance = vec![c(0.); 2];
    flow.wealth_rate = vec![c(0.); 2];
    let mark = &mut flow.observations[0];
    mark.kernel = vec![vec![c(0.); 2]; 2];
    mark.wealth = vec![vec![c(0.); 2]; 2];
    mark.reset.scale = vec![1., 1.];
    mark.reset.shift = vec![0., -1.];
    p.modes[0].terminal = vec![c(0.); 2];
    p.joint_wealth = vec![JointWealthAttachment {
        mode: 0,
        flow: "keep".into(),
        label: "public_batch".into(),
        wealth: LinearWealth {
            tick_lot_value: unit,
            mark_axis: 1,
            inventory: vec![vec![0, 1]],
        },
        paths: vec![LocalPath {
            source: 0,
            destination: 1,
            weight: c(2.),
            fills: vec![FillLeg {
                liquidity: Some(mm_core::joint::wealth::Liquidity::Maker),
                price_axis: None,
                fee_rate: None,
                side: 1,
                lots: 1,
                price_ticks: 99.,
                fee: 0.1,
            }],
            settled_cash: 0.,
        }],
    }];
    let model = p.model().unwrap();
    let flows = model
        .flows(
            0.,
            &State {
                mode: 0,
                coordinates: vec![1., 100.],
            },
        )
        .unwrap();
    assert_eq!(flows[0].jumps[0].destination.coordinates[0], 0.);
    assert_eq!(flows[0].jumps[0].destination.coordinates[1], 99.);
    assert!((flows[0].jumps[0].wealth_change + 0.1).abs() < 1e-12);
    let mut invalid = p.clone();
    invalid.joint_wealth[0].paths[0].fills[0].lots = 2;
    assert!(invalid.model().is_err());
    // Fees come from the contract's schedule: a stated rate that differs,
    // a missing role, a negative fixed fee or no schedule are refused.
    let mut invalid = p.clone();
    invalid.joint_wealth[0].paths[0].fills[0].fee_rate = Some(0.0005);
    let refused = invalid.model().unwrap_err();
    assert!(refused.contains("fee schedule"), "{refused}");
    let mut matching = p.clone();
    matching.joint_wealth[0].paths[0].fills[0].liquidity =
        Some(mm_core::joint::wealth::Liquidity::Taker);
    matching.joint_wealth[0].paths[0].fills[0].fee_rate = Some(0.0005);
    matching.model().unwrap();
    let mut invalid = p.clone();
    invalid.joint_wealth[0].paths[0].fills[0].liquidity = None;
    assert!(invalid.model().is_err());
    let mut invalid = p.clone();
    invalid.joint_wealth[0].paths[0].fills[0].fee = -0.1;
    assert!(invalid.model().is_err());
    let mut invalid = p.clone();
    invalid.contract.as_mut().unwrap().fee_schedule = None;
    assert!(invalid.model().is_err());
    let mut invalid = p.clone();
    invalid.joint_wealth[0].wealth.tick_lot_value *= 10.;
    assert!(invalid.model().is_err());
    let mut invalid = p;
    invalid.binding.features[0] = Feature::Reference;
    assert!(invalid.model().is_err());
}

#[test]
fn unified_model_tool_compiles_fits_and_refuses_overwrite_or_oversized_input() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("core-model-tool-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let program = directory.join("program.json");
    let job = directory.join("fit.json");
    let artifact = directory.join("artifact.json");
    let fit = directory.join("fitted.json");
    std::fs::write(
        &program,
        include_bytes!("../../../examples/observed-local-model.json"),
    )
    .unwrap();
    std::fs::write(
        &job,
        include_bytes!("../../../examples/fit-observed-local.json"),
    )
    .unwrap();
    let run = |mode: &str, input: &std::path::Path, output: &std::path::Path, limit: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_core-model"))
            .args([
                mode,
                input.to_str().unwrap(),
                output.to_str().unwrap(),
                limit,
            ])
            .output()
            .unwrap()
    };
    let result = run("compile", &program, &artifact, "1000000");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let original = std::fs::read(&artifact).unwrap();
    let compiled: mm_core::joint::compile::Compiled = serde_json::from_slice(&original).unwrap();
    compiled.artifact.validate().unwrap();
    assert!(
        !run("compile", &program, &artifact, "1000000")
            .status
            .success()
    );
    assert_eq!(std::fs::read(&artifact).unwrap(), original);
    let result = run("job", &job, &fit, "1000000");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let fitted: mm_core::joint::observed_training::Fitted =
        serde_json::from_slice(&std::fs::read(&fit).unwrap()).unwrap();
    assert!(
        (fitted.model.modes[0].flows[0].observations[0].kernel[0][0].intercept - 1.6).abs() < 1e-4
    );
    let refused = directory.join("oversized.json");
    assert!(!run("job", &job, &refused, "16").status.success());
    assert!(!refused.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&artifact).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn dynamic_execution_price_and_proportional_fee_obey_self_financing_identity() {
    use mm_core::joint::wealth::{FillLeg, LinearWealth};
    let wealth = LinearWealth {
        tick_lot_value: 1.,
        mark_axis: 0,
        inventory: vec![vec![0, 1]],
    };
    let mark_after = Affine {
        intercept: 1.,
        coefficients: vec![1., 0.],
        nonlinear: vec![],
    };
    let fill = FillLeg {
        liquidity: None,
        side: 1,
        lots: 1,
        price_ticks: 0.,
        price_axis: Some(1),
        fee: 0.1,
        fee_rate: Some(0.01),
    };
    let reward = wealth
        .transition_affine(2, (0, 0), (0, 1), &mark_after, &[fill], 0.)
        .unwrap();
    assert!((reward.at(&[100., 98.]).unwrap() - 1.92).abs() < 1e-12);
    assert!((reward.at(&[200., 198.]).unwrap() - 0.92).abs() < 1e-12);
}

#[test]
fn inhibitory_queue_feedback_is_fitted_without_allowing_negative_event_intensity() {
    use mm_core::joint::observed_training::{self, Constraint, Request};
    let value: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/fit-observed-local.json")).unwrap();
    let mut request: Request =
        serde_json::from_value(value["fit_observed"]["request"].clone()).unwrap();
    let kernel = &mut request.initial.modes[0].flows[0].observations[0].kernel[0][0];
    kernel.intercept = 3.;
    kernel.coefficients[0] = -0.5;
    request.data[0].initial.coordinates[0] = 1.;
    request.parameters[0].coefficient = Some(0);
    request.parameters[0].constraint = Constraint::Signed;
    let fitted = observed_training::fit(&request).unwrap();
    let kernel = &fitted.model.modes[0].flows[0].observations[0].kernel[0][0];
    assert!((kernel.coefficients[0] + 1.4).abs() < 1e-4);
    assert!((kernel.at(&[1.]).unwrap() - 1.6).abs() < 1e-4);
    let mut duplicate = request.parameters[0].clone();
    duplicate.constraint = Constraint::Nonnegative;
    request.parameters.push(duplicate);
    assert!(observed_training::fit(&request).is_err());
}

/// One hidden state, scheduled labels public/empty/rare with kernel weights
/// W (intercepts), batch probabilities P_e = W_e / sum W. Data: three public
/// batches and one empty one.
fn scheduled_three_labels() -> (
    mm_core::joint::belief_qvi::Model,
    Vec<mm_core::joint::observed_training::Sequence>,
) {
    use mm_core::joint::observed_training::{Received, Sequence};
    let mut model = scheduled_program().model().unwrap();
    model.hidden_states = 1;
    let flow = &mut model.modes[0].flows[0];
    flow.hidden_rates = vec![vec![constant(0.)]];
    flow.hidden_wealth = vec![vec![constant(0.)]];
    flow.wealth_rate = vec![constant(0.)];
    let law = flow.scheduled.as_mut().unwrap();
    for mark in &mut law.observations {
        mark.kernel = vec![vec![constant(1.)]];
        mark.wealth = vec![vec![constant(0.)]];
    }
    let mut rare = law.observations[1].clone();
    rare.label = "rare_batch".into();
    law.observations.push(rare);
    model.modes[0].terminal = vec![constant(0.)];
    let data = vec![Sequence {
        initial: State {
            mode: 0,
            coordinates: vec![0.],
        },
        start: 0.,
        received: (1..=4)
            .map(|i| Received {
                end: i as f64 * 0.02,
                flow: "keep".into(),
                label: Some(
                    if i == 4 {
                        "empty_batch"
                    } else {
                        "public_batch"
                    }
                    .into(),
                ),
                features: vec![],
            })
            .collect(),
        observation: vec![],
        initial_features: vec![],
    }];
    (model, data)
}
fn scheduled_field(label: &str) -> mm_core::joint::observed_training::RateField {
    use mm_core::joint::observed_training::{Constraint, RateField, Transition};
    RateField {
        constraint: Constraint::Nonnegative,
        mode: 0,
        flow: "keep".into(),
        transition: Transition::Scheduled {
            label: label.into(),
            source: 0,
            destination: 0,
        },
        coefficient: None,
    }
}
fn scheduled_request(fields: &[&str], ridge: f64) -> mm_core::joint::observed_training::Request {
    use mm_core::joint::{numeric::FitOptions, observed_training::Request};
    let (model, data) = scheduled_three_labels();
    Request {
        initial: model,
        data,
        parameters: fields.iter().map(|l| scheduled_field(l)).collect(),
        propagation: Propagation {
            maximum_step: 0.01,
            maximum_steps: 100,
            tolerance: 1e-9,
        },
        maximum_intervals: 4,
        options: FitOptions {
            iterations: 400,
            initial_step: 0.5,
            parameter_tolerance: 1e-7,
            objective_tolerance: 1e-14,
        },
        ridge,
        scheduled_pseudocount: 0.,
    }
}
fn weight(fitted: &mm_core::joint::observed_training::Fitted, label: &str) -> f64 {
    fitted.model.modes[0].flows[0]
        .scheduled
        .as_ref()
        .unwrap()
        .observations
        .iter()
        .find(|m| m.label == label)
        .unwrap()
        .kernel[0][0]
        .intercept
}

/// The scheduled likelihood depends on W only through P_e = W_e / sum W,
/// so a ridge on W shrinks the free weight toward zero relative to the
/// fixed reference (and with a fully free row has no minimiser at all). A
/// ridge must not act on scheduled weights: with `empty` fixed at 1 and
/// `rare` fixed at 1, the MLE of the public weight is 3 * 2 = 6 from
/// P(public) = 3/4 = W / (W + 2), regardless of the ridge.
#[test]
fn ridge_does_not_shrink_scheduled_batch_probabilities() {
    let fitted =
        mm_core::joint::observed_training::fit(&scheduled_request(&["public_batch"], 10.0))
            .unwrap();
    assert!(
        (weight(&fitted, "public_batch") - 6.0).abs() < 1e-2,
        "{}",
        weight(&fitted, "public_batch")
    );
}

/// Dirichlet smoothing on the batch probabilities: alpha = 1 adds one
/// pseudo-observation of every label, so with `empty` fixed at W = 1 the MAP
/// is P = (3+1, 1+1, 0+1)/7, i.e. W_public = 2, W_rare = 0.5, instead of the
/// unsmoothed W_rare = 0 (an impossible batch the moment it occurs). A row
/// with every weight free has no identified scale and is refused.
#[test]
fn scheduled_labels_are_smoothed_by_pseudo_counts_and_free_rows_refused() {
    let mut request = scheduled_request(&["public_batch", "rare_batch"], 0.0);
    request.scheduled_pseudocount = 1.0;
    let fitted = mm_core::joint::observed_training::fit(&request).unwrap();
    assert!((weight(&fitted, "public_batch") - 2.0).abs() < 1e-2);
    assert!((weight(&fitted, "rare_batch") - 0.5).abs() < 1e-2);
    let all = scheduled_request(&["public_batch", "empty_batch", "rare_batch"], 1.0);
    assert!(mm_core::joint::observed_training::fit(&all).is_err());
}

/// Review #9 on the program fitting path (fitting::fit_program): the
/// scheduled likelihood depends on batch weights only through
/// P_e(i) = W_e,i / sum_e' W_e',i, so a ridge on those weights shrinks the
/// fitted label probabilities toward zero instead of acting on an
/// identified scale. With one reference weight (empty) fixed, the fitted
/// public weight must not depend on the ridge, and a row whose every weight
/// is free must be refused.
#[test]
fn program_fit_does_not_ridge_scheduled_batch_weights() {
    use mm_core::joint::{
        fitting::{ProgramFitRequest, fit_program},
        numeric::FitOptions,
        observed_training::{Received, Sequence},
    };
    let mut program = scheduled_program();
    program.numerical.end = 1.0;
    let data = vec![Sequence {
        initial: State {
            mode: 0,
            coordinates: vec![0.5],
        },
        start: 0.,
        received: (1..=8)
            .map(|i| Received {
                end: i as f64 * 0.02,
                flow: "keep".into(),
                label: Some(
                    if i % 4 == 0 {
                        "empty_batch"
                    } else {
                        "public_batch"
                    }
                    .into(),
                ),
                features: vec![],
            })
            .collect(),
        observation: vec![],
        initial_features: vec![],
    }];
    let request = |fields: &[&str], ridge: f64| ProgramFitRequest {
        program: program.clone(),
        data: data.clone(),
        parameters: fields.iter().map(|l| scheduled_field(l)).collect(),
        propagation: Propagation {
            maximum_step: 0.01,
            maximum_steps: 100,
            tolerance: 1e-9,
        },
        maximum_intervals: 8,
        split_time: None,
        options: FitOptions {
            iterations: 400,
            initial_step: 0.5,
            parameter_tolerance: 1e-7,
            objective_tolerance: 1e-14,
        },
        ridge,
        holdout_fraction: 0.25,
    };
    let public = |ridge: f64| {
        let fit = fit_program(&request(&["public_batch"], ridge)).unwrap();
        fit.program.modes[0].flows[0]
            .scheduled
            .as_ref()
            .unwrap()
            .observations
            .iter()
            .find(|m| m.label == "public_batch")
            .unwrap()
            .kernel[0][0]
            .intercept
    };
    let (free, ridged) = (public(0.0), public(10.0));
    assert!(free > 0.0);
    assert!(
        (free - ridged).abs() < 1e-9 * free.max(1.0),
        "ridge moved P: {free} vs {ridged}"
    );
    // Every weight of source row 0 (both labels, both destinations) free.
    let mut all = request(&[], 1.0);
    for label in ["public_batch", "empty_batch"] {
        for destination in 0..2 {
            let mut f = scheduled_field(label);
            f.transition = mm_core::joint::observed_training::Transition::Scheduled {
                label: label.into(),
                source: 0,
                destination,
            };
            all.parameters.push(f);
        }
    }
    let e = fit_program(&all).unwrap_err();
    assert!(e.contains("not identified"), "{e}");
}
