//! Complete conditional theta measure. Zero entries are structural zeros;
//! the final theta is never a floating-point simplex complement.
use crate::Result;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThetaMeasure {
    pub masses: Vec<f64>,
}
impl ThetaMeasure {
    pub fn new(masses: Vec<f64>) -> Result<Self> {
        let measure = Self { masses };
        measure.validate(measure.masses.len())?;
        Ok(measure)
    }
    pub fn validate(&self, hidden_states: usize) -> Result<()> {
        if hidden_states == 0
            || self.masses.len() != hidden_states
            || self.masses.iter().any(|m| !m.is_finite() || *m < 0.0)
            || !self.masses.iter().any(|m| *m > 0.0)
        {
            return Err("invalid complete theta measure".into());
        }
        Ok(())
    }
    pub fn probabilities(&self) -> Result<Vec<f64>> {
        self.validate(self.masses.len())?;
        let scale = self.masses.iter().copied().fold(0.0, f64::max);
        let scaled: Vec<_> = self.masses.iter().map(|m| m / scale).collect();
        let total: f64 = scaled.iter().sum();
        let probabilities: Vec<_> = scaled.iter().map(|m| m / total).collect();
        if !total.is_finite()
            || self
                .masses
                .iter()
                .zip(&probabilities)
                .any(|(m, p)| *m > 0.0 && *p == 0.0)
        {
            return Err("complete theta normalization loses positive support".into());
        }
        Ok(probabilities)
    }
    pub fn expectation(&self, values: &[f64]) -> Result<f64> {
        self.validate_values(values)?;
        // Neumaier summation reduces cancellation in value calculations. Risk
        // predicates below use exact products and do not use this rounded sum.
        let mut sum: f64 = 0.0;
        let mut correction = 0.0;
        for (p, value) in self.probabilities()?.iter().zip(values) {
            let x = p * value;
            let next = sum + x;
            correction += if sum.abs() >= x.abs() {
                (sum - next) + x
            } else {
                (x - next) + sum
            };
            sum = next;
        }
        let result = sum + correction;
        if !result.is_finite() {
            return Err("nonfinite theta expectation".into());
        }
        Ok(result)
    }
    fn validate_values(&self, values: &[f64]) -> Result<()> {
        self.validate(self.masses.len())?;
        if values.len() != self.masses.len() || values.iter().any(|v| !v.is_finite()) {
            return Err("invalid theta expectation coefficients".into());
        }
        Ok(())
    }
    /// Compare the exact real ratio of the supplied binary numbers with a
    /// resource. Products are decomposed before multiplication; no rounded
    /// probability, product, subtraction, or floating sum enters this guard.
    pub fn compare_expectation(&self, values: &[f64], resource: f64) -> Result<Ordering> {
        self.validate_values(values)?;
        if !resource.is_finite() {
            return Err("nonfinite theta resource".into());
        }
        let mut accumulator = ExactProducts::default();
        for (mass, value) in self.masses.iter().zip(values) {
            accumulator.add(*mass, *value, false);
            accumulator.add(*mass, resource, true);
        }
        Ok(accumulator.sign())
    }
}

/// Binary64 products have exponents no smaller than -2148. Accumulating
/// their integer significands at that common exponent also covers subnormals
/// and products that would overflow or underflow binary64 arithmetic.
#[derive(Default)]
struct ExactProducts {
    positive: Vec<u64>,
    negative: Vec<u64>,
}
impl ExactProducts {
    fn add(&mut self, a: f64, b: f64, negate: bool) {
        fn parts(x: f64) -> (u64, i32, bool) {
            let bits = x.to_bits();
            let exponent = ((bits >> 52) & 0x7ff) as i32;
            let fraction = bits & ((1u64 << 52) - 1);
            if exponent == 0 {
                (fraction, -1074, bits >> 63 != 0)
            } else {
                (fraction | (1u64 << 52), exponent - 1075, bits >> 63 != 0)
            }
        }
        let (am, ae, an) = parts(a);
        let (bm, be, bn) = parts(b);
        let product = (am as u128) * (bm as u128);
        if product == 0 {
            return;
        }
        let shift = (ae + be + 2148) as usize;
        let words = if an ^ bn ^ negate {
            &mut self.negative
        } else {
            &mut self.positive
        };
        add_word(words, (product as u64) << (shift % 64), shift / 64);
        if shift % 64 == 0 {
            add_word(words, (product >> 64) as u64, shift / 64 + 1);
        } else {
            let offset = shift % 64;
            add_word(
                words,
                ((product >> (64 - offset)) & u64::MAX as u128) as u64,
                shift / 64 + 1,
            );
            add_word(words, (product >> (128 - offset)) as u64, shift / 64 + 2);
        }
    }
    fn sign(&self) -> Ordering {
        for index in (0..self.positive.len().max(self.negative.len())).rev() {
            let order = self
                .positive
                .get(index)
                .copied()
                .unwrap_or(0)
                .cmp(&self.negative.get(index).copied().unwrap_or(0));
            if order != Ordering::Equal {
                return order;
            }
        }
        Ordering::Equal
    }
}
fn add_word(words: &mut Vec<u64>, mut value: u64, mut index: usize) {
    while value != 0 {
        if words.len() <= index {
            words.resize(index + 1, 0);
        }
        let (sum, carry) = words[index].overflowing_add(value);
        words[index] = sum;
        value = u64::from(carry);
        index += 1;
    }
}

