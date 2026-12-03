//! Average-reward semi-Markov inventory value (#407 K5, final design §9).
//!
//! A state is an inventory with no working order and no pending command.
//! Each state carries the law of one action from that state back to such a
//! state: the expected reward `R_i`, the expected duration `τ_i > 0` and the
//! successor distribution `P_i·` (sparse, normalized), all from the same
//! kernel. For a fixed policy the gain `g` (reward per second) and the
//! relative value `b` solve
//!
//! ```text
//!     P g = g,      (I − P) b = R − g∘τ.
//! ```
//!
//! No transition is added to make the policy a single chain. The closed
//! recurrent classes of the policy are found on its positive-mass graph.
//! In a closed class C with anchor j ∈ C (b_j = 0), I = C∖{j}, K = I − P_II:
//! K u = R_I, K v = τ_I, g_C = (R_j + P_jI u)/(τ_j + P_jI v), b_I = u − g_C v.
//! A transient state takes the gain and bias that its absorption carries:
//! (I − P_TT) g_T = P_TR g_R and (I − P_TT) b_T = R_T − g_T∘τ_T + P_TR b_R.
//! The reduced matrices keep the band of the lattice (removing rows and
//! columns never widens it) and are nonsingular M-matrices, so LU without
//! pivoting is stable; a nonpositive pivot is reported, never repaired.
//! The bias of each closed class is fixed by its own anchor; the offsets
//! between classes are not identified by the average-reward equations and
//! are used only where the gains tie.
//!
//! Policy improvement (Howard, multichain) compares, for the legal actions
//! of a state, first the expected successor gain P_a g and, where that ties
//! within the evaluation's own gain residual, R_a + P_a b − g_i τ_a. These
//! are totals of one action; they are never divided by the action's own
//! duration.
use crate::Result;

/// The point law of one action from a no-order inventory state back to a
/// no-order inventory state.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewLaw {
    /// Expected reward over the review (money, constraints-weighted).
    pub reward: f64,
    /// Expected review duration, seconds; strictly positive.
    pub seconds: f64,
    /// (successor state index, probability); probabilities sum to one.
    pub successors: Vec<(usize, f64)>,
}

impl ReviewLaw {
    pub fn validate(&self, states: usize) -> Result<()> {
        if !self.reward.is_finite() || !(self.seconds.is_finite() && self.seconds > 0.0) {
            return Err("SMDP review law needs a finite reward and a positive duration".into());
        }
        // The one branch mass rule (`reward::branch_mass_tolerance`): a law
        // of n binary64 masses sums to one within it, and no single mass of
        // such a law can stand further than the whole sum above one.
        if self.successors.is_empty() {
            return Err("SMDP review law has no successor".into());
        }
        let tolerance = super::reward::branch_mass_tolerance(self.successors.len());
        let mut total = 0.0;
        for &(target, probability) in &self.successors {
            if target >= states || !(probability >= 0.0 && probability <= 1.0 + tolerance) {
                return Err("SMDP successor outside the lattice or probability outside [0, 1]".into());
            }
            total += probability;
        }
        if !((total - 1.0).abs() <= tolerance) {
            return Err(format!("SMDP successor law is not normalized: total {total}"));
        }
        Ok(())
    }

    /// P b for this action.
    pub fn expected_successor(&self, bias: &[f64]) -> f64 {
        self.successors.iter().map(|&(target, probability)| probability * bias[target]).sum()
    }

    /// Σ_j P_j g_j: the gain the action's successors carry.
    pub fn expected_gain(&self, solution: &Solution) -> f64 {
        self.expected_successor(&solution.gain)
    }

    /// R + P b − g_i τ at origin state i: the action's total value there, up
    /// to the state's own bias, which is common to every action at i.
    pub fn score(&self, origin: usize, solution: &Solution) -> f64 {
        self.reward + self.expected_successor(&solution.bias) - solution.gain[origin] * self.seconds
    }
}

