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
