//! Online likelihood statistics and projected Hawkes parameter estimation.
//!
//! For a law with a declared exponential decay basis the memory h is a
//! finite state, so the point-process likelihood of the stream accumulates
//! exactly as it arrives: each event adds the log of its channel's
//! intensity, each covered interval adds each channel's compensator
//! ∫λ dt. The optional projected estimator updates baseline and excitation
//! parameters from the same predictable memory and updates mark probabilities
//! on fixed support. Changes in decay, mark support, covariates or model
//! structure require a new calibration,
//! and statistics accumulated under another law are not carried over
//! (`parameters_sha256`).
//!
//! Consumers: the service reports them per model (`model_lifecycle.json`),
//! where event counts and compensators describe the installed law on the
//! covered exposure. Inter-event compensator moments are tracked separately
//! for the superposed process.
use super::hawkes::{Mark, Memory, Parameters};
use crate::Result;
use serde::{Deserialize, Serialize};

pub const ONLINE_STATS_VERSION: u32 = 9;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectedNaturalGradient {
    pub updates: u64,
    /// Per target, upper triangular R with RᵀR = I_t, where
    /// I_t = ρ_t I_{t−1} + (1−ρ_t) I₀ + J_t, ρ_t = exp(−κ Δt) over covered
    /// physical time, I₀ the identity prior and J_t the interval's
    /// observed information. κ = 0 accumulates without forgetting.
    pub information_factors: Vec<Vec<f64>>,
    /// Forgetting rate κ (1/s), learned from the frozen forward likelihood.
    #[serde(default)]
    pub forgetting_rate: f64,
    /// Σ vᵀJv: the Gauss–Newton information of the forward likelihood along
    /// ∂θ/∂κ, which scales each κ step (units 1/κ²).
    #[serde(default)]
    pub forgetting_information: f64,
    /// Per target, v = ∂θ/∂κ in the parameter order of the information.
    #[serde(default)]
    pub parameter_sensitivity: Vec<Vec<f64>>,
    /// Per target, D = ∂I/∂κ (dense n×n, row major).
    #[serde(default)]
    pub information_sensitivity: Vec<Vec<f64>>,
    /// Dirichlet sufficient masses for the mark categories, including the
    /// geometric tail as the final category for each channel.
    pub mark_category_mass: Vec<Vec<f64>>,
    /// Beta sufficient masses for the geometric-tail success probability.
    pub mark_tail_success_mass: Vec<f64>,
    pub mark_tail_failure_mass: Vec<f64>,
}
impl ProjectedNaturalGradient {
    // The fitted mark law contributes one prior pseudo-observation. This
    // preserves its supported categories while letting cumulative observed
    // counts determine the asymptotic estimate.
    const MARK_PRIOR_CONCENTRATION: f64 = 1.0;
    fn dimensions(parameters: &Parameters) -> impl Iterator<Item = usize> + '_ {
        parameters
            .channels
            .iter()
            .zip(&parameters.excitation)
            .map(|(channel, row)| channel.weights.len() + row.iter().map(Vec::len).sum::<usize>())
    }
    pub fn new(parameters: &Parameters) -> Self {
        let information_factors = Self::dimensions(parameters)
            .map(|n| {
                let mut factor = vec![0.0; n * n];
                for i in 0..n {
                    factor[i * n + i] = 1.0;
                }
                factor
            })
            .collect();
        let mark_category_mass = parameters.channels.iter().map(|channel| {
            channel.marks.bins.iter().map(|bin| {
                Self::MARK_PRIOR_CONCENTRATION * bin.probability
            }).chain(std::iter::once(
                Self::MARK_PRIOR_CONCENTRATION * channel.marks.tail_probability,
            )).collect()
        }).collect();
        let mark_tail_success_mass = parameters.channels.iter().map(|channel| {
            Self::MARK_PRIOR_CONCENTRATION * channel.marks.tail_success
        }).collect();
        let mark_tail_failure_mass = parameters.channels.iter().map(|channel| {
            Self::MARK_PRIOR_CONCENTRATION * (1.0 - channel.marks.tail_success)
        }).collect();
        Self {
            updates: 0,
            information_factors,
            forgetting_rate: 0.0,
            forgetting_information: 0.0,
            parameter_sensitivity: Vec::new(),
            information_sensitivity: Vec::new(),
            mark_category_mass,
            mark_tail_success_mass,
            mark_tail_failure_mass,
        }
    }
    fn valid_for(&self, parameters: &Parameters) -> bool {
        self.information_factors.len() == parameters.channels.len()
            && self.mark_category_mass.len() == parameters.channels.len()
            && self.mark_tail_success_mass.len() == parameters.channels.len()
            && self.mark_tail_failure_mass.len() == parameters.channels.len()
            && self.mark_category_mass.iter().zip(&parameters.channels).all(|(mass, channel)| {
                mass.len() == channel.marks.bins.len() + 1
                    && mass.iter().all(|value| value.is_finite() && *value >= 0.0)
                    && mass.iter().sum::<f64>().is_finite()
                    && mass.iter().sum::<f64>() > 0.0
            })
            && self.mark_tail_success_mass.iter().all(|value| value.is_finite() && *value > 0.0)
            && self.mark_tail_failure_mass.iter().all(|value| value.is_finite() && *value > 0.0)
            && self
                .information_factors
                .iter()
                .zip(Self::dimensions(parameters))
                .all(|(r, n)| {
                    n > 0
                        && n.checked_mul(n) == Some(r.len())
                        && r.iter().all(|v| v.is_finite())
                        && (0..n).all(|i| {
                            r[i * n + i] > 0.0 && r[i * n..i * n + i].iter().all(|v| *v == 0.0)
                        })
                })
    }
    /// Solve RᵀR x = b by two triangular substitutions.
    fn solve(r: &[f64], mut b: Vec<f64>) -> Result<Vec<f64>> {
        let n = b.len();
        for i in 0..n {
            let cross = (0..i).map(|j| r[j * n + i] * b[j]).sum::<f64>();
            b[i] = (b[i] - cross) / r[i * n + i];
        }
        for i in (0..n).rev() {
            let cross = (i + 1..n).map(|j| r[i * n + j] * b[j]).sum::<f64>();
            b[i] = (b[i] - cross) / r[i * n + i];
        }
        if b.iter().any(|v| !v.is_finite()) {
            return Err("online estimator: nonfinite information solve".into());
        }
        Ok(b)
    }
    /// Upper Cholesky factor R of a symmetric positive definite matrix.
    fn cholesky(a: &[f64], n: usize) -> Result<Vec<f64>> {
        let mut r = vec![0.0; n * n];
        for i in 0..n {
            let diagonal = a[i * n + i] - (0..i).map(|k| r[k * n + i] * r[k * n + i]).sum::<f64>();
            if !diagonal.is_finite() || diagonal <= 0.0 {
                return Err("online estimator: information is not positive definite".into());
            }
            r[i * n + i] = diagonal.sqrt();
            for j in i + 1..n {
                let off = a[i * n + j] - (0..i).map(|k| r[k * n + i] * r[k * n + j]).sum::<f64>();
                r[i * n + j] = off / r[i * n + i];
            }
        }
        Ok(r)
    }
    /// One discounted information update for a target. Returns the natural
    /// direction d = I⁻¹g, the sensitivity step ∂d/∂κ, the target's frozen
    /// forward κ-score gᵀv (g is the interval's score at θ_t, fixed before
    /// the interval) and its Gauss–Newton curvature vᵀJv.
    fn discounted_direction(
        &mut self, target: usize, rho: f64, dt: f64, arrival: &[f64], gradient: Vec<f64>,
    ) -> Result<(Vec<f64>, Vec<f64>, f64, f64)> {
        let n = gradient.len();
        if self.parameter_sensitivity.len() != self.information_factors.len() {
            self.parameter_sensitivity = self.information_factors.iter()
                .map(|r| vec![0.0; (r.len() as f64).sqrt() as usize]).collect();
            self.information_sensitivity = self.information_factors.iter()
                .map(|r| vec![0.0; r.len()]).collect();
        }
        let r = &self.information_factors[target];
        if r.len() != n * n || arrival.len() != n
            || self.parameter_sensitivity[target].len() != n
            || self.information_sensitivity[target].len() != n * n
        {
            return Err("online estimator: information dimension mismatch".into());
        }
        let previous: Vec<f64> = (0..n * n).map(|index| {
            let (i, j) = (index / n, index % n);
            (0..=i.min(j)).map(|k| r[k * n + i] * r[k * n + j]).sum::<f64>()
        }).collect();
        let identity = |index: usize| if index / n == index % n { 1.0 } else { 0.0 };
        let information: Vec<f64> = (0..n * n).map(|index| {
            let (i, j) = (index / n, index % n);
            rho * previous[index] + (1.0 - rho) * identity(index) + arrival[i] * arrival[j]
        }).collect();
        let sensitivity: Vec<f64> = (0..n * n).map(|index| {
            -dt * rho * (previous[index] - identity(index)) + rho * self.information_sensitivity[target][index]
        }).collect();
        let factor = Self::cholesky(&information, n)?;
        let v = self.parameter_sensitivity[target].clone();
        let kappa_score = gradient.iter().zip(&v).map(|(g, v)| g * v).sum::<f64>();
        let direction = Self::solve(&factor, gradient)?;
        // ∂d/∂κ = −I⁻¹ (D d + J v), with ∂g/∂θ approximated by −J.
        let arrival_v = arrival.iter().zip(&v).map(|(a, v)| a * v).sum::<f64>();
        let rhs: Vec<f64> = (0..n).map(|i| {
            (0..n).map(|j| sensitivity[i * n + j] * direction[j]).sum::<f64>() + arrival[i] * arrival_v
        }).collect();
        let step = Self::solve(&factor, rhs)?.into_iter().map(|value| -value).collect();
        if sensitivity.iter().chain(&factor).any(|value| !value.is_finite()) || !kappa_score.is_finite() {
            return Err("online estimator: nonfinite discounted information".into());
        }
        self.information_factors[target] = factor;
        self.information_sensitivity[target] = sensitivity;
        Ok((direction, step, kappa_score, arrival_v * arrival_v))
    }
    /// Apply to a staged estimator. Publish the parameters only after validation.
    fn step(
        &mut self,
        parameters: &mut Parameters,
        memory: &Memory,
        features: &[f64],
        dt: f64,
        counts: &[u64],
        mark_counts: &[Vec<u64>],
        tail_excess: &[u64],
    ) -> Result<()> {
        if !dt.is_finite() || dt < 0.0 || !self.valid_for(parameters) {
            return Err("online estimator: invalid interval or information factor".into());
        }
        let rho = (-self.forgetting_rate * dt).exp();
        if !rho.is_finite() || !(0.0..=1.0).contains(&rho) {
            return Err("online estimator: invalid forgetting factor".into());
        }
        let mut candidate = parameters.clone();
        memory.validate(&candidate)?;
        // Event likelihood uses the predictable intensity just before the
        // endpoint. Compensators integrate from the post-event start memory.
        let mut endpoint = memory.clone();
        endpoint.advance(&candidate, memory.time + dt)?;
        let rates = endpoint.rates(&candidate, features)?;
        if counts.len() != rates.len()
            || mark_counts.len() != rates.len()
            || tail_excess.len() != rates.len()
        {
            return Err("online estimator: invalid channel counts".into());
        }
        for (channel_index, channel) in candidate.channels.iter_mut().enumerate() {
            if mark_counts[channel_index].len() != channel.marks.bins.len() + 1 {
                return Err("online estimator: invalid mark category counts".into());
            }
            for (mass, observed) in self.mark_category_mass[channel_index]
                .iter_mut().zip(&mark_counts[channel_index])
            {
                *mass = rho * *mass + *observed as f64;
            }
            self.mark_tail_success_mass[channel_index] = rho * self.mark_tail_success_mass[channel_index]
                + mark_counts[channel_index].last().copied().unwrap_or(0) as f64;
            self.mark_tail_failure_mass[channel_index] = rho * self.mark_tail_failure_mass[channel_index]
                + tail_excess[channel_index] as f64;
            let total = self.mark_category_mass[channel_index].iter().sum::<f64>();
            if !total.is_finite() || total <= 0.0 {
                return Err("online estimator: invalid mark category mass".into());
            }
            for (bin, mass) in channel.marks.bins.iter_mut().zip(&self.mark_category_mass[channel_index]) {
                bin.probability = *mass / total;
            }
            channel.marks.tail_probability = *self.mark_category_mass[channel_index]
                .last()
                .ok_or("online estimator: missing mark tail category")? / total;
            let success = self.mark_tail_success_mass[channel_index];
            let tail_total = success + self.mark_tail_failure_mass[channel_index];
            // Large sufficient masses can round an interior estimate to 1.
            // Keep the represented geometric law on its open parameter domain.
            channel.marks.tail_success = (success / tail_total).min(1.0_f64.next_down());
            if !channel.marks.tail_probability.is_finite()
                || !(0.0..=1.0).contains(&channel.marks.tail_probability)
                || !channel.marks.tail_success.is_finite()
                || channel.marks.tail_success <= 0.0
                || channel.marks.tail_success >= 1.0
            {
                return Err("online estimator: invalid learned mark law".into());
            }
        }
        let integrals: Vec<f64> = candidate
            .beta
            .iter()
            .map(|beta| -(-beta * dt).exp_m1() / beta)
            .collect();
        let mut forward_kappa_score = 0.0;
        let mut forward_kappa_curvature = 0.0;
        let mut sensitivity_steps = Vec::with_capacity(rates.len());
        for (target, rate) in rates.iter().copied().enumerate() {
            if !rate.is_finite() || rate <= 0.0 {
                return Err("online estimator: nonpositive intensity".into());
            }
            let count = counts[target] as f64;
            let channel = &mut candidate.channels[target];
            let predictor = channel
                .weights
                .iter()
                .zip(features)
                .map(|(w, x)| w * x)
                .sum();
            let sigmoid = crate::joint::numeric::sigmoid(predictor);
            let slope = channel.cap * sigmoid * (1.0 - sigmoid);
            let mut gradient = Vec::new();
            let mut arrival = Vec::new();
            let mut component = |derivative: f64, compensator: f64| {
                let score = derivative / rate;
                arrival.push(count.sqrt() * score);
                gradient.push(count * score - compensator);
            };
            for feature in features {
                component(slope * feature, slope * feature * dt);
            }
            for (start, end) in memory.h.iter().zip(&endpoint.h) {
                for (basis, h) in start.iter().enumerate() {
                    component(end[basis], h * integrals[basis]);
                }
            }
            let (direction, sensitivity_step, kappa_score, kappa_curvature) =
                self.discounted_direction(target, rho, dt, &arrival, gradient)?;
            forward_kappa_score += kappa_score;
            forward_kappa_curvature += kappa_curvature;
            sensitivity_steps.push(sensitivity_step);
            let (baseline, excitation) = direction.split_at(channel.weights.len());
            for (weight, delta) in channel.weights.iter_mut().zip(baseline) {
                *weight += delta;
            }
            for (coefficient, delta) in candidate.excitation[target]
                .iter_mut()
                .flatten()
                .zip(excitation)
            {
                let next = *coefficient + delta;
                if !next.is_finite() {
                    return Err("online estimator: excitation overflow".into());
                }
                *coefficient = next.max(0.0);
            }
        }
        if candidate
            .channels
            .iter()
            .flat_map(|channel| &channel.weights)
            .any(|value| !value.is_finite())
            || candidate
                .excitation
                .iter()
                .flatten()
                .flatten()
                .any(|value| !value.is_finite())
        {
            return Err("online estimator: nonfinite parameter update".into());
        }
        // The natural-gradient direction can leave the subcritical domain.
        // Backtrack along that direction until the same stability certificate
        // used for published laws accepts the update.
        let mut accepted_fraction = 1.0;
        if candidate.validate(0.0, 10000).is_err() {
            let proposed = candidate;
            let mut fraction = 0.5;
            loop {
                candidate = parameters.clone();
                for (channel, target) in candidate.channels.iter_mut().zip(&proposed.channels) {
                    channel.marks.clone_from(&target.marks);
                    for (weight, proposed_weight) in channel.weights.iter_mut().zip(&target.weights)
                    {
                        *weight = (1.0 - fraction) * *weight + fraction * *proposed_weight;
                    }
                }
                for (row, target_row) in candidate.excitation.iter_mut().zip(&proposed.excitation) {
                    for (column, target_column) in row.iter_mut().zip(target_row) {
                        for (coefficient, proposed_coefficient) in
                            column.iter_mut().zip(target_column)
                        {
                            *coefficient =
                                (1.0 - fraction) * *coefficient + fraction * *proposed_coefficient;
                        }
                    }
                }
                if candidate.validate(0.0, 10000).is_ok() {
                    accepted_fraction = fraction;
                    break;
                }
                fraction *= 0.5;
                if fraction == 0.0 {
                    return Err("online estimator: cannot certify a stable update".into());
                }
            }
        }
        // v_{t+1} = v_t + f ∂d/∂κ for the accepted fraction f; a coefficient
        // held at the excitation boundary does not move with κ.
        for (target, step) in sensitivity_steps.into_iter().enumerate() {
            let weights = candidate.channels[target].weights.len();
            let held: Vec<bool> = std::iter::repeat_n(false, weights)
                .chain(candidate.excitation[target].iter().flatten().map(|value| *value == 0.0))
                .collect();
            for ((v, delta), held) in self.parameter_sensitivity[target].iter_mut().zip(step).zip(held) {
                *v = if held { 0.0 } else { *v + accepted_fraction * delta };
            }
        }
        // Gauss–Newton step on κ from the frozen forward score, projected to κ ≥ 0.
        self.forgetting_information += forward_kappa_curvature;
        if self.forgetting_information > 0.0 && self.forgetting_information.is_finite() {
            self.forgetting_rate = (self.forgetting_rate
                + forward_kappa_score / self.forgetting_information).max(0.0);
        }
        if !self.forgetting_rate.is_finite()
            || self.parameter_sensitivity.iter().flatten().any(|value| !value.is_finite())
        {
            return Err("online estimator: nonfinite forgetting update".into());
        }
        self.updates = self.updates.saturating_add(1);
        *parameters = candidate;
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelStats {
    pub events: u64,
    /// Σ ln λ_c at this channel's events (left limits).
    pub log_intensity: f64,
    /// Σ ln f_c(mark | pre-event state) for supported events.
    pub log_mark_probability: f64,
    /// ∫ λ_c dt over the covered intervals.
    pub compensator: f64,
}

/// Online moments of the superposed process's inter-event compensators.
/// Tied or reordered events do not identify individual interarrival times.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RescalingStats {
    pub samples: u64,
    pub mean: f64,
    pub squared_deviations: f64,
    pub pending_compensator: f64,
    pub last_event_time: Option<f64>,
    pub unresolved_times: bool,
}

