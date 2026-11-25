//! One irreversible hidden transition on an additive diffusion. Conditional on the
//! whole continuous path the survival probability is exp(-integral q(X_s) ds).
//! A pathwise interval [l,u] for this probability gives two common submeasures
//! l*N and (1-u)*N of the joint endpoint law, with residual mass u-l.
use super::*;

fn constant(f: &Affine) -> bool {
    f.nonlinear.is_empty() && f.coefficients.iter().all(|&c| c == 0.0)
}
fn zero(f: &Affine) -> bool {
    constant(f) && f.intercept == 0.0
}

/// Adaptive Riemann enclosure on deterministic axes. Every noisy axis ranges
/// over the full real line throughout every panel, including a Gaussian prior.
fn integrated_rate(
    rate: &Affine,
    start: &[f64],
    drift: &[Affine],
    noisy: &[usize],
    duration: f64,
    tolerance: f64,
    budget: &mut usize,
) -> Result<Option<Interval>> {
    let mut stack = vec![(0.0, duration, *budget)];
    let mut total = Interval::point(0.0);
    let moving: Vec<_> = drift
        .iter()
        .enumerate()
        .filter_map(|(axis, f)| (f.intercept != 0.0 && !noisy.contains(&axis)).then_some(axis))
        .collect();
    let refinable = gaussian::depends(rate, &moving);
    while let Some((a, b, allowance)) = stack.pop() {
        if *budget == 0 {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        *budget -= 1;
        let t = Interval { lower: a, upper: b };
        let tube = start
            .iter()
            .zip(drift)
            .map(|(&x, v)| Interval::point(x).add(Interval::point(v.intercept).mul(t)?))
            .collect::<Result<Vec<_>>>()?;
        let enclosure::FieldEnclosure::Known(q) = rate.enclose_with_unbounded_axes(&tube, noisy)?
        else {
            return Ok(None);
        };
        if q.lower < 0.0 {
            return Ok(None);
        }
        let dt = Interval::point(b).sub(Interval::point(a))?;
        let mid = a + (b - a) * 0.5;
        // Keep one evaluation in reserve per waiting panel. Coarse leaves
        // retain the full interval when the budget cannot fund both children.
        if refinable
            && (q.upper - q.lower) * duration > tolerance
            && a < mid
            && mid < b
            && allowance >= 3
        {
            let half = (allowance - 1) / 2;
            stack.push((mid, b, allowance - 1 - half));
            stack.push((a, mid, half));
        } else {
            total = total.add(q.mul(dt)?)?;
        }
    }
    Ok(Some(total))
}

impl JointKernel<'_> {
    /// Caller validates the prior, law, duration and propagation settings. The
    /// physical mode remains fixed, so the second row must be absorbing and
    /// the drift/diffusion must remain identical after switching theta.
    pub(in crate::joint::belief_qvi) fn coupled_clock_endpoint(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
    ) -> Result<Option<ConditionalCmeFsp>> {
        if self.model.hidden_states != 2
            || self.law.path_risk.is_some()
            || self.mark_wealth.is_some()
            || !self.model.risk_budgets.is_empty()
            || !self.observation.clock_axes.is_empty()
            || !self.law.command_activations.is_empty()
        {
            return Ok(None);
        }
        let z = Interval::point(0.0);
        let one = Interval::point(1.0);
        let mut states = Vec::new();
        let mut escaped = z;
        let mut omitted_wealth = z;
        let sum = evolution::represented_mass(&prior.branches)?;
        let mut budget = self.propagation.maximum_steps;
        for initial in &prior.branches {
            let spec = self.model.joint_flow(&initial.state, flow)?;
            if spec.scheduled.is_some()
                || !spec
                    .observations
                    .iter()
                    .all(|m| m.kernel.iter().flatten().all(zero))
                || !initial.pending.is_empty()
                || !initial.commands.is_empty()
                || !initial.unnotified.is_empty()
                || initial.order_keys.iter().any(Option::is_some)
                || initial.wealth_is_mean
                || initial.accrued_wealth_bounds != Interval::point(initial.accrued_wealth)
                || !spec.wealth_rate.iter().all(zero)
                || !spec.drift.iter().all(constant)
                || !zero(&spec.drift[0])
                || !zero(&spec.variance[0])
                || !spec
                    .variance
                    .iter()
                    .all(|f| constant(f) && f.intercept >= 0.0)
                || !spec.factors.iter().all(|f| zero(&f.variance))
            {
                return Ok(None);
            }
            let source = if zero(&spec.hidden_rates[1][0]) {
                0
            } else if zero(&spec.hidden_rates[0][1]) {
                1
            } else {
                return Ok(None);
            };
            let dest = 1 - source;
            let rate = &spec.hidden_rates[source][dest];
            let reward = &spec.hidden_wealth[source][dest];
            if constant(rate) || !constant(reward) {
                return Ok(None);
            }
            let branch_mass = Interval::point(initial.mass).div_positive(sum)?;
            let theta_sum = initial
                .theta
                .masses
                .iter()
                .try_fold(z, |s, &m| s.add(Interval::point(m)))?;
            for (theta, &p) in initial
                .theta
                .masses
                .iter()
                .enumerate()
                .filter(|(_, p)| **p > 0.0)
            {
                let weight = branch_mass.mul(Interval::point(p).div_positive(theta_sum)?)?;
                let atom = self.model.joint_point(initial, theta, 1.0)?;
                let Some(endpoint) =
                    gaussian::exact_additive_endpoint(atom.clone(), spec, 1, duration)
                else {
                    return Ok(None);
                };
                let mut keep = |branch: JointBranch, w: Interval| -> Result<()> {
                    if w.upper == 0.0 {
                        return Ok(());
                    }
                    if states.len() >= self.law.maximum_branches {
                        escaped = escaped.add(w)?;
                        omitted_wealth = omitted_wealth
                            .add(w.mul(Interval::point(branch.accrued_wealth.abs()))?)?;
                    } else {
                        states.push(ConditionalCmeState::from_branch(branch, w));
                    }
                    Ok(())
                };
                if theta == dest {
                    keep(endpoint, weight)?;
                    continue;
                }
                let noisy = endpoint
                    .covariance
                    .as_ref()
                    .map_or(&[][..], |p| p.axes.as_slice());
                let Some(h) = integrated_rate(
                    rate,
                    &atom.state.coordinates,
                    &spec.drift,
                    noisy,
                    duration,
                    self.propagation.tolerance,
                    &mut budget,
                )?
                else {
                    return Ok(None);
                };
                let survival =
                    |x| first_arrival::stopped_clock(Interval::point(x), 1.0).map(|p| p.0);
                let l = survival(h.upper)?.lower.clamp(0.0, 1.0);
                let u = survival(h.lower.max(0.0))?.upper.clamp(l, 1.0);
                let switched = self.model.joint_hidden_switch(
                    self.law,
                    &endpoint,
                    dest,
                    1.0,
                    reward.intercept,
                )?;
                if switched.accrued_wealth_bounds != Interval::point(switched.accrued_wealth) {
                    return Ok(None);
                }
                let abs = endpoint
                    .accrued_wealth
                    .abs()
                    .max(switched.accrued_wealth.abs());
                keep(endpoint, weight.mul(Interval::point(l))?)?;
                keep(switched, weight.mul(one.sub(Interval::point(u))?)?)?;
                let residual = weight.mul(Interval::point(u).sub(Interval::point(l))?)?;
                escaped = escaped.add(residual)?;
                omitted_wealth = omitted_wealth.add(residual.mul(Interval::point(abs))?)?;
            }
        }
        let n = states.len();
        Ok(Some(ConditionalCmeFsp {
            kernel_version: qvi::SparseInformationModel::version(self)?,
            command_support: CommandSupport::seed(prior, None)?,
            states,
            escaped: probability(escaped)?,
            escaped_silent_wealth_abs: Some(omitted_wealth.upper),
            escaped_delivery_slots_upper: Some(0.0),
            escaped_slot_moment: None,
            first_arrival: z,
            first_arrival_by_state: vec![z; n],
            first_arrival_by_source: vec![
                ConditionalCmeArrivalMass {
                    public: z,
                    private: z,
                    other: z
                };
                n
            ],
            poisson_tail_upper: 0.0,
            public_origins: vec![Arc::default(); n],
            public_rate_ranges: Vec::new(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn field(v: f64) -> Affine {
        Affine {
            intercept: v,
            coefficients: vec![0.; 3],
            nonlinear: vec![],
        }
    }

    // Actual law validation and receipt entry, including a bound physical
    // channel of structural rate zero. X[1] is price and X[2] is elapsed age.
    fn fixture(rate: Affine, cap: usize) -> (Model, JointLaw, JointPosterior) {
        let z = field(0.0);
        let zeros = vec![vec![z.clone(); 2]; 2];
        let mut rates = zeros.clone();
        rates[0][1] = rate;
        let mut reward = zeros.clone();
        reward[0][1] = field(3.0);
        let mark = json!({"label":"idle","kernel":zeros,"wealth":zeros,"reset":{"mode":0,"scale":[1,1,1],"shift":[0,0,0]}});
        let model:Model=serde_json::from_value(json!({"identity":{"venue":"test","account":"test","instrument":"test","settlement_currency":"USDC","rules_version":1,"model_version":1,"mandate_version":1},"feature_version":"f","observation_version":"o","calibration_version":"c","hidden_states":2,"dimension":3,"modes":[{"resource_rank":0,"flows":[{"id":"wait","hidden_rates":rates,"hidden_wealth":reward,"drift":[z,z,field(1.0)],"variance":[z,field(1.0),z],"wealth_rate":[z,z],"observations":[mark]}],"interventions":[],"terminal":[z,z]}],"risk_budgets":[]})).unwrap();
        let phase =
            json!({"initial":[1],"transitions":[[0]],"public_rates":[1],"private_rates":[1]});
        let law:JointLaw=serde_json::from_value(json!({"maximum_sweep_jump_error":0.1,"sweep_marks":[],"path_risk":null,"lot_atoms":1,"request_headroom_axis":null,"catalog":[{"name":"flat","signature":"flat","inventory_lots":0,"sides":[],"commands":[]}],"other_events":[],"interventions":[],"schema":JOINT_LAW_SCHEMA,"maximum_branches":cap,"maximum_pending":4,"maximum_observations":16,"delivery":{"provenance":{"not_identified":{"reason":"analytical fixture"}},"private_echo_policy":"Reject","physical_calibration_sha256":"b".repeat(64),"private_sizes":[{"weight":1,"quantity_atoms":null}],"hypotheses":[phase,phase]},"events":[{"sweep":null,"mode":0,"flow":"wait","label":"idle","public_label":"idle","completion":null,"fill_legs":[],"destination_slots":[],"destination_commands":[],"effect_guard":[],"priority_guard":[],"price_guard":[]}],"command_activations":[],"local_execution":[],"order_price_fields":[[]],"command_price_fields":[[]]})).unwrap();
        model.validate().unwrap();
        let prior = model
            .joint_prior(
                &law,
                State {
                    mode: 0,
                    coordinates: vec![1., 0., 0.],
                },
                ThetaMeasure::new(vec![1., 0.]).unwrap(),
                None,
                0.,
                JointExecutionInitial {
                    order_keys: vec![],
                    commands: vec![],
                    command_effects: vec![],
                    order_priority: vec![],
                    next_priority: 0,
                },
            )
            .unwrap();
        (model, law, prior)
    }
    fn kernel<'a>(
        model: &'a Model,
        law: &'a JointLaw,
        propagation: &'a Propagation,
    ) -> JointKernel<'a> {
        JointKernel {
            model,
            law,
            propagation,
            maximum_review_seconds: 1.,
            mark_wealth: None,
            version_cache: None,
            observation: std::borrow::Cow::Owned(JointObservationMap {
                tick_axes: vec![],
                source_axes: vec![JointSourceAxes {
                    label: "public:idle".into(),
                    axes: vec![],
                }],
                clock_axes: vec![],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            }),
        }
    }
    fn propagate(rate: Affine, cap: usize, steps: usize) -> Result<JointTransition> {
        let (model, law, prior) = fixture(rate, cap);
        let opts = Propagation {
            maximum_step: 1.,
            maximum_steps: steps,
            tolerance: 1e-7,
        };
        kernel(&model, &law, &opts).condition_received(
            &prior,
            "wait",
            &JointObservation::NoMessage {
                receive_ns: 1_000_000_000,
                coverage_complete: true,
            },
            0,
            0,
            &[],
        )
    }
    #[test]
    fn moving_hazard_encloses_closed_form_and_refines() {
        let mut age = field(1.0);
        age.coefficients[2] = 1.; // exact accumulated hazard 3/2
        let coarse = propagate(age.clone(), 4, 1).unwrap();
        let fine = propagate(age, 4, 255).unwrap();
        let err = &fine.operator_error;
        assert_eq!(fine.log_likelihood, 0.0);
        assert_eq!(
            err.any_receipt_by_end.as_ref().unwrap().probability,
            Interval::point(0.0)
        );
        assert_eq!(
            err.propagation_route,
            Some(PropagationRoute::CoupledClockFsp)
        );
        assert!(err.escaped_tail.unwrap() < coarse.operator_error.escaped_tail.unwrap() / 20.);
        let p = 1. - (-1.5_f64).exp();
        let nominal: f64 = fine
            .posterior
            .branches
            .iter()
            .filter(|b| b.theta.masses[1] == 1.)
            .map(|b| b.mass)
            .sum();
        assert!((nominal - p).abs() <= err.transition.unwrap());
        assert!((fine.expected_wealth - 3. * p).abs() <= err.expected_wealth_error.unwrap());
        assert!(err.transition.unwrap() < 0.01);
    }
    #[test]
    fn stochastic_price_clock_and_capacity_escape_keep_joint_wealth() {
        let mut price = field(0.);
        price.coefficients[1] = 1.;
        let mut rate = field(1.);
        rate.nonlinear.push(Nonlinear::Logistic {
            weight: 0.25,
            field: Box::new(price),
        });
        let tr = propagate(rate.clone(), 4, 1).unwrap();
        let error = &tr.operator_error;
        assert_eq!(
            error.propagation_route,
            Some(PropagationRoute::CoupledClockFsp)
        );
        let proof = error.filtered_fsp.as_ref().unwrap();
        let remainder = (-1.0_f64).exp() - (-1.25_f64).exp();
        assert!((proof.omitted_weight.upper - remainder).abs() < 1e-12);
        assert_eq!(proof.retained.len(), 2);
        for cell in &proof.retained {
            assert_eq!(cell.covariance.as_ref().unwrap().variance(1), 1.);
            assert_eq!(cell.state.coordinates[2], 1.);
            assert_eq!(cell.accrued_wealth, 3. * cell.theta.masses[1]);
        }
        let limited = propagate(rate, 1, 1).unwrap();
        let proof = limited.operator_error.filtered_fsp.unwrap();
        assert_eq!(proof.retained.len(), 1);
        assert!(proof.omitted_weight.upper >= 1. - (-1.25_f64).exp());
        assert!(proof.omitted_abs_wealth.unwrap() >= 3. * (1. - (-1.25_f64).exp()));
    }

    #[test]
    fn rejects_unbounded_price_rate_reverse_edge_and_live_physical_mark() {
        let mut age = field(1.0);
        age.coefficients[2] = 1.0;
        let (mut model, law, prior) = fixture(age, 4);
        let opts = Propagation {
            maximum_step: 1.0,
            maximum_steps: 32,
            tolerance: 1e-5,
        };
        let admitted = |model: &Model| {
            kernel(model, &law, &opts)
                .coupled_clock_endpoint(&prior, "wait", 1.0)
                .unwrap()
                .is_some()
        };
        assert!(admitted(&model));
        model.modes[0].flows[0].observations[0].kernel[0][0] = field(0.5);
        assert!(!admitted(&model));
        model.modes[0].flows[0].observations[0].kernel[0][0] = field(0.0);
        model.modes[0].flows[0].hidden_rates[1][0] = field(0.5);
        assert!(!admitted(&model));
        model.modes[0].flows[0].hidden_rates[1][0] = field(0.0);
        model.modes[0].flows[0].hidden_rates[0][1].coefficients[1] = 1.0;
        assert!(!admitted(&model));
    }

    #[test]
    fn one_physical_sweep_then_public_receipt_preserves_wealth_and_memory() {
        use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkContext, MarkLaw, Parameters};
        let (mut model, original_law, prior) = fixture(field(0.0), 8);
        let mut law = original_law.clone();
        let marks = MarkLaw {
            bins: vec![MarkBin {
                lower: 1,
                upper: 1,
                offset: 0,
                probability: 0.5,
            }],
            tail_start: 2,
            tail_probability: 0.5,
            tail_success: 0.5,
            tail_offset: 0,
        };
        law.sweep_marks = vec![marks.clone()];
        law.events[0].sweep = Some(SweepQuantity {
            channel: 0,
            side: 1,
            lower: 1,
            upper: None,
        });
        let flow = &mut model.modes[0].flows[0];
        flow.drift[2] = field(0.0);
        flow.drift[2].coefficients[2] = -0.001;
        let mark = &mut flow.observations[0];
        mark.wealth[0][0] = field(3.0);
        mark.reset.shift[2] = 0.00075;
        mark.kernel[0][0].nonlinear.push(Nonlinear::HawkesMark {
            weight: 1.0,
            parameters: crate::joint::shared::Shared::new(Parameters {
                beta: vec![0.001],
                excitation: vec![vec![vec![0.0]]],
                channels: vec![Channel {
                    kind: EventKind::ConsumeAsk,
                    cap: 1.0,
                    weights: vec![0.0],
                    mark_scale: 1.0,
                    marks,
                }],
            }),
            features: vec![field(1.0)],
            memory_axes: vec![vec![2]],
            channel: 0,
            mark: None,
            context: MarkContext { bounds: vec![None] },
            cache: Default::default(),
        });
        model.validate().unwrap();
        law.validate(&model).unwrap();
        let (projected, escaped) = model
            .bounded_joint_point_step(&law, &prior, "wait", 0.25, 0.25, false, f64::EPSILON)
            .unwrap();
        let physical: Vec<_> = projected
            .branches
            .iter()
            .filter(|b| b.accrued_wealth == 3.0)
            .collect();
        assert_eq!(physical.len(), 1);
        // The frozen physical source is a Poisson clock of intensity 0.5.
        // Condition on exactly one jump for this receipt check.
        let mean = 0.125_f64;
        assert!((physical[0].mass - mean * (-mean).exp()).abs() <= escaped.upper + 1e-12);
        assert!(escaped.upper < 1e-8);
        assert_eq!(physical[0].state.coordinates[2], 0.00075);
        assert_eq!(physical[0].accrued_wealth, 3.0);
        let trade = crate::facts::PublicTrade {
            trade_id: 42,
            side: 1,
            price: 100,
            quantity: 1,
            receive_ns: 250_000_000,
            trade_ids: Some((7, 7)),
        };
        let mut emitted = Vec::new();
        model
            .joint_public_emission(&law, &projected.with_branches(vec![physical[0].clone()]), "idle", &trade, |b| {
                emitted.push(b);
                Ok(())
            })
            .unwrap();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].accrued_wealth, 3.0);
        assert_eq!(emitted[0].state.coordinates, physical[0].state.coordinates);
        assert_eq!(emitted[0].mass, physical[0].mass * 0.5); // conditional quantity PMF 1/2 and delivery rate 1
    }
}
