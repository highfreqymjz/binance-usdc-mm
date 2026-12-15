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
use super::hawkes::{Channel, Mark, MarkLaw, Memory, MemoryBasis, Parameters};
use super::numeric::StabilityWorkspace;
use crate::Result;
use serde::{Deserialize, Serialize};

pub const ONLINE_STATS_VERSION: u32 = 14;

/// Time-discounted information and the forgetting rate κ (1/s) learned from
/// the frozen forward likelihood.
///
/// Per target e with parameters θ (baseline weights, then excitation) and a
/// covered interval with integrated intensity μ and packet log density L:
///
/// ```text
///   ρ  = exp(−κ Δt)
///   I' = ρ I + (1 − ρ) I₀ + J,         J = f fᵀ, f = ∇L (zero without arrival), I₀ = identity
///   D' = ρ D − Δt ρ (I − I₀) + dJ[v],  D = ∂I/∂κ, dJ[v] = (∂f v) fᵀ + f (∂f v)ᵀ
///   A  = I'⁻¹ g,                        g = ∇L − ∇μ
///   dA = I'⁻¹ (∇g v − D' A),            ∇g = ∇²(L − μ)
///   y  = θ + A
///   Π(y) = argmin (x − y)ᵀ I' (x − y) over excitation coordinates ≥ 0
///   θ' = (1 − α) θ + α Π(y)
///   v' = v + α (dA + dc) on free coordinates, (1 − α) v on those held at 0
/// ```
///
/// A is the unconstrained minimizer of the step's quadratic model
/// −gᵀ(x − θ) + ½ (x − θ)ᵀ I' (x − θ), which equals ½ (x − y)ᵀ I' (x − y) up
/// to a constant: Π(y), the projection of y in the information metric, is
/// that model's minimizer over the nonnegative excitation. It is not the
/// coordinatewise clamp unless I' is diagonal across the held coordinates.
/// With the coordinates Z held at 0 and the others F free,
/// Π(y)_F = y_F + c, I'_FF c = I'_FZ y_Z, and
/// I'_FF dc = D'_FZ y_Z + I'_FZ (v + dA)_Z − D'_FF c.
///
/// ∇g and ∂f are exact for this packet likelihood: the memory h does not
/// depend on θ (only on β and the mark scale), μ is linear in the
/// excitation and logistic in the baseline weights. α is the accepted
/// stability backtrack fraction and is held fixed (no derivative through
/// the backtrack search), and so is the set Z the projection holds at 0.
/// The stable domain is not part of Π: the backtrack along θ → Π(y) proves
/// only that its accepted point is certified, not that it is the model's
/// minimizer over that domain.
///
/// Mark Dirichlet and geometric-tail Beta masses are m = π + e with the
/// prior π stored explicitly and only the excess discounted:
/// e' = ρ e + n, ∂e'/∂κ = ρ ∂e/∂κ − Δt ρ e. No mass falls below its prior.
///
/// The forward score s_t = ∂ℓ_t(θ_t, m_t)/∂κ of the next interval's arrival
/// and mark log-likelihood under the parameters frozen before it is the
/// κ-gradient. The squared forward score accumulates with the same
/// discount, H' = ρ H + s_t². Its reciprocal scales the bounded step.
///
/// ```text
///   κ' = max(0, κ + clamp(s_t / H', −1/τ, u)),  u = 1/τ or 0
/// ```
///
/// τ is the largest information-weighted mean age of any discounted state
/// (retained information and excess mark masses). The weights exp(−κ·age)
/// are linear in κ only for |Δκ|·τ ≲ 1, so one e-fold of the oldest
/// retained information per step is the region in which the propagated
/// sensitivities hold.
/// κ is raised (u = 1/τ) only while every discounted state retains more
/// data than prior (tr(I − I₀) > tr I₀, excess mass > prior mass). Beyond
/// that edge the estimator is prior dominated, θ stops depending on κ and
/// the forward likelihood is flat in κ, so κ would be unidentified and
/// could not be brought back by its own gradient. κ can leave 0 whenever
/// s_t > 0 inside that region.
///
/// The sensitivities differentiate with κ held constant along the stream
/// (real-time recurrent learning): the history of κ itself is not
/// differentiated.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forgetting {
    /// κ in 1/s.
    pub rate: f64,
    /// Discounted Fisher information of the forward likelihood along κ (s²).
    pub rate_information: f64,
    /// Per target D = ∂I/∂κ, dense n×n row major.
    pub information_sensitivity: Vec<Vec<f64>>,
    /// Per target Σ age · tr(J) of the retained information (s), whose
    /// ratio to tr(I − I₀) is its information-weighted mean age.
    pub information_age: Vec<f64>,
    /// Per target v = ∂θ/∂κ in the information's parameter order.
    pub parameter_sensitivity: Vec<Vec<f64>>,
    pub mark_prior_category_mass: Vec<Vec<f64>>,
    pub mark_prior_tail_success_mass: Vec<f64>,
    pub mark_prior_tail_failure_mass: Vec<f64>,
    /// ∂m/∂κ for the corresponding masses.
    pub mark_category_sensitivity: Vec<Vec<f64>>,
    pub mark_tail_success_sensitivity: Vec<f64>,
    pub mark_tail_failure_sensitivity: Vec<f64>,
    /// Frozen packet log density up to κ-independent constants, including
    /// conditional marks and the integrated compensator, and Σ_t s_t.
    pub forward_log_likelihood: f64,
    pub forward_rate_score: f64,
}

impl Forgetting {
    /// State of a fresh estimator: κ = 0, nothing retained beyond the prior,
    /// so every sensitivity and age is 0 and the prior masses are the masses.
    fn fresh(estimator: &ProjectedNaturalGradient) -> Self {
        let zeros = |values: &[f64]| vec![0.0; values.len()];
        Self {
            rate: 0.0,
            rate_information: 0.0,
            information_sensitivity: estimator.information_factors.iter().map(|r| zeros(r)).collect(),
            information_age: vec![0.0; estimator.information_factors.len()],
            parameter_sensitivity: estimator.information_factors.iter()
                .map(|r| vec![0.0; (r.len() as f64).sqrt() as usize]).collect(),
            mark_prior_category_mass: estimator.mark_category_mass.clone(),
            mark_prior_tail_success_mass: estimator.mark_tail_success_mass.clone(),
            mark_prior_tail_failure_mass: estimator.mark_tail_failure_mass.clone(),
            mark_category_sensitivity: estimator.mark_category_mass.iter().map(|mass| zeros(mass)).collect(),
            mark_tail_success_sensitivity: zeros(&estimator.mark_tail_success_mass),
            mark_tail_failure_sensitivity: zeros(&estimator.mark_tail_failure_mass),
            forward_log_likelihood: 0.0,
            forward_rate_score: 0.0,
        }
    }

    /// Copy `source` into this state's storage.
    fn assign(&mut self, source: &Self) {
        let Self {
            rate,
            rate_information,
            information_sensitivity,
            information_age,
            parameter_sensitivity,
            mark_prior_category_mass,
            mark_prior_tail_success_mass,
            mark_prior_tail_failure_mass,
            mark_category_sensitivity,
            mark_tail_success_sensitivity,
            mark_tail_failure_sensitivity,
            forward_log_likelihood,
            forward_rate_score,
        } = source;
        self.rate = *rate;
        self.rate_information = *rate_information;
        self.information_sensitivity.clone_from(information_sensitivity);
        self.information_age.clone_from(information_age);
        self.parameter_sensitivity.clone_from(parameter_sensitivity);
        self.mark_prior_category_mass.clone_from(mark_prior_category_mass);
        self.mark_prior_tail_success_mass.clone_from(mark_prior_tail_success_mass);
        self.mark_prior_tail_failure_mass.clone_from(mark_prior_tail_failure_mass);
        self.mark_category_sensitivity.clone_from(mark_category_sensitivity);
        self.mark_tail_success_sensitivity.clone_from(mark_tail_success_sensitivity);
        self.mark_tail_failure_sensitivity.clone_from(mark_tail_failure_sensitivity);
        self.forward_log_likelihood = *forward_log_likelihood;
        self.forward_rate_score = *forward_rate_score;
    }

    fn valid_for(&self, estimator: &ProjectedNaturalGradient) -> bool {
        let finite = |values: &[f64]| values.iter().all(|value| value.is_finite());
        let channels = estimator.mark_category_mass.len();
        self.rate.is_finite()
            && self.rate >= 0.0
            && self.rate_information.is_finite()
            && self.rate_information >= 0.0
            && self.forward_log_likelihood.is_finite()
            && self.forward_rate_score.is_finite()
            && self.information_sensitivity.len() == estimator.information_factors.len()
            && self.information_age.len() == estimator.information_factors.len()
            && self.parameter_sensitivity.len() == estimator.information_factors.len()
            && estimator.information_factors.iter().enumerate().all(|(target, r)| {
                let n = self.parameter_sensitivity[target].len();
                n.checked_mul(n) == Some(r.len())
                    && self.information_sensitivity[target].len() == r.len()
                    && finite(&self.information_sensitivity[target])
                    && finite(&self.parameter_sensitivity[target])
                    && self.information_age[target].is_finite()
                    && self.information_age[target] >= 0.0
            })
            && self.mark_prior_category_mass.len() == channels
            && self.mark_category_sensitivity.len() == channels
            && self.mark_prior_tail_success_mass.len() == channels
            && self.mark_prior_tail_failure_mass.len() == channels
            && self.mark_tail_success_sensitivity.len() == channels
            && self.mark_tail_failure_sensitivity.len() == channels
            && (0..channels).all(|channel| {
                let mass = &estimator.mark_category_mass[channel];
                let prior = &self.mark_prior_category_mass[channel];
                prior.len() == mass.len()
                    && self.mark_category_sensitivity[channel].len() == mass.len()
                    && finite(&self.mark_category_sensitivity[channel])
                    && prior.iter().zip(mass).all(|(p, m)| p.is_finite() && *p >= 0.0 && *p <= *m)
                    && prior.iter().sum::<f64>() > 0.0
                    && self.mark_prior_tail_success_mass[channel] > 0.0
                    && self.mark_prior_tail_failure_mass[channel] > 0.0
                    && self.mark_prior_tail_success_mass[channel] <= estimator.mark_tail_success_mass[channel]
                    && self.mark_prior_tail_failure_mass[channel] <= estimator.mark_tail_failure_mass[channel]
                    && self.mark_tail_success_sensitivity[channel].is_finite()
                    && self.mark_tail_failure_sensitivity[channel].is_finite()
            })
    }

