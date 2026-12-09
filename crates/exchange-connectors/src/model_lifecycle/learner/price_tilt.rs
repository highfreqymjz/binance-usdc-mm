//! The private conditional price response (final design §3 price, §5.4,
//! §6.3; #409 A6): the window-level fit of the support-preserving tilt θ
//! of the joint trade-mark law (`mm_core::control::forecast::tilt_fill_marks`)
//! against matured private labels and their frozen exposure response.
//!
//! Label k (one order of one actual decision, its step from the cut to the
//! first print or touch shift, ΔM to the frozen common endpoint): realized
//! y_k = F_k·ΔM_k, zero for a matured zero fill (a real zero, not a
//! missing label; interrupted or immature labels never reach here). Its
//! frozen forecast under the law in force, tilted at θ⁰_k, is
//! m_k = E_{θ⁰}[F·ΔM] with the exact window response d_k = ∂m_k/∂θ at θ⁰
//! (`StepForecast::lot_mark_sensitivity`, the signed block system of §5.4
//! propagated over the whole window, not a per-event jump target). To first
//! order m_k(θ) = m_k + d_kᵀ(θ − θ⁰_k), so the pseudo-observation
//! z_k = y_k − m_k + d_kᵀθ⁰_k satisfies z_k ≈ d_kᵀθ + ε_k whichever θ⁰ each
//! label was frozen under.
//!
//! Dependence: labels whose windows [cut, endpoint] overlap share one
//! public price path and are not replications. A maximal chain of
//! overlapping labels (either side) is one block b with Z_b = Σ z_k,
//! D_b = Σ d_k and one independent error of common variance σ². The
//! block statistics are discounted, ρ = exp(−η Δt):
//! I = Σρ D Dᵀ, h = Σρ D Z, q = Σρ Z², n = Σρ, with ∂η of each by the same
//! recursion (∂I′ = ρ(∂I − Δt I)); η is the price block's own
//! (`Forgetting`), moved by each new block's forward error before it is
//! taken: e = Z_b − D_bᵀθ̂, ∂e/∂η = −D_bᵀ I⁻¹(∂h − ∂I θ̂).
//!
//! Hierarchical shrinkage (final design §3): θ̂ = I⁻¹h is the residual
//! mean with covariance V = σ² I⁻¹, σ² = (q − hᵀθ̂)/(n − 2). With
//! θ ~ N(0, τ² 𝟙) around the public law (θ = 0) and V = U diag(v) Uᵀ,
//! a = Uᵀθ̂, the published tilt is U diag(τ²/(τ² + v_i)) a — per
//! eigen-direction δ̂ = τ²/(τ² + v)·r̄ — with τ² maximizing the marginal
//! likelihood −½Σ[ln(τ² + v_i) + a_i²/(τ² + v_i)]. It is identified only
//! when I is positive definite (both sides carry window response) and the
//! blocks leave degrees of freedom for σ² (n > 2); otherwise the public law
//! is kept (θ = 0) and the fit says so: no number of own fills is a gate,
//! and nothing is extrapolated.
use super::private_calibration::Forgetting;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// One block of overlapping label windows.
#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TiltBlock {
    from_ns: u64,
    through_ns: u64,
    labels: u64,
    /// Labels per side (own bid, own ask) in the block.
    sides: [u64; 2],
    /// Σ z_k, lots × ticks.
    pseudo: f64,
    /// Σ d_k, lots² × ticks².
    response: [f64; 2],
    /// Σ (y − m) under the base (public, θ = 0) and the installed law.
    base_error: f64,
    corrected_error: f64,
}

/// Discounted block statistics and their η-derivatives.
#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Statistics {
    /// I₀₀, I₀₁, I₁₁.
    information: [f64; 3],
    vector: [f64; 2],
    squares: f64,
    count: f64,
    d_information: [f64; 3],
    d_vector: [f64; 2],
    d_squares: f64,
    d_count: f64,
    last_ns: Option<u64>,
}

impl Statistics {
    fn discount(&mut self, now_ns: u64, eta: f64) {
        if let Some(last) = self.last_ns
            && now_ns > last
        {
            let seconds = (now_ns - last) as f64 / 1e9;
            let rho = (-eta * seconds).exp();
            if rho.is_finite() {
                for i in 0..3 {
                    self.d_information[i] = rho * (self.d_information[i] - seconds * self.information[i]);
                    self.information[i] *= rho;
                }
                for i in 0..2 {
                    self.d_vector[i] = rho * (self.d_vector[i] - seconds * self.vector[i]);
                    self.vector[i] *= rho;
                }
                self.d_squares = rho * (self.d_squares - seconds * self.squares);
                self.squares *= rho;
                self.d_count = rho * (self.d_count - seconds * self.count);
                self.count *= rho;
            }
        }
        self.last_ns = Some(self.last_ns.map_or(now_ns, |last| last.max(now_ns)));
    }

