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
//!
//! Resources (final design §9, §17 求解精度与资源). Every buffer is admitted
//! by the solver's budget before it is allocated, and every elimination,
//! substitution and residual pass is charged to it, so the solver's own
//! deadline and memory admission stop a solve inside these routines. The
//! closed classes are the sink strongly connected components of the
//! positive-mass graph (Tarjan, iterative: O(n + E) time and O(n) memory).
//! Each reduced matrix of a policy (the interior of every closed class, the
//! transient states) is factored once per evaluation; the gain, the bias,
//! the refinement step, the condition estimate, the stationary law and
//! every absorption mean (`harmonic`) reuse those factors.
//!
//! Conditioning. For each factored matrix A the 1-norm condition number
//! κ₁ = ‖A‖₁ ‖A⁻¹‖₁ is estimated (Hager's estimator, refined by Higham:
//! iterate until the estimate stops increasing). A computed solution of
//! A x = c in binary64 has a relative forward error of order κ₁ u
//! (u = 2⁻⁵³, the unit roundoff): with κ₁ u ≥ 1 not one digit of the bias is
//! determined by the data, and the evaluation is refused as ill-conditioned
//! rather than published. Below that, κ₁ u ‖b‖∞ enters the forward error
//! bound beside the refinement step's correction.
use super::inventory::{SolverWork, reserve_solver_buffers, reserve_solver_items};
use crate::Result;

/// Why a policy has no evaluation, by kind (`SolveStop` reads it).
#[derive(Debug, Clone, PartialEq)]
pub enum SmdpFailure {
    /// κ₁ u ≥ 1 for a reduced matrix: no digit of the solution is
    /// determined by the data.
    IllConditioned { condition: f64 },
    /// The solver's time, work or memory budget stopped the evaluation.
    Resources(String),
    /// Anything else: a singular or non-finite system, an invalid law.
    Invalid(String),
}

impl From<String> for SmdpFailure {
    fn from(reason: String) -> Self {
        if super::inventory::solver_resource_exhausted(&reason) {
            Self::Resources(reason)
        } else {
            Self::Invalid(reason)
        }
    }
}

impl From<SmdpFailure> for String {
    fn from(failure: SmdpFailure) -> Self {
        failure.to_string()
    }
}

impl std::fmt::Display for SmdpFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IllConditioned { condition } => write!(formatter,
                "Unknown: reduced SMDP system is ill-conditioned (κ₁ ≈ {condition:.3e}: κ₁·u ≥ 1, no digit of the solution is determined)"),
            Self::Resources(reason) | Self::Invalid(reason) => formatter.write_str(reason),
        }
    }
}

/// The point law of one action from a no-order inventory state back to a
/// no-order inventory state.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewLaw {
    /// Expected reward over the review (money, constraints-weighted).
    pub reward: f64,
    /// Expected review duration, seconds; strictly positive.
    pub seconds: f64,
    /// (successor state index, probability); probabilities sum to one.
    pub successors: Vec<(usize, f64)>,
    /// Per successor (same order), its conditional duration moment
    /// M_ij = E_i[τ 1{J = j}] (R3 §9): nonnegative, summing to `seconds`.
    /// The multichain bias solves (I − P) b = r − M g; only where every
    /// successor carries the same gain is M g = g_i E_i[τ].
    pub successor_seconds: Vec<f64>,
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
        if self.successor_seconds.len() != self.successors.len()
            || self.successor_seconds.iter().any(|moment| !(moment.is_finite() && *moment >= 0.0))
        {
            return Err("SMDP successor duration moments must be one finite nonnegative moment per successor".into());
        }
        let moments: f64 = self.successor_seconds.iter().sum();
        if !((moments - self.seconds).abs() <= tolerance * self.seconds) {
            return Err(format!("SMDP successor duration moments sum to {moments}, not the duration {}", self.seconds));
        }
        Ok(())
    }

    /// Σ_j M_ij g_j: the gain accrued over the action at its successors'
    /// gains, each over its own conditional duration (R3 §9).
    pub fn moment_gain(&self, gain: &[f64]) -> f64 {
        self.successors.iter().zip(&self.successor_seconds).map(|(&(target, _), &moment)| moment * gain[target]).sum()
    }

    /// P b for this action.
    pub fn expected_successor(&self, bias: &[f64]) -> f64 {
        self.successors.iter().map(|&(target, probability)| probability * bias[target]).sum()
    }

    /// Σ_j P_j g_j: the gain the action's successors carry.
    pub fn expected_gain(&self, solution: &Solution) -> f64 {
        self.expected_successor(&solution.gain)
    }

    /// r + P b − M g at the action's origin: its total value there, up to
    /// the state's own bias, which is common to every action at it (R3 §9:
    /// within a gain layer the multichain improvement compares
    /// r_a + P_a b − M_a g − b_i; in one class M g = g τ).
    pub fn score(&self, _origin: usize, solution: &Solution) -> f64 {
        self.reward + self.expected_successor(&solution.bias) - self.moment_gain(&solution.gain)
    }
}

