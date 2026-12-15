use super::inventory::SolverWork;
use crate::Result;

use super::interval::Interval;
pub(crate) fn poisson_weight(tails: &PoissonTails, step: u64) -> Result<Interval> {
    pmf_interval(tails.pmf(step))
}

pub(crate) fn pmf_interval((weight, error): (f64, f64)) -> Result<Interval> {
    if !error.is_finite() || error >= 1.0 {
        return Interval::new(0.0, 1.0);
    }
    let error = Interval::point(error);
    let one = Interval::point(1.0);
    let estimate = Interval::point(weight);
    let lower = estimate.div_positive(one.add(error)?)?.lower.next_down();
    // A subnormal (including zero) needs one absolute rounding unit
    // before correcting the relative error of the exponential.
    let numerator = if weight < f64::MIN_POSITIVE {
        Interval::point(weight.next_up())
    } else {
        estimate
    };
    let upper = numerator.div_positive(one.sub(error)?)?.upper.next_up();
    Interval::new(lower.max(0.0), upper.min(1.0))
}

const EPS: f64 = f64::EPSILON;

/// ln Γ(z) for z ≥ 1 (Lanczos, g = 7, nine terms) with an absolute
/// error bound: the approximation's 1e−15 relative accuracy on Γ plus the
/// rounding of its largest terms. Returns (value, absolute error bound).
/// Public (`mm_core::control::value::ln_gamma`) so the Learner's
/// likelihoods share this one implementation.
pub fn ln_gamma(z: f64) -> (f64, f64) {
    const COEFFICIENTS: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    let z = z - 1.0;
    let mut sum = COEFFICIENTS[0];
    for (i, coefficient) in COEFFICIENTS.iter().enumerate().skip(1) {
        sum += coefficient / (z + i as f64);
    }
    let t = z + 7.5;
    let lead = (z + 0.5) * t.ln();
    let value = 0.5 * (2.0 * std::f64::consts::PI).ln() + lead - t + sum.ln();
    let error = 1e-14 + 8.0 * EPS * (lead.abs() + t + sum.ln().abs() + 1.0);
    (value, error)
}

/// Poisson(x) probability of k, x ≥ 0, and an upper bound on its relative
/// error.
pub(crate) fn poisson_pmf(k: u64, x: f64) -> (f64, f64) {
    // Poisson(0) is the point mass at 0, exactly (0·ln 0 is not 0 in
    // floating point).
    if x == 0.0 {
        return (if k == 0 { 1.0 } else { 0.0 }, 0.0);
    }
    let (ln_factorial, factorial_error) = ln_gamma(k as f64 + 1.0);
    let k_ln_x = k as f64 * x.ln();
    let exponent = k_ln_x - x - ln_factorial;
    let error = factorial_error + 4.0 * EPS * (k_ln_x.abs() + x + ln_factorial.abs());
    (exponent.exp(), error.exp_m1() + EPS)
}

/// Poisson survival probability with absolute error.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PoissonTail {
    pub survival: f64,
    pub survival_error: f64,
}

/// Survival at any index in constant time after constructing the table.
/// Weights. From the mode μ = ⌊x⌋ with w_μ = 1, w_{k+1} = w_k x/(k + 1) and
/// w_{k−1} = w_k k/x; each step adds at most 2ε to a weight's relative
/// error, so |ŵ_k/w_k − 1| ≤ 2ε|k − μ| (to first order, the constant 1.01
/// covering the higher terms). No weight below the stopping level is formed,
/// so no weight underflows.
///
/// Truncation. Right of R the ratio is at most r = x/(R + 1) < 1, so
/// w_{R+i} ≤ w_R r^i; left of L it is at most ρ = L/x < 1 (L < x), so
/// Σ_{k<L} w_k ≤ w_L ρ/(1 − ρ). R grows until the right remainder of M2 at
/// m = 0, w_R[R²r/q + 2Rr/q² + r(1 + r)/q³] (q = 1 − r), is at most ε W,
/// and L falls until the left remainder times max(L, 1)² is at most ε W
/// (or L = 0), W = Σ_{L ≤ k ≤ R} ŵ_k. The true total T = Σ_k w_k then lies
/// in [W, W + E] with E the sum of both mass remainders, and
/// p̂_k = ŵ_k/W carries the normalization error δ = E/W besides its
/// rounding.
///
/// Backward survival S(m)=S(m+1)+p(m+1). Below L−1 it is constant.
/// Above R the omitted tail contracts by at least the geometric
/// majorant ratio per step, including the excess factorial moments.
/// The error of a tail is its value times the normalization and rounding
/// errors, plus the right remainder of that tail at m (D = R − m above),
/// plus, below L − 1, the left mass (times (L − m) for M1 and (L − m)² for
/// M2) of the terms between m and L that the table omits.
#[derive(Clone, Debug)]
pub(crate) struct PoissonTails {
    next: u64,
    table: std::sync::Arc<TailTable>,
}