impl RescalingStats {
    pub fn mean_and_standard_error(&self) -> Option<(f64, f64)> {
        if self.unresolved_times || self.samples < 2 {
            return None;
        }
        let n = self.samples as f64;
        let standard_error = (self.squared_deviations / ((n - 1.0) * n)).sqrt();
        (self.mean.is_finite() && standard_error.is_finite()).then_some((self.mean, standard_error))
    }
}

/// Statistics and the live coordinates reported with them. A stream
/// interruption clears the live coordinates before a new interval begins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlineStats {
    pub version: u32,
    /// Fingerprint of the law the sums and the memory are under.
    pub parameters_sha256: String,
    /// Whose clock `time` is: the event stream's own, never mixed.
    pub clock: String,
    /// Model time of the last observation taken, and the journal record it
    /// came from (0: none yet).
    pub time: Option<f64>,
    pub watermark: u64,
    /// Covered time the compensators integrate over, and the number of
    /// covered intervals it is made of (each starts from rest).
    pub exposure_seconds: f64,
    pub covered_intervals: u64,
    pub channels: Vec<ChannelStats>,
    pub rescaling: RescalingStats,
    /// Events with no positive finite intensity or no supported mark mass:
    /// counted, not scored.
    pub unsupported_events: u64,
    /// Observations whose time preceded the previous one's: taken at the
    /// previous time, with no exposure.
    pub reordered: u64,
    /// Live Hawkes state required to continue the covered interval after restart.
    #[serde(deserialize_with = "Option::deserialize")]
    pub memory: Option<Memory>,
    /// Baseline features in force, including the intercept.
    pub features: Vec<f64>,
    /// Predictable rates before the first change at the current time.
    pub left_rates: Vec<f64>,
    /// Events at the initial boundary seed memory without contributing a score.
    pub at_initial_boundary: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub estimator: Option<ProjectedNaturalGradient>,
    /// Log multiplicity correction for unordered marks sharing one observed
    /// endpoint. The correction is accumulated incrementally so separately
    /// delivered records at the same endpoint have the same batch law.
    pub unordered_batch_log_factorial: f64,
    /// Endpoint and per-channel mark multiplicities for the open batch.
    #[serde(deserialize_with = "Option::deserialize")]
    pub batch_time: Option<f64>,
    pub batch_marks: Vec<Vec<(i64, u64)>>,
    /// Present for the covered count observation contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_calibration: Option<super::hawkes::batch::CountCalibration>,
}
impl OnlineStats {
    /// Log-likelihood of the covered marked stream under the law.
    pub fn log_likelihood(&self) -> f64 {
        self.channels
            .iter()
            .map(|c| c.log_intensity + c.log_mark_probability - c.compensator)
            .sum::<f64>()
            - self.unordered_batch_log_factorial
    }
}

