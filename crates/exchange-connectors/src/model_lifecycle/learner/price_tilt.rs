//! The private conditional price response (final design §3 price, §5.4,
//! §6.3): the window-level fit of the tilt θ of the joint
//! trade-mark law (`mm_core::control::forecast::tilt_fill_marks`, within
//! each own-fill group, so the fill law is not moved) against matured
//! private labels and their frozen exposure response.
//!
//! Label k (one order of one actual decision, its step from the cut to the
//! first print or touch shift, ΔM to the frozen common endpoint): realized
//! y_k = F_k·ΔM_k, zero for a matured zero fill (a real zero; interrupted or
//! immature labels never reach here). Its frozen forecast under the law
//! the forecast actually applied, tilted at θ⁰_k (recorded with the
//! forecast, never read back from the published model), is
//! m_k = E_{θ⁰}[F·ΔM] with the window response d_k = ∂m_k/∂θ at θ⁰. To
//! first order m_k(θ) = m_k + d_kᵀ(θ − θ⁰_k), so the pseudo-observation
//! z_k = y_k − m_k + d_kᵀθ⁰_k satisfies z_k ≈ d_kᵀθ + ε_k whichever θ⁰ each
//! label was frozen under (the linearization error is part of ε).
//!
//! Estimate: per-label least squares θ̂ = I⁻¹h, I = Σρ d dᵀ, h = Σρ d z
//! with ρ = exp(−η Δt) and ∂η of each (`mm_core::learning::Discounted`).
//! Dependence: labels whose windows [cut, endpoint] overlap share one
//! public price path. The covariance of θ̂ is the overlap-kernel sandwich
//! V = I⁻¹ S I⁻¹ with S = Σ_{k,l: windows overlap} u_k u_lᵀ, u_k = d_k e_k
//! (Hansen–Hodrick truncated kernel, the overlap given by the actual
//! windows), so dependence and exposure enter V through the labels
//! themselves, with no chained blocks that a continuous quote could keep
//! open. e_k is the recursive residual z_k − d_kᵀθ̂ at the fit formed
//! before label k (0 before any fit), the streaming form; S is discounted
//! like I.
//!
//! Hierarchical shrinkage (final design §3): θ ~ N(0, τ² 𝟙) around the
//! public law, V = U diag(v) Uᵀ, a = Uᵀθ̂: the published tilt is
//! U diag(τ²/(τ² + v_i)) a — per eigen-direction δ̂ = τ²/(τ² + v)·r̄ — with
//! τ² maximizing the marginal likelihood −½Σ[ln(τ² + v_i) + a_i²/(τ² + v_i)].
//! Identified only when both sides carry labels, I and V are positive
//! definite; otherwise the public law (θ = 0). τ² = 0 is reported apart: an
//! identified fit that shrinks to the public law.
//!
//! The statistic f·ΔM is the own fill of an event times the mid change of
//! that same event: θ expresses the adverse selection carried by the
//! filling event's own mark (a print that fills and moves the level); the
//! drift after the fill is the public law's. `response_abs` reports Σ|d|
//! per side so a response too small to identify θ is visible.
use mm_core::learning::{CandidateLabel, Discounted, ForgettingRate, SHARED};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// A matured label still able to overlap a later one: its window and
/// u = d·e for the sandwich.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recent {
    from_ns: u64,
    through_ns: u64,
    score: [f64; 2],
}

/// Discounted statistics: I (I₀₀, I₀₁, I₁₁), h, the label count, and the
/// sandwich's S.
#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Statistics {
    information: [Discounted; 3],
    vector: [Discounted; 2],
    count: Discounted,
    /// Discounted labels of each side: the member stays identifiable while
    /// both sides retain more than one label.
    side_count: [Discounted; 2],
    /// Σρ z²: with I it bounds Σρ|d_j||z| (Cauchy–Schwarz), the magnitude
    /// h's rounding is relative to (`Statistics::raw_rounding`).
    #[serde(default)]
    pseudo_square: Discounted,
    meat: [f64; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_ns: Option<u64>,
}

