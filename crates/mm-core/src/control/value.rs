//! The one finite-horizon value propagation (final design §5.1; #407 A2
//! evaluate): centered incremental uniformization of V' = b + L V,
//! V(0) = G on one frozen calendar/model/policy segment.
//!
//! With Λ ≥ max_i(−L_ii) > 0, P = I + L/Λ (stochastic), x = Λs,
//! N ~ Poisson(x), C v = v − v(i*)1 and d₀ = C((LG + b)/Λ),
//! d_{k+1} = C(P d_k):
//!
//!   C V(s) = C G + Σ_{k≥0} Pr(N > k) d_k.
//!
//! P is non-expansive in span, so with J = (N − m)₊, M1 = E[J],
//! M2 = E[J(J − 1)]:
//!
//!   span(CV − v_m)            ≤ M1 span(d_m)             (drop),
//!   span(CV − v_m − M1 d_m)   ≤ ½ M2 span(P d_m − d_m)   (hold).
//!
//! Each bound is returned with its own approximation. Floating-point
//! errors are accumulated beside them: E_d(k+1) ≤ E_d(k) + E_matvec(k)
//! for the increments, weight and accumulation rounding, and the input
//! errors of G and b carried through the non-expansive propagation. Only
//! CSR mat-vecs and centering are used; no P^n, no dense matrix.
//!
//! A state whose row is not built has no value unless an all-horizon
//! certified boundary enclosure is supplied. Such a row is an absorbing
//! projection leaf, and its enclosure is charged to the propagation span.

use super::inventory::{SolverWork, reserve_solver_items};
use super::kernel::generator::{JointRows, RowStatus};
use crate::control::interval::Interval;
use crate::Result;

pub(crate) mod reward_moments;
mod reduction;

pub(crate) use reduction::{ReductionOutcome, ReductionRefusal};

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

/// Poisson(x) probability of k, x > 0, and an upper bound on its relative
/// error.
pub(crate) fn poisson_pmf(k: u64, x: f64) -> (f64, f64) {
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
/// Above R every tail is 0 and its error the right remainder at m = R.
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
            return PoissonTail { survival: 0.0, survival_error: s, m1: 0.0, m1_error: m1, m2: 0.0, m2_error: m2 };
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

/// One frozen segment to evaluate.
pub(crate) struct Segment<'a> {
    pub rows: &'a JointRows,
    /// G at the segment's end (remaining time 0), per row.
    pub terminal: &'a [f64],
    /// Span bound on the error of `terminal` from earlier segments.
    pub terminal_span_error: f64,
    /// Rows whose terminal value exists (all when None): a row whose
    /// terminal is unavailable, or that reaches one, has no value.
    pub terminal_available: Option<&'a [bool]>,
    /// Remaining-time nodes s (seconds) of the time strip, ascending.
    pub nodes: &'a [f64],
    /// Numerical span budget a node's value must meet.
    pub budget: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct NodeValue {
    pub seconds: f64,
    /// C V at this node, per row; meaningful only where available.
    pub values: Vec<f64>,
    /// Span bound on C V − (returned values): tail plus rounding plus input.
    pub span_error: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct CenteredValues {
    pub available: Vec<bool>,
    pub nodes: Vec<NodeValue>,
    /// The verified fast–slow reduction these values came from (§5.0), or
    /// why F = ∅.
    pub reduction: ReductionOutcome,
    /// How the uniformization that produced them mixed (`Mixing`).
    pub mixing: Mixing,
}

/// How a piece's centered uniformization mixed (§5.1: "慢混合或周期性仍可能
/// 使 m 接近 Λs"; #408 慢混合): the sparse steps m the propagations took
/// (both kernels while they raced), Σ Λ·s over the propagations whose
/// values were returned (each one's rate times its longest remaining time),
/// and m₀ (`baseline_steps`): the steps the returned propagations would
/// need without stopping early, i.e. if span(d_k) never contracted below
/// its first value — the first m whose Poisson(Λs) drop tail
/// M1(m)·span(d₀), with the node's carried input, meets the strip budget
/// (to the rounding level on a boundary-layer strip). m / m₀ is the
/// mixing reading: one means no early stop at all (slow mixing or a
/// periodic kernel), well below one the increments contracted; unlike
/// m / (Λ s) it does not depend on Λs, so short pieces (before T or a
/// Funding jump, boundary-layer strips) do not dominate it. None when the
/// budget is out of reach of the drop tail. Whether a propagation observed
/// alternation or stagnation of span(P d − d), whether the lazy kernel
/// Λ = 2·max departure won, and whether every node met its budget (false:
/// a deadline left a certified partial value). A reading of the solve; it
/// changes nothing in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mixing {
    pub steps: u64,
    pub poisson_mean: f64,
    pub baseline_steps: Option<u64>,
    pub alternating: bool,
    pub lazy: bool,
    pub complete: bool,
}

impl Mixing {
    /// No propagation: the exact L = 0 branch or a value carried as given.
    pub(crate) const EXACT: Self = Self {
        steps: 0, poisson_mean: 0.0, baseline_steps: Some(0), alternating: false, lazy: false, complete: true,
    };

    /// Two propagations run one after the other on the same piece (a
    /// boundary layer, then the reduced or full remainder).
    pub(crate) fn then(self, next: Self) -> Self {
        Self {
            steps: self.steps.saturating_add(next.steps),
            poisson_mean: self.poisson_mean + next.poisson_mean,
            baseline_steps: self.baseline_steps.zip(next.baseline_steps).map(|(a, b)| a.saturating_add(b)),
            alternating: self.alternating || next.alternating,
            lazy: self.lazy || next.lazy,
            complete: self.complete && next.complete,
        }
    }

    /// m / m₀; None without a positive m₀.
    pub fn ratio(&self) -> Option<f64> {
        self.baseline_steps.filter(|&baseline| baseline > 0).map(|baseline| self.steps as f64 / baseline as f64)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if !(self.poisson_mean.is_finite() && self.poisson_mean >= 0.0) {
            return Err("invalid released mixing reading".into());
        }
        Ok(())
    }
}

/// M1(m) = E[(N − m)₊] for N ~ Poisson(x), as a plain reading (no
/// certificate): above the mean summed upward from p_m, below it as
/// (x − m)·S(m) + x·p_m with S(m) = 1 − Σ_{j≤m} p_j summed downward from
/// p_m; each sum stops once its terms no longer change it.
fn poisson_m1_reading(x: f64, m: u64) -> f64 {
    let p = poisson_pmf(m, x).0;
    let mf = m as f64;
    if mf >= x {
        let (mut total, mut term, mut j) = (0.0, p, m);
        loop {
            j += 1;
            term *= x / j as f64;
            let add = (j - m) as f64 * term;
            if add <= f64::EPSILON * total || term == 0.0 {
                return total;
            }
            total += add;
        }
    }
    let (mut lower, mut term, mut j) = (p, p, m);
    while j > 0 {
        term *= j as f64 / x;
        j -= 1;
        if term <= f64::EPSILON * lower {
            break;
        }
        lower += term;
    }
    (x - mf) * (1.0 - lower).max(0.0) + x * p
}

/// m₀ (`Mixing::baseline_steps`): the steps after which the drop tail with
/// an uncontracted increment span `span` meets `room` (the budget less the
/// node's carried input), at Poisson mean `x`. M1 is decreasing in m, so
/// a doubling then bisection finds the first m; the stop comes at step
/// m + 1. None when the room is not positive.
fn baseline_steps(x: f64, span: f64, room: f64) -> Option<u64> {
    if !(room > 0.0 && x.is_finite() && x >= 0.0 && span.is_finite()) {
        return None;
    }
    let fits = |m: u64| poisson_m1_reading(x, m) * span <= room;
    if x == 0.0 || span == 0.0 || fits(0) {
        return Some(1);
    }
    let mut high = (x.ceil() as u64).max(1);
    while !fits(high) {
        high = high.checked_mul(2)?;
    }
    let mut low = 0u64;
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if fits(middle) { high = middle } else { low = middle }
    }
    high.checked_add(1)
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

fn span(values: &[f64]) -> f64 {
    let (low, high) = values.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &v| (low.min(v), high.max(v)));
    if values.is_empty() { 0.0 } else { high - low }
}

fn sup(values: &[f64]) -> f64 {
    values.iter().fold(0.0_f64, |most, v| most.max(v.abs()))
}

/// span over the available rows (0 when none).
pub(crate) fn span_of(values: &[f64], available: &[bool]) -> f64 {
    let (low, high) = values.iter().zip(available).filter(|(_, a)| **a)
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), (v, _)| (low.min(*v), high.max(*v)));
    if low <= high { high - low } else { 0.0 }
}

/// The available sub-generator in compressed indices.
pub(super) struct Available {
    index: Vec<usize>,
    position: Vec<Option<usize>>,
    row_start: Vec<usize>,
    column: Vec<usize>,
    rate: Vec<f64>,
    diagonal: Vec<f64>,
    longest_row: usize,
}

pub(super) fn available(rows: &JointRows, terminal_available: Option<&[bool]>) -> Result<Available> {
    let n = rows.len();
    if terminal_available.is_some_and(|mask| mask.len() != n) {
        return Err("terminal availability vector does not match generator rows".into());
    }
    // Reverse reachability from every row that is not built.
    let mut predecessors = vec![Vec::new(); n];
    for i in 0..n {
        for entry in rows.row_start[i]..rows.row_start[i + 1] {
            predecessors[rows.column[entry]].push(i);
        }
    }
    let mut blocked = vec![false; n];
    let mut stack: Vec<usize> = (0..n)
        .filter(|&i| rows.boundary_value[i].is_none()
            && (rows.status[i] != RowStatus::Built || terminal_available.is_some_and(|mask| !mask[i])))
        .collect();
    for &i in &stack {
        blocked[i] = true;
    }
    while let Some(j) = stack.pop() {
        for &i in &predecessors[j] {
            if !blocked[i] {
                blocked[i] = true;
                stack.push(i);
            }
        }
    }
    let index: Vec<usize> = (0..n).filter(|&i| !blocked[i]).collect();
    let mut position = vec![None; n];
    for (compact, &i) in index.iter().enumerate() {
        position[i] = Some(compact);
    }
    let mut out = Available {
        row_start: vec![0],
        column: Vec::new(),
        rate: Vec::new(),
        diagonal: Vec::new(),
        longest_row: 0,
        index,
        position,
    };
    for &i in &out.index {
        let (start, end) = (rows.row_start[i], rows.row_start[i + 1]);
        for entry in start..end {
            let target = out.position[rows.column[entry]].ok_or("available row reaches an unavailable row")?;
            out.column.push(target);
            out.rate.push(rows.rate[entry]);
        }
        out.longest_row = out.longest_row.max(end - start);
        out.row_start.push(out.column.len());
        out.diagonal.push(rows.diagonal[i]);
    }
    Ok(out)
}

fn center(values: &mut [f64]) {
    let anchor = values[0];
    for value in values {
        *value -= anchor;
    }
}

fn difference_span(a: &[f64], b: &[f64]) -> f64 {
    let (low, high) = a.iter().zip(b).fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), (x, y)| {
        let difference = x - y;
        (low.min(difference), high.max(difference))
    });
    high - low
}

struct NodeState {
    value: Vec<f64>,
    accumulation: f64,
    carried: f64,
    input: f64,
    done: Option<NodeValue>,
}

struct ColumnState {
    increment: Vec<f64>,
    next: Vec<f64>,
    increment_error: f64,
    /// span(P d − d) of the previous step: the hold tail's own residual.
    change: f64,
    nodes: Vec<NodeState>,
    /// The nodes not done yet, ascending: a done node leaves the walk.
    open: Vec<usize>,
}