#[derive(Debug, Clone, Default)]
struct BaselineCache {
    features: Vec<f64>,
    channels: Vec<CachedBaseline>,
}

#[derive(Debug, Clone)]
struct CachedBaseline {
    cap: f64,
    weights: Vec<f64>,
    value: f64,
}

impl BaselineCache {
    fn evaluate(&mut self, law: &Parameters, features: &[f64]) -> Result<Vec<f64>> {
        // The first evaluation (or a schema change) uses the full validator.
        if self.channels.len() != law.channels.len() || self.features.len() != features.len() {
            let baseline = law.baseline(features)?;
            self.channels = law.channels.iter().zip(&baseline).map(|(channel, &value)| {
                CachedBaseline { cap: channel.cap, weights: channel.weights.clone(), value }
            }).collect();
            self.features = features.to_vec();
            return Ok(baseline);
        }
        if features.iter().any(|value| !value.is_finite())
            || law.channels.first().is_none_or(|channel| channel.weights.len() != features.len())
        {
            return Err("feature schema mismatch".into());
        }

        let changed = self.features != features;
        for (cache, channel) in self.channels.iter_mut().zip(&law.channels) {
            let new_parameters = cache.cap != channel.cap || cache.weights != channel.weights;
            let new_predictor = changed && channel.weights.iter()
                .zip(self.features.iter().zip(features))
                .any(|(&weight, (previous, next))| weight != 0.0 && previous != next);
            if new_parameters || new_predictor {
                let value = match channel.baseline(features) {
                    Ok(value) => value,
                    Err(reason) => {
                        self.channels.clear();
                        return Err(reason);
                    }
                };
                cache.value = value;
                cache.cap = channel.cap;
                cache.weights.clone_from(&channel.weights);
            }
        }
        if changed {
            self.features.copy_from_slice(features);
        }
        Ok(self.channels.iter().map(|channel| channel.value).collect())
    }
}

