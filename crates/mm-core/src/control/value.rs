//! Shared numerical primitives of the value layer: Fox–Glynn Poisson
//! weights and tails (`PoissonTails`), the forward occupancy dual
//! (`occupancy`), the improvement residual of §5.3, and the published
//! per-node values a piece's physical cash moments are read into
//! (`PieceValues`). The one production value solve is the coupled cash
//! moment propagation of `reward_moments::uniformize_grid`.

use super::inventory::{SolverWork, reserve_solver_items};
use super::kernel::generator::{JointRows, RowStatus};
use crate::Result;

pub(crate) mod reward_moments;
const EPS: f64 = f64::EPSILON;

fn gamma_bound(terms: usize) -> f64 {
    let k = terms as f64 * EPS;
    k / (1.0 - k)
}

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

/// The weight S(m) = Pr(N > m) and the tail moments M1(m) = E[(N − m)₊],
/// M2(m) = E[(N − m)₊((N − m)₊ − 1)], each with an absolute error bound.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PoissonTail {
    pub survival: f64,
    pub survival_error: f64,
    pub m1: f64,
    pub m1_error: f64,
    pub m2: f64,
    pub m2_error: f64,
}

impl PoissonTail {
    pub(crate) fn m1_upper(&self) -> f64 {
        self.m1 + self.m1_error
    }

    pub(crate) fn m2_upper(&self) -> f64 {
        self.m2 + self.m2_error
    }
}