    /// Discount the excess of one mass over its prior and propagate ∂m/∂κ.
    fn discount(mass: &mut f64, prior: f64, sensitivity: &mut f64, observed: f64, rho: f64, dt: f64) {
        let excess = (*mass - prior).max(0.0);
        *sensitivity = rho * *sensitivity - dt * rho * excess;
        *mass = if rho == 1.0 { *mass + observed } else { prior + (rho * excess + observed) };
    }

    /// Frozen forward score along κ of
    /// categorical counts under Dirichlet-mean probabilities m / Σm.
    fn categorical_forward(mass: &[f64], sensitivity: &[f64], counts: &[u64]) -> f64 {
        let total = mass.iter().sum::<f64>();
        let total_sensitivity = sensitivity.iter().sum::<f64>();
        let observed = mass.iter().zip(counts)
            .filter(|(mass, _)| **mass > 0.0)
            .map(|(_, count)| *count as f64)
            .sum::<f64>();
        if total <= 0.0 || observed == 0.0 {
            return 0.0;
        }
        let mut score = -observed * total_sensitivity / total;
        for ((m, q), count) in mass.iter().zip(sensitivity).zip(counts) {
            if *m <= 0.0 {
                continue;
            }
            if *count > 0 {
                score += *count as f64 * q / m;
            }
        }
        score
    }

