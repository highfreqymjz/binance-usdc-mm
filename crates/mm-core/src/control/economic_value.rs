//! The typed economic value of a decision read (review on #882: no single
//! string Unknown for every outcome). The objective is E[log W_net] at T_g:
//!
//! - `Bounded`: certified finite lower and upper bounds;
//! - `Extended`: certified bounds in the extended reals, possibly unbounded;
//! - `Ruin`: a positive-probability path to certified nonpositive settled
//!   terminal wealth with every other branch bounded above, so the value is
//!   −∞ (never replaced by a large negative number);
//! - `Unknown`: model, data or mathematical support is missing.
//!
//! Ranking (`EconomicValue::compare`): −∞ is strictly below every value
//! with a finite or +∞ lower bound; Unknown is incomparable. The decision
//! excludes a Ruin candidate against a baseline that is not Ruin, and
//! against a Ruin baseline takes the certified finite candidate of the
//! largest lower bound (`decide::Selector`).
use crate::Result;

/// The prefix of a decision read refused because it reaches certified
/// ruin. Reads carry it through the string `Result` of the read path and
/// `EconomicValue::of_error` restores the type.
pub const RUIN: &str = "Ruin: ";

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub enum ExtendedReal {
    NegativeInfinity,
    Finite(f64),
    PositiveInfinity,
}

impl ExtendedReal {
    pub fn finite(self) -> Option<f64> {
        match self {
            Self::Finite(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }
    /// Extended addition; ∞ − ∞ is undefined (None).
    pub fn add(self, other: Self) -> Option<Self> {
        use ExtendedReal::*;
        match (self, other) {
            (NegativeInfinity, PositiveInfinity) | (PositiveInfinity, NegativeInfinity) => None,
            (NegativeInfinity, _) | (_, NegativeInfinity) => Some(NegativeInfinity),
            (PositiveInfinity, _) | (_, PositiveInfinity) => Some(PositiveInfinity),
            (Finite(a), Finite(b)) => Some(Finite(a + b)),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum EconomicValue {
    Bounded { lower: f64, upper: f64 },
    Extended { lower: ExtendedReal, upper: ExtendedReal },
    Ruin,
    Unknown(String),
}

impl EconomicValue {
    pub fn bounded(lower: f64, upper: f64) -> Result<Self> {
        if !(lower.is_finite() && upper.is_finite() && lower <= upper) {
            return Err("invalid bounded economic value".into());
        }
        Ok(Self::Bounded { lower, upper })
    }
    /// The type of a refused read: `RUIN`-prefixed reasons are Ruin, every
    /// other refusal Unknown.
    pub fn of_error(reason: &str) -> Self {
        if reason.starts_with(RUIN) { Self::Ruin } else { Self::Unknown(reason.to_string()) }
    }
    pub fn is_ruin(&self) -> bool {
        matches!(self, Self::Ruin)
    }
    fn lower(&self) -> Option<ExtendedReal> {
        match self {
            Self::Bounded { lower, .. } => Some(ExtendedReal::Finite(*lower)),
            Self::Extended { lower, .. } => Some(*lower),
            Self::Ruin => Some(ExtendedReal::NegativeInfinity),
            Self::Unknown(_) => None,
        }
    }
    fn upper(&self) -> Option<ExtendedReal> {
        match self {
            Self::Bounded { upper, .. } => Some(ExtendedReal::Finite(*upper)),
            Self::Extended { upper, .. } => Some(*upper),
            Self::Ruin => Some(ExtendedReal::NegativeInfinity),
            Self::Unknown(_) => None,
        }
    }
    /// `Some(Less)` when `self` is certainly below `other` (its upper bound
    /// below the other's lower bound, −∞ below any value whose lower bound
    /// exceeds −∞), `Some(Greater)` symmetrically, `None` when unresolved.
    pub fn compare(&self, other: &Self) -> Option<std::cmp::Ordering> {
        use std::cmp::Ordering::*;
        let (Some(a_lower), Some(a_upper), Some(b_lower), Some(b_upper)) =
            (self.lower(), self.upper(), other.lower(), other.upper()) else { return None };
        if self.is_ruin() && other.is_ruin() {
            return Some(Equal);
        }
        if a_upper < b_lower || (self.is_ruin() && b_lower > ExtendedReal::NegativeInfinity) {
            return Some(Less);
        }
        if b_upper < a_lower || (other.is_ruin() && a_lower > ExtendedReal::NegativeInfinity) {
            return Some(Greater);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ruin_is_below_every_bounded_value_and_unknown_is_incomparable() {
        let ruin = EconomicValue::Ruin;
        let low = EconomicValue::bounded(-10.0, -9.0).unwrap();
        assert_eq!(ruin.compare(&low), Some(std::cmp::Ordering::Less));
        assert_eq!(low.compare(&ruin), Some(std::cmp::Ordering::Greater));
        assert_eq!(ruin.compare(&EconomicValue::Unknown("x".into())), None);
    }
}
