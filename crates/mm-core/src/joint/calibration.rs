//! Scalar calibration of a frozen base intensity within one condition leaf
//! (final design §3 "公共条件基础", §4 leaf calibration).
//!
//! In a leaf i the event intensity of channel e is λ_e = c_ie λ⁰_e with the
//! frozen marked QR-Hawkes base law λ⁰ and
//!
//! ```text
//!   c_ie = (α_ie + N_ie) / (β_ie + B_ie),   B_ie = ∫ λ⁰_e(z_s) ds over the leaf's real exposure
//! ```
//!
//! the Gamma–Poisson mean of a multiplier with a Gamma(α, β) prior under the
//! conditional Poisson likelihood of a fixed base intensity. N is a count, B
//! an expected count under λ⁰ (dimensionless), α in counts and β in base
//! exposure. With forgetting the sums are discounted and c is a discounted
//! statistic, not a static exact posterior.
//!
//! * B is the exact integral of λ⁰ over each stay
//!   (`exposure_integral`: μ Δ + Σ_jk a_ejk h_jk (1 − e^{−β_k Δ})/β_k for a
//!   stay without events), never λ⁰ at the stay's start times its length.
//! * Statistics belong to one frozen base law (`base_sha256`). A new base law
//!   changes every exposure integral: the statistics are not carried
//!   (`CalibrationBlock::rebase`), so no risk integral is mismatched.
//! * A base intensity of zero where events were observed is not calibrated
//!   (the multiplier would be undefined): it is an error asking for the base
//!   law to be repaired, never a multiplier.
//! * α, β come from an explicit declared prior or from the parent leaf. The
//!   parent prior's mean is the parent's statistic *without* the child's own
//!   data (`ParentPrior::prior`), its strength s (β = s, α = s·m) the shared
//!   strength identified by the Gamma–Poisson marginal likelihood across
//!   sibling leaves (`shared_strength`), so no datum is consumed twice in
//!   the mean.
//!
//! Forgetting (one η per parameter block with a common statistical meaning,
//! here the block of one base law's leaf multipliers): over Δt seconds
//! ρ = exp(−ηΔt) and
//!
//! ```text
//!   N' = ρN + n,   ∂N'/∂η = ρ ∂N/∂η − Δt ρ N      (and the same for B)
//! ```
//!
//! The forward log score of each interval's count n over exposure b under the
//! frozen statistics before it is the negative binomial predictive
//! ℓ = ln Γ(a+n) − ln Γ(a) − ln n! + a ln(β'/(β'+b)) + n ln(b/(β'+b)),
//! a = α + N, β' = β + B, with
//! ∂ℓ/∂η = [ψ(a+n) − ψ(a) + ln(β'/(β'+b))] ∂N/∂η + [a/β' − (a+n)/(β'+b)] ∂B/∂η
//! (ψ(a+n) − ψ(a) = Σ_{j<n} 1/(a+j), exact). η takes one Newton step on the
//! discounted squared-score curvature H' = ρH + s² inside the trust region
//! |Δη| ≤ 1/τ, τ the exposure-weighted mean age of the retained exposure
//! (−∂B/∂η / B), the region in which the linear sensitivities hold; η is
//! raised only while the retained exposure exceeds the prior strength (where
//! the prior dominates, the forward score is flat in η and η unidentified).
//! Statistics are never recomputed as if an earlier η had been in force.
use super::hawkes::{Memory, Parameters};
use crate::Result;
use serde::{Deserialize, Serialize};

/// Where a cell's prior comes from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PriorSource {
    /// A prior declared with its source (owner authorization, a published
    /// structural law, a mathematical argument).
    Declared { alpha: f64, beta: f64, source: String },
    /// The parent cell's statistic less this cell's own data, with the
    /// shared strength identified across siblings.
    Parent { parent: usize, strength: f64 },
}

/// Discounted Gamma–Poisson statistics of one (leaf, channel) cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationCell {
    pub prior: PriorSource,
    pub events: f64,
    pub exposure: f64,
    pub events_sensitivity: f64,
    pub exposure_sensitivity: f64,
}

/// One block of cells under one frozen base law with one forgetting rate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationBlock {
    pub base_sha256: String,
    /// Model clock of the last update (s).
    pub clock: f64,
    /// η in 1/s.
    pub rate: f64,
    /// Discounted Σ s² of the forward score along η (s²).
    pub rate_information: f64,
    pub forward_log_score: f64,
    pub cells: Vec<CalibrationCell>,
}

