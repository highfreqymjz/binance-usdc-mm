//! Outward-rounded arithmetic for production probability and value bounds.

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
