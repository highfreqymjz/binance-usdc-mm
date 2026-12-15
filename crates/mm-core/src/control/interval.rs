//! Outward-rounded interval arithmetic for production probability and value bounds.

use crate::Result;
use serde::{Deserialize, Serialize};

/// Endpoints denote exact binary floating-point numbers. All operations below
/// round outwards; nonfinite endpoints and arithmetic overflow are errors.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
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
    /// Enclose an exact integer even when it needs rounding to binary64.
    pub fn from_integer(value: i128) -> Self {
        let rounded = value as f64;
        if value.unsigned_abs() <= 1_u128 << 53 {
            Self::point(rounded)
        } else {
            Self { lower: rounded.next_down(), upper: rounded.next_up() }
        }
    }
    #[inline]
    pub fn validate(self) -> Result<()> {
        if !self.lower.is_finite() || !self.upper.is_finite() || self.lower > self.upper {
            return Err("invalid cell interval".into());
        }
        Ok(())
    }
    #[inline]
    fn rounded(lower: f64, upper: f64) -> Result<Self> {
        let result = Self {
            lower: lower.next_down(),
            upper: upper.next_up(),
        };
        result.validate()?;
        Ok(result)
    }
    #[inline]
    pub fn add(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if self == Self::point(0.0) {
            return Ok(other);
        }
        if other == Self::point(0.0) {
            return Ok(self);
        }
        // TwoSum recovers the exact rounding residual of a binary64 sum.
        // Widen only the endpoint rounded inward. Exact cash changes then
        // retain their exact wealth key across economically neutral cycles.
        let endpoint = |a: f64, b: f64, lower: bool| -> Result<f64> {
            let sum = a + b;
            if !sum.is_finite() {
                return Err("cell interval addition overflow".into());
            }
            let b_virtual = sum - a;
            let residual = (a - (sum - b_virtual)) + (b - b_virtual);
            Ok(if lower && residual < 0.0 {
                sum.next_down()
            } else if !lower && residual > 0.0 {
                sum.next_up()
            } else {
                sum
            })
        };
        Self::new(endpoint(self.lower, other.lower, true)?, endpoint(self.upper, other.upper, false)?)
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
    #[inline]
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
        // Uniformization weights are nonnegative even when the cash
        // interval straddles zero. Select the same extreme products as
        // the four-corner scan, preserving directed rounding and errors.
        if self.lower >= 0.0 || other.lower >= 0.0 {
            let (p, x) = if self.lower >= 0.0 { (self, other) } else { (other, self) };
            let lower = x.lower * if x.lower < 0.0 { p.upper } else { p.lower };
            let upper = x.upper * if x.upper < 0.0 { p.lower } else { p.upper };
            if !lower.is_finite() || !upper.is_finite() {
                return Err("cell interval multiplication overflow".into());
            }
            return Self::rounded(lower, upper);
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

    /// Enclose a + p*x with one correctly rounded operation per endpoint.
    /// Probability weights select the extreme endpoints by sign. Preserve
    /// exact zeros (including cash-neutral cycles) and reject overflow.
    #[inline]
    pub(super) fn weighted(self, p: Self, x: Self) -> Result<Self> {
        self.validate()?;
        p.validate()?;
        x.validate()?;
        if p.lower < 0.0 || p == Self::point(1.) { return self.add(p.mul(x)?); }
        if x == Self::point(0.) || p.upper == 0. { return Ok(self); }
        let lo = if x.lower < 0. { p.upper } else { p.lower };
        let hi = if x.upper < 0. { p.lower } else { p.upper };
        Self::rounded(x.lower.mul_add(lo, self.lower), x.upper.mul_add(hi, self.upper))
    }

    pub(super) fn square(self) -> Result<Self> {
        self.validate()?;
        let minimum = if self.contains(0.0) { 0.0 } else { self.lower.abs().min(self.upper.abs()) };
        let maximum = self.lower.abs().max(self.upper.abs());
        let magnitude = Self::new(minimum, maximum)?;
        Ok(magnitude.mul(magnitude)?.max(Self::point(0.0)))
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
    /// Enclose ln(1+x) on its positive-wealth domain. Near zero, use the
    /// atanh series in x/(2+x), which avoids subtracting nearly equal logs.
    pub fn ln_1p(self) -> Result<Self> {
        self.validate()?;
        if self.lower <= -1.0 {
            return Err("Unknown: nonpositive successor wealth in log utility".into());
        }
        let lower = log1p_point(self.lower)?;
        let upper = log1p_point(self.upper)?;
        Self::new(lower.lower, upper.upper)
    }

    /// Natural logarithm with outward arithmetic and a bounded series tail.
    pub fn ln_positive(self) -> Result<Self> {
        self.validate()?;
        if self.lower <= 0.0 {
            return Err("Unknown: nonpositive wealth in log utility".into());
        }
        Self::new(log_positive_point(self.lower)?.lower, log_positive_point(self.upper)?.upper)
    }

}

/// Twice atanh(z). The first omitted term has degree 41. For |z|<1
/// bound the remaining series by a geometric series times that term.
fn log_series(z: Interval) -> Result<Interval> {
    let z2 = z.square()?;
    if z2.upper >= 1.0 {
        return Err("logarithm series outside its domain".into());
    }
    let mut power = z;
    let mut sum = power;
    for k in 1..20 {
        power = power.mul(z2)?;
        sum = sum.add(power.div_positive(Interval::point(f64::from(2 * k + 1)))?)?;
    }
    let magnitude = power.mul(z2)?;
    let bound = Interval::point(magnitude.lower.abs().max(magnitude.upper.abs()))
        .div_positive(Interval::point(41.0).mul(Interval::point(1.0).sub(z2)?)?)?
        .upper;
    sum.add(Interval::new(-bound, bound)?)?.scale(2.0)
}

fn log1p_point(x: f64) -> Result<Interval> {
    if x.abs() <= 0.5 {
        let x = Interval::point(x);
        return log_series(x.div_positive(Interval::point(2.0).add(x)?)?);
    }
    Interval::point(1.0).add(Interval::point(x))?.ln_positive()
}

fn log_positive_point(mut x: f64) -> Result<Interval> {
    // Exact power-of-two renormalization of subnormals, then [1, 2) mantissa.
    let mut shift = 0_i32;
    if x < f64::MIN_POSITIVE {
        x *= (1_u64 << 52) as f64;
        shift = -52;
    }
    let bits = x.to_bits();
    let exponent = ((bits >> 52) as i32 & 0x7ff) - 1023 + shift;
    let mantissa = Interval::point(f64::from_bits((bits & ((1_u64 << 52) - 1)) | (1023_u64 << 52)));
    let unit = Interval::point(1.0);
    let mantissa_log = log_series(mantissa.sub(unit)?.div_positive(mantissa.add(unit)?)?)?;
    if exponent == 0 {
        return Ok(mantissa_log);
    }
    let log_two = log_series(unit.div_positive(Interval::point(3.0))?)?;
    mantissa_log.add(log_two.scale(f64::from(exponent))?)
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
        0.5 * self.lower + 0.5 * self.upper
    }
    pub fn contains(self, value: f64) -> bool {
        self.lower <= value && value <= self.upper
    }
    /// Multiplication by an exact scalar.
    #[inline]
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
    /// Exponential enclosure from a dyadically reduced Taylor series.
    pub fn exp(self) -> Result<Self> {
        self.validate()?;
        let lower = exp_point(self.lower)?;
        if self.lower == self.upper {
            return Ok(lower);
        }
        Self::new(lower.lower, exp_point(self.upper)?.upper)
    }

    /// Natural logarithm enclosure using exact binary range reduction.
    pub fn ln(self) -> Result<Self> {
        self.validate()?;
        if self.lower <= 0.0 {
            return Err("interval logarithm requires positive endpoints".into());
        }
        let lower = log_point(self.lower)?;
        if self.lower == self.upper {
            return Ok(lower);
        }
        Self::new(lower.lower, log_point(self.upper)?.upper)
    }

    /// Square root enclosure from the correctly rounded IEEE 754 operation.
    pub fn sqrt(self) -> Result<Self> {
        self.validate()?;
        if self.lower < 0.0 {
            return Err("interval square root requires nonnegative endpoints".into());
        }
        if self.upper == 0.0 {
            return Ok(Self::point(0.0));
        }
        Ok(Self::rounded(self.lower.sqrt(), self.upper.sqrt())?.max(Self::point(0.0)))
    }

    /// A probability: the enclosure intersected with [0, 1].
    pub fn probability(self) -> Result<Self> {
        self.clamp(0.0, 1.0)
    }
}


// e^(3/4) > 2 from the first three Taylor terms, so e^-810 < 2^-1080.
pub(crate) const NEGLIGIBLE_SURVIVAL_HAZARD: f64 = 810.0;

fn reduced_exp_excess(mut x: f64) -> Result<(Interval, usize)> {
    let mut squarings = 0;
    while x > 0.125 {
        x *= 0.5;
        squarings += 1;
    }
    let x = Interval::point(x);
    let mut term = x;
    let mut excess = x;
    for k in 2..=14 {
        term = term.mul(x)?.div_positive(Interval::point(f64::from(k)))?;
        excess = excess.add(term)?;
    }
    // Each omitted term is at most 1/120 of the preceding term.
    // Their sum is at most the last retained term divided by 119.
    let remainder = term.div_positive(Interval::point(119.0))?;
    Ok((excess.add(Interval::new(0.0, remainder.upper.max(0.0))?)?
        .max(Interval::point(0.0)), squarings))
}

fn exp_point(x: f64) -> Result<Interval> {
    if x == 0.0 {
        return Ok(Interval::point(1.0));
    }
    if x <= -NEGLIGIBLE_SURVIVAL_HAZARD {
        return Interval::new(0.0, f64::from_bits(1));
    }
    if x >= 768.0 {
        return Err("interval exponential overflow".into());
    }
    let (excess, squarings) = reduced_exp_excess(x.abs())?;
    let one = Interval::point(1.0);
    let mut value = one.add(excess)?;
    if x < 0.0 {
        value = one.div_positive(value)?.probability()?;
    }
    for _ in 0..squarings {
        value = value.mul(value)?.max(Interval::point(0.0));
        if x < 0.0 {
            value = value.probability()?;
        }
    }
    Ok(value)
}

fn log_point(value: f64) -> Result<Interval> {
    if value == 1.0 {
        return Ok(Interval::point(0.0));
    }
    let (normalized, shift) = if value.is_subnormal() {
        (value * 4_503_599_627_370_496.0, 52)
    } else {
        (value, 0)
    };
    let bits = normalized.to_bits();
    let exponent = ((bits >> 52) as i32) - 1023 - shift;
    let mantissa = f64::from_bits((bits & ((1_u64 << 52) - 1)) | 1.0_f64.to_bits());
    let one = Interval::point(1.0);
    let m = Interval::point(mantissa);
    // The mantissa lies in [1,2), so the exact series argument is in [0,1/3).
    let z = Interval::point(mantissa - 1.0).div_positive(m.add(one)?)?;
    let mantissa_log = log_ratio_series(z)?;
    if exponent == 0 {
        return Ok(mantissa_log);
    }
    let ln_two = log_ratio_series(one.div_positive(Interval::point(3.0))?)?;
    mantissa_log.add(ln_two.scale(f64::from(exponent))?)
}

/// Encloses ln((1+z)/(1-z)) when the exact argument enclosed by z is in [0,1/3].
pub(crate) fn log_ratio_series(z: Interval) -> Result<Interval> {
    let zero = Interval::point(0.0);
    if z == zero {
        return Ok(zero);
    }
    let z_squared = z.mul(z)?.max(zero);
    let mut power = z;
    let mut sum = z;
    let mut term = z;
    // ln((1+z)/(1-z)) = 2 * (z + z³/3 + z⁵/5 + ...).
    for k in (3..=39).step_by(2) {
        power = power.mul(z_squared)?;
        term = power.div_positive(Interval::point(f64::from(k)))?;
        sum = sum.add(term)?;
    }
    // The exact z is at most 1/3. Successive terms have ratio at most 1/9.
    let remainder = term.div_positive(Interval::point(8.0))?;
    sum.add(Interval::new(0.0, remainder.upper.max(0.0))?)?
        .scale(2.0)
        .map(|hazard| hazard.max(Interval::point(0.0)))
}


#[cfg(test)]
mod weight_tests {
    use super::Interval as I;

    #[test]
    fn weighted_accumulation_encloses_signed_corners() {
        let a = I::new(-0.25, 0.75).unwrap();
        for (l,h) in [(-3., -1.), (-1., 3.), (0., 0.), (1., 4.)] {
            let x = I::new(l,h).unwrap();
            let result = a.weighted(I::new(0.125, 0.5).unwrap(), x).unwrap();
            for u in [l,h] { for w in [0.125,0.5] {
                assert!(result.contains(-0.25 + u*w) && result.contains(0.75 + u*w));
            }}
        }
        assert!(a.weighted(I::point(f64::INFINITY), I::point(0.)).is_err());
    }

    #[test]
    fn signed_cash_times_probability_matches_all_four_corners() {
        for p in [I::new(0., 0.7).unwrap(), I::point(0.3), I::new(0.1, 1.).unwrap()] {
            for x in [(-9., -4.), (-3., 0.), (-4., 9.), (0., 3.), (1e-310, 2e-310)] {
                let cash = I::new(x.0, x.1).unwrap();
                let corners = [p.lower * x.0, p.lower * x.1, p.upper * x.0, p.upper * x.1];
                let oracle = I::rounded(
                    corners.into_iter().fold(f64::INFINITY, f64::min),
                    corners.into_iter().fold(f64::NEG_INFINITY, f64::max),
                ).unwrap();
                assert_eq!(p.mul(cash).unwrap(), oracle);
                assert_eq!(cash.mul(p).unwrap(), oracle);
            }
        }
        assert!(I::point(f64::MAX).mul(I::new(-3., 1.).unwrap()).is_err());
    }
}
