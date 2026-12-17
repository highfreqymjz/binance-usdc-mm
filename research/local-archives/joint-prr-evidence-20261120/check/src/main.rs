use mm_core::joint::{belief_qvi::*, controller::Identity, parametric::CatalogMode, qvi::State};
use mm_core::joint::qvi::cell_enclosure::Interval;
fn field(value: f64) -> Affine {
    Affine { intercept: value, coefficients: vec![0.0], nonlinear: vec![] }
}
fn count_distribution(cohorts: &[UnnotifiedPublic]) -> Vec<f64> {
    let mut masses = vec![1.0];
    for cohort in cohorts {
        let p = f64::from_bits(cohort.presence_bits);
        for _ in 0..cohort.count {
            let mut next = vec![0.0; masses.len() + 1];
            for (n, mass) in masses.into_iter().enumerate() {
                next[n] += mass * (1.0 - p);
                next[n + 1] += mass * p;
            }
            masses = next;
        }
    }
    masses
}
fn main() {
    for odds in [0.0, f64::from_bits(1), 1e-10, 0.5, 1.0, 2.0, 1e10, f64::MAX] {
        let projection = JointSupportProjection { upper_odds: Some(odds), public_count_ceiling: Some(0) };
        let upper = projection.probability_upper().unwrap();
        let reference = if odds <= 1.0 { odds / (1.0 + odds) } else { 1.0 - 1.0 / (1.0 + odds) };
        assert!(upper >= reference && upper <= 1.0, "odds={odds}, upper={upper}");
    }
    let mut model = Model {
        execution_hash: None,
        identity: Identity { venue: "proof".into(), account: "proof".into(), instrument: "proof".into(), settlement_currency: "USDC".into(), rules_version: 1, model_version: 1, mandate_version: 1 },
        feature_version: "f".into(), observation_version: "o".into(), calibration_version: "c".into(),
        hidden_states: 1, hypotheses: vec![], dimension: 1, risk_budgets: vec![], truncated_axes: vec![],
        modes: vec![Mode { resource_rank: 1, interventions: vec![], terminal: vec![field(0.0)], resolved_boundary: None,
            flows: vec![FlowSpec { scheduled: None, id: "wait".into(), hidden_rates: vec![vec![field(0.0)]], hidden_wealth: vec![vec![field(0.0)]], drift: vec![field(0.0)], variance: vec![field(0.0)], factors: vec![], wealth_rate: vec![field(0.0)], observations: vec![] }] }],
    };
    let mut law = JointLaw { schema: JOINT_LAW_SCHEMA, maximum_sweep_jump_error: 0.01, sweep_marks: vec![], path_risk: None, command_activations: vec![], local_execution: vec![], order_price_fields: vec![vec![]], command_price_fields: vec![vec![]], cache: Default::default(), lot_atoms: 1,
        catalog: vec![CatalogMode { name: "empty".into(), signature: "empty".into(), inventory_lots: 0, commands: vec![], sides: vec![] }],
        other_events: vec![], interventions: vec![], request_headroom_axis: None, maximum_branches: 2, maximum_pending: 10, maximum_observations: 100,
        delivery: NotificationLaw { private_echo_policy: PrivateEchoPolicy::Reject, evidence_sha256: "a".repeat(64), physical_calibration_sha256: "b".repeat(64), private_sizes: vec![NotificationSize { quantity_atoms: None, weight: 1.0 }], hypotheses: vec![NotificationPhases { initial: vec![1.0], transitions: vec![vec![0.0]], public_rates: vec![3.0], private_rates: vec![4.0] }] }, events: vec![] };
    model.modes[0].flows[0].observations.push(MarkedObservation {
        label: "physical".into(), kernel: vec![vec![field(0.0)]], wealth: vec![vec![field(0.0)]],
        reset: Reset { mode: 0, scale: vec![1.0], shift: vec![0.0], couplings: vec![] }
    });
    law.events.push(PhysicalEventBinding { sweep: None, price_guard: vec![], mode: 0, flow: "wait".into(), label: "physical".into(), public_label: Some("trade".into()), completion: None, fill_legs: vec![], destination_slots: vec![], destination_commands: vec![], effect_guard: vec![], priority_guard: vec![] });
    let mut prior = model.joint_prior(&law, State { mode: 0, coordinates: vec![8.0] }, ThetaMeasure::new(vec![1.0]).unwrap(), None, 0.0,
        JointExecutionInitial { order_keys: vec![], commands: vec![], command_effects: vec![], order_priority: vec![], next_priority: 0 }).unwrap();
    let options = Propagation { maximum_step: 0.01, maximum_steps: 100, tolerance: 1e-9 };
    let mut a = prior.branches[0].clone();
    a.mass = 0.25;
    a.accrued_wealth = -10.0;
    a.accrued_wealth_bounds = Interval::point(-10.0);
    let mut b = a.clone(); b.mass = 0.75; b.accrued_wealth = 14.0; b.accrued_wealth_bounds = Interval::point(14.0);
    prior.branches = vec![a, b].into();
    // The production accumulator merges additive histories of one point law.
    let result = model.joint_unobserved(&law, &prior, "wait", 0.01, &options).unwrap();
    assert_eq!(result.posterior.branches.len(), 1);
    assert_eq!(result.expected_wealth, 8.0);
    assert!(result.posterior.branches[0].wealth_is_mean);
    assert_eq!(result.posterior.branches[0].mass, 1.0);
    let restored: JointPosterior = serde_json::from_str(&serde_json::to_string(&result.posterior).unwrap()).unwrap();
    assert_eq!(restored.branches[0].accrued_wealth, 8.0);
    // The stationary CME uses the same production posterior.
    law.maximum_branches = 100;
    let kernel = JointKernel { model: &model, law: &law, propagation: &options, maximum_review_seconds: 1.0,
        observation: JointObservationMap { source_axes: vec![], clock_axes: vec![], direct_axes: vec![], order_relative_axes: vec![], quote_edges: vec![] }, mark_wealth: None };
    let fsp = kernel.conditional_cme_fsp(&restored, "wait", 0.5, 100, 64).unwrap().unwrap();
    assert!(fsp.conditional_expectation_bound(Interval::point(8.0), |_| Ok(Interval::point(0.0))).unwrap().is_none());
    let value = fsp.conditional_value_bound(Interval::point(8.0), |_| Ok(Interval::point(0.0))).unwrap().unwrap();
    assert!(value.lower <= 8.0 && value.upper >= 8.0);
    let arrival = fsp.arrival_probability_bound().unwrap(); assert_eq!(arrival, Interval::point(0.0));
    let mut receipt_prior = restored.clone();
    receipt_prior.time = 0.0;
    receipt_prior.branches[0].unnotified.push(UnnotifiedPublic { label: "trade".into(), sweep: None, count: 3, presence_bits: 1.0f64.to_bits() });
    let killed = kernel.conditional_cme_fsp(&receipt_prior, "wait", 0.2, 100, 64).unwrap().unwrap();
    let arrival = killed.arrival_probability_bound().unwrap();
    let reference = -(-1.8f64).exp_m1();
    assert!(arrival.lower <= reference && arrival.upper >= reference, "{arrival:?} vs {reference}");
    let receipt = JointObservation::NoMessage { receive_ns: 200_000_000, coverage_complete: true };
    let production = kernel.condition_received(&receipt_prior, "wait", &receipt, 0, 0, &[]).unwrap();
    assert_eq!(production.posterior.time, 0.2);
    assert_eq!(production.posterior.branches.len(), 1);
    assert!((production.log_likelihood + 1.8).abs() < 1e-10);
    assert!(production.operator_error.transition.unwrap() < 1e-7);
    assert!(production.operator_error.observation_likelihood.unwrap() < 1e-7);
    assert!(!production.operator_error.certified);
    assert!((production.log_likelihood.exp() - (-1.8f64).exp()).abs() <= production.operator_error.observation_likelihood.unwrap());
    assert!(production.posterior.branches[0].accrued_wealth_bounds.lower <= 8.0);
    assert!(production.posterior.branches[0].accrued_wealth_bounds.upper >= 8.0);
    let mut gap_prior = restored.clone();
    gap_prior.branches[0].unnotified.push(UnnotifiedPublic { label: "trade".into(), sweep: None, count: 100, presence_bits: 1.0f64.to_bits() });
    let gap = model.joint_unobserved(&law, &gap_prior, "wait", 0.02, &options).unwrap();
    assert_eq!(gap.posterior.branches.len(), 1);
    let cohort = &gap.posterior.branches[0].unnotified[0];
    assert_eq!(cohort.count, 100);
    assert!((f64::from_bits(cohort.presence_bits) - (-0.03f64).exp()).abs() < 1e-15);
    let silence = model.joint_survive(&law, &gap.posterior, "wait", 0.03, &options).unwrap();
    let p = (-0.03f64).exp();
    let reference = 100.0 * (1.0 - p + p * (-0.03f64).exp()).ln();
    assert!((silence.log_likelihood - reference).abs() < 1e-12);
    assert_eq!(silence.posterior.branches.len(), 1);
    let mut immigration = model.clone();
    immigration.modes[0].flows[0].observations[0].kernel[0][0] = field(2.0);
    let immigration_kernel = JointKernel { model: &immigration, law: &law, propagation: &options, maximum_review_seconds: 1.0, observation: kernel.observation.clone(), mark_wealth: None };
    let immigration_fsp = immigration_kernel.conditional_cme_fsp(&receipt_prior, "wait", 0.2, 8, 100).unwrap().unwrap();
    let survival_reference = (-1.8f64 - 2.0 * (0.2 - (1.0 - (-0.6f64).exp()) / 3.0)).exp();
    let immigration_arrival = immigration_fsp.arrival_probability_bound().unwrap();
    assert!(immigration_arrival.lower <= 1.0 - survival_reference && immigration_arrival.upper >= 1.0 - survival_reference,
        "immigration {immigration_arrival:?}, reference={}", 1.0 - survival_reference);
    assert!(immigration_fsp.escaped.upper > 0.0);
    let retained_no_birth = immigration_fsp.conditional_probability_bound(|state| state.unnotified[0].count == 3).unwrap().unwrap();
    let conditional_no_birth = (-2.0 * (1.0 - (-0.6f64).exp()) / 3.0).exp();
    assert!(retained_no_birth.lower <= conditional_no_birth && retained_no_birth.upper >= conditional_no_birth);
    // Stiff propagation exercises exact dyadic semigroup subdivision.
    let mut stiff_prior = receipt_prior.clone();
    stiff_prior.branches[0].unnotified[0].count = 1;
    let mut stiff_law = law.clone();
    stiff_law.delivery.hypotheses[0].public_rates[0] = 1000.0;
    let stiff_kernel = JointKernel { law: &stiff_law, model: &model, propagation: &options, maximum_review_seconds: 1.0, observation: kernel.observation.clone(), mark_wealth: None };
    let stiff = stiff_kernel.conditional_cme_fsp(&stiff_prior, "wait", 1.0, 2, 100).unwrap().unwrap();
    let stiff_arrival = stiff.arrival_probability_bound().unwrap();
    assert!(stiff_arrival.lower > 0.99999 && stiff_arrival.upper == 1.0);
    assert!(stiff.poisson_tail_upper < 1e-6);
    println!("stationary filtering errors {:?}, immigration escape {:?}, stiff tail {}", production.operator_error, immigration_fsp.escaped, stiff.poisson_tail_upper);
    let mut two = model.clone();
    two.hidden_states = 2;
    two.dimension = 2;
    let zero = Affine { intercept: 0.0, coefficients: vec![0.0; 2], nonlinear: vec![] };
    let mut one = zero.clone(); one.intercept = 1.0;
    two.modes[0].terminal = vec![zero.clone(); 2];
    let f = &mut two.modes[0].flows[0];
    f.hidden_rates = vec![vec![zero.clone(), one.clone()], vec![one.clone(), zero.clone()]];
    f.hidden_wealth = f.hidden_rates.clone();
    f.drift = vec![zero.clone(); 2];
    f.variance = vec![zero.clone(); 2];
    f.wealth_rate = vec![zero.clone(); 2];
    f.observations[0].kernel = vec![vec![zero.clone(); 2]; 2];
    f.observations[0].wealth = vec![vec![zero; 2]; 2];
    f.observations[0].reset.scale = vec![1.0; 2];
    f.observations[0].reset.shift = vec![0.0; 2];
    let mut two_law = law.clone();
    two_law.maximum_branches = 2;
    two_law.delivery.hypotheses.push(two_law.delivery.hypotheses[0].clone());
    let two_prior = two.joint_prior(&two_law, State { mode: 0, coordinates: vec![1.0, 8.0] }, ThetaMeasure::new(vec![1.0, 0.0]).unwrap(), None, 0.0,
        JointExecutionInitial { order_keys: vec![], commands: vec![], command_effects: vec![], order_priority: vec![], next_priority: 0 }).unwrap();
    let mut first_hit_model = two.clone();
    for row in &mut first_hit_model.modes[0].flows[0].hidden_wealth {
        for field in row { field.intercept = 0.0; }
    }
    let first_hit_kernel = JointKernel { model: &first_hit_model, law: &two_law, propagation: &options,
        maximum_review_seconds: 1.0, observation: kernel.observation.clone(), mark_wealth: None };
    let first_hit = first_hit_kernel.conditional_cme_first_hit(&two_prior, "wait", 0.2, 2, 64,
        "hidden-state-one-v1", |state| state.theta.masses[1] > 0.0).unwrap().unwrap();
    let first_hit_bound = first_hit.probability_bound().unwrap();
    let reference = -(-0.2f64).exp_m1();
    assert!(first_hit_bound.lower <= reference && first_hit_bound.upper >= reference);
    let endpoint_one = (1.0 - (-0.4f64).exp()) * 0.5;
    assert!(first_hit_bound.lower > endpoint_one);
    let reward = two.joint_unobserved(&two_law, &two_prior, "wait", 0.02, &options).unwrap();
    assert_eq!(reward.posterior.branches.len(), 2);
    assert!((reward.expected_wealth - 0.02).abs() < 1e-15);
    assert!(reward.posterior.branches.iter().any(|branch| branch.wealth_is_mean));
    println!("PASS posterior mass, additive reward mean, two-state reward cycle at capacity two, persisted blocks, exact-payoff guard, reward enclosures, stationary production filtering, immigration FSP bounds, stiff semigroup, conditional value, zero-hazard CME, extreme odds");
    // Exercise persisted PGFs through the actual selected-action entry point.
    let mut pgf_law = law.clone();
    pgf_law.maximum_branches = 8192;
    pgf_law.maximum_observations = 1024;
    pgf_law.sweep_marks = vec![mm_core::joint::hawkes::MarkLaw {
        bins: vec![mm_core::joint::hawkes::MarkBin { lower: 1, upper: 1, offset: 0, probability: 0.5 }],
        tail_start: 2, tail_probability: 0.5, tail_success: 0.5, tail_offset: 0,
    }];
    let sweep = SweepQuantity { channel: 0, side: 1, lower: 1, upper: None };
    pgf_law.events[0].sweep = Some(sweep);
    pgf_law.events[0].flow = "birth".into();
    let mut pgf_model = model.clone();
    let mut birth_flow = pgf_model.modes[0].flows[0].clone();
    birth_flow.id = "birth".into();
    let mut row = field(0.0);
    row.nonlinear = vec![Nonlinear::HawkesMark {
        weight: 1.0,
        parameters: Box::new(mm_core::joint::hawkes::Parameters {
            beta: vec![0.001], excitation: vec![vec![vec![0.0]]],
            channels: vec![mm_core::joint::hawkes::Channel { kind: mm_core::joint::hawkes::EventKind::ConsumeAsk,
                cap: 1.0, weights: vec![0.0], mark_scale: 1.0, marks: pgf_law.sweep_marks[0].clone() }],
        }),
        features: vec![field(1.0)], memory_axes: vec![vec![0]], channel: 0, mark: None,
        context: mm_core::joint::hawkes::MarkContext { bounds: vec![None] },
    }];
    birth_flow.observations[0].kernel = vec![vec![row]];
    birth_flow.observations[0].reset.shift[0] = 0.00075;
    pgf_model.modes[0].flows[0].observations.clear();
    pgf_model.modes[0].flows.push(birth_flow);
    for flow in &mut pgf_model.modes[0].flows { flow.drift[0].coefficients[0] = -0.001; }
    pgf_model.validate().unwrap();
    pgf_law.validate(&pgf_model).unwrap();
    let mut observation = kernel.observation.clone();
    observation.source_axes.push(JointSourceAxes { label: "public:trade".into(), axes: vec![] });
    let pgf_kernel = JointKernel { model: &pgf_model, law: &pgf_law, observation, ..kernel };
    for factors in [2usize, 4, 8, 16] {
        let mut input = restored.clone();
        input.time = 0.0;
        input.branches[0].unnotified = (0..factors).map(|i| UnnotifiedPublic {
            label: "trade".into(), sweep: Some(sweep), count: 1,
            presence_bits: (0.1 + 0.8 * (i as f64 + 1.0) / (factors as f64 + 1.0)).to_bits(),
        }).collect();
        let json = serde_json::to_string(&input).unwrap();
        let input: JointPosterior = serde_json::from_str(&json).unwrap();
        let now = std::time::Instant::now();
        let action = pgf_kernel.selected_action(input.time, 0.01, &input, "wait").unwrap();
        let elapsed = now.elapsed();
        let survival: f64 = input.branches[0].unnotified.iter().map(|u| {
            let p = f64::from_bits(u.presence_bits);
            1.0 - p * -(-0.03f64).exp_m1()
        }).product();
        let silent = action.outcomes.iter().find(|o| o.state.branches.iter().all(|b| b.unnotified.len() == factors)).unwrap();
        assert!((silent.probability - survival).abs() < 2e-14);
        let arrival: f64 = action.outcomes.iter().filter(|o| o.state.branches.iter().any(|b| b.unnotified.len() != factors)).map(|o| o.probability).sum();
        assert!((arrival - (1.0 - survival)).abs() < 2e-14);

        let initial_counts = count_distribution(&input.branches[0].unnotified);
        let mut arrival_counts = vec![0.0; factors];
        let mut silent_counts = vec![0.0; factors + 1];
        for outcome in &action.outcomes {
            for branch in &outcome.state.branches {
                let is_silent = branch.unnotified.len() == factors;
                let target = if is_silent { &mut silent_counts } else { &mut arrival_counts };
                for (n, p) in count_distribution(&branch.unnotified).into_iter().enumerate() {
                    target[n] += outcome.probability * branch.mass * p;
                }
            }
        }
        let mut posterior_error: f64 = 0.0;
        let mut posterior_relative_error: f64 = 0.0;
        for (n, mass) in initial_counts.into_iter().enumerate() {
            let survival_n = (-0.03 * n as f64).exp();
            posterior_error = posterior_error.max((silent_counts[n] - mass * survival_n).abs());
            if n > 0 {
                let expected = mass * -(-0.03 * n as f64).exp_m1();
                let difference = (arrival_counts[n - 1] - expected).abs();
                posterior_error = posterior_error.max(difference);
                posterior_relative_error = posterior_relative_error.max(difference / expected);
                assert!(difference <= 2e-13 * expected.max(1e-20));
            }
        }
        assert!(posterior_error < 2e-14);
        let total_mass: f64 = action.outcomes.iter().map(|outcome| outcome.probability).sum();
        let mass_error = (total_mass - 1.0).abs();
        assert!(mass_error < 2e-14);
        println!("PGF full remaining-count posterior max_absolute_error={posterior_error:.3e} max_arrival_relative_error={posterior_relative_error:.3e} mass_conservation_error={mass_error:.3e}");
        let peak = action.outcomes.iter().map(|o| o.state.branches.len()).max().unwrap();
        assert!(peak <= factors * factors.div_ceil(2));
        println!("PGF factors={factors} input_atoms={} bytes={} outcomes={} peak_atoms={peak} elapsed_us={} absolute_error={:.3e}",
            input.branches.len(), json.len(), action.outcomes.len(), elapsed.as_micros(), (arrival - (1.0 - survival)).abs());
        // Exact public receipt size biases by sum(n_i p_i), then removes
        // one trial from the responsible cohort. No count combinations.
        let receipt = JointObservation::Public {
            identity: ObservationIdentity { source: "trade".into(), epoch: 1, sequence: 1, receive_ns: 1, evidence_sha256: "c".repeat(64) },
            label: "trade".into(),
            trade: mm_core::facts::PublicTrade { trade_id: 1, side: 1, price: 8, quantity: 1, receive_ns: 1, trade_ids: Some((1, 1)) },
        };
        let posterior = pgf_kernel.condition_received(&input, "wait", &receipt, 1, 0, &[]).unwrap();
        assert_eq!(posterior.posterior.branches.len(), 1);
        let expected_density = 1.5 * input.branches[0].unnotified.iter().map(|u| f64::from_bits(u.presence_bits)).sum::<f64>();
        assert!((posterior.log_likelihood.exp() - expected_density).abs() < 2e-13);
        assert!(posterior.posterior.branches.iter().all(|b| b.unnotified.len() == factors - 1));
        if factors == 16 {
            let mut repeated = posterior.posterior;
            for sequence in 2..=16u64 {
                let next_receipt = JointObservation::Public {
                    identity: ObservationIdentity { source: "trade".into(), epoch: 1, sequence, receive_ns: 1, evidence_sha256: "c".repeat(64) },
                    label: "trade".into(), trade: mm_core::facts::PublicTrade { trade_id: sequence, side: 1, price: 8, quantity: 1, receive_ns: 1, trade_ids: Some((sequence, sequence)) },
                };
                repeated = pgf_kernel.condition_received(&repeated, "wait", &next_receipt, 1, 0, &[]).unwrap().posterior;
                assert_eq!(repeated.branches.len(), 1);
                assert_eq!(repeated.branches[0].unnotified.len(), 16 - sequence as usize);
            }
            println!("PASS 16 successive anonymous public receipts retain one physical atom through the empty count law");
        }

    }
    // Correlated physical mixture must remain a mixture of joint PGFs.
    let mut correlated = restored.clone();
    let mut low = correlated.branches[0].clone();
    low.mass = 0.5;
    low.unnotified = vec![UnnotifiedPublic { label: "trade".into(), sweep: Some(sweep), count: 2, presence_bits: 0.1f64.to_bits() }];
    let mut high = low.clone(); high.unnotified[0].presence_bits = 0.9f64.to_bits();
    correlated.branches = vec![low, high].into();
    let correlation_action = pgf_kernel.selected_action(correlated.time, 0.01, &correlated, "wait").unwrap();
    let survival = correlation_action.outcomes.iter().find(|o| o.state.branches.iter().all(|b| b.unnotified[0].count == 2)).unwrap().probability;
    let delivery = -(-0.03f64).exp_m1();
    let reference = 0.5 * (1.0 - 0.1 * delivery).powi(2) + 0.5 * (1.0 - 0.9 * delivery).powi(2);
    let product_marginals = (1.0 - 0.5 * delivery).powi(2);
    assert!((survival - reference).abs() < 2e-14);
    assert!((survival - product_marginals).abs() > 1e-5);
    println!("PASS correlated joint PGF mixture, persisted 2/4/8/16-factor production first-arrival and exact public-receipt posterior");

    let mut huge = correlated.clone();
    huge.branches = vec![huge.branches[0].clone()].into();
    huge.branches[0].mass = 1.0;
    huge.branches[0].unnotified[0].count = 1_000_000_000;
    let started = std::time::Instant::now();
    let refusal = pgf_kernel.selected_action(huge.time, 1e-9, &huge, "wait").unwrap_err();
    assert!(refusal.contains(mm_core::joint::qvi::COMPUTE_DEADLINE));
    println!("large-count explicit budget refusal elapsed_us={}", started.elapsed().as_micros());
    for count in [1u32, 100, 1_000_000_000] {
        for p in [1e-8f64, 0.3, 1.0 - 1e-8] {
            let mut input = restored.clone();
            input.time = 0.0;
            input.branches[0].unnotified = vec![UnnotifiedPublic { label: "trade".into(), sweep: None, count, presence_bits: p.to_bits() }];
            let duration = 1e-8;
            let expected = f64::from(count) * (-p * -(-3.0f64 * duration).exp_m1()).ln_1p();
            let actual = model.joint_survive(&law, &input, "wait", duration, &options).unwrap();
            assert!((actual.log_likelihood - expected).abs() < 1e-12 * expected.abs().max(1.0));
            assert_eq!(actual.posterior.branches.len(), 1);
            assert_eq!(actual.posterior.branches[0].unnotified[0].count, count);
        }
    }
    println!("PASS short-interval log survival at counts 1/100/1e9, rare and nearly certain presence, explicit large-count first-arrival budget refusal");

    // Joint hidden cause and unequal delivery rates, with the same physical law.
    let zero2 = Affine { intercept: 0.0, coefficients: vec![0.0; 2], nonlinear: vec![] };
    let mut theta_model = two.clone();
    theta_model.modes[0].flows.clear();
    for original in &pgf_model.modes[0].flows {
        let mut flow = original.clone();
        flow.hidden_rates = vec![vec![zero2.clone(); 2]; 2];
        flow.hidden_wealth = flow.hidden_rates.clone();
        flow.drift = vec![zero2.clone(); 2];
        flow.drift[1].coefficients[1] = -0.001;
        flow.variance = vec![zero2.clone(); 2];
        flow.wealth_rate = vec![zero2.clone(); 2];
        if let Some(mark) = flow.observations.first_mut() {
            let mut row = mark.kernel[0][0].clone();
            row.coefficients = vec![0.0; 2];
            if let Nonlinear::HawkesMark { features, memory_axes, .. } = &mut row.nonlinear[0] {
                for field in features { field.coefficients = vec![0.0; 2]; }
                *memory_axes = vec![vec![1]];
            }
            mark.kernel = vec![vec![row.clone(), zero2.clone()], vec![zero2.clone(), row]];
            mark.wealth = vec![vec![zero2.clone(); 2]; 2];
            mark.reset.scale = vec![1.0; 2];
            mark.reset.shift = vec![0.0, 0.00075];
        }
        theta_model.modes[0].flows.push(flow);
    }
    let mut theta_law = pgf_law.clone();
    let mut second_delivery = theta_law.delivery.hypotheses[0].clone();
    second_delivery.public_rates[0] = 7.0;
    theta_law.delivery.hypotheses.push(second_delivery);
    theta_model.validate().unwrap(); theta_law.validate(&theta_model).unwrap();
    let theta_kernel = JointKernel { model: &theta_model, law: &theta_law, observation: pgf_kernel.observation.clone(), ..pgf_kernel };
    let mut theta_prior = theta_model.joint_prior(&theta_law, State { mode: 0, coordinates: vec![0.5, 8.0] }, ThetaMeasure::new(vec![0.5, 0.5]).unwrap(), None, 0.0,
        JointExecutionInitial { order_keys: vec![], commands: vec![], command_effects: vec![], order_priority: vec![], next_priority: 0 }).unwrap();
    let mut atoms = vec![];
    for (index, p) in [0.1f64, 0.9].into_iter().enumerate() {
        let mut atom = theta_prior.branches[0].clone(); atom.mass = 0.5;
        atom.theta = ThetaMeasure::new(if index == 0 { vec![1.0, 0.0] } else { vec![0.0, 1.0] }).unwrap();
        atom.state.coordinates[0] = if index == 0 { 1.0 } else { 0.0 };
        atom.unnotified = vec![UnnotifiedPublic { label: "trade".into(), sweep: Some(sweep), count: 2, presence_bits: p.to_bits() }];
        atoms.push(atom);
    }
    theta_prior.branches = atoms.into();
    let action = theta_kernel.selected_action(0.0, 0.01, &theta_prior, "wait").unwrap();
    let silent = action.outcomes.iter().find(|o| o.state.branches.iter().all(|b| b.unnotified[0].count == 2)).unwrap();
    let survival0 = (1.0 - 0.1 * -(-0.03f64).exp_m1()).powi(2);
    let survival1 = (1.0 - 0.9 * -(-0.07f64).exp_m1()).powi(2);
    assert!((silent.probability - 0.5 * (survival0 + survival1)).abs() < 2e-14);
    let posterior_theta0: f64 = silent.state.branches.iter().map(|b| b.mass * b.theta.probabilities().unwrap()[0]).sum();
    assert!((posterior_theta0 - survival0 / (survival0 + survival1)).abs() < 2e-14);
    let receipt = JointObservation::Public {
        identity: ObservationIdentity { source: "trade".into(), epoch: 1, sequence: 1, receive_ns: 1, evidence_sha256: "c".repeat(64) },
        label: "trade".into(), trade: mm_core::facts::PublicTrade { trade_id: 1, side: 1, price: 8, quantity: 1, receive_ns: 1, trade_ids: Some((1, 1)) },
    };
    let updated = theta_kernel.condition_received(&theta_prior, "wait", &receipt, 1, 0, &[]).unwrap();
    let posterior_theta0: f64 = updated.posterior.branches.iter().map(|b| b.mass * b.theta.probabilities().unwrap()[0]).sum();
    assert!((posterior_theta0 - 0.3 / (0.3 + 6.3)).abs() < 2e-14);
    println!("PASS correlated hidden-theta mixture, unequal conditional delivery rates 3/7, first-arrival law, silence posterior, public-receipt joint posterior");

    for parameters in [vec![f64::from_bits(1), 1e-150, 0.5, 1.0], vec![0.2, 0.2f64.next_up(), 0.8, 0.8f64.next_up()]] {
        let mut input = restored.clone(); input.time = 0.0;
        input.branches[0].unnotified = parameters.iter().map(|&p| UnnotifiedPublic { label: "trade".into(), sweep: Some(sweep), count: 1, presence_bits: p.to_bits() }).collect();
        let initial = count_distribution(&input.branches[0].unnotified);
        let density: f64 = initial.iter().enumerate().map(|(n, p)| n as f64 * p).sum();
        let updated = pgf_kernel.condition_received(&input, "wait", &receipt, 1, 0, &[]).unwrap();
        assert_eq!(updated.posterior.branches.len(), 1);
        let actual = count_distribution(&updated.posterior.branches[0].unnotified);
        for (n, p) in actual.into_iter().enumerate() {
            let expected = (n + 1) as f64 * initial[n + 1] / density;
            assert!((p - expected).abs() < 2e-14, "derivative p={parameters:?} n={n} actual={p} expected={expected}");
        }
    }
    println!("PASS derivative-product conditioning at subnormal presence, unit presence and adjacent binary64 parameters");

    let mut unsupported = restored.clone(); unsupported.time = 0.0;
    unsupported.branches[0].unnotified = [1.0f64.next_down(), 1.0].into_iter().map(|p| UnnotifiedPublic { label: "trade".into(), sweep: Some(sweep), count: 1, presence_bits: p.to_bits() }).collect();
    let refusal = pgf_kernel.condition_received(&unsupported, "wait", &receipt, 1, 0, &[]).unwrap_err();
    assert!(refusal.contains("positive zero-count support"));
    println!("PASS unrepresentable derivative presence rejects explicitly before erasing positive zero-count support");

}