    /// I⁻¹ when I is positive definite.
    fn inverse(&self) -> Option<[f64; 3]> {
        let [a, b, c] = self.information;
        let determinant = a * c - b * b;
        (a > 0.0 && c > 0.0 && determinant > 0.0 && determinant.is_finite())
            .then(|| [c / determinant, -b / determinant, a / determinant])
    }

    fn raw(&self) -> Option<[f64; 2]> {
        let inverse = self.inverse()?;
        let theta = apply(inverse, self.vector);
        theta.iter().all(|value| value.is_finite()).then_some(theta)
    }
}

fn apply([a, b, c]: [f64; 3], [x, y]: [f64; 2]) -> [f64; 2] {
    [a * x + b * y, b * x + c * y]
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
    /// σ² of a block's pseudo-observation, (lots × ticks)².
    pub block_variance: Option<f64>,
    /// τ² by marginal likelihood.
    pub between_variance: Option<f64>,
    /// Eigenvalues v of V = σ² I⁻¹.
    pub residual_variance: Option<[f64; 2]>,
}

impl TiltFit {
    const PUBLIC: Self = Self {
        tilt: [0.0; 2], identified: false, raw: None, block_variance: None,
        between_variance: None, residual_variance: None,
    };
}

/// Fill-conditional markout of one side's matured labels, paired with
/// their frozen forecasts (the report's data; its format is A4's): sums of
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
    forgetting: Forgetting,
    pending: VecDeque<TiltBlock>,
    labels: u64,
    blocks: u64,
    blocks_per_side: [u64; 2],
    /// Σ over closed blocks of (Σ y − m)² under the base and the installed
    /// law: the forward comparison on the same matured blocks.
    squared_error_base: f64,
    squared_error_corrected: f64,
    /// Σ e² of each block's forward error at the fit formed before it.
    squared_error_fit: f64,
    markout: [Markout; 2],
}

