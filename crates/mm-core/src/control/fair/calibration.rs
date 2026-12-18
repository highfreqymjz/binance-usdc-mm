//! Non-overlapping prospective windows by horizon and excitation regime.
//! Every window is priced with the coefficients known at its origin.
use super::*;
use std::collections::BTreeMap;

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Calibration {
    basis: String,
    /// Freeze clocks for this fitted basis so a rate revision cannot
    /// continually postpone an open deadline or pool incompatible horizons.
    public_ns: Vec<u64>,
    support_ns: u64,
    refinement_epoch: u32,
    refined_ns: std::collections::BTreeSet<u64>,
    refresh_ns: Option<u64>,
    next_refresh_ns: Option<u64>,
    last_failure: Option<String>,
    scores: [BTreeMap<u64, Scores>; 2],
    pending: BTreeMap<u64, Origin>,
    opened: Option<(u64, u64, f64, f64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Origin {
    regime: usize,
    end: u64,
    valid_until: u64,
    start: f64,
    last: f64,
    x: f64,
    proposal: Option<f64>,
    predicted_change: Option<f64>,
    frozen: Option<joint_covariance::Frozen>,
    qv: f64,
    discount: f64,
    jumps: Vec<f64>,
    errors: Vec<f64>,
    imbalance: f64,
    last_imbalance: Option<f64>,
    sensitivity: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Scores {
    joint: joint_covariance::Joint,
    estimating_equations: CalibrationFactor,
    windows: u64,
    last_end: u64,
    mass: f64,
    square: f64,
    x: f64,
    y: f64,
    var_x: f64,
    cov_xy: f64,
    var_y: f64,
    qv: f64,
    // Raw prediction error = flow + liquidity + residual. Cross terms
    // remain signed. Row squares separate co-movement from marginal risk.
    components: [f64; 4],
    covariance: [[f64; 4]; 4],
    row_squares: f64,
    validation_mass: f64,
    validated: u64,
    validated_raw_loss: f64,
    validation_square: f64,
    mid_loss: f64,
    fair_loss: f64,
    fair_bias: f64,
    downside: [f64; 2],
    gain_mean: f64,
    gain_variance: f64,
    error_variance: f64,
    proposal_mass: f64,
    proposal_xy: f64,
    proposal_xx: f64,
}

/// Weighted estimating equations for slope, intercept and the independent
/// prospective gain. R'R is the sum of squared-weight row products, including
/// all cross moments. Absence of a proposal contributes no gain score.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct CalibrationFactor([[f64; 7]; 7]);

impl CalibrationFactor {
    fn insert(&mut self, decay: f64, x: f64, y: f64, p: Option<f64>) -> Result<()> {
        let mut row = [1., x, y, x * x, x * y, 0., 0.];
        if let Some(p) = p {
            row[5] = p * p;
            row[6] = p * y;
        }
        if row.iter().any(|a| !a.is_finite()) {
            return Err("invalid calibration observation".into());
        }
        for i in 0..7 {
            let r = &mut self.0[i];
            for v in &mut r[i..] {
                *v *= decay;
            }
            if row[i] == 0. {
                continue;
            }
            let norm = r[i].hypot(row[i]);
            if !norm.is_finite() {
                return Err("invalid calibration factor".into());
            }
            let (c, s) = (r[i] / norm, row[i] / norm);
            r[i] = norm;
            for j in i + 1..7 {
                (r[j], row[j]) = (c * r[j] + s * row[j], c * row[j] - s * r[j]);
            }
        }
        Ok(())
    }

    fn project(&self, fit: &Scores, forecast: f64) -> Result<[[f64; 2]; 2]> {
        let (w, b) = fit.proposal().ok_or("missing calibration proposal")?;
        let gain = if fit.proposal_xx > 0. {
            (fit.proposal_xy / fit.proposal_xx).clamp(0.,1.)
        } else { 0. };
        let mut cov = [[0.; 2]; 2];
        for &[one, x, y, xx, xy, pp, py] in &self.0 {
            let residual = y - w * x - b * one;
            let dw = if fit.cov_xy < 0. || fit.cov_xy > fit.var_x {
                0.
            } else {
                (xy - w * xx - b * x - fit.x * residual) / (fit.var_x * fit.mass)
            };
            let db = residual / fit.mass - fit.x * dw;
            let dg = if fit.proposal_xy <= 0. || fit.proposal_xy > fit.proposal_xx {
                0.
            } else {
                (py - gain * pp) / (fit.proposal_xx * fit.proposal_mass)
            };
            let influence = [forecast * (gain * dw + w * dg), gain * db + b * dg];
            for i in 0..2 {
                for j in 0..2 {
                    cov[i][j] += influence[i] * influence[j];
                }
            }
        }
        if cov.iter().flatten().any(|v| !v.is_finite()) {
            return Err("nonfinite calibration covariance".into());
        }
        Ok(cov)
    }
}

fn regime(base: &[f64], rates: &[f64]) -> usize {
    // Endogenous intensity exceeds exogenous intensity.
    usize::from(rates.iter().sum::<f64>() > 2. * base.iter().sum::<f64>())
}

impl Scores {
    fn effective(&self) -> f64 {
        self.mass * self.mass / self.square
    }

    fn proposal(&self) -> Option<(f64, f64)> {
        let variance = self.var_x;
        if !(self.effective() > 2. && variance.is_finite() && self.var_y > 0.) {
            return None;
        }
        if variance <= 0. {
            return None;
        }
        let weight = (self.cov_xy / variance).clamp(0., 1.);
        let offset = self.y - weight * self.x;
        (weight.is_finite() && offset.is_finite()).then_some((weight, offset))
    }

    // Proposals learn independently before any production price exists.
    fn coefficients(&self) -> Option<(f64, f64)> {
        let (w, b) = self.proposal()?;
        if !(self.proposal_mass > 0. && self.proposal_xy.is_finite()) {
            return None;
        }
        if self.proposal_xx <= 0. || self.proposal_xy <= 0. { return None; }
        let gain = (self.proposal_xy / self.proposal_xx).min(1.);
        let weight = w * gain;
        (weight.is_finite()).then_some((weight, b * gain))
    }
    // Only fall back to mid after a frozen proposal has matured.
    fn pricing_coefficients(&self) -> Option<(f64, f64)> {
        self.proposal()?;
        if !(self.proposal_mass>0. && self.proposal_xy.is_finite()
            && self.proposal_xx.is_finite() && self.proposal_xx>=0.) {return None;}
        if self.proposal_xx==0. || self.proposal_xy<=0. {return Some((0.,0.));}
        self.coefficients()
    }
    fn rank(&self, horizon: u64) -> Option<f64> {
        self.objective(horizon)
    }
    fn objective(&self, horizon: u64) -> Option<f64> {
        self.pricing_coefficients()?;
        let n = self.validation_mass.powi(2) / self.validation_square;
        if !(n.is_finite() && n > 1. && self.var_y > 0. && self.mid_loss > 0. && self.qv > 0.) {
            return None;
        }
        let gain = self.gain_mean;
        let se = (self.gain_variance / (n - 1.)).sqrt();
        let value = (gain - se) * 1e9 / horizon as f64;
        value.is_finite().then_some(value)
    }

    fn blocker(&self, h: u64) -> Option<&'static str> {
        if !(self.effective() > 2.) {
            return Some("regression_effective_sample");
        }
        if !(self.var_y > 0.) {
            return Some("no_mid_variation");
        }
        if !(self.var_x > 0.) {
            return Some("no_raw_prediction_variation");
        }
        if self.proposal().is_none() {
            return Some("invalid_slope");
        }
        if !(self.proposal_mass > 0.) {
            return Some("missing_proposal_variation");
        }
        if self.pricing_coefficients().is_none() {
            return Some("invalid_forward_covariance");
        }
        if !self.joint.ready() {
            return Some("joint_effective_sample");
        }
        if self.objective(h).is_none() {
            return Some("paired_sample_or_variation");
        }
        None
    }

    fn record(&mut self, o: Origin) -> Result<()> {
        if o.end <= self.last_end || !o.discount.is_finite() || o.discount < 0. {
            return Err("invalid fair window chronology or discount".into());
        }
        let decay = (-o.discount * (o.end - self.last_end) as f64 * 1e-9).exp();
        self.joint.discount(decay);
        self.last_end = o.end;
        self.windows = self.windows.saturating_add(1);
        let previous = self.mass * decay;
        self.mass = previous + 1.;
        self.square = self.square * decay * decay + 1.;
        let y = o.last - o.start;
        let x = o.x;
        self.estimating_equations.insert(decay, x, y, o.proposal)?;
        let flow = o.errors.iter().sum::<f64>();
        // Normalized weighted Welford updates avoid subtracting nearly
        // equal raw moments when the fitted forecast varies by sub-ticks.
        let (dx, dy) = (x - self.x, y - self.y);
        let share = 1. / self.mass;
        let retained = previous / self.mass;
        self.var_x = retained * (self.var_x + share * dx * dx);
        self.cov_xy = retained * (self.cov_xy + share * dx * dy);
        self.var_y = retained * (self.var_y + share * dy * dy);
        self.x += share * dx;
        self.y += share * dy;
        self.qv += share * (o.qv - self.qv);
        self.proposal_mass *= decay;
        if let Some(p) = o.proposal {
            self.proposal_mass += 1.;
            self.proposal_xy += (p * y - self.proposal_xy) / self.proposal_mass;
            self.proposal_xx += (p * p - self.proposal_xx) / self.proposal_mass;
        }
        self.validation_mass *= decay;
        self.validation_square *= decay * decay;
        if let (Some(change), Some(terminal)) = (o.predicted_change, o.last_imbalance) {
            let liquidity = o.sensitivity * (terminal - o.imbalance);
            let v = [flow, liquidity, y - x - flow - liquidity, x - change];
            let frozen = o.frozen.ok_or("missing origin coordinates")?;
            self.joint.observe(frozen, v, o.end)?;
            // No validation from an incompatible coordinate system may
            // certify this projection. Keep the separate raw regression.
            if self.joint.samples == 1 {
                self.validation_mass = 0.;
                self.validation_square = 0.;
                self.validated = 0;
                self.components = [0.; 4];
                self.covariance = [[0.; 4]; 4];
                self.row_squares = 0.;
                self.validated_raw_loss = 0.;
                self.mid_loss = 0.;
                self.fair_loss = 0.;
                self.fair_bias = 0.;
                self.downside = [0.; 2];
                self.gain_mean = 0.;
                self.gain_variance = 0.;
                self.error_variance = 0.;
            }
            let previous = self.validation_mass;
            self.validated = self.validated.saturating_add(1);
            self.validation_mass += 1.;
            self.validation_square += 1.;
            let e = y - change;
            let gain = change * (2. * y - change);
            let share = 1. / self.validation_mass;
            let retained = previous / self.validation_mass;
            self.gain_variance =
                retained * (self.gain_variance + share * (gain - self.gain_mean).powi(2));
            self.gain_mean += share * (gain - self.gain_mean);
            self.error_variance =
                retained * (self.error_variance + share * (e - self.fair_bias).powi(2));
            let delta: [f64; 4] = std::array::from_fn(|i| v[i] - self.components[i]);
            for i in 0..4 {
                self.components[i] += share * delta[i];
                for j in 0..4 {
                    self.covariance[i][j] =
                        retained * (self.covariance[i][j] + share * (delta[i] * delta[j]));
                }
            }
            self.row_squares += (o.errors.iter().map(|x| x * x).sum::<f64>() - self.row_squares)
                / self.validation_mass;
            for (s, sign) in [-1., 1.].into_iter().enumerate() {
                let loss = (sign * e).max(0.);
                self.downside[s] += (loss * loss - self.downside[s]) / self.validation_mass;
            }
            for (mean, value) in [
                (&mut self.validated_raw_loss, (y - x).powi(2)),
                (&mut self.mid_loss, y * y),
                (&mut self.fair_loss, e * e),
                (&mut self.fair_bias, e),
            ] {
                *mean += (value - *mean) / self.validation_mass;
            }
        }
        Ok(())
    }

    pub(super) fn apply(
        &self,
        f: &mut Fair,
        parameter_parts: [f64; 4],
        model: &Model,
        mut gradients: joint_covariance::Blocks,
    ) -> Result<()> {
        let parameter: f64 = parameter_parts.iter().sum();
        let (weight, bias) = self
            .pricing_coefficients()
            .ok_or("unidentified price calibration")?;
        let n = self.validation_mass.powi(2) / self.validation_square;
        let x = f.raw_contribution_ticks.iter().sum::<f64>();
        let variance = self.var_x;
        let scatter = self.error_variance;
        if !(variance > 0. && self.effective() > 2. && n > 1. && n.is_finite()) {
            return Err("unidentified calibration variance".into());
        }
        let calibration_covariance = self.estimating_equations.project(self, x)?;
        let calibration = calibration_covariance[0][0];
        let bias_variance = calibration_covariance[1][1];
        let combined = (calibration + bias_variance + 2. * calibration_covariance[0][1])
            .max(0.)
            .sqrt();
        let impact = f.impact_se_ticks.powi(2);
        let covariance = self.covariance;
        for block in &mut gradients[..5] {
            for v in block {
                *v *= weight;
            }
        }
        gradients[5].push(x);
        gradients[6].push(1.);
        let full = self.joint.project(model, &gradients)?;
        let joint: [[f64; 7]; 7] = std::array::from_fn(|i| std::array::from_fn(|j| full[i][j]));
        let sum = joint.iter().flatten().sum::<f64>();
        let scale = joint.iter().flatten().map(|v| v.abs()).sum::<f64>();
        if !scale.is_finite() || sum < -49. * f64::EPSILON * scale {
            return Err("invalid joint parameter risk".into());
        }
        f.risk = PriceRisk {
            joint_forecast_covariance: full,
            joint_parameter_covariance: joint,
            joint_parameter_variance: sum.max(0.),
            joint_parameter_samples: self.joint.samples,
            estimator_sigma_ticks: [0.; 7],
            variance_bounds: [0.; 2],
            dependence_upper: 0.,
            parameter,
            parameter_parts,
            impact,
            calibration,
            calibration_covariance,
            bias_variance,
            impact_diagonal: 0.,
            impact_cross: 0.,
            validation_bias: self.fair_bias,
            innovation_means: self.components,
            innovation_covariance: covariance,
            count_diagonal_mse: self.row_squares,
            count_cross_mse: covariance[0][0] + self.components[0].powi(2) - self.row_squares,
            validation_windows: n,
        };
        f.paired_windows = self.validated;
        f.effective_windows = self.effective();
        f.mid_mse = self.mid_loss;
        f.raw_mse = self.validated_raw_loss;
        f.price_mse = self.fair_loss;
        f.downside_mse = self.downside;
        f.raw_skill = 1. - self.validated_raw_loss / self.mid_loss;
        f.fair_skill = self.gain_mean / self.mid_loss;
        f.weight = weight;
        f.bias_ticks = bias;
        f.price = f.mid + (weight * x + bias);
        // Forecast uncertainty is epistemic. The paired future return
        // variance is market risk and is never added to it as a second MSE.
        // The separate learners do not identify their mutual correlations.
        // The sharp supremum over all PSD correlation matrices is attained
        // when the signed forecast perturbations are perfectly aligned.
        let [a, b, c, d] = parameter_parts.map(|v| weight.abs() * v.sqrt());
        let parts = [
            a,
            b,
            c,
            d,
            weight.abs() * impact.sqrt(),
            calibration.sqrt(),
            bias_variance.sqrt(),
        ];
        if parts.iter().any(|x| !x.is_finite()) {
            return Err("invalid estimator dispersion".into());
        }
        // Treat the identified calibration pair as a single correlated block.
        let upper = parts[..5].iter().sum::<f64>() + combined;
        let largest = parts[..5].iter().copied().fold(combined, f64::max);
        f.risk.estimator_sigma_ticks = parts;
        // Sharp PSD bounds with fixed marginal variances and unknown correlations.
        f.risk.variance_bounds = [(2. * largest - upper).max(0.).powi(2), upper.powi(2)];
        f.uncertainty_ticks = upper.max(f.risk.joint_parameter_variance.sqrt());
        let diagonal = weight.powi(2) * (parameter + impact) + combined.powi(2);
        f.risk.dependence_upper = (upper.powi(2) - diagonal).max(0.);
        f.volatility_scale = self.var_y / self.qv;
        f.horizon_qv *= f.volatility_scale;
        for v in &mut f.side_lag_qv {
            *v *= f.volatility_scale;
        }
        f.lag_qv = 0.;
        for clock in &mut f.timing {
            clock.expected_qv *= f.volatility_scale;
            clock.shift_variance *= weight.powi(2);
            f.lag_qv = f.lag_qv.max(clock.expected_qv + clock.shift_variance);
        }
        f.error_rate = scatter * 1e9 / f.horizon_ns as f64;
        if !(f.price.is_finite()
            && f.price > 0.
            && f.uncertainty_ticks.is_finite()
            && f.volatility_scale > 0.
            && f.horizon_qv.is_finite()
            && f.lag_qv.is_finite()
            && f.error_rate.is_finite()
            && covariance.iter().flatten().all(|v| v.is_finite()))
        {
            return Err("invalid joint calibrated moments".into());
        }
        Ok(())
    }
}

impl Calibration {
    pub(crate) fn trade(&mut self, row: usize, now: u64) -> Result<()> {
        for o in self.pending.values_mut().filter(|o| now <= o.end) {
            let jump = o.jumps.get(row).ok_or("missing frozen trade impact")?;
            *o.errors
                .get_mut(row)
                .ok_or("missing frozen count exposure")? += jump;
        }
        Ok(())
    }

    pub(super) fn select(
        &self,
        model: &Model,
        base: &[f64],
        rates: &[f64],
        upper: u64,
        operations: Option<[bool; 2]>,
    ) -> Result<(u64, &Scores)> {
        if self.basis != model.market_basis_sha256()? {
            return Err("Fair Value basis warming".into());
        }
        if let Some(reason) = &self.last_failure {
            return Err(format!("Fair Value observation unavailable: {reason}"));
        }
        // Public ranking has no private dependencies. An execution request
        // intersects the ranked horizons with the available entry clocks.
        let execution = if let Some(ops) = operations {
            let clocks = model
                .execution
                .confirmation_latency
                .as_ref()
                .ok_or("no execution timing observations")?;
            if !ops.contains(&true) && clocks.clock(0).is_empty() {
                return Err("no placement timing observations".into());
            }
            if clocks.clock(1).is_empty() {
                return Err("no cancellation timing observations".into());
            }
            Some((clocks, ops))
        } else {
            None
        };
        let regime = regime(base, rates);
        let mut price_available = false;
        self.scores[regime]
            .iter()
            .filter(|(h, _)| **h > 0 && **h <= upper && self.public_ns.contains(h))
            .filter_map(|(&h, s)| {
                if !s.joint.compatible(model) {
                    return None;
                }
                let score = s.rank(h)?;
                price_available = true;
                // Prefer covering a missing side, then feasible amendments.
                // A shorter horizon may still support retention.
                let mut coverage = (false, 0usize);
                if let Some((clocks, ops)) = execution {
                    let fits = |op| clocks.clock(op).first()
                        .is_some_and(|&(t,_)| ((t*1e9).ceil() as u64)<h);
                    coverage.0 = ops.contains(&false) && fits(0);
                    if !coverage.0 && !ops.contains(&true) { return None; }
                    if fits(2) { coverage.1 = ops.iter().filter(|&&a| a).count(); }
                }
                Some((h, s, coverage, score))
            })
            .max_by(|a,b| a.2.cmp(&b.2).then_with(|| a.3.total_cmp(&b.3)))
            .map(|(h,s,_,_)| (h,s))
            .ok_or_else(|| {
                if price_available {
                    "entry latency exceeds every validated pricing horizon".into()
                } else {
                    let mut reasons = BTreeMap::new();
                    for (&h, s) in &self.scores[regime] {
                        let reason = if h > upper || !self.public_ns.contains(&h) {
                            "outside_current_support"
                        } else if let Some(reason) = s.blocker(h) {
                            reason
                        } else if !s.joint.compatible(model) {
                            "joint_layout_changed"
                        } else {
                            continue;
                        };
                        *reasons.entry(reason).or_insert(0usize) += 1;
                    }
                    format!(
                        "no identified forward Fair Value horizon in regime {regime}: {reasons:?}"
                    )
                }
            })
    }

    /// Derivative-free optimization on the exchange nanosecond domain.
    /// Samples are expensive prospective experiments, never interpolated
    /// labels. Bisect the largest unsampled interval as well as the two
    /// intervals adjoining each regime maximum. No unimodality assumption.
    fn refine(&mut self, model: &Model, support: u64, knots: &mut Vec<u64>) {
        self.refined_ns.retain(|&t| t <= support);
        let completed = self
            .scores
            .iter()
            .flat_map(|m| m.values())
            .map(|s| s.windows)
            .max()
            .unwrap_or(0);
        // Doubling information controls computation growth, not eligibility.
        let epoch = u64::BITS - completed.leading_zeros();
        if self.refined_ns.is_empty() || epoch > self.refinement_epoch {
            self.refinement_epoch = epoch;
            self.refined_ns.insert(support);
            let mut mesh = knots.clone();
            mesh.extend(self.refined_ns.iter().copied());
            mesh.push(0); // excluded boundary, never a forecast
            mesh.sort_unstable();
            mesh.dedup();
            let split = |set: &mut std::collections::BTreeSet<u64>, a: u64, b: u64| {
                if b - a > 1 {
                    set.insert(a + (b - a) / 2);
                }
            };
            if let Some(pair) = mesh.windows(2).max_by_key(|w| w[1] - w[0]) {
                split(&mut self.refined_ns, pair[0], pair[1]);
            }
            for scores in &self.scores {
                let observations: Vec<_> = scores
                    .iter()
                    .filter_map(|(&h, s)| {
                        (h <= support && s.joint.compatible(model)).then_some(())?;
                        Some((h, s.objective(h)?))
                    })
                    .collect();
                // A continuous stationary point proposes new deadlines only.
                // The polynomial is never used to price, score, or authorize.
                // Include negative observed scores to bracket narrow maxima.
                let best = observations
                    .iter()
                    .copied()
                    .max_by(|a, b| a.1.total_cmp(&b.1));
                // Only refine the incumbent bracket in each regime. Other
                // basins remain in the widest-interval search. This avoids
                // exponential growth of live covariance factors on noisy cuts.
                for w in observations.windows(3).filter(|w| Some(w[1]) == best) {
                    let [(l, fl), (m, fm), (r, fr)] = [w[0], w[1], w[2]];
                    if fm < fl || fm < fr {
                        continue;
                    }
                    let a = (m - l) as f64;
                    let b = (r - m) as f64;
                    let dl = (fm - fl) / a;
                    let dr = (fr - fm) / b;
                    let curvature = (dr - dl) / (a + b);
                    if curvature >= 0. || !curvature.is_finite() {
                        continue;
                    }
                    let offset = -(dl + curvature * a) / (2. * curvature);
                    if !offset.is_finite() || offset <= -a || offset >= b {
                        continue;
                    }
                    for delta in [offset.floor(), offset.ceil()] {
                        let h = i128::from(m) + delta as i128;
                        if h > i128::from(l) && h < i128::from(r) {
                            self.refined_ns.insert(h as u64);
                        }
                    }
                }
                if let Some((h, _)) = best
                    && let Ok(i) = mesh.binary_search(&h)
                {
                    self.refined_ns.insert(h);
                    if i > 0 {
                        split(&mut self.refined_ns, mesh[i - 1], h);
                    }
                    if i + 1 < mesh.len() {
                        split(&mut self.refined_ns, h, mesh[i + 1]);
                    }
                }
            }
        }
        knots.extend(self.refined_ns.iter().copied());
    }

    pub(crate) fn observe<'a>(
        &mut self,
        model: &Model,
        now: u64,
        mid: f64,
        until: u64,
        features: &[f64],
        memory: impl FnOnce() -> Result<&'a [Vec<f64>]>,
    ) -> Result<()> {
        let basis = model.market_basis_sha256()?;
        if self.basis != basis {
            *self = Self {
                basis,
                ..Default::default()
            };
        }
        self.opened = None;
        self.last_failure = None;
        let imbalance = *features.get(1).ok_or("missing measured imbalance")?;
        let mut due = Vec::new();
        let response = model.public_response.as_deref().map_err(Clone::clone)?;
        let p = &model.market.parameters;
        // Keep a prospective refresh candidate alive through complete
        // windows even when the fitted refresh rate changes every publication.
        let support = support_ns(response.maximum_seconds)?;
        let scale = |rate: f64| -> Result<u64> {
            if !rate.is_finite() || rate <= 0. {
                return Err("invalid fitted time scale".into());
            }
            Ok(((1e9 / rate).ceil() as u64).min(support))
        };
        let refresh = scale(p.book_refresh_hz)?;
        let current = self.refresh_ns.get_or_insert(refresh);
        if *current > support {
            *current = refresh;
        }
        if let Some(next) = self.next_refresh_ns {
            if next > support {
                self.next_refresh_ns = None;
            } else {
                // Never evict an identified horizon in either regime for
                // a challenger that only improves the other regime.
                let mut improves = false;
                let mut loses = false;
                for m in &self.scores {
                    let rank = |h: u64| {
                        m.get(&h)
                            .filter(|s| s.joint.compatible(model))
                            .and_then(|s| s.rank(h))
                    };
                    let incumbent = rank(*current);
                    let candidate = rank(next);
                    improves |= candidate > incumbent;
                    loses |= candidate < incumbent;
                }
                if improves && !loses {
                    *current = next;
                    self.next_refresh_ns = None;
                } else if !improves
                    && next != refresh
                    && self.scores.iter().any(|m| {
                        m.get(&next).is_some_and(|s| {
                            s.validation_square > 0.
                                && s.validation_mass.powi(2) > s.validation_square
                                && s.joint.compatible(model)
                        })
                    })
                {
                    self.next_refresh_ns = None;
                }
            }
        }
        if *current != refresh && self.next_refresh_ns.is_none() {
            self.next_refresh_ns = Some(refresh);
        }
        let mut scales = p
            .beta
            .iter()
            .copied()
            .map(scale)
            .collect::<Result<Vec<_>>>()?;
        scales.push(*current);
        scales.extend(self.next_refresh_ns);
        self.refine(model, support, &mut scales);
        scales.sort_unstable();
        scales.dedup();
        self.support_ns = support;
        self.public_ns = scales;
        let horizons = self.public_ns.clone();
        self.pending.retain(|h, _| horizons.contains(h));
        for scores in &mut self.scores {
            scores.retain(|h, _| horizons.contains(h));
        }
        for h in horizons {
            if let Some(mut o) = self.pending.remove(&h)
                && o.valid_until > now.min(o.end)
            {
                if now <= o.end {
                    o.last = mid;
                    o.valid_until = until;
                    o.last_imbalance = Some(imbalance);
                }
                if now < o.end {
                    self.pending.insert(h, o);
                    continue;
                }
                let score = self.scores[o.regime].entry(h).or_default();
                if score.record(o).is_err() {
                    *score = Scores::default();
                }
            }
            if h as f64 * 1e-9 <= response.maximum_seconds {
                due.push(h);
            }
        }
        if due.is_empty() {
            return Ok(());
        }
        let law = &model.market;
        if !law.adaptive_joint() {
            return Err("invalid joint basis".into());
        }
        let memory = memory()?;
        let (base, rates) = super::super::condition::intensities(law, memory, features)?;
        let regime = regime(&base, &rates);
        let op = response.operator(&law.parameters)?;
        let cut = response.impact_cut(features)?;
        let marks = &cut.moments;
        op.numerical_check(memory, &base, marks)?;
        let jumps: Vec<_> = marks.iter().map(|c| c.jump_ticks).collect();

        for h in due {
            let counts = op.conditional_marks(memory, &base, h)?;
            let mut errors = vec![0.; jumps.len()];
            let mut qv = 0.;
            let mut mix_sensitivity = 0.;
            let mut contribution = [0.; 2];
            for (channel, n) in law.parameters.channels.iter().zip(counts) {
                if let Some(j) = channel.kind.impact_index() {
                    errors[j] = -n * jumps[j];
                    contribution[j % 2] -= errors[j];
                    mix_sensitivity += n * cut.imbalance_slopes[j];
                    qv += n * marks[j].second;
                }
            }
            let x = contribution.iter().sum::<f64>();
            let sensitivity =
                mix_sensitivity + op.imbalance_sensitivity(&law.parameters, features, h, &jumps)?;
            let coeff = self.scores[regime].get(&h).and_then(Scores::pricing_coefficients);
            let frozen = coeff
                .map(|c| joint_covariance::Frozen::capture(model, c))
                .transpose()?;
            let predicted_change = coeff.map(|(w, b)| w * x + b);
            self.pending.insert(
                h,
                Origin {
                    regime,
                    end: now.checked_add(h).ok_or("forecast clock overflow")?,
                    valid_until: until,
                    start: mid,
                    last: mid,
                    x,
                    proposal: self.scores[regime]
                        .get(&h)
                        .and_then(Scores::proposal)
                        .map(|(w, b)| w * x + b),
                    predicted_change,
                    frozen,
                    qv,
                    discount: response.forgetting_per_second,
                    jumps: jumps.clone(),
                    errors,
                    imbalance,
                    last_imbalance: Some(imbalance),
                    sensitivity,
                },
            );
        }
        // Rank after refreshing every joint factor. Report only a forecast
        // whose own window opened on this exact cut.
        if let Ok((h, _)) = self.select(model, &base, &rates, support, None)
            && let Some(o) = self.pending.get(&h)
            && o.end.checked_sub(h) == Some(now)
            && o.regime == regime
            && let Some(change) = o.predicted_change
        {
            self.opened = Some((now, h, o.start, change));
        }
        Ok(())
    }

    pub(crate) fn refuse(&mut self, reason: String) {
        self.interrupt();
        self.last_failure = Some(reason);
    }
    pub(crate) fn diagnostics(&self) -> serde_json::Value {
        let rows: Vec<_> = self
            .scores
            .iter()
            .enumerate()
            .flat_map(|(regime, map)| {
                map.iter().map(move |(&ns, s)| {
                    let (dimension,pivots,bytes,full,update)=s.joint.resources();
                    serde_json::json!({"excitation_dominant":regime==1,"horizon_ns":ns,
                "joint_dimension":dimension,"joint_pivots":pivots,"factor_capacity_bytes":bytes,
                "full_factor_payload_bytes":full,"last_joint_update_ns":update,
                "effective_windows":s.effective(),"effective_pairs":(s.validation_square>0.).then(||s.validation_mass.powi(2)/s.validation_square),
                "blocker":s.blocker(ns),"raw_slope":(s.var_x>0.).then(||s.cov_xy/s.var_x),
                "mid_variance":s.var_y,"raw_variance":s.var_x,"proposal_xy":s.proposal_xy,"proposal_xx":s.proposal_xx,
                "paired_gain":s.gain_mean,"paired_gain_variance":s.gain_variance,
                "joint_samples":s.joint.samples,"joint_ready":s.joint.ready(),"closed":s.windows,"proposal_mass":s.proposal_mass,"coefficients":s.pricing_coefficients(),"paired":s.validated,"gain_lower_ticks2_per_second":s.objective(ns)})
                })
            })
            .collect();
        let largest_gap_ns = std::iter::once(0)
            .chain(self.public_ns.iter().copied())
            .zip(
                self.public_ns
                    .iter()
                    .copied()
                    .chain(std::iter::once(self.support_ns.saturating_add(1))),
            )
            .map(|(l, r)| r.saturating_sub(l).saturating_sub(1))
            .max();
        serde_json::json!({"largest_unsampled_gap_ns":largest_gap_ns,"refinement_epoch":self.refinement_epoch,"refined_ns":self.refined_ns,"public_ns":self.public_ns,"support_ns":self.support_ns,"refresh_ns":self.refresh_ns,"next_refresh_ns":self.next_refresh_ns,
        "open_windows":self.pending.len(),"failure":self.last_failure,"scores":rows,
        "latest_public_prediction":self.opened.map(|(origin,horizon,mid,change)|serde_json::json!({
            "origin_ns":origin,"horizon_ns":horizon,"price_ticks":mid+change,"predicted_change_ticks":change
        }))})
    }
    pub(crate) fn opened(&self, now: u64) -> Option<(u64, u64, f64)> {
        self.opened
            .filter(|o| o.0 == now)
            .map(|(_, h, _, change)| (0, h, change))
    }
    pub(crate) fn paired(&self, basis: &str) -> u64 {
        if self.basis != basis {
            return 0;
        }
        self.scores
            .iter()
            .flat_map(|s| s.values())
            .map(|s| s.validated)
            .max()
            .unwrap_or(0)
    }
    // A newer ticker identifies a label, but not a fresh depth covariate.
    // A ticker-only endpoint supports raw regression, not joint attribution.
    pub(crate) fn advance_labels(&mut self, now: u64, mid: f64, until: u64) {
        self.opened = None;
        self.pending.retain(|&h, o| {
            if o.valid_until <= now.min(o.end) {
                return false;
            }
            if now <= o.end {
                o.last = mid;
                o.last_imbalance = None;
                o.valid_until = until;
            }
            if now >= o.end {
                let score = self.scores[o.regime].entry(h).or_default();
                if score.record(o.clone()).is_err() {
                    *score = Scores::default();
                }
                return false;
            }
            true
        });
    }
    pub(crate) fn interrupt(&mut self) {
        self.pending.clear();
        self.opened = None;
    }
}

#[test]
fn shrink_before_scoring_against_mid() {
    let mut s = Scores {
        mass: 4.,
        square: 4.,
        var_x: 1.,
        var_y: 1.,
        cov_xy: 1.,
        proposal_mass: 4.,
        proposal_xy: 0.25,
        proposal_xx: 1.,
        ..Scores::default()
    };
    assert_eq!(s.coefficients(), Some((0.25, 0.)));
    assert_eq!(s.rank(10), None);
    s.proposal_xy = -0.25;
    assert_eq!(s.coefficients(), None);
}
