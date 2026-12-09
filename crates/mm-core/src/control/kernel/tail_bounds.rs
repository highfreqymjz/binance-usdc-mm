//! Certified bounds for the unread suffix of a joint economic path (#407
//! A1, final design §7 step 5): the probability of an unread state is
//! kept, and its remaining economic contribution is priced on an actual
//! support instead of being dropped, renormalized or settled early.
//!
//! Two supports are used here.
//!
//! * The economic price X of the review lies in the declared market support
//!   of the installed model: every BBO lies inside the venue price band of
//!   the Official Mark then in force, the Official Mark lies in the priced
//!   valuation domain, and the spread is at most the model's maximum spread.
//!   This is a structural support of the valuation, the same kind as the
//!   Official Mark domain the Funding and margin bounds already use. Without
//!   a venue price band there is no finite X support, and the dependent
//!   bound is Unknown.
//! * The expected number of public events on the suffix is bounded through
//!   the dominating branching matrix of the marked QR-Hawkes law (final
//!   design §3, "首达时钟与复核时钟"): the baseline is at most its cap, every
//!   mark gain lies in [0, 1], so K̄_ij = Σ_k A_ijk dominates the expected
//!   offspring matrix. A certified weighted norm ‖K̄‖_v ≤ c < 1 then bounds
//!   E[N] ≤ 1ᵀ(I − K̄)⁻¹(cap·τ + m₀) with m₀ the expected direct offspring of
//!   the memory at the start of the suffix. Touch shifts use their constant
//!   published rates. Without the certificate the bound is Unknown.
use super::{Interval, Result};
use crate::joint::hawkes::Parameters;

/// Twice native price atoms (the `EconomicPrice` coordinate), inclusive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EconomicPriceSupport {
    pub lower2: i128,
    pub upper2: i128,
}

impl EconomicPriceSupport {
    /// The declared X support over a review: venue band around the priced
    /// Official Mark domain, widened by half the model's maximum spread on
    /// the side the band leaves open.
    pub(crate) fn from_cut(
        cut: &crate::control::select::ControlInputs<'_>,
        maximum_spread_ticks: i64,
    ) -> Result<Self> {
        let band = cut.contract.price_band.as_ref()
            .ok_or("Unknown: no venue price band bounds the economic price support")?;
        if cut.tick_atoms <= 0 || maximum_spread_ticks <= 0 {
            return Err("invalid economic price support inputs".into());
        }
        cut.mark_domain_ticks.validate()?;
        let tick = i128::from(cut.tick_atoms);
        let lowest_mark = (cut.mark_domain_ticks.lower.floor() as i128).max(1)
            .checked_mul(tick).ok_or("economic price support overflow")?;
        let highest_mark = (cut.mark_domain_ticks.upper.ceil() as i128)
            .checked_mul(tick).ok_or("economic price support overflow")?;
        if !cut.mark_domain_ticks.lower.is_finite() || !cut.mark_domain_ticks.upper.is_finite()
            || highest_mark < lowest_mark
        {
            return Err("invalid Official Mark domain for the economic price support".into());
        }
        let as_mark = |atoms: i128| i64::try_from(atoms).map_err(|_| "economic price support Mark overflow");
        // The band is monotone in the Mark: its least ask is lowest at the
        // lowest Mark and its greatest bid highest at the highest Mark.
        let [minimum_ask, _] = band.quote_bounds(as_mark(lowest_mark)?, 0)?;
        let [_, maximum_bid] = band.quote_bounds(as_mark(highest_mark)?, 0)?;
        let spread = i128::from(maximum_spread_ticks).checked_mul(tick)
            .ok_or("economic price support spread overflow")?;
        // bid + ask = 2·ask − s ≥ 2·minimum_ask − s, and = 2·bid + s ≤ 2·maximum_bid + s.
        let lower2 = minimum_ask.checked_mul(2).and_then(|value| value.checked_sub(spread))
            .ok_or("economic price support overflow")?.max(2);
        let upper2 = maximum_bid.checked_mul(2).and_then(|value| value.checked_add(spread))
            .ok_or("economic price support overflow")?;
        if upper2 < lower2 {
            return Err("Unknown: the venue band leaves no economic price support".into());
        }
        Ok(Self { lower2, upper2 })
    }