/// Gain and relative value of a fixed policy.
#[derive(Debug, Clone, PartialEq)]
pub struct Solution {
    /// Long-run reward per second from each state; constant on a closed class.
    pub gain: Vec<f64>,
    /// Relative value of each state, zero at the anchor of each closed class.
    pub bias: Vec<f64>,
    /// Largest |R + P b − b − g τ| over the states.
    pub residual: f64,
    /// Largest |P g − g| over the states.
    pub gain_residual: f64,
    /// Estimate of the largest error of `bias` from the solve itself: the
    /// correction one step of iterative refinement makes, the solution of
    /// (I − P) d = residual with d = 0 at each class anchor. A residual
    /// alone does not bound the error of an ill-conditioned system.
    pub forward_error: f64,
    /// The closed recurrent class of each state; None for a transient state.
    pub class: Vec<Option<usize>>,
    /// The anchor state of each closed class.
    pub anchors: Vec<usize>,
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
                return Err("Unknown: reduced SMDP system is singular (a nonpositive pivot)".into());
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

    /// Solve Aᵀ y = c with the same factors: Uᵀ z = c forward, Lᵀ y = z back.
    fn solve_transposed(&self, rhs: &mut [f64]) {
        for row in 0..self.n {
            let first = row.saturating_sub(self.upper);
            let sum: f64 = (first..row).map(|column| self.get(column, row) * rhs[column]).sum();
            rhs[row] = (rhs[row] - sum) / self.get(row, row);
        }
        for row in (0..self.n).rev() {
            let last = (row + self.lower).min(self.n - 1);
            let sum: f64 = (row + 1..=last).map(|below| self.get(below, row) * rhs[below]).sum();
            rhs[row] -= sum;
        }
    }
}

/// The closed recurrent classes of a policy's positive-mass graph: the
/// class of each state (None when transient) and the number of classes.
/// State i is recurrent exactly when every state it reaches reaches it back.
fn closed_classes(laws: &[&ReviewLaw]) -> (Vec<Option<usize>>, usize) {
    let n = laws.len();
    let mut reach = vec![false; n * n];
    let mut stack = Vec::new();
    for origin in 0..n {
        reach[origin * n + origin] = true;
        stack.push(origin);
        while let Some(state) = stack.pop() {
            for &(target, probability) in &laws[state].successors {
                if probability > 0.0 && !reach[origin * n + target] {
                    reach[origin * n + target] = true;
                    stack.push(target);
                }
            }
        }
    }
    let recurrent = |state: usize| (0..n).all(|other| !reach[state * n + other] || reach[other * n + state]);
    let mut class = vec![None; n];
    let mut classes = 0;
    for state in 0..n {
        if class[state].is_some() || !recurrent(state) {
            continue;
        }
        // A closed class is the reach set of any of its states.
        for other in state..n {
            if reach[state * n + other] {
                class[other] = Some(classes);
            }
        }
        classes += 1;
    }
    (class, classes)
}

/// Solve (I − P_SS) x = rhs on the subset `members` (increasing states),
/// for each right-hand side, in place. `rhs[k]` is indexed like `members`.
fn solve_subset(laws: &[&ReviewLaw], members: &[usize], rhs: &mut [Vec<f64>]) -> Result<()> {
    solve_subset_with(laws, members, rhs, false)
}

/// `solve_subset`, or with `transposed` the row-vector system x (I − P_SS) = rhs.
fn solve_subset_with(laws: &[&ReviewLaw], members: &[usize], rhs: &mut [Vec<f64>], transposed: bool) -> Result<()> {
    if members.is_empty() {
        return Ok(());
    }
    let mut local = vec![usize::MAX; laws.len()];
    for (index, &state) in members.iter().enumerate() {
        local[state] = index;
    }
    let (mut lower, mut upper) = (0usize, 0usize);
    for (row, &state) in members.iter().enumerate() {
        for &(target, _) in &laws[state].successors {
            let column = local[target];
            if column != usize::MAX {
                lower = lower.max(row.saturating_sub(column));
                upper = upper.max(column.saturating_sub(row));
            }
        }
    }
    let mut matrix = Band::new(members.len(), lower, upper)?;
    for (row, &state) in members.iter().enumerate() {
        matrix.add(row, row, 1.0)?;
        for &(target, probability) in &laws[state].successors {
            if local[target] != usize::MAX {
                matrix.add(row, local[target], -probability)?;
            }
        }
    }
    matrix.factor()?;
    for values in rhs {
        if transposed {
            matrix.solve_transposed(values);
        } else {
            matrix.solve(values);
        }
    }
    Ok(())
}