impl Statistics {
    /// Discount to `now_ns`; returns ρ (one when no time passed).
    /// The tilt block has one member: it has no boundary to split at, so
    /// only its shared candidate is kept.
    fn discount(&mut self, now_ns: u64, forgetting: &mut ForgettingRate) -> f64 {
        forgetting.project(SHARED, PRICE_MEMBER, now_ns);
        let mut applied = 1.0;
        if let Some(last) = self.last_ns
            && now_ns > last
        {
            let seconds = (now_ns - last) as f64 / 1e9;
            let rho = forgetting.rho(SHARED, seconds);
            if rho.is_finite() {
                for x in self.information.iter_mut().chain(self.vector.iter_mut())
                    .chain([&mut self.count, &mut self.pseudo_square]).chain(self.side_count.iter_mut())
                {
                    x.discount(rho, seconds);
                }
                // S = Σ w_k w_l K u_k u_lᵀ carries two weights: ρ².
                for x in &mut self.meat {
                    *x *= rho * rho;
                }
                applied = rho;
            }
        }
        self.last_ns = Some(self.last_ns.map_or(now_ns, |last| last.max(now_ns)));
        applied
    }

    fn values<const N: usize>(x: &[Discounted; N]) -> [f64; N] {
        x.map(|x| x.value)
    }

    /// I⁻¹ when I is positive definite.
    fn inverse(&self) -> Option<[f64; 3]> {
        inverse(Self::values(&self.information))
    }

    fn raw(&self) -> Option<[f64; 2]> {
        let theta = apply(self.inverse()?, Self::values(&self.vector));
        theta.iter().all(|value| value.is_finite()).then_some(theta)
    }

    /// A first-order bound on |fl(θ̂) − θ̂| per component, θ̂ = I⁻¹h as the
    /// rounded statistics of `additions` labels were summed and solved
    /// (Higham, γ_k = kε/(1 − kε)): every entry of I and h is a discounted
    /// sum of at most 2·additions + 1 rounded multiplications and
    /// additions, so |δX| ≤ γ_{2n+1} Σρ|x_i|, with Σρ|d₀d₁| ≤ √(I₀₀I₁₁) and
    /// Σρ|d_j z| ≤ √(I_jj Σρz²); the explicit 2×2 inverse adds the relative
    /// rounding of its determinant, γ₂(I₀₀I₁₁ + I₀₁²)/det, and of its
    /// division, and the product I⁻¹h adds γ₂. Then
    /// |δθ̂| ≤ |I⁻¹|(|δh| + |δI||θ̂|) + (r_det + γ₃)|I⁻¹||h|.
    fn raw_rounding(&self, theta: [f64; 2], additions: u64) -> Option<[f64; 2]> {
        let gamma = |k: f64| {
            let u = k * f64::EPSILON / 2.0;
            (u < 1.0).then(|| u / (1.0 - u))
        };
        let [a, b, c] = Self::values(&self.information);
        let determinant = a * c - b * b;
        let inverse = inverse([a, b, c])?.map(f64::abs);
        let sums = gamma(2.0 * additions as f64 + 1.0)?;
        let d_information = [sums * a, sums * (a * c).sqrt(), sums * c];
        let pseudo = self.pseudo_square.value.max(0.0);
        let d_vector = [sums * (a * pseudo).sqrt(), sums * (c * pseudo).sqrt()];
        let h = Self::values(&self.vector).map(f64::abs);
        let solved = gamma(2.0)? * (a * c + b * b) / determinant + gamma(3.0)?;
        let moved = [
            d_vector[0] + d_information[0] * theta[0].abs() + d_information[1] * theta[1].abs(),
            d_vector[1] + d_information[1] * theta[0].abs() + d_information[2] * theta[1].abs(),
        ];
        let first = apply(inverse, moved);
        let second = apply(inverse, h);
        let bound = [first[0] + solved * second[0], first[1] + solved * second[1]];
        bound.iter().all(|value| value.is_finite()).then_some(bound)
    }

    /// ∂θ̂/∂η = I⁻¹(∂h − ∂I θ̂).
    fn d_raw(&self, theta: [f64; 2]) -> Option<[f64; 2]> {
        let d = self.information.map(|x| x.d_value);
        let moved = [
            self.vector[0].d_value - (d[0] * theta[0] + d[1] * theta[1]),
            self.vector[1].d_value - (d[1] * theta[0] + d[2] * theta[1]),
        ];
        let direction = apply(self.inverse()?, moved);
        direction.iter().all(|value| value.is_finite()).then_some(direction)
    }
}

/// The price tilt is the only member of its block.
const PRICE_MEMBER: u64 = 0;

