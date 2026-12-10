//! The one rule by which the learners decide that later evidence has moved
//! an estimate (final closeout §6: model selection and shrinkage by
//! prospective scores and grounded hierarchical estimates, no fixed
//! confidence level).

/// Whether `statistic` = Σ zᵢ², the sum of `degrees` departures of a later
/// estimate from the installed one, each standardized by its own sampling
/// variance, identifies a positive between-estimate variance τ² — that is,
/// whether the estimate has moved beyond its sampling error.
///
/// Under no change each zᵢ² has expectation 1, so E[Σ zᵢ²] = `degrees`;
/// the method-of-moments (DerSimonian–Laird) estimate of the between
/// variance is proportional to max(0, Σ zᵢ² − degrees) and is positive
/// exactly when the statistic exceeds its degrees. That estimate, not a
/// quantile at a chosen level, decides: below it the installed estimate is
/// the shrinkage estimate (τ̂² = 0 puts all weight on it), above it the
/// later evidence carries weight and the estimate is re-formed.
/// DerSimonian & Laird, Controlled Clinical Trials 7 (1986) 177–188,
/// doi:10.1016/0197-2456(86)90046-2.
pub fn departure_identified(statistic: f64, degrees: usize) -> bool {
    degrees > 0 && statistic > degrees as f64
}

#[cfg(test)]
mod tests {
    use super::departure_identified;

    /// The rule is the sign of the moment estimate Q − df: one standardized
    /// departure of 1.0 is exactly its expectation and identifies nothing;
    /// any excess does (an unbounded one too); no degrees or NaN never does.
    #[test]
    fn a_departure_is_identified_exactly_above_its_expectation() {
        assert!(!departure_identified(1.0, 1));
        assert!(departure_identified(1.0f64.next_up(), 1));
        assert!(!departure_identified(3.0, 3));
        assert!(departure_identified(3.5, 3));
        assert!(!departure_identified(10.0, 0));
        assert!(!departure_identified(f64::NAN, 2));
        assert!(departure_identified(f64::INFINITY, 2));
    }
}
