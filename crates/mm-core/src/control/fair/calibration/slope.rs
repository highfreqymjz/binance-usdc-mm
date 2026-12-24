//! Ticks per unit of external touch imbalance: a regression through the
//! origin of the realized change over closed, non-overlapping windows on
//! the imbalance frozen at their origins.
use crate::Result;
use serde::{Deserialize, Serialize};

/// Discounted sums over the windows with a nonzero imbalance. The others
/// test nothing and only age the evidence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Slope {
    square: f64,
    /// The same sum under squared weights, for unequal discounts.
    square_squared: f64,
    covariance: f64,
    energy: f64,
    mass: f64,
    mass_squared: f64,
}

impl Slope {
    fn scaled(self, weight: f64, squared: f64) -> Self {
        Self {
            square: self.square * weight,
            square_squared: self.square_squared * squared,
            covariance: self.covariance * weight,
            energy: self.energy * weight,
            mass: self.mass * weight,
            mass_squared: self.mass_squared * squared,
        }
    }

    pub(super) fn with(self, decay: f64, imbalance: f64, change: f64) -> Result<Self> {
        let mut next = self.scaled(decay, decay * decay);
        if imbalance != 0. {
            next.square += imbalance * imbalance;
            next.square_squared += imbalance * imbalance;
            next.covariance += imbalance * change;
            next.energy += change * change;
            next.mass += 1.;
            next.mass_squared += 1.;
        }
        if [next.square, next.covariance, next.energy].iter().any(|v| !v.is_finite()) {
            return Err("nonfinite imbalance regression".into());
        }
        Ok(next)
    }

    /// This evidence for another horizon. A window counts as the share of
    /// time the two horizons have in common, so the sample shrinks as well
    /// as its weight.
    pub(super) fn transferred(self, from_ns: u64, to_ns: u64) -> Self {
        let share = from_ns.min(to_ns) as f64 / from_ns.max(to_ns) as f64;
        self.scaled(share, share)
    }

    fn windows(self) -> f64 {
        let n = self.mass * self.mass / self.mass_squared;
        if n.is_finite() { n } else { 0. }
    }

    /// None without a residual degree of freedom, where its error is not
    /// identified, and without positive covariance.
    pub(super) fn value(self) -> Option<f64> {
        (self.windows() > 1. && self.square > 0. && self.covariance > 0.)
            .then(|| self.covariance / self.square)
    }

    /// Sampling variance of the displacement at one imbalance. It carries
    /// the leverage of an imbalance larger than that history.
    pub(super) fn variance(self, imbalance: f64) -> Result<f64> {
        let Some(slope) = self.value() else { return Ok(0.) };
        let windows = self.windows();
        let residual = (self.energy - slope * self.covariance).max(0.) / self.mass * windows / (windows - 1.);
        let variance = residual * self.square_squared * (imbalance / self.square).powi(2);
        if !variance.is_finite() { return Err("nonfinite slope variance".into()); }
        Ok(variance)
    }
}

#[cfg(test)]
fn fitted(rows: &[(f64, f64)]) -> Slope {
    rows.iter().fold(Slope::default(), |s, (i, y)| s.with(1., *i, *y).unwrap())
}

#[test]
fn slope_needs_two_informative_windows_and_positive_covariance() {
    // One tiny imbalance would extrapolate a thousandfold.
    let mut rows = vec![(0., 0.); 5];
    rows.push((0.02, 4.));
    assert_eq!(fitted(&rows).value(), None);
    rows.push((0.02, 0.));
    let s = fitted(&rows);
    assert!((s.value().unwrap() - 100.).abs() < 1e-9);
    assert!((s.variance(0.02).unwrap() - 4.).abs() < 1e-9);
    assert!((s.variance(0.2).unwrap() - 400.).abs() < 1e-6);
    assert_eq!(fitted(&[(0.5, -1.), (-0.5, 1.)]).value(), None);
    assert_eq!(fitted(&[(0.5, -1.), (-0.5, 1.)]).variance(1.).unwrap(), 0.);
}

#[test]
fn borrowed_windows_keep_the_slope_and_count_for_less() {
    let s = fitted(&[(0.5, 1.); 4]);
    let half = s.transferred(20, 10);
    assert_eq!((half.value(), half.windows()), (Some(2.), 2.));
    assert_eq!(half, s.transferred(10, 20));
    // A quarter of four windows leaves one.
    assert_eq!(s.transferred(10, 40).value(), None);
}