/// Gain and relative value of a fixed policy, with the factors of its
/// reduced matrices for the other routines of the same policy.
#[derive(Debug, Clone)]
pub struct Solution {
    /// Long-run reward per second from each state; constant on a closed class.
    pub gain: Vec<f64>,
    /// Relative value of each state, zero at the anchor of each closed class.
    pub bias: Vec<f64>,
    /// Largest |R + P b − b − g τ| over the states.
    pub residual: f64,
    /// Largest |P g − g| over the states.
    pub gain_residual: f64,
    /// Bound on the largest error of `bias` from the solve itself: the
    /// larger of the correction one step of iterative refinement makes (the
    /// solution of (I − P) d = residual with d = 0 at each class anchor) and
    /// κ₁ u ‖b‖∞. A residual alone does not bound the error of an
    /// ill-conditioned system.
    pub forward_error: f64,
    /// Largest estimated 1-norm condition number κ₁ of the reduced matrices.
    pub condition: f64,
    /// The closed recurrent class of each state; None for a transient state.
    pub class: Vec<Option<usize>>,
    /// The anchor state of each closed class.
    pub anchors: Vec<usize>,
    factors: Factors,
}

/// The factored reduced matrices of one policy.
#[derive(Debug, Clone)]
struct Factors {
    /// Per closed class: its states other than the anchor, increasing, and
    /// the factors of I − P on them.
    classes: Vec<Factored>,
    /// The transient states, increasing, and the factors of I − P on them.
    transient: Factored,
}

#[derive(Debug, Clone)]
struct Factored {
    members: Vec<usize>,
    matrix: Option<Band>,
    /// κ₁ of the matrix; 1 for an empty one.
    condition: f64,
}

/// Dense band storage of an n×n matrix with `lower` subdiagonals and
/// `upper` superdiagonals; row-major, `lower + upper + 1` per row.
#[derive(Debug, Clone)]
struct Band {
    n: usize,
    lower: usize,
    upper: usize,
    data: Vec<f64>,
}