impl PriceTilt {
    /// One matured label of side `side` (0 own bid, 1 own ask): window
    /// [from, through], realized y, frozen corrected forecast m with its
    /// response d at the frozen tilt θ⁰, and the base forecast m_base.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn label(
        &mut self, side: usize, from_ns: u64, through_ns: u64, filled_lots: u64, realized: f64, corrected: f64,
        response: [f64; 2], frozen_tilt: [f64; 2], base: Option<f64>,
    ) -> bool {
        let pseudo = realized - corrected + response[0] * frozen_tilt[0] + response[1] * frozen_tilt[1];
        if side > 1 || !pseudo.is_finite() || response.iter().any(|value| !value.is_finite()) || through_ns < from_ns {
            return false;
        }
        let mut sides = [0; 2];
        sides[side] = 1;
        let base_error = base.map_or(0.0, |base| realized - base);
        self.insert(TiltBlock {
            from_ns, through_ns, labels: 1, sides, pseudo, response,
            base_error: if base_error.is_finite() { base_error } else { 0.0 },
            corrected_error: realized - corrected,
        });
        self.labels = self.labels.saturating_add(1);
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


    fn insert(&mut self, mut block: TiltBlock) {
        let first = self.pending.partition_point(|held| held.through_ns < block.from_ns);
        let mut end = first;
        while let Some(held) = self.pending.get(end).filter(|held| held.from_ns <= block.through_ns) {
            block.from_ns = block.from_ns.min(held.from_ns);
            block.through_ns = block.through_ns.max(held.through_ns);
            block.labels += held.labels;
            for side in 0..2 {
                block.sides[side] += held.sides[side];
                block.response[side] += held.response[side];
            }
            block.pseudo += held.pseudo;
            block.base_error += held.base_error;
            block.corrected_error += held.corrected_error;
            end += 1;
        }
        self.pending.drain(first..end);
        self.pending.insert(first, block);
    }

    /// Close the blocks no immature label can still join: those ending
    /// before `earliest`, the first window start an open label can have.
    pub(super) fn close_before(&mut self, earliest: u64) {
        while self.pending.front().is_some_and(|block| block.through_ns < earliest) {
            let block = self.pending.pop_front().expect("ready tilt block");
            self.close(block);
        }
    }

    fn close(&mut self, block: TiltBlock) {
        self.statistics.discount(block.through_ns, self.forgetting.per_second());
        let [dx, dy] = block.response;
        // The block's forward error at the fit formed before it, and its
        // direction in η.
        if let (Some(theta), Some(inverse)) = (self.statistics.raw(), self.statistics.inverse()) {
            let error = block.pseudo - (dx * theta[0] + dy * theta[1]);
            let d_info = self.statistics.d_information;
            let moved = [
                self.statistics.d_vector[0] - (d_info[0] * theta[0] + d_info[1] * theta[1]),
                self.statistics.d_vector[1] - (d_info[1] * theta[0] + d_info[2] * theta[1]),
            ];
            let d_theta = apply(inverse, moved);
            let direction = dx * d_theta[0] + dy * d_theta[1];
            if error.is_finite() && direction.is_finite() {
                self.forgetting.learn(error * direction, direction * direction);
                self.squared_error_fit += error * error;
            }
        }
        let statistics = &mut self.statistics;
        statistics.information[0] += dx * dx;
        statistics.information[1] += dx * dy;
        statistics.information[2] += dy * dy;
        statistics.vector[0] += dx * block.pseudo;
        statistics.vector[1] += dy * block.pseudo;
        statistics.squares += block.pseudo * block.pseudo;
        statistics.count += 1.0;
        self.blocks = self.blocks.saturating_add(1);
        for side in 0..2 {
            self.blocks_per_side[side] = self.blocks_per_side[side].saturating_add(u64::from(block.sides[side] > 0));
        }
        self.squared_error_base += block.base_error * block.base_error;
        self.squared_error_corrected += block.corrected_error * block.corrected_error;
    }

    pub(super) fn blocks_per_side(&self) -> [u64; 2] {
        self.blocks_per_side
    }

    #[cfg(test)]
    pub(super) fn open_blocks(&self) -> usize {
        self.pending.len()
    }

    #[cfg(test)]
    pub(super) fn forgetting(&self) -> &Forgetting {
        &self.forgetting
    }

    /// The hierarchical fit of the closed blocks (module documentation).
    pub(super) fn fit(&self) -> TiltFit {
        let statistics = &self.statistics;
        // Both sides must carry labels: a positive definite I from one
        // side's cross responses alone would extrapolate the other side.
        if self.blocks_per_side.contains(&0) {
            return TiltFit::PUBLIC;
        }
        let (Some(raw), Some(inverse)) = (statistics.raw(), statistics.inverse()) else {
            return TiltFit::PUBLIC;
        };
        let freedom = statistics.count - 2.0;
        let residual = statistics.squares - (statistics.vector[0] * raw[0] + statistics.vector[1] * raw[1]);
        let mut fit = TiltFit { raw: Some(raw), ..TiltFit::PUBLIC };
        if !(freedom > 0.0 && residual.is_finite() && residual > 0.0) {
            return fit;
        }
        let sigma2 = residual / freedom;
        fit.block_variance = Some(sigma2);
        let covariance = inverse.map(|value| sigma2 * value);
        let Some((values, vectors)) = symmetric_eigen(covariance) else {
            return fit;
        };
        if values.iter().any(|value| !(value.is_finite() && *value > 0.0)) {
            return fit;
        }
        fit.residual_variance = Some(values);
        // a = Uᵀθ̂ with the columns of `vectors` the eigenvectors.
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
            blocks: self.blocks,
            blocks_per_side: self.blocks_per_side,
            open_blocks: self.pending.len(),
            effective_blocks: self.statistics.count,
            forgetting_per_second: self.forgetting.per_second(),
            squared_error_base: self.squared_error_base,
            squared_error_corrected: self.squared_error_corrected,
            squared_error_fit: self.squared_error_fit,
            markout: self.markout,
        }
    }
}

