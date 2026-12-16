//! Inference at a single decision cut. All branches read the same ordered paths.
//! The search scale bounds an expected Gaussian multiplier maximum conditional
//! on the realized influence columns. It is not a confidence level.
use super::{MAX_ROWS, Score};
use std::f64::consts::PI;

#[derive(Default, Clone, Copy)]
pub(in crate::control) struct Point {
    pub(super) mass: f64,
    pub(super) influence: f64,
    pub(super) filled: bool,
    pub(super) changed: bool,
    // Signs before centering the influence function. A row may support
    // both signs through different command/rank outcomes.
    pub(super) fill_sign: [bool; 2],
}

/// Include a calibrated class's changing mass AND its tilted conditional mean.
/// Holding post and tilt parameters fixed, this is the derivative of the
/// self-normalized estimate w.r.t. a log perturbation of a path's base mass.
pub(super) fn influence(
    class_share: f64,
    weight: f64,
    gain: f64,
    mean: f64,
    class_mean: f64,
) -> f64 {
    weight * (gain - class_mean) + class_share * (class_mean - mean)
}

#[derive(Clone)]
pub(in crate::control) struct Mixture {
    pub(super) points: [Point; MAX_ROWS],
}
impl Default for Mixture {
    fn default() -> Self {
        Self {
            points: [Point::default(); MAX_ROWS],
        }
    }
}
impl Mixture {
    pub(in crate::control) fn add(&mut self, source: &[Point], probability: f64) {
        if probability == 0. {
            return;
        }
        for (a, b) in self.points.iter_mut().zip(source) {
            a.mass += probability * b.mass;
            a.influence += probability * b.influence;
            a.filled |= b.filled;
            a.changed |= b.changed;
            a.fill_sign[0] |= b.fill_sign[0];
            a.fill_sign[1] |= b.fill_sign[1];
        }
    }
    pub(in crate::control) fn clear(&mut self, n: usize) {
        self.points[..n].fill(Point::default());
    }
    pub(in crate::control) fn restore(&mut self, saved: &[Point]) {
        self.points[..saved.len()].copy_from_slice(saved);
    }
    pub(in crate::control) fn rows(&self, n: usize) -> &[Point] {
        &self.points[..n]
    }
}