    /// The same for the geometric tail: successes (tail events) and
    /// failures (excess lots) under p = a / (a + b).
    fn geometric_forward(success: f64, failure: f64, ds: f64, df: f64, events: u64, excess: u64) -> f64 {
        if events == 0 && excess == 0 {
            return 0.0;
        }
        let total = success + failure;
        let p = success / total;
        // Match the represented tail law when the ratio rounds to one.
        // Differentiate log masses directly to avoid subtracting 1 − p.
        if p == 1.0 {
            return 0.0;
        }
        let normalizer = (ds + df) / total;
        events as f64 * (ds / success - normalizer)
            + excess as f64 * (df / failure - normalizer)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectedNaturalGradient {
    pub updates: u64,
    /// Time actually used in accepted parameter updates.
    accepted_exposure: f64,
    /// Covered time since the last accepted update. Rejection rolls back
    /// the proposal but must not stop the information decay clock.
    deferred_decay: f64,
    // Even a declined gradient consumes one completed packet. Keep its
    // size in the evidence, separate from the last certified law.
    observed_sizes: Vec<(u64, u64)>,
    /// Fixed for the life of this estimator, including checkpoint recovery.
    stability_weights: Vec<f64>,
    /// Per target, upper triangular R with RᵀR = I_t, the time-discounted
    /// information of `Forgetting`. With κ = 0 this is the initial metric
    /// plus all accumulated batch Fisher information.
    pub information_factors: Vec<Vec<f64>>,
    /// Dirichlet sufficient masses for the mark categories, including the
    /// geometric tail as the final category for each channel.
    pub mark_category_mass: Vec<Vec<f64>>,
    /// Beta sufficient masses for the geometric-tail success probability.
    pub mark_tail_success_mass: Vec<f64>,
    pub mark_tail_failure_mass: Vec<f64>,
    pub forgetting: Forgetting,
}
impl ProjectedNaturalGradient {
    fn dimensions(parameters: &Parameters) -> impl Iterator<Item = usize> + '_ {
        parameters
            .channels
            .iter()
            .zip(&parameters.excitation)
            .map(|(channel, row)| channel.weights.len() + row.iter().map(Vec::len).sum::<usize>())
    }
    /// The prior of the mark masses is the fitted law with the evidence it
    /// was estimated from (`MarkLaw::fit_events`, `fit_tail_events`): the
    /// fit's own smoothed category counts and tail successes and failures,
    /// so online counts add to the fit's sample instead of outweighing a
    /// single pseudo-observation of it. No event is counted twice (§3): the
    /// fit reads the window up to its cut, and its estimator starts on a
    /// filter built at that cut (`OnlineFilter::from_observed_state` with
    /// the cut's memory; `enable_learning` on that filter), so the online
    /// counts are the intervals after the cut only — the operations the
    /// public Learner deferred from the cut on and replays. A later fit
    /// starts a new estimator from its own batch law the same way.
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
                channel.marks.fit_events * bin.probability
            }).chain(std::iter::once(
                channel.marks.fit_events * channel.marks.tail_probability,
            )).collect()
        }).collect();
        let mark_tail_success_mass = parameters.channels.iter().map(|channel| {
            channel.marks.fit_tail_events
        }).collect();
        // The geometric tail's maximum-likelihood success s = S/(S + F) of
        // S successes and F failures (the fit's excess lots and the Jeffreys
        // half): F = S(1 − s)/s.
        let mark_tail_failure_mass = parameters.channels.iter().map(|channel| {
            channel.marks.fit_tail_events * (1.0 - channel.marks.tail_success) / channel.marks.tail_success
        }).collect();
        let mut estimator = Self {
            updates: 0,
            accepted_exposure: 0.0,
            deferred_decay: 0.0,
            observed_sizes: parameters.packet_sizes.clone(),
            stability_weights: parameters.integrated()
                .and_then(|matrix| super::numeric::stability_certificate(&matrix, 0., 10000))
                .map(|(_, w)| w).unwrap_or_default(),
            information_factors,
            mark_category_mass,
            mark_tail_success_mass,
            mark_tail_failure_mass,
            forgetting: Forgetting::default(),
        };
        estimator.forgetting = Forgetting::fresh(&estimator);
        estimator
    }
    fn valid_for(&self, parameters: &Parameters) -> bool {
        self.accepted_exposure.is_finite() && self.accepted_exposure >= 0.0
            && (self.updates == 0) == (self.accepted_exposure == 0.0)
            && self.deferred_decay.is_finite() && self.deferred_decay >= 0.0
            && Parameters::histogram_totals(&self.observed_sizes).is_ok()
            && self.stability_weights.len() == parameters.channels.len()
            && self.stability_weights.iter().all(|x| x.is_finite() && *x > 0.)
            && self.information_factors.len() == parameters.channels.len()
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
            && self.forgetting.valid_for(self)
    }
    /// The Wald distance of the law `published` from `estimate`, the law this
    /// estimator holds, in the estimator's own information metric, and its
    /// degrees of freedom. Per target, ‖R (θ − θ₀)‖² with RᵀR the retained
    /// information of the baseline weights and excitation; per channel the
    /// multinomial Fisher form M Σ (p − p₀)²/p of the mark categories, M
    /// their total mass, and N (s − s₀)²/(s (1 − s)) of the geometric tail,
    /// N its success and failure mass. A published value off the estimate's
    /// support (p = 0 where p₀ ≠ 0) is at infinite distance. Under the
    /// estimate the statistic is asymptotically χ² with the returned degrees,
    /// when the law is correctly specified and the information is the
    /// estimate's own: a reference for republication, not a test level.
    pub fn information_distance(&self, estimate: &Parameters, published: &Parameters) -> Result<(f64, usize)> {
        if !self.valid_for(estimate)
            || published.channels.len() != estimate.channels.len()
            || published.excitation.len() != estimate.excitation.len()
        {
            return Err("information distance between laws of different structure".into());
        }
        let mut statistic = 0.0;
        let mut degrees = 0usize;
        let (packets, _) = estimate.packet_totals()?;
        let (prior, _) = published.packet_totals()?;
        if estimate.packet_sizes.iter().map(|x| x.0).ne(published.packet_sizes.iter().map(|x| x.0)) {
            return Ok((f64::INFINITY, 1));
        }
        for ((_, n), (_, old)) in estimate.packet_sizes.iter().zip(&published.packet_sizes) {
            let p = *n as f64 / packets as f64;
            let q = *old as f64 / prior as f64;
            statistic += packets as f64 * (p - q).powi(2) / p;
        }
        degrees += estimate.packet_sizes.len() - 1;
        for (target, r) in self.information_factors.iter().enumerate() {
            let (channel, base) = (&estimate.channels[target], &published.channels[target]);
            if channel.weights.len() != base.weights.len()
                || estimate.excitation[target].len() != published.excitation[target].len()
                || estimate.excitation[target].iter().zip(&published.excitation[target]).any(|(a, b)| a.len() != b.len())
            {
                return Err("information distance between laws of different structure".into());
            }
            let difference: Vec<f64> = channel.weights.iter().chain(estimate.excitation[target].iter().flatten())
                .zip(base.weights.iter().chain(published.excitation[target].iter().flatten()))
                .map(|(value, reference)| value - reference)
                .collect();
            let n = difference.len();
            if n * n != r.len() {
                return Err("information distance dimension mismatch".into());
            }
            for i in 0..n {
                let projected = (i..n).map(|j| r[i * n + j] * difference[j]).sum::<f64>();
                statistic += projected * projected;
            }
            degrees += n;
        }
        for (index, (channel, base)) in estimate.channels.iter().zip(&published.channels).enumerate() {
            let (marks, reference) = (&channel.marks, &base.marks);
            if marks.bins.len() != reference.bins.len() {
                return Err("information distance between mark laws of different support".into());
            }
            let total = self.mark_category_mass[index].iter().sum::<f64>();
            let categories = marks.bins.iter().map(|bin| bin.probability).chain(std::iter::once(marks.tail_probability))
                .zip(reference.bins.iter().map(|bin| bin.probability).chain(std::iter::once(reference.tail_probability)));
            for (probability, published_probability) in categories {
                let difference = probability - published_probability;
                if probability > 0.0 {
                    statistic += total * difference * difference / probability;
                } else if difference != 0.0 {
                    return Ok((f64::INFINITY, degrees));
                }
            }
            degrees += marks.bins.len();
            let tail_mass = self.mark_tail_success_mass[index] + self.mark_tail_failure_mass[index];
            let success = marks.tail_success;
            let difference = success - reference.tail_success;
            statistic += tail_mass * difference * difference / (success * (1.0 - success));
            degrees += 1;
        }
        if statistic.is_nan() {
            return Err("information distance is undefined".into());
        }
        Ok((statistic, degrees))
    }
    /// Copy `source` into this estimator's storage.
    fn assign(&mut self, source: &Self) {
        let Self {
            updates,
            accepted_exposure,
            deferred_decay,
            observed_sizes,
            stability_weights,
            information_factors,
            mark_category_mass,
            mark_tail_success_mass,
            mark_tail_failure_mass,
            forgetting,
        } = source;
        self.updates = *updates;
        self.accepted_exposure = *accepted_exposure;
        self.deferred_decay = *deferred_decay;
        self.observed_sizes.clone_from(observed_sizes);
        self.stability_weights.clone_from(stability_weights);
        self.information_factors.clone_from(information_factors);
        self.mark_category_mass.clone_from(mark_category_mass);
        self.mark_tail_success_mass.clone_from(mark_tail_success_mass);
        self.mark_tail_failure_mass.clone_from(mark_tail_failure_mass);
        self.forgetting.assign(forgetting);
    }
    /// RᵀR − I₀, dense row major.
    fn excess_information(r: &[f64], n: usize, excess: &mut Vec<f64>) {
        excess.clear();
        excess.extend((0..n * n).map(|index| {
            let (i, j) = (index / n, index % n);
            let value = (0..=i.min(j)).map(|k| r[k * n + i] * r[k * n + j]).sum::<f64>();
            if i == j { value - 1.0 } else { value }
        }));
    }
    /// RᵀR becomes ρ RᵀR + (1 − ρ) I₀, I₀ the identity, by scaling R and
    /// stacking the prior rows.
    fn discount_information(r: &mut [f64], n: usize, rho: f64, row: &mut Vec<f64>) {
        if rho < 1.0 {
            let scale = rho.sqrt();
            r.iter_mut().for_each(|value| *value *= scale);
            let prior = (1.0 - rho).sqrt();
            for i in 0..n {
                row.clear();
                row.resize(n, 0.0);
                row[i] = prior;
                Self::rank_one(r, row);
            }
        }
    }
    /// Stack a row below R and restore the triangle by plane rotations:
    /// RᵀR gains rowᵀrow.
    fn rank_one(r: &mut [f64], row: &mut [f64]) {
        let n = row.len();
        for i in 0..n {
            if row[i] == 0.0 {
                continue;
            }
            let pivot = r[i * n + i].hypot(row[i]);
            let cosine = r[i * n + i] / pivot;
            let sine = row[i] / pivot;
            r[i * n + i] = pivot;
            for j in i + 1..n {
                let old = r[i * n + j];
                r[i * n + j] = cosine * old + sine * row[j];
                row[j] = cosine * row[j] - sine * old;
            }
        }
    }
    /// The minimizer x of (x − y)ᵀ RᵀR (x − y) over x_j ≥ 0 for
    /// j ≥ `unconstrained`, by the primal active-set method: `held` marks
    /// the coordinates at 0, whose multipliers are nonnegative at the
    /// result. Keep R in square-root form even on a constrained face.
    #[allow(clippy::too_many_arguments)]
    fn project(
        r: &[f64],
        unconstrained: usize,
        y: &[f64],
        x: &mut Vec<f64>,
        held: &mut Vec<bool>,
        information: &mut Vec<f64>,
        factor: &mut Vec<f64>,
        free: &mut Vec<usize>,
        offset: &mut Vec<f64>,
    ) -> Result<()> {
        let n = y.len();
        x.clear();
        x.extend(y.iter().enumerate().map(|(j, value)| if j >= unconstrained { value.max(0.0) } else { *value }));
        held.clear();
        held.extend(y.iter().enumerate().map(|(j, value)| j >= unconstrained && *value < 0.0));
        if !held.contains(&true) {
            return Ok(());
        }
        // The model value at the last point a held coordinate was released
        // from: a release that does not lower it is rounding, not descent.
        let mut released_at = f64::INFINITY;
        loop {
            // z: the minimizer with the held coordinates at 0.
            Self::factor_free(r, held, factor, free)?;
            offset.clear();
            offset.resize(n, 0.0);
            Self::solve_free(factor, held, free, offset, |k| y[k])?;
            // The first bound the segment x → z meets.
            let mut step = 1.0;
            let mut blocking = None;
            for j in unconstrained..n {
                let target = y[j] + offset[j];
                if !held[j] && target < 0.0 {
                    let fraction = x[j] / (x[j] - target);
                    if fraction < step {
                        step = fraction;
                        blocking = Some(j);
                    }
                }
            }
            for j in 0..n {
                if !held[j] {
                    let target = y[j] + offset[j];
                    x[j] = if blocking.is_some() { x[j] + step * (target - x[j]) } else { target };
                }
            }
            if let Some(j) = blocking {
                x[j] = 0.0;
                held[j] = true;
                continue;
            }
            // Multipliers of the held coordinates: the model's gradient there.
            // Evaluate ||R(x-y)||² and RᵀR(x-y) without subtracting
            // nearly equal entries of a normal matrix.
            information.clear();
            information.extend((0..n).map(|i| {
                (i..n).map(|j| r[i*n+j] * (x[j]-y[j])).sum::<f64>()
            }));
            let gradient = |a: usize| (0..=a).map(|k| r[k*n+a] * information[k]).sum::<f64>();
            let value = information.iter().map(|z| z*z).sum::<f64>();
            if !value.is_finite() {
                return Err("online estimator: nonfinite information projection".into());
            }
            let release = (0..n).filter(|a| held[*a]).map(|a| (a, gradient(a)))
                .filter(|(_, multiplier)| *multiplier < 0.0)
                .min_by(|a, b| a.1.total_cmp(&b.1));
            match release {
                Some((a, _)) if value < released_at => {
                    released_at = value;
                    held[a] = false;
                }
                _ => return Ok(()),
            }
        }
    }
    /// Orthogonal row rotations on the existing square root. With F
    /// the free coordinates and Z the held ones, Q R_F = [T; 0].
    /// Apply the same rotations to R_Z for both projection and tangent.
    /// T retains positive pivots even when forming RᵀR would lose the prior.
    fn factor_free(r: &[f64], held: &[bool], factor: &mut Vec<f64>, free: &mut Vec<usize>) -> Result<()> {
        let n = held.len();
        free.clear();
        free.extend((0..n).filter(|&j| !held[j]));
        factor.clear();
        factor.extend_from_slice(r);
        for (i, &column) in free.iter().enumerate() {
            for k in (i+1..=column).rev() {
                let b = factor[k*n+column];
                if b == 0.0 { continue; }
                let a = factor[i*n+column];
                let norm = a.hypot(b);
                let (c, s) = (a / norm, b / norm);
                for j in 0..n {
                    let (u, v) = (factor[i*n+j], factor[k*n+j]);
                    factor[i*n+j] = c.mul_add(u, s*v);
                    factor[k*n+j] = c.mul_add(v, -s*u);
                }
                factor[i*n+column] = norm;
                factor[k*n+column] = 0.0;
            }
            let pivot = factor[i*n+column];
            if !(pivot > 0.0 && pivot.is_finite()) {
                return Err("online estimator: singular free information factor".into());
            }
        }
        Ok(())
    }

    /// T u = T⁻ᵀ b + (Q R_Z)_top z. For projection b=0. For its
    /// derivative b contains only the information sensitivity terms.
    fn solve_free(
        factor: &[f64], held: &[bool], free: &[usize], b: &mut [f64],
        z: impl Fn(usize) -> f64,
    ) -> Result<()> {
        let n = held.len();
        for (i, &f) in free.iter().enumerate() {
            let cross = (0..i).map(|k| factor[k*n+f] * b[free[k]]).sum::<f64>();
            b[f] = (b[f] - cross) / factor[i*n+f];
        }
        for (i, &f) in free.iter().enumerate().rev() {
            let rhs = (0..n).filter(|&k| held[k]).map(|k| factor[i*n+k] * z(k)).sum::<f64>();
            let cross = free[i+1..].iter().map(|&k| factor[i*n+k] * b[k]).sum::<f64>();
            b[f] = (b[f] + rhs - cross) / factor[i*n+f];
            if !b[f].is_finite() { return Err("online estimator: nonfinite information solve".into()); }
        }
        Ok(())
    }
    /// Solve RᵀR x = b in place by triangular substitution.
    fn solve(r: &[f64], b: &mut [f64]) -> Result<()> {
        let n = b.len();
        for i in 0..n {
            let cross = (0..i).map(|j| r[j * n + i] * b[j]).sum::<f64>();
            b[i] = (b[i] - cross) / r[i * n + i];
        }
        for i in (0..n).rev() {
            let cross = (i + 1..n).map(|j| r[i * n + j] * b[j]).sum::<f64>();
            b[i] = (b[i] - cross) / r[i * n + i];
        }
        if b.iter().chain(r.iter()).any(|v| !v.is_finite()) {
            return Err("online estimator: nonfinite information solve".into());
        }
        Ok(())
    }
    /// Apply to a staged estimator. Publish the parameters only after validation.
    ///
    /// Each proposal must improve or preserve the frozen packet score
    /// and contract in the fixed norm. False discards the staged update
    /// without invalidating an already certified predictor.
    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        parameters: &mut Parameters,
        memory: &Memory,
        features: &[f64],
        dt: f64,
        counts: &[u64],
        mark_counts: &[Vec<u64>],
        tail_excess: &[u64],
        workspace: &mut StepWorkspace,
    ) -> Result<bool> {
        if !dt.is_finite() || dt <= 0.0 || !self.valid_for(parameters) {
            return Err("online estimator: invalid interval or information factor".into());
        }
        let mut forgetting = std::mem::take(&mut self.forgetting);
        let kappa = forgetting.rate;
        // Only the current interval contributes a compensator. Earlier
        // declined intervals have already been scored under their own law.
        let elapsed = self.deferred_decay + dt;
        if !elapsed.is_finite() {
            return Err("online estimator: decay clock overflow".into());
        }
        let rho = (-kappa * elapsed).exp();
        if !(0.0..=1.0).contains(&rho) {
            return Err("online estimator: invalid forgetting factor".into());
        }
        let StepWorkspace {
            candidate,
            proposed,
            stability,
            integrals,
            decay,
            endpoint,
            rate_gradient,
            gradient,
            fisher_row,
            gradient_tangent,
            fisher_tangent,
            excess,
            row,
            correction,
            tangents,
            clamped,
            proposal,
            projected,
            information,
            factor,
            free,
            offset,
        } = workspace;
        let candidate = match candidate {
            Some(candidate) => {
                copy_law(candidate, parameters);
                candidate
            }
            None => candidate.insert(parameters.clone()),
        };
        let proposed = proposed.get_or_insert_with(|| parameters.clone());
        memory.validate(candidate)?;
        candidate.check_baseline_features(features)?;
        let channels = candidate.channels.len();
        if counts.len() != channels
            || mark_counts.len() != channels
            || tail_excess.len() != channels
        {
            return Err("online estimator: invalid channel counts".into());
        }
        // Differentiate the frozen packet score along κ. The scalar value
        // is evaluated once below by the same function as the line search.
        let mut score = 0.0;
        for (channel_index, channel) in candidate.channels.iter_mut().enumerate() {
            let observed = &mark_counts[channel_index];
            if observed.len() != channel.marks.bins.len() + 1 {
                return Err("online estimator: invalid mark category counts".into());
            }
            let s = Forgetting::categorical_forward(
                &self.mark_category_mass[channel_index],
                &forgetting.mark_category_sensitivity[channel_index],
                observed,
            );
            let tail_events = observed.last().copied().unwrap_or(0);
            let ts = Forgetting::geometric_forward(
                self.mark_tail_success_mass[channel_index],
                self.mark_tail_failure_mass[channel_index],
                forgetting.mark_tail_success_sensitivity[channel_index],
                forgetting.mark_tail_failure_sensitivity[channel_index],
                tail_events,
                tail_excess[channel_index],
            );
            score += s + ts;
            for ((mass, prior), (sensitivity, count)) in self.mark_category_mass[channel_index]
                .iter_mut()
                .zip(&forgetting.mark_prior_category_mass[channel_index])
                .zip(forgetting.mark_category_sensitivity[channel_index].iter_mut().zip(observed))
            {
                Forgetting::discount(mass, *prior, sensitivity, *count as f64, rho, elapsed);
            }
            Forgetting::discount(
                &mut self.mark_tail_success_mass[channel_index],
                forgetting.mark_prior_tail_success_mass[channel_index],
                &mut forgetting.mark_tail_success_sensitivity[channel_index],
                tail_events as f64,
                rho,
                elapsed,
            );
            Forgetting::discount(
                &mut self.mark_tail_failure_mass[channel_index],
                forgetting.mark_prior_tail_failure_mass[channel_index],
                &mut forgetting.mark_tail_failure_sensitivity[channel_index],
                tail_excess[channel_index] as f64,
                rho,
                elapsed,
            );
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
            // The law states the evidence it now rests on: the discounted
            // masses, as the fit's smoothed counts did at its formation.
            channel.marks.fit_events = total;
            channel.marks.fit_tail_events = success;
            if !channel.marks.tail_probability.is_finite()
                || !(0.0..=1.0).contains(&channel.marks.tail_probability)
                || !channel.marks.tail_success.is_finite()
                || channel.marks.tail_success <= 0.0
                || channel.marks.tail_success >= 1.0
            {
                return Err("online estimator: invalid learned mark law".into());
            }
        }
        integrals.clear();
        integrals.extend(candidate.beta.iter().map(|&beta| Memory::integrated_decay(beta, dt)));
        decay.clear();
        decay.extend(candidate.beta.iter().map(|&beta| (-beta * dt).exp()));
        // Freeze every channel and its κ tangent before updating any block.
        // Given packet size K>0, L = Σ n_i log λ_i - (K-1) log Σ λ_i
        // up to the unordered mark mass. Empty exposure contributes only -Σμ.
        let size = counts.iter().try_fold(0u64, |a,&b| a.checked_add(b)).ok_or("packet size overflow")?;
        let extra = size.saturating_sub(1) as f64;
        if size != 0 {
            match self.observed_sizes.binary_search_by_key(&size, |x| x.0) {
                Ok(i) => self.observed_sizes[i].1 = self.observed_sizes[i].1.checked_add(1).ok_or("packet count overflow")?,
                Err(i) => self.observed_sizes.insert(i, (size, 1)),
            }
        }
        candidate.packet_sizes.clone_from(&self.observed_sizes);
        candidate.packet_totals()?;
        endpoint.clear();
        let (mut total, mut total_v) = (0., 0.);
        for (i, channel) in candidate.channels.iter().enumerate() {
            let fraction = channel.baseline_fraction(features)?;
            let b = channel.cap * fraction;
            let rate = memory.integrate_excitation(&candidate.excitation[i], |j| decay[j], b);
            let v = &forgetting.parameter_sensitivity[i];
            let slope = b * (1. - fraction);
            let mut tangent = slope * features.iter().zip(v).map(|(x,y)| x*y).sum::<f64>();
            for (h, weights) in memory.h.iter().zip(v[features.len()..].chunks_exact(decay.len())) {
                tangent += h.iter().zip(&*decay).zip(weights).map(|((h,d),w)| h*d*w).sum::<f64>();
            }
            if !rate.is_finite() || rate < 0. || (counts[i] > 0 && rate == 0.) {
                return Err("invalid packet endpoint intensity".into());
            }
            total += rate;
            total_v += tangent;
            endpoint.push((rate,tangent));
        }
        if !total.is_finite() || (extra > 0. && total <= 0.) { return Err("invalid packet rate".into()); }
        let same = if size > 1 { counts.iter().position(|&n| n == size) } else { None };
        let (_, shared) = super::hawkes::packet::adjustment(candidate.shared_direction, size,
            same.map(|i| endpoint[i].0), total);
        // d log mixture is the posterior mean of the two scores.
        // Differentiate that posterior as well for the forgetting tangent.
        let shared_v = same.map_or(0., |i| shared * (1.-shared) * extra
            * (total_v / total - endpoint[i].1 / endpoint[i].0));
        let common = if extra > 0. { extra * (1.-shared) / total } else { 0. };
        let common_v = if extra > 0. { common * (total_v / total) + extra * shared_v / total } else { 0. };
        // Per target: ∂A/∂κ and which coordinates the projection clamped.
        tangents.resize_with(channels, Vec::new);
        clamped.resize_with(channels, Vec::new);
        for (target, &observed) in counts.iter().enumerate() {
            let channel = &mut candidate.channels[target];
            let fraction = channel.baseline_fraction(features)?;
            let baseline = channel.cap * fraction;
            let weights = channel.weights.len();
            let n = weights + candidate.excitation[target].iter().map(Vec::len).sum::<usize>();
            let v = &forgetting.parameter_sensitivity[target];
            if v.len() != n || features.len() != weights {
                return Err("online estimator: information dimension mismatch".into());
            }
            let (rate, rate_v) = endpoint[target];
            let own = if observed > 0 { (observed as f64 - extra * shared) / rate } else { 0. };
            let factor_rate = own - common;
            let tangent_rate = common_v - if observed > 0 { own * (rate_v / rate) + extra * shared_v / rate } else { 0. };
            let slope = baseline * (1. - fraction);
            let feature_v = features.iter().zip(v).map(|(a,b)| a*b).sum::<f64>();
            let bend_v = slope * (1. - 2. * fraction) * feature_v;
            rate_gradient.clear();
            rate_gradient.extend(features.iter().map(|x| slope * x));
            for h in &memory.h {
                rate_gradient.extend(h.iter().zip(&*decay).map(|(x,d)| x*d));
            }
            for buffer in [&mut *gradient, &mut *fisher_row, &mut *gradient_tangent, &mut *fisher_tangent] {
                buffer.clear();
                buffer.resize(n, 0.);
            }
            for i in 0..n {
                let (integrated, tangent) = if i < weights {
                    (rate_gradient[i] * dt, bend_v * features[i])
                } else {
                    let j = i - weights;
                    (memory.h[j / integrals.len()][j % integrals.len()] * integrals[j % integrals.len()], 0.)
                };
                fisher_row[i] = factor_rate * rate_gradient[i];
                fisher_tangent[i] = tangent_rate * rate_gradient[i] + factor_rate * tangent;
                gradient[i] = fisher_row[i] - integrated;
                gradient_tangent[i] = fisher_tangent[i] - tangent * dt;
            }
            score += gradient.iter().zip(v).map(|(a,b)| a*b).sum::<f64>();
            let informative = factor_rate != 0.;
            // D' = ρ D − Δt ρ (I − I₀) + (∂f v) fᵀ + f (∂f v)ᵀ.
            let r = &mut self.information_factors[target];
            Self::excess_information(r, n, excess);
            let sensitivity = &mut forgetting.information_sensitivity[target];
            for i in 0..n {
                for j in 0..n {
                    let index = i * n + j;
                    sensitivity[index] = rho * sensitivity[index] - elapsed * rho * excess[index]
                        + fisher_tangent[i] * fisher_row[j] + fisher_row[i] * fisher_tangent[j];
                }
            }
            forgetting.information_age[target] = rho * forgetting.information_age[target]
                + elapsed * rho * (0..n).map(|i| excess[i * n + i]).sum::<f64>().max(0.0);
            // I' = ρ I + (1 − ρ) I₀ + J by rotations of the triangular factor.
            Self::discount_information(r, n, rho, row);
            if informative {
                // The Fisher row is not read again: the rotations may use it up.
                Self::rank_one(r, fisher_row);
            }
            Self::solve(r, gradient)?;
            let direction = &*gradient;
            correction.clear();
            correction.extend((0..n).map(|i| {
                gradient_tangent[i]
                    - (0..n).map(|j| sensitivity[i * n + j] * direction[j]).sum::<f64>()
            }));
            Self::solve(r, correction)?;
            // y = θ + A, then its projection in the information metric.
            proposal.clear();
            proposal.extend(
                channel.weights.iter().chain(candidate.excitation[target].iter().flatten())
                    .zip(direction).map(|(value, delta)| value + delta),
            );
            if proposal.iter().any(|value| !value.is_finite()) {
                return Err("online estimator: excitation overflow".into());
            }
            let clamped = &mut clamped[target];
            Self::project(r, weights, proposal, projected, clamped, information, factor, free, offset)?;
            if clamped.contains(&true) {
                // dc on the free coordinates, the held set fixed:
                // I_FF dc = D_FZ y_Z + I_FZ (v + dA)_Z − D_FF c, c = Π(y)_F − y_F.
                offset.clear();
                offset.extend((0..n).map(|f| {
                    (0..n).map(|k| {
                        if clamped[k] {
                            sensitivity[f * n + k] * proposal[k]
                        } else {
                            -sensitivity[f * n + k] * (projected[k] - proposal[k])
                        }
                    }).sum::<f64>()
                }));
                Self::solve_free(factor, clamped, free, offset, |k| v[k] + correction[k])?;
                for (j, tangent) in correction.iter_mut().enumerate() {
                    if !clamped[j] {
                        *tangent += offset[j];
                    }
                }
            }
            let (baseline, excitation) = projected.split_at(weights);
            channel.weights.copy_from_slice(baseline);
            for (coefficient, value) in candidate.excitation[target].iter_mut().flatten().zip(excitation) {
                *coefficient = *value;
            }
            tangents[target].clone_from(correction);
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
        // Compare on the identical frozen exposure, including the probability
        // of observed marks. Bin widths and packet multiplicities cancel.
        let likelihood = |law: &Parameters| -> Result<f64> {
            let (mut log, mut sum) = (0., 0.);
            let mut mono_rate = None;
            for (i, channel) in law.channels.iter().enumerate() {
                let b = channel.cap * channel.baseline_fraction(features)?;
                let rate = memory.integrate_excitation(&law.excitation[i], |j| decay[j], b);
                sum += rate;
                if same == Some(i) { mono_rate = Some(rate); }
                let mean = memory.integrate_excitation(&law.excitation[i], |j| integrals[j], b * dt);
                if !mean.is_finite() || mean < 0. { return Err("invalid integrated intensity".into()); }
                log -= mean;
                if counts[i] == 0 { continue; }
                log += counts[i] as f64 * rate.ln();
                let m = &channel.marks;
                for (bin, &count) in m.bins.iter().zip(&mark_counts[i]) {
                    if count > 0 { log += count as f64 * bin.probability.ln(); }
                }
                let tails = mark_counts[i][m.bins.len()];
                if tails > 0 {
                    log += tails as f64 * (m.tail_probability.ln() + m.tail_success.ln())
                        + tail_excess[i] as f64 * (-m.tail_success).ln_1p();
                }
            }
            if extra > 0. {
                log += super::hawkes::packet::adjustment(law.shared_direction, size, mono_rate, sum).0 - extra * sum.ln();
            }
            if !log.is_finite() { return Err("invalid forward packet score".into()); }
            Ok(log)
        };
        let initial = likelihood(parameters)?;
        forgetting.forward_log_likelihood += initial;
        forgetting.forward_rate_score += score;
        // Score evidence advances on every completed forecast, so it
        // discounts by dt alone even if the parameter step was declined.
        forgetting.rate_information = (-kappa * dt).exp() * forgetting.rate_information + score * score;
        if !forgetting.forward_log_likelihood.is_finite()
            || !forgetting.forward_rate_score.is_finite()
            || !forgetting.rate_information.is_finite()
        {
            return Err("online estimator: nonfinite frozen score".into());
        }
        let mut admissible = |law: &Parameters| likelihood(law).is_ok_and(|l| l >= initial)
            && law.validate_online(&self.stability_weights, stability).is_ok();
        let mut accepted = 1.0;
        if !admissible(candidate) {
            std::mem::swap(proposed, candidate);
            let mut fraction = 0.5;
            loop {
                let stepped = fraction >= f64::EPSILON / 2.0;
                copy_law(candidate, parameters);
                candidate.packet_sizes.clone_from(&self.observed_sizes);
                for (channel, target) in candidate.channels.iter_mut().zip(&proposed.channels) {
                    copy_marks(&mut channel.marks, &target.marks);
                    if !stepped {
                        continue;
                    }
                    for (weight, proposed_weight) in channel.weights.iter_mut().zip(&target.weights)
                    {
                        *weight = (1.0 - fraction) * *weight + fraction * *proposed_weight;
                    }
                }
                if stepped {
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
                }
                if admissible(candidate) {
                    accepted = if stepped { fraction } else { 0.0 };
                    break;
                }
                if !stepped {
                    // At zero intensity step the proposed marks still
                    // changed. Forgetting can make that proposal worse.
                    // A genuinely invalid incumbent must still fail.
                    parameters.validate_online(&self.stability_weights, stability)?;
                    self.deferred_decay = elapsed;
                    self.forgetting = forgetting;
                    return Ok(false);
                }
                fraction *= 0.5;
            }
        }
        // v' = v + α (dA + dc); a held coordinate is (1 − α) θ + α·0.
        for ((v, tangent), clamped) in forgetting.parameter_sensitivity.iter_mut().zip(&*tangents).zip(&*clamped) {
            for ((value, delta), clamp) in v.iter_mut().zip(tangent).zip(clamped) {
                *value = if *clamp { (1.0 - accepted) * *value } else { *value + accepted * delta };
            }
        }
        // κ step scaled by discounted squared scores, bounded by
        // the age of the retained information, and raised only while every
        // discounted state still holds more data than prior.
        let mut age = 0.0_f64;
        let mut data_dominates = true;
        for (target, r) in self.information_factors.iter().enumerate() {
            let n = forgetting.parameter_sensitivity[target].len();
            let retained = (0..n)
                .map(|i| (0..=i).map(|k| r[k * n + i] * r[k * n + i]).sum::<f64>() - 1.0)
                .sum::<f64>();
            data_dominates &= retained > n as f64;
            if retained > 0.0 {
                age = age.max(forgetting.information_age[target] / retained);
            }
        }
        let mut mark_age = |masses: &[f64], priors: &[f64], sensitivities: &[f64]| {
            let excess = masses.iter().zip(priors).map(|(m, p)| (m - p).max(0.0)).sum::<f64>();
            data_dominates &= excess > priors.iter().sum::<f64>();
            let aged = -sensitivities.iter().sum::<f64>();
            if excess > 0.0 && aged > 0.0 {
                age = age.max(aged / excess);
            }
        };
        for channel in 0..channels {
            mark_age(
                &self.mark_category_mass[channel],
                &forgetting.mark_prior_category_mass[channel],
                &forgetting.mark_category_sensitivity[channel],
            );
            mark_age(
                &[self.mark_tail_success_mass[channel], self.mark_tail_failure_mass[channel]],
                &[
                    forgetting.mark_prior_tail_success_mass[channel],
                    forgetting.mark_prior_tail_failure_mass[channel],
                ],
                &[
                    forgetting.mark_tail_success_sensitivity[channel],
                    forgetting.mark_tail_failure_sensitivity[channel],
                ],
            );
        }
        if age > 0.0 && age.is_finite() && forgetting.rate_information > 0.0 {
            let bound = age.recip();
            let upper = if data_dominates { bound } else { 0.0 };
            let change = (score / forgetting.rate_information).clamp(-bound, upper);
            if change.is_finite() {
                forgetting.rate = (kappa + change).max(0.0);
            }
        }
        self.accepted_exposure += dt;
        self.deferred_decay = 0.0;
        if !self.accepted_exposure.is_finite()
            || !forgetting.rate.is_finite()
            || forgetting.parameter_sensitivity.iter().flatten()
                .chain(forgetting.information_sensitivity.iter().flatten())
                .any(|value| !value.is_finite())
        {
            return Err("online estimator: nonfinite forgetting update".into());
        }
        self.forgetting = forgetting;
        self.updates = self.updates.saturating_add(1);
        // The accepted candidate becomes the law; its storage is reused.
        std::mem::swap(parameters, candidate);
        Ok(true)
    }
}

