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

/// Discounted realized energy and count of one set of windows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    energy: f64,
    mass: f64,
    mass_squared: f64,
}

impl Sample {
    fn scaled(self, weight: f64, squared: f64) -> Self {
        Self { energy: self.energy * weight, mass: self.mass * weight, mass_squared: self.mass_squared * squared }
    }

    fn add(&mut self, y: f64) {
        self.energy += y * y;
        self.mass += 1.;
        self.mass_squared += 1.;
    }

    fn windows(&self) -> f64 {
        let n = self.mass * self.mass / self.mass_squared;
        if n.is_finite() { n } else { 0. }
    }
}

/// One regression over every window with a nonzero regressor. An absent
/// regressor moved nothing there. Each coefficient still needs its own
/// windows: rows that never tested it cannot identify it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Combination {
    gram: Moments,
    /// The same products under squared weights, for unequal discounts.
    squared: Moments,
    covariance: [f64; 2],
    all: Sample,
    /// Windows that tested each regressor.
    tested: [Sample; 2],
}

impl Combination {
    fn scaled(&self, weight: f64, squared: f64) -> Self {
        Self {
            gram: self.gram.map(|v| v * weight),
            squared: self.squared.map(|v| v * squared),
            covariance: self.covariance.map(|v| v * weight),
            all: self.all.scaled(weight, squared),
            tested: self.tested.map(|s| s.scaled(weight, squared)),
        }
    }

    pub(super) fn with(&self, decay: f64, f: [f64; 2], y: f64) -> Result<Self> {
        let mut next = self.scaled(decay, decay * decay);
        if f != [0.; 2] {
            accumulate(&mut next.gram, f, 1.);
            accumulate(&mut next.squared, f, 1.);
            for (sum, v) in next.covariance.iter_mut().zip(f) { *sum += v * y; }
            next.all.add(y);
            for (sample, v) in next.tested.iter_mut().zip(f) {
                if v != 0. { sample.add(y); }
            }
        }
        if next.gram.iter().chain(&next.squared).chain(&next.covariance).chain([&next.all.energy])
            .any(|v| !v.is_finite())
        {
            return Err("nonfinite forecast combination".into());
        }
        Ok(next)
    }

    /// The imbalance evidence of this horizon for another one. A window
    /// counts as the share of time the two horizons have in common, so the
    /// sample shrinks as well as its weight. A Hawkes displacement is a
    /// forecast over its own horizon and does not transfer.
    pub(super) fn transferred(&self, from_ns: u64, to_ns: u64) -> Self {
        let share = from_ns.min(to_ns) as f64 / from_ns.max(to_ns) as f64;
        let imbalance = Self {
            gram: [self.gram[0], 0., 0.],
            squared: [self.squared[0], 0., 0.],
            covariance: [self.covariance[0], 0.],
            all: self.tested[0],
            tested: [self.tested[0], Sample::default()],
        };
        imbalance.scaled(share, share)
    }

    /// One coefficient alone. Without a residual degree of freedom its
    /// error is not identified, so neither is the coefficient.
    fn single(&self, j: usize) -> Option<f64> {
        let (g, r) = (self.gram[2 * j], self.covariance[j]);
        (self.tested[j].windows() > 1. && g > 0. && r > 0.).then(|| r / g)
    }

    /// Ticks per unit of imbalance on the imbalance alone.
    pub(super) fn imbalance_slope(&self) -> Option<f64> {
        self.single(0)
    }

    /// Exact active set. The interior stationary point is the optimum
    /// whenever it is feasible, otherwise the better single regressor is.
    pub(super) fn weights(&self) -> [f64; 2] {
        if self.all.windows() > 2. && self.tested.iter().all(|s| s.windows() > 1.)
            && let Some(a) = influence(&self.gram, self.covariance).filter(|a| a.iter().all(|x| *x > 0.))
        {
            return a;
        }
        let single = [0, 1].map(|j| self.single(j));
        let gain = [0, 1].map(|j| single[j].map_or(0., |a| a * self.covariance[j]));
        let j = usize::from(gain[1] > gain[0]);
        let mut a = [0.; 2];
        a[j] = single[j].unwrap_or(0.);
        a
    }