#[derive(Serialize)]
pub(super) struct PriceTiltStatus {
    fit: TiltFit,
    labels: u64,
    blocks: u64,
    blocks_per_side: [u64; 2],
    open_blocks: usize,
    effective_blocks: f64,
    forgetting_per_second: f64,
    squared_error_base: f64,
    squared_error_corrected: f64,
    squared_error_fit: f64,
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
        let (n_low, n_high) = (numerator(low), numerator(high));
        if !(n_low > 0.0 && n_high < 0.0) {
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

    fn block(from: u64, through: u64, response: [f64; 2], pseudo: f64) -> TiltBlock {
        let side = usize::from(response[1].abs() > response[0].abs());
        let mut sides = [0; 2];
        sides[side] = 1;
        TiltBlock { from_ns: from, through_ns: through, labels: 1, sides, pseudo, response, base_error: 0.0, corrected_error: 0.0 }
    }

    /// One-dimensional check: with v the variance of the residual mean and
    /// a² > v the maximum is τ² = a² − v, otherwise 0 (δ̂ = τ²/(τ²+v)·r̄).
    #[test]
    fn between_variance_is_the_marginal_likelihood_maximum() {
        let t = between_variance([2.0, 2.0], [1.0, 1.0]);
        assert!((t - 3.0).abs() < 1e-9, "{t}");
        assert_eq!(between_variance([0.1, -0.1], [1.0, 1.0]), 0.0);
        // Unequal groups: the root of N(t) is a stationary point of ℓ and
        // beats t = 0.
        let (a, v) = ([3.0, 0.5], [1.0, 0.25]);
        let t = between_variance(a, v);
        let l = |t: f64| -0.5 * (0..2).map(|i| (t + v[i]).ln() + a[i] * a[i] / (t + v[i])).sum::<f64>();
        assert!(t > 0.0 && l(t) >= l(0.0) && l(t) >= l(t * 1.01) && l(t) >= l(t * 0.99), "{t}");
    }

    /// Overlapping windows form one block; disjoint ones stay apart.
    #[test]
    fn overlapping_label_windows_are_one_block() {
        let mut tilt = PriceTilt::default();
        assert!(tilt.label(0, 0, 10, 1, 1.0, 0.0, [1.0, 0.0], [0.0; 2], Some(0.0)));
        assert!(tilt.label(1, 5, 20, 0, 0.0, 0.5, [0.0, 1.0], [0.0; 2], None));
        assert!(tilt.label(0, 30, 40, 0, 0.0, 0.0, [1.0, 0.0], [0.0; 2], None));
        assert_eq!(tilt.open_blocks(), 2);
        tilt.close_before(25);
        assert_eq!((tilt.blocks, tilt.blocks_per_side), (1, [1, 1]));
        tilt.close_before(u64::MAX);
        assert_eq!((tilt.blocks, tilt.blocks_per_side), (2, [2, 1]));
    }

    /// Labels frozen under a non-zero tilt enter through z = y − m + dᵀθ⁰:
    /// noiseless labels generated at θ* = (0.3, −0.2) from different θ⁰
    /// recover θ* in the raw fit.
    #[test]
    fn labels_frozen_under_different_tilts_recover_the_same_parameter() {
        let truth = [0.3, -0.2];
        let mut tilt = PriceTilt::default();
        let responses = [[1.0, 0.1], [0.2, 2.0], [1.5, -0.4], [0.7, 0.9], [2.0, 0.3]];
        for (k, response) in responses.iter().enumerate() {
            let frozen = [0.1 * k as f64, -0.05 * k as f64];
            let corrected = 0.4 * k as f64;
            // y = m + dᵀ(θ* − θ⁰) to first order.
            let realized = corrected + response[0] * (truth[0] - frozen[0]) + response[1] * (truth[1] - frozen[1]);
            let at = 100 * k as u64;
            assert!(tilt.label(k % 2, at, at + 10, 1, realized, corrected, *response, frozen, None));
        }
        tilt.close_before(u64::MAX);
        let raw = tilt.fit().raw.unwrap();
        assert!((raw[0] - truth[0]).abs() < 1e-9 && (raw[1] - truth[1]).abs() < 1e-9, "{raw:?}");
    }

    /// The published tilt is the public law until identified, and shrinks
    /// each eigen-direction by τ²/(τ²+v).
    #[test]
    fn the_tilt_is_public_until_identified_then_shrunk() {
        let mut tilt = PriceTilt::default();
        tilt.close(block(0, 1, [1.0, 0.0], 1.0));
        assert_eq!(tilt.fit().tilt, [0.0; 2]);
        assert!(!tilt.fit().identified);
        let pseudo = [1.0, 0.8, 1.2, 0.9, 1.1, -0.5, -0.4, -0.6];
        for (k, z) in pseudo.iter().enumerate() {
            let response = if k < 5 { [1.0, 0.0] } else { [0.0, 1.0] };
            tilt.close(block(10 * k as u64 + 10, 10 * k as u64 + 11, response, *z));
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
            let at = k * 1_000_000_000;
            let truth = if k < 20 { [0.5, -0.5] } else { [-0.5, 0.5] };
            let z = |t: [f64; 2]| response[0] * t[0] + response[1] * t[1];
            stable.close(block(at, at + 1, response, z([0.5, -0.5])));
            shifting.close(block(at, at + 1, response, z(truth)));
        }
        assert_eq!(stable.forgetting().per_second(), 0.0);
        assert!(shifting.forgetting().per_second() > 0.0);
    }
}