/// The correlation of two labels' price paths when path increments are
/// independent: Cov(ΔM_k, ΔM_l) ∝ |w_k ∩ w_l|, so
/// K_kl = |w_k ∩ w_l| / √(|w_k||w_l|), the Gram matrix of normalized window
/// indicators (positive semi-definite, one on the diagonal). A window of
/// zero length is a point: K = 1 with an identical point, else 0.
fn overlap_kernel((from_k, through_k): (u64, u64), (from_l, through_l): (u64, u64)) -> f64 {
    let (length_k, length_l) = (through_k - from_k, through_l - from_l);
    if length_k == 0 || length_l == 0 {
        return f64::from(u8::from((from_k, through_k) == (from_l, through_l)));
    }
    let shared = through_k.min(through_l).saturating_sub(from_k.max(from_l));
    shared as f64 / ((length_k as f64) * (length_l as f64)).sqrt()
}

fn inverse([a, b, c]: [f64; 3]) -> Option<[f64; 3]> {
    let determinant = a * c - b * b;
    (a > 0.0 && c > 0.0 && determinant > 0.0 && determinant.is_finite())
        .then(|| [c / determinant, -b / determinant, a / determinant])
}

fn apply([a, b, c]: [f64; 3], [x, y]: [f64; 2]) -> [f64; 2] {
    [a * x + b * y, b * x + c * y]
}

/// A B A for symmetric 2×2 A, B in (00, 01, 11) form.
fn sandwich(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    let m = |x: [f64; 3]| [[x[0], x[1]], [x[1], x[2]]];
    let (a, b) = (m(a), m(b));
    let mut ab = [[0.0; 2]; 2];
    let mut out = [[0.0; 2]; 2];
    for i in 0..2 { for j in 0..2 { for k in 0..2 { ab[i][j] += a[i][k] * b[k][j]; } } }
    for i in 0..2 { for j in 0..2 { for k in 0..2 { out[i][j] += ab[i][k] * a[k][j]; } } }
    [out[0][0], 0.5 * (out[0][1] + out[1][0]), out[1][1]]
}

/// The fit as published with the execution law and the Learner status.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(super) struct TiltFit {
    /// The tilt the event law applies, 1/(lot·tick) per side; zero (the
    /// public law) when not identified.
    pub tilt: [f64; 2],
    pub identified: bool,
    /// θ̂ = I⁻¹h before shrinkage.
    pub raw: Option<[f64; 2]>,
    /// Eigenvalues v of the sandwich covariance V.
    pub residual_variance: Option<[f64; 2]>,
    /// τ² by marginal likelihood; zero shrinks to the public law.
    pub between_variance: Option<f64>,
}

impl TiltFit {
    const PUBLIC: Self = Self { tilt: [0.0; 2], identified: false, raw: None, residual_variance: None, between_variance: None };
}

/// Fill-conditional markout of one side's matured labels, paired with
/// their frozen forecasts (the report's data; its format is the execution's): sums of
/// the realized F·ΔM (lots × ticks), of the corrected (installed law) and
/// base (public law) forecasts of the same labels, and the filled lots.
#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Markout {
    labels: u64,
    filled_labels: u64,
    filled_lots: u64,
    realized: f64,
    corrected: f64,
    /// Over the labels with a base forecast (`based`).
    based: u64,
    base: f64,
    realized_based: f64,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PriceTilt {
    statistics: Statistics,
    forgetting: ForgettingRate,
    recent: VecDeque<Recent>,
    labels: u64,
    labels_per_side: [u64; 2],
    /// Σ|d_s| over the labels, per side.
    response_abs: [f64; 2],
    /// Σ (y − m)² under the base and the installed law on the same labels,
    /// and Σ e² of each label's forward error at the raw and at the
    /// published fit formed before it.
    squared_error_base: f64,
    squared_error_corrected: f64,
    squared_error_raw: f64,
    squared_error_published: f64,
    markout: [Markout; 2],
}

