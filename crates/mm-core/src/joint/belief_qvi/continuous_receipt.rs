//! Measurement support for canonical receipts and restricted exact endpoints.
//! No continuous likelihood is inferred from a control cubature node.
use super::*;

fn constant_field(field: &Affine, dimension: usize) -> Option<f64> {
    (field.coefficients.len() == dimension
        && field.coefficients.iter().all(|c| *c == 0.0)
        && field.nonlinear.is_empty()
        && field.intercept.is_finite())
    .then_some(field.intercept)
}

// Bound the dense receipt calculation independently of the posterior atom limit.
const MAX_RECEIPT_AXES: usize = 16;

fn unsupported() -> String {
    qvi::OUTSIDE_SUPPORT.into()
}

fn reset_axis_is(reset: &Reset, axis: usize, scale: f64, shift: f64) -> bool {
    reset.scale.get(axis) == Some(&scale)
        && reset.shift.get(axis) == Some(&shift)
        && (reset.couplings.is_empty()
            || reset
                .couplings
                .get(axis)
                .is_some_and(|row| row.iter().all(|c| *c == 0.0)))
}

/// Log density of the endpoint of independent self-affine drifts driven by
/// possibly correlated Brownian increments. Only the lower covariance triangle
/// is stored. Single-axis noise gives a structural rank check; the Cholesky
/// pivots below are numerical breakdown checks, not a rank proof.
fn endpoint_log_density(
    f: &FlowSpec,
    axes: &[(usize, f64)],
    dimension: usize,
    mean: &[f64],
    dt: f64,
) -> Result<f64> {
    let d = axes.len();
    let mut covariance = [[0.0; MAX_RECEIPT_AXES]; MAX_RECEIPT_AXES];
    let mut independent = [false; MAX_RECEIPT_AXES];
    for (axis, field) in f.variance.iter().enumerate() {
        let v = constant_field(field, dimension).ok_or_else(unsupported)?;
        if v < 0.0 {
            return Err(unsupported());
        }
        if v > 0.0 {
            let i = axes
                .iter()
                .position(|(a, _)| *a == axis)
                .ok_or_else(unsupported)?;
            covariance[i][i] = v;
            independent[i] = true;
        }
    }
    for factor in &f.factors {
        let v = constant_field(&factor.variance, dimension).ok_or_else(unsupported)?;
        if v < 0.0 {
            return Err(unsupported());
        }
        if v == 0.0 {
            continue;
        }
        let mut loaded = [0; MAX_RECEIPT_AXES];
        let mut count = 0;
        for (axis, &loading) in factor.loadings.iter().enumerate() {
            if loading != 0.0 {
                // A noisy unmeasured coordinate would require a conditional
                // distribution, not a finite list of exact endpoint atoms.
                let i = axes
                    .iter()
                    .position(|(a, _)| *a == axis)
                    .ok_or_else(unsupported)?;
                loaded[count] = i;
                count += 1;
            }
        }
        if count == 1 {
            independent[loaded[0]] = true;
        }
        let sd = v.sqrt();
        for (k, &i) in loaded[..count].iter().enumerate() {
            let left = sd * factor.loadings[axes[i].0];
            for &j in &loaded[..=k] {
                let right = sd * factor.loadings[axes[j].0];
                let contribution = left * right;
                if contribution == 0.0 || !contribution.is_finite() {
                    return Err(unsupported());
                }
                covariance[i.max(j)][i.min(j)] += contribution;
            }
        }
    }
    // Positive noise confined to each single axis gives an SPD diagonal term;
    // shared factors add PSD terms. Do not treat singular or unproved-rank laws
    // as having a density with respect to d-dimensional Lebesgue measure.
    if independent[..d].contains(&false) {
        return Err(unsupported());
    }

    let mut whitened = [0.0; MAX_RECEIPT_AXES];
    let mut log_density = -0.5 * d as f64 * std::f64::consts::TAU.ln();
    for (i, &(axis, value)) in axes.iter().enumerate() {
        let slope = f.drift[axis].coefficients[axis];
        let mut residual = value - mean[axis];
        for (j, &(other, _)) in axes[..=i].iter().enumerate() {
            // C_ij(dt) = Q_ij integral_0^dt exp((b_i+b_j)u) du.
            let b = slope + f.drift[other].coefficients[other];
            let integral = if b == 0.0 { dt } else { (b * dt).exp_m1() / b };
            if !b.is_finite() || !integral.is_finite() || integral <= 0.0 {
                return Err(unsupported());
            }
            let q = covariance[i][j];
            let mut entry = q * integral;
            if !entry.is_finite() || (entry == 0.0 && q != 0.0) {
                return Err(unsupported());
            }
            for k in 0..j {
                entry -= covariance[i][k] * covariance[j][k];
            }
            if i == j {
                if !entry.is_finite() || entry <= 0.0 {
                    return Err(unsupported());
                }
                let sd = entry.sqrt();
                covariance[i][i] = sd;
                whitened[i] = residual / sd;
                log_density -= sd.ln() + 0.5 * whitened[i] * whitened[i];
            } else {
                covariance[i][j] = entry / covariance[j][j];
                residual -= covariance[i][j] * whitened[j];
            }
        }
    }
    if !log_density.is_finite() {
        return Err(unsupported());
    }
    Ok(log_density)
}