/// Copy the mark law `source` into the storage of `target`.
fn copy_marks(target: &mut MarkLaw, source: &MarkLaw) {
    let MarkLaw { bins, tail_start, tail_probability, tail_success, tail_offset, fit_events, fit_tail_events } = source;
    target.fit_events = *fit_events;
    target.fit_tail_events = *fit_tail_events;
    target.bins.clone_from(bins);
    target.tail_start = *tail_start;
    target.tail_probability = *tail_probability;
    target.tail_success = *tail_success;
    target.tail_offset = *tail_offset;
}

/// Copy the law `source` into the storage of `target`.
fn copy_law(target: &mut Parameters, source: &Parameters) {
    let Parameters { beta, excitation, channels, packet_sizes, shared_direction } = source;
    target.shared_direction = *shared_direction;
    target.packet_sizes.clone_from(packet_sizes);
    target.beta.clone_from(beta);
    target.excitation.clone_from(excitation);
    if target.channels.len() != channels.len() {
        target.channels.clone_from(channels);
        return;
    }
    for (target, channel) in target.channels.iter_mut().zip(channels) {
        let Channel { kind, cap, weights, mark_scale, marks } = channel;
        target.kind = *kind;
        target.cap = *cap;
        target.weights.clone_from(weights);
        target.mark_scale = *mark_scale;
        copy_marks(&mut target.marks, marks);
    }
}

