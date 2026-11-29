//! Outward-rounded interval arithmetic for production probability and value bounds.

use crate::Result;
use serde::{Deserialize, Serialize};

/// Endpoints denote exact binary floating-point numbers. All operations below
/// round outwards; nonfinite endpoints and arithmetic overflow are errors.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interval {
    pub lower: f64,
    pub upper: f64,
}
impl Interval {
    pub fn point(value: f64) -> Self {
        Self {
            lower: value,
            upper: value,
        }
    }
    pub(crate) fn from_integer(value: i128) -> Self {
        let rounded = value as f64;
        if value.unsigned_abs() <= 1_u128 << 53 {
            Self::point(rounded)
        } else {
            Self { lower: rounded.next_down(), upper: rounded.next_up() }
        }
    }
    pub fn validate(self) -> Result<()> {
        if !self.lower.is_finite() || !self.upper.is_finite() || self.lower > self.upper {
            return Err("invalid cell interval".into());
        }
        Ok(())
    }
    fn rounded(lower: f64, upper: f64) -> Result<Self> {
        let result = Self {
            lower: lower.next_down(),
            upper: upper.next_up(),
        };
        result.validate()?;
        Ok(result)
    }
    pub fn add(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if self == Self::point(0.0) {
            return Ok(other);
        }
        if other == Self::point(0.0) {
            return Ok(self);
        }
        Self::rounded(self.lower + other.lower, self.upper + other.upper)
    }
    fn neg(self) -> Self {
        Self {
            lower: -self.upper,
            upper: -self.lower,
        }
    }
    pub fn sub(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if self.lower == self.upper && self == other {
            return Ok(Self::point(0.0));
        }
        self.add(other.neg())
    }
    pub fn mul(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if self == Self::point(0.0) || other == Self::point(0.0) {
            return Ok(Self::point(0.0));
        }
        if self == Self::point(1.0) {
            return Ok(other);
        }
        if other == Self::point(1.0) {
            return Ok(self);
        }
        let products = [
            self.lower * other.lower,
            self.lower * other.upper,
            self.upper * other.lower,
            self.upper * other.upper,
        ];
        if products.iter().any(|x| !x.is_finite()) {
            return Err("cell interval multiplication overflow".into());
        }
        Self::rounded(
            products.iter().copied().fold(f64::INFINITY, f64::min),
            products.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        )
    }

    /// Division by an interval strictly above zero, rounded outwards.
    pub fn div_positive(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if other.lower <= 0.0 {
            return Err("interval denominator is not strictly positive".into());
        }
        if self == Self::point(0.0) {
            return Ok(self);
        }
        if other == Self::point(1.0) {
            return Ok(self);
        }
        let quotients = [
            self.lower / other.lower,
            self.lower / other.upper,
            self.upper / other.lower,
            self.upper / other.upper,
        ];
        Self::rounded(
            quotients.iter().copied().fold(f64::INFINITY, f64::min),
            quotients.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        )
    }
}

impl Interval {
    /// A validated interval from its endpoints.
    pub fn new(lower: f64, upper: f64) -> Result<Self> {
        let interval = Self { lower, upper };
        interval.validate()?;
        Ok(interval)
    }
    /// The smallest interval containing both.
    pub fn hull(self, other: Self) -> Self {
        Self {
            lower: self.lower.min(other.lower),
            upper: self.upper.max(other.upper),
        }
    }
    pub fn width(self) -> f64 {
        self.upper - self.lower
    }
    pub fn midpoint(self) -> f64 {
        0.5 * (self.lower + self.upper)
    }
    pub fn contains(self, value: f64) -> bool {
        self.lower <= value && value <= self.upper
    }
    /// Multiplication by an exact scalar.
    pub fn scale(self, factor: f64) -> Result<Self> {
        if !factor.is_finite() {
            return Err("non-finite interval scale".into());
        }
        self.mul(Self::point(factor))
    }
    /// The intersection with `[lower, upper]`; an empty intersection is an error.
    pub fn clamp(self, lower: f64, upper: f64) -> Result<Self> {
        self.validate()?;
        let clamped = Self {
            lower: self.lower.max(lower),
            upper: self.upper.min(upper),
        };
        if clamped.lower > clamped.upper {
            return Err("interval clamp is empty".into());
        }
        Ok(clamped)
    }
    /// Outward-rounded sum of many intervals.
    pub fn sum(items: impl IntoIterator<Item = Self>) -> Result<Self> {
        items
            .into_iter()
            .try_fold(Self::point(0.0), |sum, item| sum.add(item))
    }
    /// Elementwise maximum of the endpoints: an enclosure of max(x, y).
    pub fn max(self, other: Self) -> Self {
        Self {
            lower: self.lower.max(other.lower),
            upper: self.upper.max(other.upper),
        }
    }
    /// Elementwise minimum of the endpoints: an enclosure of min(x, y).
    pub fn min(self, other: Self) -> Self {
        Self {
            lower: self.lower.min(other.lower),
            upper: self.upper.min(other.upper),
        }
    }
    /// Outward-rounded exponential of the interval.
    pub fn exp(self) -> Result<Self> {
        self.validate()?;
        Self::rounded(self.lower.exp(), self.upper.exp())
    }
    /// A probability: the enclosure intersected with [0, 1].
    pub fn probability(self) -> Result<Self> {
        self.clamp(0.0, 1.0)
    }
}


/// A feasible nominal point of a bounded simplex. Every coordinate uses the
/// same interpolation fraction so the result preserves total unit mass.
pub fn nominal_probabilities(bounds: &[Interval]) -> Result<Vec<f64>> {
    let mut lower = 0.0;
    let mut upper = 0.0;
    for bound in bounds {
        bound.validate()?;
        if bound.lower < 0.0 || bound.upper > 1.0 {
            return Err("nominal probability outside unit interval".into());
        }
        lower += bound.lower;
        upper += bound.upper;
    }
    if bounds.is_empty() || lower > 1.0 + 1e-9 || upper < 1.0 - 1e-9 {
        return Err("probability bounds do not enclose unit mass".into());
    }
    let width = upper - lower;
    let fraction = if width > 0.0 { ((1.0 - lower) / width).clamp(0.0, 1.0) } else { 0.0 };
    Ok(bounds.iter().map(|bound| bound.width().mul_add(fraction, bound.lower)).collect())
}