/// One interval's data of one cell: counted events and base exposure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Increment {
    pub cell: usize,
    pub events: u64,
    pub exposure: f64,
}

/// The exact base compensator B_e = ∫₀^Δ λ⁰_e ds of a stay of `seconds`
/// without events from memory `memory` and covariates `features`.
pub fn exposure_integral(law: &Parameters, memory: &[Vec<f64>], features: &[f64], seconds: f64) -> Result<Vec<f64>> {
    Memory::from_state(law, 0.0, memory.to_vec())?.compensators(law, features, seconds)
}

/// ψ(a + n) − ψ(a), exact for an integer n.
fn digamma_rise(a: f64, n: u64) -> f64 {
    (0..n).map(|j| 1.0 / (a + j as f64)).sum()
}

/// ln Γ(a + n) − ln Γ(a): the exact log sum for few events, lgamma beyond.
fn ln_rising(a: f64, n: u64) -> f64 {
    if n < 64 {
        (0..n).map(|j| (a + j as f64).ln()).sum()
    } else {
        libm::lgamma(a + n as f64) - libm::lgamma(a)
    }
}

/// ln of the negative binomial predictive of n events over base exposure b
/// with Gamma(a, β) multiplier, including the −ln n! term.
pub fn predictive_log_probability(a: f64, beta: f64, n: u64, b: f64) -> f64 {
    let n_f = n as f64;
    let mut l = ln_rising(a, n) - libm::lgamma(n_f + 1.0) - a * (b / beta).ln_1p();
    if n > 0 {
        l += n_f * (b.ln() - (beta + b).ln());
    }
    l
}

/// The shared strength s of sibling multipliers c_i ~ Gamma(s m_i, s) with
/// prior means m_i (the parents' statistics without each child's data):
/// the maximizer of the Gamma–Poisson marginal likelihood Σ ln NB(n_i |
/// s m_i, s, b_i). None when the prior means themselves (s → ∞, Poisson)
/// are at least as likely within the rounding of the sums, or fewer than two
/// siblings carry exposure: the parent law is then used unshrunk. The search
/// runs over τ = 1/s on the powers of two 2^−60 … 2^60 (the f64 exponent
/// range relevant to counts) refined by golden section.
pub fn shared_strength(siblings: &[(u64, f64, f64)]) -> Option<f64> {
    if siblings.iter().filter(|(_, b, _)| *b > 0.0).count() < 2
        || siblings.iter().any(|(_, b, m)| !(b.is_finite() && *b >= 0.0 && m.is_finite() && *m > 0.0))
    {
        return None;
    }
    let poisson = |&(n, b, m): &(u64, f64, f64)| {
        let mean = m * b;
        if mean == 0.0 { 0.0 } else { n as f64 * mean.ln() - mean - libm::lgamma(n as f64 + 1.0) }
    };
    let at = |tau: f64| -> f64 {
        siblings.iter().map(|s| {
            if s.1 == 0.0 {
                return 0.0;
            }
            if tau == 0.0 {
                return poisson(s);
            }
            let strength = 1.0 / tau;
            predictive_log_probability(strength * s.2, strength, s.0, s.1)
        }).sum()
    };
    let base = at(0.0);
    let (best, _) = (-60..=60).map(|k| (k, at(2f64.powi(k)))).filter(|(_, v)| v.is_finite())
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    let (mut low, mut high) = (2f64.powi(best - 1).ln(), 2f64.powi(best + 1).ln());
    let ratio = (5f64.sqrt() - 1.0) / 2.0;
    while high - low > f64::EPSILON * high.abs().max(1.0) {
        let (left, right) = (high - ratio * (high - low), low + ratio * (high - low));
        if left >= right {
            break;
        }
        if at(left.exp()) >= at(right.exp()) { high = right } else { low = left }
    }
    let tau = ((low + high) / 2.0).exp();
    let magnitude: f64 = siblings.iter().map(|&(n, b, m)| {
        n as f64 * (m * b).ln().abs() + m * b + libm::lgamma(n as f64 + 1.0)
    }).sum::<f64>().max(1.0);
    (at(tau) - base > 64.0 * f64::EPSILON * magnitude).then_some(1.0 / tau)
}

