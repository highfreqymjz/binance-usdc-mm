//! Exact scalar endpoint disintegration on a restricted part of JointKernel.
//! No likelihood is inferred from a control cubature node or its distance to a receipt.
use super::*;

fn constant_field(field: &Affine, dimension: usize) -> Option<f64> {
    (field.coefficients.len() == dimension
        && field.coefficients.iter().all(|c| *c == 0.0)
        && field.nonlinear.is_empty()
        && field.intercept.is_finite())
    .then_some(field.intercept)
}

impl JointKernel<'_> {
    /// Existing canonical decoders do not declare an exact continuous measurement law.
    /// Preserve coordinate-free updates, duplicates and the deterministic finite path;
    /// never interpret a stochastic cubature hit as evidence from a real packet.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn condition_canonical_received_with_projection<F>(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
        project: F,
    ) -> Result<JointTransition>
    where
        F: FnOnce(&mut JointPosterior) -> Result<()>,
    {
        if !observed.is_empty()
            && !observation.identity().is_some_and(|id| {
                prior.consumed.iter().any(|old| {
                    old.source == id.source && old.epoch == id.epoch && old.sequence == id.sequence
                })
            })
            && self.model.modes.iter().flat_map(|m| &m.flows).any(|f| {
                f.variance
                    .iter()
                    .chain(f.factors.iter().map(|f| &f.variance))
                    .any(|v| constant_field(v, self.model.dimension) != Some(0.0))
            })
        {
            return Err(qvi::OUTSIDE_SUPPORT.into());
        }
        self.condition_received_with_projection(
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            observed,
            project,
        )
    }

    /// Consume one authoritative **exact** scalar endpoint and its existing `Other`
    /// source mark, with complete source coverage since the supplied atomic prior.
    /// The caller must know that the packet measures the state coordinate itself,
    /// not a rounded tick, bin, delayed sample, proxy, or noisy measurement. The
    /// starting coordinate must already be exactly anchored by the caller; this
    /// operator cannot recover a true prior from an earlier cubature approximation.
    ///
    /// The likelihood is a joint density with respect to receive-time seconds,
    /// counting measure on the source label, and Lebesgue measure in the released
    /// coordinate units. It is not a probability mass or a certified error bound.
    #[allow(clippy::too_many_arguments)]
    pub fn condition_exact_continuous_receipt(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        axis: usize,
        value: f64,
    ) -> Result<JointTransition> {
        let JointObservation::Other { label, .. } = observation else {
            return Err(qvi::OUTSIDE_SUPPORT.into());
        };
        self.model.validate()?;
        self.model.condition_joint_with_evolution(
            self.law,
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            |end, dt, _| {
                if dt <= 0.0
                    || !value.is_finite()
                    || !self.observation.direct_axes.contains(&axis)
                    || self.observation.axes_for_source(
                        self.model,
                        prior,
                        &format!("other:{label}"),
                    )? != [axis]
                {
                    return Err(qvi::OUTSIDE_SUPPORT.into());
                }
                self.disintegrate_scalar(prior, flow, label, end, dt, axis, value)
            },
            |transition| {
                let p = &transition.posterior;
                if p.known_mode != known_mode
                    || p.known_coordinates[axis] != value
                    || p.branches
                        .iter()
                        .any(|b| b.state.coordinates[axis] != value)
                    || !transition.log_likelihood.is_finite()
                    || !joint_wealth(p).is_finite()
                {
                    return Err(qvi::OUTSIDE_SUPPORT.into());
                }
                Ok(transition)
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn disintegrate_scalar(
        &self,
        prior: &JointPosterior,
        flow: &str,
        label: &str,
        end: f64,
        dt: f64,
        axis: usize,
        value: f64,
    ) -> Result<JointTransition> {
        let unsupported = || qvi::OUTSIDE_SUPPORT.to_owned();
        if self.law.path_risk.is_some()
            || self.mark_wealth.is_some()
            || !self.model.risk_budgets.is_empty()
            || !self.observation.quote_edges.is_empty()
            || self.model.truncated_axes.contains(&axis)
            || !prior.known_commands.is_empty()
            || prior.known_order_keys.iter().any(Option::is_some)
            || !prior.terminal_claims.is_empty()
        {
            return Err(unsupported());
        }
        let n = self.model.dimension;
        let prefix = self.model.hidden_states - 1;
        let constant = |field: &Affine| constant_field(field, n).ok_or_else(unsupported);
        let mut weighted = Vec::new();
        for branch in &prior.branches {
            if !branch.pending.is_empty()
                || !branch.commands.is_empty()
                || branch.order_keys.iter().any(Option::is_some)
                || branch.state.coordinates[axis] != prior.known_coordinates[axis]
            {
                return Err(unsupported());
            }
            let mode = branch.state.mode;
            let f = self.model.joint_flow(&branch.state, flow)?;
            if f.scheduled.is_some()
                || !f.plan.commands.is_empty()
                || self.law.command_activations.iter().any(|a| a.mode == mode)
            {
                return Err(unsupported());
            }
            let mut variance = 0.0;
            for (i, field) in f.variance.iter().enumerate() {
                let v = constant(field)?;
                if v < 0.0 || (i != axis && v != 0.0) {
                    return Err(unsupported());
                }
                if i == axis {
                    variance = v;
                }
            }
            for factor in &f.factors {
                let v = constant(&factor.variance)?;
                if v < 0.0
                    || (v > 0.0
                        && factor
                            .loadings
                            .iter()
                            .enumerate()
                            .any(|(i, l)| i != axis && *l != 0.0))
                {
                    return Err(unsupported());
                }
                if v > 0.0 {
                    let loading = factor.loadings[axis];
                    let contribution = v * loading * loading;
                    if loading != 0.0 && contribution == 0.0 {
                        return Err(unsupported());
                    }
                    variance += contribution;
                }
            }
            let mut advanced = branch.clone();
            for (i, field) in f.drift.iter().enumerate().skip(prefix) {
                if !field.nonlinear.is_empty()
                    || field
                        .coefficients
                        .iter()
                        .enumerate()
                        .any(|(j, c)| j != i && *c != 0.0)
                {
                    return Err(unsupported());
                }
                advanced.state.coordinates[i] +=
                    field.flow_increment(i, &branch.state.coordinates, dt)?;
            }
            // dX=(a+bX)dt+sqrt(v)dB; the stochastic integral has variance
            // v * int_0^dt exp(2bu) du. Every other coordinate is deterministic.
            let twice_slope = 2.0 * f.drift[axis].coefficients[axis];
            let integral = if twice_slope == 0.0 {
                dt
            } else {
                (twice_slope * dt).exp_m1() / twice_slope
            };
            let endpoint_variance = variance * integral;
            if !endpoint_variance.is_finite() || endpoint_variance <= 0.0 {
                return Err(unsupported());
            }
            let z = (value - advanced.state.coordinates[axis]) / endpoint_variance.sqrt();
            let log_density = -0.5 * (std::f64::consts::TAU.ln() + endpoint_variance.ln() + z * z);
            advanced.state.coordinates[axis] = value;
            for (i, theta) in branch.theta.probabilities()?.into_iter().enumerate() {
                if theta == 0.0 {
                    continue;
                }
                if f.hidden_rates[i]
                    .iter()
                    .enumerate()
                    .any(|(j, r)| i != j && constant_field(r, n) != Some(0.0))
                {
                    return Err(unsupported());
                }
                let mut hazard = 0.0;
                for mark in &f.observations {
                    // No pre-receipt physical jumps. Other marks can only kill,
                    // and their lack of price/effect dependence is structural.
                    let physical = self
                        .law
                        .events
                        .iter()
                        .any(|e| e.mode == mode && e.flow == flow && e.label == mark.label);
                    let matching = observed_joint_label(&mark.label) == label;
                    if matching
                        && (mark.reset.scale[axis] != 1.0
                            || mark.reset.shift[axis] != 0.0
                            || mark
                                .reset
                                .couplings
                                .get(axis)
                                .is_some_and(|row| row.iter().any(|c| *c != 0.0)))
                    {
                        return Err(unsupported());
                    }
                    let enabled = !physical
                        && self
                            .model
                            .joint_mark_enabled(self.law, branch, flow, &mark.label)?;
                    for r in &mark.kernel[i] {
                        let rate = constant(r)?;
                        if rate < 0.0 || (physical && rate != 0.0) {
                            return Err(unsupported());
                        }
                        if enabled {
                            hazard += rate;
                        }
                    }
                }
                // No-event likelihood is exp(-hazard*dt), independent of
                // the Brownian bridge. The existing Other operator will
                // multiply by the endpoint mark intensity and book its jump once.
                let log_mass = branch.mass.ln() + theta.ln() + log_density - dt * hazard;
                if !log_mass.is_finite() {
                    return Err(unsupported());
                }
                if weighted.len() >= self.law.maximum_branches {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                let mut next = self.model.joint_point(&advanced, i, 1.0)?;
                next.accrued_wealth += dt * constant(&f.wealth_rate[i])?;
                weighted.push((log_mass, next));
            }
        }
        let scale = weighted
            .iter()
            .map(|(log, _)| *log)
            .fold(f64::NEG_INFINITY, f64::max);
        let branches = weighted
            .into_iter()
            .map(|(log, mut b)| {
                b.mass = (log - scale).exp();
                if b.mass == 0.0 {
                    return Err(unsupported());
                }
                Ok(b)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut posterior = prior.with_branches(branches);
        posterior.time = end;
        posterior.known_coordinates[axis] = value;
        self.observation
            .advance_known_clocks(self.model, &mut posterior, flow, dt)?;
        let log_likelihood = scale + normalize_joint(&mut posterior)?.ln();
        self.model.validate_joint(self.law, &posterior)?;
        Ok(JointTransition {
            expected_wealth: joint_wealth(&posterior),
            posterior,
            log_likelihood,
            error: None,
        })
    }
}
