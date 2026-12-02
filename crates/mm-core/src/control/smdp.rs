//! Average-reward semi-Markov inventory value (#407 D, #485).
//!
//! Each inventory state i on the lattice carries the point review law of
//! one action: the expected review reward `R_i`, the expected review
//! duration `τ_i > 0` and the successor distribution `P_i·` (sparse,
//! normalized). For a fixed policy the relative value `b` and the gain
//! `g` (reward per second) solve
//!
//! ```text
//!     (P − I) b = g τ − R,      b_anchor = 0.
//! ```
//!
//! With K = I − P, anchor j and the remaining states I:
//! K_II u = R_I, K_II v = τ_I, g = (R_j + P_jI u) / (τ_j + P_jI v),
//! b_I = u − g v. K_II is banded (inventory moves by bounded fills) and a
//! nonsingular M-matrix when the anchor is reachable from every state, so
//! LU without pivoting is stable; a nonpositive pivot means the anchor is
//! not reachable and the policy has no single recurrent class through it.
//!
//! Policy improvement (Howard) compares R_a + P_a b − g τ_a across the
//! legal actions of each state, keeping the incumbent on ties, and stops
//! when no state strictly improves. Live candidates are scored with the
//! same expression relative to the state's reference action.
use crate::Result;

/// The point review law of one action at one inventory state.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewLaw {
    /// Expected reward over the review (money, constraints-weighted).
    pub reward: f64,
    /// Expected review duration, seconds; strictly positive.
    pub seconds: f64,
    /// (successor state index, probability); probabilities sum to one.
    pub successors: Vec<(usize, f64)>,
    /// Reward change per lot of origin inventory that the holding rate does
    /// not carry: the scored path-risk cross term −λ 2u²E[∫Y_(s−) d[M]_s]
    /// of the review's net fill Y (#576). Zero for an action without fills.
    pub reward_per_lot: f64,
}

impl ReviewLaw {
    pub fn validate(&self, states: usize) -> Result<()> {
        if !self.reward.is_finite() || !self.reward_per_lot.is_finite() || !(self.seconds.is_finite() && self.seconds > 0.0) {
            return Err("SMDP review law needs a finite reward and a positive duration".into());
        }
        let mut total = 0.0;
        for &(target, probability) in &self.successors {
            if target >= states || !(0.0..=1.0).contains(&probability) {
                return Err("SMDP successor outside the lattice or probability outside [0, 1]".into());
            }
            total += probability;
        }
        // Probabilities are sums of rounded binary64 terms.
        if (total - 1.0).abs() > 1e-9 * (self.successors.len().max(1) as f64) {
            return Err(format!("SMDP successor law is not normalized: total {total}"));
        }
        Ok(())
    }

    /// P b for this action.
    pub fn expected_successor(&self, bias: &[f64]) -> f64 {
        self.successors.iter().map(|&(target, probability)| probability * bias[target]).sum()
    }

    /// R + P b − g τ: the action's value at a state, up to the state's own
    /// bias, which is common to every action there.
    pub fn score(&self, solution: &Solution) -> f64 {
        self.reward + self.expected_successor(&solution.bias) - solution.gain * self.seconds
    }
}

/// Gain and relative value of a fixed policy.
#[derive(Debug, Clone, PartialEq)]
pub struct Solution {
    /// Long-run reward per second.
    pub gain: f64,
    /// Relative value of each state, zero at the anchor.
    pub bias: Vec<f64>,
    /// Largest |R + P b − b − g τ| over the states.
    pub residual: f64,
    /// Expected seconds to first reach the anchor from each state (zero at
    /// the anchor).
    pub return_seconds: Vec<f64>,
}

/// Dense band storage of an n×n matrix with `lower` subdiagonals and
/// `upper` superdiagonals; row-major, `lower + upper + 1` per row.
struct Band {
    n: usize,
    lower: usize,
    upper: usize,
    data: Vec<f64>,
}

impl Band {
    fn new(n: usize, lower: usize, upper: usize) -> Result<Self> {
        let width = lower + upper + 1;
        let size = n.checked_mul(width).ok_or("SMDP band size overflow")?;
        let mut data = Vec::new();
        data.try_reserve_exact(size).map_err(|error| format!("SMDP band allocation failed: {error}"))?;
        data.resize(size, 0.0);
        Ok(Self { n, lower, upper, data })
    }

    fn index(&self, row: usize, column: usize) -> Option<usize> {
        let offset = column as isize - row as isize + self.lower as isize;
        (offset >= 0 && (offset as usize) <= self.lower + self.upper && column < self.n)
            .then(|| row * (self.lower + self.upper + 1) + offset as usize)
    }

    fn add(&mut self, row: usize, column: usize, value: f64) -> Result<()> {
        let index = self.index(row, column).ok_or("SMDP entry outside the band")?;
        self.data[index] += value;
        Ok(())
    }

    fn get(&self, row: usize, column: usize) -> f64 {
        self.index(row, column).map_or(0.0, |index| self.data[index])
    }

    fn set(&mut self, row: usize, column: usize, value: f64) {
        if let Some(index) = self.index(row, column) {
            self.data[index] = value;
        }
    }