pub(super) fn positive_product(a: f64, b: f64) -> Result<f64> {
    let value = a * b;
    if !a.is_finite()
        || !b.is_finite()
        || a < 0.0
        || b < 0.0
        || !value.is_finite()
        || a > 0.0 && b > 0.0 && value == 0.0
    {
        return Err("joint mass product cannot preserve positive support".into());
    }
    Ok(value)
}

#[cfg(test)]
mod invariants {
    use super::*;

    #[test]
    fn complete_measure_keeps_structural_zero_and_boundary_risk() {
        let theta = ThetaMeasure::new(vec![1.0; 7]).unwrap();
        assert_eq!(
            theta.compare_expectation(&[0.1; 7], 0.1).unwrap(),
            Ordering::Equal
        );
        assert_eq!(
            theta
                .compare_expectation(&[0.1; 7], 0.1_f64.next_down())
                .unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            theta
                .compare_expectation(&[0.1; 7], 0.1_f64.next_up())
                .unwrap(),
            Ordering::Less
        );
        let mut masses = vec![1.0; 7];
        masses[6] = 0.0;
        let theta = ThetaMeasure::new(masses).unwrap();
        assert_eq!(theta.probabilities().unwrap()[6], 0.0);
        assert_eq!(
            theta
                .compare_expectation(&[0.1, 0.1, 0.1, 0.1, 0.1, 0.1, f64::MAX], 0.1)
                .unwrap(),
            Ordering::Equal
        );
    }

    #[test]
    fn risk_product_comparison_preserves_subnormal_overflow_and_cancellation() {
        let tiny = f64::from_bits(1);
        let theta = ThetaMeasure::new(vec![tiny]).unwrap();
        assert_eq!(
            theta.compare_expectation(&[tiny], 0.0).unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            theta.compare_expectation(&[-tiny], 0.0).unwrap(),
            Ordering::Less
        );
        let huge = ThetaMeasure::new(vec![f64::MAX; 2]).unwrap();
        assert_eq!(
            huge.compare_expectation(&[f64::MAX; 2], f64::MAX).unwrap(),
            Ordering::Equal
        );
        assert_eq!(
            huge.compare_expectation(&[f64::MAX; 2], f64::MAX.next_down())
                .unwrap(),
            Ordering::Greater
        );
        let mixed = ThetaMeasure::new(vec![1.0; 3]).unwrap();
        assert_eq!(
            mixed
                .compare_expectation(&[1e300, 1.0, -1e300], 0.0)
                .unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            mixed
                .compare_expectation(&[1e300, -1.0, -1e300], 0.0)
                .unwrap(),
            Ordering::Less
        );
        assert!(
            ThetaMeasure::new(vec![tiny, f64::MAX])
                .unwrap()
                .probabilities()
                .is_err()
        );
        assert!(positive_product(tiny, tiny).is_err());
    }
}

/// Enclose the physical atom's complete binary theta ray in probability units.
pub(super) fn theta_weights(
    atom: &super::JointBranch,
) -> Result<Vec<super::qvi::cell_enclosure::Interval>> {
    use super::qvi::cell_enclosure::Interval;

    let zero = Interval::point(0.0);
    let nonnegative = |mut interval: Interval| {
        interval.lower = interval.lower.max(0.0);
        interval
    };
    let scale = Interval::point(atom.theta.masses.iter().copied().fold(0.0, f64::max));
    let weights = atom
        .theta
        .masses
        .iter()
        .map(|&m| Interval::point(m).div_positive(scale).map(nonnegative))
        .collect::<Result<Vec<_>>>()?;
    let total = weights.iter().try_fold(zero, |s, m| s.add(*m))?;
    weights
        .into_iter()
        .map(|m| {
            let weight = m.div_positive(total)?.mul(Interval::point(atom.mass))?;
            Ok(nonnegative(weight))
        })
        .collect()
}