    pub(crate) fn contains2(self, price2: i128) -> bool {
        self.lower2 <= price2 && price2 <= self.upper2
    }

    /// Largest single change of X inside the support, twice atoms.
    pub(crate) fn width2(self) -> i128 {
        self.upper2 - self.lower2
    }
}

/// Expected number of public events on a suffix of `seconds`, starting
/// from the memory enclosure `memory` (channel-major, h[channel][basis]).
pub(crate) fn expected_public_events_upper(
    p: &Parameters,
    shift_rates: [f64; 2],
    memory: &[Interval],
    seconds: Interval,
) -> Result<f64> {
    let channels = p.channels.len();
    let basis = p.beta.len();
    seconds.validate()?;
    if seconds.lower < 0.0 || memory.len() != channels.saturating_mul(basis)
        || p.excitation.len() != channels
        || p.excitation.iter().any(|row| row.len() != channels || row.iter().any(|a| a.len() != basis))
        || p.beta.iter().any(|beta| !(beta.is_finite() && *beta > 0.0))
        || shift_rates.iter().any(|rate| !(rate.is_finite() && *rate >= 0.0))
    {
        return Err("invalid public event bound inputs".into());
    }
    let zero = Interval::point(0.0);
    // K̄[target][source] = Σ_k A[target][source][k] ≥ expected offspring.
    let mut dominating = vec![zero; channels * channels];
    for (target, row) in p.excitation.iter().enumerate() {
        for (source, weights) in row.iter().enumerate() {
            let mut total = zero;
            for &weight in weights {
                if !(weight.is_finite() && weight >= 0.0) {
                    return Err("Unknown: Hawkes excitation is not a nonnegative kernel".into());
                }
                total = total.add(Interval::point(weight))?;
            }
            dominating[target * channels + source] = total;
        }
    }
    // Immigrants and direct offspring of the memory already present.
    let mut source = Vec::with_capacity(channels);
    for (target, channel) in p.channels.iter().enumerate() {
        if !(channel.cap.is_finite() && channel.cap >= 0.0) {
            return Err("Unknown: Hawkes baseline has no finite cap".into());
        }
        let mut total = seconds.scale(channel.cap)?;
        for (parent, weights) in p.excitation[target].iter().enumerate() {
            for (k, (&weight, &beta)) in weights.iter().zip(&p.beta).enumerate() {
                let h = memory[parent * basis + k];
                h.validate()?;
                if h.lower < 0.0 {
                    return Err("negative Hawkes memory".into());
                }
                total = total.add(Interval::point(h.upper).scale(weight)?.div_positive(Interval::point(beta))?)?;
            }
        }
        source.push(total);
    }
    let weights = perron_weights(&dominating, channels)?;
    // c = max_i (K̄ v)_i / v_i, an upper bound of the weighted norm.
    let mut contraction = 0.0_f64;
    for target in 0..channels {
        let mut image = zero;
        for parent in 0..channels {
            image = image.add(dominating[target * channels + parent].mul(Interval::point(weights[parent]))?)?;
        }
        contraction = contraction.max(image.div_positive(Interval::point(weights[target]))?.upper);
    }
    if !(contraction < 1.0) {
        return Err("Unknown: Hawkes branching is not certified subcritical".into());
    }
    // y = Σ_{m≤n} K̄^m x, with remainder ‖·‖_v ≤ c^{n+1}/(1 − c)·‖x‖_v.
    let mut total = source.clone();
    let mut term = source.clone();
    let mut factor = 1.0_f64;
    let mut steps = 0usize;
    while steps < 64 {
        let mut next = vec![zero; channels];
        for target in 0..channels {
            for parent in 0..channels {
                next[target] = next[target].add(dominating[target * channels + parent].mul(term[parent])?)?;
            }
        }
        term = next;
        for target in 0..channels {
            total[target] = total[target].add(term[target])?;
        }
        factor *= contraction;
        steps += 1;
        if factor < 1e-12 {
            break;
        }
    }
    let mut norm = 0.0_f64;
    for target in 0..channels {
        norm = norm.max(source[target].div_positive(Interval::point(weights[target]))?.upper);
    }
    let remainder = Interval::point(factor * contraction)
        .div_positive(Interval::point(1.0).sub(Interval::point(contraction))?)?
        .mul(Interval::point(norm))?;
    let mut events = zero;
    for target in 0..channels {
        events = events.add(total[target])?.add(remainder.scale(weights[target])?)?;
    }
    for rate in shift_rates {
        events = events.add(seconds.scale(rate)?)?;
    }
    if !events.upper.is_finite() {
        return Err("public event bound overflow".into());
    }
    Ok(events.upper)
}

