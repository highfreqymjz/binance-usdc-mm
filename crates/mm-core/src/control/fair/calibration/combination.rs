//! Published displacement as a nonnegative regression, through the origin,
//! on the external touch imbalance and the Hawkes displacement. Each closed
//! window pairs the realized displacement with both regressors at its origin.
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

/// Discounted least-squares moments of the windows that test one fit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fit {
    gram: Moments,
    /// The same products under squared weights, for unequal discounts.
    squared: Moments,
    covariance: [f64; 2],
    energy: f64,
    mass: f64,
    mass_squared: f64,
}

impl Fit {
    fn scaled(&self, weight: f64) -> Self {
        Self {
            gram: self.gram.map(|v| v * weight),
            squared: self.squared.map(|v| v * weight * weight),
            covariance: self.covariance.map(|v| v * weight),
            energy: self.energy * weight,
            mass: self.mass * weight,
            mass_squared: self.mass_squared * weight * weight,
        }
    }

    /// A window whose forecast is absent or zero says nothing about the
    /// coefficient. It only ages the evidence.
    fn with(&self, decay: f64, f: [f64; 2], y: f64, tested: bool) -> Result<Self> {
        let mut next = self.scaled(decay);
        if tested {
            accumulate(&mut next.gram, f, 1.);
            accumulate(&mut next.squared, f, 1.);
            for (sum, v) in next.covariance.iter_mut().zip(f) { *sum += v * y; }
            next.energy += y * y;
            next.mass += 1.;
            next.mass_squared += 1.;
        }
        if next.gram.iter().chain(&next.squared).chain(&next.covariance).chain([&next.energy])
            .any(|v| !v.is_finite())
        {
            return Err("nonfinite forecast combination".into());
        }
        Ok(next)
    }

    fn windows(&self) -> f64 {
        let n = self.mass * self.mass / self.mass_squared;
        if n.is_finite() { n } else { 0. }
    }

    /// A fit that leaves no residual degree of freedom has no identified
    /// error, so its coefficients are not identified either.
    fn weights(&self) -> Option<[f64; 2]> {
        let a = nonnegative(&self.gram, self.covariance);
        (active(a) > 0. && self.windows() > active(a)).then_some(a)
    }

    fn explained(&self, a: [f64; 2]) -> f64 {
        a[0] * self.covariance[0] + a[1] * self.covariance[1]
    }
}

/// One fit per predictor on the windows where it moved the price, and the
/// joint fit where both did. They coincide with the exact active set of a
/// single regression once every window carries both forecasts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Combination {
    alone: [Fit; 2],
    joint: Fit,
}

impl Combination {
    pub(super) fn with(&self, decay: f64, f: [f64; 2], y: f64) -> Result<Self> {
        let tested = f.map(|v| v != 0.);
        Ok(Self {
            alone: [
                self.alone[0].with(decay, [f[0], 0.], y, tested[0])?,
                self.alone[1].with(decay, [0., f[1]], y, tested[1])?,
            ],
            joint: self.joint.with(decay, f, y, tested == [true; 2])?,
        })
    }

    /// The imbalance evidence of this horizon for another one, weighted by
    /// the time the two share as nested windows. Repeated transfers never
    /// weigh more than a direct one. A Hawkes displacement is a forecast
    /// over its own horizon and does not transfer.
    pub(super) fn transferred(&self, from_ns: u64, to_ns: u64) -> Self {
        let overlap = from_ns.min(to_ns) as f64 / from_ns.max(to_ns) as f64;
        Self { alone: [self.alone[0].scaled(overlap), Fit::default()], joint: Fit::default() }
    }

    /// Ticks per unit of imbalance on the imbalance alone.
    pub(super) fn imbalance_slope(&self) -> Option<f64> {
        self.alone[0].weights().map(|a| a[0])
    }