/// Incremental statistics, with an unfinished learning interval and a derived baseline cache.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnlineFilter {
    pub stats: OnlineStats,
    pending_learning: Option<LearningInterval>,
    #[serde(skip)]
    baseline: BaselineCache,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LearningInterval {
    end: f64,
    start_memory: Memory,
    features: Vec<f64>,
    counts: Vec<u64>,
    mark_counts: Vec<Vec<u64>>,
    tail_excess: Vec<u64>,
}
impl OnlineFilter {
    /// Start a new prospective interval from sufficient state computed at
    /// the end of the observed warmup window.
    pub fn from_observed_state(
        parameters: &Parameters,
        clock: &str,
        memory: Memory,
        covariates: &[f64],
        watermark: u64,
    ) -> Result<Self> {
        memory.validate(parameters)?;
        let mut features = Vec::with_capacity(covariates.len() + 1);
        features.push(1.0);
        features.extend_from_slice(covariates);
        parameters.baseline(&features)?;
        let mut filter = Self::new(parameters, clock)?;
        filter.stats.time = Some(memory.time);
        filter.stats.watermark = watermark;
        filter.stats.covered_intervals = 1;
        filter.stats.memory = Some(memory);
        filter.stats.features = features;
        filter.stats.at_initial_boundary = true;
        Ok(filter)
    }
    pub fn new(parameters: &Parameters, clock: &str) -> Result<Self> {
        parameters.validate(0.0, 10000)?;
        Ok(Self {
            stats: OnlineStats {
                version: ONLINE_STATS_VERSION,
                parameters_sha256: super::controller::fingerprint(parameters)?,
                clock: clock.into(),
                time: None,
                watermark: 0,
                exposure_seconds: 0.0,
                covered_intervals: 0,
                channels: vec![ChannelStats::default(); parameters.channels.len()],
                rescaling: RescalingStats::default(),
                unsupported_events: 0,
                reordered: 0,
                memory: None,
                features: Vec::new(),
                left_rates: Vec::new(),
                at_initial_boundary: false,
                estimator: None,
                unordered_batch_log_factorial: 0.0,
                batch_time: None,
                batch_marks: Vec::new(),
                count_calibration: None,
            },
            pending_learning: None,
            baseline: BaselineCache::default(),
        })
    }
    pub fn enable_batch_scoring(&mut self) {
        self.stats.count_calibration.get_or_insert_with(Default::default);
    }
    /// Check the serialized live coordinates before attaching them to a WAL cut.
    pub fn validate_checkpoint(&self, law: &Parameters, clock: &str, cut: u64) -> Result<()> {
        let stats = &self.stats;
        if stats.version != ONLINE_STATS_VERSION
            || stats.clock != clock
            || stats.parameters_sha256 != super::controller::fingerprint(law)?
            || stats.watermark > cut
            || stats.channels.len() != law.channels.len()
            || !stats.exposure_seconds.is_finite()
            || stats.exposure_seconds < 0.0
            || stats.time.is_some_and(|t| !t.is_finite())
            || stats.channels.iter().any(|c| {
                !c.log_intensity.is_finite()
                    || !c.log_mark_probability.is_finite()
                    || !c.compensator.is_finite()
                    || c.compensator < 0.0
            })
            || !stats.rescaling.mean.is_finite()
            || stats.rescaling.mean < 0.0
            || !stats.rescaling.squared_deviations.is_finite()
            || stats.rescaling.squared_deviations < 0.0
            || !stats.rescaling.pending_compensator.is_finite()
            || stats.rescaling.pending_compensator < 0.0
            || !stats.unordered_batch_log_factorial.is_finite()
            || stats.unordered_batch_log_factorial < 0.0
            || stats.batch_time.is_some_and(|time| !time.is_finite())
            || stats.batch_marks.len() > stats.channels.len()
            || (stats.batch_time.is_none() && !stats.batch_marks.is_empty())
            || (stats.batch_time.is_some() && stats.batch_marks.len() != stats.channels.len())
            || stats.count_calibration.as_ref().is_some_and(|calibration| {
                !calibration.is_valid()
                    || (calibration.batches > 0
                        && calibration.channels.len() != law.channels.len())
            })
            || stats.batch_marks.iter().flatten().any(|(quantity, count)| {
                *quantity <= 0 || *count == 0
            })
            || stats.rescaling.last_event_time.is_some_and(|time| !time.is_finite())
            || stats.rescaling.last_event_time.is_some_and(|time| {
                stats.time.is_none_or(|current| time > current) || self.stats.memory.is_none()
            })
            || (self.stats.memory.is_none() && stats.rescaling.pending_compensator != 0.0)
            || (stats.rescaling.samples == 0
                && (stats.rescaling.mean != 0.0 || stats.rescaling.squared_deviations != 0.0))
            || stats.rescaling.samples > stats.channels.iter().fold(stats.unsupported_events, |total, channel| {
                total.saturating_add(channel.events)
            })
        {
            return Err(
                "online statistics checkpoint incompatible with installed law, clock or WAL cut"
                    .into(),
            );
        }
        if stats
            .estimator
            .as_ref()
            .is_some_and(|estimator| !estimator.valid_for(law))
        {
            return Err("invalid online estimator checkpoint".into());
        }
        if let Some(group) = &self.pending_learning {
            group.start_memory.validate(law)?;
            if stats.estimator.is_none()
                || !group.end.is_finite()
                || group.end <= group.start_memory.time
                || self.stats.memory.as_ref().map(|memory| memory.time) != Some(group.end)
                || group.counts.len() != law.channels.len()
                || group.mark_counts.len() != law.channels.len()
                || group.tail_excess.len() != law.channels.len()
                || group.mark_counts.iter().zip(&law.channels).any(|(counts, channel)| {
                    counts.len() != channel.marks.bins.len() + 1
                })
                || group.features.first() != Some(&1.0)
            {
                return Err("invalid pending learning interval".into());
            }
            law.baseline(&group.features)?;
        }
        match &self.stats.memory {
            Some(memory) if stats.time == Some(memory.time) => {
                memory.validate(law)?;
                if !self.stats.left_rates.is_empty()
                    && (self.stats.left_rates.len() != law.channels.len()
                        || self.stats
                            .left_rates
                            .iter()
                            .any(|rate| !rate.is_finite() || *rate < 0.0))
                {
                    return Err("invalid saved left-limit rates".into());
                }
                if self.stats.features.first() != Some(&1.0) {
                    return Err("invalid online intercept".into());
                }
                law.baseline(&self.stats.features)?;
            }
            None if self.stats.features.is_empty() && self.stats.left_rates.is_empty() => {}
            _ => return Err("inconsistent online checkpoint memory".into()),
        }
        Ok(())
    }
    pub fn enable_learning(&mut self, parameters: &Parameters) {
        self.stats.estimator = Some(ProjectedNaturalGradient::new(parameters));
    }
    /// Covered exposure of the intervals already applied to the estimator.
    /// The latest reception time can still accumulate more observations.
    pub fn completed_learning_exposure(&self) -> Option<f64> {
        let estimator = self.stats.estimator.as_ref()?;
        if estimator.updates == 0 || self.stats.unsupported_events != 0 {
            return None;
        }
        let pending = self.pending_learning.as_ref();
        let pending_exposure = pending.map_or(0.0, |group| group.end - group.start_memory.time);
        let exposure = self.stats.exposure_seconds - pending_exposure;
        (exposure.is_finite() && exposure > 0.0).then_some(exposure)
    }
    pub fn finish_learning_interval(&mut self, parameters: &mut Parameters) -> Result<()> {
        if let Some(group) = &self.pending_learning {
            let mut estimator = self.stats.estimator.clone().ok_or("missing online estimator")?;
            estimator.step(
                parameters,
                &group.start_memory,
                &group.features,
                group.end - group.start_memory.time,
                &group.counts,
                &group.mark_counts,
                &group.tail_excess,
            )?;
            self.stats.estimator = Some(estimator);
            self.pending_learning = None;
        }
        Ok(())
    }
    pub fn collect_learning_events(
        &mut self,
        parameters: &mut Parameters,
        time: f64,
        events: &[(usize, i64)],
    ) -> Result<()> {
        if !time.is_finite()
            || events
                .iter()
                .any(|&(i, lots)| i >= parameters.channels.len() || lots <= 0)
        {
            return Err("invalid online learning observation".into());
        }
        // The event's actual order is unknown after an observation-clock
        // regression. Finish the preceding valid interval and start a new
        // coverage segment instead of assigning the event a fabricated time.
        if self.stats.memory.as_ref().is_some_and(|memory| time < memory.time) {
            self.finish_learning_interval(parameters)?;
            self.interrupt();
            self.stats.reordered = self.stats.reordered.saturating_add(1);
            self.stats.rescaling.unresolved_times = true;
        }
        if self
            .pending_learning
            .as_ref()
            .is_some_and(|group| group.end < time)
        {
            self.finish_learning_interval(parameters)?;
        }
        if let Some(memory) = &self.stats.memory
            && time > memory.time
        {
            self.pending_learning = Some(LearningInterval {
                end: time,
                start_memory: memory.clone(),
                features: self.stats.features.clone(),
                counts: vec![0; parameters.channels.len()],
                mark_counts: parameters.channels.iter()
                    .map(|channel| vec![0; channel.marks.bins.len() + 1])
                    .collect(),
                tail_excess: vec![0; parameters.channels.len()],
            });
        }
        if let Some(group) = &mut self.pending_learning {
            for &(channel, lots) in events {
                let count = group
                    .counts
                    .get_mut(channel)
                    .ok_or("learning channel mismatch")?;
                *count = count.checked_add(1).ok_or("learning count overflow")?;
                let marks = &parameters.channels[channel].marks;
                let category = marks.bins.iter().position(|bin| {
                    bin.offset == 0 && bin.lower <= lots && lots <= bin.upper
                });
                if let Some(category) = category {
                    let count = group.mark_counts[channel]
                        .get_mut(category)
                        .ok_or("learning mark category mismatch")?;
                    *count = count.checked_add(1).ok_or("learning mark count overflow")?;
                } else if lots >= marks.tail_start && marks.tail_offset == 0 {
                    let count = group.mark_counts[channel]
                        .last_mut()
                        .ok_or("learning mark tail category missing")?;
                    *count = count.checked_add(1).ok_or("learning mark count overflow")?;
                    group.tail_excess[channel] = group.tail_excess[channel]
                        .checked_add((lots - marks.tail_start) as u64)
                        .ok_or("learning mark tail excess overflow")?;
                }
            }
        }
        Ok(())
    }
    /// Ends the covered interval: what follows a stream interruption is not
    /// silence, and the excitation before it is not known to still hold.
    pub fn interrupt(&mut self) {
        self.stats.memory = None;
        self.stats.rescaling.pending_compensator = 0.0;
        self.stats.rescaling.last_event_time = None;
        self.stats.at_initial_boundary = false;
        self.stats.features.clear();
        self.stats.left_rates.clear();
        self.stats.batch_time = None;
        self.stats.batch_marks.clear();
    }
    /// One observation of the stream at model time `time`: the events at
    /// that instant as (channel, quantity in lots), and the baseline
    /// covariates if this observation carries them (they hold from after
    /// its events until the next ones). `watermark` is the journal record
    /// the observation came from.
    pub fn observe(
        &mut self,
        parameters: &Parameters,
        time: f64,
        events: &[(usize, i64)],
        covariates: Option<&[f64]>,
        watermark: u64,
    ) -> Result<()> {
        if !time.is_finite() {
            return Err("online statistics: observation time is not finite".into());
        }
        if events
            .iter()
            .any(|&(channel, lots)| channel >= self.stats.channels.len() || lots <= 0)
        {
            return Err("online statistics: invalid event channel or quantity".into());
        }
        if let Some(values) = covariates
            && (values.len() + 1
                != parameters
                    .channels
                    .first()
                    .ok_or("online statistics: missing channels")?
                    .weights
                    .len()
                || values.iter().any(|v| !v.is_finite()))
        {
            return Err("online statistics: invalid baseline covariates".into());
        }
        if self.stats.memory.as_ref().is_some_and(|memory| time < memory.time) {
            self.interrupt();
            self.stats.reordered = self.stats.reordered.saturating_add(1);
            self.stats.rescaling.unresolved_times = true;
        }
        self.stats.watermark = self.stats.watermark.max(watermark);
        if self.stats.features.is_empty() {
            // Not covered yet: the baseline needs its covariates.
            if let Some(values) = covariates {
                let mut features = Vec::with_capacity(1 + values.len());
                features.push(1.0);
                features.extend_from_slice(values);
                // The law decides whether these are its covariates.
                self.baseline.evaluate(parameters, &features)?;
                let mut memory = Memory::empty(parameters, time)?;
                for &(channel, quantity) in events {
                    memory.excite(
                        parameters,
                        channel,
                        &Mark {
                            quantity,
                            offset: 0,
                        },
                    )?;
                }
                self.stats.features = features;
                self.stats.memory = Some(memory);
                self.stats.at_initial_boundary = true;
                self.stats.covered_intervals += 1;
                self.stats.time = Some(time);
            }
            return Ok(());
        }
        let memory = self.stats
            .memory
            .as_mut()
            .ok_or("online statistics: covered interval without memory")?;
        if time > memory.time {
            let mut compensators = self.baseline.evaluate(parameters, &self.stats.features)?;
            let elapsed = time - memory.time;
            memory.compensate_and_advance(parameters, time, &mut compensators)?;
            self.stats.left_rates.clear();
            if let Some(calibration) = self.stats.count_calibration.as_mut() {
                calibration.begin_interval(&compensators)?;
                self.stats.left_rates.clone_from(&compensators);
            } else {
                self.stats.rescaling.pending_compensator += compensators.iter().sum::<f64>();
                if !self.stats.rescaling.pending_compensator.is_finite() {
                    return Err("online rescaling compensator overflow".into());
                }
            }
            for (channel, increment) in self.stats.channels.iter_mut().zip(compensators) {
                channel.compensator += increment;
            }
            self.stats.exposure_seconds += elapsed;
            self.stats.at_initial_boundary = false;
            self.stats.time = Some(time);
            self.stats.batch_time = None;
            self.stats.batch_marks.clear();
        }
        if !self.stats.at_initial_boundary
            && self.stats.left_rates.is_empty()
            && (!events.is_empty() || covariates.is_some())
        {
            let baseline = self.baseline.evaluate(parameters, &self.stats.features)?;
            self.stats.left_rates = memory.rates_from_baseline(parameters, baseline)?;
        }
        if !events.is_empty() {
            if !self.stats.at_initial_boundary && self.stats.count_calibration.is_none() {
                let rescaling = &mut self.stats.rescaling;
                if events.len() != 1 || rescaling.last_event_time == Some(memory.time) {
                    rescaling.unresolved_times = true;
                }
                // The interval from an arbitrary coverage boundary to its
                // first event is censored. Only complete event-to-event
                // intervals belong in the rescaling diagnostic.
                if rescaling.last_event_time.is_some() {
                    let observation = rescaling.pending_compensator;
                    rescaling.samples = rescaling.samples.checked_add(1)
                        .ok_or("online rescaling sample count overflow")?;
                    let delta = observation - rescaling.mean;
                    rescaling.mean += delta / rescaling.samples as f64;
                    rescaling.squared_deviations += delta * (observation - rescaling.mean);
                }
                rescaling.pending_compensator = 0.0;
                rescaling.last_event_time = Some(memory.time);
                if !rescaling.mean.is_finite() || !rescaling.squared_deviations.is_finite() {
                    return Err("online rescaling statistics overflow".into());
                }
            }
            for (channel, quantity) in events {
                if self.stats.at_initial_boundary {
                    break;
                }
                match self.stats.left_rates.get(*channel) {
                    Some(rate) if rate.is_finite() && *rate > 0.0 => {
                        let mark_log_probability = parameters.channels[*channel]
                            .marks
                            .log_probability(&Mark { quantity: *quantity, offset: 0 });
                        if mark_log_probability.is_finite() {
                            if let Some(calibration) = &mut self.stats.count_calibration {
                                calibration.observe_marks(*channel, 1, self.stats.batch_time != Some(time))?;
                            }
                            self.stats.channels[*channel].events += 1;
                            self.stats.channels[*channel].log_intensity += rate.ln();
                            self.stats.channels[*channel].log_mark_probability += mark_log_probability;
                            if self.stats.batch_time != Some(time) {
                                self.stats.batch_time = Some(time);
                                self.stats.batch_marks = vec![Vec::new(); self.stats.channels.len()];
                            }
                            let marks = self.stats.batch_marks
                                .get_mut(*channel)
                                .ok_or("online statistics: batch channel mismatch")?;
                            let count = if let Some((_, count)) = marks.iter_mut()
                                .find(|(observed, _)| *observed == *quantity)
                            {
                                *count = count.checked_add(1)
                                    .ok_or("online statistics: batch multiplicity overflow")?;
                                *count
                            } else {
                                marks.push((*quantity, 1));
                                1
                            };
                            if count > 1 {
                                self.stats.unordered_batch_log_factorial += (count as f64).ln();
                            }
                        } else {
                            self.stats.unsupported_events = self.stats.unsupported_events.saturating_add(1);
                        }
                    }
                    Some(_) => self.stats.unsupported_events += 1,
                    None => return Err("online statistics: unknown event channel".into()),
                }
            }
            for (channel, quantity) in events {
                memory.excite(
                    parameters,
                    *channel,
                    &Mark {
                        quantity: *quantity,
                        offset: 0,
                    },
                )?;
            }
        }
        if let Some(values) = covariates {
            self.stats.features[1..].copy_from_slice(values);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::hawkes::{Channel, EventKind, MarkLaw};

    #[test]
    fn online_scoring_retains_left_limit_intensity_across_tied_arrivals() {
        let law = Parameters {
            beta: vec![1.0],
            excitation: vec![vec![vec![0.0]]],
            channels: vec![Channel {
                kind: EventKind::ConsumeAsk,
                cap: 2.0,
                weights: vec![0.0],
                mark_scale: 1.0,
                marks: MarkLaw {
                    bins: vec![],
                    tail_start: 2,
                    tail_probability: 1.0,
                    tail_success: 0.5,
                    tail_offset: 0,
                },
            }],
        };
        let mut cached = BaselineCache::default();
        let mut covariate_law = law.clone();
        covariate_law.channels[0].weights = vec![1.0, 0.0];
        for sample in [[1.0, 0.2], [1.0, -0.2], [2.0, 0.5]] {
            assert_eq!(
                cached.evaluate(&covariate_law, &sample).unwrap(),
                covariate_law.baseline(&sample).unwrap(),
            );
        }
        covariate_law.channels[0].cap *= 2.0;
        assert_eq!(
            cached.evaluate(&covariate_law, &[2.0, 0.5]).unwrap(),
            covariate_law.baseline(&[2.0, 0.5]).unwrap(),
        );

        let mut filter = OnlineFilter::new(&law, "test").unwrap();
        filter.observe(&law, 0.0, &[(0, 1)], Some(&[]), 1).unwrap();
        filter.observe(&law, 2.0, &[(0, 3)], None, 2).unwrap();
        // Quantity 3 has geometric mark probability (1 - p) * p.
        let expected = -2.0 + 0.25_f64.ln();
        assert!((filter.stats.log_likelihood() - expected).abs() < 1e-12);
        filter.validate_checkpoint(&law, "test", 2).unwrap();

        // A covariate update and a separately delivered event at the same
        // endpoint both use the old baseline for scoring.
        let mut law = law;
        law.channels[0].weights.push(1.0);
        let mut filter = OnlineFilter::new(&law, "test").unwrap();
        filter.observe(&law, 0.0, &[], Some(&[0.0]), 1).unwrap();
        filter.observe(&law, 1.0, &[], Some(&[1.0]), 2).unwrap();
        filter.observe(&law, 1.0, &[(0, 2)], None, 3).unwrap();
        // Quantity 2 is the first geometric mark and has probability p.
        let mark_log_probability = 0.5_f64.ln();
        let expected = -1.0 + mark_log_probability;
        assert!((filter.stats.log_likelihood() - expected).abs() < 1e-12);

        // The next interval evaluates the new law and feature vector.
        law.channels[0].cap = 4.0;
        let next_rate = law.baseline(&[1.0, 1.0]).unwrap()[0];
        filter.observe(&law, 2.0, &[(0, 2)], None, 4).unwrap();
        let expected = next_rate.ln() + 2.0 * mark_log_probability - (1.0 + next_rate);
        assert!((filter.stats.log_likelihood() - expected).abs() < 1e-12);
    }
}