impl CalibrationCell {
    pub fn new(prior: PriorSource) -> Self {
        Self { prior, events: 0.0, exposure: 0.0, events_sensitivity: 0.0, exposure_sensitivity: 0.0 }
    }
}

impl CalibrationBlock {
    pub fn new(base_sha256: String, clock: f64, priors: Vec<PriorSource>) -> Result<Self> {
        let block = Self {
            base_sha256,
            clock,
            rate: 0.0,
            rate_information: 0.0,
            forward_log_score: 0.0,
            cells: priors.into_iter().map(CalibrationCell::new).collect(),
        };
        block.validate()?;
        Ok(block)
    }

    pub fn validate(&self) -> Result<()> {
        if !self.clock.is_finite() || !(self.rate.is_finite() && self.rate >= 0.0)
            || !(self.rate_information.is_finite() && self.rate_information >= 0.0)
        {
            return Err("invalid calibration block clock or forgetting rate".into());
        }
        for (index, cell) in self.cells.iter().enumerate() {
            if !(cell.events.is_finite() && cell.events >= 0.0 && cell.exposure.is_finite() && cell.exposure >= 0.0)
                || !cell.events_sensitivity.is_finite() || !cell.exposure_sensitivity.is_finite()
            {
                return Err("invalid calibration statistics".into());
            }
            match &cell.prior {
                PriorSource::Declared { alpha, beta, source } => {
                    if !(alpha.is_finite() && *alpha >= 0.0 && beta.is_finite() && *beta >= 0.0) || source.is_empty() {
                        return Err("a declared calibration prior needs finite α, β ≥ 0 and its source".into());
                    }
                }
                PriorSource::Parent { parent, strength } => {
                    if *parent >= index || !(strength.is_finite() && *strength > 0.0) {
                        return Err("a parent prior must name an earlier cell and a positive strength".into());
                    }
                }
            }
        }
        Ok(())
    }

    /// (α, β, ∂α/∂η, ∂β/∂η) of a cell. A parent prior's mean is the parent
    /// multiplier without this cell's data.
    fn prior(&self, index: usize) -> Result<(f64, f64, f64, f64)> {
        let cell = &self.cells[index];
        match &cell.prior {
            PriorSource::Declared { alpha, beta, .. } => Ok((*alpha, *beta, 0.0, 0.0)),
            PriorSource::Parent { parent, strength } => {
                let (pa, pb, dpa, dpb) = self.prior(*parent)?;
                let p = &self.cells[*parent];
                let a = pa + p.events - cell.events;
                let b = pb + p.exposure - cell.exposure;
                let da = dpa + p.events_sensitivity - cell.events_sensitivity;
                let db = dpb + p.exposure_sensitivity - cell.exposure_sensitivity;
                if !(a > 0.0 && b > 0.0) {
                    return Err("Unknown: the parent leaf carries no data beyond the child's".into());
                }
                let mean = a / b;
                let dmean = (da * b - a * db) / (b * b);
                Ok((strength * mean, *strength, strength * dmean, 0.0))
            }
        }
    }

    /// c = (α + N)/(β + B) of a cell.
    pub fn multiplier(&self, cell: usize) -> Result<f64> {
        let (alpha, beta, _, _) = self.prior(cell)?;
        let c = self.cells.get(cell).ok_or("unknown calibration cell")?;
        let denominator = beta + c.exposure;
        if !(denominator > 0.0) {
            return Err("Unknown: the calibration cell has neither prior strength nor exposure".into());
        }
        Ok((alpha + c.events) / denominator)
    }

    /// A new frozen base law: statistics measured with another law's
    /// exposure integrals are dropped, η and its curvature are kept (they
    /// describe the market's time variation, not the base law).
    pub fn rebase(&mut self, base_sha256: String, clock: f64) {
        self.base_sha256 = base_sha256;
        self.clock = clock;
        for cell in &mut self.cells {
            cell.events = 0.0;
            cell.exposure = 0.0;
            cell.events_sensitivity = 0.0;
            cell.exposure_sensitivity = 0.0;
        }
    }

