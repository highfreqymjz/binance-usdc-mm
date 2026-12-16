//! The private conditional price response (final design §3 price, §5.4,
//! §6.3): the window-level fit of the tilt θ of the joint
//! trade-mark law (within each joint execution class in
//! `Query::tilted`, preserving its total probability) against matured
//! private labels and their frozen exposure response.
//!
//! Label k (one order of one actual decision, ΔM from the cut to the
//! frozen common endpoint): realized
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
//! V = I⁻¹ S I⁻¹ with S = Σ w_k w_l K_kl u_k u_lᵀ, u_k = d_k e_k.
//! K is the normalized overlap of actual windows. Weights advance at
//! evidence maturity, not at forecast expiry. Dependence enters through the labels
//! themselves, with no chained blocks that a continuous quote could keep
//! open. e_k is the recursive residual z_k − d_kᵀθ̂ at the fit formed
//! before label k (0 before any fit), the streaming form; S is discounted
//! with the square of the discount applied to I.
//!
//! Hierarchical shrinkage (final design §3): θ ~ N(0, τ² 𝟙) around the
//! public law, V = U diag(v) Uᵀ, a = Uᵀθ̂: the published tilt is
//! U diag(τ²/(τ² + v_i)) a — per eigen-direction δ̂ = τ²/(τ² + v)·r̄ — with
//! τ² maximizing the marginal likelihood −½Σ[ln(τ² + v_i) + a_i²/(τ² + v_i)].
//! Fit only the numerically resolved range of I, with both sides observed
//! and positive variance on that range. τ² = 0 is reported apart: an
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
    pseudo_square: Discounted,
    meat: [f64; 3],
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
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

    /// Invert only the range resolved by the symmetric 2x2 information
    /// matrix. A singular direction has no price response to learn from.
    fn solve(&self) -> Option<PriceSolve> {
        let [a,b,c] = Self::values(&self.information);
        let scale = a.max(c);
        if !(scale.is_normal() && scale > 0. && a >= 0. && c >= 0. && b.is_finite()) {
            return None;
        }
        let (x, y, z) = (a/scale, b/scale, c/scale);
        let high = 0.5 * (x + z + (x-z).hypot(2.*y));
        let low = x.mul_add(z, -y*y) / high;
        // Dimension times machine precision relative to the largest eigenvalue.
        let resolution = 2. * f64::EPSILON * high;
        if !low.is_finite() || low < -resolution { return None; }
        let (inverse, scaled, determinant, axis) = if low <= resolution {
            let (u,v) = if x >= z { (high-z, y) } else { (y, high-x) };
            let norm = u.hypot(v);
            let (u,v) = (u/norm, v/norm);
            ([u*u,u*v,v*v].map(|t| (t/high)/scale), [x,y,z], 0., Some([u,v]))
        } else {
            let (scaled, factor, determinant) = scaled_positive([a,b,c])?;
            let [x,y,z] = scaled;
            ([z,-y,x].map(|t| (t/determinant)/factor), scaled, determinant, None)
        };
        if !inverse.iter().all(|x| x.is_finite()) { return None; }
        let theta = apply(inverse, Self::values(&self.vector));
        theta.iter().all(|v| v.is_finite()).then_some(PriceSolve { theta, inverse, scaled, determinant, axis })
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
    fn raw_rounding(&self, solved: PriceSolve, additions: u64) -> Option<[f64; 2]> {
        let gamma = |k: f64| {
            let u = k * f64::EPSILON / 2.0;
            (u < 1.0).then(|| u / (1.0 - u))
        };
        let [a, _, c] = Self::values(&self.information);
        if solved.axis.is_some() { return None; }
        let PriceSolve { theta, inverse, scaled: [x, y, z], determinant, .. } = solved;
        let inverse = inverse.map(f64::abs);
        let sums = gamma(2.0 * additions as f64 + 1.0)?;
        let d_information = [sums * a, sums * a.sqrt() * c.sqrt(), sums * c];
        let pseudo = self.pseudo_square.value.max(0.0);
        let d_vector = [sums * a.sqrt() * pseudo.sqrt(), sums * c.sqrt() * pseudo.sqrt()];
        let h = Self::values(&self.vector).map(f64::abs);
        let solved = gamma(2.0)? * (x * z + y * y) / determinant + gamma(3.0)?;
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
    fn d_raw(&self, solved: PriceSolve) -> Option<[f64; 2]> {
        if solved.axis.is_some() { return None; }
        let theta = solved.theta;
        let d = self.information.map(|x| x.d_value);
        let moved = [
            self.vector[0].d_value - (d[0] * theta[0] + d[1] * theta[1]),
            self.vector[1].d_value - (d[1] * theta[0] + d[2] * theta[1]),
        ];
        let direction = apply(solved.inverse, moved);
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

// Power-of-two normalization preserves the significands. Compensate
// the rounded off-diagonal product before testing positive definiteness.
fn scaled_positive(matrix: [f64; 3]) -> Option<([f64; 3], f64, f64)> {
    if !matrix.iter().all(|x| x.is_finite()) { return None; }
    let largest = matrix.into_iter().map(f64::abs).fold(0.0, f64::max);
    let scale = f64::from_bits(largest.to_bits() & (0x7ff_u64 << 52)).max(f64::MIN_POSITIVE);
    let [a, b, c] = matrix.map(|x| x / scale);
    let bb = b * b;
    let det = a.mul_add(c, -bb) - b.mul_add(b, -bb);
    (a > 0.0 && c > 0.0 && det.is_normal() && det > 0.0)
        .then_some(([a, b, c], scale, det))
}

#[derive(Clone, Copy)]
struct PriceSolve {
    theta: [f64; 2],
    inverse: [f64; 3],
    scaled: [f64; 3],
    determinant: f64,
    axis: Option<[f64; 2]>,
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

/// Both sums use the same observations. Accumulate the gain label by
/// label to avoid subtracting two large historical totals in the report.
#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairedLoss {
    labels: u64,
    reference_squared_error: f64,
    candidate_squared_error: f64,
    mean_squared_error_gain: f64,
}

impl PairedLoss {
    fn observe(&mut self, reference: f64, candidate: f64) -> bool {
        let Some(n) = self.labels.checked_add(1) else { return false };
        let a = reference * reference;
        let b = candidate * candidate;
        let gain = (reference - candidate) * (reference + candidate);
        let average = self.mean_squared_error_gain + (gain - self.mean_squared_error_gain) / n as f64;
        let x = self.reference_squared_error + a;
        let y = self.candidate_squared_error + b;
        if ![x, y, average].iter().all(|v| v.is_finite()) { return false; }
        *self = Self { labels: n, reference_squared_error: x, candidate_squared_error: y,
            mean_squared_error_gain: average };
        true
    }
}

/// Fill-weighted origin-to-hold midpoint change of one side's matured labels, paired with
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
    /// Only when both frozen forecasts exist.
    base_vs_corrected: PairedLoss,
    filled_lots_based: u64,
    corrected_based: f64,
    base: f64,
    realized_based: f64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PriceTilt {
    /// Derived solely from accepted statistics. Never store a second
    /// representation of a fit or invalidate it on a refused observation.
    #[serde(skip)]
    fitted: std::sync::OnceLock<(Option<PriceSolve>, TiltFit)>,
    statistics: Statistics,
    forgetting: ForgettingRate,
    recent: VecDeque<Recent>,
    /// Σ|d_s| over the labels, per side.
    response_abs: [f64; 2],
    raw_vs_published: PairedLoss,
    overlap_budget_refusals: u64,
    numeric_refusals: u64,
    markout: [Markout; 2],
}

impl PriceTilt {
    /// One matured label of side `side` (0 own bid, 1 own ask): window
    /// [from, through], filled lots, realized y, frozen corrected forecast
    /// m with its response d at the tilt θ⁰ the forecast applied, and the
    /// base forecast m_base.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn label(
        &mut self, side: usize, from_ns: u64, through_ns: u64,
        matured_ns: u64, budget: usize, filled_lots: u64, realized: f64, corrected: f64,
        response: [f64; 2], applied_tilt: [f64; 2], base: Option<f64>,
    ) -> bool {
        let pseudo = realized - corrected + response[0] * applied_tilt[0] + response[1] * applied_tilt[1];
        if side > 1 || !pseudo.is_finite() || response.iter().any(|value| !value.is_finite()) || through_ns < from_ns {
            return false;
        }
        // A zero fill can be proved before its hypothetical price
        // endpoint. Delayed histories can mature in reverse endpoint order.
        // Keep overlap on exposure time, learning on actual availability.
        if matured_ns < from_ns || self.statistics.last_ns.is_some_and(|last| last > matured_ns) {
            return false;
        }
        let mut statistics = self.statistics;
        let mut forgetting = self.forgetting.clone();
        let rho = statistics.discount(matured_ns, &mut forgetting);
        let mut comparison = self.raw_vs_published;
        let [dx, dy] = response;
        // With unit discount only the derivative changes. The inverse,
        // raw prediction and published fit are still those of this cut.
        let (solved, published) = if rho == 1. {
            self.fitted()
        } else {
            Self::solve_fit(&statistics, self.labels_per_side())
        };
        // Forward errors at the fits formed before this label; η moves by
        // the raw fit's error along its η path (the published fit's error
        // is reported beside it).
        let error = pseudo - solved.map_or(0.0, |v| dx * v.theta[0] + dy * v.theta[1]);
        if let Some(solved) = solved {
            let theta = solved.theta;
            let published = published.tilt;
            let published_error = pseudo - (dx * published[0] + dy * published[1]);
            if !comparison.observe(error, published_error) {
                self.numeric_refusals = self.numeric_refusals.saturating_add(1);
                return false;
            }
            // The error carries the rounding of θ̂ and of the prediction's
            // own sum and difference (γ₃ over |z| + |d₀θ₀| + |d₁θ₁|): within
            // that bound it is no evidence that the relation moved, so it
            // gives η no gradient (a stable relation fitted exactly would
            // otherwise move η on ±ε alone). An unbounded rounding (no
            // finite bound) is treated the same way.
            let significant = statistics.raw_rounding(solved, self.label_count()).is_some_and(|delta| {
                let u = 1.5 * f64::EPSILON;
                let bound = u / (1.0 - u) * (pseudo.abs() + (dx * theta[0]).abs() + (dy * theta[1]).abs())
                    + dx.abs() * delta[0] + dy.abs() * delta[1];
                error.abs() > bound
            });
            if let Some(d_theta) = statistics.d_raw(solved) {
                let direction = dx * d_theta[0] + dy * d_theta[1];
                let loss = |step: f64| {
                    if step == 0.0 { return 0.5 * error * error; }
                    let moved = pseudo - (dx * (theta[0] + step * d_theta[0]) + dy * (theta[1] + step * d_theta[1]));
                    0.5 * moved * moved
                };
                forgetting.learn(PRICE_MEMBER, matured_ns, [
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
        let first = self.recent.partition_point(|held| held.through_ns < from_ns);
        for held in self.recent.range(first..) {
            let kernel = overlap_kernel((from_ns, through_ns), (held.from_ns, held.through_ns));
            if kernel > 0.0 {
                let prior = held.score.map(|value| value * rho);
                meat[0] += 2.0 * kernel * score[0] * prior[0];
                meat[1] += kernel * (score[0] * prior[1] + prior[0] * score[1]);
                meat[2] += 2.0 * kernel * score[1] * prior[1];
            }
        }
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
        let mut markout = self.markout[side];
        markout.labels = markout.labels.saturating_add(1);
        markout.filled_labels = markout.filled_labels.saturating_add(u64::from(filled_lots > 0));
        markout.filled_lots = markout.filled_lots.saturating_add(filled_lots);
        markout.realized += realized;
        markout.corrected += corrected;
        if let Some(base) = base.filter(|x| x.is_finite()) {
            if !markout.base_vs_corrected.observe(realized - base, realized - corrected) {
                self.numeric_refusals = self.numeric_refusals.saturating_add(1);
                return false;
            }
            markout.filled_lots_based = markout.filled_lots_based.saturating_add(filled_lots);
            markout.base += base;
            markout.corrected_based += corrected;
            markout.realized_based += realized;
        }
        let response_abs = [self.response_abs[0] + dx.abs(), self.response_abs[1] + dy.abs()];
        let finite = statistics.information.iter().chain(&statistics.vector)
            .chain(&statistics.side_count).chain([&statistics.count, &statistics.pseudo_square])
            .all(|v| v.value.is_finite() && v.d_value.is_finite())
            && statistics.meat.iter().chain(&response_abs).all(|x| x.is_finite())
            && [markout.realized, markout.corrected, markout.base, markout.corrected_based,
                markout.realized_based].iter().all(|x| x.is_finite());
        if !finite {
            self.numeric_refusals = self.numeric_refusals.saturating_add(1);
            return false;
        }
        // An incomplete overlap matrix would understate uncertainty.
        // Admit the entire update or leave all learned state unchanged.
        let retain = score != [0.; 2];
        if retain && !super::reserve_queue_slot(&mut self.recent, budget) {
            self.overlap_budget_refusals = self.overlap_budget_refusals.saturating_add(1);
            return false;
        }
        if rho != 1.0 {
            for held in &mut self.recent {
                held.score = held.score.map(|value| value * rho);
            }
        }
        if retain {
            let position = self.recent.partition_point(|held| held.through_ns <= through_ns);
            self.recent.insert(position, Recent { from_ns, through_ns, score });
        }
        let identifiable = statistics.side_count[0].value.min(statistics.side_count[1].value);
        forgetting.register(SHARED, PRICE_MEMBER, matured_ns, statistics.count, identifiable);
        let _ = self.fitted.take();
        self.statistics = statistics;
        self.forgetting = forgetting;
        self.raw_vs_published = comparison;
        self.response_abs = response_abs;
        self.markout[side] = markout;
        true
    }

    /// Drop the retained windows no later label can overlap: those ending
    /// before `earliest`, the first window start an open label can have.
    pub(super) fn retire_before(&mut self, earliest: u64) {
        while self.recent.front().is_some_and(|held| held.through_ns < earliest) {
            self.recent.pop_front();
        }
        if self.recent.capacity() / 2 > self.recent.len().max(8) {
            self.recent.shrink_to_fit();
        }
    }

    pub(super) fn labels_per_side(&self) -> [u64; 2] {
        self.markout.each_ref().map(|side| side.labels)
    }

    fn label_count(&self) -> u64 {
        self.markout[0].labels.saturating_add(self.markout[1].labels)
    }

    /// The hierarchical fit (module documentation).
    pub(super) fn fit(&self) -> TiltFit {
        self.fitted().1
    }

    fn fitted(&self) -> (Option<PriceSolve>, TiltFit) {
        *self.fitted.get_or_init(|| Self::solve_fit(&self.statistics, self.labels_per_side()))
    }

    fn solve_fit(statistics: &Statistics, labels: [u64; 2]) -> (Option<PriceSolve>, TiltFit) {
        let Some(solved) = statistics.solve() else { return (None, TiltFit::PUBLIC) };
        (Some(solved), Self::fit_from(statistics, labels, solved))
    }

    fn fit_from(statistics: &Statistics, labels: [u64; 2], solved: PriceSolve) -> TiltFit {
        if labels.contains(&0) { return TiltFit::PUBLIC; }
        let PriceSolve { theta: raw, inverse, .. } = solved;
        let mut fit = TiltFit { raw: Some(raw), ..TiltFit::PUBLIC };
        let covariance = sandwich(inverse, statistics.meat);
        if let Some([x,y]) = solved.axis {
            // Scalar marginal likelihood on the estimable subspace.
            let [a,b] = apply(covariance, [x,y]);
            let variance = x*a + y*b;
            let square = (x*raw[0] + y*raw[1]).powi(2);
            if variance.is_finite() && variance > 0. && square.is_finite() {
                let tau = (square - variance).max(0.);
                fit.between_variance = Some(tau);
                fit.tilt = raw.map(|v| v * (tau / (tau + variance)));
                fit.identified = true;
            }
            return fit;
        }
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
        let Some(tau2) = between_variance(a, values) else { return fit };
        fit.between_variance = Some(tau2);
        let shrunk = [0, 1].map(|i| {
            let scale = tau2.max(values[i]);
            (tau2 / scale) / (tau2 / scale + values[i] / scale) * a[i]
        });
        let tilt = [0, 1].map(|j| vectors[0][j] * shrunk[0] + vectors[1][j] * shrunk[1]);
        if tilt.iter().all(|value| value.is_finite()) {
            fit.tilt = tilt;
            fit.identified = true;
        }
        fit
    }

    pub(super) fn status(&self) -> PriceTiltStatus<'_> {
        PriceTiltStatus {
            fit: self.fit(),
            labels: self.label_count(),
            labels_per_side: self.labels_per_side(),
            retained_windows: self.recent.len(),
            longest_retained_window_ns: self.recent.iter().map(|held| held.through_ns - held.from_ns).max().unwrap_or(0),
            effective_labels: self.statistics.count.value,
            response_abs: self.response_abs,
            forgetting: &self.forgetting,
            raw_vs_published: self.raw_vs_published,
            overlap_budget_refusals: self.overlap_budget_refusals,
            numeric_refusals: self.numeric_refusals,
            retained_bytes: self.recent.capacity().saturating_mul(size_of::<Recent>()),
            learned_through_ns: self.statistics.last_ns,
            markout: &self.markout,
        }
    }
}

#[derive(Serialize)]
pub(super) struct PriceTiltStatus<'a> {
    fit: TiltFit,
    labels: u64,
    labels_per_side: [u64; 2],
    retained_windows: usize,
    longest_retained_window_ns: u64,
    effective_labels: f64,
    response_abs: [f64; 2],
    forgetting: &'a ForgettingRate,
    raw_vs_published: PairedLoss,
    overlap_budget_refusals: u64,
    numeric_refusals: u64,
    retained_bytes: usize,
    learned_through_ns: Option<u64>,
    markout: &'a [Markout; 2],
}

/// Eigenvalues and unit eigenvectors (rows) of the symmetric 2×2 matrix
/// [[a, b], [b, c]].
fn symmetric_eigen([a, b, c]: [f64; 3]) -> Option<([f64; 2], [[f64; 2]; 2])> {
    if ![a, b, c].iter().all(|value| value.is_finite()) {
        return None;
    }
    if b == 0.0 {
        return Some(if a <= c { ([a, c], [[1.0, 0.0], [0.0, 1.0]]) } else { ([c, a], [[0.0, 1.0], [1.0, 0.0]]) });
    }
    let ([a, b, c], scale, det) = scaled_positive([a, b, c])?;
    let half = 0.5 * (a - c);
    let radius = half.hypot(b);
    let high = 0.5 * (a + c) + radius;
    let values = [(det / high) * scale, high * scale];
    // Form the longer column of A - λ_min I and rotate it by 90°.
    let (x, y) = if half >= 0.0 { (radius + half, b) } else { (b, radius - half) };
    let norm = x.hypot(y);
    if norm == 0.0 { return None; }
    let (x, y) = (x / norm, y / norm);
    Some((values, [[-y, x], [x, y]]))
}

/// τ² ≥ 0 maximizing ℓ(t) = −½Σ_i [ln(t + v_i) + a_i²/(t + v_i)]. For
/// t ≥ max a_i² every term of ℓ′ is negative, so the maximum is in
/// [0, max a_i²], at 0 or at a root of the cubic numerator of ℓ′,
/// N(t) = Σ_i (a_i² − v_i − t)(t + v_j)² (j ≠ i); its roots are bracketed
/// between the stationary points of N (a quadratic) and bisected to the
/// last representable step.
fn between_variance(a: [f64; 2], v: [f64; 2]) -> Option<f64> {
    let squares = a.map(|x| x * x);
    if !squares.iter().all(|x| x.is_finite()) { return None; }
    let scale = squares[0].max(squares[1]).max(v[0]).max(v[1]);
    let squares = squares.map(|x| x / scale);
    let v = v.map(|x| x / scale);
    if v.iter().any(|x| !x.is_normal()) { return None; }
    let likelihood = |t: f64| -0.5 * (0..2).map(|i| (t + v[i]).ln() + squares[i] / (t + v[i])).sum::<f64>();
    // Only the sign is needed. Divide out the common squared scale
    // to keep both factors representable near the origin.
    let numerator = |t: f64| {
        let largest = t + v[0].max(v[1]);
        (0..2).map(|i| {
            let weight = (t + v[1-i]) / largest;
            (squares[i] - v[i] - t) * weight * weight
        }).sum::<f64>()
    };
    let upper = squares[0].max(squares[1]);
    if !(upper.is_finite() && upper > 0.0) {
        return Some(0.0);
    }
    // N(t) = −2t³ + B t² + C t + D; N′(t) = −6t² + 2Bt + C.
    let (big_a, big_b) = (squares[0] - v[0], squares[1] - v[1]);
    let b = big_a - 2.0 * v[1] + big_b - 2.0 * v[0];
    let c = 2.0 * big_a * v[1] - v[1] * v[1] + 2.0 * big_b * v[0] - v[0] * v[0];
    let mut points = [0.0, upper, upper, upper];
    let discriminant = 4.0 * b * b + 24.0 * c;
    if discriminant >= 0.0 {
        let root = discriminant.sqrt();
        let far = (2.0 * b + root.copysign(b)) / 12.0;
        let near = if far == 0.0 { 0.0 } else { -c / (6.0 * far) };
        for (slot, stationary) in points[2..].iter_mut().zip([far, near]) {
            if stationary > 0.0 && stationary < upper {
                *slot = stationary;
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
    best.0.is_finite().then_some(best.1 * scale)
}

#[test]
fn price_fit_changes_only_after_an_accepted_observation() {
    let mut prices = PriceTilt::default();
    assert_eq!(prices.fit(), TiltFit::PUBLIC);
    assert!(!prices.label(0, 5, 4, 6, 0, 0, 0., 0., [1., 0.], [0.; 2], None));
    assert!(prices.fitted.get().is_some());
    assert!(prices.label(0, 5, 6, 6, 0, 0, 0., 0., [1., 0.], [0.; 2], None));
    assert!(prices.fitted.get().is_none());
    assert_eq!(prices.labels_per_side(), [1, 0]);
    assert_eq!(prices.fit(), prices.status().fit);
}

#[test]
fn roundoff_in_one_exposure_never_manufactures_a_second_direction() {
    let mut stats = Statistics::default();
    stats.information[0].value = (2.4848380566162336e-14_f64).powi(2);
    stats.information[2].value = 16.;
    stats.vector[0].value = -1e-13;
    stats.vector[1].value = 8.;
    stats.meat[2] = 16.;
    let (solve, fit) = PriceTilt::solve_fit(&stats, [10, 10]);
    assert_eq!(solve.unwrap().theta, [0., 0.5]);
    assert_eq!(fit.tilt, [0., 0.375]);
    assert!(fit.identified);
    stats.information[0].value = 16.;
    stats.information[1].value = 16.;
    stats.vector[0].value = 8.;
    let rotated = stats.solve().unwrap();
    assert!((rotated.theta[0] - 0.25).abs() < 1e-14);
    assert_eq!(rotated.theta[0], rotated.theta[1]);
}
