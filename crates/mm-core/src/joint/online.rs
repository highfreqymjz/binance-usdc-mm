//! Online likelihood statistics and projected Hawkes parameter estimation.
//!
//! For a law with a declared exponential decay basis the memory h is a
//! finite state, so the point-process likelihood of the stream accumulates
//! exactly as it arrives: each event adds the log of its channel's
//! intensity, each covered interval adds each channel's compensator
//! ∫λ dt. The projected estimator updates baseline and excitation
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

pub const ONLINE_STATS_VERSION: u32 = 17;

/// Time-discounted information and the forgetting rate κ (1/s) learned from
/// the frozen forward likelihood.
///
/// Per target e with parameters θ (baseline weights, then excitation) and a
/// covered interval with integrated intensity μ and packet log density L:
///
/// ```text
///   ρ  = exp(−κ Δt)
///   I' = ρ I + (1 − ρ) I₀ + J,         J = f fᵀ, f = ∇(L − μ), I₀ = identity
///   D' = ρ D − Δt ρ (I − I₀) + dJ[v],  D = ∂I/∂κ, dJ[v] = (∂f v) fᵀ + f (∂f v)ᵀ
///   A  = I'⁻¹ g,                        g = f
///   dA = I'⁻¹ (dg − D' A),              dg = ∇f v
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
/// Category and tail counts use m′=ρm+n, ∂m′/∂κ=ρ(∂m/∂κ−Δt m).
///
/// The forward score s_t = ∂ℓ_t(θ_t, m_t)/∂κ of the next interval's arrival
/// and mark log-likelihood under the parameters frozen before it is the
/// κ-gradient. The squared forward score accumulates with the same
/// discount, H' = ρ H + s_t². Its reciprocal scales the bounded step.
///
/// ```text
///   τ = max(information age, covered book exposure, Δt)
///   κ' = max(0, κ + clamp(s_t / H', −Δt/τ², Δt/τ²))
/// ```
///
/// The trust region limits the change of log survival over one horizon
/// in proportion to elapsed time, independently of receipt frequency.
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
    /// ∂m/∂κ for the corresponding masses.
    pub mark_category_sensitivity: Vec<Vec<f64>>,
    /// Frozen packet log density up to κ-independent constants, including
    /// conditional marks and the integrated compensator, and Σ_t s_t.
    pub forward_log_likelihood: f64,
    pub forward_rate_score: f64,
}

impl Forgetting {
    /// κ and all sensitivities start at zero at the training cut.
    fn fresh(estimator: &ProjectedNaturalGradient) -> Self {
        let zeros = |values: &[f64]| vec![0.0; values.len()];
        Self {
            rate: 0.0,
            rate_information: 0.0,
            information_sensitivity: estimator.information_factors.iter().map(|r| zeros(r)).collect(),
            information_age: vec![0.0; estimator.information_factors.len()],
            parameter_sensitivity: estimator.information_factors.iter()
                .map(|r| vec![0.0; (r.len() as f64).sqrt() as usize]).collect(),
            mark_category_sensitivity: estimator.mark_category_mass.iter().map(|mass| zeros(mass)).collect(),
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
            mark_category_sensitivity,
            forward_log_likelihood,
            forward_rate_score,
        } = source;
        self.rate = *rate;
        self.rate_information = *rate_information;
        self.information_sensitivity.clone_from(information_sensitivity);
        self.information_age.clone_from(information_age);
        self.parameter_sensitivity.clone_from(parameter_sensitivity);
        self.mark_category_sensitivity.clone_from(mark_category_sensitivity);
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
            && self.mark_category_sensitivity.len() == channels
            && (0..channels).all(|channel| {
                let mass = &estimator.mark_category_mass[channel];
                self.mark_category_sensitivity[channel].len()==mass.len()
                    && finite(&self.mark_category_sensitivity[channel])
            })
    }