/// Copy the memory `source` into the storage of `target`.
fn copy_memory(target: &mut Memory, source: &Memory) {
    let Memory { time, h, basis } = source;
    let MemoryBasis { beta, channels } = basis;
    target.time = *time;
    target.h.clone_from(h);
    target.basis.beta.clone_from(beta);
    target.basis.channels.clone_from(channels);
}

/// The conditional class law of the aggregate trades of one channel given
/// the visible state (final design §5: one event-conditional law p(m|i,X)),
/// over the classes of the response (`joint::response::ClassKey`):
///
/// ```text
///   p_j(z) = w_j exp(θ_jᵀ z) / Σ_{l: w_l > 0} w_l exp(θ_lᵀ z),   w_j > 0,
///   p_j(z) = 0,                                                 w_j = 0,
/// ```
///
/// with z the baseline covariates of the installed market law
/// (`control::market::MarketState::features`), w_j the discounted weight of
/// class j's trades (the existing probability mass of the class, design
/// §5: reuse the real mass first) and θ_j its tilt. A class never observed
/// has no support and no mass. With θ = 0 the law is the class frequency;
/// θ learns how the visible state moves the mass between the observed
/// classes.
///
/// θ is learned by the online natural gradient of `ProjectedNaturalGradient`
/// on the categorical log-likelihood, at the state before each trade:
///
/// ```text
///   g  = (e_y − p) ⊗ z,                  J = (diag p − p pᵀ) ⊗ z zᵀ,
///   I' = ρ I + (1 − ρ) I₀ + J,           θ' = θ + I'⁻¹ g,
/// ```
///
/// ρ = exp(−κ Δt) with κ the forgetting rate of the public Hawkes estimator
/// over the receipt time since the last step, I₀ the identity. J is stacked
/// on the triangular factor as the rows √p_j (e_j − p) ⊗ z, one per
/// supported class. θ is unconstrained (no projection is active); a class
/// without support has zero score and zero information, so its tilt moves
/// only once it is observed. A trade of a class without prior weight is
/// not scored and takes no step: its own weight then founds the class.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalClassLaw {
    /// Dimension d of z and number of class categories K; θ is K × d, row
    /// major by category.
    pub features: usize,
    pub categories: usize,
    pub coefficients: Vec<f64>,
    /// Upper triangular R with RᵀR the discounted information, (K·d)².
    pub information_factor: Vec<f64>,
    /// The discount ρ accumulated since the factor was last stepped.
    pub pending_discount: f64,
}

