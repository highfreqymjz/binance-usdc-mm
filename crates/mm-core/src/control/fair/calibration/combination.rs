//! Published displacement as a nonnegative combination of two forecasts.
//! Moments come only from closed, non-overlapping windows of one horizon,
//! each pairing the realized displacement with forecasts frozen at its origin.
use crate::Result;
use serde::{Deserialize, Serialize};

/// Symmetric second moments [00, 01, 11] of two regressors.
pub(super) type Moments = [f64; 3];

pub(super) fn accumulate(m: &mut Moments, v: [f64; 2], weight: f64) {
    for (slot, product) in m.iter_mut().zip([v[0] * v[0], v[0] * v[1], v[1] * v[1]]) {
        *slot += weight * product;
    }
}

pub(super) fn quadratic(m: &Moments, v: [f64; 2]) -> f64 {
    (v[0] * v[0] * m[0] + 2. * v[0] * v[1] * m[1] + v[1] * v[1] * m[2]).max(0.)
}

// None when the determinant is within the rounding error of its two terms.
fn determinant(g: &Moments) -> Option<f64> {
    let diagonal = g[0] * g[2];
    let det = diagonal - g[1] * g[1];
    (det > 4. * f64::EPSILON * diagonal).then_some(det)
}

/// G⁻¹v, or None without two identified directions.
pub(super) fn influence(g: &Moments, v: [f64; 2]) -> Option<[f64; 2]> {
    let det = determinant(g)?;
    let x = [(v[0] * g[2] - v[1] * g[1]) / det, (v[1] * g[0] - v[0] * g[1]) / det];
    x.iter().all(|x| x.is_finite()).then_some(x)
}

/// The better single regressor with positive covariance, or neither.
fn strongest(g: &Moments, r: [f64; 2]) -> [f64; 2] {
    let gain = [0, 1].map(|j| {
        if r[j] > 0. && g[2 * j] > 0. { r[j] * r[j] / g[2 * j] } else { 0. }
    });
    let j = usize::from(gain[1] > gain[0]);
    let mut a = [0.; 2];
    if gain[j] > 0. { a[j] = r[j] / g[2 * j]; }
    a
}

/// Exact active set of min ½aᵀGa − rᵀa over a ≥ 0. By convexity the
/// interior stationary point is the optimum whenever it is feasible.
pub(super) fn nonnegative(g: &Moments, r: [f64; 2]) -> [f64; 2] {
    influence(g, r).filter(|a| a.iter().all(|x| *x > 0.)).unwrap_or_else(|| strongest(g, r))
}

fn active(a: [f64; 2]) -> f64 {
    a.iter().filter(|x| **x > 0.).count() as f64
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Combination {
    gram: Moments,
    /// The same products under squared weights, for unequal discounts.
    squared: Moments,
    covariance: [f64; 2],
    energy: f64,
}

impl Combination {
    pub(super) fn with(&self, decay: f64, f: [f64; 2], y: f64) -> Result<Self> {
        let mut next = Self {
            gram: self.gram.map(|v| v * decay),
            squared: self.squared.map(|v| v * decay * decay),
            covariance: [0, 1].map(|j| self.covariance[j] * decay + f[j] * y),
            energy: self.energy * decay + y * y,
        };
        accumulate(&mut next.gram, f, 1.);
        accumulate(&mut next.squared, f, 1.);
        if next.gram.iter().chain(&next.squared).chain(&next.covariance).chain([&next.energy])
            .any(|v| !v.is_finite())
        {
            return Err("nonfinite forecast combination".into());
        }
        Ok(next)
    }

    /// A fit that leaves no residual degree of freedom has no identified
    /// error, so its coefficients are not identified either.
    pub(super) fn weights(&self, windows: f64) -> [f64; 2] {
        let mut a = nonnegative(&self.gram, self.covariance);
        if active(a) == 2. && windows <= 2. { a = strongest(&self.gram, self.covariance); }
        if windows > active(a) { a } else { [0.; 2] }
    }

    /// Sampling variance of aᵀf from the coefficients alone. It carries the
    /// leverage of an origin larger than the history that fitted them.
    pub(super) fn variance(&self, mass: f64, windows: f64, a: [f64; 2], f: [f64; 2]) -> Result<f64> {
        let fitted = active(a);
        if fitted == 0. { return Ok(0.); }
        let g = if fitted == 2. {
            influence(&self.gram, f).ok_or("unidentified forecast combination")?
        } else {
            [0, 1].map(|j| if a[j] > 0. { f[j] / self.gram[2 * j] } else { 0. })
        };
        let explained = a[0] * self.covariance[0] + a[1] * self.covariance[1];
        let residual = (self.energy - explained).max(0.) / mass * windows / (windows - fitted);
        let variance = residual * quadratic(&self.squared, g);
        if !variance.is_finite() { return Err("nonfinite combination variance".into()); }
        Ok(variance)
    }
}

#[cfg(test)]
fn fitted(rows: &[([f64; 2], f64)]) -> Combination {
    rows.iter().fold(Combination::default(), |c, (f, y)| c.with(1., *f, *y).unwrap())
}

#[test]
fn harmful_predictor_gets_zero_and_the_other_is_refitted_alone() {
    // y = 2 f0 − f1. The clipped joint solution would keep 2, not 1.5.
    let c = fitted(&[([1., 1.], 1.), ([1., 0.], 2.), ([0., 1.], -1.)]);
    assert_eq!(c.weights(3.), [1.5, 0.]);
    let none = fitted(&[([1., 0.], -1.), ([0., 1.], -1.), ([1., 1.], -2.)]);
    assert_eq!(none.weights(3.), [0.; 2]);
    let both = fitted(&[([1., 0.], 2.), ([0., 1.], 3.), ([1., 1.], 5.)]);
    assert_eq!(both.weights(3.), [2., 3.]);
}

#[test]
fn duplicate_predictors_share_one_coefficient() {
    let c = fitted(&[([1., 1.], 1.), ([2., 2.], 2.), ([3., 3.], 3.)]);
    assert_eq!(c.weights(3.), [1., 0.]);
}

#[test]
fn one_window_cannot_identify_a_coefficient() {
    // An exact fit of one tiny forecast would extrapolate a thousandfold.
    let c = fitted(&[([0.001, 0.], 1.)]);
    assert_eq!(c.weights(1.), [0.; 2]);
    let two = c.with(1., [1., 0.], 0.).unwrap();
    let a = two.weights(2.);
    assert!(a[0] > 0. && a[1] == 0.);
    let near = two.variance(2., 2., a, [0.1, 0.]).unwrap();
    let far = two.variance(2., 2., a, [1., 0.]).unwrap();
    assert!((far / near - 100.).abs() < 1e-9);
    assert_eq!(two.variance(2., 2., [0.; 2], [1., 1.]).unwrap(), 0.);
}