    /// The initial training observations age exactly like subsequent ones.
    fn discount(mass:&mut f64,sensitivity:&mut f64,observed:f64,rho:f64,dt:f64){
        *sensitivity=rho*(*sensitivity-dt* *mass);
        *mass=rho* *mass+observed;
    }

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
    /// Fixed for the life of this estimator, within one session.
    stability_weights: Vec<f64>,
    /// Per target, upper triangular R with RᵀR = I_t, the time-discounted
    /// information of `Forgetting`. With κ = 0 this is the initial metric
    /// plus all accumulated batch Fisher information.
    pub information_factors: Vec<Vec<f64>>,
    /// Discounted observed masses for the mark categories, including the
    /// open class as the final category for each channel.
    pub mark_category_mass: Vec<Vec<f64>>,
    // Per-channel integrated hazard and elapsed seconds since the last mark.
    // A common survival factor cancels exactly from conditional probabilities.
    mark_clocks: Vec<[f64; 2]>,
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
    /// Initial mark counts are the training observations. The
    /// fit reads the window up to its cut, and its estimator starts on a
    /// filter built at that cut (`OnlineFilter::from_observed_state` with
    /// the cut memory). Adoption interrupts the filter before live scoring.
    fn new(parameters: &Parameters, stability_weights: Vec<f64>) -> Self {
        let information_factors = Self::dimensions(parameters)
            .map(|n| {
                let mut factor = vec![0.0; n * n];
                for i in 0..n {
                    factor[i * n + i] = 1.0;
                }
                factor
            })
            .collect();
        let channels = parameters.channels.len();
        let mut mark_category_mass = Vec::with_capacity(channels);
        for channel in &parameters.channels {
            let marks = &channel.marks;
            mark_category_mass.push(marks.bins.iter().map(|bin| marks.fit_events * bin.probability)
                .chain(std::iter::once(marks.fit_events * marks.tail_probability)).collect());
        }
        let mut estimator = Self {
            updates: 0,
            accepted_exposure: 0.0,
            deferred_decay: 0.0,
            observed_sizes: parameters.packet_sizes.clone(),
            stability_weights,
            information_factors,
            mark_category_mass,
            mark_clocks: vec![[0.; 2]; channels],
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
            && parameters.excitation.len() == parameters.channels.len()
            && parameters.excitation.iter().all(|row| row.len() == parameters.channels.len()
                && row.iter().all(|basis| basis.len() == parameters.beta.len()))
            && self.information_factors.len() == parameters.channels.len()
            && self.mark_clocks.len() == parameters.channels.len()
            && self.mark_clocks.iter().flatten().all(|x| x.is_finite() && *x >= 0.)
            && self.mark_category_mass.len() == parameters.channels.len()
            && self.mark_category_mass.iter().zip(&parameters.channels).all(|(mass, channel)| {
                mass.len() == channel.marks.bins.len() + 1
                    && mass.iter().all(|value| value.is_finite() && *value >= 0.0)
                    && {
                        let total = mass.iter().sum::<f64>();
                        total.is_finite() && total > 0.0
                    }
            })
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
    /// multinomial Fisher form M Σ (p − p₀)²/p over empirical lots.
    /// Coarse classes are functions of those lots and are not charged twice.
    pub fn information_distance(
        &self,
        estimate: &Parameters,
        published: &Parameters,
    ) -> Result<(f64, usize)> {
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
        if estimate
            .packet_sizes
            .iter()
            .map(|x| x.0)
            .ne(published.packet_sizes.iter().map(|x| x.0))
        {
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
                || estimate.excitation[target]
                    .iter()
                    .zip(&published.excitation[target])
                    .any(|(a, b)| a.len() != b.len())
            {
                return Err("information distance between laws of different structure".into());
            }
            let difference: Vec<f64> = channel
                .weights
                .iter()
                .chain(estimate.excitation[target].iter().flatten())
                .zip(
                    base.weights
                        .iter()
                        .chain(published.excitation[target].iter().flatten()),
                )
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
        for (channel, base) in estimate.channels.iter().zip(&published.channels) {
            let (m, r) = (&channel.marks, &base.marks);
            if !m.same_support(r) {
                return Err("changed mark partition".into());
            }
            if r.quantities
                .iter()
                .any(|(q, p)| *p > 0. && !m.quantities.contains_key(q))
            {
                return Ok((f64::INFINITY, degrees));
            }
            for (q, &p) in &m.quantities {
                let previous = r.quantities.get(q).copied().unwrap_or(0.);
                if p > 0. {
                    statistic += m.fit_events * (p - previous).powi(2) / p;
                } else if previous > 0. {
                    return Ok((f64::INFINITY, degrees));
                }
            }
            degrees += m.quantities.len().saturating_sub(1);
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
            mark_clocks,
            forgetting,
        } = source;
        self.updates = *updates;
        self.accepted_exposure = *accepted_exposure;
        self.deferred_decay = *deferred_decay;
        self.observed_sizes.clone_from(observed_sizes);
        self.stability_weights.clone_from(stability_weights);
        self.information_factors.clone_from(information_factors);
        self.mark_clocks.clone_from(mark_clocks);
        self.mark_category_mass.clone_from(mark_category_mass);
        self.forgetting.assign(forgetting);
    }
    /// RᵀR − I₀, dense row major.
    fn excess_information(r: &[f64], n: usize, excess: &mut Vec<f64>) {
        // Accumulate only the upper triangle in contiguous row slices.
        // Keep the original increasing-k order for every dot product.
        excess.clear();
        excess.resize(n * n, 0.);
        for i in 0..n {
            let upper = &mut excess[i * n + i..(i + 1) * n];
            for k in 0..=i {
                let row = &r[k * n + i..(k + 1) * n];
                for (sum, &x) in upper.iter_mut().zip(row) {
                    *sum += row[0] * x;
                }
            }
            excess[i * n + i] -= 1.;
            for j in i + 1..n {
                excess[j * n + i] = excess[i * n + j];
            }
        }
    }
    /// RᵀR becomes ρ RᵀR + (1 − ρ) I₀, I₀ the identity, by scaling R and
    /// stacking the prior rows.
    fn discount_information(r: &mut [f64], n: usize, rho: f64, row: &mut Vec<f64>) {
        if rho < 1.0 {
            let scale = rho.sqrt();
            r.iter_mut().for_each(|value| *value *= scale);
            let prior = (1.0 - rho).sqrt();
            row.resize(n, 0.);
            for i in 0..n {
                // The stacked identity row starts at i. Earlier rotations
                // have zero input, so their scratch prefix is never read.
                row[i] = prior;
                row[i+1..].fill(0.);
                Self::rank_one_from(r, row, i);
            }
        }
    }
    /// Stack a row below R and restore the triangle by plane rotations:
    /// RᵀR gains rowᵀrow.
    pub(super) fn rank_one(r: &mut [f64], row: &mut [f64]) {
        Self::rank_one_from(r, row, 0);
    }
    fn rank_one_from(r: &mut [f64], row: &mut [f64], first: usize) {
        let n = row.len();
        for i in first..n {
            if row[i] == 0.0 {
                continue;
            }
            let pivot = r[i * n + i].hypot(row[i]);
            let cosine = r[i * n + i] / pivot;
            let sine = row[i] / pivot;
            r[i * n + i] = pivot;
            for (entry, tail) in r[i*n+i+1..(i+1)*n].iter_mut().zip(&mut row[i+1..]) {
                let old = *entry;
                *entry = cosine * old + sine * *tail;
                *tail = cosine * *tail - sine * old;
            }
        }
    }
    /// The minimizer x of (x − y)ᵀ RᵀR (x − y) over x_j ≥ 0 for
    /// j ≥ `unconstrained`, by the primal active-set method: `held` marks
    /// the coordinates at 0, whose multipliers are nonnegative at the
    /// result. Keep R in square-root form even on a constrained face.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn project(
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
        if y.iter().any(|v| !v.is_finite()) {
            return Err("online estimator: nonfinite projection input".into());
        }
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
            // The projection has zero information RHS. T⁻ᵀ0 is already
            // in offset; only the tangent requires forward substitution.
            Self::backsolve_free(factor, held, free, offset, |k| y[k])?;
            // The first bound the segment x → z meets.
            let mut step = 1.0;
            let mut blocking = None;
            for j in unconstrained..n {
                let target = y[j] + offset[j];
                if !held[j] && target < 0.0 {
                    // A strictly negative target can hit the bound even
                    // when rounding makes the blocking fraction exactly one.
                    let distance = x[j] - target;
                    let fraction = if distance.is_finite() {
                        x[j] / distance
                    } else {
                        1. / (1. - target / x[j])
                    };
                    if !fraction.is_finite() { return Err("invalid projection step".into()); }
                    if fraction < step || (fraction == step && blocking.is_none()) {
                        step = fraction;
                        blocking = Some(j);
                    }
                }
            }
            for j in 0..n {
                if !held[j] {
                    let target = y[j] + offset[j];
                    if !target.is_finite() { return Err("nonfinite projection target".into()); }
                    let delta = target - x[j];
                    let point = if blocking.is_none() || step == 1. { target }
                        else if delta.is_finite() { x[j] + step * delta }
                        else { (1. - step) * x[j] + step * target };
                    if !point.is_finite() { return Err("nonfinite projection point".into()); }
                    x[j] = if j >= unconstrained { point.max(0.) } else { point };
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
            let mut release = None;
            let mut lowest = 0.0;
            for a in (0..n).filter(|&a| held[a]) {
                let multiplier = gradient(a);
                if !multiplier.is_finite() {
                    return Err("online estimator: nonfinite projection multiplier".into());
                }
                if multiplier < lowest {
                    lowest = multiplier;
                    release = Some(a);
                }
            }
            match release {
                Some(a) if value < released_at => {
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
        // R is upper triangular. Before the first held column every
        // column is already pivoted. Every subsequent rotation mixes
        // rows whose entries in that prefix are identically zero.
        let prefix = held.iter().position(|&h| h).unwrap_or(n);
        for (i, &column) in free.iter().enumerate() {
            for k in (i+1..=column).rev() {
                let b = factor[k*n+column];
                if b == 0.0 { continue; }
                let a = factor[i*n+column];
                let norm = a.hypot(b);
                let (c, s) = (a / norm, b / norm);
                let (top, bottom) = factor.split_at_mut(k*n);
                let pivot_row = &mut top[i*n+prefix..(i+1)*n];
                for (x, y) in pivot_row.iter_mut().zip(&mut bottom[prefix..n]) {
                    let (u, v) = (*x, *y);
                    *x = c.mul_add(u, s*v);
                    *y = c.mul_add(v, -s*u);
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
        Self::backsolve_free(factor, held, free, b, z)
    }
    fn backsolve_free(
        factor: &[f64], held: &[bool], free: &[usize], b: &mut [f64],
        z: impl Fn(usize) -> f64,
    ) -> Result<()> {
        let n = held.len();
        for (i, &f) in free.iter().enumerate().rev() {
            let rhs = (0..n).filter(|&k| held[k]).map(|k| factor[i*n+k] * z(k)).sum::<f64>();
            let cross = free[i+1..].iter().map(|&k| factor[i*n+k] * b[k]).sum::<f64>();
            b[f] = (b[f] + rhs - cross) / factor[i*n+f];
            if !b[f].is_finite() { return Err("online estimator: nonfinite information solve".into()); }
        }
        Ok(())
    }
    /// Solve RᵀR x = b in place by triangular substitution.
    /// The returned squared whitened norm equals the original bᵀ(RᵀR)⁻¹b.
    #[inline]
    pub(super) fn solve(r: &[f64], b: &mut [f64]) -> Result<f64> {
        let n = b.len();
        if n.checked_mul(n) != Some(r.len()) || r.iter().any(|v| !v.is_finite())
            || (0..n).any(|i| r[i*n+i] <= 0.) {
            return Err("online estimator: invalid information factor".into());
        }
        Self::solve_validated(r, b)
    }
    fn solve_validated(r: &[f64], b: &mut [f64]) -> Result<f64> {
        let n = b.len();
        for i in 0..n {
            let cross = (0..i).map(|j| r[j * n + i] * b[j]).sum::<f64>();
            b[i] = (b[i] - cross) / r[i * n + i];
        }
        let metric = b.iter().map(|x| x*x).sum::<f64>();
        for i in (0..n).rev() {
            let cross = (i + 1..n).map(|j| r[i * n + j] * b[j]).sum::<f64>();
            b[i] = (b[i] - cross) / r[i * n + i];
        }
        if !metric.is_finite() || b.iter().any(|v| !v.is_finite()) {
            return Err("online estimator: nonfinite information solve".into());
        }
        Ok(metric)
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
        quantities: &[Vec<i64>],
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
        let exponent = -kappa * elapsed;
        let rho = exponent.exp();
        let elapsed_rho = elapsed * rho;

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
            endpoint_h,
            gradient,
            fisher_row,
            integrated_h,
            fisher_tangent,
            excess,
            row,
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
        memory.validate(candidate)?;
        candidate.check_baseline_features(features)?;
        let channels = candidate.channels.len();
        if counts.len() != channels
            || mark_counts.len() != channels
            || quantities.len() != channels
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
            score+=s;
            let clock = &mut self.mark_clocks[channel_index];
            clock[0] += kappa * elapsed;
            clock[1] += elapsed;
            if !clock.iter().all(|x| x.is_finite()) {
                return Err("invalid integrated mark decay".into());
            }
            if quantities[channel_index].is_empty() {
                if observed.iter().any(|&n| n != 0) {
                    return Err("mark histogram without observed quantities".into());
                }
                continue;
            }
            let [hazard, seconds] = std::mem::take(clock);
            let survival = (-hazard).exp();
            for (mass, (sensitivity, count)) in self.mark_category_mass[channel_index]
                .iter_mut()
                .zip(forgetting.mark_category_sensitivity[channel_index].iter_mut().zip(observed))
            {
                Forgetting::discount(mass, sensitivity, *count as f64, survival, seconds);
            }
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
            let m=&mut channel.marks;
            let prior=m.fit_events*survival;
            for v in m.quantities.values_mut(){*v*=prior;}
            for &q in &quantities[channel_index]{*m.quantities.entry(q).or_insert(0.)+=1.;}
            m.quantities.retain(|_,v|{*v/=total;*v>0.});
            m.fit_events=total;
            m.validate()?;
        }
        integrals.clear();
        decay.clear();
        for &beta in &candidate.beta {
            let (factor, area) = Memory::decay_pair(beta, dt);
            decay.push(factor);
            integrals.push(area);
        }
        // Memory and beta are fixed across all target channels and backtracks.
        // Flatten in source/basis order, preserving the per-row addition order.
        endpoint_h.clear();
        integrated_h.clear();
        for h in &memory.h {
            endpoint_h.extend(h.iter().zip(&*decay).map(|(x, d)| x * d));
            integrated_h.extend(h.iter().zip(&*integrals).map(|(x, d)| x * d));
        }
        let intensity = |row: &[Vec<f64>], h: &[f64], base: f64| {
            row.iter().flatten().zip(h).fold(base, |sum, (a, x)| sum + a * x)
        };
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
        for (i, channel) in parameters.channels.iter().enumerate() {
            let (fraction, complement) = channel.baseline_fractions(features)?;
            let b = channel.cap * fraction;
            let rate = intensity(&parameters.excitation[i], endpoint_h, b);
            let v = &forgetting.parameter_sensitivity[i];
            let slope = b * complement;
            let baseline_v = slope * features.iter().zip(v).map(|(x,y)| x*y).sum::<f64>();
            let mut tangent = baseline_v;
            for (h, weights) in endpoint_h.chunks_exact(decay.len()).zip(v[features.len()..].chunks_exact(decay.len())) {
                tangent += h.iter().zip(weights).map(|(x, w)| x * w).sum::<f64>();
            }
            if !rate.is_finite() || rate < 0. || (counts[i] > 0 && rate == 0.) {
                return Err("invalid packet endpoint intensity".into());
            }
            total += rate;
            total_v += tangent;
            endpoint.push(FrozenEndpoint {
                rate, tangent, baseline: b, slope, bend_v: baseline_v * (complement - fraction),
            });
        }
        if !total.is_finite() || (extra > 0. && total <= 0.) { return Err("invalid packet rate".into()); }
        let same = if size > 1 { counts.iter().position(|&n| n == size) } else { None };
        let (_, shared, independent) = super::hawkes::packet::mixture(candidate.shared_direction, size,
            same.map(|i| endpoint[i].rate), total);
        // d log mixture is the posterior mean of the two scores.
        // Differentiate that posterior as well for the forgetting tangent.
        let shared_v = same.map_or(0., |i| shared * independent * extra
            * (total_v / total - endpoint[i].tangent / endpoint[i].rate));
        let common = if extra > 0. { extra * independent / total } else { 0. };
        let common_v = if extra > 0. { common * (total_v / total) + extra * shared_v / total } else { 0. };
        // Per target: ∂A/∂κ and which coordinates the projection clamped.
        tangents.resize_with(channels, Vec::new);
        clamped.resize_with(channels, Vec::new);
        for (target, &observed) in counts.iter().enumerate() {
            let channel = &mut candidate.channels[target];
            let weights = channel.weights.len();
            let n = weights + endpoint_h.len();
            let v = &forgetting.parameter_sensitivity[target];
            if v.len() != n || features.len() != weights {
                return Err("online estimator: information dimension mismatch".into());
            }
            let FrozenEndpoint { rate, tangent: rate_v, slope, bend_v, .. } = endpoint[target];
            let effective = if same == Some(target) { 1. + extra * independent } else { observed as f64 };
            let own = if observed > 0 { effective / rate } else { 0. };
            let factor_rate = own - common;
            let tangent_rate = common_v - if observed > 0 { own * (rate_v / rate) + extra * shared_v / rate } else { 0. };
            fisher_row.clear();
            fisher_tangent.clear();
            for i in 0..n {
                let (derivative, integrated, tangent) = if i < weights {
                    let derivative = slope * features[i];
                    (derivative, derivative * dt, bend_v * features[i])
                } else {
                    let j = i - weights;
                    (endpoint_h[j], integrated_h[j], 0.)
                };
                // The unpenalized score and its tangent feed the information update.
                fisher_row.push(factor_rate * derivative - integrated);
                fisher_tangent.push(tangent_rate * derivative + (factor_rate - dt) * tangent);
            }
            score += fisher_row.iter().zip(v).map(|(a,b)| a*b).sum::<f64>();
            let informative = fisher_row.iter().any(|&f| f != 0.);
            // D' = ρ D − Δt ρ (I − I₀) + (∂f v) fᵀ + f (∂f v)ᵀ.
            let r = &mut self.information_factors[target];
            Self::excess_information(r, n, excess);
            let sensitivity = &mut forgetting.information_sensitivity[target];
            for i in 0..n {
                for j in 0..n {
                    let index = i * n + j;
                    sensitivity[index] = rho * sensitivity[index] - elapsed_rho * excess[index]
                        + fisher_tangent[i] * fisher_row[j] + fisher_row[i] * fisher_tangent[j];
                }
            }
            forgetting.information_age[target] = rho * forgetting.information_age[target]
                + elapsed_rho * (0..n).map(|i| excess[i * n + i]).sum::<f64>().max(0.0);
            // Discount information, never the fitted parameter toward zero.
            gradient.clear();
            gradient.extend_from_slice(&fisher_row[..n]);
            // I' = ρ I + (1 − ρ) I₀ + J by rotations of the triangular factor.
            Self::discount_information(r, n, rho, row);
            if informative {
                // The Fisher row is not read again: the rotations may use it up.
                Self::rank_one(r, fisher_row);
            }
            Self::solve(r, gradient)?;
            let direction = &*gradient;
            let correction = &mut tangents[target];
            correction.clear();
            correction.extend((0..n).map(|i| {
                fisher_tangent[i]
                    - (0..n).map(|j| sensitivity[i * n + j] * direction[j]).sum::<f64>()
            }));
            // Same immutable factor and dimension as the gradient above.
            Self::solve_validated(r, correction)?;
            // y = θ + A, then its projection in the information metric.
            proposal.clear();
            proposal.extend(
                channel.weights.iter().chain(candidate.excitation[target].iter().flatten())
                    .zip(direction).map(|(value, delta)| value + delta),
            );
            let clamped = &mut clamped[target];
            Self::project(r, weights, proposal, projected, clamped, information, factor, free, offset)?;
            if clamped.contains(&true) {
                // dc on the free coordinates, the held set fixed:
                // I_FF dc = D_FZ y_Z + I_FZ (v + dA)_Z − D_FF c, c = Π(y)_F − y_F.
                offset.clear();
                // Only the free rows enter the tangent solve. Reuse the
                // same displacement vector across rows of D.
                offset.resize(n, 0.);
                information.clear();
                information.extend((0..n).map(|k| if clamped[k] {
                    proposal[k]
                } else {
                    proposal[k] - projected[k]
                }));
                for &f in free.iter() {
                    offset[f] = sensitivity[f*n..(f+1)*n].iter()
                        .zip(information.iter()).map(|(d, x)| d*x).sum();
                }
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
        // of observed marks. Packet multiplicities cancel.
        let likelihood = |law: &Parameters, frozen: Option<&[FrozenEndpoint]>| -> Result<f64> {
            let (mut log, mut sum) = (0., 0.);
            let mut mono_rate = None;
            for (i, channel) in law.channels.iter().enumerate() {
                let b = match frozen {
                    Some(points) => points[i].baseline,
                    None => channel.baseline(features)?,
                };
                let mean = intensity(&law.excitation[i], integrated_h, b * dt);
                if !mean.is_finite() || mean < 0. { return Err("invalid integrated intensity".into()); }
                log -= mean;
                // A silent interval has only a compensator. A singleton
                // needs only its own rate. Only multi-mark packets depend
                // on the sum of all endpoint intensities.
                if extra == 0. && counts[i] == 0 { continue; }
                let rate = match frozen {
                    Some(points) => points[i].rate,
                    None => intensity(&law.excitation[i], endpoint_h, b),
                };
                sum += rate;
                if counts[i] == 0 { continue; }
                if same == Some(i) { mono_rate = Some(rate); }
                else { log += counts[i] as f64 * rate.ln(); }
                let m = &channel.marks;
                for (bin, &count) in m.bins.iter().zip(&mark_counts[i]) {
                    if count > 0 { log += count as f64 * bin.probability.ln(); }
                }
                let tails = mark_counts[i][m.bins.len()];
                if tails > 0 {
                    log += tails as f64 * m.tail_probability.ln();
                }
            }
            if let Some(rate) = mono_rate {
                if !sum.is_finite() || rate <= 0. { return Err("invalid packet rate".into()); }
                log += super::hawkes::packet::mono_likelihood(law.shared_direction, size, rate, sum).0;
            } else if extra > 0. {
                log += (-law.shared_direction).ln_1p() - extra * sum.ln();
            }
            if !log.is_finite() { return Err("invalid forward packet score".into()); }
            Ok(log)
        };
        let initial = likelihood(parameters, Some(endpoint.as_slice()))?;
        forgetting.forward_log_likelihood += initial;
        forgetting.forward_rate_score += score;
        // Score evidence advances on every completed forecast, so it
        // discounts by dt alone even if the parameter step was declined.
        let score_decay = if elapsed == dt { rho } else { (-kappa * dt).exp() };
        forgetting.rate_information = score_decay * forgetting.rate_information + score * score;
        if !forgetting.forward_log_likelihood.is_finite()
            || !forgetting.forward_rate_score.is_finite()
            || !forgetting.rate_information.is_finite()
        {
            return Err("online estimator: nonfinite frozen score".into());
        }
        fn coefficients(law: &Parameters) -> impl Iterator<Item = &f64> {
            law.channels.iter().flat_map(|c| &c.weights).chain(law.excitation.iter().flatten().flatten())
        }
        // K is the empirical packet multiplier in the integrated kernel.
        // The previous A need not be feasible under a newly observed K.
        // Transport the search origin in K*A coordinates. Forward scoring
        // above always uses the actual frozen law, never the transported one.
        let old_k = parameters.packet_upper()?;
        let new_k = candidate.packet_upper()?;
        let mut anchor = None;
        let mut scale = 1.;
        if new_k > old_k {
            let mut base = parameters.clone();
            base.packet_sizes.clone_from(&candidate.packet_sizes);
            if base.validate_online(&self.stability_weights, stability).is_err() {
                scale = (old_k / new_k).next_down();
                for a in base.excitation.iter_mut().flatten().flatten() {
                    *a = (*a * scale).next_down().max(0.);
                }
                base.validate_online(&self.stability_weights, stability)?;
                anchor = Some(base);
            }
        }
        let origin = anchor.as_ref().unwrap_or(parameters);
        let objective = if anchor.is_some() { likelihood(origin, None)? } else { initial };
        let mut admissible = |law: &Parameters| likelihood(law, None).is_ok_and(|l| l >= objective)
            && law.validate_online(&self.stability_weights, stability).is_ok();
        let mut accepted = 1.0;
        if !admissible(candidate) {
            // Only coefficients move during backtracking. Keep the proposed
            // marks, packet counts and basis in candidate, including at zero.
            proposed.clear();
            proposed.extend(coefficients(candidate).copied());
            let mut fraction = 0.5;
            loop {
                let stepped = fraction >= f64::EPSILON / 2.0;
                let trial = candidate.channels.iter_mut().flat_map(|c| &mut c.weights)
                    .chain(candidate.excitation.iter_mut().flatten().flatten());
                for ((value, &base), &target) in trial.zip(coefficients(origin)).zip(&*proposed) {
                    *value = if stepped { (1.0 - fraction) * base + fraction * target } else { base };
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
        for (i, ((v, tangent), clamped)) in forgetting.parameter_sensitivity.iter_mut()
            .zip(&*tangents).zip(&*clamped).enumerate() {
            for (j, ((value, delta), clamp)) in v.iter_mut().zip(tangent).zip(clamped).enumerate() {
                let base = if j < parameters.channels[i].weights.len() { *value } else { scale * *value };
                let target = if *clamp { 0. } else { *value + delta };
                *value = (1. - accepted) * base + accepted * target;
            }
        }
        // Only blocks with measured information age constrain the step.
        let mut age = 0.0_f64;

        for (target, r) in self.information_factors.iter().enumerate() {
            let n = forgetting.parameter_sensitivity[target].len();
            let retained = (0..n)
                .map(|i| (0..=i).map(|k| r[k * n + i] * r[k * n + i]).sum::<f64>() - 1.0)
                .sum::<f64>();

            if retained > 0.0 {
                age = age.max(forgetting.information_age[target] / retained);
            }
        }
        for channel in 0..channels {
            let mass = self.mark_category_mass[channel].iter().sum::<f64>();
            let moment = -forgetting.mark_category_sensitivity[channel].iter().sum::<f64>();
            if mass > 0. {
                age = age.max(moment / mass + self.mark_clocks[channel][1]);
            }
        }
        if age > 0.0 && age.is_finite() && forgetting.rate_information > 0.0 {
            // A burst of short packets must not move the rate by one
            // inverse lifetime per receipt. Integrate the trust region in time.
            let horizon = age.max(parameters.book_exposure_seconds).max(dt);
            let bound = (dt / horizon) / horizon;

            let change = (score / forgetting.rate_information).clamp(-bound, bound);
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
        // Update only after scoring this packet under the frozen law.
        // A singleton-only initial fit can learn dependence on the first batch.
        if size > 1 {
            let independent = endpoint.iter().map(|e| {
                let p = e.rate / total;
                p * (1. - p)
            }).sum::<f64>();
            if independent > 0. {
                let discordant = counts.iter().map(|&n| n as f64 * (size - n) as f64)
                    .sum::<f64>() / (size as f64 * extra);
                let packets = candidate.packet_sizes.iter().filter(|&&(k, _)| k > 1)
                    .map(|&(_, n)| n as f64).sum::<f64>();
                let innovation = 1. - discordant / independent - candidate.shared_direction;
                candidate.shared_direction = (candidate.shared_direction + innovation / packets)
                    .clamp(0., 1_f64.next_down());
            }
        }
        // The accepted candidate becomes the law; its storage is reused.
        std::mem::swap(parameters, candidate);
        Ok(true)
    }
}

/// Copy the mark law `source` into the storage of `target`.
/// Between two steps only the channels which received marks differ. An
/// ordered comparison allocates nothing, a map copy allocates every node.
fn copy_marks(target: &mut MarkLaw, source: &MarkLaw) {
    let MarkLaw { bins, tail_start, tail_probability, tail_offset, fit_events, quantities } = source;
    target.bins.clone_from(bins);
    target.tail_start = *tail_start;
    target.tail_probability = *tail_probability;
    target.tail_offset = *tail_offset;
    target.fit_events = *fit_events;
    if target.quantities != *quantities {
        target.quantities.clone_from(quantities);
    }
}

/// Copy the law `source` into the storage of `target`.
fn copy_law(target: &mut Parameters, source: &Parameters) {
    let Parameters { beta, excitation, channels, packet_sizes, shared_direction, book_exposure_seconds, book_refresh_hz, persistence, mean_baseline } = source;
    target.book_exposure_seconds = *book_exposure_seconds;
    target.book_refresh_hz = *book_refresh_hz;
    target.persistence = *persistence;
    target.mean_baseline.clone_from(mean_baseline);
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
        let Some(n) = self.categories.checked_mul(self.features) else { return false };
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
        let n = k * d;
        // The linear predictors, Fisher rows and solve never coexist.
        let mut row = Vec::with_capacity(n);
        row.extend((0..k).map(|j| self.tilt(j).iter().zip(z).map(|(a, b)| a * b).sum::<f64>()));
        let mut p = Vec::with_capacity(k);
        let (top, total) = normalize_tilted(weights, &row, &mut p)
            .ok_or("conditional class law: invalid class distribution")?;
        // A supported rare event can underflow in probability space while
        // its log score is finite. Score before mutating the information factor.
        let log_probability = (weights[observed].ln() + row[observed] - top) - total.ln();
        if !log_probability.is_finite() {
            return Err("conditional class law: nonfinite log probability".into());
        }
        row.clear();
        ProjectedNaturalGradient::discount_information(&mut self.information_factor, n, self.pending_discount, &mut row);
        self.pending_discount = 1.0;
        // Form each Kronecker row in category order. Compute the
        // categorical coefficient once, retaining the original product order.
        row.resize(n, 0.);
        let fill_row = |row: &mut [f64], j: usize, root: f64| {
            for (category, block) in row.chunks_exact_mut(d).enumerate() {
                let scale = root * (f64::from(u8::from(category == j)) - p[category]);
                for (out, feature) in block.iter_mut().zip(z) {
                    *out = scale * *feature;
                }
            }
        };
        for (j, &probability) in p.iter().enumerate().filter(|(_, probability)| **probability > 0.) {
            fill_row(&mut row, j, probability.sqrt());
            ProjectedNaturalGradient::rank_one(&mut self.information_factor, &mut row);
        }
        fill_row(&mut row, observed, 1.);
        ProjectedNaturalGradient::solve(&self.information_factor, &mut row)?;
        for (coefficient, delta) in self.coefficients.iter_mut().zip(&row) {
            *coefficient += delta;
        }
        if !self.valid() {
            return Err("conditional class law: nonfinite step".into());
        }
        Ok(Some(log_probability))
    }
}

/// p_j ∝ w_j exp(η_j) over the j with w_j > 0, 0 elsewhere, into `out`;
/// None when no weight is positive or a value is not finite. Computed from
/// the largest ln w_j + η_j so no term overflows.
pub fn tilted_probabilities(weights: &[f64], linear: &[f64], out: &mut Vec<f64>) -> Option<()> {
    normalize_tilted(weights, linear, out).map(|_| ())
}

fn normalize_tilted(weights: &[f64], linear: &[f64], out: &mut Vec<f64>) -> Option<(f64, f64)> {
    if weights.len() != linear.len() {
        return None;
    }
    out.clear();
    let mut top = f64::NEG_INFINITY;
    for (&weight, &shift) in weights.iter().zip(linear) {
        if !weight.is_finite() || weight < 0.0 || !shift.is_finite() {
            return None;
        }
        let log_mass = if weight > 0.0 { weight.ln() + shift } else { f64::NEG_INFINITY };
        top = top.max(log_mass);
        out.push(log_mass);
    }
    if !top.is_finite() {
        return None;
    }
    let mut total = 0.0;
    for value in out.iter_mut() {
        *value = (*value - top).exp();
        total += *value;
    }
    if !(total.is_finite() && total >= 1.0) {
        return None;
    }
    out.iter_mut().for_each(|value| *value /= total);
    Some((top, total))
}


/// Local to one packet, never carried across laws or serialized.
#[derive(Debug, Clone, Copy)]
struct FrozenEndpoint {
    rate: f64,
    tangent: f64,
    baseline: f64,
    slope: f64,
    bend_v: f64,
}

#[derive(Debug, Default)]
struct StepWorkspace {
    candidate: Option<Parameters>,
    proposed: Vec<f64>,
    stability: StabilityWorkspace,
    integrals: Vec<f64>,
    decay: Vec<f64>,
    endpoint: Vec<FrozenEndpoint>,
    endpoint_h: Vec<f64>,
    gradient: Vec<f64>,
    fisher_row: Vec<f64>,
    integrated_h: Vec<f64>,
    fisher_tangent: Vec<f64>,
    excess: Vec<f64>,
    row: Vec<f64>,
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
    pub estimator: ProjectedNaturalGradient,
    /// Log multiplicity correction for unordered marks sharing one observed
    /// endpoint. The correction is accumulated incrementally so separately
    /// delivered records at the same endpoint have the same batch law.
    pub unordered_batch_log_factorial: f64,
    /// Direction likelihood and unordered packet normalization.
    pub directions: super::hawkes::packet::DirectionScore,
    pub packet_log_factorial: f64,
    pub packet_log_normalizer: f64,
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
    quantities: Vec<Vec<i64>>,
}
impl OnlineFilter {
    /// Start a new prospective interval from sufficient state computed at
    /// the end of the observed warmup window.
    pub fn from_observed_state(
        parameters: &Parameters,
        clock: &str,
        memory: Memory,
        covariates: &[f64],
    ) -> Result<Self> {
        memory.validate(parameters)?;
        let mut features = Vec::with_capacity(covariates.len() + 1);
        features.push(1.0);
        features.extend_from_slice(covariates);
        parameters.baseline(&features)?;
        let mut filter = Self::new(parameters, clock)?;
        filter.stats.time = Some(memory.time);
        filter.stats.covered_intervals = 1;
        filter.stats.memory = Some(memory);
        filter.stats.features = features;
        filter.stats.at_initial_boundary = true;
        Ok(filter)
    }
    pub fn new(parameters: &Parameters, clock: &str) -> Result<Self> {
        let stability_weights = parameters.certified_weights(0.0, 10000)?;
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
                estimator: ProjectedNaturalGradient::new(parameters, stability_weights),
                unordered_batch_log_factorial: 0.0,
                directions: super::hawkes::packet::DirectionScore::new(parameters),
                packet_log_factorial: 0.,
                packet_log_normalizer: 0.,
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

    /// Covered exposure of the intervals already applied to the estimator.
    /// The latest reception time can still accumulate more observations.
    pub fn completed_learning_exposure(&self) -> Option<f64> {
        let estimator = &self.stats.estimator;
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
            let estimator = &self.stats.estimator;
            let mut staged = match self.workspace.staged.take() {
                Some(mut staged) => {
                    staged.assign(estimator);
                    staged
                }
                None => estimator.clone(),
            };
            let dt = group.end - group.start_memory.time;
            // One observation per completed interval. The final feature
            // at this timestamp includes every same-time book update.
            let discount = (-estimator.forgetting.rate * dt).exp();
            let retained_seconds = parameters.book_exposure_seconds * discount;
            let seconds = retained_seconds + dt;
            let changed = u8::from(group.features != self.stats.features) as f64;
            let refresh = parameters.book_refresh_hz * (retained_seconds / seconds) + changed / seconds;
            if !(seconds.is_finite() && seconds > 0. && refresh.is_finite()) {
                return Err("invalid covered book exposure".into());
            }
            parameters.check_baseline_features(&group.features)?;
            let stepped = staged.step(
                parameters,
                &group.start_memory,
                &group.features,
                dt,
                &group.counts,
                &group.mark_counts,
                &group.quantities,
                &mut self.workspace.step,
            );
            match stepped {
                Ok(true) => self.workspace.staged = Some(std::mem::replace(&mut self.stats.estimator, staged)),
                Ok(false) => {
                    let retained = &mut self.stats.estimator;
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
            if let (Some(&z), Some(&next)) = (self.stats.features.get(1), group.features.get(1)) {
                parameters.persistence.observe(retained_seconds, discount, dt, z, next);
            }
            parameters.book_exposure_seconds = seconds;
            parameters.book_refresh_hz = refresh;
            // The step freezes every left-limit baseline before either
            // acceptance or rejection. Do not evaluate the sigmoid twice.
            for (mean, point) in parameters.mean_baseline.iter_mut().zip(&self.workspace.step.endpoint) {
                *mean += (point.baseline - *mean) * (dt / seconds);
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
                    !channel.marks.log_category_probability(&Mark { quantity: lots, offset: 0 }).is_finite()))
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
                    group.quantities.clear();
                    group.quantities.resize_with(channels, Vec::new);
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
                    quantities: vec![Vec::new(); channels],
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
                group.quantities[channel].push(lots);
                let category = marks.bin_index(0, lots);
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
                            .log_category_probability(&Mark { quantity: *quantity, offset: 0 });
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
                            }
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

#[test]
fn covered_silence_supplies_information_and_raw_forward_score() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0., 10000).unwrap());
    let memory = Memory::empty(&p, 0.).unwrap();
    let dt = 1_000.;
    assert!(fit.step(&mut p, &memory, &[1.,0.], dt, &[0,0],
        &[vec![0,0],vec![0,0]], &[vec![],vec![]], &mut StepWorkspace::default()).unwrap());
    assert_eq!(fit.forgetting.forward_log_likelihood, -4. * dt);
    for ch in &p.channels {
        // Sherman–Morrison with unit initial precision and score −dt.
        assert!((ch.weights[0] + dt / (1. + dt * dt)).abs() < 1e-12);
    }
}

#[test]
fn excess_information_matches_dense_reference_across_workspace_reuse() {
    let mut actual = Vec::new();
    for n in [4usize, 9, 1, 3] {
        let r: Vec<_> = (0..n*n).map(|k| (k as f64 - 3.) / 7.).collect();
        ProjectedNaturalGradient::excess_information(&r, n, &mut actual);
        assert_eq!(actual.len(), n * n);
        for i in 0..n {
            for j in 0..n {
                let dot = (0..=i.min(j)).map(|k| r[k*n+i] * r[k*n+j]).sum::<f64>();
                assert_eq!(actual[i*n+j], if i == j { dot - 1. } else { dot });
            }
        }
    }
}

#[test]
fn saturated_endpoint_retains_slope_and_incumbent_score() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    p.channels[0].weights[0] = 40.;
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0., 10000).unwrap());
    let memory = Memory::empty(&p, 0.).unwrap();
    let mut workspace = StepWorkspace::default();
    fit.step(&mut p, &memory, &[1., 0.], 1., &[0, 0],
        &[vec![0, 0], vec![0, 0]], &[vec![],vec![]], &mut workspace).unwrap();
    let point = workspace.endpoint[0];
    assert_eq!(point.baseline, 4.);
    assert_eq!(point.slope, 4. * (-40_f64).exp());
    assert_eq!(fit.forgetting.forward_log_likelihood, -6.);
}

#[test]
fn silent_channel_retains_the_conditional_law_after_survival_underflows() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0., 10000).unwrap());
    let memory = Memory::empty(&p, 0.).unwrap();
    let original = p.channels[0].marks.clone();
    fit.forgetting.rate = 1.;
    assert!(fit.step(&mut p, &memory, &[1.,0.], 1000., &[0,0],
        &[vec![0,0],vec![0,0]], &[vec![],vec![]], &mut StepWorkspace::default()).unwrap());
    assert_eq!(p.channels[0].marks, original);
    assert_eq!(fit.mark_clocks[0], [1000.,1000.]);
}

#[test]
fn packet_growth_keeps_a_feasible_search_origin() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    p.excitation[0][0][0] = 0.45;
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0., 10000).unwrap());
    let memory = Memory::empty(&p, 0.).unwrap();
    assert!(fit.step(&mut p, &memory, &[1.,0.], 0.01, &[2,2],
        &[vec![1,1],vec![1,1]], &[vec![1,4],vec![1,4]], &mut StepWorkspace::default()).unwrap());
    assert_eq!(p.packet_sizes, vec![(2,1),(4,1)]);
    p.validate(0., 10000).unwrap();
}