/// What a propagation needs of its segment: the strip nodes, the span
/// budget, the terminal's carried span error and the full row count the
/// compact values expand to.
#[derive(Clone, Copy)]
pub(super) struct Strip<'a> {
    pub nodes: &'a [f64],
    pub budget: f64,
    pub terminal_span_error: f64,
    pub rows: usize,
    /// Solve each node to the arithmetic's own level instead of `budget`:
    /// a node is done once its tail is no larger than the rounding this
    /// propagation has accumulated for it (more steps would not lower its
    /// error), `budget` still bounding the total. Used where a solve's
    /// error is carried into another (the §5.0 boundary layer).
    pub to_rounding: bool,
}

/// Every reward column shares the CSR traversal and each time node's
/// Poisson tails. A second kernel, when needed, runs the identical
/// recurrence with a different uniformization rate.
struct Propagation {
    uniform: f64,
    stay: Vec<f64>,
    tails: Vec<PoissonTails>,
    columns: Vec<ColumnState>,
    work: usize,
    /// Steps taken, an observed alternating mode, and whether this is the
    /// lazy kernel (`Mixing`).
    steps: u64,
    alternating: bool,
    lazy: bool,
    /// Per column, the first increment's span with its error and the last
    /// node's carried input and starting accumulation, and its starting
    /// rounding level (`Mixing::baseline_steps`).
    baseline: Vec<(f64, f64, f64)>,
}

impl Propagation {
    fn new(
        segment: &Strip<'_>, sub: &Available, uniform: f64,
        increments: &[(Vec<f64>, f64, f64)], terminal: &[f64], terminal_error: f64,
    ) -> Result<Self> {
        let columns: Vec<ColumnState> = increments.iter().map(|(increment, error, reward_half)| {
            let increment: Vec<_> = increment.iter().map(|value| value / uniform).collect();
            ColumnState {
                increment_error: error / uniform + 2.0 * EPS * sup(&increment),
                increment,
                change: f64::INFINITY,
                next: vec![0.0; sub.index.len()],
                nodes: segment.nodes.iter().map(|&seconds| NodeState {
                    value: terminal.to_vec(),
                    accumulation: terminal_error / 2.0,
                    carried: 0.0,
                    input: segment.terminal_span_error + 2.0 * seconds * reward_half,
                    done: None,
                }).collect(),
                open: (0..segment.nodes.len()).collect(),
            }
        }).collect();
        Ok(Self {
            uniform,
            stay: sub.diagonal.iter().map(|diagonal| 1.0 + diagonal / uniform).collect(),
            tails: segment.nodes.iter().map(|seconds| PoissonTails::new(uniform * seconds)).collect::<Result<_>>()?,
            baseline: columns.iter().map(|column: &ColumnState| {
                let last = column.nodes.last();
                (
                    span(&column.increment) + column.increment_error,
                    last.map_or(0.0, |node| 2.0 * node.accumulation + node.carried + node.input),
                    last.map_or(0.0, |node| (2.0 * node.accumulation + node.carried).max(EPS * sup(&node.value))),
                )
            }).collect(),
            columns,
            work: 0,
            steps: 0,
            alternating: false,
            lazy: false,
        })
    }

    fn complete(&self) -> bool {
        self.columns.iter().all(|column| column.open.is_empty())
    }

    /// Whether some open node can no longer meet the budget: its carried
    /// error 2·accumulation + carried + input never decreases (each step
    /// adds to the first two, the last is fixed), and both stopping rules
    /// need that error times (1 + 4ε) within the budget. Such a solve can
    /// only end at the resources, so it stops here with its valid partial
    /// bound (`finish`) instead of stepping to the deadline.
    fn unreachable(&self, segment: &Strip<'_>) -> bool {
        self.columns.iter().any(|column| column.open.iter().any(|&index| {
            let node = &column.nodes[index];
            (2.0 * node.accumulation + node.carried + node.input) * (1.0 + 4.0 * EPS) > segment.budget
        }))
    }

    /// Charge all active columns, node accumulations and sparse work before
    /// doing it. The return value identifies an observed alternating mode.
    fn step(&mut self, sub: &Available, segment: &Strip<'_>, work: &mut dyn SolverWork) -> Result<bool> {
        let active: Vec<bool> = self.columns.iter().map(|column| !column.open.is_empty()).collect();
        let cost = self.columns.iter().filter(|column| !column.open.is_empty()).try_fold(0usize, |total, column| {
            sub.column.len().checked_add(sub.index.len())?
                .checked_add(sub.index.len().checked_mul(column.open.len())?)
                .and_then(|cost| total.checked_add(cost))
        }).ok_or("value propagation work overflow")?;
        work.charge(cost)?;
        self.work = self.work.saturating_add(cost);
        self.steps = self.steps.saturating_add(1);
        // Load each CSR entry once and apply it to every active column.
        for i in 0..sub.index.len() {
            for (column, _) in self.columns.iter_mut().zip(&active).filter(|(_, active)| **active) {
                column.next[i] = self.stay[i] * column.increment[i];
            }
            for entry in sub.row_start[i]..sub.row_start[i + 1] {
                let rate = sub.rate[entry] / self.uniform;
                let target = sub.column[entry];
                for (column, _) in self.columns.iter_mut().zip(&active).filter(|(_, active)| **active) {
                    column.next[i] += rate * column.increment[target];
                }
            }
        }
        // The tails at this step's index k (the first step reads k = 0),
        // in O(1) per open node.
        let k = self.steps - 1;
        let matvec_gamma = gamma_bound(sub.longest_row + 2) + 2.0 * EPS;
        let mut alternating = false;
        let tails = &self.tails;
        for column in &mut self.columns {
            if column.open.is_empty() {
                continue;
            }
            center(&mut column.next);
            let next_error = column.increment_error
                + 2.0 * (matvec_gamma * sup(&column.increment) + EPS * sup(&column.next));
            let increment_span = span(&column.increment);
            let change_span = difference_span(&column.next, &column.increment) * (1.0 + 2.0 * EPS);
            // Alternation (the change exceeds both increments) or
            // stagnation of the hold tail's residual span(P d − d) (it
            // does not contract from one step to the next; on several
            // closed classes with different gains d tends to a nonconstant
            // limit while this residual still vanishes, so they do not
            // trigger it): the minimal kernel may need ~Λs steps, and the
            // lazy kernel Λ = 2·max departure is compared (§5.1).
            let next_span = span(&column.next);
            alternating |= change_span > increment_span.max(next_span)
                || (change_span > 0.0 && change_span >= column.change);
            column.change = change_span;
            let open = std::mem::take(&mut column.open);
            let mut still = Vec::with_capacity(open.len());
            for node_index in open {
                let state = &mut column.nodes[node_index];
                let tail = tails[node_index].at(k);
                let accumulated = 2.0 * state.accumulation + state.carried + state.input;
                let drop = tail.m1_upper() * (increment_span + column.increment_error);
                let hold = tail.m2_upper() / 2.0 * (change_span + next_error + column.increment_error);
                let hold_rounding = tail.m1_error * increment_span + tail.m1 * column.increment_error
                    + 4.0 * EPS * (sup(&state.value) + tail.m1 * sup(&column.increment));
                // Include outward rounding in the actual stopping condition.
                let drop_error = (drop + accumulated) * (1.0 + 4.0 * EPS);
                let hold_error = (hold + hold_rounding + accumulated) * (1.0 + 4.0 * EPS);
                let rounding = (2.0 * state.accumulation + state.carried).max(EPS * sup(&state.value));
                let fits = |tail: f64, error: f64| error <= segment.budget && (!segment.to_rounding || tail <= rounding);
                if fits(drop, drop_error) {
                    state.done = Some(NodeValue {
                        seconds: segment.nodes[node_index], values: std::mem::take(&mut state.value), span_error: drop_error,
                    });
                } else if fits(hold + hold_rounding, hold_error) {
                    for (value, increment) in state.value.iter_mut().zip(&column.increment) {
                        *value += tail.m1 * increment;
                    }
                    center(&mut state.value);
                    state.done = Some(NodeValue {
                        seconds: segment.nodes[node_index], values: std::mem::take(&mut state.value), span_error: hold_error,
                    });
                } else {
                    for (value, increment) in state.value.iter_mut().zip(&column.increment) {
                        *value += tail.survival * increment;
                    }
                    state.accumulation += 2.0 * EPS * (sup(&state.value) + tail.survival * sup(&column.increment))
                        + tail.survival_error * sup(&column.increment);
                    state.carried += tail.survival * column.increment_error;
                }
                if state.done.is_none() {
                    still.push(node_index);
                }
            }
            column.open = still;
            std::mem::swap(&mut column.increment, &mut column.next);
            column.increment_error = next_error;
        }
        self.alternating |= alternating;
        Ok(alternating)
    }

    /// If a resource deadline interrupts the solve, retain each column's
    /// certified partial sum and its actual remaining drop-tail error.
    fn finish(self, sub: &Available, segment: &Strip<'_>) -> Result<Vec<CenteredValues>> {
        let x = self.uniform * segment.nodes.last().copied().unwrap_or(0.0);
        // A boundary-layer strip also stops at the rounding level (the drop
        // tail no larger than the accumulated rounding): its baseline room
        // is the smaller of the budget's and the starting rounding level.
        let baseline_steps = self.baseline.iter().map(|&(span, base, rounding)| {
            let budget = segment.budget / (1.0 + 4.0 * EPS) - base;
            let room = if segment.to_rounding { budget.min(rounding) } else { budget };
            baseline_steps(x, span, room)
        }).try_fold(0u64, |most, steps| steps.map(|steps| most.max(steps)));
        let mixing = Mixing {
            steps: self.steps,
            poisson_mean: x,
            baseline_steps,
            alternating: self.alternating,
            lazy: self.lazy,
            complete: self.complete(),
        };
        // A node left open reads the drop tail at the next index.
        let tails: Vec<PoissonTail> = if self.complete() { Vec::new() } else {
            self.tails.iter().map(|tails| tails.at(self.steps)).collect()
        };
        self.columns.into_iter().map(|column| {
            let mut mask = vec![false; segment.rows];
            for &row in &sub.index {
                mask[row] = true;
            }
            let nodes = column.nodes.into_iter().enumerate().map(|(index, state)| {
                let compact = state.done.unwrap_or_else(|| NodeValue {
                    seconds: segment.nodes[index],
                    values: state.value,
                    span_error: (tails[index].m1_upper() * (span(&column.increment) + column.increment_error)
                        + 2.0 * state.accumulation + state.carried + state.input) * (1.0 + 4.0 * EPS),
                });
                let mut values = vec![0.0; segment.rows];
                for (index, &row) in sub.index.iter().enumerate() {
                    values[row] = compact.values[index];
                }
                NodeValue { seconds: compact.seconds, values, span_error: compact.span_error }
            }).collect();
            Ok(CenteredValues { available: mask, nodes, reduction: ReductionOutcome::Refused(ReductionRefusal::NotApplicable), mixing })
        }).collect()
    }
}

/// The value of one frozen segment (§5.0 + §5.1): the verified fast–slow
/// reduction is tried first (`reduction::evaluate_reduced`); it is used
/// only when it saves sparse work and its full original-equation error
/// bound meets the budget. Otherwise F = ∅ and the same centered
/// uniformization runs on every available row.
/// A single segment without earlier pieces (tests; production goes through
/// `evaluate_with` and the band's memo).
#[cfg(test)]
pub(crate) fn evaluate(segment: &Segment<'_>, work: &mut dyn SolverWork) -> Result<CenteredValues> {
    evaluate_with(segment, &mut ReductionMemo::default(), work)
}