impl PriceTilt {
    /// One matured label of side `side` (0 own bid, 1 own ask): window
    /// [from, through], filled lots, realized y, frozen corrected forecast
    /// m with its response d at the tilt θ⁰ the forecast applied, and the
    /// base forecast m_base.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn label(
        &mut self, side: usize, from_ns: u64, through_ns: u64, filled_lots: u64, realized: f64, corrected: f64,
        response: [f64; 2], applied_tilt: [f64; 2], base: Option<f64>,
    ) -> bool {
        let pseudo = realized - corrected + response[0] * applied_tilt[0] + response[1] * applied_tilt[1];
        if side > 1 || !pseudo.is_finite() || response.iter().any(|value| !value.is_finite()) || through_ns < from_ns {
            return false;
        }
        let rho = self.statistics.discount(through_ns, &mut self.forgetting);
        // Each retained score carries its label's weight w_l.
        for held in &mut self.recent {
            held.score = held.score.map(|value| value * rho);
        }
        let [dx, dy] = response;
        let raw = self.statistics.raw();
        // Forward errors at the fits formed before this label; η moves by
        // the raw fit's error along its η path (the published fit's error
        // is reported beside it).
        let error = pseudo - raw.map_or(0.0, |theta| dx * theta[0] + dy * theta[1]);
        if let Some(theta) = raw {
            self.squared_error_raw += error * error;
            let published = self.fit().tilt;
            let published_error = pseudo - (dx * published[0] + dy * published[1]);
            self.squared_error_published += published_error * published_error;
            // The error carries the rounding of θ̂ and of the prediction's
            // own sum and difference (γ₃ over |z| + |d₀θ₀| + |d₁θ₁|): within
            // that bound it is no evidence that the relation moved, so it
            // gives η no gradient (a stable relation fitted exactly would
            // otherwise move η on ±ε alone). An unbounded rounding (no
            // finite bound) is treated the same way.
            let significant = self.statistics.raw_rounding(theta, self.labels).is_some_and(|delta| {
                let u = 1.5 * f64::EPSILON;
                let bound = u / (1.0 - u) * (pseudo.abs() + (dx * theta[0]).abs() + (dy * theta[1]).abs())
                    + dx.abs() * delta[0] + dy.abs() * delta[1];
                error.abs() > bound
            });
            if let Some(d_theta) = self.statistics.d_raw(theta) {
                let direction = dx * d_theta[0] + dy * d_theta[1];
                let loss = |step: f64| {
                    let moved = pseudo - (dx * (theta[0] + step * d_theta[0]) + dy * (theta[1] + step * d_theta[1]));
                    0.5 * moved * moved
                };
                self.forgetting.learn(PRICE_MEMBER, through_ns, [
                    Some(CandidateLabel {
                        gradient: if significant { -error * direction } else { 0.0 },
                        information: direction * direction,
                        loss: &loss,
                    }),
                    None,
                    None,
                ]);
            }
        }
        // The overlap-kernel meat: u uᵀ plus K_kl(u_k u_lᵀ + u_l u_kᵀ) with
        // every retained label, K_kl = |w_k ∩ w_l| / √(|w_k||w_l|).
        let score = [dx * error, dy * error];
        let mut meat = [score[0] * score[0], score[0] * score[1], score[1] * score[1]];
        for held in &self.recent {
            let kernel = overlap_kernel((from_ns, through_ns), (held.from_ns, held.through_ns));
            if kernel > 0.0 {
                meat[0] += 2.0 * kernel * score[0] * held.score[0];
                meat[1] += kernel * (score[0] * held.score[1] + held.score[0] * score[1]);
                meat[2] += 2.0 * kernel * score[1] * held.score[1];
            }
        }
        let statistics = &mut self.statistics;
        statistics.information[0].add(dx * dx);
        statistics.information[1].add(dx * dy);
        statistics.information[2].add(dy * dy);
        statistics.vector[0].add(dx * pseudo);
        statistics.vector[1].add(dy * pseudo);
        statistics.count.add(1.0);
        statistics.pseudo_square.add(pseudo * pseudo);
        statistics.side_count[side].add(1.0);
        for i in 0..3 {
            statistics.meat[i] += meat[i];
        }
        let position = self.recent.partition_point(|held| held.through_ns <= through_ns);
        self.recent.insert(position, Recent { from_ns, through_ns, score });
        self.labels = self.labels.saturating_add(1);
        self.labels_per_side[side] = self.labels_per_side[side].saturating_add(1);
        let identifiable = self.statistics.side_count[0].value.min(self.statistics.side_count[1].value);
        self.forgetting.register(SHARED, PRICE_MEMBER, through_ns, self.statistics.count, identifiable);
        self.response_abs[0] += dx.abs();
        self.response_abs[1] += dy.abs();
        if let Some(base) = base.filter(|base| base.is_finite()) {
            self.squared_error_base += (realized - base) * (realized - base);
        }
        self.squared_error_corrected += (realized - corrected) * (realized - corrected);
        let markout = &mut self.markout[side];
        markout.labels = markout.labels.saturating_add(1);
        markout.filled_labels = markout.filled_labels.saturating_add(u64::from(filled_lots > 0));
        markout.filled_lots = markout.filled_lots.saturating_add(filled_lots);
        markout.realized += realized;
        markout.corrected += corrected;
        if let Some(base) = base.filter(|base| base.is_finite()) {
            markout.based = markout.based.saturating_add(1);
            markout.base += base;
            markout.realized_based += realized;
        }
        true
    }

    /// Drop the retained windows no later label can overlap: those ending
    /// before `earliest`, the first window start an open label can have.
    pub(super) fn retire_before(&mut self, earliest: u64) {
        self.recent.retain(|held| held.through_ns >= earliest);
    }

    pub(super) fn labels_per_side(&self) -> [u64; 2] {
        self.labels_per_side
    }

    #[cfg(test)]
    pub(super) fn forgetting(&self) -> &ForgettingRate {
        &self.forgetting
    }

    /// The hierarchical fit (module documentation).
    pub(super) fn fit(&self) -> TiltFit {
        if self.labels_per_side.contains(&0) {
            return TiltFit::PUBLIC;
        }
        let statistics = &self.statistics;
        let (Some(raw), Some(inverse)) = (statistics.raw(), statistics.inverse()) else {
            return TiltFit::PUBLIC;
        };
        let mut fit = TiltFit { raw: Some(raw), ..TiltFit::PUBLIC };
        let covariance = sandwich(inverse, statistics.meat);
        let Some((values, vectors)) = symmetric_eigen(covariance) else {
            return fit;
        };
        // K is positive semi-definite, but recursive residuals and
        // rounding can leave V singular: then no variance is identified and
        // the public law is kept.
        if values.iter().any(|value| !(value.is_finite() && *value > 0.0)) {
            return fit;
        }
        fit.residual_variance = Some(values);
        let a = [0, 1].map(|i| vectors[i][0] * raw[0] + vectors[i][1] * raw[1]);
        let tau2 = between_variance(a, values);
        fit.between_variance = Some(tau2);
        let shrunk = [0, 1].map(|i| tau2 / (tau2 + values[i]) * a[i]);
        let tilt = [0, 1].map(|j| vectors[0][j] * shrunk[0] + vectors[1][j] * shrunk[1]);
        if tilt.iter().all(|value| value.is_finite()) {
            fit.tilt = tilt;
            fit.identified = true;
        }
        fit
    }

    pub(super) fn status(&self) -> PriceTiltStatus {
        PriceTiltStatus {
            fit: self.fit(),
            labels: self.labels,
            labels_per_side: self.labels_per_side,
            retained_windows: self.recent.len(),
            longest_retained_window_ns: self.recent.iter().map(|held| held.through_ns - held.from_ns).max().unwrap_or(0),
            effective_labels: self.statistics.count.value,
            response_abs: self.response_abs,
            forgetting: self.forgetting.clone(),
            squared_error_base: self.squared_error_base,
            squared_error_corrected: self.squared_error_corrected,
            squared_error_raw: self.squared_error_raw,
            squared_error_published: self.squared_error_published,
            markout: self.markout,
        }
    }
}