#[derive(Debug)]
struct TailTable {
    mean: f64,
    /// L and R.
    left: u64,
    right: u64,
    /// p̂_k for k in [L, R].
    probability: Vec<f64>,
    /// S, M1, M2 at m = L − 1 + i (i = 0 is m = L − 1, absent when L = 0).
    tails: Vec<f64>,
    /// The first m of `tails`.
    first: u64,
    /// δ: the normalization error relative to the normalized values.
    normalization: f64,
    /// The left mass remainder Σ_{k<L} w_k / W.
    left_mass: f64,
    /// ŵ_R / W and r = x/(R + 1), for the right remainders.
    right_weight: f64,
    right_ratio: f64,
    /// max |k − μ| over the table: the weights' recurrence steps.
    reach: u64,
}

impl PoissonTails {
    pub(crate) fn admitted(mean: f64, work: &mut dyn SolverWork) -> Result<Self> {
        if !(mean.is_finite() && mean >= 0.0) {
            return Err("invalid Poisson mean".into());
        }
        let table = TailTable::new(mean, |items, bytes| {
            work.charge(items)?;
            work.reserve_memory(bytes)
        })?;
        Ok(Self {
            next: 0,
            table: std::sync::Arc::new(table),
        })
    }

    /// The tail at the next m (0 on the first call).
    pub(crate) fn advance(&mut self) -> Result<PoissonTail> {
        let m = self.next;
        self.next = m.checked_add(1).ok_or("Poisson tail index overflow")?;
        Ok(self.table.at(m))
    }

    /// The tail at any m, in O(1).
    pub(crate) fn at(&self, m: u64) -> PoissonTail {
        self.table.at(m)
    }

    /// p_m with an upper bound on its relative error, the contract of
    /// `poisson_pmf`: from the table in O(1) on [L, R], by `poisson_pmf`
    /// outside it.
    pub(crate) fn pmf(&self, m: u64) -> (f64, f64) {
        self.table.pmf(m)
    }
}

impl TailTable {
    fn new(x: f64, mut admit: impl FnMut(usize, usize) -> Result<()>) -> Result<Self> {
        admit(
            1,
            std::mem::size_of::<Self>() + std::mem::size_of::<[f64; 4]>(),
        )?;
        if x == 0.0 {
            return Ok(Self {
                mean: 0.0,
                left: 0,
                right: 0,
                probability: vec![1.0],
                tails: vec![0.],
                first: 0,
                normalization: 0.0,
                left_mass: 0.0,
                right_weight: 0.0,
                right_ratio: 0.0,
                reach: 0,
            });
        }
        if x > (u64::MAX / 4) as f64 {
            return Err("Poisson mean beyond the tail table's index range".into());
        }
        let mode = x.floor() as u64;
        // Right weights from the mode (index 0 is the mode).
        let mut right_weights = vec![1.0_f64];
        let mut total = 1.0_f64;
        let right_remainder = |w: f64, r_index: u64| -> (f64, f64) {
            // (mass remainder, M2 remainder at m = 0), r < 1 since R ≥ ⌊x⌋.
            let r = x / (r_index as f64 + 1.0);
            let q = 1.0 - r;
            let big = r_index as f64;
            (
                w * r / q,
                w * (big * big * r / q + 2.0 * big * r / (q * q) + r * (1.0 + r) / (q * q * q)),
            )
        };
        loop {
            let index = mode + right_weights.len() as u64 - 1;
            let w = right_weights[right_weights.len() - 1];
            let (_, m2) = right_remainder(w, index);
            if m2 <= EPS * total || w == 0.0 {
                break;
            }
            let next = w * x / (index as f64 + 1.0);
            // Charge the new sample and leave room for geometric capacity
            // growth and the old allocation during reallocation.
            admit(1, 4 * std::mem::size_of::<f64>())?;
            right_weights
                .try_reserve(1)
                .map_err(|_| "Poisson tail table allocation refused")?;
            right_weights.push(next);
            total += next;
        }
        let right = mode + right_weights.len() as u64 - 1;
        // Left weights below the mode.
        let mut left_weights = Vec::<f64>::new();
        let mut left = mode;
        let mut lowest = 1.0_f64;
        let left_remainder = |w: f64, l: u64| -> f64 {
            if l == 0 {
                return 0.0;
            }
            let rho = l as f64 / x;
            if rho < 1.0 {
                w * rho / (1.0 - rho)
            } else {
                f64::INFINITY
            }
        };
        loop {
            let reach = (left.max(1) as f64).powi(2);
            if left == 0 || left_remainder(lowest, left) * reach <= EPS * total {
                break;
            }
            let next = lowest * left as f64 / x;
            admit(1, 4 * std::mem::size_of::<f64>())?;
            left_weights
                .try_reserve(1)
                .map_err(|_| "Poisson tail table allocation refused")?;
            left_weights.push(next);
            total += next;
            lowest = next;
            left -= 1;
        }
        let w_total = total;
        let left_mass_scaled = left_remainder(lowest, left);
        let right_w = right_weights[right_weights.len() - 1];
        let (right_mass_scaled, _) = right_remainder(right_w, right);
        let normalization = (left_mass_scaled + right_mass_scaled) / w_total;
        // p̂ on [L, R].
        let length =
            usize::try_from(right - left + 1).map_err(|_| "Poisson tail table size overflow")?;
        admit(
            length,
            length
                .checked_mul(std::mem::size_of::<f64>())
                .ok_or("Poisson weights overflow")?,
        )?;
        let mut probability = Vec::new();
        probability
            .try_reserve_exact(length)
            .map_err(|_| "Poisson tail table allocation refused")?;
        for w in left_weights.iter().rev() {
            probability.push(w / w_total);
        }
        for w in &right_weights {
            probability.push(w / w_total);
        }
        // Tails on [L − 1, R] backward (m = L − 1 only when L > 0).
        let first = left.saturating_sub(1);
        let count =
            usize::try_from(right - first + 1).map_err(|_| "Poisson tail table size overflow")?;
        admit(
            count,
            count
                .checked_mul(std::mem::size_of::<f64>())
                .ok_or("Poisson tails overflow")?,
        )?;
        let mut tails = Vec::new();
        tails
            .try_reserve_exact(count)
            .map_err(|_| "Poisson tail table allocation refused")?;
        tails.resize(count, 0.);
        let mut s = 0.;
        for m in (first..right).rev() {
            s += probability[(m + 1 - left) as usize];
            tails[(m - first) as usize] = s;
        }
        Ok(Self {
            mean: x,
            left,
            right,
            probability,
            tails,
            first,
            normalization,
            left_mass: left_mass_scaled / w_total,
            right_weight: right_w / w_total,
            right_ratio: x / (right as f64 + 1.0),
            reach: (mode - left).max(right - mode),
        })
    }