/// Strictly positive weights near the Perron vector of K̄ + εJ, so that the
/// weighted norm of K̄ is close to its spectral radius. Any positive vector
/// is valid; the quality only affects how tight the certificate is.
fn perron_weights(matrix: &[Interval], n: usize) -> Result<Vec<f64>> {
    let mut vector = vec![1.0_f64; n];
    for _ in 0..200 {
        let mut next = vec![0.0_f64; n];
        for target in 0..n {
            let mut sum = 0.0;
            for parent in 0..n {
                sum += matrix[target * n + parent].upper * vector[parent];
            }
            next[target] = sum;
        }
        let largest = next.iter().copied().fold(0.0_f64, f64::max);
        if !largest.is_finite() {
            return Err("Hawkes branching weight overflow".into());
        }
        if largest == 0.0 {
            return Ok(vec![1.0; n]);
        }
        // Keep every coordinate positive so the ratio test is defined.
        for value in &mut next {
            *value = (*value / largest).max(1e-9);
        }
        vector = next;
    }
    Ok(vector)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_channel_bound_matches_geometric_branching() {
        // One channel, cap 2/s, Σ_k A = 0.5: E[N(τ)] ≤ (2τ + m₀)/(1 − 0.5).
        use crate::joint::hawkes::{Channel, EventKind, MarkLaw};
        let channel = Channel {
            kind: EventKind::ConsumeBid, cap: 2.0, weights: vec![0.0], mark_scale: 1.0,
            marks: MarkLaw { bins: vec![], tail_start: 1, tail_probability: 1.0, tail_success: 0.5, tail_offset: 0 },
        };
        let parameters = Parameters {
            beta: vec![4.0], channels: vec![channel], excitation: vec![vec![vec![0.5]]],
        };
        let memory = [Interval::point(8.0)];
        // m₀ = 0.5·8/4 = 1, x = 2·3 + 1 = 7, y = 14.
        let bound = expected_public_events_upper(&parameters, [0.0; 2], &memory, Interval::point(3.0)).unwrap();
        assert!((14.0..14.0 + 1e-6).contains(&bound), "{bound}");
        // Shift rates add their own expected count.
        let with_shift = expected_public_events_upper(&parameters, [1.0, 0.5], &memory, Interval::point(3.0)).unwrap();
        assert!((with_shift - bound - 4.5).abs() < 1e-6);
    }

    #[test]
    fn supercritical_branching_is_unknown() {
        use crate::joint::hawkes::{Channel, EventKind, MarkLaw};
        let channel = Channel {
            kind: EventKind::ConsumeBid, cap: 1.0, weights: vec![0.0], mark_scale: 1.0,
            marks: MarkLaw { bins: vec![], tail_start: 1, tail_probability: 1.0, tail_success: 0.5, tail_offset: 0 },
        };
        let parameters = Parameters {
            beta: vec![1.0], channels: vec![channel], excitation: vec![vec![vec![1.0]]],
        };
        let error = expected_public_events_upper(&parameters, [0.0; 2], &[Interval::point(0.0)], Interval::point(1.0))
            .unwrap_err().to_string();
        assert!(error.contains("not certified subcritical"), "{error}");
    }
}