    /// Sampling variance of aᵀf from the coefficients alone, with the
    /// residual of the windows that tested them. It carries the leverage of
    /// an origin larger than that history.
    pub(super) fn variance(&self, a: [f64; 2], f: [f64; 2]) -> Result<f64> {
        let fitted = a.iter().filter(|x| **x > 0.).count() as f64;
        if fitted == 0. { return Ok(0.); }
        let (sample, g) = if fitted == 2. {
            (&self.all, influence(&self.gram, f).ok_or("unidentified forecast combination")?)
        } else {
            let j = usize::from(a[1] > 0.);
            let mut g = [0.; 2];
            g[j] = f[j] / self.gram[2 * j];
            (&self.tested[j], g)
        };
        let windows = sample.windows();
        let explained = a[0] * self.covariance[0] + a[1] * self.covariance[1];
        let residual = (sample.energy - explained).max(0.) / sample.mass * windows / (windows - fitted);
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
    // Windows that tested one regressor still count beside a joint one.
    let mixed = fitted(&[([1., 0.], 1.), ([1., 0.], 1.), ([0., 1.], 1.), ([0., 1.], 1.), ([1., 1.], 9.)]);
    assert_eq!(mixed.weights(), [2.75; 2]);
}

#[test]
fn a_few_joint_windows_do_not_discard_the_inherited_evidence() {
    let held = fitted(&[([1., 0.], 1.); 4]).transferred(20, 10);
    assert_eq!((held.all.windows(), held.imbalance_slope()), (2., Some(1.)));
    let c = [([1., 1.], 5.), ([1., -1.], 3.), ([1., 2.], 6.)].iter()
        .fold(held, |c, (f, y)| c.with(1., *f, *y).unwrap());
    // Those three alone fit [4, 1] exactly.
    let a = c.weights();
    assert!((a[0] - 34. / 13.).abs() < 1e-12 && (a[1] - 19. / 13.).abs() < 1e-12);
    assert!(c.variance(a, [1., 1.]).unwrap() > 0.);
    // A quarter of four windows leaves one: no slope.
    assert_eq!(fitted(&[([1., 0.], 1.); 4]).transferred(10, 40).weights(), [0.; 2]);
}

#[test]
fn weights_minimize_the_squared_error_over_nonnegative_coefficients() {
    // Deterministic rows of every sign pattern, with missing regressors.
    let mut seed = 1u64;
    let mut draw = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    let mut seen = [0; 3];
    for _ in 0..2000 {
        let rows: Vec<_> = (0..6).map(|_| {
            let mut v = || draw(9) as f64 - 4.;
            ([v(), v()], v())
        }).collect();
        let c = fitted(&rows);
        if c.tested.iter().any(|s| s.windows() < 2.) { continue; }
        let a = c.weights();
        let loss = |a: [f64; 2]| rows.iter()
            .map(|(f, y)| (y - a[0] * f[0] - a[1] * f[1]).powi(2)).sum::<f64>();
        let best = loss(a);
        assert!(a.iter().all(|x| *x >= 0.));
        // The problem is convex: no feasible step may improve it.
        for step in [1e-3, 0.1, 1.] {
            for d in [[1., 0.], [0., 1.], [1., 1.], [1., -1.]] {
                for sign in [-1., 1.] {
                    let b = [0, 1].map(|j| (a[j] + sign * step * d[j]).max(0.));
                    assert!(best <= loss(b) + 1e-9, "{rows:?} {a:?} {b:?}");
                }
            }
        }
        seen[a.iter().filter(|x| **x > 0.).count()] += 1;
    }
    assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
}