    /// One covered interval ending at `end` (model clock, s) with each
    /// cell's events and base exposure. Scores the interval under the frozen
    /// statistics before it, discounts, adds the data and takes the η step.
    pub fn observe(&mut self, base_sha256: &str, end: f64, increments: &[Increment]) -> Result<()> {
        if base_sha256 != self.base_sha256 {
            return Err("calibration data under another base law; rebase first".into());
        }
        if !(end.is_finite() && end >= self.clock) {
            return Err("calibration interval ends before the block clock".into());
        }
        for increment in increments {
            if increment.cell >= self.cells.len() || !(increment.exposure.is_finite() && increment.exposure >= 0.0) {
                return Err("invalid calibration increment".into());
            }
            if increment.exposure == 0.0 && increment.events > 0 {
                return Err("Unknown: events observed where the base intensity is zero; repair the base law".into());
            }
        }
        // Frozen forward score and its η-derivative.
        let (mut score, mut log_score) = (0.0, 0.0);
        for increment in increments {
            if increment.exposure == 0.0 {
                continue;
            }
            let (alpha, beta, dalpha, dbeta) = self.prior(increment.cell)?;
            let cell = &self.cells[increment.cell];
            let a = alpha + cell.events;
            let b = beta + cell.exposure;
            if !(a > 0.0 && b > 0.0) {
                continue; // nothing to predict with: no score, no η information
            }
            let (n, x) = (increment.events, increment.exposure);
            log_score += predictive_log_probability(a, b, n, x);
            let da = dalpha + cell.events_sensitivity;
            let db = dbeta + cell.exposure_sensitivity;
            score += (digamma_rise(a, n) - (x / b).ln_1p()) * da + (a / b - (a + n as f64) / (b + x)) * db;
        }
        // Discount and add.
        let dt = end - self.clock;
        let rho = (-self.rate * dt).exp();
        for cell in &mut self.cells {
            cell.events_sensitivity = rho * cell.events_sensitivity - dt * rho * cell.events;
            cell.exposure_sensitivity = rho * cell.exposure_sensitivity - dt * rho * cell.exposure;
            cell.events *= rho;
            cell.exposure *= rho;
        }
        for increment in increments {
            let cell = &mut self.cells[increment.cell];
            cell.events += increment.events as f64;
            cell.exposure += increment.exposure;
        }
        self.clock = end;
        self.forward_log_score += log_score;
        self.rate_information = rho * self.rate_information + score * score;
        // Newton step on η within the trust region of the oldest retained
        // exposure's mean age.
        let age = self.cells.iter()
            .filter(|cell| cell.exposure > 0.0)
            .map(|cell| -cell.exposure_sensitivity / cell.exposure)
            .fold(0.0, f64::max);
        if self.rate_information > 0.0 && age > 0.0 {
            let prior_strength: f64 = (0..self.cells.len()).map(|i| self.prior(i).map_or(0.0, |p| p.1)).sum();
            let retained: f64 = self.cells.iter().map(|cell| cell.exposure).sum();
            let upper = if retained > prior_strength { 1.0 / age } else { 0.0 };
            let step = (score / self.rate_information).clamp(-1.0 / age, upper);
            self.rate = (self.rate + step).max(0.0);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(alpha: f64, beta: f64) -> PriorSource {
        PriorSource::Declared { alpha, beta, source: "test fixture".into() }
    }

    /// c = (α + N)/(β + B) without forgetting.
    #[test]
    fn multiplier_is_the_gamma_poisson_mean() {
        let mut block = CalibrationBlock::new("a".repeat(64), 0.0, vec![declared(2.0, 4.0)]).unwrap();
        block.observe(&"a".repeat(64), 1.0, &[Increment { cell: 0, events: 6, exposure: 3.0 }]).unwrap();
        assert!((block.multiplier(0).unwrap() - 8.0 / 7.0).abs() < 1e-15);
        // Another base law's data is refused until rebased, and rebasing
        // drops the old exposure.
        assert!(block.observe(&"b".repeat(64), 2.0, &[]).is_err());
        block.rebase("b".repeat(64), 2.0);
        assert!((block.multiplier(0).unwrap() - 0.5).abs() < 1e-15);
    }

    /// Events where the base law has no intensity are not calibrated.
    #[test]
    fn zero_base_with_events_is_an_error() {
        let mut block = CalibrationBlock::new("a".repeat(64), 0.0, vec![declared(1.0, 1.0)]).unwrap();
        assert!(block.observe(&"a".repeat(64), 1.0, &[Increment { cell: 0, events: 1, exposure: 0.0 }]).is_err());
    }

    /// A parent prior uses the parent's data without the child's: siblings
    /// with exposure 10 and counts 30 and 10 under a parent that holds both.
    #[test]
    fn a_parent_prior_excludes_the_childs_own_data() {
        let priors = vec![declared(1.0, 1.0), PriorSource::Parent { parent: 0, strength: 5.0 },
            PriorSource::Parent { parent: 0, strength: 5.0 }];
        let mut block = CalibrationBlock::new("a".repeat(64), 0.0, priors).unwrap();
        block.observe(&"a".repeat(64), 1.0, &[
            Increment { cell: 0, events: 40, exposure: 20.0 },
            Increment { cell: 1, events: 30, exposure: 10.0 },
            Increment { cell: 2, events: 10, exposure: 10.0 },
        ]).unwrap();
        // Child 1: prior mean (1 + 10)/(1 + 10) = 1, α = 5, β = 5:
        // c = (5 + 30)/(5 + 10).
        assert!((block.multiplier(1).unwrap() - 35.0 / 15.0).abs() < 1e-14);
        // Child 2: prior mean (1 + 30)/(1 + 10), c = (5·31/11 + 10)/(5 + 10).
        assert!((block.multiplier(2).unwrap() - (5.0 * 31.0 / 11.0 + 10.0) / 15.0).abs() < 1e-14);
    }

    /// The η-derivative of the discounted sums matches a finite difference
    /// of the same recursion at a fixed η.
    #[test]
    fn sensitivities_match_the_recursion() {
        let run = |rate: f64| {
            let mut block = CalibrationBlock::new("a".repeat(64), 0.0, vec![declared(1.0, 1.0)]).unwrap();
            block.rate = rate;
            for (t, n, b) in [(1.0, 3, 2.0), (2.5, 1, 1.5), (4.0, 5, 2.5)] {
                let rate = block.rate;
                block.observe(&"a".repeat(64), t, &[Increment { cell: 0, events: n, exposure: b }]).unwrap();
                block.rate = rate; // hold η fixed along the stream
            }
            block
        };
        let (eta, h) = (0.3, 1e-6);
        let (mid, up, down) = (run(eta), run(eta + h), run(eta - h));
        let fd = (up.cells[0].exposure - down.cells[0].exposure) / (2.0 * h);
        assert!((mid.cells[0].exposure_sensitivity - fd).abs() < 1e-6);
        let fd = (up.cells[0].events - down.cells[0].events) / (2.0 * h);
        assert!((mid.cells[0].events_sensitivity - fd).abs() < 1e-6);
    }

    /// The predictive is a probability law over n.
    #[test]
    fn predictive_sums_to_one() {
        let total: f64 = (0..400).map(|n| predictive_log_probability(2.5, 1.5, n, 3.0).exp()).sum();
        assert!((total - 1.0).abs() < 1e-12);
    }

    /// Heterogeneous siblings identify a finite strength; identical rates
    /// equal to the prior means do not.
    #[test]
    fn shared_strength_is_identified_only_by_dispersion() {
        assert!(shared_strength(&[(40, 10.0, 1.0), (2, 10.0, 1.0), (25, 10.0, 1.0), (1, 10.0, 1.0)]).is_some());
        assert!(shared_strength(&[(10, 10.0, 1.0), (10, 10.0, 1.0), (10, 10.0, 1.0)]).is_none());
    }

    /// The exposure integral is the closed-form compensator
    /// μΔ + a h (1 − e^{−βΔ})/β, not λ⁰(start)·Δ.
    #[test]
    fn exposure_integrates_the_decaying_memory() {
        use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkLaw};
        let marks = MarkLaw {
            bins: vec![MarkBin { lower: 1, upper: 2, offset: 0, probability: 0.6 }],
            tail_start: 3, tail_probability: 0.4, tail_success: 0.3, tail_offset: 0,
        };
        let law = Parameters {
            beta: vec![2.0],
            excitation: vec![vec![vec![0.5]]],
            channels: vec![Channel { kind: EventKind::ConsumeBid, cap: 1.0, weights: vec![0.0], mark_scale: 4.0, marks }],
        };
        let (h, seconds) = (4.0, 0.8);
        let b = exposure_integral(&law, &[vec![h]], &[0.0], seconds).unwrap();
        let exact = 0.5 * seconds + 0.5 * h * (1.0 - (-2.0f64 * seconds).exp()) / 2.0;
        assert!((b[0] - exact).abs() < 1e-14);
        assert!(b[0] < (0.5 + 0.5 * h) * seconds);
    }
}