    /// Relative rounding of a table value at m: the weights' recurrence,
    /// the division by W (its own sum's rounding), and the backward sums
    /// from R down to m (three per step, nonnegative terms).
    fn rounding(&self, m: u64) -> f64 {
        let steps = self.right.saturating_sub(m) as f64;
        1.01 * EPS
            * (2.0 * self.reach as f64 + (self.right - self.left + 1) as f64 + 3.0 * steps + 4.0)
    }

    fn right_remainder(&self) -> f64 {
        self.right_weight * self.right_ratio / (1. - self.right_ratio)
    }

    fn at(&self, m: u64) -> PoissonTail {
        if self.mean == 0.0 {
            return PoissonTail {
                survival: 0.0,
                survival_error: 0.0,
            };
        }
        if m >= self.right {
            let s = self.right_remainder();
            // p(k+d) <= p(k) r^d for k>R, d=m-R. A constant error
            // beyond R can make a relative posterior tolerance unreachable.
            let mut steps = m - self.right;
            let mut ratio = self.right_ratio.next_up().min(1.0);
            let mut factor = 1.0_f64;
            while steps != 0 {
                if steps & 1 != 0 {
                    factor = (factor * ratio).next_up().min(1.0);
                }
                ratio = (ratio * ratio).next_up().min(1.0);
                steps >>= 1;
            }
            let bound = |tail: f64| {
                if tail == 0.0 {
                    0.0
                } else {
                    (tail * factor).next_up()
                }
            };
            return PoissonTail {
                survival: 0.0,
                survival_error: bound(s),
            };
        }
        let survival = self.tails[m.saturating_sub(self.first) as usize];
        let left = if m < self.first { self.left_mass } else { 0. };
        let survival_error =
            (survival * (self.normalization + self.rounding(m)) + self.right_remainder() + left)
                * (1. + 4. * EPS);
        PoissonTail {
            survival,
            survival_error,
        }
    }

    fn pmf(&self, m: u64) -> (f64, f64) {
        if self.mean == 0.0 {
            return (f64::from(u8::from(m == 0)), 0.0);
        }
        if m < self.left || m > self.right {
            return poisson_pmf(m, self.mean);
        }
        let p = self.probability[(m - self.left) as usize];
        (
            p,
            (self.normalization + self.rounding(self.right)) * (1.0 + 4.0 * EPS),
        )
    }
}