/// What the solves of one frozen row set (every piece of one policy band)
/// learned for the next piece on the same rows (§5.0 "已验证选择随真实
/// 模型/合法域变化复核", not recomputed per calendar piece):
/// - a settled refusal (every candidate tried and refused on the rows
///   alone, `reduction::Refused`) for one available set and strip length
///   is not attempted again on that set and length: the available set
///   changes the subsystem, its departures and candidates, and the length
///   changes which candidates have time-scale evidence;
/// - the sparse work per second an unreduced solve of these rows actually
///   took: the unreduced estimate is the smaller of Λs·(…) and it.
/// Its owner creates it for one row set and drops it with them.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReductionMemo {
    refused: std::collections::BTreeMap<(Vec<bool>, u64), ReductionRefusal>,
    /// Measured work per second, per (available set, strip length).
    measured: std::collections::BTreeMap<(Vec<bool>, u64), reduction::Measured>,
}

impl ReductionMemo {
    fn key(segment: &Segment<'_>) -> (Vec<bool>, u64) {
        let mask = segment.terminal_available.map_or_else(|| vec![true; segment.rows.len()], <[bool]>::to_vec);
        (mask, segment.nodes[segment.nodes.len() - 1].to_bits())
    }

    /// The rates slot of `key`, admitting a new entry's memory first; None
    /// (nothing recorded) when the admission refuses it: a measurement is
    /// never worth failing the values already computed.
    fn slot<'a>(
        measured: &'a mut std::collections::BTreeMap<(Vec<bool>, u64), reduction::Measured>, key: &(Vec<bool>, u64),
        work: &mut dyn SolverWork,
    ) -> Option<&'a mut reduction::Measured> {
        if !measured.contains_key(key) && super::inventory::reserve_solver_items::<bool>(work, key.0.len()).is_err() {
            return None;
        }
        Some(measured.entry(key.clone()).or_default())
    }

    /// Keep the larger of the old and new rates (the costlier piece).
    fn record(slot: &mut Option<f64>, used: usize, seconds: f64) {
        if seconds > 0.0 && used > 0 {
            let rate = used as f64 / seconds;
            *slot = Some(slot.map_or(rate, |old| old.max(rate)));
        }
    }
}

/// `evaluate` with the memo of earlier pieces on the same rows.
pub(crate) fn evaluate_with(segment: &Segment<'_>, memo: &mut ReductionMemo, work: &mut dyn SolverWork) -> Result<CenteredValues> {
    let checked = check_segment(segment, None)?;
    let key = ReductionMemo::key(segment);
    let seconds = segment.nodes[segment.nodes.len() - 1];
    let measured = memo.measured.get(&key).copied().unwrap_or_default();
    let (refusal, unreduced) = match memo.refused.get(&key) {
        Some(&refusal) => (refusal, None),
        None => {
            let remaining = work.remaining();
            match reduction::evaluate_reduced(segment, &checked, measured, work)? {
                Ok(reduced) => {
                    let used = remaining.saturating_sub(work.remaining());
                    // Only the static path's cost is the cost of reducing
                    // these rows: a boundary layer's full part depends on
                    // the piece's terminal, so it is not recorded.
                    let static_path = matches!(&reduced.reduction, ReductionOutcome::Used(report) if report.handoff_seconds == 0.0);
                    if static_path
                        && let Some(slot) = ReductionMemo::slot(&mut memo.measured, &key, work)
                    {
                        ReductionMemo::record(&mut slot.reduced, used, seconds);
                    }
                    return Ok(reduced);
                }
                Err(refused) => {
                    if refused.settled
                        && super::inventory::reserve_solver_items::<bool>(work, key.0.len()).is_ok()
                    {
                        memo.refused.insert(key.clone(), refused.refusal);
                    }
                    (refused.refusal, refused.unreduced)
                }
            }
        }
    };
    let mut values = match unreduced {
        // A boundary-layer attempt that found no room already solved the
        // whole segment with the full generator: that is the unreduced
        // solve. Its work is not a plain solve's, so no rate is measured.
        Some(values) => values,
        None => {
            let remaining = work.remaining();
            let values = evaluate_columns(segment, checked, None, work)?.pop().ok_or("missing value column")?;
            let used = remaining.saturating_sub(work.remaining());
            if let Some(slot) = ReductionMemo::slot(&mut memo.measured, &key, work) {
                ReductionMemo::record(&mut slot.unreduced, used, seconds);
            }
            values
        }
    };
    values.reduction = ReductionOutcome::Refused(refusal);
    Ok(values)
}

/// A validated segment: its column count and the workspace item count
/// reserved before any solver allocation.
pub(super) struct Checked {
    pub columns: usize,
    pub items: usize,
}

fn check_segment(segment: &Segment<'_>, rewards: Option<&[Vec<f64>]>) -> Result<Checked> {
    let rows = segment.rows;
    rows.validate()?;
    let n = rows.len();
    if segment.terminal.len() != n
        || segment.terminal_available.is_some_and(|mask| mask.len() != n)
        || segment.terminal.iter().enumerate().any(|(i, value)| {
            rows.boundary_value[i].is_none() && !value.is_finite()
                && segment.terminal_available.is_none_or(|mask| mask[i])
        })
        || !(segment.terminal_span_error.is_finite() && segment.terminal_span_error >= 0.0)
        || !(segment.budget.is_finite() && segment.budget > 0.0)
        || segment.nodes.is_empty()
        || segment.nodes.iter().any(|s| !(s.is_finite() && *s >= 0.0))
        || segment.nodes.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err("invalid value segment".into());
    }
    let columns = rewards.map_or(1, |rewards| rewards.first().map_or(0, Vec::len));
    if columns == 0 || rewards.is_some_and(|rewards| rewards.len() != n
        || rewards.iter().any(|row| row.len() != columns || row.iter().any(|value| !value.is_finite())))
    {
        return Err("invalid value reward columns".into());
    }
    // Closed-subsystem indices, reverse adjacency, compact work, expanded
    // output and node metadata, counted before any solver allocation.
    let items = n.checked_mul(12).and_then(|size| size.checked_add(rows.column.len().checked_mul(4)?))
        .and_then(|size| size.checked_add(columns.checked_mul(n)?.checked_mul(8usize.checked_add(segment.nodes.len().checked_mul(2)?)?)?))
        .ok_or("value workspace size overflow")?;
    Ok(Checked { columns, items })
}

fn evaluate_columns(
    segment: &Segment<'_>, checked: Checked, rewards: Option<&[Vec<f64>]>, work: &mut dyn SolverWork,
) -> Result<Vec<CenteredValues>> {
    let rows = segment.rows;
    let n = rows.len();
    reserve_solver_items::<f64>(work, checked.items)?;
    let sub = available(rows, segment.terminal_available)?;
    if sub.index.is_empty() {
        return Err("Unknown: no row of the segment has a value".into());
    }
    let terminal: Vec<f64> = sub.index.iter().map(|&i| rows.boundary_value[i]
        .map_or(segment.terminal[i], Interval::midpoint)).collect();
    // A boundary is absorbing. Starting in the interior, its radius
    // contributes only on first exit. Integrating the radius-weighted
    // exit intensity up to exit bounds that expected radius at each time.
    let mut boundary_radius = 0.0_f64;
    let mut boundary_intensity = 0.0_f64;
    let mut radii = Vec::new();
    let mut exit_intensities = Vec::new();
    let mut reaches_boundary = Vec::new();
    if sub.index.iter().any(|&row| {
        rows.boundary_value[row].is_some_and(|boundary| boundary.lower < boundary.upper)
    }) {
        reserve_solver_items::<f64>(work, n)?;
        reserve_solver_items::<(f64, f64, f64)>(work, sub.index.len())?;
        radii.try_reserve_exact(n).map_err(|_| super::inventory::allocation_refused(
            work, "solver resource exhausted: boundary radii",
        ))?;
        radii.resize(n, 0.0);
        exit_intensities.try_reserve_exact(sub.index.len()).map_err(|_| super::inventory::allocation_refused(
            work, "solver resource exhausted: boundary exit intensities",
        ))?;
        for &row in &sub.index {
            if let Some(boundary) = rows.boundary_value[row] {
                let midpoint = Interval::point(boundary.midpoint());
                let radius = midpoint.sub(Interval::point(boundary.lower))?.upper
                    .max(Interval::point(boundary.upper).sub(midpoint)?.upper);
                radii[row] = radius;
                boundary_radius = boundary_radius.max(radius);
            }
        }
        // A state outside the reverse closure of all uncertain boundaries
        // has exactly zero first-exit error, even if propagation stops early.
        let d = sub.index.len();
        reserve_solver_items::<usize>(work, d.saturating_mul(5).saturating_add(sub.column.len().saturating_mul(4)))?;
        work.charge(d.saturating_add(sub.column.len()))?;
        reaches_boundary.resize(d, false);
        let mut predecessors = vec![Vec::new(); sub.index.len()];
        let mut pending = Vec::new();
        for (i, &row) in sub.index.iter().enumerate() {
            if radii[row] > 0.0 {
                reaches_boundary[i] = true;
                pending.push(i);
            }
            for edge in sub.row_start[i]..sub.row_start[i + 1] {
                if sub.rate[edge] > 0.0 {
                    predecessors[sub.column[edge]].push(i);
                }
            }
        }
        while let Some(target) = pending.pop() {
            for &source in &predecessors[target] {
                if !reaches_boundary[source] {
                    reaches_boundary[source] = true;
                    pending.push(source);
                }
            }
        }
        let bound_work = sub.index.len().saturating_mul(
            1usize.saturating_add(segment.nodes.len().saturating_mul(checked.columns)),
        ).saturating_add(sub.column.len().saturating_mul(2));
        work.charge(bound_work)?;
        for &row in &sub.index {
            let mut intensity = Interval::point(0.0);
            let mut departure = Interval::point(0.0);
            for edge in rows.row_start[row]..rows.row_start[row + 1] {
                let rate = rows.rate[edge];
                departure = departure.add(Interval::point(rate))?;
                let radius = radii[rows.column[edge]];
                if radius > 0.0 {
                    intensity = intensity.add(Interval::point(radius).scale(rate)?)?;
                }
            }
            boundary_intensity = boundary_intensity.max(intensity.upper);
            exit_intensities.push((intensity.upper, departure.upper, 0.0));
        }
        for i in 0..d {
            let mut next_intensity = Interval::point(0.0);
            for edge in sub.row_start[i]..sub.row_start[i + 1] {
                let target = sub.column[edge];
                next_intensity = next_intensity.add(
                    Interval::point(exit_intensities[target].0).scale(sub.rate[edge])?,
                )?;
            }
            exit_intensities[i].2 = next_intensity.upper;
        }
    }
    let max_departure = exit_intensities.iter().map(|&(_, departure, _)| departure)
        .fold(0.0_f64, f64::max);
    let columns = (0..checked.columns).map(|column| {
        let reward: Vec<f64> = sub.index.iter().map(|&i| {
            rewards.map_or_else(|| rows.reward[i].midpoint(), |rewards| rewards[i][column])
        }).collect();
        let half = if rewards.is_some() { 0.0 } else {
            sub.index.iter().map(|&i| rows.reward[i].width() / 2.0).fold(0.0_f64, f64::max) * (1.0 + 2.0 * EPS)
        };
        (reward, half)
    }).collect();
    let strip = Strip {
        nodes: segment.nodes, budget: segment.budget,
        terminal_span_error: segment.terminal_span_error,
        rows: n, to_rounding: false,
    };
    let mut solved = propagate_compact(&sub, &strip, &terminal, columns, checked.items, work)?;
    if boundary_radius > 0.0 {
        // The homogeneous recurrence transports a boundary radius only
        // after hitting its absorbing row. Recover absolute radii from
        // centered differences using one absorbing row as the reference.
        // A small reference radius reduces cancellation when recovering
        // small first-exit probabilities from the centered result.
        let reference = sub.index.iter().copied()
            .filter(|&row| rows.boundary_value[row].is_some())
            .min_by(|&a, &b| radii[a].total_cmp(&radii[b]))
            .ok_or("missing absorbing boundary reference")?;
        let refused = work.refusals();
        let transported = match reserve_solver_items::<f64>(work, checked.items) {
            Ok(()) => {
                let initial: Vec<_> = sub.index.iter().map(|&row| radii[row]).collect();
                let radius_strip = Strip { terminal_span_error: 0.0, ..strip };
                propagate_compact(
                    &sub, &radius_strip, &initial, vec![(vec![0.0; sub.index.len()], 0.0)],
                    checked.items, work,
                )?.pop()
            }
            Err(_) if work.refused_since(refused) => {
                work.recovered();
                None
            }
            Err(error) => return Err(error),
        };
        for column in &mut solved {
            for (index, node) in column.nodes.iter_mut().enumerate() {
                let transported = transported.as_ref().map(|values| &values.nodes[index]);
                // Before the first jump the exit intensity is that of the
                // starting row. The chance of any jump by time u is at
                // most departure*u. After a jump use the global intensity.
                let seconds = Interval::point(node.seconds);
                let mut largest = 0.0_f64;
                let mut second = 0.0_f64;
                for ((&row, &(direct, departure, next_intensity)), &reachable) in sub.index.iter().zip(&exit_intensities).zip(&reaches_boundary) {
                    if !reachable {
                        continue;
                    }
                    let mut radius = if rows.boundary_value[row].is_some() {
                        radii[row]
                    } else {
                        let time_after_jump = seconds.scale(departure)?.scale(0.5)?.upper.min(1.0);
                        let intensity = Interval::point(boundary_intensity)
                            .scale(time_after_jump)?.add(Interval::point(direct))?;
                        let mut bound = seconds.mul(intensity)?.upper.min(boundary_radius)
                            .min(seconds.scale(boundary_intensity)?.upper);
                        // At most one jump contributes through the actual
                        // successor intensities. Two or more jumps by u
                        // have probability at most departure·max_departure·u²/2.
                        let local = (|| -> Result<f64> {
                            let later = seconds.scale(departure)?.scale(max_departure)?
                                .scale(boundary_intensity)?.div_positive(Interval::point(6.0))?;
                            let rhs = later.add(Interval::point(next_intensity).scale(0.5)?)?;
                            let average = seconds.mul(rhs)?.add(Interval::point(direct))?;
                            Ok(seconds.mul(average)?.upper)
                        })();
                        if let Ok(local) = local {
                            bound = bound.min(local);
                        }
                        bound
                    };
                    if let Some(value) = transported {
                        let upper = Interval::point(value.values[row])
                            .sub(Interval::point(value.values[reference]))?
                            .add(Interval::point(radii[reference]))?
                            .add(Interval::point(value.span_error))?.upper;
                        radius = radius.min(upper.max(0.0));
                    }
                    second = second.max(largest.min(radius));
                    largest = largest.max(radius);
                }
                let extra = Interval::point(largest).add(Interval::point(second))?;
                node.span_error = Interval::point(node.span_error).add(extra)?.upper;
            }
        }
    }
    Ok(solved)
}

