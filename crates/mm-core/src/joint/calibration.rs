//! Scalar calibration of a frozen base intensity within one condition leaf
//! (final design §3 "公共条件基础", §4 leaf calibration): the primitives the
//! leaf calibration of `control::condition` consumes.
//!
//! In a leaf i the event intensity of channel e is λ_e = c_ie λ⁰_e with the
//! frozen marked QR-Hawkes base law λ⁰ and c_ie = (α_ie + N_ie)/(β_ie + B_ie),
//! the Gamma–Poisson mean of a multiplier with a Gamma(α, β) prior under the
//! conditional Poisson likelihood of a fixed base intensity. N is a count, B
//! an expected count under λ⁰ (dimensionless).
//!
//! * B is the exact integral of λ⁰ over each stay (`exposure_integral`:
//!   μΔ + Σ_jk a_ejk h_jk (1 − e^{−β_k Δ})/β_k for a stay without events),
//!   never λ⁰ at the stay's start times its length.
//! * The prior of a child leaf has the mean m of its parent law and the
//!   shared strength s (α = s m, β = s) identified by the Gamma–Poisson
//!   marginal likelihood across siblings (`shared_strength`); None means
//!   the parent law itself (s → ∞) is kept.
//! * Forgetting of these statistics, when a consumer discounts them, uses
//!   the one block-shared η primitive of `crate::learning`; none is defined
//!   here.
use super::hawkes::{Memory, Parameters};
use crate::Result;

/// The exact base compensator B_e = ∫₀^Δ λ⁰_e ds of a stay of `seconds`
/// without events from memory `memory` and covariates `features`.
pub fn exposure_integral(law: &Parameters, memory: &[Vec<f64>], features: &[f64], seconds: f64) -> Result<Vec<f64>> {
    Memory::from_state(law, 0.0, memory.to_vec())?.compensators(law, features, seconds)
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
/// prior means m_i (each child's parent law):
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

#[cfg(test)]
mod tests {
    use super::*;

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
            tail_start: 3, tail_probability: 0.4, tail_success: 0.3, tail_offset: 0, fit_events: 2.0, fit_tail_events: 1.0,
        };
        let law = Parameters {
            shared_direction: 0.,
            packet_sizes: vec![(1, 1)],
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