#[derive(Default)]
struct Pairs {
    mass: f64,
    cross: f64,
    squares: f64,
}
impl Pairs {
    fn add(&mut self, p: f64, d: f64) {
        // Avoid 1 - sum(p²) when one weight rounds to one.
        self.cross += 2. * self.mass * p;
        self.mass += p;
        self.squares += d * d;
    }
    fn error(&self, reason: &'static str) -> Result<f64, &'static str> {
        if self.cross <= 0. {
            return Err(reason);
        }
        let v = self.squares / self.cross;
        if v.is_finite() {
            Ok(v.sqrt())
        } else {
            Err("Unknown: nonfinite influence variance")
        }
    }
}

pub(in crate::control) struct Column {
    // Partial sums of contiguous blocks. The Bartlett kernel has this
    // explicit square root including both ends, so no dense HAC is needed.
    data: [f64; MAX_ROWS * 2],
    len: usize,
    tapered: bool,
    homogeneous: bool,
    pub(in crate::control) se: f64,
}
impl Column {
    pub(in crate::control) fn measure(
        paths: &[Point],
        index: &[usize],
        blocks: usize,
        score: &mut Score,
    ) -> Result<Self, &'static str> {
        if blocks < 2 {
            return Err("Unknown: insufficient effective blocks");
        }
        let mut by_block = [Point::default(); MAX_ROWS];
        let mut iid = Pairs::default();
        score.signed_rows = [0; 2];
        for (p, &i) in paths.iter().zip(index) {
            for (n, active) in score.signed_rows.iter_mut().zip(p.fill_sign) {
                *n += u32::from(active);
            }
            let a = &mut by_block[i];
            a.mass += p.mass;
            a.influence += p.influence;
            a.filled |= p.filled;
            a.changed |= p.changed;
            iid.add(p.mass, p.influence);
        }
        score.independent = iid.error("Unknown: insufficient effective paths")?;
        let mut clustered = Pairs::default();
        let input = &by_block[..blocks];
        score.fill_blocks = 0;
        score.gain_blocks = 0;
        let mut mass2 = 0.;
        let mut sum_scaled = 0.;
        for a in input {
            mass2 += a.mass * a.mass;
            if a.mass > 0. {
                // Scale before squaring. Tiny nonzero support must not
                // disappear even when a.mass^2 rounds to zero.
                sum_scaled += (a.influence / a.mass.sqrt()).powi(2);
            } else if a.influence != 0. {
                return Err("Unknown: influence without block mass");
            }
            clustered.add(a.mass, a.influence);
            score.fill_blocks += usize::from(a.filled);
            score.gain_blocks += usize::from(a.changed);
        }
        score.clustered = clustered.error("Unknown: insufficient effective blocks")?;
        // Under equal block variances a concentrated kernel can make
        // sandwich residuals vanish on the dominant observation. The
        // equal-variance estimate uses weighted dispersion times sum p².
        score.homogeneous = ((sum_scaled / clustered.cross) * mass2).sqrt();
        if !score.homogeneous.is_finite() {
            return Err("Unknown: nonfinite concentration variance");
        }
        // L grows sublinearly with support. Include observations at the
        // window edges via zero extension, not circular wraparound.
        let mut width = 1_usize;
        while (width + 1_usize).pow(3) <= blocks {
            width += 1;
        }
        let mut result = Self {
            data: [0.; MAX_ROWS * 2],
            len: blocks + width - 1,
            tapered: true,
            homogeneous: false,
            se: 0.,
        };
        let mut window = 0.;
        let mut sum = 0.;
        for i in 0..result.len {
            if i < blocks {
                window += input[i].influence;
            }
            if i >= width {
                window -= input[i - width].influence;
            }
            result.data[i] = window;
            sum += window * window;
        }
        score.hac = (sum / (width as f64 * clustered.cross)).sqrt();
        if !score.hac.is_finite() {
            return Err("Unknown: nonfinite serial variance");
        }
        // Supremum over mixtures of white block multipliers and the
        // Bartlett dependence model. No discount for negative serial noise.
        let norm = if score.homogeneous > score.hac.max(score.clustered) {
            result.tapered = false;
            result.homogeneous = true;
            result.len = blocks;
            for (d, b) in result.data.iter_mut().zip(input) {
                *d = if b.mass > 0. {
                    b.influence / b.mass.sqrt()
                } else {
                    0.
                };
            }
            sum_scaled.sqrt()
        } else if score.hac > score.clustered {
            sum.sqrt()
        } else {
            result.tapered = false;
            result.len = blocks;
            for (d, b) in result.data.iter_mut().zip(input) {
                *d = b.influence;
            }
            clustered.squares.sqrt()
        };
        result.se = score.clustered.max(score.hac).max(score.homogeneous);
        if norm > 0. {
            for x in &mut result.data[..result.len] {
                *x /= norm;
            }
        }
        // Removing the sole contributing block leaves Keep exactly tied.
        // Apply this support check to each rank as well as the mixture.
        score.sampling = if score.gain_blocks < 2 {
            result.se.max(score.gain.abs())
        } else {
            result.se
        };
        Ok(result)
    }
    fn distance(&self, other: &Self) -> f64 {
        // Work with differences directly so identical columns cancel exactly.
        if self.homogeneous != other.homogeneous
            || self.tapered != other.tapered
            || self.len != other.len
        {
            return 2_f64.sqrt();
        }
        let (mut minus, mut plus) = (0_f64, 0_f64);
        for (&x, &y) in self.data[..self.len].iter().zip(&other.data) {
            minus += (x - y).powi(2);
            plus += (x + y).powi(2);
        }
        minus.min(plus).sqrt()
    }
}