impl Band {
    fn new(n: usize, lower: usize, upper: usize, work: &mut dyn SolverWork) -> Result<Self> {
        let width = lower + upper + 1;
        let size = n.checked_mul(width).ok_or("SMDP band size overflow")?;
        reserve_solver_items::<f64>(work, size)?;
        work.charge(size)?;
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

    /// ‖A‖₁: the largest absolute column sum, before factoring.
    fn norm_one(&self) -> f64 {
        (0..self.n).map(|column| {
            let first = column.saturating_sub(self.upper);
            let last = (column + self.lower).min(self.n - 1);
            (first..=last).map(|row| self.get(row, column).abs()).sum::<f64>()
        }).fold(0.0, f64::max)
    }

    /// In-place LU without pivoting (Doolittle); L below, U on and above.
    /// Each pivot row is charged its elimination work; the budget's own
    /// clock stops it at the solver's deadline.
    fn factor(&mut self, work: &mut dyn SolverWork) -> Result<()> {
        for k in 0..self.n {
            let pivot = self.get(k, k);
            if !(pivot.is_finite() && pivot > 0.0) {
                return Err("Unknown: reduced SMDP system is singular (a nonpositive pivot)".into());
            }
            let last_row = (k + self.lower).min(self.n - 1);
            let last_column = (k + self.upper).min(self.n - 1);
            work.charge((last_row - k).saturating_mul(last_column - k + 1).max(1))?;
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

    fn solve(&self, rhs: &mut [f64], work: &mut dyn SolverWork) -> Result<()> {
        work.charge(self.n.saturating_mul(self.lower + self.upper + 1))?;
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
        Ok(())
    }

    /// Solve Aᵀ y = c with the same factors: Uᵀ z = c forward, Lᵀ y = z back.
    fn solve_transposed(&self, rhs: &mut [f64], work: &mut dyn SolverWork) -> Result<()> {
        work.charge(self.n.saturating_mul(self.lower + self.upper + 1))?;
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
        Ok(())
    }

    /// Hager's estimate of ‖A⁻¹‖₁ (Higham's refinement): from x = 1/n,
    /// y = A⁻¹x, ξ = sign(y), z = A⁻ᵀξ; stop when ‖z‖∞ ≤ zᵀx or the
    /// estimate stops increasing, else restart from the unit vector of the
    /// largest |z|. A lower bound on ‖A⁻¹‖₁, exact in most cases; it
    /// terminates within n steps because the estimate strictly increases.
    fn inverse_norm_one(&self, work: &mut dyn SolverWork) -> Result<f64> {
        let n = self.n;
        reserve_solver_items::<f64>(work, n.saturating_mul(2))?;
        let mut x = vec![1.0 / n as f64; n];
        let mut estimate = 0.0_f64;
        for _ in 0..n {
            let mut y = x.clone();
            self.solve(&mut y, work)?;
            let norm = y.iter().map(|value| value.abs()).sum::<f64>();
            if !norm.is_finite() {
                return Ok(f64::INFINITY);
            }
            if norm <= estimate {
                break;
            }
            estimate = norm;
            let mut z: Vec<f64> = y.iter().map(|value| if *value >= 0.0 { 1.0 } else { -1.0 }).collect();
            self.solve_transposed(&mut z, work)?;
            let (largest, at) = z.iter().enumerate().map(|(at, value)| (value.abs(), at))
                .fold((0.0_f64, 0), |best, next| if next.0 > best.0 { next } else { best });
            let inner: f64 = z.iter().zip(&x).map(|(z, x)| z * x).sum();
            if largest <= inner {
                break;
            }
            x.iter_mut().for_each(|value| *value = 0.0);
            x[at] = 1.0;
        }
        Ok(estimate)
    }
}

/// The closed recurrent classes of a policy's positive-mass graph: the
/// class of each state (None when transient) and the number of classes.
/// They are the strongly connected components with no positive mass
/// leaving them (Tarjan's algorithm, iterative, in O(n + E)).
fn closed_classes(laws: &[&ReviewLaw], work: &mut dyn SolverWork) -> Result<(Vec<Option<usize>>, usize)> {
    let n = laws.len();
    let edges: usize = laws.iter().map(|law| law.successors.len()).sum();
    // index, lowlink, component, the Tarjan stack, the call stack.
    reserve_solver_buffers(work, &[
        (n.saturating_mul(3), std::mem::size_of::<usize>()),
        (n, std::mem::size_of::<bool>()),
        (n.saturating_mul(2), std::mem::size_of::<(usize, usize)>()),
    ])?;
    work.charge(n.saturating_add(edges))?;
    const UNVISITED: usize = usize::MAX;
    let mut index = vec![UNVISITED; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut component = vec![UNVISITED; n];
    let mut stack: Vec<usize> = Vec::with_capacity(n);
    let mut calls: Vec<(usize, usize)> = Vec::with_capacity(n);
    let (mut next_index, mut components) = (0usize, 0usize);
    let positive = |state: usize, edge: usize| -> Option<usize> {
        let (target, probability) = laws[state].successors[edge];
        (probability > 0.0).then_some(target)
    };
    for root in 0..n {
        if index[root] != UNVISITED {
            continue;
        }
        index[root] = next_index;
        low[root] = next_index;
        next_index += 1;
        stack.push(root);
        on_stack[root] = true;
        calls.push((root, 0));
        while let Some(&(state, at)) = calls.last() {
            if at < laws[state].successors.len() {
                if let Some(top) = calls.last_mut() {
                    top.1 += 1;
                }
                let Some(target) = positive(state, at) else { continue };
                if index[target] == UNVISITED {
                    index[target] = next_index;
                    low[target] = next_index;
                    next_index += 1;
                    stack.push(target);
                    on_stack[target] = true;
                    calls.push((target, 0));
                } else if on_stack[target] {
                    low[state] = low[state].min(index[target]);
                }
                continue;
            }
            calls.pop();
            if let Some(&(parent, _)) = calls.last() {
                low[parent] = low[parent].min(low[state]);
            }
            if low[state] == index[state] {
                while let Some(member) = stack.pop() {
                    on_stack[member] = false;
                    component[member] = components;
                    if member == state {
                        break;
                    }
                }
                components += 1;
            }
        }
    }
    // A component is closed when no positive mass leaves it.
    let mut closed = vec![true; components];
    for state in 0..n {
        for edge in 0..laws[state].successors.len() {
            if let Some(target) = positive(state, edge)
                && component[target] != component[state]
            {
                closed[component[state]] = false;
            }
        }
    }
    let mut number = vec![None; components];
    let mut classes = 0;
    let mut class = vec![None; n];
    for state in 0..n {
        let at = component[state];
        if closed[at] {
            let assigned = *number[at].get_or_insert_with(|| {
                classes += 1;
                classes - 1
            });
            class[state] = Some(assigned);
        }
    }
    Ok((class, classes))
}

impl Factored {
    /// Factor I − P_SS on the subset `members` (increasing states) and
    /// estimate its condition.
    fn new(laws: &[&ReviewLaw], members: Vec<usize>, local: &mut [usize], work: &mut dyn SolverWork) -> std::result::Result<Self, SmdpFailure> {
        if members.is_empty() {
            return Ok(Self { members, matrix: None, condition: 1.0 });
        }
        for (position, &state) in members.iter().enumerate() {
            local[state] = position;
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
        let mut matrix = Band::new(members.len(), lower, upper, work)?;
        for (row, &state) in members.iter().enumerate() {
            matrix.add(row, row, 1.0)?;
            for &(target, probability) in &laws[state].successors {
                if local[target] != usize::MAX {
                    matrix.add(row, local[target], -probability)?;
                }
            }
        }
        for &state in &members {
            local[state] = usize::MAX;
        }
        let norm = matrix.norm_one();
        matrix.factor(work)?;
        let condition = norm * matrix.inverse_norm_one(work)?;
        if !(condition.is_finite() && condition * (f64::EPSILON / 2.0) < 1.0) {
            return Err(SmdpFailure::IllConditioned { condition });
        }
        Ok(Self { members, matrix: Some(matrix), condition })
    }

    /// Solve (I − P_SS) x = values in place, `values` indexed like `members`.
    fn solve(&self, values: &mut [f64], work: &mut dyn SolverWork) -> Result<()> {
        self.matrix.as_ref().map_or(Ok(()), |matrix| matrix.solve(values, work))
    }

    /// Solve x (I − P_SS) = values in place.
    fn solve_transposed(&self, values: &mut [f64], work: &mut dyn SolverWork) -> Result<()> {
        self.matrix.as_ref().map_or(Ok(()), |matrix| matrix.solve_transposed(values, work))
    }
}

/// The stationary law of the embedded chain on each closed class: the
/// share of the class's actions that start at each state (π P = π, summing
/// to one on the class); zero on a transient state. With anchor j and
/// I = C∖{j}, ν (I − P_II) = P_jI is the expected visits to I between two
/// visits to j, and π ∝ (1 at j, ν). Reuses the evaluation's factors.
pub fn stationary(laws: &[&ReviewLaw], solution: &Solution, work: &mut dyn SolverWork) -> Result<Vec<f64>> {
    let n = laws.len();
    if solution.class.len() != n {
        return Err("SMDP solution does not match the policy".into());
    }
    reserve_solver_items::<f64>(work, n.saturating_mul(2))?;
    let mut weights = vec![0.0; n];
    let mut position = vec![usize::MAX; n];
    for (&anchor, factored) in solution.anchors.iter().zip(&solution.factors.classes) {
        for (at, &state) in factored.members.iter().enumerate() {
            position[state] = at;
        }
        let mut visits = vec![0.0; factored.members.len()];
        for &(target, probability) in &laws[anchor].successors {
            if target != anchor {
                visits[position[target]] += probability;
            }
        }
        factored.solve_transposed(&mut visits, work)?;
        let total = 1.0 + visits.iter().sum::<f64>();
        if !(total.is_finite() && total > 0.0) || visits.iter().any(|visits| !(*visits >= 0.0)) {
            return Err("Unknown: SMDP stationary law is not finite and nonnegative".into());
        }
        weights[anchor] = 1.0 / total;
        for (at, &state) in factored.members.iter().enumerate() {
            weights[state] = visits[at] / total;
            position[state] = usize::MAX;
        }
    }
    Ok(weights)
}

/// The function h with h = P h on the transient states that equals
/// `closed` on every closed state (`Solution::class`): on a transient state
/// the expected value of `closed` at the closed state its chain is absorbed
/// into, (I − P_TT) h_T = P_TC h_C. A closed state whose value is not known
/// (None) contributes its absorption probability to the second vector
/// instead: the mass of h that is not known. Reuses the evaluation's
/// factors.
pub fn absorbed(
    laws: &[&ReviewLaw], solution: &Solution, closed: &[Option<f64>], work: &mut dyn SolverWork,
) -> Result<(Vec<f64>, Vec<f64>)> {
    let n = laws.len();
    if solution.class.len() != n || closed.len() != n {
        return Err("SMDP solution does not match the policy".into());
    }
    reserve_solver_items::<f64>(work, n.saturating_mul(4))?;
    let mut value = vec![0.0; n];
    let mut unknown = vec![0.0; n];
    for state in 0..n {
        if solution.class[state].is_some() {
            match closed[state] {
                Some(known) => value[state] = known,
                None => unknown[state] = 1.0,
            }
        }
    }
    let transient = &solution.factors.transient;
    work.charge(transient.members.iter().map(|&state| laws[state].successors.len()).sum::<usize>())?;
    let mut rhs_value: Vec<f64> = Vec::with_capacity(transient.members.len());
    let mut rhs_unknown: Vec<f64> = Vec::with_capacity(transient.members.len());
    for &state in &transient.members {
        let (mut known, mut missing) = (0.0, 0.0);
        for &(target, probability) in &laws[state].successors {
            if solution.class[target].is_some() {
                known += probability * value[target];
                missing += probability * unknown[target];
            }
        }
        rhs_value.push(known);
        rhs_unknown.push(missing);
    }
    transient.solve(&mut rhs_value, work)?;
    transient.solve(&mut rhs_unknown, work)?;
    for (at, &state) in transient.members.iter().enumerate() {
        value[state] = rhs_value[at];
        unknown[state] = rhs_unknown[at];
    }
    if value.iter().chain(&unknown).any(|value| !value.is_finite()) {
        return Err("Unknown: SMDP absorbed values are not finite".into());
    }
    Ok((value, unknown))
}

/// Evaluate a fixed policy: `laws[i]` is the action of state i. The anchor
/// of each closed class is its state nearest to `preferred`.
pub fn evaluate(laws: &[&ReviewLaw], preferred: usize, work: &mut dyn SolverWork) -> std::result::Result<Solution, SmdpFailure> {
    let n = laws.len();
    if preferred >= n {
        return Err(SmdpFailure::Invalid("SMDP anchor outside the lattice".into()));
    }
    work.charge(n)?;
    for law in laws {
        law.validate(n)?;
    }
    let (class, classes) = closed_classes(laws, work)?;
    reserve_solver_items::<f64>(work, n.saturating_mul(6))?;
    reserve_solver_items::<usize>(work, n.saturating_mul(3))?;
    let mut local = vec![usize::MAX; n];
    let mut members_of: Vec<Vec<usize>> = vec![Vec::new(); classes];
    for state in 0..n {
        if let Some(index) = class[state] {
            members_of[index].push(state);
        }
    }
    let mut gain = vec![0.0; n];
    let mut bias = vec![0.0; n];
    let mut anchors = Vec::with_capacity(classes);
    let mut class_factors = Vec::with_capacity(classes);
    let mut position = vec![usize::MAX; n];
    for members in members_of {
        let anchor = *members.iter().min_by_key(|&&state| state.abs_diff(preferred))
            .ok_or_else(|| SmdpFailure::Invalid("SMDP closed class is empty".into()))?;
        anchors.push(anchor);
        let inner: Vec<usize> = members.into_iter().filter(|&state| state != anchor).collect();
        let factored = Factored::new(laws, inner, &mut local, work)?;
        let mut rewards: Vec<f64> = factored.members.iter().map(|&state| laws[state].reward).collect();
        let mut seconds: Vec<f64> = factored.members.iter().map(|&state| laws[state].seconds).collect();
        factored.solve(&mut rewards, work)?;
        factored.solve(&mut seconds, work)?;
        for (at, &state) in factored.members.iter().enumerate() {
            position[state] = at;
        }
        let law = laws[anchor];
        let (mut numerator, mut denominator) = (law.reward, law.seconds);
        for &(target, probability) in &law.successors {
            if target != anchor {
                numerator += probability * rewards[position[target]];
                denominator += probability * seconds[position[target]];
            }
        }
        if !(denominator.is_finite() && denominator > 0.0) {
            return Err(SmdpFailure::Invalid("Unknown: SMDP mean return time to a class anchor is not positive".into()));
        }
        let class_gain = numerator / denominator;
        gain[anchor] = class_gain;
        for (at, &state) in factored.members.iter().enumerate() {
            gain[state] = class_gain;
            bias[state] = rewards[at] - class_gain * seconds[at];
            position[state] = usize::MAX;
        }
        class_factors.push(factored);
    }
    // Transient states: the gain, then the bias, their absorption carries,
    // both on one factorization.
    let transient: Vec<usize> = (0..n).filter(|&state| class[state].is_none()).collect();
    let transient = Factored::new(laws, transient, &mut local, work)?;
    let absorbed = |values: &[f64], state: usize| -> f64 {
        laws[state].successors.iter().filter(|(target, _)| class[*target].is_some())
            .map(|&(target, probability)| probability * values[target]).sum()
    };
    let mut values: Vec<f64> = transient.members.iter().map(|&state| absorbed(&gain, state)).collect();
    transient.solve(&mut values, work)?;
    for (at, &state) in transient.members.iter().enumerate() {
        gain[state] = values[at];
    }
    let mut values: Vec<f64> = transient.members.iter()
        .map(|&state| laws[state].reward - laws[state].moment_gain(&gain) + absorbed(&bias, state)).collect();
    transient.solve(&mut values, work)?;
    for (at, &state) in transient.members.iter().enumerate() {
        bias[state] = values[at];
    }
    let factors = Factors { classes: class_factors, transient };
    let edges: usize = laws.iter().map(|law| law.successors.len()).sum();
    work.charge(n.saturating_add(edges).saturating_mul(3))?;
    let residuals: Vec<f64> = laws.iter().enumerate().map(|(state, law)| {
        law.reward + law.expected_successor(&bias) - bias[state] - law.moment_gain(&gain)
    }).collect();
    let residual = residuals.iter().fold(0.0_f64, |largest, value| largest.max(value.abs()));
    let gain_residual = laws.iter().enumerate()
        .map(|(state, law)| (law.expected_successor(&gain) - gain[state]).abs()).fold(0.0, f64::max);
    // One refinement step: (I − P) d = residual with d = 0 at each anchor,
    // solved on the same factors (the class interiors do not reach the
    // transient states; the transient ones absorb the class corrections).
    let mut correction = vec![0.0; n];
    for factored in &factors.classes {
        let mut values: Vec<f64> = factored.members.iter().map(|&state| residuals[state]).collect();
        factored.solve(&mut values, work)?;
        for (at, &state) in factored.members.iter().enumerate() {
            correction[state] = values[at];
        }
    }
    let mut values: Vec<f64> = factors.transient.members.iter()
        .map(|&state| residuals[state] + absorbed(&correction, state)).collect();
    factors.transient.solve(&mut values, work)?;
    for (at, &state) in factors.transient.members.iter().enumerate() {
        correction[state] = values[at];
    }
    let condition = factors.classes.iter().chain(std::iter::once(&factors.transient))
        .map(|factored| factored.condition).fold(1.0, f64::max);
    let bias_scale = bias.iter().fold(0.0_f64, |largest, value| largest.max(value.abs()));
    let forward_error = correction.iter().fold(0.0_f64, |largest, value| largest.max(value.abs()))
        .max(condition * (f64::EPSILON / 2.0) * bias_scale);
    if !(residual.is_finite() && gain_residual.is_finite() && forward_error.is_finite()
        && gain.iter().chain(&bias).all(|value| value.is_finite()))
    {
        return Err(SmdpFailure::Invalid("Unknown: SMDP solution is not finite".into()));
    }
    Ok(Solution { gain, bias, residual, gain_residual, forward_error, condition, class, anchors, factors })
}

/// The harmonic extension of one constant per closed class: that constant
/// on the class, and on each transient state the absorption mean
/// (I − P_TT) z_T = P_TR z_R. It is the limit of Pⁿ applied to any vector
/// that is constant on every closed class. Reuses the evaluation's factors.
pub fn harmonic(laws: &[&ReviewLaw], solution: &Solution, constants: &[f64], work: &mut dyn SolverWork) -> Result<Vec<f64>> {
    if constants.len() != solution.anchors.len() || solution.class.len() != laws.len() {
        return Err("SMDP class constants do not match the policy's closed classes".into());
    }
    reserve_solver_items::<f64>(work, laws.len())?;
    let mut values: Vec<f64> = solution.class.iter().map(|class| class.map_or(0.0, |index| constants[index])).collect();
    let transient = &solution.factors.transient;
    let mut rhs: Vec<f64> = transient.members.iter().map(|&state| laws[state].successors.iter()
        .filter(|(target, _)| solution.class[*target].is_some())
        .map(|&(target, probability)| probability * values[target]).sum()).collect();
    transient.solve(&mut rhs, work)?;
    for (at, &state) in transient.members.iter().enumerate() {
        values[state] = rhs[at];
    }
    Ok(values)
}