/// The centered uniformization on one compact closed CSR: per reward
/// column (compact reward, reward enclosure half-width), the values at the
/// strip nodes expanded to `strip.rows` through `sub.index`.
pub(super) fn propagate_compact(
    sub: &Available, strip: &Strip<'_>, terminal: &[f64], columns: Vec<(Vec<f64>, f64)>, items: usize,
    work: &mut dyn SolverWork,
) -> Result<Vec<CenteredValues>> {
    let d = sub.index.len();
    let n = strip.rows;
    let mut centered_terminal = terminal.to_vec();
    center(&mut centered_terminal);
    let terminal_center_error = 2.0 * EPS * sup(&centered_terminal);
    let departure = sub.diagonal.iter().map(|value| -value).fold(0.0_f64, f64::max);
    let row_gamma = gamma_bound(sub.longest_row + 3);
    let mut increments = Vec::with_capacity(columns.len());
    for (reward, half) in columns {
        let mut increment = vec![0.0; d];
        let mut first_error = 0.0_f64;
        for i in 0..d {
            let mut sum = sub.diagonal[i] * terminal[i] + reward[i];
            let mut magnitude = (sub.diagonal[i] * terminal[i]).abs() + reward[i].abs();
            for entry in sub.row_start[i]..sub.row_start[i + 1] {
                sum += sub.rate[entry] * terminal[sub.column[entry]];
                magnitude += (sub.rate[entry] * terminal[sub.column[entry]]).abs();
            }
            increment[i] = sum;
            first_error = first_error.max(row_gamma * magnitude);
        }
        if departure == 0.0 {
            // With L=0 this is b, needed by the analytic branch below.
            increments.push((reward, 0.0, half));
        } else {
            center(&mut increment);
            let error = 2.0 * (first_error + EPS * sup(&increment));
            increments.push((increment, error, half));
        }
    }
    if departure == 0.0 {
        // L = 0: V = G + s b exactly (§5.1).
        return increments.into_iter().map(|(reward, _, half)| {
            let mut mask = vec![false; n];
            for &row in &sub.index { mask[row] = true; }
            let nodes = strip.nodes.iter().map(|&seconds| {
                let mut compact: Vec<_> = terminal.iter().zip(&reward).map(|(g, b)| g + seconds * b).collect();
                center(&mut compact);
                let mut values = vec![0.0; n];
                for (index, &row) in sub.index.iter().enumerate() { values[row] = compact[index]; }
                NodeValue {
                    seconds, values,
                    span_error: strip.terminal_span_error + 2.0 * seconds * half
                        + 8.0 * EPS * (sup(terminal) + seconds * sup(&reward)),
                }
            }).collect();
            Ok(CenteredValues { available: mask, nodes, reduction: ReductionOutcome::Refused(ReductionRefusal::NotApplicable), mixing: Mixing::EXACT })
        }).collect();
    }
    let uniform = minimal_safe_rate(departure)?;
    let mut primary = Propagation::new(strip, sub, uniform, &increments, &centered_terminal, terminal_center_error)?;
    let mut lazy: Option<Propagation> = None;
    let mut compared = false;
    loop {
        if primary.unreachable(strip) && lazy.as_ref().is_none_or(|candidate| candidate.unreachable(strip)) {
            break;
        }
        let refused = work.refusals();
        let alternating = match primary.step(sub, strip, work) {
            Ok(alternating) => alternating,
            Err(_) if work.refused_since(refused) => { work.recovered(); break },
            Err(reason) => return Err(reason),
        };
        if let Some(candidate) = &mut lazy {
            let refused = work.refusals();
            match candidate.step(sub, strip, work) {
                Ok(_) => {}
                Err(_) if work.refused_since(refused) => { work.recovered(); break },
                Err(reason) => return Err(reason),
            }
            if candidate.complete() && (!primary.complete() || candidate.work < primary.work) {
                // The race's steps and the primary's alternation belong to
                // this solve's reading (`Mixing`).
                let mut winner = lazy.take().ok_or("missing lazy propagation")?;
                winner.steps = winner.steps.saturating_add(primary.steps);
                winner.alternating |= primary.alternating;
                return winner.finish(sub, strip);
            }
        }
        if primary.complete() {
            primary.steps = primary.steps.saturating_add(lazy.as_ref().map_or(0, |candidate| candidate.steps));
            return primary.finish(sub, strip);
        }
        if alternating && !compared {
            compared = true;
            let lazy_rate = 2.0 * departure;
            if lazy_rate.is_finite() && (lazy_rate * strip.nodes[strip.nodes.len() - 1]).is_finite() {
                // Race complete certified solves at equal sparse-work rounds.
                // Actual steps include every column and time node. No short
                // tail probe is used to predict the winning kernel.
                let refused = work.refusals();
                match reserve_solver_items::<f64>(work, items) {
                    Ok(()) => {
                        let mut candidate = Propagation::new(strip, sub, lazy_rate, &increments, &centered_terminal, terminal_center_error)?;
                        candidate.lazy = true;
                        lazy = Some(candidate);
                    }
                    Err(_) if work.refused_since(refused) => work.recovered(),
                    Err(reason) => return Err(reason),
                }
            }
        }
    }
    // A deadline, or a budget no step can meet, preserves the partial
    // primary with its bound.
    primary.steps = primary.steps.saturating_add(lazy.as_ref().map_or(0, |candidate| candidate.steps));
    primary.finish(sub, strip)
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
    /// Approximate mass absorbed at known omitted transitions.
    pub escaped_mass: f64,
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
    // A fully enumerated frontier row still has a known outgoing law.
    // Keep every omitted transition in an absorbing sink; other unbuilt
    // rows remain unknown absorbing states for proposal weighting.
    let frontier = rows.frontier.as_ref().filter(|_| rows.frontier_complete);
    let frontier_source = frontier.map(|(source, _)| *source);
    let exit_rate = frontier.map_or(0.0, |(_, marks)| marks.iter().map(|mark| mark.rate).sum());
    let width = n.checked_add(usize::from(frontier.is_some())).ok_or("forward projection size overflow")?;
    let built = |i: usize| rows.status[i] == RowStatus::Built || frontier_source == Some(i);
    let diagonal = |i: usize| rows.diagonal[i] - if frontier_source == Some(i) { exit_rate } else { 0.0 };
    let departure = (0..n).filter(|&i| built(i)).map(|i| -diagonal(i)).fold(0.0_f64, f64::max);
    if departure == 0.0 || seconds == 0.0 || total == 0.0 {
        return Ok(Occupancy {
            occupancy: initial.iter().map(|mass| mass * seconds).collect(), law: initial.to_vec(), complete: true,
            occupancy_error: 0.0, law_error: 0.0, used: 0, escaped_mass: 0.0,
        });
    }
    let step = rows.column.len().saturating_add(width.saturating_mul(2));
    reserve_solver_items::<f64>(work, width.saturating_mul(4))?;
    let uniform = minimal_safe_rate(departure)?;
    let x = uniform * seconds;
    let tolerance = EPS * seconds * total;
    let mut tails = PoissonTails::new(x)?;
    let mut current = initial.to_vec();
    current.resize(width, 0.0);
    let mut next = vec![0.0; width];
    let mut occupied = vec![0.0; width];
    let mut law = vec![0.0; width];
    let mut used = 0usize;
    let mut k = 0u64;
    let finish = |mut occupancy: Vec<f64>, mut law: Vec<f64>, complete, occupancy_error, law_error, used| {
        let escaped_mass = law.get(n).copied().unwrap_or(0.0);
        law.truncate(n);
        occupancy.truncate(n);
        Occupancy { occupancy, law, complete, occupancy_error, law_error, used, escaped_mass }
    };
    loop {
        let tail = tails.advance()?;
        let (pmf, _) = tails.pmf(k);
        for i in 0..width {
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
        if let Some(source) = frontier_source {
            next[n] = current[n] + exit_rate / uniform * current[source];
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
            for i in 0..width {
                occupied[i] += scale * next[i];
                law[i] += weight * next[i];
            }
            return Ok(finish(occupied, law, true, error.0, error.1, used));
        }
        std::mem::swap(&mut current, &mut next);
        k += 1;
    }
}

/// A calendar jump at a Funding settlement or another legal calendar
/// boundary (§5.2): V(t⁻, z) = E[r_jump + V(t⁺, Z⁺) | z]. Each pre-jump row
/// has its jump reward (the scored settlement −u q_elig M f and any
/// request of the reaction it triggers, counted once) and its successor
/// distribution over post-jump rows, nonnegative and summing to one (a
/// real nonnegative projection when the state space changes).
pub(crate) struct CalendarJump<'a> {
    pub reward: &'a [crate::control::interval::Interval],
    pub successors: &'a [Vec<(usize, f64)>],
}