/// Tails of one Poisson mean x: S(m) = Pr(N > m), M1(m) = E[(N − m)₊] and the
/// factorial moment M2(m) = E[(N − m)₊((N − m)₊ − 1)], each with an absolute
/// error bound, for any m in O(1) after an O(√x) table (Fox–Glynn).
///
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
/// Tails. On [L − 1, R], with p̂ = 0 outside [L, R], backward from R:
///   S(m) = S(m + 1) + p̂_{m+1},  M1(m) = M1(m + 1) + S(m),
///   M2(m) = M2(m + 1) + 2 M1(m + 1),
/// identities of the tails, each a sum of nonnegative terms. Below L − 1 the
/// truncated weights vanish, so with n = L − 1 − m:
///   S(m) = S(L − 1),  M1(m) = M1(L − 1) + n S(L − 1),
///   M2(m) = M2(L − 1) + 2n M1(L − 1) + n(n − 1) S(L − 1).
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
    tails: Vec<[f64; 3]>,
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
    pub(crate) fn new(mean: f64) -> Result<Self> {
        if !(mean.is_finite() && mean >= 0.0) {
            return Err("invalid Poisson mean".into());
        }
        Ok(Self { next: 0, table: std::sync::Arc::new(TailTable::new(mean, |_, _| Ok(()))?) })
    }

    pub(crate) fn admitted(mean: f64, work: &mut dyn SolverWork) -> Result<Self> {
        if !(mean.is_finite() && mean >= 0.0) {
            return Err("invalid Poisson mean".into());
        }
        let table = TailTable::new(mean, |items, bytes| {
            work.charge(items)?;
            work.reserve_memory(bytes)
        })?;
        Ok(Self { next: 0, table: std::sync::Arc::new(table) })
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
        admit(1, std::mem::size_of::<Self>() + std::mem::size_of::<[f64; 4]>())?;
        if x == 0.0 {
            return Ok(Self {
                mean: 0.0, left: 0, right: 0, probability: vec![1.0], tails: vec![[0.0; 3]], first: 0,
                normalization: 0.0, left_mass: 0.0, right_weight: 0.0, right_ratio: 0.0, reach: 0,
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
            (w * r / q, w * (big * big * r / q + 2.0 * big * r / (q * q) + r * (1.0 + r) / (q * q * q)))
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
            right_weights.try_reserve(1).map_err(|_| "Poisson tail table allocation refused")?;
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
            if rho < 1.0 { w * rho / (1.0 - rho) } else { f64::INFINITY }
        };
        loop {
            let reach = (left.max(1) as f64).powi(2);
            if left == 0 || left_remainder(lowest, left) * reach <= EPS * total {
                break;
            }
            let next = lowest * left as f64 / x;
            admit(1, 4 * std::mem::size_of::<f64>())?;
            left_weights.try_reserve(1).map_err(|_| "Poisson tail table allocation refused")?;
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
        let length = usize::try_from(right - left + 1).map_err(|_| "Poisson tail table size overflow")?;
        admit(length, length.checked_mul(std::mem::size_of::<f64>()).ok_or("Poisson weights overflow")?)?;
        let mut probability = Vec::new();
        probability.try_reserve_exact(length).map_err(|_| "Poisson tail table allocation refused")?;
        for w in left_weights.iter().rev() {
            probability.push(w / w_total);
        }
        for w in &right_weights {
            probability.push(w / w_total);
        }
        // Tails on [L − 1, R] backward (m = L − 1 only when L > 0).
        let first = left.saturating_sub(1);
        let count = usize::try_from(right - first + 1).map_err(|_| "Poisson tail table size overflow")?;
        admit(count, count.checked_mul(std::mem::size_of::<[f64; 3]>()).ok_or("Poisson tails overflow")?)?;
        let mut tails = Vec::new();
        tails.try_reserve_exact(count).map_err(|_| "Poisson tail table allocation refused")?;
        tails.resize(count, [0.0; 3]);
        let (mut s, mut m1, mut m2) = (0.0_f64, 0.0_f64, 0.0_f64);
        for m in (first..right).rev() {
            let previous_m1 = m1;
            s += probability[(m + 1 - left) as usize];
            m2 += 2.0 * previous_m1;
            m1 += s;
            tails[(m - first) as usize] = [s, m1, m2];
        }
        Ok(Self {
            mean: x, left, right, probability, tails, first, normalization,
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
        1.01 * EPS * (2.0 * self.reach as f64 + (self.right - self.left + 1) as f64 + 3.0 * steps + 4.0)
    }

    /// The right remainders (S, M1, M2) beyond R at m ≤ R.
    fn right_remainders(&self, m: u64) -> [f64; 3] {
        if self.right_weight == 0.0 {
            return [0.0; 3];
        }
        let r = self.right_ratio;
        let q = 1.0 - r;
        let d = self.right.saturating_sub(m) as f64;
        let w = self.right_weight;
        [
            w * r / q,
            w * (d * r / q + r / (q * q)),
            w * (d * d * r / q + 2.0 * d * r / (q * q) + r * (1.0 + r) / (q * q * q)),
        ]
    }

    fn at(&self, m: u64) -> PoissonTail {
        if self.mean == 0.0 {
            return PoissonTail { survival: 0.0, survival_error: 0.0, m1: 0.0, m1_error: 0.0, m2: 0.0, m2_error: 0.0 };
        }
        if m >= self.right {
            let [s, m1, m2] = self.right_remainders(self.right);
            // p(k+d) <= p(k) r^d for k>R, d=m-R. A constant error
            // beyond R can make a relative posterior tolerance unreachable.
            let mut steps = m - self.right;
            let mut ratio = self.right_ratio.next_up().min(1.0);
            let mut factor = 1.0_f64;
            while steps != 0 {
                if steps & 1 != 0 { factor = (factor * ratio).next_up().min(1.0); }
                ratio = (ratio * ratio).next_up().min(1.0);
                steps >>= 1;
            }
            let bound = |tail: f64| if tail == 0.0 { 0.0 } else { (tail * factor).next_up() };
            return PoissonTail { survival: 0.0, survival_error: bound(s), m1: 0.0, m1_error: bound(m1), m2: 0.0, m2_error: bound(m2) };
        }
        let (values, left_gap, extra) = if m >= self.first {
            (self.tails[(m - self.first) as usize], 0.0, 0.0)
        } else {
            // Closed form below L − 1 (the table starts at L − 1 ≥ 0 here).
            let [s, m1, m2] = self.tails[0];
            let n = (self.first - m) as f64;
            let values = [s, m1 + n * s, m2 + 2.0 * n * m1 + n * (n - 1.0) * s];
            (values, (self.left - m) as f64, 6.0 * EPS)
        };
        let relative = self.normalization + self.rounding(m) + extra;
        let right = self.right_remainders(m);
        let error = |value: f64, remainder: f64, gap_power: i32| {
            (value * relative + remainder + self.left_mass * left_gap.powi(gap_power) * f64::from(u8::from(left_gap > 0.0)))
                * (1.0 + 4.0 * EPS)
        };
        PoissonTail {
            survival: values[0],
            survival_error: error(values[0], right[0], 0),
            m1: values[1],
            m1_error: error(values[1], right[1], 1),
            m2: values[2],
            m2_error: error(values[2], right[2], 2),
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
        (p, (self.normalization + self.rounding(self.right)) * (1.0 + 4.0 * EPS))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct NodeValue {
    pub seconds: f64,
    /// The log value at this node, per row; meaningful only where available.
    pub values: Vec<f64>,
    /// Span bound on the true values − (returned values).
    pub span_error: f64,
}

/// A published piece's log values at its remaining-time nodes, read from
/// its cash moments at each row's reconciled wealth (`publication`).
#[derive(Clone, Debug)]
pub(crate) struct PieceValues {
    pub available: Vec<bool>,
    pub nodes: Vec<NodeValue>,
}

/// |Ã − A_model| ≤ ‖w_a − w_0‖₁ E_V / 2 + E_other (§5.1): the numerical
/// error of an action difference read at the same node of one table.
pub(crate) fn action_difference_error(
    action: &[(usize, f64)],
    baseline: &[(usize, f64)],
    span_error: f64,
    other: f64,
) -> Result<f64> {
    if !(span_error.is_finite() && span_error >= 0.0 && other.is_finite() && other >= 0.0) {
        return Err("invalid action error inputs".into());
    }
    let mut difference = std::collections::BTreeMap::<usize, f64>::new();
    for &(row, weight) in action {
        *difference.entry(row).or_insert(0.0) += weight;
    }
    for &(row, weight) in baseline {
        *difference.entry(row).or_insert(0.0) -= weight;
    }
    let l1: f64 = difference.values().map(|value| value.abs()).sum();
    // Rounding of the l1 sum itself, outward.
    let l1 = l1 * (1.0 + gamma_bound(difference.len() + 1));
    Ok((l1 * span_error / 2.0 + other) * (1.0 + 4.0 * EPS))
}

/// span over the available rows (0 when none).
pub(crate) fn span_of(values: &[f64], available: &[bool]) -> f64 {
    let (low, high) = values.iter().zip(available).filter(|(_, a)| **a)
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), (v, _)| (low.min(*v), high.max(*v)));
    if low <= high { high - low } else { 0.0 }
}

/// The smallest representable Λ > max departure whose rounded holding
/// probability 1 − departure/Λ is positive on every row (§5.1).
pub(super) fn minimal_safe_rate(departure: f64) -> Result<f64> {
    let mut uniform = departure.next_up();
    while uniform.is_finite() && 1.0 - departure / uniform <= 0.0 {
        uniform = uniform.next_up();
    }
    if !uniform.is_finite() {
        return Err("no finite uniformization rate with positive holding".into());
    }
    Ok(uniform)
}

/// The forward law of one frozen segment (the dual of the value
/// propagation, same uniformization): from a nonnegative law μ₀ over the
/// rows, the expected occupancy O = ∫₀ˢ μ₀e^{tL}dt = Σ_k Pr(N > k)/Λ · μ₀P^k
/// (seconds per row) and the law at the end μ(s) = Σ_k Pr(N = k) μ₀P^k. A
/// row that is not built keeps its mass (no transition is known from it).
///
/// Tails as in §5.1, on the law: with μ_k = μ₀P^k, ‖μ_{k+1} − μ_k‖₁ is
/// non-increasing (P is an L1 contraction), so holding μ_{k+1} for every
/// later term leaves an L1 occupancy error of at most
/// M2(k+1)/(2Λ)·‖μ_{k+1} − μ_k‖₁ and a law error of at most
/// M1(k+1)·‖μ_{k+1} − μ_k‖₁; dropping the rest leaves M1(k+1)/Λ·Σμ₀ and
/// Pr(N > k)·Σμ₀. A tail is taken only when both its occupancy error is
/// below ε·s·Σμ₀ and its law error below ε·Σμ₀ (the rounding of the
/// sums). The work is charged to `work` (whose deadline and memory
/// admission apply) and also counted against `limit`, the caller's cap:
/// incomplete when either ends first, with the errors of the drop tail.
#[derive(Clone, Debug)]
pub(crate) struct Occupancy {
    pub occupancy: Vec<f64>,
    pub law: Vec<f64>,
    /// Whether the tails met the rounding level within `limit`.
    pub complete: bool,
    /// L1 bounds of what is left out: occupancy (seconds × probability)
    /// and law (probability), apart from any value error.
    pub occupancy_error: f64,
    pub law_error: f64,
    /// Sparse work spent (counted against `limit`).
    pub used: usize,
}

pub(crate) fn occupancy(
    rows: &JointRows, initial: &[f64], seconds: f64, limit: usize, work: &mut dyn SolverWork,
) -> Result<Occupancy> {
    rows.validate()?;
    let n = rows.len();
    let total: f64 = initial.iter().sum();
    if initial.len() != n || initial.iter().any(|mass| !(mass.is_finite() && *mass >= 0.0)) || !(seconds.is_finite() && seconds >= 0.0) {
        return Err("invalid forward law".into());
    }
    let built = |i: usize| rows.status[i] == RowStatus::Built;
    let diagonal = |i: usize| rows.diagonal[i];
    let departure = (0..n).filter(|&i| built(i)).map(|i| -diagonal(i)).fold(0.0_f64, f64::max);
    if departure == 0.0 || seconds == 0.0 || total == 0.0 {
        return Ok(Occupancy {
            occupancy: initial.iter().map(|mass| mass * seconds).collect(), law: initial.to_vec(), complete: true,
            occupancy_error: 0.0, law_error: 0.0, used: 0,
        });
    }
    let step = rows.column.len().saturating_add(n.saturating_mul(2));
    reserve_solver_items::<f64>(work, n.saturating_mul(4))?;
    let uniform = minimal_safe_rate(departure)?;
    let x = uniform * seconds;
    let tolerance = EPS * seconds * total;
    let mut tails = PoissonTails::new(x)?;
    let mut current = initial.to_vec();
    current.resize(n, 0.0);
    let mut next = vec![0.0; n];
    let mut occupied = vec![0.0; n];
    let mut law = vec![0.0; n];
    let mut used = 0usize;
    let mut k = 0u64;
    let finish = |occupancy: Vec<f64>, law: Vec<f64>, complete, occupancy_error, law_error, used| {
        Occupancy { occupancy, law, complete, occupancy_error, law_error, used }
    };
    loop {
        let tail = tails.advance()?;
        let (pmf, _) = tails.pmf(k);
        for i in 0..n {
            occupied[i] += tail.survival / uniform * current[i];
            law[i] += pmf * current[i];
        }
        let left = (tail.survival + tail.survival_error) * total;
        if left <= EPS * total {
            return Ok(finish(occupied, law, true, tail.m1_upper() / uniform * total, left, used));
        }
        let refused = work.refusals();
        let stop = used.saturating_add(step) > limit || match work.charge(step) {
            Ok(()) => false,
            Err(_) if work.refused_since(refused) => { work.recovered(); true },
            Err(reason) => return Err(reason),
        };
        if stop {
            return Ok(finish(occupied, law, false, tail.m1_upper() / uniform * total, left, used));
        }
        used += step;
        for value in next.iter_mut() {
            *value = 0.0;
        }
        for i in 0..n {
            if !built(i) {
                next[i] += current[i];
                continue;
            }
            next[i] += (1.0 + diagonal(i) / uniform) * current[i];
            for entry in rows.row_start[i]..rows.row_start[i + 1] {
                next[rows.column[entry]] += rows.rate[entry] / uniform * current[i];
            }
        }
        let change: f64 = next.iter().zip(&current).map(|(a, b)| (a - b).abs()).sum();
        let ahead = tails.clone().advance()?;
        let law_tolerance = EPS * total;
        let drop = (ahead.m1_upper() / uniform * total, (tail.survival + tail.survival_error) * total);
        let hold = (ahead.m2_upper() / (2.0 * uniform) * change, ahead.m1_upper() * change);
        let fits = |(occupancy, law): (f64, f64)| occupancy <= tolerance && law <= law_tolerance;
        if fits(hold) || fits(drop) {
            let (scale, weight, error) = if fits(hold) && hold.0 + hold.1 < drop.0 + drop.1 {
                (ahead.m1 / uniform, tail.survival, hold)
            } else if fits(drop) {
                (0.0, 0.0, drop)
            } else {
                (ahead.m1 / uniform, tail.survival, hold)
            };
            for i in 0..n {
                occupied[i] += scale * next[i];
                law[i] += weight * next[i];
            }
            return Ok(finish(occupied, law, true, error.0, error.1, used));
        }
        std::mem::swap(&mut current, &mut next);
        k += 1;
    }
}

#[cfg(test)]

pub(super) mod tests {
    //! §8 numerical acceptance of the one propagation: independent analytic
    //! small chains or an independent RK4 integration of V' = b + LV.
    use super::*;
    use crate::control::interval::Interval;

    pub(crate) fn chain(n: usize, edges: &[(usize, usize, f64)], reward: &[f64]) -> JointRows {
        let (mut row_start, mut column, mut rate) = (vec![0], Vec::new(), Vec::new());
        for i in 0..n {
            let mut out: Vec<(usize, f64)> = edges.iter().filter(|edge| edge.0 == i).map(|edge| (edge.1, edge.2)).collect();
            out.sort_by_key(|edge| edge.0);
            for (j, value) in out {
                column.push(j);
                rate.push(value);
            }
            row_start.push(column.len());
        }
        JointRows::from_csr(row_start, column, rate, reward.iter().map(|&value| Interval::point(value)).collect()).unwrap()
    }

    /// Stable tails: against direct summation at a small mean, and without
    /// underflow at a huge mean (E[(N − x)₊] ≈ √(x/2π)).
    /// Fox–Glynn tails against direct summation of the exact law (each
    /// p_k from ln Γ, summed upward over the whole support) at every m from
    /// 0 past the table, at small, moderate and large means: every value is
    /// within its certified error, and every error is small.
    #[test]
    fn fox_glynn_tails_match_direct_summation_within_their_errors() {
        for &x in &[0.03_f64, 0.7, 3.5, 40.0, 599.0, 12_345.6] {
            let top = (x + 40.0 * x.sqrt() + 60.0) as usize;
            let reference: Vec<(f64, f64)> = (0..=top).map(|k| poisson_pmf(k as u64, x)).collect();
            let pmf: Vec<f64> = reference.iter().map(|&(p, _)| p).collect();
            // The reference's own relative error (its ln Γ and exponent).
            let reference_relative = reference.iter().fold(0.0_f64, |most, &(_, relative)| most.max(relative));
            let tails = PoissonTails::new(x).unwrap();
            let stride = if x > 1000.0 { 37 } else { 1 };
            for m in (0..top - 1).step_by(stride) {
                let survival: f64 = pmf[m + 1..].iter().sum();
                let m1: f64 = (m + 1..=top).map(|n| (n - m) as f64 * pmf[n]).sum();
                let m2: f64 = (m + 1..=top).map(|n| ((n - m) * (n - m - 1)) as f64 * pmf[n]).sum();
                let tail = tails.at(m as u64);
                // The direct sums carry their own rounding (n terms).
                let slack = |value: f64| (reference_relative + 1e-13) * value.max(1.0) + 1e-300;
                assert!((tail.survival - survival).abs() <= tail.survival_error + slack(survival), "x {x} S({m}) {} vs {survival}", tail.survival);
                assert!((tail.m1 - m1).abs() <= tail.m1_error + slack(m1), "x {x} M1({m}) {} vs {m1}", tail.m1);
                assert!((tail.m2 - m2).abs() <= tail.m2_error + slack(m2), "x {x} M2({m}) {} vs {m2}", tail.m2);
                assert!(tail.survival_error <= 1e-9 && tail.m1_error <= 1e-9 * x.max(1.0) && tail.m2_error <= 1e-9 * (x * x).max(1.0),
                    "x {x} m {m}: errors {} {} {}", tail.survival_error, tail.m1_error, tail.m2_error);
                let (p, relative) = tails.pmf(m as u64);
                assert!((p - pmf[m]).abs() <= (relative + reference[m].1 + 1e-13) * pmf[m].max(p) + 1e-300, "x {x} p({m})");
            }
            // The streaming reading is the indexed one.
            let mut stream = PoissonTails::new(x).unwrap();
            for m in 0..50u64 {
                let (a, b) = (stream.advance().unwrap(), tails.at(m));
                assert_eq!((a.survival, a.m1, a.m2), (b.survival, b.m1, b.m2));
            }
        }
    }

    #[test]
    fn omitted_tail_keeps_contracting_after_the_table() {
        let tails = PoissonTails::new(2.0).unwrap();
        let right = tails.table.right;
        assert!(tails.at(right + 1).survival_error < tails.at(right).survival_error);
        assert!(tails.at(right + 100).survival_error < f64::EPSILON * (-2.0_f64).exp());
    }

    #[test]
    fn poisson_tails_are_stable_at_small_and_huge_means() {
        let x: f64 = 3.5;
        let mut pmf = vec![(-x).exp()];
        for k in 1..200 {
            let last = pmf[k - 1];
            pmf.push(last * x / k as f64);
        }
        let mut tails = PoissonTails::new(x).unwrap();
        for m in 0..15usize {
            let tail = tails.advance().unwrap();
            let survival: f64 = pmf[m + 1..].iter().sum();
            let m1: f64 = (m + 1..pmf.len()).map(|n| (n - m) as f64 * pmf[n]).sum();
            let m2: f64 = (m + 1..pmf.len()).map(|n| ((n - m) * (n - m - 1)) as f64 * pmf[n]).sum();
            assert!((tail.survival - survival).abs() <= tail.survival_error + 1e-15, "S({m})");
            assert!((tail.m1 - m1).abs() <= tail.m1_error + 1e-14, "M1({m})");
            assert!((tail.m2 - m2).abs() <= tail.m2_error + 1e-13, "M2({m})");
        }
        let first = PoissonTails::new(x).unwrap().advance().unwrap();
        assert!((first.m1 - x).abs() < 1e-14 && (first.m2 - x * x).abs() < 1e-12);
        let huge = 1e6;
        let mut tails = PoissonTails::new(huge).unwrap();
        let mut at_mean = None;
        for m in 0..=1_000_000u64 {
            let tail = tails.advance().unwrap();
            if m == 1_000_000 {
                at_mean = Some(tail);
            }
        }
        let tail = at_mean.unwrap();
        let expected = (huge / (2.0 * std::f64::consts::PI)).sqrt();
        assert!(tail.m1.is_finite() && (tail.m1 / expected - 1.0).abs() < 0.01, "{}", tail.m1);
        assert!(tail.survival > 0.4 && tail.survival < 0.6);
        let (p, _) = poisson_pmf(1_000_000, huge);
        assert!(p > 0.0 && p.is_finite());
    }

    /// The forward dual: from row 0 of L = [−λ, λ; 0, 0], the occupancy is
    /// ((1 − e^{−λs})/λ, s − (1 − e^{−λs})/λ) and the law at s is
    /// (e^{−λs}, 1 − e^{−λs}).
    #[test]
    fn forward_occupancy_matches_its_closed_form() {
        let (lambda, seconds) = (3.0, 2.0);
        let rows = chain(2, &[(0, 1, lambda)], &[0.0, 0.0]);
        let forward = occupancy(&rows, &[1.0, 0.0], seconds, usize::MAX, &mut usize::MAX.clone()).unwrap();
        assert!(forward.complete);
        let stay = (1.0 - (-lambda * seconds).exp()) / lambda;
        assert!((forward.occupancy[0] - stay).abs() < 1e-12 && (forward.occupancy[1] - (seconds - stay)).abs() < 1e-12);
        assert!((forward.law[0] - (-lambda * seconds).exp()).abs() < 1e-12);
    }

    /// The forward law's work cap: a 2-cycle swapping at 10⁴/s alternates
    /// under the minimal Λ (‖μ_{k+1} − μ_k‖₁ does not shrink), so with a cap
    /// far below Λs steps it reports incomplete within the cap instead of
    /// spending the whole budget. A mixing chain completes by its hold tail
    /// long before Λs steps, its occupancies summing to s.
    #[test]
    fn forward_occupancy_stops_at_its_cap() {
        let rows = chain(2, &[(0, 1, 1e4), (1, 0, 1e4)], &[0.0, 0.0]);
        let mut work = usize::MAX;
        let forward = occupancy(&rows, &[1.0, 0.0], 10.0, 1000, &mut work).unwrap();
        assert!(!forward.complete);
        assert!(usize::MAX - work <= 1000);
        // A mixing chain (three states, unequal rates) completes by its hold tail.
        let rows = chain(3, &[(0, 1, 2.0), (1, 2, 3.0), (2, 0, 5.0), (0, 2, 1.0)], &[0.0; 3]);
        let forward = occupancy(&rows, &[1.0, 0.0, 0.0], 1e4, usize::MAX, &mut usize::MAX.clone()).unwrap();
        assert!(forward.complete);
        let total: f64 = forward.occupancy.iter().sum();
        assert!((total - 1e4).abs() <= 1e-6 * 1e4);
    }

}