#[derive(Serialize)]
pub(super) struct PriceTiltStatus {
    fit: TiltFit,
    labels: u64,
    labels_per_side: [u64; 2],
    retained_windows: usize,
    longest_retained_window_ns: u64,
    effective_labels: f64,
    response_abs: [f64; 2],
    forgetting: ForgettingRate,
    squared_error_base: f64,
    squared_error_corrected: f64,
    squared_error_raw: f64,
    squared_error_published: f64,
    markout: [Markout; 2],
}

/// Eigenvalues and unit eigenvectors (rows) of the symmetric 2×2 matrix
/// [[a, b], [b, c]].
fn symmetric_eigen([a, b, c]: [f64; 3]) -> Option<([f64; 2], [[f64; 2]; 2])> {
    if ![a, b, c].iter().all(|value| value.is_finite()) {
        return None;
    }
    let mean = 0.5 * (a + c);
    let radius = (0.25 * (a - c) * (a - c) + b * b).sqrt();
    let values = [mean - radius, mean + radius];
    if b == 0.0 {
        return Some(if a <= c { ([a, c], [[1.0, 0.0], [0.0, 1.0]]) } else { ([c, a], [[0.0, 1.0], [1.0, 0.0]]) });
    }
    let vector = |value: f64| {
        let (x, y) = (b, value - a);
        let norm = x.hypot(y);
        [x / norm, y / norm]
    };
    let vectors = [vector(values[0]), vector(values[1])];
    vectors.iter().flatten().all(|value| value.is_finite()).then_some((values, vectors))
}