impl ConditionalClassLaw {
    pub fn new(categories: usize, features: usize) -> Result<Self> {
        let n = categories.checked_mul(features).filter(|n| *n > 0)
            .ok_or("conditional class law: invalid dimensions")?;
        let mut information_factor = vec![0.0; n.checked_mul(n).ok_or("conditional class law: dimension overflow")?];
        for i in 0..n {
            information_factor[i * n + i] = 1.0;
        }
        Ok(Self { features, categories, coefficients: vec![0.0; n], information_factor, pending_discount: 1.0 })
    }

    pub fn valid(&self) -> bool {
        let n = self.categories * self.features;
        n > 0 && self.coefficients.len() == n
            && n.checked_mul(n) == Some(self.information_factor.len())
            && self.coefficients.iter().chain(&self.information_factor).all(|value| value.is_finite())
            && (0..n).all(|i| self.information_factor[i * n + i] > 0.0
                && self.information_factor[i * n..i * n + i].iter().all(|value| *value == 0.0))
            && self.pending_discount.is_finite() && (0.0..=1.0).contains(&self.pending_discount)
    }

    /// Discount the information by `rho` (applied at the next step).
    pub fn discount(&mut self, rho: f64) {
        if rho.is_finite() && (0.0..1.0).contains(&rho) {
            self.pending_discount *= rho;
        }
    }

    /// θ_j of category j.
    pub fn tilt(&self, category: usize) -> &[f64] {
        &self.coefficients[category * self.features..(category + 1) * self.features]
    }

    /// One trade of category `observed` at covariates `z`, `weights` the
    /// class weights before it, by category. Returns ln p_observed(z) of the
    /// law before the step; None when the class had no weight (no forecast,
    /// no step).
    pub fn observe(&mut self, weights: &[f64], z: &[f64], observed: usize) -> Result<Option<f64>> {
        let (k, d) = (self.categories, self.features);
        if weights.len() != k || z.len() != d || observed >= k || !self.valid()
            || weights.iter().chain(z).any(|value| !value.is_finite()) || weights.iter().any(|w| *w < 0.0)
        {
            return Err("conditional class law: invalid observation".into());
        }
        if !(weights[observed] > 0.0) {
            return Ok(None);
        }
        let linear: Vec<f64> = (0..k).map(|j| self.tilt(j).iter().zip(z).map(|(a, b)| a * b).sum()).collect();
        let mut p = Vec::with_capacity(k);
        tilted_probabilities(weights, &linear, &mut p).ok_or("conditional class law: no supported class")?;
        let log_probability = p[observed].ln();
        let n = k * d;
        let mut row = Vec::with_capacity(n);
        ProjectedNaturalGradient::discount_information(&mut self.information_factor, n, self.pending_discount, &mut row);
        self.pending_discount = 1.0;
        for j in (0..k).filter(|j| p[*j] > 0.0) {
            let root = p[j].sqrt();
            row.clear();
            row.extend((0..n).map(|index| {
                let (category, feature) = (index / d, index % d);
                root * (f64::from(u8::from(category == j)) - p[category]) * z[feature]
            }));
            ProjectedNaturalGradient::rank_one(&mut self.information_factor, &mut row);
        }
        let mut step: Vec<f64> = (0..n).map(|index| {
            let (category, feature) = (index / d, index % d);
            (f64::from(u8::from(category == observed)) - p[category]) * z[feature]
        }).collect();
        ProjectedNaturalGradient::solve(&self.information_factor, &mut step)?;
        for (coefficient, delta) in self.coefficients.iter_mut().zip(&step) {
            *coefficient += delta;
        }
        if !self.valid() || !log_probability.is_finite() {
            return Err("conditional class law: nonfinite step".into());
        }
        Ok(Some(log_probability))
    }
}

/// p_j ∝ w_j exp(η_j) over the j with w_j > 0, 0 elsewhere, into `out`;
/// None when no weight is positive or a value is not finite. Computed from
/// the largest ln w_j + η_j so no term overflows.
pub fn tilted_probabilities(weights: &[f64], linear: &[f64], out: &mut Vec<f64>) -> Option<()> {
    if weights.len() != linear.len() {
        return None;
    }
    let exponent = |j: usize| (weights[j] > 0.0).then(|| weights[j].ln() + linear[j]);
    let top = (0..weights.len()).filter_map(exponent).fold(f64::NEG_INFINITY, f64::max);
    if !top.is_finite() {
        return None;
    }
    out.clear();
    out.extend((0..weights.len()).map(|j| exponent(j).map_or(0.0, |value| (value - top).exp())));
    let total: f64 = out.iter().sum();
    if !(total.is_finite() && total >= 1.0) {
        return None;
    }
    out.iter_mut().for_each(|value| *value /= total);
    Some(())
}