/// The terminal of the segment before a jump: its values, availability
/// (unavailable where the jump's reward or any successor is) and span
/// error (the post-jump error carried non-expansively by the normalized
/// weights, plus the reward enclosure and rounding).
#[derive(Clone, Debug)]
pub(crate) struct JumpTerminal {
    pub values: Vec<f64>,
    pub available: Vec<bool>,
    pub span_error: f64,
}

pub(crate) fn calendar_jump(after: &CenteredValues, node: usize, jump: &CalendarJump<'_>) -> Result<JumpTerminal> {
    let post = after.nodes.get(node).ok_or("unknown value node")?;
    if jump.reward.len() != jump.successors.len() {
        return Err("calendar jump shape".into());
    }
    let mut values = vec![f64::NAN; jump.reward.len()];
    let mut available = vec![false; jump.reward.len()];
    let mut reward_half = 0.0_f64;
    let mut rounding = 0.0_f64;
    for (i, (reward, successors)) in jump.reward.iter().zip(jump.successors).enumerate() {
        if !(reward.lower.is_finite() && reward.upper.is_finite()) {
            continue;
        }
        let total: f64 = successors.iter().map(|(_, weight)| weight).sum();
        if successors.is_empty() || successors.iter().any(|&(_, weight)| !(weight.is_finite() && weight >= 0.0))
            || (total - 1.0).abs() > 4.0 * EPS * successors.len() as f64
        {
            return Err("calendar jump successors are not one normalized law".into());
        }
        // Classify every positive-weight branch before deciding: a ruined
        // branch makes the expectation −∞ only when every other branch is
        // bounded above (finite, available) or ruined; with a branch of
        // unknown upper bound the expectation is Unknown (−∞ + ∞).
        let ruined = |row: usize| post.values.get(row) == Some(&f64::NEG_INFINITY);
        let positive = || successors.iter().filter(|(_, weight)| *weight > 0.0);
        if positive().any(|&(row, _)| ruined(row)) {
            if positive().all(|&(row, _)| ruined(row) || after.available.get(row).copied().unwrap_or(false)) {
                values[i] = f64::NEG_INFINITY;
            }
            continue;
        }
        if successors.iter().any(|&(row, weight)| weight > 0.0
            && !after.available.get(row).copied().unwrap_or(false))
        {
            continue;
        }
        let mut sum = reward.midpoint();
        let mut magnitude = sum.abs();
        for &(row, weight) in successors.iter().filter(|(_, weight)| *weight > 0.0) {
            sum += weight * post.values[row];
            magnitude += (weight * post.values[row]).abs();
        }
        values[i] = sum;
        available[i] = true;
        reward_half = reward_half.max(reward.width() / 2.0);
        rounding = rounding.max(gamma_bound(2 * successors.len() + 2) * magnitude);
    }
    let span_error = (post.span_error + 2.0 * reward_half + 2.0 * rounding) * (1.0 + 4.0 * EPS);
    Ok(JumpTerminal { values, available, span_error })
}

