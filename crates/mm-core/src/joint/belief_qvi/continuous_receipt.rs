//! Measurement support for canonical receipts and visible market coordinates.
//! No continuous likelihood is inferred from a control cubature node.
use super::*;

fn constant_field(field: &Affine, dimension: usize) -> Option<f64> {
    (field.coefficients.len() == dimension
        && field.coefficients.iter().all(|c| *c == 0.0)
        && field.nonlinear.is_empty()
        && field.intercept.is_finite())
    .then_some(field.intercept)
}

fn unsupported() -> String {
    qvi::OUTSIDE_SUPPORT.into()
}

/// The same refusal with where and why, for the service's model record.
fn unsupported_at(detail: impl std::fmt::Display) -> String {
    format!("{}: {detail}", qvi::OUTSIDE_SUPPORT)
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
        prior_support: Option<JointSupportProjection>,
        project: F,
    ) -> Result<JointTransition>
    where
        F: FnOnce(&mut JointTransition) -> Result<()>,
    {
        let has_potential_diffusion =
            !observed.is_empty() && self.law.has_potential_diffusion(self.model);
        // Even an exactly Gaussian latent transition is not a measurement
        // contract for a rounded Binance wire price or derived L2 coordinate.
        // Only explicit exact-endpoint callers may request a Lebesgue score.
        let atomic = (!observed.is_empty())
            .then(|| self.validate_canonical_point_reset(flow, observation, observed));
        let uncertain = !observed.is_empty()
            && prior.branches.iter().any(|b| b.mass > 0.0 && b.covariance.is_some());
        let coordinate_law = match atomic {
            Some(Err(_))
                if (has_potential_diffusion || uncertain)
                    && self.visible_receipt(observation, observed) =>
            {
                super::evolution::ReceivedCoordinateLaw::Anchored
            }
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
            prior_support,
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
                    if self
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
}

/// ln P(cell), and the mean and variance of X ~ N(mean, sd^2) given that X
/// lies in the tick cell [y - 1/2, y + 1/2]. A point law is the cell
/// indicator with the point itself. Far in a tail, where the cell
/// probability underflows, the truncated law is the cell's near end plus
/// an exponential of rate |end - mean| / sd^2, cut at the cell width.
fn tick_cell_moments(y: f64, mean: f64, sd: f64) -> (f64, f64, f64) {
    if sd == 0.0 {
        let hit = (y - mean).abs() <= 0.5;
        return (if hit { 0.0 } else { f64::NEG_INFINITY }, mean, 0.0);
    }
    let r = std::f64::consts::SQRT_2;
    let (lo, hi) = (y - 0.5, y + 0.5);
    let a = (lo - mean) / sd;
    let b = (hi - mean) / sd;
    let pdf = |z: f64| (-0.5 * z * z).exp() / (std::f64::consts::TAU).sqrt();
    let z = if a > 0.0 {
        0.5 * (libm::erfc(a / r) - libm::erfc(b / r))
    } else if b < 0.0 {
        0.5 * (libm::erfc(-b / r) - libm::erfc(-a / r))
    } else {
        1.0 - 0.5 * libm::erfc(b / r) - 0.5 * libm::erfc(-a / r)
    };
    if z > 1e-300 {
        let (pa, pb) = (pdf(a), pdf(b));
        let shift = (pa - pb) / z;
        let m = mean + sd * shift;
        let v = sd * sd * (1.0 + (a * pa - b * pb) / z - shift * shift);
        return (z.min(1.0).ln(), m.clamp(lo, hi), v.clamp(0.0, 1.0 / 12.0 + 1e-12));
    }
    // Tail: exponential approximation from the nearer end.
    let (end, toward) = if mean < lo { (lo, 1.0) } else { (hi, -1.0) };
    let rate = (end - mean).abs() / (sd * sd);
    let width = 1.0_f64;
    let e = (-rate * width).exp();
    let tail_mean = 1.0 / rate - width * e / (1.0 - e);
    let tail_var = (1.0 / (rate * rate) - width * width * e / ((1.0 - e) * (1.0 - e))).max(0.0);
    (
        log_density(y, mean, sd),
        end + toward * tail_mean.clamp(0.0, width),
        tail_var.min(1.0 / 12.0),
    )
}

fn log_density(y: f64, mean: f64, sd: f64) -> f64 {
    let z = (y - mean) / sd;
    -0.5 * z * z - sd.ln() - 0.5 * std::f64::consts::TAU.ln()
}

impl JointKernel<'_> {
    /// Whether `observed` are directly visible market coordinates (official
    /// mark, best bid and ask, depth imbalance) of a source packet without
    /// its own event: `anchor_visible` is their measurement law.
    pub(super) fn visible_receipt(
        &self,
        observation: &JointObservation,
        observed: &[(usize, f64)],
    ) -> bool {
        let prefix = self.model.hidden_states.saturating_sub(1);
        let mut seen = std::collections::BTreeSet::new();
        matches!(observation, JointObservation::Side { .. })
            && !observed.is_empty()
            && observed.iter().all(|&(axis, value)| {
                value.is_finite()
                    && seen.insert(axis)
                    && axis >= prefix
                    && axis < self.model.dimension
                    && (self.observation.direct_axes.contains(&axis)
                        || self.observation.clock_axes.contains(&axis))
            })
            && observed
                .iter()
                .any(|(axis, _)| !self.observation.clock_axes.contains(axis))
    }

    /// Condition the endpoint posterior on directly visible coordinates.
    ///
    /// A best quote no flow diffuses lies on the tick grid in every atom; its
    /// report is an exact observation and the update keeps the atoms at the
    /// reported tick (exact Bayes, no moment closure). The remaining axes:
    ///
    /// Branches that agree on everything except their diffusing coordinates
    /// and accrued wealth are one context: their atoms are the context's
    /// predictive law of those coordinates, with its first two moments. Each
    /// observed axis is conditioned in turn: a tick axis by the probability
    /// of the reported tick cell, another axis by its density, both under
    /// the context's Gaussian moment law. Every atom then moves by the
    /// Gaussian gain, x' = x + K (y − x_O) with K = C_·O C_OO⁻¹: the
    /// context's mean and covariance become exactly the conditional ones.
    /// An exactly observed axis becomes the reported value; a diffusing tick
    /// axis is a latent price and keeps its truncated conditional mean and
    /// variance in the cell (the report is its known coordinate). An axis without
    /// covariance with the observed ones does not move. Returns the log
    /// likelihood of the packet. Moment matching of a non-Gaussian
    /// predictive is an approximation without a certified error.
    /// Whether the law of `axes` is the same on every path: in every mode's
    /// `flow` their drift and variance are the same fields, with no
    /// coefficient on the hidden-hypothesis prefix, no nonlinear term, and
    /// on no other axis; and no FIFO touch axis is among them (a fill
    /// resets those).
    fn common_density_axes(&self, flow: &str, axes: &[usize]) -> bool {
        let prefix = self.model.hidden_states.saturating_sub(1);
        let touch = self.law.fifo.as_ref().map(|f| f.touch_axes);
        axes.iter().all(|&axis| {
            if touch.is_some_and(|t| t.contains(&axis)) {
                return false;
            }
            let own = |f: &Affine| f.nonlinear.is_empty()
                && f.coefficients.iter().enumerate().all(|(i, c)| *c == 0.0 || (i == axis && i >= prefix));
            let mut first: Option<(Vec<u8>, Vec<u8>)> = None;
            self.model.modes.iter().flat_map(|mode| &mode.flows).filter(|f| f.id == flow).all(|f| {
                let (Some(drift), Some(variance)) = (f.drift.get(axis), f.variance.get(axis)) else { return false };
                if !own(drift) || !own(variance) {
                    return false;
                }
                // A common diffusion factor loading the axis keeps its law
                // path-independent when its variance is a constant (no
                // coordinate or nonlinear term); its loading and variance
                // must be the same in every mode (compared below).
                let free = |v: &Affine| v.nonlinear.is_empty() && v.coefficients.iter().all(|c| *c == 0.0);
                let mut factors = Vec::new();
                for factor in &f.factors {
                    let loading = factor.loadings.get(axis).copied().unwrap_or(0.0);
                    if loading != 0.0 {
                        if !free(&factor.variance) {
                            return false;
                        }
                        factors.push((loading.to_bits(), serde_json::to_vec(&factor.variance).unwrap_or_default()));
                    }
                }
                let key = (serde_json::to_vec(drift).unwrap_or_default(), serde_json::to_vec(&(variance, factors)).unwrap_or_default());
                match &first {
                    None => { first = Some(key); true }
                    Some(k) => *k == key,
                }
            })
        })
    }

    pub(super) fn anchor_visible(
        &self,
        posterior: &mut JointPosterior,
        flow: &str,
        observed: &[(usize, f64)],
    ) -> Result<(f64, f64, Option<f64>)> {
        if posterior.branches.iter().any(|b| b.covariance.is_some()) {
            return Err(unsupported_at("visible receipt on a Gaussian-covariance branch"));
        }
        // A receipt clock (the age of the source's own last packet) is set
        // by the receipt itself: a deterministic reset, not evidence.
        let (clocks, observed): (Vec<(usize, f64)>, Vec<(usize, f64)>) = observed
            .iter()
            .partition(|(axis, _)| self.observation.clock_axes.contains(axis));
        let observed = observed.as_slice();
        let density_axes: Vec<usize> = observed.iter().map(|(axis, _)| *axis)
            .filter(|axis| !self.observation.tick_axes.contains(axis)).collect();
        for branch in &mut posterior.branches {
            for &(axis, value) in &clocks {
                branch.state.coordinates[axis] = value;
            }
        }
        for &(axis, value) in &clocks {
            posterior.known_coordinates[axis] = value;
        }
        let n = self.model.dimension;
        let prefix = self.model.hidden_states.saturating_sub(1);
        // Axes moved by a diffusion in any flow the branches are in.
        let mut diffusing = std::collections::BTreeSet::new();
        for branch in posterior.branches.iter() {
            let f = self.model.joint_flow(&branch.state, flow)?;
            for (axis, field) in f.variance.iter().enumerate() {
                if constant_field(field, n) != Some(0.0) {
                    diffusing.insert(axis);
                }
            }
            for factor in &f.factors {
                if constant_field(&factor.variance, n) != Some(0.0) {
                    for (axis, loading) in factor.loadings.iter().enumerate() {
                        if *loading != 0.0 {
                            diffusing.insert(axis);
                        }
                    }
                }
            }
        }
        // A tick axis no flow diffuses (the best quotes: only discrete
        // source updates move them, by whole ticks) has every atom on the
        // tick grid. Its report y is then an exact observation of the atom,
        // P(y | x) = 1{x = y}, and the exact Bayes update keeps the atoms at
        // y: the other coordinates' conditional law is what those atoms
        // carry, with no moment closure, gain or variance collapse. The
        // grid is checked, not assumed; an atom off the grid refuses.
        let endpoint_total: f64 = posterior.branches.iter().map(|b| b.mass).sum();
        let (exact, observed): (Vec<(usize, f64)>, Vec<(usize, f64)>) = observed
            .iter()
            .partition(|(axis, _)| {
                self.observation.tick_axes.contains(axis) && !diffusing.contains(axis)
            });
        let observed = observed.as_slice();
        let mut exact_log = 0.0;
        if !exact.is_empty() {
            let mut kept = 0.0_f64;
            let mut retained = Vec::with_capacity(posterior.branches.len());
            for mut branch in std::mem::take(&mut posterior.branches) {
                let mut hit = true;
                for &(axis, y) in &exact {
                    let x = branch.state.coordinates[axis];
                    if (x - x.round()).abs() > 1e-9 * x.abs().max(1.0) {
                        return Err(unsupported_at(format!(
                            "visible tick axis {axis} has an atom off the tick grid ({x})"
                        )));
                    }
                    hit &= x.round() == y.round();
                }
                if hit {
                    for &(axis, y) in &exact {
                        branch.state.coordinates[axis] = y;
                    }
                    kept += branch.mass;
                    retained.push(branch);
                }
            }
            if !(kept > 0.0) || !(endpoint_total > 0.0) {
                return Err(unsupported_at(format!(
                    "no posterior atom at the reported ticks {exact:?}"
                )));
            }
            exact_log = (kept / endpoint_total).ln();
            posterior.branches = retained.into();
            for &(axis, y) in &exact {
                posterior.known_coordinates[axis] = y;
            }
            if observed.is_empty() {
                // Keep the endpoint's own total; only the relative
                // evidence of the packet reweights it.
                normalize_joint(posterior)?;
                for branch in &mut posterior.branches {
                    branch.mass = positive_product(branch.mass, endpoint_total)?;
                }
                return Ok((exact_log, 0.0, Some(0.0)));
            }
        }
        for &(axis, _) in observed {
            diffusing.insert(axis);
        }
        if diffusing.iter().any(|&axis| axis < prefix) {
            return Err(unsupported_at("visible receipt on a posterior simplex axis"));
        }
        // Continuous vector of a context: its diffusing axes, then wealth.
        let axes: Vec<usize> = diffusing.into_iter().collect();
        let k = axes.len() + 1;
        let position = |axis: usize| axes.iter().position(|a| *a == axis);
        let observed_at: Vec<(usize, f64, bool)> = observed
            .iter()
            .map(|&(axis, value)| {
                position(axis)
                    .map(|i| (i, value, self.observation.tick_axes.contains(&axis)))
                    .ok_or_else(|| unsupported_at(format!("visible axis {axis} outside the diffusing axes")))
            })
            .collect::<Result<_>>()?;
        let vector = |branch: &JointBranch| -> Vec<f64> {
            axes.iter()
                .map(|&axis| branch.state.coordinates[axis])
                .chain(std::iter::once(branch.accrued_wealth))
                .collect()
        };
        let mut contexts: std::collections::BTreeMap<Vec<u8>, Vec<JointBranch>> =
            std::collections::BTreeMap::new();
        for branch in posterior.branches.iter() {
            if branch.mass == 0.0 {
                continue;
            }
            let mut key = branch.clone();
            key.mass = 0.0;
            for &axis in &axes {
                key.state.coordinates[axis] = 0.0;
            }
            key.accrued_wealth = 0.0;
            key.accrued_wealth_bounds = qvi::cell_enclosure::Interval::point(0.0);
            let key = serde_json::to_vec(&key).map_err(|e| e.to_string())?;
            contexts.entry(key).or_default().push(branch.clone());
        }
        let prior_mass: f64 = contexts.values().flatten().map(|b| b.mass).sum();
        // Per context: its atoms with their continuous vectors, the gains
        // of the sequential conditioning and the log likelihood.
        let mut conditioned = Vec::new();
        let mut densities: Vec<f64> = Vec::new();
        let mut first_failure: Option<String> = None;
        for (_, atoms) in contexts {
            let mass: f64 = atoms.iter().map(|b| b.mass).sum();
            let points: Vec<Vec<f64>> = atoms.iter().map(vector).collect();
            let mut mean = vec![0.0; k];
            for (atom, point) in atoms.iter().zip(&points) {
                for (m, x) in mean.iter_mut().zip(point) {
                    *m += atom.mass / mass * x;
                }
            }
            let mut cov = vec![0.0; k * k];
            for (atom, point) in atoms.iter().zip(&points) {
                let w = atom.mass / mass;
                for i in 0..k {
                    for j in 0..k {
                        cov[i * k + j] += w * (point[i] - mean[i]) * (point[j] - mean[j]);
                    }
                }
            }
            // Sequential conditioning on each observed axis, given the axes
            // before it. A tick axis reports the cell [y - 1/2, y + 1/2] of
            // the latent coordinate: its likelihood is the cell probability,
            // and the other coordinates are conditioned on the latent value
            // lying in the cell (truncated-Gaussian moments m_t, v_t), while
            // the visible coordinate itself becomes the reported fact y.
            // Another axis is an exact observation (m_t = y, v_t = 0). Each
            // step is a deterministic atom map
            //   x' = x + K ((m_t - mu) + (alpha - 1)(x_X - mu)),
            //   K = C_.X / sigma^2, alpha = sqrt(v_t / sigma^2),
            // after which the atoms have mean mu + K (m_t - mu) and
            // covariance C - K C_X. + K v_t K^T, the conditional moments.
            let mut steps: Vec<(usize, f64, f64, f64, f64, Vec<f64>, bool)> = Vec::new();
            let mut log_likelihood = 0.0;
            let mut density_log = 0.0;
            let mut current = mean.clone();
            for &(i, y, tick) in &observed_at {
                let variance = cov[i * k + i];
                let scale = 1e-24 * current[i].abs().max(1.0).powi(2);
                let sd = if variance > scale { variance.sqrt() } else { 0.0 };
                let mu = current[i];
                let (term, conditional_mean, conditional_variance) = if tick {
                    let (term, m, v) = tick_cell_moments(y, mu, sd);
                    (term, m, v)
                } else if sd == 0.0 {
                    let hit = (y - mu).abs() <= 1e-12 * y.abs().max(1.0);
                    (if hit { 0.0 } else { f64::NEG_INFINITY }, y, 0.0)
                } else {
                    (log_density(y, mu, sd), y, 0.0)
                };
                log_likelihood += term;
                if !tick {
                    density_log += term;
                }
                if !log_likelihood.is_finite() {
                    if first_failure.is_none() {
                        first_failure = Some(format!(
                            "axis {} reported {y} against predicted mean {mu} sd {sd} ({} atoms)",
                            axes[i], atoms.len()
                        ));
                    }
                    break;
                }
                let gain: Vec<f64> = if sd == 0.0 {
                    (0..k).map(|j| if j == i { 1.0 } else { 0.0 }).collect()
                } else {
                    (0..k).map(|j| cov[j * k + i] / variance).collect()
                };
                let alpha = if sd == 0.0 { 0.0 } else { (conditional_variance / variance).max(0.0).sqrt() };
                for j in 0..k {
                    current[j] += gain[j] * (conditional_mean - mu);
                }
                // A diffusing tick axis is a latent continuous price: it keeps
                // its truncated conditional mean and variance inside the
                // reported cell; the report itself is the known coordinate.
                // An exactly observed axis becomes the reported value.
                if !tick {
                    current[i] = y;
                }
                if sd > 0.0 {
                    let shrink = 1.0 - alpha * alpha;
                    let row: Vec<f64> = (0..k).map(|j| cov[i * k + j]).collect();
                    for a in 0..k {
                        for b in 0..k {
                            cov[a * k + b] -= shrink * gain[a] * row[b];
                        }
                    }
                }
                // An exactly observed coordinate is the reported fact.
                if !tick {
                    for j in 0..k {
                        cov[i * k + j] = 0.0;
                        cov[j * k + i] = 0.0;
                    }
                }
                steps.push((i, y, mu, conditional_mean, alpha, gain, tick));
            }
            if !log_likelihood.is_finite() {
                continue;
            }
            densities.push(density_log);
            conditioned.push((mass, atoms, points, steps, log_likelihood));
        }
        // Relative evidence in log space: a stale or badly predicted packet
        // can have a log likelihood far below the f64 range of exp, the
        // same for every context.
        let top = conditioned
            .iter()
            .map(|c| c.4)
            .fold(f64::NEG_INFINITY, f64::max);
        if !top.is_finite() {
            return Err(unsupported_at(format!(
                "no context supports the visible receipt; first: {}",
                first_failure.as_deref().unwrap_or("no positive-mass context")
            )));
        }
        let mut measure = JointBranchMeasure::new(self.law.maximum_branches)
            .retain_bounded()
            .at_stage("visible", posterior.time);
        let mut relative = 0.0_f64;
        let mut underflowed = false;
        for (mass, atoms, points, steps, log_likelihood) in conditioned {
            let likelihood = (log_likelihood - top).exp();
            underflowed |= likelihood == 0.0;
            relative += mass / prior_mass * likelihood;
            for (mut atom, mut point) in atoms.into_iter().zip(points) {
                for (i, y, mu, conditional_mean, alpha, gain, tick) in &steps {
                    let shift = (conditional_mean - mu) + (alpha - 1.0) * (point[*i] - mu);
                    for j in 0..k {
                        point[j] += gain[j] * shift;
                    }
                    if !*tick {
                        point[*i] = *y;
                    }
                }
                for (slot, &axis) in axes.iter().enumerate() {
                    atom.state.coordinates[axis] = point[slot];
                }
                for &(axis, value) in observed {
                    if !self.observation.tick_axes.contains(&axis) {
                        atom.state.coordinates[axis] = value;
                    }
                }
                let moved = point[k - 1] - atom.accrued_wealth;
                atom.accrued_wealth = point[k - 1];
                atom.accrued_wealth_bounds = atom.accrued_wealth_bounds
                    .add(qvi::cell_enclosure::Interval::point(moved))?;
                if likelihood > 0.0 {
                    atom.mass = positive_product(atom.mass, likelihood)?;
                    measure.insert(atom)?;
                }
            }
        }
        let evidence_log = top + relative.ln() + exact_log;
        if measure.len() == 0 || !(relative > 0.0) || !evidence_log.is_finite() {
            return Err(unsupported_at(format!("visible receipt evidence {evidence_log} on {} atoms", measure.len())));
        }
        // Omitted posterior mass of this conditioning, as odds against the
        // retained mass (both in the measure's units): atoms past the
        // capacity, and contexts whose relative likelihood underflowed
        // (each below f64::MIN_POSITIVE times its share of the prior mass).
        let escaped = measure.escaped().upper
            + if underflowed { prior_mass * f64::MIN_POSITIVE } else { 0.0 };
        posterior.branches = measure.into_belief();
        let retained: f64 = posterior.branches.iter().map(|b| b.mass).sum();
        let omitted_odds = if escaped > 0.0 {
            (escaped / retained) * (1.0 + 16.0 * f64::EPSILON)
        } else {
            0.0
        };
        if !omitted_odds.is_finite() || omitted_odds < 0.0 {
            return Err(unsupported_at(format!("visible receipt omitted odds {omitted_odds}")));
        }
        for &(axis, value) in observed {
            posterior.known_coordinates[axis] = value;
        }
        // Keep the endpoint's own total (its survival is already in the
        // transition): only the packet's relative evidence reweights it.
        normalize_joint(posterior)?;
        for branch in &mut posterior.branches {
            branch.mass = positive_product(branch.mass, endpoint_total)?;
        }
        // The density factor of the non-tick axes is common to every path,
        // the omitted ones included, when each context gives it the same
        // value and the axes' law cannot depend on the hidden hypothesis,
        // the mode or a jump (`common_density_axes`): then it bounds them.
        let common_density = match densities.first() {
            Some(&first) if densities.iter().all(|d| (d - first).abs() <= 1e-9 * first.abs().max(1.0))
                && self.common_density_axes(flow, &density_axes) => Some(first),
            None => Some(0.0),
            _ => None,
        };
        Ok((evidence_log, omitted_odds, common_density))
    }
}