/// One shared witness per action shape (bid, ask, pair). Retain the full
/// log-moment budget for unseen columns, including interrupted searches.
#[derive(Default)]
pub(in crate::control) struct Search {
    anchors: [Option<Column>; 3],
    savings: f64,
    seen: usize,
}
impl Search {
    pub(in crate::control) fn charge(
        &mut self,
        shape: usize,
        column: Column,
        slots: usize,
    ) -> Result<f64, &'static str> {
        if slots == 0 || self.seen >= slots {
            return Err("Unknown: selection family overflow");
        }
        self.seen += 1;
        let t = (2. * (2. * slots as f64).ln()).sqrt();
        if column.se > 0. {
            if let Some(old) = &self.anchors[shape] {
                // In a shared Gaussian multiplier law the increment of
                // E max exp(t Z) above one existing signed column, divided
                // by exp(t²/2), is 2 Φ(t ||u-v||/2)-1. Bound Φ' by φ(0).
                // Pair each sign with its closer sign in the anchor.
                // Charge at least the chord relative to orthogonality.
                // Independent or unavailable directions spend their full slot.
                let extra = (t.max(PI.sqrt()) * old.distance(&column) / (2. * PI).sqrt()).min(1.);
                self.savings += 1. - extra;
            } else {
                self.anchors[shape] = Some(column);
            }
        }
        // Savings at t remain valid at the smaller optimized argument.
        let envelope = (slots as f64 - self.savings).max(1.);
        Ok((2. * (2. * envelope).ln()).sqrt())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn column(x: &[f64]) -> Column {
        let points: Vec<_> = x
            .iter()
            .map(|&v| Point {
                mass: 1. / x.len() as f64,
                influence: v,
                filled: true,
                changed: true,
                fill_sign: [false; 2],
            })
            .collect();
        let index: Vec<_> = (0..x.len()).collect();
        Column::measure(&points, &index, x.len(), &mut Score::default()).unwrap()
    }
    #[test]
    fn aligned_branches_cancel_only_with_opposite_paths() {
        let a = [
            Point {
                mass: 0.5,
                influence: 0.5,
                filled: true,
                changed: true,
                fill_sign: [false; 2],
            },
            Point {
                mass: 0.5,
                influence: -0.5,
                filled: false,
                changed: true,
                fill_sign: [false; 2],
            },
        ];
        for (b, expected) in [(a, 1.), ([a[1], a[0]], 0.)] {
            let mut mix = Mixture::default();
            mix.add(&a, 0.5);
            mix.add(&b, 0.5);
            let joint = Column::measure(mix.rows(2), &[0, 1], 2, &mut Score::default()).unwrap();
            assert_eq!(joint.se, expected);
        }
    }
    #[test]
    fn duplicates_and_sign_reversals_share_the_search_budget_but_unseen_slots_do_not() {
        let mut search = Search::default();
        let first = search.charge(0, column(&[1., -1.]), 3).unwrap();
        let second = search.charge(0, column(&[-1., 1.]), 3).unwrap();
        let third = search.charge(0, column(&[1., -1.]), 3).unwrap();
        assert_eq!(first, (2. * 6_f64.ln()).sqrt());
        assert_eq!(second, (2. * 4_f64.ln()).sqrt());
        assert_eq!(third, (2. * 2_f64.ln()).sqrt());
        assert!(search.charge(0, column(&[1., -1.]), 3).is_err());
        let mut search = Search::default();
        let a = search.charge(0, column(&[1., -1., 0., 0.]), 2).unwrap();
        assert!(
            (a - search.charge(0, column(&[0., 0., 1., -1.]), 2).unwrap()).abs() <= f64::EPSILON
        );
    }
    #[test]
    fn class_and_within_class_influence_match_log_weight_derivatives() {
        // First two rows share a fill class, the last has no fill.
        let f = |v: [f64; 3]| {
            let mass = (v[0] + v[1]) * 2.;
            mass / (mass + v[2]) * (3. * v[0] - v[1]) / (3. * v[0] + v[1])
        };
        let b = [0.2, 0.3, 0.5];
        let base = f(b);
        let m = 2. / 3.;
        for i in 0..3 {
            let h = f64::EPSILON.cbrt();
            let mut l = b;
            let mut r = b;
            l[i] *= (-h).exp();
            r[i] *= h.exp();
            let derivative = (f(r) - f(l)) / (2. * h);
            let analytic = influence(
                (b[i] / 0.5) * if i < 2 { m } else { 1. - m },
                [m * 2. / 3., m / 3., 1. - m][i],
                [1., -1., 0.][i],
                base,
                if i < 2 { 1. / 3. } else { 0. },
            );
            assert!((derivative - analytic).abs() < 1e-9);
        }
    }

    #[test]
    fn near_singleton_weights_cannot_fabricate_zero_error() {
        let epsilon = 1e-200;
        let paths = [
            Point {
                mass: 1.,
                influence: 0.,
                ..Default::default()
            },
            Point {
                mass: epsilon,
                influence: -epsilon,
                ..Default::default()
            },
        ];
        let mut score = Score::default();
        let col = Column::measure(&paths, &[0, 1], 2, &mut score).unwrap();
        assert!((col.se - 0.5_f64.sqrt()).abs() < 1e-14);
        let zero = [paths[0], Point::default()];
        assert!(Column::measure(&zero, &[0, 1], 2, &mut score).is_err());
    }

    #[test]
    fn rank_and_mixture_need_more_than_one_gain_block() {
        let paths = [
            Point {
                mass: 0.75,
                changed: true,
                ..Default::default()
            },
            Point {
                mass: 0.25,
                ..Default::default()
            },
        ];
        let mut score = Score {
            gain: 0.5,
            ..Score::default()
        };
        Column::measure(&paths, &[0, 1], 2, &mut score).unwrap();
        assert_eq!(score.sampling, 0.5);
    }

    #[test]
    fn positive_serial_dependence_increases_error() {
        let x = column(&[1., 1., 1., 1., -1., -1., -1., -1.]);
        let y = column(&[1., -1., 1., -1., 1., -1., 1., -1.]);
        assert!(x.se > y.se);
    }
}