/// The stationary law of the embedded chain on each closed class: the
/// share of the class's actions that start at each state (π P = π, summing
/// to one on the class); zero on a transient state. With anchor j and
/// I = C∖{j}, ν (I − P_II) = P_jI is the expected visits to I between two
/// visits to j, and π ∝ (1 at j, ν).
pub fn stationary(laws: &[&ReviewLaw], solution: &Solution) -> Result<Vec<f64>> {
    let n = laws.len();
    if solution.class.len() != n {
        return Err("SMDP solution does not match the policy".into());
    }
    let mut weights = vec![0.0; n];
    for (index, &anchor) in solution.anchors.iter().enumerate() {
        let inner: Vec<usize> = (0..n).filter(|&state| solution.class[state] == Some(index) && state != anchor).collect();
        let mut position = vec![usize::MAX; n];
        for (at, &state) in inner.iter().enumerate() {
            position[state] = at;
        }
        let mut visits = vec![vec![0.0; inner.len()]];
        for &(target, probability) in &laws[anchor].successors {
            if target != anchor {
                visits[0][position[target]] += probability;
            }
        }
        solve_subset_with(laws, &inner, &mut visits, true)?;
        let total = 1.0 + visits[0].iter().sum::<f64>();
        if !(total.is_finite() && total > 0.0) || visits[0].iter().any(|visits| !(*visits >= 0.0)) {
            return Err("Unknown: SMDP stationary law is not finite and nonnegative".into());
        }
        weights[anchor] = 1.0 / total;
        for (at, &state) in inner.iter().enumerate() {
            weights[state] = visits[0][at] / total;
        }
    }
    Ok(weights)
}

