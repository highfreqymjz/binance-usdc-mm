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
    Memory::stay_compensators(law, memory, features, seconds)
}

/// log((a)_n / a^n). Subtracting two large lgamma values can lose
/// every digit when a+n rounds to a. For large a use the difference
/// of Stirling expansions with log1p. At a >= 16 the first omitted
/// term, 691/(360360 a^11), is below binary64 unit roundoff.
fn log_rising_ratio(a: f64, n: u64) -> f64 {
    if n < 64 {
        return (0..n).map(|j| (j as f64 / a).ln_1p()).sum();
    }
    let count = n as f64;
    if a < 16.0 {
        return libm::lgamma(a + count) - libm::lgamma(a) - count * a.ln();
    }
    let correction = |x: f64| {
        let inv = x.recip();
        let z = inv * inv;
        inv * (1.0 / 12.0 + z * (-1.0 / 360.0 + z * (1.0 / 1260.0
            + z * (-1.0 / 1680.0 + z / 1188.0))))
    };
    (a + count - 0.5).mul_add((count / a).ln_1p(), -count)
        + (correction(a + count) - correction(a))
}

/// Log predictive probability for the frozen Gamma–Poisson clock.
fn predictive_log_probability(a: f64, beta: f64, n: u64, b: f64) -> f64 {
    let count = n as f64;
    let offset = (b / beta).ln_1p();
    let zero = -a * offset;
    if n == 0 { return zero; }
    log_rising_ratio(a, n) + count * ((a / beta).ln() + b.ln() - offset)
        + zero - libm::lgamma(count + 1.0)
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
        if n == 0 { -mean } else { n as f64 * mean.ln() - mean - libm::lgamma(n as f64 + 1.0) }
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
        if n == 0 { m * b } else { n as f64 * (m * b).ln().abs() + m * b + libm::lgamma(n as f64 + 1.0) }
    }).sum::<f64>().max(1.0);
    (at(tau) - base > 64.0 * f64::EPSILON * magnitude).then_some(1.0 / tau)
}