/// The improvement residual of a proposed reference π' against π on the
/// same state representation and terminal (§5.3):
/// ρ = b_π' − b_π + (L_π' − L_π) V^π. With δV = V^π' − V^π,
/// δV' = L_π' δV + ρ and δV(0) = 0, so ρ ≥ 0 on every state (beyond its
/// rounding bound) proves V^π' ≥ V^π in the model at every remaining time
/// of the segment. Returns whether every available row's ρ is at least
/// minus its bound (rounding, reward enclosure, value span error): only a
/// full-domain nonnegative residual proves improvement.
///
/// Only the rows marked `available` are compared (a closed subsystem of
/// both row sets: every successor of an available row is available).
pub(crate) fn improvement_residual(
    current: &JointRows, proposed: &JointRows, value: &[f64], value_span_error: f64, available: &[bool],
) -> Result<bool> {
    current.validate()?;
    proposed.validate()?;
    let n = current.len();
    if proposed.len() != n || value.len() != n || available.len() != n
        || (0..n).any(|i| available[i] && !value[i].is_finite())
        || !(value_span_error.is_finite() && value_span_error >= 0.0)
    {
        return Err("invalid improvement residual input".into());
    }
    let modeled = |rows: &JointRows, i: usize| rows.status[i] == RowStatus::Built || rows.boundary_value[i].is_some();
    if let Some(row) = (0..n).find(|&i| available[i]
        && (!modeled(current, i) || !modeled(proposed, i)
            || current.boundary_value[i] != proposed.boundary_value[i])) {
        return Err(format!("Unknown: improvement residual reads row {row}, which is not built"));
    }
    for rows in [current, proposed] {
        for i in (0..n).filter(|&i| available[i]) {
            if rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter().any(|&j| !available[j]) {
                return Err("improvement residual rows are not closed on the available set".into());
            }
        }
    }
    let apply = |rows: &JointRows, i: usize| -> (f64, f64, f64) {
        // (L V)_i written as Σ_j L_ij (V_j − V_i): a constant in V cancels,
        // so a span error of V gives at most departure·span error.
        let mut sum = 0.0;
        let mut magnitude = 0.0;
        let mut departure = 0.0;
        for entry in rows.row_start[i]..rows.row_start[i + 1] {
            let term = rows.rate[entry] * (value[rows.column[entry]] - value[i]);
            sum += term;
            magnitude += term.abs();
            departure += rows.rate[entry];
        }
        let rounding = gamma_bound(rows.row_start[i + 1] - rows.row_start[i] + 2) * magnitude;
        (sum, rounding, departure)
    };
    for i in 0..n {
        if !available[i] {
            continue;
        }
        let (new, new_rounding, new_departure) = apply(proposed, i);
        let (old, old_rounding, old_departure) = apply(current, i);
        let reward = proposed.reward[i].sub(current.reward[i])?;
        let value_part = new - old;
        let rho = reward.midpoint() + value_part;
        let bound = (reward.width() / 2.0 + new_rounding + old_rounding
            + (new_departure + old_departure) * value_span_error
            + 4.0 * EPS * (reward.midpoint().abs() + value_part.abs())) * (1.0 + 4.0 * EPS);
        if rho < -bound {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Linear interpolation inside one frozen segment between strip nodes Δs
/// apart: span error ≤ Δs² span(L(LG + b))/8 (V'' = e^{sL} L(LG + b) and
/// e^{sL} is span non-expansive); endpoint errors are added by the reader.
/// Over the `available` rows (closed: no available row reaches another).
pub(crate) fn interpolation_span_error(rows: &JointRows, terminal: &[f64], spacing: f64, available: &[bool]) -> Result<f64> {
    rows.validate()?;
    let n = rows.len();
    if terminal.len() != n || available.len() != n || !(spacing.is_finite() && spacing >= 0.0)
        || (0..n).any(|i| available[i]
            && ((rows.status[i] != RowStatus::Built && rows.boundary_value[i].is_none()) || (rows.boundary_value[i].is_none() && !terminal[i].is_finite())
            || rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter().any(|&j| !available[j])))
    {
        return Err("invalid interpolation error input".into());
    }
    let apply = |vector: &[f64]| -> (Vec<f64>, f64) {
        let mut out = vec![0.0; n];
        let mut error = 0.0_f64;
        for i in (0..n).filter(|&i| available[i]) {
            let mut sum = rows.diagonal[i] * vector[i];
            let mut magnitude = sum.abs();
            for entry in rows.row_start[i]..rows.row_start[i + 1] {
                sum += rows.rate[entry] * vector[rows.column[entry]];
                magnitude += (rows.rate[entry] * vector[rows.column[entry]]).abs();
            }
            out[i] = sum;
            error = error.max(gamma_bound(rows.row_start[i + 1] - rows.row_start[i] + 2) * magnitude);
        }
        (out, error)
    };
    let masked = |vector: &[f64]| -> Vec<f64> {
        (0..n).filter(|&i| available[i]).map(|i| vector[i]).collect()
    };
    let terminal: Vec<f64> = (0..n).map(|i| if available[i] {
        rows.boundary_value[i].map_or(terminal[i], Interval::midpoint)
    } else { 0.0 }).collect();
    let (mut first, first_error) = apply(&terminal);
    let mut reward_half = 0.0_f64;
    for i in (0..n).filter(|&i| available[i]) {
        first[i] += rows.reward[i].midpoint();
        reward_half = reward_half.max((rows.reward[i].upper - rows.reward[i].lower) / 2.0);
    }
    let departure = (0..n).filter(|&i| available[i]).map(|i| -rows.diagonal[i]).fold(0.0, f64::max);
    let (second, second_error) = apply(&first);
    if !available.iter().any(|&a| a) {
        return Ok(0.0);
    }
    // L maps a sup error e to at most 2·departure·e.
    let error = 2.0 * (second_error + 2.0 * departure * (first_error + reward_half + EPS * sup(&masked(&first))));
    Ok(spacing * spacing * (span(&masked(&second)) + error) / 8.0 * (1.0 + 4.0 * EPS))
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

    fn segment<'a>(rows: &'a JointRows, terminal: &'a [f64], nodes: &'a [f64], budget: f64) -> Segment<'a> {
        Segment { rows, terminal, terminal_span_error: 0.0, terminal_available: None, nodes, budget }
    }

    /// Independent reference: classical RK4 on the uncentered equation.
    fn rk4(rows: &JointRows, terminal: &[f64], seconds: f64, steps: usize) -> Vec<f64> {
        let n = rows.len();
        let drift = |v: &[f64]| -> Vec<f64> {
            (0..n).map(|i| {
                rows.reward[i].midpoint() + rows.diagonal[i] * v[i]
                    + (rows.row_start[i]..rows.row_start[i + 1]).map(|e| rows.rate[e] * v[rows.column[e]]).sum::<f64>()
            }).collect()
        };
        let h = seconds / steps as f64;
        let mut v = terminal.to_vec();
        for _ in 0..steps {
            let k1 = drift(&v);
            let k2 = drift(&v.iter().zip(&k1).map(|(x, k)| x + h / 2.0 * k).collect::<Vec<_>>());
            let k3 = drift(&v.iter().zip(&k2).map(|(x, k)| x + h / 2.0 * k).collect::<Vec<_>>());
            let k4 = drift(&v.iter().zip(&k3).map(|(x, k)| x + h * k).collect::<Vec<_>>());
            for i in 0..n {
                v[i] += h / 6.0 * (k1[i] + 2.0 * k2[i] + 2.0 * k3[i] + k4[i]);
            }
        }
        v
    }

    /// Every pairwise difference of the published node lies within its
    /// span error (plus `slack` for the reference's own error).
    fn within(node: &NodeValue, truth: &[f64], slack: f64) {
        for i in 0..truth.len() {
            let published = node.values[i] - node.values[0];
            let exact = truth[i] - truth[0];
            assert!((published - exact).abs() <= node.span_error + slack,
                "row {i} at s={}: {published} vs {exact} (error {})", node.seconds, node.span_error);
        }
    }

    /// §8: L = [−λ, λ; 0, 0], g = (0, 1): V₀ − V₁ = −e^{−λs}, short and long.
    #[test]
    fn single_fill_matches_its_closed_form() {
        for (lambda, seconds) in [(2.0, 0.05), (2.0, 25.0)] {
            let rows = chain(2, &[(0, 1, lambda)], &[0.0, 0.0]);
            let values = evaluate(&segment(&rows, &[0.0, 1.0], &[0.0, seconds / 2.0, seconds], 1e-9), &mut usize::MAX.clone()).unwrap();
            for node in &values.nodes {
                let truth = [1.0 - (-lambda * node.seconds).exp(), 1.0];
                within(node, &truth, 1e-15);
                assert!(node.span_error <= 1e-9);
            }
        }
    }

    /// L = 0: V = G + s b exactly.
    #[test]
    fn zero_rates_integrate_the_reward() {
        let rows = chain(3, &[], &[1.0, -2.0, 0.5]);
        let values = evaluate(&segment(&rows, &[0.0, 1.0, 3.0], &[0.0, 4.0], 1e-12), &mut usize::MAX.clone()).unwrap();
        let node = &values.nodes[1];
        within(node, &[4.0, 1.0 - 8.0, 3.0 + 2.0], 1e-12);
    }

    /// Symmetric pair with a reward on one side: d = V₀ − V₁ obeys
    /// d' = 1 − 2a d, d(s) = 1/(2a) + (d₀ − 1/(2a)) e^{−2as}.
    #[test]
    fn constant_reward_matches_its_closed_form() {
        let a = 3.0;
        let rows = chain(2, &[(0, 1, a), (1, 0, a)], &[1.0, 0.0]);
        let values = evaluate(&segment(&rows, &[0.5, 0.0], &[0.0, 0.1, 10.0], 1e-10), &mut usize::MAX.clone()).unwrap();
        for node in &values.nodes {
            let d = 1.0 / (2.0 * a) + (0.5 - 1.0 / (2.0 * a)) * (-2.0 * a * node.seconds).exp();
            within(node, &[d, 0.0], 1e-14);
        }
    }

    /// Periodic (a deterministic 3-cycle: under the minimal Λ, P is nearly a
    /// rotation), asymmetric, and fast–slow mixed chains against RK4.
    #[test]
    fn periodic_asymmetric_and_mixed_chains_match_rk4() {
        let cases: Vec<(JointRows, Vec<f64>, f64)> = vec![
            (chain(3, &[(0, 1, 1.0), (1, 2, 1.0), (2, 0, 1.0)], &[1.0, 0.0, -1.0]), vec![0.0, 0.5, 0.0], 7.0),
            (chain(3, &[(0, 1, 5.0), (1, 0, 0.2), (1, 2, 0.7), (2, 0, 3.0)], &[0.3, -0.1, 0.0]), vec![1.0, 0.0, -1.0], 4.0),
            (chain(3, &[(0, 1, 1.0), (1, 2, 200.0), (2, 0, 1.0)], &[1.0, 0.0, 0.0]), vec![0.0, 0.0, 0.0], 3.0),
        ];
        for (rows, terminal, seconds) in cases {
            let values = evaluate(&segment(&rows, &terminal, &[0.0, seconds / 3.0, seconds], 1e-8), &mut usize::MAX.clone()).unwrap();
            for node in &values.nodes {
                let truth = rk4(&rows, &terminal, node.seconds, 200_000);
                within(node, &truth, 1e-9);
                assert!(node.span_error <= 1e-8);
            }
        }
    }

    /// Span non-expansiveness on random kernels (§8): with no reward, the
    /// propagated value e^{sL}G is a probability average of G row by row,
    /// so span(V(s)) ≤ span(G) at every node (up to the reported error),
    /// and span(V(s)) never grows with s; a normalized calendar jump also
    /// carries a difference of terminals without growing its span.
    #[test]
    fn random_kernels_do_not_expand_the_span() {
        // A fixed linear congruential stream: reproducible random kernels.
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut uniform = move || {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        for trial in 0..24 {
            let n = 2 + trial % 5;
            let mut edges = Vec::new();
            for i in 0..n {
                for j in (0..n).filter(|&j| j != i) {
                    if uniform() < 0.6 {
                        edges.push((i, j, 0.01 + 5.0 * uniform()));
                    }
                }
            }
            let rows = chain(n, &edges, &vec![0.0; n]);
            let terminal: Vec<f64> = (0..n).map(|_| 10.0 * uniform() - 5.0).collect();
            let nodes: Vec<f64> = (0..=12).map(|k| f64::from(k) * 0.5).collect();
            let values = evaluate(&segment(&rows, &terminal, &nodes, 1e-9), &mut usize::MAX.clone()).unwrap();
            let mut previous = span(&terminal);
            for node in &values.nodes {
                let current = span(&node.values);
                assert!(current <= span(&terminal) + 2.0 * node.span_error, "trial {trial} s={}: {current}", node.seconds);
                assert!(current <= previous + 2.0 * node.span_error, "trial {trial} s={}: {current} > {previous}", node.seconds);
                previous = current;
            }
            // A random normalized jump on the difference of two terminals.
            let other: Vec<f64> = (0..n).map(|_| 10.0 * uniform() - 5.0).collect();
            let successors: Vec<Vec<(usize, f64)>> = (0..n).map(|_| {
                let raw: Vec<f64> = (0..n).map(|_| uniform()).collect();
                let total: f64 = raw.iter().sum();
                raw.iter().enumerate().map(|(j, w)| (j, w / total)).collect()
            }).collect();
            let reward = vec![crate::control::interval::Interval::point(0.0); n];
            let jump = |values: &[f64]| calendar_jump(&CenteredValues {
                available: vec![true; n],
                nodes: vec![NodeValue { seconds: 0.0, values: values.to_vec(), span_error: 0.0 }],
                reduction: ReductionOutcome::Refused(ReductionRefusal::NotApplicable),
                mixing: Mixing::EXACT,
            }, 0, &CalendarJump { reward: &reward, successors: &successors }).unwrap();
            let (a, b) = (jump(&terminal), jump(&other));
            let before: Vec<f64> = terminal.iter().zip(&other).map(|(x, y)| x - y).collect();
            let after: Vec<f64> = a.values.iter().zip(&b.values).map(|(x, y)| x - y).collect();
            assert!(span(&after) <= span(&before) + a.span_error + b.span_error, "trial {trial}");
        }
    }

    /// Two closed classes with different long-run gains (absorbing 1 earns
    /// 1/s, absorbing 2 nothing): the span bound holds with no common gain.
    #[test]
    fn several_closed_classes_keep_their_own_gains() {
        let rows = chain(3, &[(0, 1, 2.0), (0, 2, 1.0)], &[0.0, 1.0, 0.0]);
        let terminal = [0.0, 0.0, 0.0];
        let values = evaluate(&segment(&rows, &terminal, &[0.0, 1.0, 20.0], 1e-9), &mut usize::MAX.clone()).unwrap();
        for node in &values.nodes {
            let s = node.seconds;
            // V₁ = s, V₂ = 0, V₀ = ∫₀ˢ 2e^{−3u}(s − u) du.
            let v0 = 2.0 * (s / 3.0 - (1.0 - (-3.0 * s).exp()) / 9.0);
            within(node, &[v0, s, 0.0], 1e-12);
        }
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

    /// A huge Poisson mean with an alternating minimal kernel (two states
    /// swapping at 10⁶/s for 10 s: x = 10⁷): the lazy kernel Λ = 2·max
    /// departure is compared and the solve completes in few steps.
    #[test]
    fn alternating_kernel_with_a_huge_mean_completes() {
        let rate = 1e6;
        let rows = chain(2, &[(0, 1, rate), (1, 0, rate)], &[1.0, 0.0]);
        let mut work = crate::control::inventory::WorkUnits::new(10_000);
        let values = evaluate(&segment(&rows, &[0.0, 0.0], &[0.0, 10.0], 1e-9), &mut work).unwrap();
        let node = &values.nodes[1];
        // d = V₀ − V₁ → 1/(2·rate) (the transient e^{−2·10⁷} is gone).
        within(node, &[1.0 / (2.0 * rate), 0.0], 1e-15);
        assert!(node.span_error <= 1e-9);
    }

    /// The drop and hold tails, each with its own approximation: the
    /// returned value is always within the bound of the approximation the
    /// bound belongs to, at budgets where either tail stops first.
    #[test]
    fn both_tail_forms_return_their_own_approximation() {
        let rows = chain(3, &[(0, 1, 1.0), (1, 2, 0.5), (2, 0, 2.0), (0, 2, 0.3)], &[0.2, 1.0, -0.4]);
        let terminal = [0.0, 1.0, 0.0];
        for budget in [1e-2, 1e-4, 1e-7, 1e-11] {
            let values = evaluate(&segment(&rows, &terminal, &[0.5, 30.0], budget), &mut usize::MAX.clone()).unwrap();
            for node in &values.nodes {
                assert!(node.span_error <= budget);
                // RK4 at h = 10⁻³: truncation ~1e−12, rounding of 3·10⁴ steps below 1e−9.
                within(node, &rk4(&rows, &terminal, node.seconds, 30_000), 1e-9);
            }
        }
    }

    /// The work budget ends before the tails meet the span budget: the
    /// partial value carries its valid drop tail, and a positive action
    /// difference larger than its error stays a positive B (§5.1).
    #[test]
    fn unfinished_budget_still_admits_a_positive_b() {
        let rows = chain(3, &[(0, 1, 1.0), (0, 2, 1.0), (1, 0, 1.0), (1, 2, 1.0), (2, 0, 1.0), (2, 1, 1.0)], &[0.0, 10.0, 0.0]);
        let mut work = crate::control::inventory::WorkUnits::new(45);
        let values = evaluate(&segment(&rows, &[0.0; 3], &[1.0], 1e-9), &mut work).unwrap();
        let node = &values.nodes[0];
        assert!(node.span_error > 1e-9, "the budget did not stop the solve");
        // V₁ − V₂ obeys d' = 10 − 3d.
        let truth_difference = 10.0 / 3.0 * (1.0 - (-3.0_f64).exp());
        let read = node.values[1] - node.values[2];
        let epsilon = action_difference_error(&[(1, 1.0)], &[(2, 1.0)], node.span_error, 0.0).unwrap();
        assert!((read - truth_difference).abs() <= epsilon);
        assert!(read - epsilon > 0.0, "B = {read} − {epsilon}");
    }

    /// Δs² span(L(LG + b))/8 bounds the linear interpolation of e^{−λs}.
    #[test]
    fn interpolation_bound_covers_the_strip() {
        let lambda = 4.0;
        let rows = chain(2, &[(0, 1, lambda)], &[0.0, 0.0]);
        for spacing in [0.01, 0.3, 1.0] {
            let bound = interpolation_span_error(&rows, &[0.0, 1.0], spacing, &[true, true]).unwrap();
            let f = |s: f64| (-lambda * s).exp();
            let worst = (0..=1000).map(|k| {
                let s = spacing * k as f64 / 1000.0;
                (f(s) - (f(0.0) + (f(spacing) - f(0.0)) * s / spacing)).abs()
            }).fold(0.0, f64::max);
            assert!(worst <= bound, "{worst} > {bound}");
        }
    }

    /// A calendar jump is a normalized nonnegative law: it carries the span
    /// error non-expansively and adds its reward once.
    #[test]
    fn calendar_jump_carries_the_error_once() {
        let after = CenteredValues {
            available: vec![true, true],
            nodes: vec![NodeValue { seconds: 0.0, values: vec![0.0, 2.0], span_error: 0.25 }],
            reduction: ReductionOutcome::Refused(ReductionRefusal::NotApplicable),
            mixing: Mixing::EXACT,
        };
        let reward = [Interval::point(1.0), Interval::new(-0.5, -0.3).unwrap()];
        let successors = [vec![(0, 0.5), (1, 0.5)], vec![(1, 1.0)]];
        let jumped = calendar_jump(&after, 0, &CalendarJump { reward: &reward, successors: &successors }).unwrap();
        assert!((jumped.values[0] - 2.0).abs() < 1e-15 && (jumped.values[1] - 1.6).abs() < 1e-15);
        assert!(jumped.span_error >= 0.25 + 0.2 && jumped.span_error < 0.25 + 0.2 + 1e-12);
    }

    /// §5.0/§8: a command takes effect at 1000/s with 1 ms left, G_F = 0,
    /// G_S = 1. The horizon is one exit time (s·q = 1): no time-scale
    /// evidence, so no reduction is proposed whatever the budget, and the
    /// one solve gives the truth V_F = 1 − e^{−1}. The static recovery the
    /// reduction would give (V_F = V_S, error e^{−1} = 0.367879) and its
    /// bound are checked in `reduction::tests`.
    #[test]
    fn one_millisecond_boundary_layer_is_solved_unreduced() {
        let rows = chain(2, &[(0, 1, 1000.0)], &[0.0, 0.0]);
        let terminal = [0.0, 1.0];
        let nodes = [0.0, 0.001];
        for budget in [10.0, 1e-6] {
            let seg = segment(&rows, &terminal, &nodes, budget);
            let checked = check_segment(&seg, None).unwrap();
            assert!(reduction::try_reduce(&seg, &checked, &mut usize::MAX.clone()).unwrap().is_none());
        }
        let values = evaluate(&segment(&rows, &terminal, &nodes, 1e-6), &mut usize::MAX.clone()).unwrap();
        within(&values.nodes[1], &[1.0 - (-1.0_f64).exp(), 1.0], 1e-15);
        assert!(!values.reduction.is_used());
    }

    /// A fast transient phase (exit 10⁴/s) between two slow states: the
    /// reduction saves the work of Λ ≈ 10⁴, its full original-equation
    /// bound meets the budget, and it agrees with the unreduced solve.
    #[test]
    fn fast_phase_reduction_is_used_when_verified() {
        let rows = chain(3, &[(0, 1, 1.0), (1, 2, 1e4), (2, 0, 1.0)], &[1.0, 0.0, 0.0]);
        let terminal = [0.0, 0.0, 0.0];
        let nodes = [0.0, 2.5, 5.0];
        let seg = segment(&rows, &terminal, &nodes, 1e-2);
        let checked = check_segment(&seg, None).unwrap();
        let (reduced, report) = reduction::try_reduce(&seg, &checked, &mut usize::MAX.clone()).unwrap().unwrap();
        assert_eq!((report.fast_rows, report.slow_rows), (1, 2));
        assert!(report.reduced_work < report.unreduced_work);
        assert!(report.structural_error < 1e-2);
        let checked = check_segment(&seg, None).unwrap();
        let full = evaluate_columns(&seg, checked, None, &mut usize::MAX.clone()).unwrap().pop().unwrap();
        for (a, b) in reduced.nodes.iter().zip(&full.nodes) {
            assert!(a.span_error <= 1e-2);
            for i in 0..3 {
                let gap = (a.values[i] - a.values[0]) - (b.values[i] - b.values[0]);
                assert!(gap.abs() <= a.span_error + b.span_error, "row {i}: {gap}");
            }
        }
    }

    /// §5.0 "频繁进入快块导致物理时间损失": the earning state A (1/s)
    /// enters a fast phase F at 100/s, F returns at 10⁴/s, and A and B swap
    /// at 1/s. About 1% of A's time is spent in F earning nothing and not
    /// moving to B. The reduced chain drops that time: its V_A − V_B tends
    /// to 1/2 while the truth tends to 0.990/1.990 ≈ 0.4975. The
    /// quasi-static bound (B) with κ = 0.01 covers the gap; a budget below
    /// the bound refuses the reduction, one above accepts it.
    #[test]
    fn frequent_fast_entries_charge_their_lost_time() {
        let rows = chain(3, &[(0, 1, 100.0), (1, 0, 1e4), (0, 2, 1.0), (2, 0, 1.0)], &[1.0, 0.0, 0.0]);
        let terminal = [0.0, 0.0, 0.0];
        let nodes = [0.0, 10.0];
        // At 0.5 the wider candidate {A, F} (it carries A's whole earning
        // in ŷ, e(0) ≈ 1) is refused and F alone is used.
        let loose = segment(&rows, &terminal, &nodes, 0.5);
        let checked = check_segment(&loose, None).unwrap();
        let (reduced, report) = reduction::try_reduce(&loose, &checked, &mut usize::MAX.clone()).unwrap().unwrap();
        assert_eq!(report.fast_rows, 1);
        let truth = rk4(&rows, &terminal, 10.0, 2_000_000);
        let node = &reduced.nodes[1];
        let lost = (node.values[0] - node.values[2]) - (truth[0] - truth[2]);
        assert!(lost > 0.002, "the reduced chain gives A the time spent in F: {lost}");
        assert!(lost <= report.structural_error && lost <= node.span_error);
        let tight = segment(&rows, &terminal, &nodes, 0.1);
        let checked = check_segment(&tight, None).unwrap();
        assert!(reduction::try_reduce(&tight, &checked, &mut usize::MAX.clone()).unwrap().is_none());
        // The unreduced solve meets the tight budget against the truth.
        let values = evaluate(&tight, &mut usize::MAX.clone()).unwrap();
        within(&values.nodes[1], &truth, 1e-9);
    }

    /// Review B1: on a short segment (Λ ≈ 10⁴/s, s = 10 ms) with fifty
    /// distinct departures, every attempt together spends less than the
    /// unreduced solve's estimate.
    #[test]
    fn reduction_attempts_never_cost_more_than_the_unreduced_solve() {
        let d = 50;
        let edges: Vec<(usize, usize, f64)> = (0..d).map(|i| (i, (i + 1) % d, 1e4 * (1.0 + i as f64 / 100.0))).collect();
        let rows = chain(d, &edges, &vec![0.0; d]);
        let terminal: Vec<f64> = (0..d).map(|i| i as f64).collect();
        let nodes = [0.0, 0.01];
        let seg = segment(&rows, &terminal, &nodes, 1.0);
        let checked = check_segment(&seg, None).unwrap();
        let start = usize::MAX / 2;
        let mut work = start;
        let _ = reduction::try_reduce(&seg, &checked, &mut work).unwrap();
        let largest = 1e4 * (1.0 + (d - 1) as f64 / 100.0);
        let unreduced = minimal_safe_rate(largest).unwrap() * 0.01 * (d as f64 + d as f64 * 3.0);
        assert!(((start - work) as f64) < unreduced, "{} ≥ {unreduced}", start - work);
    }

    /// Review B2: when the work ends inside the reduced solve, its partial
    /// value is kept with its valid total bound (not replaced by an
    /// unreduced solve with nothing left).
    #[test]
    fn a_partial_reduced_solve_is_kept_with_its_bound() {
        let rows = chain(3, &[(0, 1, 1.0), (1, 2, 1e4), (2, 0, 1.0)], &[1.0, 0.0, 0.0]);
        let terminal = [0.0, 0.0, 0.0];
        let nodes = [0.0, 5.0];
        let seg = segment(&rows, &terminal, &nodes, 1e-2);
        let start = usize::MAX / 2;
        let mut unlimited = start;
        let complete = evaluate(&seg, &mut unlimited).unwrap();
        assert!(complete.reduction.is_used());
        let needed = start - unlimited;
        let mut work = needed - 1;
        let partial = evaluate(&seg, &mut work).unwrap();
        assert!(partial.reduction.is_used(), "the reduced partial value was dropped");
        let truth = rk4(&rows, &terminal, 5.0, 2_000_000);
        within(&partial.nodes[1], &truth, 1e-9);
    }

    /// Sparse fill-in: two slow states feed one fast state that leaves to
    /// two others; L_red gets the four cross edges (S₁,S₂ → S₃,S₄) in place
    /// of the two edges into F.
    #[test]
    fn reduction_reports_its_fill_in() {
        let rows = chain(5, &[(0, 2, 1.0), (1, 2, 1.0), (2, 3, 1e4), (2, 4, 1e4), (3, 0, 1.0), (4, 1, 1.0)], &[0.0; 5]);
        let terminal = [0.0, 0.0, 0.0, 1.0, 0.0];
        let seg = segment(&rows, &terminal, &[0.0, 1.0], 1.0);
        let checked = check_segment(&seg, None).unwrap();
        let (_, report) = reduction::try_reduce(&seg, &checked, &mut usize::MAX.clone()).unwrap().unwrap();
        assert_eq!((report.fast_rows, report.slow_rows), (1, 4));
        assert_eq!((report.nonzeros_before, report.nonzeros_after), (6, 6));
    }

    #[test]
    fn sparse_propagation_matches_terminal_log_wealth_branches() {
        use crate::control::interval::Interval;
        use crate::control::reward::log_wealth_transition;

        let start = Interval::point(100.0);
        // The two absorbing branches have the same market/order state
        // but different wealth after applying the booked cash changes.
        let high = log_wealth_transition(start, Interval::point(4.0)).unwrap().1;
        let low = log_wealth_transition(start, Interval::point(-3.0)).unwrap().1;
        let rows = chain(3, &[(0, 1, 2.0), (0, 2, 1.0)], &[0.0; 3]);
        let terminal = [0.0, high.midpoint(), low.midpoint()];
        let nodes = [1.0];
        let input = Segment {
            rows: &rows,
            terminal: &terminal,
            terminal_span_error: high.width().max(low.width()),
            terminal_available: None,
            nodes: &nodes,
            budget: 1e-10,
        };
        let mut work = crate::control::inventory::WorkUnits::new(100_000);
        let values = evaluate(&input, &mut work).unwrap();
        let node = &values.nodes[0];
        assert_eq!(values.available, vec![true; 3]);
        let truth = -(-3.0_f64).exp_m1()
            * (2.0 * 0.04_f64.ln_1p() + (-0.03_f64).ln_1p()) / 3.0;
        let difference = node.values[0] - node.values[1];
        assert!((difference - (truth - 0.04_f64.ln_1p())).abs() <= node.span_error);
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

    /// §5.0 boundary layer: a fast phase whose terminal disagrees with
    /// its exit (G_F = 1, G_B = 0: e(0) = 1) fails the static recovery at a
    /// 0.01 budget. The full generator is solved forward to the arithmetic's
    /// level at 2^j·0.1 ms and hands over at the first time the solved
    /// values leave room (about e^{−8} of the layer at 0.8 ms). The full
    /// part's work is counted once (the reduced report stays below the
    /// unreduced estimate), its carried error is the rounding level, and
    /// the values agree with the unreduced solve within both bounds.
    #[test]
    fn boundary_layer_is_solved_full_and_handed_to_the_reduction() {
        let rows = chain(3, &[(0, 1, 1.0), (1, 2, 1e4), (2, 0, 1.0)], &[1.0, 0.0, 0.0]);
        let terminal = [0.0, 1.0, 0.0];
        let nodes = [0.0, 2.5, 5.0];
        let seg = segment(&rows, &terminal, &nodes, 1e-2);
        let checked = check_segment(&seg, None).unwrap();
        let (reduced, report) = reduction::try_reduce(&seg, &checked, &mut usize::MAX.clone()).unwrap().unwrap();
        assert!(report.handoff_seconds > 0.0 && report.handoff_seconds < 1e-3, "{}", report.handoff_seconds);
        assert!(report.handoff_error > 0.0 && report.handoff_error < 1e-6, "{}", report.handoff_error);
        assert!(report.reduced_work < report.unreduced_work);
        let checked = check_segment(&seg, None).unwrap();
        let full = evaluate_columns(&seg, checked, None, &mut usize::MAX.clone()).unwrap().pop().unwrap();
        assert_eq!(reduced.nodes.len(), nodes.len());
        for (a, b) in reduced.nodes.iter().zip(&full.nodes) {
            assert_eq!(a.seconds, b.seconds);
            assert!(a.span_error <= 1e-2);
            for i in 0..3 {
                let gap = (a.values[i] - a.values[0]) - (b.values[i] - b.values[0]);
                assert!(gap.abs() <= a.span_error + b.span_error, "row {i} at {}: {gap}", a.seconds);
            }
        }
    }

    /// The memo of one row set: a refusal that depends on the rows alone
    /// (here no departure gap) is not attempted again on the next piece,
    /// and the measured unreduced work per second is kept for the next
    /// piece's estimate; the values are the same either way.
    #[test]
    fn the_band_memo_skips_rows_only_refusals_and_measures_the_solve() {
        let rows = chain(3, &[(0, 1, 1.0), (1, 2, 1.0), (2, 0, 1.0)], &[1.0, 0.0, 0.0]);
        let terminal = [0.0; 3];
        let nodes = [0.0, 2.0];
        let seg = segment(&rows, &terminal, &nodes, 1e-9);
        let mut memo = ReductionMemo::default();
        let mut first = usize::MAX / 2;
        let a = evaluate_with(&seg, &mut memo, &mut first).unwrap();
        assert_eq!(memo.refused.values().copied().collect::<Vec<_>>(), vec![ReductionRefusal::NoTimeScaleEvidence]);
        assert!(memo.measured.values().any(|rates| rates.unreduced.is_some_and(|rate| rate > 0.0)));
        let mut second = usize::MAX / 2;
        let b = evaluate_with(&seg, &mut memo, &mut second).unwrap();
        assert!(second > first, "the second piece repeated the attempt");
        assert_eq!(a.nodes[1].values, b.nodes[1].values);
        assert_eq!(b.reduction, ReductionOutcome::Refused(ReductionRefusal::NoTimeScaleEvidence));
    }

    /// Review of #789: a refusal is remembered for one strip length (and
    /// available set) only. A transient state exiting at 2/s into an
    /// absorbing one has no time-scale evidence on a 0.25 s piece (s·q < 1)
    /// but does on an 8 h piece, where the reduction is tried and used.
    #[test]
    fn a_refusal_is_remembered_for_its_strip_length_only() {
        let rows = chain(2, &[(0, 1, 2.0)], &[0.0, 0.0]);
        let terminal = [0.0, 0.0];
        let mut memo = ReductionMemo::default();
        let short = [0.0, 0.25];
        let a = evaluate_with(&segment(&rows, &terminal, &short, 1e-9), &mut memo, &mut usize::MAX.clone()).unwrap();
        assert_eq!(a.reduction, ReductionOutcome::Refused(ReductionRefusal::NoTimeScaleEvidence));
        assert_eq!(memo.refused.len(), 1);
        let long = [0.0, 8.0 * 3600.0];
        let b = evaluate_with(&segment(&rows, &terminal, &long, 1e-9), &mut memo, &mut usize::MAX.clone()).unwrap();
        assert!(b.reduction.is_used(), "the long piece was skipped by the short piece's refusal");
        // Another available set is another key.
        let mask = [true, true];
        let other = Segment { terminal_available: Some(&mask), ..segment(&rows, &terminal, &short, 1e-9) };
        assert_eq!(ReductionMemo::key(&other).0, vec![true, true]);
    }

    /// Review of #789: a refusal settled on one available set is retried
    /// on another. With all three rows, the pair 0 ↔ 1 cannot leave the
    /// candidate set (row 2 is absorbing but unreached): NoTransientBlock,
    /// settled. Without row 2 there is no absorbing state and one rate:
    /// NoTimeScaleEvidence — so the second set was attempted, not served
    /// the first set's refusal.
    #[test]
    fn a_refusal_settled_on_one_available_set_is_retried_on_another() {
        let rows = chain(3, &[(0, 1, 1.0), (1, 0, 1.0)], &[1.0, 0.0, 0.0]);
        let terminal = [0.0; 3];
        let nodes = [0.0, 2.0];
        let mut memo = ReductionMemo::default();
        let all = evaluate_with(&segment(&rows, &terminal, &nodes, 1e-9), &mut memo, &mut usize::MAX.clone()).unwrap();
        assert_eq!(all.reduction, ReductionOutcome::Refused(ReductionRefusal::NoTransientBlock));
        let mask = [true, true, false];
        let narrowed = Segment { terminal_available: Some(&mask), ..segment(&rows, &terminal, &nodes, 1e-9) };
        let part = evaluate_with(&narrowed, &mut memo, &mut usize::MAX.clone()).unwrap();
        assert_eq!(part.reduction, ReductionOutcome::Refused(ReductionRefusal::NoTimeScaleEvidence));
        assert_eq!(memo.refused.len(), 2);
    }

    /// Review of #802 F2: when the memory admission refuses the memo's own
    /// small entry, the values already computed stand; only the record is
    /// skipped. (The admission here refuses requests below 16 bytes: the
    /// memo key of three rows, never the solver's buffers.)
    #[test]
    fn a_refused_memo_record_does_not_fail_the_values() {
        fn small_refused(bytes: usize) -> Result<()> {
            if bytes < 16 { Err("no headroom".into()) } else { Ok(()) }
        }
        let rows = chain(3, &[(0, 1, 1.0), (1, 2, 1.0), (2, 0, 1.0)], &[1.0, 0.0, 0.0]);
        let terminal = [0.0; 3];
        let seg = segment(&rows, &terminal, &[0.0, 2.0], 1e-9);
        let mut memo = ReductionMemo::default();
        let start = std::time::Instant::now();
        let mut work = crate::control::inventory::ResourceLimitedWork::new(usize::MAX, small_refused, start, std::time::Duration::from_secs(3600)).unwrap();
        let values = evaluate_with(&seg, &mut memo, &mut work).unwrap();
        assert_eq!(values.nodes.len(), 2);
        assert!(memo.measured.is_empty() && memo.refused.is_empty());
    }

    /// §5.0 across a Funding settlement: two reduced pieces joined by a
    /// normalized calendar jump (a cash reward per row, the identity law)
    /// carry the first piece's error non-expansively, and agree with the
    /// unreduced pieces within the carried bounds.
    #[test]
    fn reduction_errors_carry_across_a_funding_jump() {
        let rows = chain(3, &[(0, 1, 1.0), (1, 2, 1e4), (2, 0, 1.0)], &[1.0, 0.0, 0.0]);
        let nodes = [0.0, 3.0];
        let piece = |terminal: &[f64], error: f64, reduce: bool| -> CenteredValues {
            let seg = Segment { rows: &rows, terminal, terminal_span_error: error, terminal_available: None, nodes: &nodes, budget: 1e-2 };
            let checked = check_segment(&seg, None).unwrap();
            if reduce {
                let (values, _) = reduction::try_reduce(&seg, &checked, &mut usize::MAX.clone()).unwrap().unwrap();
                values
            } else {
                evaluate_columns(&seg, checked, None, &mut usize::MAX.clone()).unwrap().pop().unwrap()
            }
        };
        // The fast state settles with the state it exits to (same position).
        let cash = [Interval::point(0.2), Interval::point(-0.1), Interval::point(-0.1)];
        let identity = [vec![(0, 1.0)], vec![(1, 1.0)], vec![(2, 1.0)]];
        let jump = CalendarJump { reward: &cash, successors: &identity };
        let mut last = Vec::new();
        for reduce in [true, false] {
            let after = piece(&[0.0, 0.0, 0.0], 0.0, reduce);
            let jumped = calendar_jump(&after, 1, &jump).unwrap();
            let before = piece(&jumped.values, jumped.span_error, reduce);
            assert!(before.nodes[1].span_error >= jumped.span_error);
            last.push(before.nodes[1].clone());
        }
        let (a, b) = (&last[0], &last[1]);
        for i in 0..3 {
            let gap = (a.values[i] - a.values[0]) - (b.values[i] - b.values[0]);
            assert!(gap.abs() <= a.span_error + b.span_error, "row {i}: {gap}");
        }
    }

    /// §5.0 BBO risk inside the fast block: the fast state pays a running
    /// risk −2/s while it lasts (≈ 10⁻⁴ s per visit); the reduction keeps it
    /// in ŷ (b_red = b_S + L_SF ŷ) and agrees with the unreduced solve.
    #[test]
    fn running_risk_inside_the_fast_block_is_kept() {
        let rows = chain(3, &[(0, 1, 1.0), (1, 2, 1e4), (2, 0, 1.0)], &[1.0, -2.0, 0.0]);
        let terminal = [0.0, 0.0, 0.0];
        let seg = segment(&rows, &terminal, &[0.0, 5.0], 1e-2);
        let checked = check_segment(&seg, None).unwrap();
        let (reduced, _) = reduction::try_reduce(&seg, &checked, &mut usize::MAX.clone()).unwrap().unwrap();
        let truth = rk4(&rows, &terminal, 5.0, 2_000_000);
        within(&reduced.nodes[1], &truth, 1e-9);
    }

    /// §5.0 hidden observation: a hidden command phase (fast, no reward)
    /// ends in one of two observable states (0.3 / 0.7). The Trader acts on
    /// the observable states only; the recovered hidden value is their
    /// exit-law mixture X̂Ṽ_S, within the bound of the truth.
    #[test]
    fn hidden_phase_is_recovered_by_its_exit_law() {
        let rows = chain(4, &[(0, 1, 1.0), (1, 2, 3e3), (1, 3, 7e3), (2, 0, 2.0), (3, 0, 0.5)], &[0.0, 0.0, 1.0, -0.5]);
        let terminal = [0.0, 0.0, 0.0, 0.0];
        let seg = segment(&rows, &terminal, &[0.0, 4.0], 1e-2);
        let checked = check_segment(&seg, None).unwrap();
        let (reduced, report) = reduction::try_reduce(&seg, &checked, &mut usize::MAX.clone()).unwrap().unwrap();
        assert_eq!(report.fast_rows, 1);
        let node = &reduced.nodes[1];
        let mixture = 0.3 * node.values[2] + 0.7 * node.values[3];
        assert!((node.values[1] - mixture).abs() <= 1e-12 * (1.0 + mixture.abs()));
        within(node, &rk4(&rows, &terminal, 4.0, 2_000_000), 1e-9);
    }

    /// Review of #787 B2: when no handoff time leaves room (the structural
    /// bound (B) stays above a 10⁻⁴ budget at every candidate: 9.8·10⁻⁴ at
    /// 0.1 s, still 2.2·10⁻⁴ at 3.3 s), the full
    /// solve begun near the boundary is carried to the end and returned as
    /// the unreduced solve: no second solve, its values those of the
    /// unreduced solve within both errors.
    #[test]
    fn a_failed_handoff_returns_its_full_solve_as_the_unreduced_one() {
        let rows = chain(3, &[(0, 1, 1.0), (1, 2, 1e4), (2, 0, 1.0)], &[1.0, 0.0, 0.0]);
        let terminal = [0.0, 1.0, 0.0];
        let nodes = [0.0, 2.5, 5.0];
        let seg = segment(&rows, &terminal, &nodes, 1e-4);
        let start = usize::MAX / 2;
        let mut work = start;
        let values = evaluate(&seg, &mut work).unwrap();
        let used = start - work;
        assert_eq!(values.reduction, ReductionOutcome::Refused(ReductionRefusal::BoundOverBudget));
        let checked = check_segment(&seg, None).unwrap();
        let mut alone = start;
        let full = evaluate_columns(&seg, checked, None, &mut alone).unwrap().pop().unwrap();
        let unreduced_alone = start - alone;
        assert!((used as f64) < 1.5 * unreduced_alone as f64, "{used} vs {unreduced_alone}");
        assert_eq!(values.nodes.len(), nodes.len());
        for (a, b) in values.nodes.iter().zip(&full.nodes) {
            assert_eq!(a.seconds, b.seconds);
            for i in 0..3 {
                let gap = (a.values[i] - a.values[0]) - (b.values[i] - b.values[0]);
                assert!(gap.abs() <= a.span_error + b.span_error);
            }
        }
    }

    /// A closed class inside the fast candidate set (two fast states that
    /// only swap) makes A singular: they stay slow, nothing is eliminated.
    #[test]
    fn a_closed_fast_class_is_not_eliminated() {
        let rows = chain(3, &[(0, 1, 1e4), (1, 0, 1e4), (2, 0, 1.0)], &[0.0, 1.0, 0.0]);
        let seg = segment(&rows, &[0.0; 3], &[0.0, 1.0], 1e-3);
        let checked = check_segment(&seg, None).unwrap();
        assert!(reduction::try_reduce(&seg, &checked, &mut usize::MAX.clone()).unwrap().is_none());
    }
}