#[derive(Debug, Default)]
struct StepWorkspace {
    candidate: Option<Parameters>,
    proposed: Option<Parameters>,
    stability: StabilityWorkspace,
    integrals: Vec<f64>,
    decay: Vec<f64>,
    endpoint: Vec<(f64, f64)>,
    rate_gradient: Vec<f64>,
    gradient: Vec<f64>,
    fisher_row: Vec<f64>,
    gradient_tangent: Vec<f64>,
    fisher_tangent: Vec<f64>,
    excess: Vec<f64>,
    row: Vec<f64>,
    correction: Vec<f64>,
    tangents: Vec<Vec<f64>>,
    clamped: Vec<Vec<bool>>,
    proposal: Vec<f64>,
    projected: Vec<f64>,
    information: Vec<f64>,
    factor: Vec<f64>,
    free: Vec<usize>,
    offset: Vec<f64>,
}

/// Storage the learning intervals of one filter reuse. It holds no
/// statistics: a copy of the filter starts with it empty.
#[derive(Debug, Default)]
struct LearningWorkspace {
    staged: Option<ProjectedNaturalGradient>,
    interval: Option<LearningInterval>,
    step: StepWorkspace,
}

impl Clone for LearningWorkspace {
    fn clone(&self) -> Self {
        Self::default()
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
    /// Events with no positive finite intensity or no supported mark mass:
    /// counted, not scored.
    pub unsupported_events: u64,
    /// Clock regressions that interrupted the covered segment.
    pub reordered: u64,
    /// Live Hawkes state required to continue the covered interval after restart.
    #[serde(deserialize_with = "Option::deserialize")]
    pub memory: Option<Memory>,
    /// Baseline features in force, including the intercept.
    pub features: Vec<f64>,
    /// Endpoint intensities frozen before any same-time mark.
    pub left_rates: Vec<f64>,
    /// Events at the initial boundary seed memory without contributing a score.
    pub at_initial_boundary: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub estimator: Option<ProjectedNaturalGradient>,
    /// Log multiplicity correction for unordered marks sharing one observed
    /// endpoint. The correction is accumulated incrementally so separately
    /// delivered records at the same endpoint have the same batch law.
    pub unordered_batch_log_factorial: f64,
    /// Sum of log(K!) and of K-1 over scored packets, including ties
    /// arriving in later records. Shared by the constant-rate comparator.
    pub directions: super::hawkes::packet::DirectionScore,
    pub packet_log_factorial: f64,
    pub packet_log_normalizer: f64,
    pub extra_packet_marks: u64,
    /// Σ K(K−1), including the open prefix, for correlated direction variance.
    pub ordered_packet_pairs: u64,
    /// Completed intervals scored but left out of the recursive fit.
    pub declined_updates: u64,
    pub current_packet_size: u64,
    /// Endpoint and per-channel mark multiplicities for the open batch.
    #[serde(deserialize_with = "Option::deserialize")]
    pub batch_time: Option<f64>,
    pub batch_marks: Vec<Vec<(i64, u64)>>,
}
impl OnlineStats {
    /// Log-likelihood of the covered marked stream under the law.
    pub fn log_likelihood(&self) -> f64 {
        self.channels
            .iter()
            .map(|c| c.log_intensity + c.log_mark_probability - c.compensator)
            .sum::<f64>()
            + self.directions.log + self.packet_log_factorial - self.packet_log_normalizer - self.unordered_batch_log_factorial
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
    #[serde(skip)]
    workspace: LearningWorkspace,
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
                unsupported_events: 0,
                reordered: 0,
                memory: None,
                features: Vec::new(),
                left_rates: Vec::new(),
                at_initial_boundary: false,
                estimator: None,
                unordered_batch_log_factorial: 0.0,
                directions: super::hawkes::packet::DirectionScore::new(parameters),
                packet_log_factorial: 0.,
                packet_log_normalizer: 0.,
                extra_packet_marks: 0,
                ordered_packet_pairs: 0,
                declined_updates: 0,
                current_packet_size: 0,
                batch_time: None,
                batch_marks: Vec::new(),
            },
            pending_learning: None,
            baseline: BaselineCache::default(),
            workspace: LearningWorkspace::default(),
        })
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
            || !stats.unordered_batch_log_factorial.is_finite()
            || stats.unordered_batch_log_factorial < 0.0
            || !stats.directions.log.is_finite() || stats.directions.rho != law.shared_direction
            || stats.directions.reference(&vec![1.; law.channels.len()]).is_err()
            || !stats.packet_log_normalizer.is_finite()
            || !stats.packet_log_factorial.is_finite() || stats.packet_log_factorial < 0.
            || stats.batch_marks.iter().flatten().try_fold(0u64, |n, (_,c)| n.checked_add(*c)) != Some(stats.current_packet_size)
            || stats.extra_packet_marks > stats.channels.iter().fold(0u64, |n,c| n.saturating_add(c.events))
            || !stats.ordered_packet_pairs.is_multiple_of(2)
            || stats.ordered_packet_pairs / 2 < stats.extra_packet_marks
            || stats.ordered_packet_pairs as u128 > (stats.extra_packet_marks as u128) * (stats.extra_packet_marks as u128 + 1)
            || stats.batch_time.is_some_and(|time| !time.is_finite() || Some(time) != stats.time)
            || stats.batch_time.is_some() != (stats.current_packet_size > 0)
            || stats.extra_packet_marks < stats.current_packet_size.saturating_sub(1)
            || stats.batch_marks.len() > stats.channels.len()
            || (stats.batch_time.is_none() && stats.batch_marks.iter().any(|v| !v.is_empty()))
            || (stats.batch_time.is_some() && stats.batch_marks.len() != stats.channels.len())
            || stats.batch_marks.iter().flatten().any(|(quantity, count)| {
                *quantity <= 0 || *count == 0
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
            .is_some_and(|estimator| !estimator.valid_for(law)
                || estimator.accepted_exposure > stats.exposure_seconds
                || estimator.deferred_decay > stats.exposure_seconds
                || law.validate_online(&estimator.stability_weights, &mut StabilityWorkspace::default()).is_err())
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
                || group.mark_counts.iter().zip(&law.channels).enumerate().any(|(i, (counts, channel))| {
                    counts.len() != channel.marks.bins.len() + 1
                        || counts.iter().try_fold(0u64, |n, &c| n.checked_add(c)) != Some(group.counts[i])
                        || (counts.last() == Some(&0) && group.tail_excess[i] != 0)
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
    /// Start the online estimator at `parameters`, which must be a law the
    /// batch fit formed (or its Poisson reduction), never one the online
    /// estimator wrote back: its prior holds the law's own evidence as
    /// undiscounted masses (`ProjectedNaturalGradient::new`), so a learned
    /// law's discounted data would become a prior that is never forgotten.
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
        let exposure = estimator.accepted_exposure;
        (exposure.is_finite() && exposure > 0.0).then_some(exposure)
    }
    /// Apply the completed interval to the estimator and `parameters`. The
    /// step runs on a staged copy of the estimator in reused storage; a
    /// declined proposal consumes its scored interval once. Invalid inputs
    /// leave the interval pending and return an error.
    pub fn finish_learning_interval(&mut self, parameters: &mut Parameters) -> Result<()> {
        if let Some(group) = &self.pending_learning {
            let estimator = self.stats.estimator.as_ref().ok_or("missing online estimator")?;
            let mut staged = match self.workspace.staged.take() {
                Some(mut staged) => {
                    staged.assign(estimator);
                    staged
                }
                None => estimator.clone(),
            };
            let dt = group.end - group.start_memory.time;
            let stepped = staged.step(
                parameters,
                &group.start_memory,
                &group.features,
                dt,
                &group.counts,
                &group.mark_counts,
                &group.tail_excess,
                &mut self.workspace.step,
            );
            match stepped {
                Ok(true) => self.workspace.staged = self.stats.estimator.replace(staged),
                Ok(false) => {
                    let retained = self.stats.estimator.as_mut().ok_or("missing estimator")?;
                    retained.observed_sizes.clone_from(&staged.observed_sizes);
                    retained.deferred_decay = staged.deferred_decay;
                    retained.forgetting.forward_log_likelihood = staged.forgetting.forward_log_likelihood;
                    retained.forgetting.forward_rate_score = staged.forgetting.forward_rate_score;
                    retained.forgetting.rate_information = staged.forgetting.rate_information;
                    self.workspace.staged = Some(staged);
                    self.stats.declined_updates = self.stats.declined_updates.saturating_add(1);
                }
                Err(reason) => {
                    self.workspace.staged = Some(staged);
                    return Err(reason);
                }
            }
            self.workspace.interval = self.pending_learning.take();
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
                .any(|&(i, lots)| lots <= 0 || parameters.channels.get(i).is_none_or(|channel|
                    !channel.marks.log_probability(&Mark { quantity: lots, offset: 0 }).is_finite()))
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
            let channels = parameters.channels.len();
            self.pending_learning = Some(match self.workspace.interval.take() {
                Some(mut group) => {
                    group.end = time;
                    copy_memory(&mut group.start_memory, memory);
                    group.features.clone_from(&self.stats.features);
                    group.counts.clear();
                    group.counts.resize(channels, 0);
                    group.mark_counts.resize_with(channels, Vec::new);
                    for (counts, channel) in group.mark_counts.iter_mut().zip(&parameters.channels) {
                        counts.clear();
                        counts.resize(channel.marks.bins.len() + 1, 0);
                    }
                    group.tail_excess.clear();
                    group.tail_excess.resize(channels, 0);
                    group
                }
                None => LearningInterval {
                    end: time,
                    start_memory: memory.clone(),
                    features: self.stats.features.clone(),
                    counts: vec![0; channels],
                    mark_counts: parameters.channels.iter()
                        .map(|channel| vec![0; channel.marks.bins.len() + 1])
                        .collect(),
                    tail_excess: vec![0; channels],
                },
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
        // Normal stream breaks finish the preceding interval first.
        // An externally interrupted, unfinished packet cannot cross a gap.
        if let Some(group) = self.pending_learning.take() {
            self.workspace.interval = Some(group);
            self.stats.declined_updates = self.stats.declined_updates.saturating_add(1);
        }
        self.stats.memory = None;
        self.stats.at_initial_boundary = false;
        self.stats.features.clear();
        self.stats.left_rates.clear();
        self.stats.current_packet_size = 0;
        self.stats.batch_time = None;
        for marks in &mut self.stats.batch_marks { marks.clear(); }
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
            self.stats.left_rates.clone_from(&compensators);
            memory.compensate_and_advance(parameters, time, &mut compensators)?;
            for (rate, row) in self.stats.left_rates.iter_mut().zip(&parameters.excitation) {
                *rate = memory.integrate_excitation(row, |_| 1., *rate);
            }
            for (channel, increment) in self.stats.channels.iter_mut().zip(compensators) {
                channel.compensator += increment;
            }
            self.stats.exposure_seconds += elapsed;
            self.stats.at_initial_boundary = false;
            self.stats.time = Some(time);
            self.stats.current_packet_size = 0;
            self.stats.batch_time = None;
            for marks in &mut self.stats.batch_marks { marks.clear(); }
        }
        if !events.is_empty() {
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
                            self.stats.current_packet_size = self.stats.current_packet_size.checked_add(1)
                                .ok_or("packet size overflow")?;
                            if self.stats.current_packet_size > 1 {
                                let total = self.stats.left_rates.iter().sum::<f64>();
                                if !total.is_finite() || total <= 0. { return Err("invalid packet intensity".into()); }
                                self.stats.directions.extend(self.stats.current_packet_size, *channel,
                                    &self.stats.batch_marks, &self.stats.left_rates, total)?;
                                self.stats.packet_log_normalizer += total.ln();
                                self.stats.packet_log_factorial += (self.stats.current_packet_size as f64).ln();
                                self.stats.extra_packet_marks = self.stats.extra_packet_marks.checked_add(1)
                                    .ok_or("packet multiplicity overflow")?;
                            }
                            // Extending K−1 to K adds two ordered pairs per earlier mark.
                            let added = (self.stats.current_packet_size - 1).checked_mul(2)
                                .ok_or("packet pair count overflow")?;
                            self.stats.ordered_packet_pairs = self.stats.ordered_packet_pairs.checked_add(added)
                                .ok_or("packet pair count overflow")?;
                            self.stats.channels[*channel].events = self.stats.channels[*channel].events.checked_add(1)
                                .ok_or("channel event count overflow")?;
                            self.stats.channels[*channel].log_intensity += rate.ln();
                            self.stats.channels[*channel].log_mark_probability += mark_log_probability;
                            if self.stats.batch_time != Some(time) {
                                self.stats.batch_time = Some(time);
                                self.stats.batch_marks.resize_with(self.stats.channels.len(), Vec::new);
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
    fn information_distance_is_zero_at_the_estimate_and_grows_with_departure() {
        let law = Parameters {
            shared_direction: 0.,
            packet_sizes: vec![(1, 1)],
            beta: vec![1.0],
            excitation: vec![vec![vec![0.2]]],
            channels: vec![Channel {
                kind: EventKind::ConsumeAsk,
                cap: 2.0,
                weights: vec![0.0, 0.0],
                mark_scale: 1.0,
                marks: MarkLaw {
                    bins: vec![crate::joint::hawkes::MarkBin { lower: 1, upper: 1, offset: 0, probability: 0.6 }],
                    tail_start: 2,
                    tail_probability: 0.4,
                    tail_success: 0.5,
                    tail_offset: 0, fit_events: 2.0, fit_tail_events: 1.0,
                },
            }],
        };
        let estimator = ProjectedNaturalGradient::new(&law);
        let (distance, degrees) = estimator.information_distance(&law, &law).unwrap();
        // Two baseline weights and one excitation, one free mark category and the tail.
        assert_eq!((distance, degrees), (0.0, 5));
        let mut moved = law.clone();
        moved.channels[0].weights[0] = 0.5;
        // The fresh estimator's metric is the identity prior: 0.5².
        let (distance, _) = estimator.information_distance(&law, &moved).unwrap();
        assert!((distance - 0.25).abs() < 1e-12);
        moved.channels[0].marks.bins[0].probability = 0.0;
        moved.channels[0].marks.tail_probability = 1.0;
        let (further, _) = estimator.information_distance(&law, &moved).unwrap();
        assert!(further > distance);
        let mut unsupported = law.clone();
        unsupported.channels[0].marks.bins[0].probability = 0.0;
        unsupported.channels[0].marks.tail_probability = 1.0;
        let (infinite, _) = estimator.information_distance(&unsupported, &law).unwrap();
        assert!(infinite.is_infinite());
    }

    #[test]
    fn packet_score_and_forgetting_tangent_match_independent_event_density() {
        // LOCAL_KERNEL §7.1. The counting-box derivative is zero at T=1,
        // whereas the arrival-time derivative is 2/e - 1. Conditional on
        // K, repeated identical marks still contribute just one arrival.
        for (a, k) in [(0., 1usize), (0.2, 0), (0.2, 1), (0.2, 2)] {
            let mut law = Parameters {
                shared_direction: 0.,
                packet_sizes: vec![(1, 1)],
                beta: vec![1.0],
                excitation: vec![vec![vec![a]]],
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
                        fit_events: 2.0,
                        fit_tail_events: 1.0,
                    },
                }],
            };
            let mut f = OnlineFilter::new(&law, "test").unwrap();
            f.enable_learning(&law);
            f.observe(&law, 0., &[], Some(&[]), 1).unwrap();
            f.stats.memory.as_mut().unwrap().h[0][0] = 1.;
            // Unit perturbation of the excitation coefficient along κ.
            f.stats.estimator.as_mut().unwrap().forgetting.parameter_sensitivity[0][1] = 1.;
            let events = vec![(0, 2); k];
            f.collect_learning_events(&mut law, 1., &events).unwrap();
            f.observe(&law, 1., &events, None, 2).unwrap();
            f.finish_learning_interval(&mut law).unwrap();
            let d = (-1_f64).exp();
            let density = |x: f64| {
                let jump = if k == 0 { 0. } else { (1. + x*d).ln() };
                jump - 1. - x*(1.-d) + k as f64 * 0.5_f64.ln()
            };
            let h = 1e-6;
            let derivative = (density(a+h)-density(a-h))/(2.*h);
            let fit = &f.stats.estimator.as_ref().unwrap().forgetting;
            assert!((f.stats.log_likelihood()-density(a)).abs() < 1e-12);
            assert!((fit.forward_log_likelihood-density(a)).abs() < 1e-12);
            assert!((fit.forward_rate_score-derivative).abs() < 1e-8);
            if a == 0. { assert!((derivative - (2.*d-1.)).abs() < 1e-8); }
        }
    }

    #[test]
    fn tied_direction_score_differentiates_the_mixture_before_the_joint_jump() {
        for second in [0, 1] {
            let mut law = crate::control::condition::tests::law(0.2);
            law.channels[0].weights = vec![0.];
            law.channels.push(law.channels[0].clone());
            law.channels[1].kind = EventKind::ConsumeAsk;
            law.excitation = vec![vec![vec![0.2],vec![0.]],vec![vec![0.],vec![0.]]];
            law.packet_sizes = vec![(2,1)];
            law.shared_direction = 0.6;
            let mut f = OnlineFilter::new(&law, "test").unwrap();
            f.enable_learning(&law);
            f.observe(&law, 0., &[], Some(&[]), 1).unwrap();
            f.stats.memory.as_mut().unwrap().h[0][0] = 1.;
            f.stats.estimator.as_mut().unwrap().forgetting.parameter_sensitivity[0][1] = 1.;
            for (i, channel) in [0,second].into_iter().enumerate() {
                let events = [(channel,1)];
                f.collect_learning_events(&mut law, 1., &events).unwrap();
                f.observe(&law, 1., &events, None, 2+i as u64).unwrap();
            }
            f.finish_learning_interval(&mut law).unwrap();
            let density = |a:f64| {
                let d = (-2_f64).exp();
                let r = 0.5 + a*d;
                let p = r/(r+0.5);
                let prob = if second==0 {0.6*p + 0.4*p*p} else {0.8*p*(1.-p)};
                ((r+0.5)*prob*0.3*0.3).ln() - 1. - a*(1.-d)/2.
            };
            let derivative = (density(0.200001)-density(0.199999))/2e-6;
            assert!((f.stats.log_likelihood()-density(0.2)).abs()<1e-12);
            let fit = &f.stats.estimator.as_ref().unwrap().forgetting;
            assert!((fit.forward_rate_score-derivative).abs()<1e-8);
        }
    }

    #[test]
    fn online_scoring_retains_left_limit_intensity_across_tied_arrivals() {
        let law = Parameters {
            shared_direction: 0.,
            packet_sizes: vec![(1, 1)],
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
                    fit_events: 2.0,
                    fit_tail_events: 1.0,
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