    /// In-place LU without pivoting (Doolittle); L below, U on and above.
    fn factor(&mut self) -> Result<()> {
        for k in 0..self.n {
            let pivot = self.get(k, k);
            if !(pivot.is_finite() && pivot > 0.0) {
                return Err("Unknown: SMDP anchor is not reachable from every inventory state".into());
            }
            let last_row = (k + self.lower).min(self.n - 1);
            let last_column = (k + self.upper).min(self.n - 1);
            for row in k + 1..=last_row {
                let factor = self.get(row, k) / pivot;
                if factor == 0.0 {
                    continue;
                }
                self.set(row, k, factor);
                for column in k + 1..=last_column {
                    let value = self.get(row, column) - factor * self.get(k, column);
                    self.set(row, column, value);
                }
            }
        }
        Ok(())
    }

    fn solve(&self, rhs: &mut [f64]) {
        for row in 0..self.n {
            let first = row.saturating_sub(self.lower);
            let sum: f64 = (first..row).map(|column| self.get(row, column) * rhs[column]).sum();
            rhs[row] -= sum;
        }
        for row in (0..self.n).rev() {
            let last = (row + self.upper).min(self.n - 1);
            let sum: f64 = (row + 1..=last).map(|column| self.get(row, column) * rhs[column]).sum();
            rhs[row] = (rhs[row] - sum) / self.get(row, row);
        }
    }
}

/// Evaluate a fixed policy: `laws[i]` is the action of state i.
pub fn evaluate(laws: &[&ReviewLaw], anchor: usize) -> Result<Solution> {
    let n = laws.len();
    if anchor >= n {
        return Err("SMDP anchor outside the lattice".into());
    }
    let (mut lower, mut upper) = (0usize, 0usize);
    for (state, law) in laws.iter().enumerate() {
        law.validate(n)?;
        for &(target, _) in &law.successors {
            lower = lower.max(state.saturating_sub(target));
            upper = upper.max(target.saturating_sub(state));
        }
    }
    let reduced = |state: usize| if state < anchor { state } else { state - 1 };
    let mut u: Vec<f64> = Vec::with_capacity(n);
    let mut v: Vec<f64> = Vec::with_capacity(n);
    if n > 1 {
        // Removing the anchor row and column keeps the band width.
        let mut matrix = Band::new(n - 1, lower, upper)?;
        for (state, law) in laws.iter().enumerate() {
            if state == anchor {
                continue;
            }
            let row = reduced(state);
            matrix.add(row, row, 1.0)?;
            for &(target, probability) in &law.successors {
                if target != anchor {
                    matrix.add(row, reduced(target), -probability)?;
                }
            }
            u.push(law.reward);
            v.push(law.seconds);
        }
        matrix.factor()?;
        matrix.solve(&mut u);
        matrix.solve(&mut v);
    }
    let anchor_law = laws[anchor];
    let (mut numerator, mut denominator) = (anchor_law.reward, anchor_law.seconds);
    for &(target, probability) in &anchor_law.successors {
        if target != anchor {
            numerator += probability * u[reduced(target)];
            denominator += probability * v[reduced(target)];
        }
    }
    if !(denominator.is_finite() && denominator > 0.0) {
        return Err("Unknown: SMDP mean return time to the anchor is not positive".into());
    }
    let gain = numerator / denominator;
    let mut bias = vec![0.0; n];
    let mut return_seconds = vec![0.0; n];
    for state in 0..n {
        if state != anchor {
            bias[state] = u[reduced(state)] - gain * v[reduced(state)];
            return_seconds[state] = v[reduced(state)];
        }
    }
    let residual = laws.iter().enumerate().map(|(state, law)| {
        (law.reward + law.expected_successor(&bias) - bias[state] - gain * law.seconds).abs()
    }).fold(0.0, f64::max);
    if !(gain.is_finite() && residual.is_finite() && bias.iter().chain(&return_seconds).all(|value| value.is_finite())) {
        return Err("Unknown: SMDP solution is not finite".into());
    }
    Ok(Solution { gain, bias, residual, return_seconds })
}

/// Howard policy iteration. `actions[i]` lists the legal actions of state
/// i; `policy[i]` indexes the starting action. Returns the improved policy
/// and its solution. Stops when no state strictly improves by more than
/// the evaluation's own residual, or when `maximum_rounds` is spent (the
/// last evaluated policy is returned either way).
pub fn improve(
    actions: &[Vec<ReviewLaw>], mut policy: Vec<usize>, anchor: usize, maximum_rounds: usize,
) -> Result<(Vec<usize>, Solution)> {
    if actions.len() != policy.len() || actions.iter().zip(&policy).any(|(list, &chosen)| chosen >= list.len()) {
        return Err("SMDP policy does not index the legal actions".into());
    }
    let mut solution = evaluate(&policy.iter().zip(actions).map(|(&chosen, list)| &list[chosen]).collect::<Vec<_>>(), anchor)?;
    for _ in 0..maximum_rounds {
        let tolerance = solution.residual;
        let previous = policy.clone();
        let mut changed = false;
        for (state, list) in actions.iter().enumerate() {
            let incumbent = list[policy[state]].score(&solution);
            let (best, value) = list.iter().enumerate()
                .map(|(index, law)| (index, law.score(&solution)))
                .fold((policy[state], incumbent), |best, next| if next.1 > best.1 { next } else { best });
            if best != policy[state] && value > incumbent + tolerance {
                policy[state] = best;
                changed = true;
            }
        }
        if !changed {
            break;
        }
        let candidate = evaluate(&policy.iter().zip(actions).map(|(&chosen, list)| &list[chosen]).collect::<Vec<_>>(), anchor);
        match candidate {
            Ok(next) => solution = next,
            // An improving step that loses the anchor's recurrence is not
            // a comparable average-reward policy; keep the last one.
            Err(_) => {
                policy = previous;
                break;
            }
        }
    }
    Ok((policy, solution))
}
