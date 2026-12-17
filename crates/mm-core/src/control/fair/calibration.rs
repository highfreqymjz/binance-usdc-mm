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
    execution_ns: [Option<u64>; 3],
    last_failure: Option<String>,
    scores: [BTreeMap<u64, Scores>; 2],
    pending: BTreeMap<u64, Origin>,
    opened: Option<(u64, u64, f64)>,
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
    prediction: Option<f64>,
    qv: f64,
    discount: f64,
    jumps: Vec<f64>,
    errors: Vec<f64>,
    imbalance: f64,
    last_imbalance: f64,
    sensitivity: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Scores {
    joint: joint_covariance::Joint,
    windows: u64,
    last_end: u64,
    mass: f64,
    square: f64,
    x: f64,
    y: f64,
    xx: f64,
    xy: f64,
    yy: f64,
    qv: f64,
    // Raw prediction error = flow + liquidity + residual. Cross terms
    // remain signed. Row squares separate co-movement from marginal risk.
    components: [f64; 4],
    products: [[f64; 4]; 4],
    row_squares: f64,
    validation_mass: f64,
    validated: u64,
    validated_raw_loss: f64,
    validation_square: f64,
    mid_loss: f64,
    fair_loss: f64,
    fair_bias: f64,
    downside: [f64; 2],
    gain_square: f64,
    proposal_mass: f64,
    proposal_xy: f64,
    proposal_xx: f64,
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
        let variance = self.xx - self.x * self.x;
        if !(self.effective() > 2. && variance.is_finite() && self.yy > 0.) {
            return None;
        }
        if variance <= 0. {
            return None;
        }
        let weight = ((self.xy - self.x * self.y) / variance).clamp(0., 1.);
        let offset = self.y - weight * self.x;
        (weight.is_finite() && weight > 0. && offset.is_finite()).then_some((weight, offset))
    }

    // Proposals learn independently before any production price exists.
    fn coefficients(&self) -> Option<(f64, f64)> {
        let (w, b) = self.proposal()?;
        if !(self.proposal_mass > 0.
            && self.proposal_xx > 0.
            && 2. * self.proposal_xy > self.proposal_xx)
        {
            return None;
        }
        let gain = (self.proposal_xy / self.proposal_xx).min(1.);
        let weight = w * gain;
        (weight > 0. && weight.is_finite()).then_some((weight, b * gain))
    }
    fn rank(&self, horizon: u64) -> Option<f64> {
        self.coefficients()?;
        let n = self.validation_mass.powi(2) / self.validation_square;
        if !(n.is_finite()
            && n > 1.
            && self.yy > self.y * self.y
            && self.mid_loss > 0.
            && self.qv > 0.)
        {
            return None;
        }
        let gain = self.mid_loss - self.fair_loss;
        let se = ((self.gain_square - gain * gain).max(0.) / (n - 1.)).sqrt();
        let value = (gain - se) * 1e9 / horizon as f64;
        (value.is_finite() && value > 0.).then_some(value)
    }

    fn record(&mut self, o: Origin) {
        let decay = (-o.discount * o.end.saturating_sub(self.last_end) as f64 * 1e-9).exp();
        self.last_end = o.end;
        self.windows = self.windows.saturating_add(1);
        self.mass = self.mass * decay + 1.;
        self.square = self.square * decay * decay + 1.;
        let y = o.last - o.start;
        let x = o.x;
        let flow = o.errors.iter().sum::<f64>();
        let liquidity = o.sensitivity * (o.last_imbalance - o.imbalance);
        for (mean, value) in [
            (&mut self.x, x),
            (&mut self.y, y),
            (&mut self.xx, x * x),
            (&mut self.xy, x * y),
            (&mut self.yy, y * y),
            (&mut self.qv, o.qv),
        ] {
            *mean += (value - *mean) / self.mass;
        }
        self.proposal_mass *= decay;
        if let Some(p) = o.proposal {
            self.proposal_mass += 1.;
            self.proposal_xy += (p * y - self.proposal_xy) / self.proposal_mass;
            self.proposal_xx += (p * p - self.proposal_xx) / self.proposal_mass;
        }
        self.validation_mass *= decay;
        self.validation_square *= decay * decay;
        if let Some(price) = o.prediction {
            self.validated = self.validated.saturating_add(1);
            self.validation_mass += 1.;
            self.validation_square += 1.;
            let e = o.last - price;
            let v = [
                flow,
                liquidity,
                y - x - flow - liquidity,
                x - (price - o.start),
            ];
            for i in 0..4 {
                self.components[i] += (v[i] - self.components[i]) / self.validation_mass;
                for j in 0..4 {
                    self.products[i][j] +=
                        (v[i] * v[j] - self.products[i][j]) / self.validation_mass;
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
                (&mut self.gain_square, (y * y - e * e).powi(2)),
            ] {
                *mean += (value - *mean) / self.validation_mass;
            }
        }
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
            .coefficients()
            .ok_or("unidentified price calibration")?;
        let n = self.validation_mass.powi(2) / self.validation_square;
        let x = f.raw - f.mid;
        let variance = self.xx - self.x * self.x;
        let scatter = (self.fair_loss - self.fair_bias.powi(2)).max(0.);
        let calibration = if variance > 0. {
            scatter * (x - self.x).powi(2) / variance / (self.effective() - 2.)
        } else {
            0.
        };
        let bias_variance = scatter / (n - 1.);
        let impact = f.impact_se_ticks.powi(2);
        let covariance = std::array::from_fn(|i| {
            std::array::from_fn(|j| self.products[i][j] - self.components[i] * self.components[j])
        });
        for block in &mut gradients[..5] {
            for v in block {
                *v *= weight;
            }
        }
        gradients[5].push(x);
        gradients[6].push(1.);
        let joint = self.joint.project(model, &gradients)?;
        let sum = joint.iter().flatten().sum::<f64>();
        let scale = joint.iter().flatten().map(|v| v.abs()).sum::<f64>();
        if !scale.is_finite() || sum < -49. * f64::EPSILON * scale {
            return Err("invalid joint parameter risk".into());
        }
        f.risk = PriceRisk {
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
            bias_variance,
            impact_diagonal: 0.,
            impact_cross: 0.,
            validation_bias: self.fair_bias,
            innovation_means: self.components,
            innovation_covariance: covariance,
            count_diagonal_mse: self.row_squares,
            count_cross_mse: self.products[0][0] - self.row_squares,
            validation_windows: n,
        };
        f.paired_windows = self.validated;
        f.effective_windows = self.effective();
        f.mid_mse = self.mid_loss;
        f.raw_mse = self.validated_raw_loss;
        f.price_mse = self.fair_loss;
        f.downside_mse = self.downside;
        f.raw_skill = 1. - self.validated_raw_loss / self.mid_loss;
        f.fair_skill = 1. - self.fair_loss / self.mid_loss;
        f.weight = weight;
        f.bias_ticks = bias;
        f.price = f.mid + weight * x + bias;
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
        let upper = parts.iter().sum::<f64>();
        let largest = parts.into_iter().fold(0., f64::max);
        f.risk.estimator_sigma_ticks = parts;
        // Sharp PSD bounds with fixed marginal variances and unknown correlations.
        f.risk.variance_bounds = [(2. * largest - upper).max(0.).powi(2), upper.powi(2)];
        f.uncertainty_ticks = upper.max(f.risk.joint_parameter_variance.sqrt());
        let diagonal = weight.powi(2) * (parameter + impact) + calibration + bias_variance;
        f.risk.dependence_upper = (upper.powi(2) - diagonal).max(0.);
        f.volatility_scale = (self.yy - self.y.powi(2)) / self.qv;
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
        operations: Option<[bool; 2]>,
        upper: u64,
    ) -> Result<(u64, &Scores)> {
        if self.basis != model.market_basis_sha256()? {
            return Err("Fair Value basis warming".into());
        }
        self.scores[regime(base, rates)]
            .iter()
            .filter(|(h, _)| {
                **h > 0 && **h <= upper && (operations.is_some() || self.public_ns.contains(h))
            })
            .filter_map(|(&h, s)| {
                if operations.is_some() {
                    let cancel = model
                        .execution
                        .confirmation_latency
                        .as_ref()?
                        .clock(1)
                        .last()?
                        .0;
                    if (cancel * 1e9).ceil() as u64 >= h {
                        return None;
                    }
                }
                if !s.joint.ready() {
                    return None;
                }
                let mut score = s.rank(h)?;
                if let Some(ops) = operations {
                    let clocks = model.execution.confirmation_latency.as_ref()?;
                    let residence = model.service_seconds()?;
                    let seconds = h as f64 * 1e-9;
                    let mut share = 0.;
                    let mut eligible = 0;
                    for amend in ops {
                        let atoms = clocks.clock(if amend { 2 } else { 0 });
                        if atoms.is_empty() || atoms.iter().any(|a| (a.0 * 1e9).ceil() as u64 >= h)
                        {
                            // Existing residence is observable without an Amend.
                            // This never marks the missing operation as measured.
                            if amend {
                                share += seconds.min(residence) / seconds;
                                eligible += 1;
                            }
                            continue;
                        }
                        let mass = atoms.iter().map(|a| a.1).sum::<f64>();
                        let active = atoms
                            .iter()
                            .map(|&(lag, w)| w * (seconds - lag).min(residence))
                            .sum::<f64>();
                        share += active / (seconds * mass);
                        eligible += 1;
                    }
                    if eligible == 0 {
                        return None;
                    }
                    // Credit prediction only during measured usable exposure.
                    score *= share / 2.;
                }
                (score.is_finite() && score > 0.).then_some((h, s, score))
            })
            .max_by(|a, b| a.2.total_cmp(&b.2))
            .map(|(h, s, _)| (h, s))
            .ok_or_else(|| "no identified forward Fair Value horizon in this regime".into())
    }

    pub(crate) fn observe(
        &mut self,
        model: &Model,
        now: u64,
        mid: f64,
        until: u64,
        features: &[f64],
        memory: impl FnOnce() -> Result<Vec<Vec<f64>>>,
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
        if self.public_ns.is_empty() {
            let mut scales = Vec::new();
            for rate in p.beta.iter().copied().chain([p.book_refresh_hz]) {
                let ns = (1e9 / rate).ceil();
                if !ns.is_finite() || ns < 1. || ns >= u64::MAX as f64 {
                    return Err("invalid fitted time scale".into());
                }
                scales.push(ns as u64);
            }
            self.public_ns = scales;
            self.public_ns.sort_unstable();
            self.public_ns.dedup();
        }
        if let Some(clocks) = model.execution.confirmation_latency.as_ref()
            && let Some(residence) = model.service_seconds()
        {
            for (slot, atoms) in self
                .execution_ns
                .iter_mut()
                .zip((0..3).map(|op| clocks.clock(op)))
            {
                let Some(&(last, _)) = atoms.last() else {
                    *slot = None;
                    continue;
                };
                let ns = ((last + residence) * 1e9).ceil();
                if !ns.is_finite() || ns >= u64::MAX as f64 {
                    return Err("invalid residence clock".into());
                }
                let support = (response.maximum_seconds * 1e9).floor() as u64;
                let delay = (last * 1e9).ceil() as u64;
                if delay >= support {
                    *slot = None;
                } else if slot.is_none_or(|h| h <= delay || h > support) {
                    *slot = Some((ns as u64).min(support));
                }
            }
        } else {
            self.execution_ns = [None; 3];
        }
        let mut horizons = self.public_ns.clone();
        horizons.extend(self.execution_ns.iter().flatten().copied());
        horizons.sort_unstable();
        horizons.dedup();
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
                    o.last_imbalance = imbalance;
                }
                if now < o.end {
                    self.pending.insert(h, o);
                    continue;
                }
                self.scores[o.regime].entry(h).or_default().record(o);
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
        let (base, rates) = super::super::condition::intensities(law, &memory, features)?;
        let regime = regime(&base, &rates);
        let op = response.operator(&law.parameters)?;
        let marks = response.conditioned(features)?;
        op.numerical_check(&memory, &base, &marks)?;
        let jumps: Vec<_> = marks.iter().map(|c| c.jump_ticks).collect();

        let selected = self
            .select(
                model,
                &base,
                &rates,
                None,
                (response.maximum_seconds * 1e9) as u64,
            )
            .ok()
            .map(|v| v.0);
        for h in due {
            let counts = op.conditional_marks(&memory, &base, h)?;
            let mut errors = vec![0.; jumps.len()];
            let mut qv = 0.;
            for (channel, n) in law.parameters.channels.iter().zip(counts) {
                if let Some(j) = channel.kind.impact_index() {
                    errors[j] = -n * jumps[j];
                    qv += n * marks[j].second;
                }
            }
            let x = -errors.iter().sum::<f64>();
            let sensitivity = op.imbalance_sensitivity(&law.parameters, features, h, &jumps)?;
            if let Some(s) = self.scores[regime].get_mut(&h)
                && let Some(coeff) = s.coefficients()
            {
                s.joint.observe(model, now, coeff)?;
            }
            let prediction = self.scores[regime]
                .get(&h)
                .and_then(Scores::coefficients)
                .map(|(w, b)| mid + w * x + b);
            if selected == Some(h)
                && let Some(price) = prediction
            {
                self.opened = Some((now, h, price));
            }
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
                    prediction,
                    qv,
                    discount: response.forgetting_per_second,
                    jumps: jumps.clone(),
                    errors,
                    imbalance,
                    last_imbalance: imbalance,
                    sensitivity,
                },
            );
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
                    serde_json::json!({"excitation_dominant":regime==1,"horizon_ns":ns,
                "joint_samples":s.joint.samples,"joint_ready":s.joint.ready(),"closed":s.windows,"proposal_mass":s.proposal_mass,"coefficients":s.coefficients(),"paired":s.validated,"gain_lower_ticks2_per_second":s.rank(ns)})
                })
            })
            .collect();
        serde_json::json!({"public_ns":self.public_ns,"execution_ns":self.execution_ns,
        "open_windows":self.pending.len(),"failure":self.last_failure,"scores":rows,
        "latest_public_prediction":self.opened.map(|(origin,horizon,price)|serde_json::json!({
            "origin_ns":origin,"horizon_ns":horizon,"price_ticks":price
        }))})
    }
    pub(crate) fn opened(&self, now: u64) -> Option<(u64, u64, f64)> {
        self.opened
            .filter(|o| o.0 == now)
            .map(|(_, h, p)| (0, h, p))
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
    // Leave the last measured imbalance unchanged. Never open an origin here.
    pub(crate) fn advance_labels(&mut self, now: u64, mid: f64, until: u64) {
        self.opened = None;
        self.pending.retain(|_, o| {
            if o.valid_until <= now.min(o.end) {
                return false;
            }
            if now <= o.end {
                o.last = mid;
                o.valid_until = until;
            }
            true
        });
    }
    pub(crate) fn interrupt(&mut self) {
        self.pending.clear();
        self.opened = None;
    }
}
