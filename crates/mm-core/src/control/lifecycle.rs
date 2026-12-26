//! Statistics of a common completed spell. Do not multiply marginal means,
//! turn a missing price into a zero fill, or impute service after a cut.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JointMoments {
    /// Bid and ask, in lots. Each interval is [lower, upper].
    pub mean: [[f64; 2]; 2],
    pub second: [[f64; 2]; 2],
    /// E[fill * change of mid], in lot-ticks, WITHOUT a side sign.
    pub price_cross: [[f64; 2]; 2],
    pub paired: [f64; 2],
}

impl JointMoments {
    pub(super) fn observe(&mut self, bounds: [[i64; 2]; 2], change: f64, w: f64) {
        let [b, a] = bounds.map(|x| x.map(|n| n as f64));
        for k in 0..2 {
            self.paired[k] += w * b[k] * a[k];
            for (s, f) in [b, a].into_iter().enumerate() {
                self.mean[s][k] += w * f[k];
                self.second[s][k] += w * f[k] * f[k];
                self.price_cross[s][k] += w * change * f[k ^ usize::from(change < 0.)];
            }
        }
    }
    pub(super) fn normalize(mut self, weight: f64) -> Option<Self> {
        for x in self
            .mean
            .iter_mut()
            .flatten()
            .chain(self.second.iter_mut().flatten())
            .chain(self.price_cross.iter_mut().flatten())
            .chain(&mut self.paired)
        {
            *x /= weight;
            if !x.is_finite() {
                return None;
            }
        }
        Some(self)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Survival {
    /// Exit of one lot at the opposite touch, conditional on still waiting
    /// at the support boundary. Censored records contribute time, no event.
    pub events_per_second: f64,
    pub observed_excess_seconds: f64,
    pub censored_fraction: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Opening {
    pub spells: usize,
    pub reached_price: [usize; 2],
    pub reached_after_arrival: [usize; 2],
    pub possible_fill: [usize; 2],
    pub furthest_print: [Option<i64>; 2],
    pub distance: [Option<i64>; 2],
    pub ahead: [Option<[i64; 2]>; 2],
    /// Bid, ask, pair. Signed lot-ticks at the minimizing inventory.
    /// Entry net of width, price change, holding, exit, mark, exit risk, tail risk.
    pub components: [Option<[f64; 7]>; 3],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Attribution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<Opening>,
    pub action_index: usize,
    pub directional_age_ns: Option<u64>,
    pub moments: Option<JointMoments>,
    /// Long, short. No observation beyond support is not a zero hazard.
    pub survival: [Option<Survival>; 2],
    /// Same peer and same cut, in tick-lots. Missing alternatives stay missing.
    pub amend_minus_keep: [Option<f64>; 2],
    pub keep_minus_cancel: [Option<f64>; 2],
    pub chosen_minus_base: Option<f64>,
}

pub(super) fn delta(
    scores: &[Option<f64>; 9],
    after: [usize; 2],
    before: [usize; 2],
) -> Option<f64> {
    let at = |a: [usize; 2]| scores[a[0] + 3 * a[1]];
    let d = at(after)? - at(before)?;
    d.is_finite().then_some(d)
}

impl Attribution {
    pub(super) fn compare(&mut self, v: &[Option<f64>; 9], chosen: [usize; 2], base: [usize; 2]) {
        self.chosen_minus_base = delta(v, chosen, base);
        for s in 0..2 {
            let a = |k| {
                let mut x = chosen;
                x[s] = k;
                x
            };
            self.amend_minus_keep[s] = delta(v, a(2), a(1));
            self.keep_minus_cancel[s] = delta(v, a(1), a(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opposite_paths_are_not_independent() {
        let mut k = JointMoments::default();
        k.observe([[2, 2], [0, 0]], -3., 1.);
        k.observe([[0, 0], [2, 2]], 3., 1.);
        let x = k.normalize(2.).unwrap();
        assert_eq!(x.mean, [[1.; 2]; 2]);
        assert_eq!(x.second, [[2.; 2]; 2]);
        assert_eq!(x.paired, [0.; 2]);
        assert_eq!(x.price_cross, [[-3.; 2], [3.; 2]]);
    }
    #[test]
    fn adverse_move_reverses_interval_and_empty_path_counts() {
        let mut k = JointMoments::default();
        k.observe([[1, 3], [0, 2]], -2., 2.);
        let x = k.normalize(4.).unwrap();
        assert_eq!(x.price_cross[0], [-3., -1.]);
        assert_eq!(x.paired, [0., 3.]);
    }
    #[test]
    fn compare_does_not_move_the_peer() {
        let mut v = [None; 9];
        v[0] = Some(0.);
        v[1] = Some(100.);
        v[7] = Some(2.);
        v[8] = Some(3.);
        let mut a = Attribution::default();
        a.compare(&v, [2, 2], [0, 0]);
        assert_eq!(a.amend_minus_keep, [Some(1.), None]);
        assert_eq!(a.chosen_minus_base, Some(3.));
    }
}

/// Fraction of displayed side mass shared with this completed spell.
/// If either observation lacks depth, keep its original discount weight.
pub(super) fn overlap(current: Option<[i64; 2]>, history: Option<[i64; 2]>) -> f64 {
    let share = |x: [i64; 2]| {
        let [b, a] = x;
        (b > 0 && a > 0).then(|| b as f64 / (b as f64 + a as f64))
    };
    match (current.and_then(share), history.and_then(share)) {
        (Some(x), Some(y)) => 1. - (x - y).abs(),
        _ => 1.,
    }
}

#[test]
fn conditioning_requires_both_observations() {
    assert_eq!(overlap(Some([9, 1]), None), 1.);
    assert_eq!(overlap(Some([0, 1]), Some([2, 2])), 1.);
    assert!((overlap(Some([9, 1]), Some([1, 9])) - 0.2).abs() < 1e-12);
}