impl JointKernel<'_> {
    /// Canonical coordinates contain rounded mark/reference atoms, reconstructed
    /// book features or local receipt ages. Source identity and receipt time do
    /// not certify simultaneous, exact measurement of a diffusion endpoint.
    /// In a potentially diffusive model, a fresh coordinate payload is only
    /// supported here when the marked model emits an atomic payload.
    /// Coordinate-free receipts keep the ordinary receipt path.
    /// The endpoint mapper must push the conditioned enclosure through every
    /// posterior change, or invalidate its operator evidence when unproved.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn condition_canonical_received_with_projection<F>(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
        projection_mode: super::projection::ProjectionMode,
        fsp_seed: Option<&projection::FilteredFspEnclosure>,
        project: F,
    ) -> Result<JointTransition>
    where
        F: FnOnce(&mut JointTransition) -> Result<()>,
    {
        let has_potential_diffusion = !observed.is_empty()
            && self.model.modes.iter().flat_map(|m| &m.flows).any(|f| {
                let dim = self.model.dimension;
                f.variance
                    .iter()
                    .any(|v| constant_field(v, dim) != Some(0.0))
                    || f.factors
                        .iter()
                        .any(|factor| match constant_field(&factor.variance, dim) {
                            Some(0.0) => false,
                            Some(v) if v > 0.0 => {
                                factor.loadings.len() != dim
                                    || factor.loadings.iter().any(|loading| *loading != 0.0)
                            }
                            _ => true,
                        })
            });
        // Even an exactly Gaussian latent transition is not a measurement
        // contract for a rounded Binance wire price or derived L2 coordinate.
        // Only explicit exact-endpoint callers may request a Lebesgue score.
        let atomic = (!observed.is_empty())
            .then(|| self.validate_canonical_point_reset(flow, observation, observed));
        // A nominal atom list need not contain every positive-upper FSP cell.
        // The escape ledger does not describe the omitted coordinate law.
        let uncertain = !observed.is_empty()
            && (prior.branches.iter().any(|b| b.mass > 0.0 && b.covariance.is_some())
                || fsp_seed.is_some_and(|seed| {
                    seed.omitted_weight.upper > 0.0
                        || seed.retained.iter().any(|cell| {
                            cell.mass.upper > 0.0 && cell.covariance.is_some()
                        })
                }));
        let coordinate_law = match atomic {
            Some(check) if check.is_ok() || has_potential_diffusion || uncertain => {
                super::evolution::ReceivedCoordinateLaw::PointReset(check)
            }
            _ => super::evolution::ReceivedCoordinateLaw::FiniteEndpoint,
        };
        self.condition_received_with_coordinate_law(
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            observed,
            coordinate_law,
            projection_mode,
            fsp_seed,
            project,
        )
    }

    /// Each latent mark variant must emit a fixed vector; variants need not
    /// agree. Their intensities supply the discrete payload likelihood. Inspect
    /// reset rows: agreement of cubature nodes cannot establish atomicity.
    pub(super) fn validate_canonical_point_reset(
        &self,
        flow: &str,
        observation: &JointObservation,
        observed: &[(usize, f64)],
    ) -> Result<()> {
        let JointObservation::Other { label, .. } = observation else {
            return Err(unsupported());
        };
        self.validate_atomic_mark_rows(flow, label, observed)
    }

    pub(super) fn validate_atomic_mark_rows(
        &self,
        flow: &str,
        label: &str,
        observed: &[(usize, f64)],
    ) -> Result<()> {
        if observed_joint_label(label) != label || observed.is_empty() {
            return Err(unsupported());
        }
        self.observation.allowed_axes(self.model)?;
        let source_label = format!("other:{label}");
        let source = self
            .observation
            .source_axes
            .iter()
            .find(|s| s.label == source_label)
            .ok_or_else(unsupported)?;
        let mut seen = std::collections::BTreeSet::new();
        if observed.len() != source.axes.len()
            || observed.iter().any(|(axis, value)| {
                !value.is_finite()
                    || !seen.insert(*axis)
                    || !source.axes.contains(axis)
                    || !self.observation.direct_axes.contains(axis)
                    || self.model.truncated_axes.contains(axis)
            })
        {
            return Err(unsupported());
        }
        let mut has_mark = false;
        for (mode, spec) in self.model.modes.iter().enumerate() {
            for f in spec.flows.iter().filter(|f| f.id == flow) {
                for mark in f
                    .observations
                    .iter()
                    .filter(|m| observed_joint_label(&m.label) == label)
                {
                    if f.scheduled.is_some()
                        || self
                            .law
                            .events
                            .iter()
                            .any(|e| e.mode == mode && e.flow == flow && e.label == mark.label)
                        || observed.iter().any(|&(axis, _)| {
                            mark.reset.shift.get(axis).is_none_or(|&atom| {
                                !atom.is_finite() || !reset_axis_is(&mark.reset, axis, 0.0, atom)
                            })
                        })
                    {
                        return Err(unsupported());
                    }
                    has_mark = true;
                }
            }
        }
        // The production projection can apply authoritative local command
        // phase resets after the receipt. Require all such rows to preserve
        // the proved value, independently of the latent state.
        if !has_mark
            || self.law.local_execution.iter().any(|binding| {
                observed
                    .iter()
                    .any(|&(axis, _)| !reset_axis_is(&binding.reset, axis, 1.0, 0.0))
            })
        {
            return Err(unsupported());
        }
        Ok(())
    }

    /// Condition on one authoritative exact coordinate and its `Other` mark.
    /// The caller must establish complete source coverage, an exact anchored
    /// atomic prior, and measurement contemporaneous with the mark on the model
    /// receive clock. The returned log density is a point estimate, not a
    /// probability mass or a certified error bound.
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
        self.condition_exact_continuous_endpoints(
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            &[(axis, value)],
        )
    }

    /// Condition on one exact vector endpoint and its existing `Other` mark.
    /// The caller must establish complete source coverage, an exact atomic
    /// prior (including common anchors on the measured axes), and a source
    /// whose mark and measurements are contemporaneous on the model receive
    /// clock. `observed` must be the complete set of direct axes for this mark
    /// in released coordinate units and derived from the evidence bound to
    /// `observation.identity()`. Matching field names and exact wire decimals
    /// do not establish this contract: no rounded, noisy, batched,
    /// delayed or derived measurements, nor a prior made by cubature.
    ///
    /// The conditional law has a closed form on this subdomain; the returned
    /// binary64 log likelihood is a point estimate of the joint density with
    /// respect to receive-time seconds, mark counting measure and Lebesgue
    /// measure on the measured axes. A point estimate is not an operator
    /// certificate.
    #[allow(clippy::too_many_arguments)]
    fn condition_exact_continuous_endpoints(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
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
            &[],
            super::projection::ProjectionMode::Strict,
            |end, duration_ns, _| {
                let dt = model_time(0, duration_ns)?;
                if dt <= 0.0
                    || observed.is_empty()
                    || observed.len() > MAX_RECEIPT_AXES
                    || observed_joint_label(label) != label
                    || observed.iter().any(|(axis, value)| {
                        !value.is_finite() || !self.observation.direct_axes.contains(axis)
                    })
                {
                    return Err(unsupported());
                }
                let source = format!("other:{label}");
                if !self
                    .observation
                    .source_axes
                    .iter()
                    .any(|map| map.label == source)
                {
                    return Err(unsupported());
                }
                let mut axes = self
                    .observation
                    .axes_for_source(self.model, prior, &source)?;
                axes.sort_unstable();
                let mut observed = observed.to_vec();
                observed.sort_unstable_by_key(|(axis, _)| *axis);
                if !axes.into_iter().eq(observed.iter().map(|(axis, _)| *axis)) {
                    return Err(unsupported());
                }
                self.disintegrate_endpoints(prior, flow, label, end, dt, &observed)
            },
            |transition| {
                let p = &transition.posterior;
                if p.known_mode != known_mode
                    || observed.iter().any(|&(axis, value)| {
                        p.known_coordinates[axis] != value
                            || p.branches
                                .iter()
                                .any(|b| b.state.coordinates[axis] != value)
                    })
                    || !transition.log_likelihood.is_finite()
                    || !joint_wealth(p).is_finite()
                {
                    return Err(unsupported());
                }
                Ok(transition)
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn disintegrate_endpoints(
        &self,
        prior: &JointPosterior,
        flow: &str,
        label: &str,
        end: f64,
        dt: f64,
        observed: &[(usize, f64)],
    ) -> Result<JointTransition> {
        if self.law.path_risk.is_some()
            || self.mark_wealth.is_some()
            || !self.model.risk_budgets.is_empty()
            || !self.observation.quote_edges.is_empty()
            || observed
                .iter()
                .any(|(axis, _)| self.model.truncated_axes.contains(axis))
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
            // endpoint_log_density integrates process noise from a point. A
            // prior Gaussian has a distinct predictive and conditional law.
            if branch.covariance.is_some()
                || !branch.pending.is_empty()
                || !branch.unnotified.is_empty()
                || !branch.commands.is_empty()
                || branch.order_keys.iter().any(Option::is_some)
                || observed.iter().any(|&(axis, _)| {
                    branch.state.coordinates[axis] != prior.known_coordinates[axis]
                })
            {
                return Err(unsupported());
            }
            let mode = branch.state.mode;
            let f = self.model.joint_flow(&branch.state, flow)?;
            if f.scheduled.is_some() || self.law.activations_of(mode).next().is_some() {
                return Err(unsupported());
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
            if advanced.state.coordinates.iter().any(|x| !x.is_finite()) {
                return Err(unsupported());
            }
            let log_density =
                endpoint_log_density(f, observed, n, &advanced.state.coordinates, dt)?;
            for &(axis, value) in observed {
                advanced.state.coordinates[axis] = value;
            }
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
                    if observed_joint_label(&mark.label) == label
                        && observed
                            .iter()
                            .any(|&(axis, _)| !reset_axis_is(&mark.reset, axis, 1.0, 0.0))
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
                next.add_accrued_wealth(dt * constant(&f.wealth_rate[i])?)?;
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
        for &(axis, value) in observed {
            posterior.known_coordinates[axis] = value;
        }
        self.observation
            .advance_known_clocks(self.model, &mut posterior, flow, dt)?;
        let log_likelihood = scale + normalize_joint(&mut posterior)?.ln();
        self.model.validate_joint(self.law, &posterior)?;
        Ok(JointTransition {
            expected_wealth: joint_wealth(&posterior),
            posterior,
            log_likelihood,
            operator_error: JointOperatorError::from_projection(None),
            support_projection: None,
        })
    }
}