/// τ² ≥ 0 maximizing ℓ(t) = −½Σ_i [ln(t + v_i) + a_i²/(t + v_i)]. For
/// t ≥ max a_i² every term of ℓ′ is negative, so the maximum is in
/// [0, max a_i²], at 0 or at a root of the cubic numerator of ℓ′,
/// N(t) = Σ_i (a_i² − v_i − t)(t + v_j)² (j ≠ i); its roots are bracketed
/// between the stationary points of N (a quadratic) and bisected to the
/// last representable step.
pub(super) fn between_variance(a: [f64; 2], v: [f64; 2]) -> f64 {
    let likelihood = |t: f64| -0.5 * (0..2).map(|i| (t + v[i]).ln() + a[i] * a[i] / (t + v[i])).sum::<f64>();
    let numerator = |t: f64| (0..2).map(|i| (a[i] * a[i] - v[i] - t) * (t + v[1 - i]) * (t + v[1 - i])).sum::<f64>();
    let upper = (a[0] * a[0]).max(a[1] * a[1]);
    if !(upper.is_finite() && upper > 0.0) {
        return 0.0;
    }
    // N(t) = −2t³ + B t² + C t + D; N′(t) = −6t² + 2Bt + C.
    let (big_a, big_b) = (a[0] * a[0] - v[0], a[1] * a[1] - v[1]);
    let b = big_a - 2.0 * v[1] + big_b - 2.0 * v[0];
    let c = 2.0 * big_a * v[1] - v[1] * v[1] + 2.0 * big_b * v[0] - v[0] * v[0];
    let mut points = vec![0.0, upper];
    let discriminant = 4.0 * b * b + 24.0 * c;
    if discriminant >= 0.0 {
        let root = discriminant.sqrt();
        for stationary in [(2.0 * b - root) / 12.0, (2.0 * b + root) / 12.0] {
            if stationary > 0.0 && stationary < upper {
                points.push(stationary);
            }
        }
    }
    points.sort_by(f64::total_cmp);
    let mut best = (likelihood(0.0), 0.0);
    for pair in points.windows(2) {
        let (mut low, mut high) = (pair[0], pair[1]);
        if !(numerator(low) > 0.0 && numerator(high) < 0.0) {
            continue;
        }
        loop {
            let middle = low + 0.5 * (high - low);
            if middle <= low || middle >= high {
                break;
            }
            if numerator(middle) > 0.0 { low = middle; } else { high = middle; }
        }
        let root = low + 0.5 * (high - low);
        let value = likelihood(root);
        if value > best.0 {
            best = (value, root);
        }
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    /// One-dimensional check: with v the variance of the residual mean and
    /// a² > v the maximum is τ² = a² − v, otherwise 0 (δ̂ = τ²/(τ²+v)·r̄).
    #[test]
    fn between_variance_is_the_marginal_likelihood_maximum() {
        let t = between_variance([2.0, 2.0], [1.0, 1.0]);
        assert!((t - 3.0).abs() < 1e-9, "{t}");
        assert_eq!(between_variance([0.1, -0.1], [1.0, 1.0]), 0.0);
        let (a, v) = ([3.0, 0.5], [1.0, 0.25]);
        let t = between_variance(a, v);
        let l = |t: f64| -0.5 * (0..2).map(|i| (t + v[i]).ln() + a[i] * a[i] / (t + v[i])).sum::<f64>();
        assert!(t > 0.0 && l(t) >= l(0.0) && l(t) >= l(t * 1.01) && l(t) >= l(t * 0.99), "{t}");
    }

    /// Labels frozen under a non-zero applied tilt enter through
    /// z = y − m + dᵀθ⁰: noiseless labels generated at θ* = (0.3, −0.2)
    /// from different θ⁰ recover θ*.
    #[test]
    fn labels_frozen_under_different_tilts_recover_the_same_parameter() {
        let truth = [0.3, -0.2];
        let mut tilt = PriceTilt::default();
        let responses = [[1.0, 0.1], [0.2, 2.0], [1.5, -0.4], [0.7, 0.9], [2.0, 0.3]];
        for (k, response) in responses.iter().enumerate() {
            let frozen = [0.1 * k as f64, -0.05 * k as f64];
            let corrected = 0.4 * k as f64;
            let realized = corrected + response[0] * (truth[0] - frozen[0]) + response[1] * (truth[1] - frozen[1]);
            let at = 100 * k as u64;
            assert!(tilt.label(k % 2, at, at + 10, 1, realized, corrected, *response, frozen, None));
        }
        let raw = tilt.fit().raw.unwrap();
        assert!((raw[0] - truth[0]).abs() < 1e-9 && (raw[1] - truth[1]).abs() < 1e-9, "{raw:?}");
    }

    /// Continuous two-sided quoting: every label overlaps the next, the
    /// windows never leave a gap, and the fit still updates at every label
    /// (no chain that waits to close).
    #[test]
    fn a_continuous_chain_of_overlapping_labels_keeps_updating() {
        let mut tilt = PriceTilt::default();
        let mut fitted = 0;
        for k in 0..60u64 {
            let side = (k % 2) as usize;
            let response = if side == 0 { [1.0, 0.2] } else { [0.1, 1.0] };
            let noise = if k % 3 == 0 { 0.4 } else { -0.2 };
            let realized = response[0] * 0.5 - response[1] * 0.5 + noise;
            tilt.label(side, 3 * k * SECOND, (3 * k + 5) * SECOND, 1, realized, 0.0, response, [0.0; 2], None);
            tilt.retire_before(3 * (k + 1) * SECOND);
            fitted += usize::from(tilt.fit().raw.is_some());
        }
        assert!(fitted >= 58, "{fitted}");
        // Only the windows a later label can still overlap are retained.
        assert!(tilt.recent.len() <= 2, "{}", tilt.recent.len());
        assert!(tilt.fit().residual_variance.is_some(), "{:?}", tilt.fit());
    }

    /// The published tilt is the public law until both sides carry labels.
    #[test]
    fn the_tilt_is_public_until_identified_then_shrunk() {
        let mut tilt = PriceTilt::default();
        for k in 0..5u64 {
            tilt.label(0, k * 10 * SECOND, (k * 10 + 1) * SECOND, 1, 1.0 + 0.1 * k as f64, 0.0, [1.0, 0.3], [0.0; 2], None);
        }
        assert_eq!(tilt.fit().tilt, [0.0; 2]);
        assert!(!tilt.fit().identified);
        for (k, z) in [-0.5, -0.4, -0.6, -0.45].iter().enumerate() {
            let at = (100 + 10 * k as u64) * SECOND;
            tilt.label(1, at, at + SECOND, 1, *z, 0.0, [0.0, 1.0], [0.0; 2], None);
        }
        let fit = tilt.fit();
        assert!(fit.identified, "{fit:?}");
        let raw = fit.raw.unwrap();
        for side in 0..2 {
            assert!(fit.tilt[side].abs() <= raw[side].abs() + 1e-12 && fit.tilt[side] * raw[side] >= 0.0, "{fit:?}");
        }
    }

    /// η moves only by forward error: a stable relation keeps η at zero,
    /// a relation that changes sign moves it up.
    #[test]
    fn forgetting_follows_the_forward_error() {
        let mut stable = PriceTilt::default();
        let mut shifting = PriceTilt::default();
        for k in 0..40u64 {
            let response = if k % 2 == 0 { [1.0, 0.2] } else { [0.3, 1.0] };
            let at = k * SECOND;
            let truth = if k < 20 { [0.5, -0.5] } else { [-0.5, 0.5] };
            let z = |t: [f64; 2]| response[0] * t[0] + response[1] * t[1];
            stable.label((k % 2) as usize, at, at, 1, z([0.5, -0.5]), 0.0, response, [0.0; 2], None);
            shifting.label((k % 2) as usize, at, at, 1, z(truth), 0.0, response, [0.0; 2], None);
        }
        assert_eq!(stable.forgetting().per_second(SHARED), 0.0);
        assert!(shifting.forgetting().per_second(SHARED) > 0.0);
    }
}