    pub(super) fn weights(&self) -> [f64; 2] {
        if let Some(a) = self.joint.weights().filter(|a| active(*a) == 2.) { return a; }
        // A window without a forecast contributes no gain, so gains compare.
        let single = self.alone.each_ref().map(|fit| fit.weights().map(|a| (fit.explained(a), a)));
        match single {
            [Some((x, _)), Some((y, b))] if y > x => b,
            [Some((_, a)), _] | [None, Some((_, a))] => a,
            [None, None] => [0.; 2],
        }
    }

    /// Sampling variance of aᵀf from the coefficients alone, on the windows
    /// that fitted them. It carries the leverage of an origin larger than
    /// that history.
    pub(super) fn variance(&self, a: [f64; 2], f: [f64; 2]) -> Result<f64> {
        let fitted = active(a);
        if fitted == 0. { return Ok(0.); }
        let (fit, g) = if fitted == 2. {
            (&self.joint, influence(&self.joint.gram, f).ok_or("unidentified forecast combination")?)
        } else {
            let j = usize::from(a[1] > 0.);
            let mut g = [0.; 2];
            g[j] = f[j] / self.alone[j].gram[2 * j];
            (&self.alone[j], g)
        };
        let windows = fit.windows();
        let residual = (fit.energy - fit.explained(a)).max(0.) / fit.mass * windows / (windows - fitted);
        let variance = residual * quadratic(&fit.squared, g);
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
    // y = 2 f0 − f1. The clipped joint solution would keep 2, not 7/6.
    let c = fitted(&[([1., 1.], 1.), ([2., 1.], 3.), ([1., 2.], 0.)]);
    assert_eq!(c.weights(), [7. / 6., 0.]);
    let none = fitted(&[([1., 2.], -3.), ([2., 1.], -3.), ([1., 1.], -2.)]);
    assert_eq!(none.weights(), [0.; 2]);
    let both = fitted(&[([1., 2.], 8.), ([2., 1.], 7.), ([1., 1.], 5.)]);
    assert_eq!(both.weights(), [2., 3.]);
}

#[test]
fn duplicate_predictors_share_one_coefficient() {
    let c = fitted(&[([1., 1.], 1.), ([2., 2.], 2.), ([3., 3.], 3.)]);
    assert_eq!(c.weights(), [1., 0.]);
}

#[test]
fn one_window_cannot_identify_a_coefficient() {
    // An exact fit of one tiny forecast would extrapolate a thousandfold.
    let c = fitted(&[([0.001, 0.], 1.)]);
    assert_eq!(c.weights(), [0.; 2]);
    let two = c.with(1., [1., 0.], 0.).unwrap();
    let a = two.weights();
    assert!(a[0] > 0. && a[1] == 0.);
    let near = two.variance(a, [0.1, 0.]).unwrap();
    let far = two.variance(a, [1., 0.]).unwrap();
    assert!((far / near - 100.).abs() < 1e-9);
    assert_eq!(two.variance([0.; 2], [1., 1.]).unwrap(), 0.);
}

#[test]
fn windows_without_a_forecast_do_not_identify_its_coefficient() {
    // Six windows, but only one ever tested the imbalance forecast.
    let mut rows = vec![([0., 0.], 0.); 5];
    rows.push(([0.02, 0.], 4.));
    assert_eq!(fitted(&rows).weights(), [0.; 2]);
    // The second one leaves a residual, estimated from these two alone.
    rows.push(([0.02, 0.], 0.));
    let c = fitted(&rows);
    let a = c.weights();
    assert!((a[0] - 100.).abs() < 1e-9 && a[1] == 0.);
    assert!((c.variance(a, [0.02, 0.]).unwrap() - 4.).abs() < 1e-9);
    // One joint window cannot support two coefficients.
    let mixed = fitted(&[([1., 0.], 1.), ([1., 0.], 1.), ([0., 1.], 1.), ([0., 1.], 1.), ([1., 1.], 9.)]);
    assert!(mixed.weights().contains(&0.));
}