/// Evaluate a fixed policy: `laws[i]` is the action of state i. The anchor
/// of each closed class is its state nearest to `preferred`.
pub fn evaluate(laws: &[&ReviewLaw], preferred: usize) -> Result<Solution> {
    let n = laws.len();
    if preferred >= n {
        return Err("SMDP anchor outside the lattice".into());
    }
    for law in laws {
        law.validate(n)?;
    }
    let (class, classes) = closed_classes(laws);
    let mut gain = vec![0.0; n];
    let mut bias = vec![0.0; n];
    let mut anchors = Vec::with_capacity(classes);
    for index in 0..classes {
        let members: Vec<usize> = (0..n).filter(|&state| class[state] == Some(index)).collect();
        let anchor = *members.iter().min_by_key(|&&state| state.abs_diff(preferred))
            .ok_or("SMDP closed class is empty")?;
        anchors.push(anchor);
        let inner: Vec<usize> = members.iter().copied().filter(|&state| state != anchor).collect();
        let mut rhs = vec![
            inner.iter().map(|&state| laws[state].reward).collect::<Vec<f64>>(),
            inner.iter().map(|&state| laws[state].seconds).collect::<Vec<f64>>(),
        ];
        solve_subset(laws, &inner, &mut rhs)?;
        let mut position = vec![usize::MAX; n];
        for (at, &state) in inner.iter().enumerate() {
            position[state] = at;
        }
        let law = laws[anchor];
        let (mut numerator, mut denominator) = (law.reward, law.seconds);
        for &(target, probability) in &law.successors {
            if target != anchor {
                numerator += probability * rhs[0][position[target]];
                denominator += probability * rhs[1][position[target]];
            }
        }
        if !(denominator.is_finite() && denominator > 0.0) {
            return Err("Unknown: SMDP mean return time to a class anchor is not positive".into());
        }
        let class_gain = numerator / denominator;
        gain[anchor] = class_gain;
        for (at, &state) in inner.iter().enumerate() {
            gain[state] = class_gain;
            bias[state] = rhs[0][at] - class_gain * rhs[1][at];
        }
    }
    // Transient states: the gain, then the bias, their absorption carries.
    let transient: Vec<usize> = (0..n).filter(|&state| class[state].is_none()).collect();
    let absorbed = |values: &[f64], state: usize| -> f64 {
        laws[state].successors.iter().filter(|(target, _)| class[*target].is_some())
            .map(|&(target, probability)| probability * values[target]).sum()
    };
    let mut rhs = vec![transient.iter().map(|&state| absorbed(&gain, state)).collect::<Vec<f64>>()];
    solve_subset(laws, &transient, &mut rhs)?;
    for (at, &state) in transient.iter().enumerate() {
        gain[state] = rhs[0][at];
    }
    let mut rhs = vec![transient.iter()
        .map(|&state| laws[state].reward - gain[state] * laws[state].seconds + absorbed(&bias, state)).collect::<Vec<f64>>()];
    solve_subset(laws, &transient, &mut rhs)?;
    for (at, &state) in transient.iter().enumerate() {
        bias[state] = rhs[0][at];
    }
    let residual = laws.iter().enumerate().map(|(state, law)| {
        (law.reward + law.expected_successor(&bias) - bias[state] - gain[state] * law.seconds).abs()
    }).fold(0.0, f64::max);
    let gain_residual = laws.iter().enumerate()
        .map(|(state, law)| (law.expected_successor(&gain) - gain[state]).abs()).fold(0.0, f64::max);
    // One refinement step on every non-anchor state: its size estimates the
    // forward error of the bias (the anchors hold the correction at zero).
    let inner: Vec<usize> = (0..n).filter(|state| !anchors.contains(state)).collect();
    let mut correction = vec![inner.iter().map(|&state| {
        let law = laws[state];
        law.reward + law.expected_successor(&bias) - bias[state] - gain[state] * law.seconds
    }).collect::<Vec<f64>>()];
    solve_subset(laws, &inner, &mut correction)?;
    let forward_error = correction[0].iter().fold(0.0_f64, |largest, value| largest.max(value.abs()));
    if !(residual.is_finite() && gain_residual.is_finite() && forward_error.is_finite()
        && gain.iter().chain(&bias).all(|value| value.is_finite()))
    {
        return Err("Unknown: SMDP solution is not finite".into());
    }
    Ok(Solution { gain, bias, residual, gain_residual, forward_error, class, anchors })
}

/// The harmonic extension of one constant per closed class: that constant
/// on the class, and on each transient state the absorption mean
/// (I − P_TT) z_T = P_TR z_R. It is the limit of Pⁿ applied to any vector
/// that is constant on every closed class.
pub fn harmonic(laws: &[&ReviewLaw], solution: &Solution, constants: &[f64]) -> Result<Vec<f64>> {
    if constants.len() != solution.anchors.len() || solution.class.len() != laws.len() {
        return Err("SMDP class constants do not match the policy's closed classes".into());
    }
    let mut values: Vec<f64> = solution.class.iter().map(|class| class.map_or(0.0, |index| constants[index])).collect();
    let transient: Vec<usize> = (0..laws.len()).filter(|&state| solution.class[state].is_none()).collect();
    let mut rhs = vec![transient.iter().map(|&state| laws[state].successors.iter()
        .filter(|(target, _)| solution.class[*target].is_some())
        .map(|&(target, probability)| probability * values[target]).sum()).collect::<Vec<f64>>()];
    solve_subset(laws, &transient, &mut rhs)?;
    for (at, &state) in transient.iter().enumerate() {
        values[state] = rhs[0][at];
    }
    Ok(values)
}
