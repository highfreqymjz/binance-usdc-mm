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
//!     P g = g,      (I − P) b = R − M g,   M_ij = E_i[τ 1{J = j}]
//!
//! (R3 §9; M g = g∘τ only where the successors' gains are equal, as inside
//! a closed class).
//! ```
//!
//! No transition is added to make the policy a single chain. The closed
//! recurrent classes of the policy are found on its positive-mass graph.
//! In a closed class C with anchor j ∈ C (b_j = 0), I = C∖{j}, K = I − P_II:
//! K u = R_I, K v = τ_I, g_C = (R_j + P_jI u)/(τ_j + P_jI v), b_I = u − g_C v.
//! A transient state takes the gain and bias that its absorption carries:
//! (I − P_TT) g_T = P_TR g_R and (I − P_TT) b_T = R_T − M_T g + P_TR b_R.
//! The reduced matrices keep the band of the lattice (removing rows and
//! columns never widens it) and are nonsingular M-matrices, so LU without
//! pivoting is stable; a nonpositive pivot is reported, never repaired.
//! The bias of each closed class is fixed by its own anchor; the offsets
//! between classes are not identified by the average-reward equations and
//! are used only where the gains tie.
//!
//! Policy improvement (Howard, multichain) compares, for the legal actions
//! of a state, first the expected successor gain P_a g and, where that ties
//! within the evaluation's own gain residual, R_a + P_a b − M_a g. These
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
//! the error certificate, the condition estimate, the stationary law and
//! every absorption mean (`harmonic`) reuse those factors.
//!
//! Conditioning and error certificate. For each factored matrix A the
//! 1-norm condition number κ₁ = ‖A‖₁ ‖A⁻¹‖₁ is estimated (Hager's
//! estimator, refined by Higham): with κ₁ u ≥ 1 (u = 2⁻⁵³) not one digit
//! is determined by the data and the evaluation is refused as
//! ill-conditioned. The published error is not that estimate (R3 §9: a
//! residual correction or a condition estimate is no certificate): each
//! block A = I − P_SS is certified a nonsingular M-matrix by w ≥ 0 with
//! A w ≥ 1 verified with its rounding, and |x − x̂| ≤ ‖c − A x̂‖∞ w with the
//! residual's rounding bounded; the class gains' quotient and the gains'
//! propagation into the transient biases are carried (`Solution::
//! forward_error`, `gain_error`).
use super::inventory::{SolverWork, reserve_solver_buffers, reserve_solver_items};
use super::interval::Interval;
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
    /// Certified bound on the largest error of `bias` from the solve itself
    /// (R3 §9): each reduced block A = I − P is certified a nonsingular
    /// M-matrix by a w ≥ 0 with A w ≥ 1 verified with its rounding
    /// (`Factored::supersolution`), so |x − x̂| ≤ ‖c − A x̂‖∞ w with the
    /// residual's own rounding bounded (`Factored::residual_bound`); the
    /// class gains' numerator and denominator and the gains' propagation
    /// into the transient biases (through M) are carried. The inputs P, r,
    /// M are taken as given: their errors are the caller's.
    pub forward_error: f64,
    /// The same certified bound on the largest error of `gain`.
    pub gain_error: f64,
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
    positive_edges: Option<std::sync::Arc<Vec<(usize, usize)>>>,
    /// Per closed class: its states other than the anchor, increasing, and
    /// the factors of I − P on them.
    classes: Vec<Factored>,
    /// The transient states, increasing, and the factors of I − P on them.
    transient: Factored,
}

/// One bounded set of factors retained by the background reference solver.
#[derive(Default)]
pub struct ReferenceFactorCache {
    class: Vec<Option<usize>>,
    factors: Option<Factors>,
}

/// Bounded reusable state of the background inventory reference solver.
#[derive(Default)]
pub struct ReferenceSolveCache {
    pub(crate) factors: ReferenceFactorCache,
    pub(crate) public_kernel: Option<super::kernel::PublicConditionKernel>,
    pub(crate) wait_rows: Option<super::kernel::ReferenceWaitRows>,
    pub(crate) cancel_flights: [Option<super::kernel::ReferenceCancelFlights>; 2],
    pub(crate) cycles: super::kernel::ReferenceCycleCache,
}

impl ReferenceFactorCache {
    pub(super) fn remember(&mut self, solution: Solution) {
        const MAX_RETAINED_BYTES: usize = 2 * 1024 * 1024;
        let factors = solution.factors;
        let storage = factors.classes.iter().chain(std::iter::once(&factors.transient))
            .map(Factored::storage_bytes)
            .fold(0usize, usize::saturating_add)
            .saturating_add(factors.positive_edges.as_ref().map_or(0, |edges| {
                edges.capacity().saturating_mul(std::mem::size_of::<(usize, usize)>())
            }))
            .saturating_add(solution.class.capacity().saturating_mul(std::mem::size_of::<Option<usize>>()));
        if storage <= MAX_RETAINED_BYTES {
            self.class = solution.class;
            self.factors = Some(factors);
        } else {
            *self = Self::default();
        }
    }
}

#[derive(Debug, Clone)]
struct Factored {
    members: Vec<usize>,
    matrix: Option<std::sync::Arc<Band>>,
    transitions: std::sync::Arc<[(usize, usize, u64)]>,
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
        super::performance::note(super::performance::Operation::MatrixFactor);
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
        super::performance::note(super::performance::Operation::MatrixSolve);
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
        super::performance::note(super::performance::Operation::MatrixSolve);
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

/// γ_n = n u / (1 − n u), u = 2⁻⁵³: the relative rounding bound of a
/// floating-point sum or product of n terms.
fn gamma(terms: usize) -> f64 {
    let nu = terms as f64 * (f64::EPSILON / 2.0);
    nu / (1.0 - nu)
}

impl Factored {
    fn storage_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.members.capacity().saturating_mul(std::mem::size_of::<usize>()))
            .saturating_add(std::mem::size_of_val(self.transitions.as_ref()))
            .saturating_add(self.matrix.as_ref().map_or(0, |matrix| {
                std::mem::size_of::<Band>()
                    .saturating_add(matrix.data.capacity().saturating_mul(std::mem::size_of::<f64>()))
            }))
    }

    /// Factor I − P_SS on the subset `members` (increasing states) and
    /// estimate its condition.
    fn new(
        laws: &[&ReviewLaw],
        members: Vec<usize>,
        local: &mut [usize],
        previous: [Option<&Self>; 2],
        work: &mut dyn SolverWork,
    ) -> std::result::Result<Self, SmdpFailure> {
        if members.is_empty() {
            return Ok(Self { members, matrix: None, transitions: Default::default(), condition: 1.0 });
        }
        let edges = members.iter().map(|&state| laws[state].successors.len()).sum::<usize>();
        work.charge(edges.saturating_add(members.len()))?;
        for (position, &state) in members.iter().enumerate() {
            local[state] = position;
        }
        let transitions = || {
            let positions = &*local;
            members.iter().enumerate().flat_map(move |(row, &state)| {
                laws[state].successors.iter().filter_map(move |&(target, probability)| {
                    let column = positions[target];
                    (column != usize::MAX).then_some((row, column, probability.to_bits()))
                })
            })
        };
        // Keep the exact ordered coefficients, including repeated targets.
        // A changed reward, duration or transition outside this block leaves
        // its LU valid. RHS and residual checks still use the current laws.
        if let Some(prior) = previous.into_iter().flatten().find(|prior| {
            prior.members == members && transitions().eq(prior.transitions.iter().copied())
        }) {
            for &state in &members {
                local[state] = usize::MAX;
            }
            return Ok(Self {
                members,
                matrix: prior.matrix.clone(),
                transitions: prior.transitions.clone(),
                condition: prior.condition,
            });
        }
        reserve_solver_items::<(usize, usize, u64)>(work, edges)?;
        let transitions: std::sync::Arc<[_]> = transitions().collect::<Vec<_>>().into();
        for &state in &members {
            local[state] = usize::MAX;
        }
        let (mut lower, mut upper) = (0usize, 0usize);
        for &(row, column, _) in transitions.iter() {
            lower = lower.max(row.saturating_sub(column));
            upper = upper.max(column.saturating_sub(row));
        }
        let mut matrix = Band::new(members.len(), lower, upper, work)?;
        let mut row_entries = transitions.iter().peekable();
        for row in 0..members.len() {
            matrix.add(row, row, 1.0)?;
            while let Some(&(_, column, probability)) = row_entries.next_if(|edge| edge.0 == row) {
                matrix.add(row, column, -f64::from_bits(probability))?;
            }
        }
        let norm = matrix.norm_one();
        matrix.factor(work)?;
        let condition = norm * matrix.inverse_norm_one(work)?;
        if !(condition.is_finite() && condition * (f64::EPSILON / 2.0) < 1.0) {
            return Err(SmdpFailure::IllConditioned { condition });
        }
        Ok(Self { members, matrix: Some(matrix.into()), transitions, condition })
    }

    /// ‖c − A x̂‖∞ for A = I − P_SS on `members` (`x`, `rhs` indexed like
    /// them), plus the rounding of computing it: an upper bound on the
    /// true residual.
    fn residual_bound(
        &self, laws: &[&ReviewLaw], local: &mut [usize], x: &[f64], rhs: &[f64], work: &mut dyn SolverWork,
    ) -> std::result::Result<f64, SmdpFailure> {
        work.charge(self.members.iter().map(|&state| laws[state].successors.len() + 1).sum::<usize>())?;
        for (position, &state) in self.members.iter().enumerate() {
            local[state] = position;
        }
        let mut largest = 0.0_f64;
        for (row, &state) in self.members.iter().enumerate() {
            let (mut sum, mut size, mut terms) = (rhs[row] - x[row], rhs[row].abs() + x[row].abs(), 2usize);
            for &(target, probability) in &laws[state].successors {
                let column = local[target];
                if column != usize::MAX {
                    sum += probability * x[column];
                    size += probability * x[column].abs();
                    terms += 1;
                }
            }
            largest = largest.max(sum.abs() + gamma(2 * terms) * size);
        }
        for &state in &self.members {
            local[state] = usize::MAX;
        }
        Ok(largest)
    }

    /// A w ≥ 1 with w ≥ 0, A = I − P_SS (R3 §9): w solves A w = 1 on the
    /// factors and is scaled by the least row of A w less its rounding.
    /// A Z-matrix with such a w is a nonsingular M-matrix, so the
    /// certificate needs no prior proof of it; none found is Unknown.
    fn supersolution(
        &self, laws: &[&ReviewLaw], local: &mut [usize], work: &mut dyn SolverWork,
    ) -> std::result::Result<Vec<f64>, SmdpFailure> {
        let mut w = vec![1.0; self.members.len()];
        self.solve(&mut w, work)?;
        if w.iter().any(|value| !(value.is_finite() && *value > 0.0)) {
            return Err(SmdpFailure::Invalid("Unknown: SMDP reduced matrix has no positive supersolution (not a certified M-matrix)".into()));
        }
        work.charge(self.members.iter().map(|&state| laws[state].successors.len() + 1).sum::<usize>())?;
        for (position, &state) in self.members.iter().enumerate() {
            local[state] = position;
        }
        let mut least = f64::INFINITY;
        for (row, &state) in self.members.iter().enumerate() {
            let (mut product, mut size, mut terms) = (w[row], w[row], 1usize);
            for &(target, probability) in &laws[state].successors {
                let column = local[target];
                if column != usize::MAX {
                    product -= probability * w[column];
                    size += probability * w[column];
                    terms += 1;
                }
            }
            least = least.min(product - gamma(2 * terms) * size);
        }
        for &state in &self.members {
            local[state] = usize::MAX;
        }
        if !(least > 0.0) {
            return Err(SmdpFailure::Invalid("Unknown: SMDP reduced matrix's supersolution is not certified (A w ≥ 1 fails within rounding)".into()));
        }
        // Scaled by 1/least, rounded up past the division's own rounding.
        let scale = (1.0 + 4.0 * f64::EPSILON) / least;
        Ok(w.into_iter().map(|value| value * scale).collect())
    }

    /// Solve (I − P_SS) x = values in place, `values` indexed like `members`.
    fn solve(&self, values: &mut [f64], work: &mut dyn SolverWork) -> Result<()> {
        self.matrix.as_ref().map_or(Ok(()), |matrix| matrix.solve(values, work))
    }

    /// Solve x (I − P_SS) = values in place.
    fn solve_transposed(&self, values: &mut [f64], work: &mut dyn SolverWork) -> Result<()> {
        self.matrix.as_ref().map_or(Ok(()), |matrix| matrix.solve_transposed(values, work))
    }

    /// Verify the inverse bound on the original sparse operator, including
    /// the rounding of the witness itself. For A = I-P and w positive,
    /// Aw >= m > 0 implies A^-1 1 <= w/m.
    fn dual_witness(&self, laws: &[&ReviewLaw], pos: &[usize], work: &mut dyn SolverWork) -> Result<(Vec<f64>, f64)> {
        let mut w = vec![1.0; self.members.len()];
        self.solve(&mut w, work)?;
        let mut least = 1.0_f64;
        for (i, &state) in self.members.iter().enumerate() {
            work.charge(laws[state].successors.len() + 1)?;
            if !(w[i] > 0.0 && w[i].is_finite()) { return Err("Unknown: invalid adjoint inverse witness".into()) }
            let mut row = Interval::point(w[i]);
            for &(j, p) in &laws[state].successors {
                if !(p.is_finite() && p >= 0.0) { return Err("Unknown: invalid adjoint transition mass".into()) }
                if pos[j] != usize::MAX { row = row.sub(Interval::point(w[pos[j]]).scale(p)?)?; }
            }
            least = least.min(row.lower);
        }
        if least <= 0.0 { return Err("Unknown: fixed policy has no verified adjoint inverse bound".into()) }
        Ok((w, least))
    }

    /// For z = d-A^T*y, ||A^-T z||_1 <= |z|^T w/m. Verify against
    /// the input rows, independent of pivot and substitution roundoff.
    fn dual_enclosure(
        &self, laws: &[&ReviewLaw], pos: &[usize], witness: &(Vec<f64>, f64),
        rhs: &[Interval], work: &mut dyn SolverWork,
    ) -> Result<Vec<Interval>> {
        let mut y: Vec<_> = rhs.iter().map(|v| v.midpoint()).collect();
        self.solve_transposed(&mut y, work)?;
        let mut z = rhs.iter().zip(&y).map(|(&d, &x)| d.sub(Interval::point(x))).collect::<Result<Vec<_>>>()?;
        for (i, &state) in self.members.iter().enumerate() {
            work.charge(laws[state].successors.len() + 1)?;
            for &(j, p) in &laws[state].successors {
                if pos[j] != usize::MAX {
                    z[pos[j]] = z[pos[j]].add(Interval::point(y[i]).scale(p)?)?;
                }
            }
        }
        let mut norm = Interval::point(0.0);
        for (&r, &w) in z.iter().zip(&witness.0) {
            norm = norm.add(Interval::point(r.lower.abs().max(r.upper.abs())).scale(w)?)?;
        }
        let radius = norm.div_positive(Interval::point(witness.1))?.upper;
        let uncertainty = Interval::new(-radius, radius)?;
        y.into_iter().map(|v| Interval::point(v).add(uncertainty)).collect()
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
    evaluate_reusing_factors(laws, preferred, None, None, work)
}

pub(super) fn evaluate_reusing_factors(
    laws: &[&ReviewLaw],
    preferred: usize,
    previous: Option<&Solution>,
    retained: Option<&ReferenceFactorCache>,
    work: &mut dyn SolverWork,
) -> std::result::Result<Solution, SmdpFailure> {
    let n = laws.len();
    let previous = previous.filter(|prior| prior.class.len() == n);
    let retained = retained.filter(|prior| prior.class.len() == n);
    if preferred >= n {
        return Err(SmdpFailure::Invalid("SMDP anchor outside the lattice".into()));
    }
    work.charge(n)?;
    for law in laws {
        law.validate(n)?;
    }
    let edges: usize = laws.iter().map(|law| law.successors.len()).sum();
    let positive = || laws.iter().enumerate().flat_map(|(source, law)| {
        law.successors.iter().filter_map(move |&(target, probability)| {
            (probability > 0.0).then_some((source, target))
        })
    });
    let local_topology = previous.map(|prior| (&prior.class, &prior.factors));
    let retained_topology = retained.and_then(|prior| prior.factors.as_ref().map(|factors| (&prior.class, factors)));
    let mut matching_topology = None;
    for (class, factors) in [local_topology, retained_topology].into_iter().flatten() {
        if let Some(known_edges) = &factors.positive_edges {
            work.charge(edges)?;
            if positive().eq(known_edges.iter().copied()) {
                matching_topology = Some((class, factors, known_edges));
                break;
            }
        }
    }
    let (class, classes, positive_edges) = match matching_topology {
        Some((class, factors, known_edges)) => {
            reserve_solver_items::<Option<usize>>(work, n)?;
            (class.clone(), factors.classes.len(), Some(known_edges.clone()))
        }
        None => {
            let (class, classes) = closed_classes(laws, work)?;
            const MAX_GRAPH_BYTES: usize = 512 * 1024;
            let positive_edges = if edges <= MAX_GRAPH_BYTES / std::mem::size_of::<(usize, usize)>() {
                work.charge(edges)?;
                reserve_solver_items::<(usize, usize)>(work, edges)?;
                let mut graph = Vec::with_capacity(edges);
                graph.extend(positive());
                Some(std::sync::Arc::new(graph))
            } else {
                None
            };
            (class, classes, positive_edges)
        }
    };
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
    // Certified errors (R3 §9): per state the bound on |g − ĝ| and
    // |b − b̂| from the solves themselves (`Factored::supersolution`,
    // `Factored::residual_bound`); the inputs P, r, M are taken as given.
    let mut gain_error = vec![0.0_f64; n];
    let mut bias_error = vec![0.0_f64; n];
    for members in members_of {
        let anchor = *members.iter().min_by_key(|&&state| state.abs_diff(preferred))
            .ok_or_else(|| SmdpFailure::Invalid("SMDP closed class is empty".into()))?;
        anchors.push(anchor);
        let inner: Vec<usize> = members.into_iter().filter(|&state| state != anchor).collect();
        let local_prior = previous.and_then(|prior| {
            prior.class[anchor].map(|class| &prior.factors.classes[class])
        });
        let retained_prior = retained.and_then(|prior| {
            prior.class[anchor].zip(prior.factors.as_ref()).map(|(class, factors)| &factors.classes[class])
        });
        let factored = Factored::new(laws, inner, &mut local, [local_prior, retained_prior], work)?;
        let reward_rhs: Vec<f64> = factored.members.iter().map(|&state| laws[state].reward).collect();
        let seconds_rhs: Vec<f64> = factored.members.iter().map(|&state| laws[state].seconds).collect();
        let (mut rewards, mut seconds) = (reward_rhs.clone(), seconds_rhs.clone());
        factored.solve(&mut rewards, work)?;
        factored.solve(&mut seconds, work)?;
        // K u = R_I, K v = τ_I, each within its residual times w.
        let w = factored.supersolution(laws, &mut local, work)?;
        let reward_residual = factored.residual_bound(laws, &mut local, &rewards, &reward_rhs, work)?;
        let seconds_residual = factored.residual_bound(laws, &mut local, &seconds, &seconds_rhs, work)?;
        for (at, &state) in factored.members.iter().enumerate() {
            position[state] = at;
        }
        let law = laws[anchor];
        let (mut numerator, mut denominator) = (law.reward, law.seconds);
        let (mut numerator_error, mut denominator_error) = (0.0_f64, 0.0_f64);
        let (mut numerator_size, mut denominator_size) = (law.reward.abs(), law.seconds.abs());
        for &(target, probability) in &law.successors {
            if target != anchor {
                let at = position[target];
                numerator += probability * rewards[at];
                denominator += probability * seconds[at];
                numerator_error += probability * reward_residual * w[at];
                denominator_error += probability * seconds_residual * w[at];
                numerator_size += probability * rewards[at].abs();
                denominator_size += probability * seconds[at].abs();
            }
        }
        let terms = law.successors.len() + 1;
        numerator_error += gamma(terms) * numerator_size;
        denominator_error += gamma(terms) * denominator_size;
        if !(denominator.is_finite() && denominator > denominator_error) {
            return Err(SmdpFailure::Invalid("Unknown: SMDP mean return time to a class anchor is not certified positive".into()));
        }
        let class_gain = numerator / denominator;
        // g = N/D with |N − N̂| ≤ δN, |D − D̂| ≤ δD < D̂: |g − ĝ| ≤
        // (δN + |ĝ| δD)/(D̂ − δD), and the division's own rounding.
        let class_gain_error = (numerator_error + class_gain.abs() * denominator_error) / (denominator - denominator_error)
            + gamma(1) * class_gain.abs();
        gain[anchor] = class_gain;
        gain_error[anchor] = class_gain_error;
        for (at, &state) in factored.members.iter().enumerate() {
            gain[state] = class_gain;
            gain_error[state] = class_gain_error;
            bias[state] = rewards[at] - class_gain * seconds[at];
            // b_I = u − g v.
            bias_error[state] = reward_residual * w[at] + class_gain.abs() * seconds_residual * w[at]
                + class_gain_error * (seconds[at].abs() + seconds_residual * w[at])
                + gamma(2) * (rewards[at].abs() + (class_gain * seconds[at]).abs());
            position[state] = usize::MAX;
        }
        class_factors.push(factored);
    }
    // Transient states: the gain, then the bias, their absorption carries,
    // both on one factorization; (I − P_TT) g_T = P_TC g_C, then
    // (I − P_TT) b_T = r_T − M_T g + P_TC b_C (R3 §9).
    let transient: Vec<usize> = (0..n).filter(|&state| class[state].is_none()).collect();
    let transient = Factored::new(
        laws, transient, &mut local,
        [previous.map(|prior| &prior.factors.transient),
            retained.and_then(|prior| prior.factors.as_ref()).map(|factors| &factors.transient)],
        work,
    )?;
    let absorbed = |values: &[f64], state: usize| -> f64 {
        laws[state].successors.iter().filter(|(target, _)| class[*target].is_some())
            .map(|&(target, probability)| probability * values[target]).sum()
    };
    let w = transient.supersolution(laws, &mut local, work)?;
    let gain_rhs: Vec<f64> = transient.members.iter().map(|&state| absorbed(&gain, state)).collect();
    let mut values = gain_rhs.clone();
    transient.solve(&mut values, work)?;
    let gain_inputs = transient.members.iter().map(|&state| absorbed(&gain_error, state)).fold(0.0_f64, f64::max);
    let gain_solved = transient.residual_bound(laws, &mut local, &values, &gain_rhs, work)? + gain_inputs;
    for (at, &state) in transient.members.iter().enumerate() {
        gain[state] = values[at];
        gain_error[state] = gain_solved * w[at];
    }
    let bias_rhs: Vec<f64> = transient.members.iter()
        .map(|&state| laws[state].reward - laws[state].moment_gain(&gain) + absorbed(&bias, state)).collect();
    let mut values = bias_rhs.clone();
    transient.solve(&mut values, work)?;
    let bias_inputs = transient.members.iter().map(|&state| {
        let law = laws[state];
        let moments = law.moment_gain(&gain_error);
        let rounding = gamma(2 * law.successors.len() + 2) * (law.reward.abs() + law.successors.iter().zip(&law.successor_seconds)
            .map(|(&(target, probability), &moment)| (moment * gain[target]).abs() + if class[target].is_some() { probability * bias[target].abs() } else { 0.0 })
            .sum::<f64>());
        moments + absorbed(&bias_error, state) + rounding
    }).fold(0.0_f64, f64::max);
    let bias_solved = transient.residual_bound(laws, &mut local, &values, &bias_rhs, work)? + bias_inputs;
    for (at, &state) in transient.members.iter().enumerate() {
        bias[state] = values[at];
        bias_error[state] = bias_solved * w[at];
    }
    let factors = Factors { positive_edges, classes: class_factors, transient };
    work.charge(n.saturating_add(edges).saturating_mul(3))?;
    let residual = laws.iter().enumerate().map(|(state, law)| {
        law.reward + law.expected_successor(&bias) - bias[state] - law.moment_gain(&gain)
    }).fold(0.0_f64, |largest, value| largest.max(value.abs()));
    let gain_residual = laws.iter().enumerate()
        .map(|(state, law)| (law.expected_successor(&gain) - gain[state]).abs()).fold(0.0, f64::max);
    let condition = factors.classes.iter().chain(std::iter::once(&factors.transient))
        .map(|factored| factored.condition).fold(1.0, f64::max);
    let forward_error = bias_error.iter().fold(0.0_f64, |largest, &error| largest.max(error));
    let gain_error = gain_error.iter().fold(0.0_f64, |largest, &error| largest.max(error));
    if !(residual.is_finite() && gain_residual.is_finite() && forward_error.is_finite() && gain_error.is_finite()
        && gain.iter().chain(&bias).all(|value| value.is_finite()))
    {
        return Err(SmdpFailure::Invalid("Unknown: SMDP solution is not finite".into()));
    }
    Ok(Solution { gain, bias, residual, gain_residual, forward_error, gain_error, condition, class, anchors, factors })
}

/// The bound on the relative part of an error that solves the policy's own
/// renewal equation with a time-homogeneous local residual (#407 P0 A, the
/// lead's decomposition): with |ρ(x)| ≤ `bound[x]` of unknown sign, the
/// error is e(t, q) = γ t + β(q) + h(t, q), (γ, β) the Poisson solution
/// with ρ as the reward (γ = π ρ / π t on a closed class, (I − P_II) β_I =
/// ρ_I − γ t_I, β at the anchor zero) and h solving the homogeneous
/// equation. β is linear in ρ: per adjacent pair (q, q + 1) of one closed
/// class, β(q + 1) − β(q) = Σ_x c_x ρ(x) with c_x = y_x − (y · t_I) π_x /
/// (π · t), y = (I − P_II)⁻ᵀ (e_{q+1} − e_q) on the interior (zero at the
/// anchor), so |β(q + 1) − β(q)| ≤ Σ_x |c_x| bound(x): one transposed
/// solve per pair on the evaluation's factors, nothing accumulated in
/// time. Returns per state i the bound for the pair (i, i + 1) where both
/// are in one closed class (None otherwise), per state the bound
/// |γ| ≤ π · bound / π · t on its class's common rate, and per state its
/// class's spread of β: 2 max_q |β(q) − β(anchor)|, each by the same
/// transposed solve on e_q. An error that starts at zero at a boundary
/// is γ t' + β + h with h homogeneous from −(γ t' + β) there, so its
/// differences inside the class also carry h's, within that spread
/// (the extremal principle, final design §10).
pub fn difference_bounds(
    laws: &[&ReviewLaw], solution: &Solution, bound: &[f64], work: &mut dyn SolverWork,
) -> Result<(Vec<Option<f64>>, Vec<Option<f64>>, Vec<Option<f64>>)> {
    let n = laws.len();
    if bound.len() != n || solution.class.len() != n {
        return Err("SMDP difference bounds do not match the policy".into());
    }
    if bound.iter().any(|&r| !(r.is_finite() && r >= 0.0)) { return Err("invalid fixed-policy residual radii".into()) }
    reserve_solver_items::<Interval>(work, n.saturating_mul(12))?;
    let zero = Interval::point(0.0);
    let mut pairs = vec![None; n];
    let mut rates = vec![None; n];
    let mut spreads = vec![None; n];
    let mut position = vec![usize::MAX; n];
    for (&anchor, block) in solution.anchors.iter().zip(&solution.factors.classes) {
        let mut members = block.members.clone();
        members.push(anchor);
        members.sort_unstable();
        for (i, &q) in block.members.iter().enumerate() { position[q] = i; }
        let witness = block.dual_witness(laws, &position, work)?;
        let mut rhs = vec![zero; block.members.len()];
        for &(q, p) in &laws[anchor].successors {
            if q != anchor {
                let slot = rhs.get_mut(position[q]).ok_or("adjoint anchor leaves its class")?;
                *slot = slot.add(Interval::point(p))?;
            }
        }
        let visits = block.dual_enclosure(laws, &position, &witness, &rhs, work)?;
        let visit = |q: usize| if q == anchor { Interval::point(1.0) } else { visits[position[q]].max(zero) };
        let mut duration = zero;
        let mut residual = zero;
        for &q in &members {
            duration = duration.add(visit(q).scale(laws[q].seconds)?)?;
            residual = residual.add(visit(q).scale(bound[q])?)?;
        }
        let rate = residual.div_positive(duration)?.upper;
        let mut widest = 0.0_f64;
        let mut previous: Option<(usize, Vec<Interval>)> = None;
        for &q in &members {
            work.charge(members.len().saturating_mul(8))?;
            rhs.fill(zero);
            if q != anchor { rhs[position[q]] = Interval::point(1.0); }
            let y = if q == anchor { vec![zero; rhs.len()] } else {
                block.dual_enclosure(laws, &position, &witness, &rhs, work)?
            };
            let mut along = zero;
            for (&state, &weight) in block.members.iter().zip(&y) {
                along = along.add(weight.scale(laws[state].seconds)?)?;
            }
            let factor = along.div_positive(duration)?;
            let mut coefficients = Vec::with_capacity(members.len());
            let mut absolute = zero;
            let mut difference = zero;
            for (i, &state) in members.iter().enumerate() {
                let own = if state == anchor { zero } else { y[position[state]] };
                let c = own.sub(factor.mul(visit(state))?)?;
                let magnitude = |v: Interval| Interval::point(v.lower.abs().max(v.upper.abs()));
                absolute = absolute.add(magnitude(c).scale(bound[state])?)?;
                if let Some((_, last)) = &previous {
                    difference = difference.add(magnitude(c.sub(last[i])?).scale(bound[state])?)?;
                }
                coefficients.push(c);
            }
            if let Some((last, _)) = previous {
                if last + 1 == q { pairs[last] = Some(difference.upper); }
            }
            widest = widest.max(absolute.upper);
            rates[q] = Some(rate);
            previous = Some((q, coefficients));
        }
        let spread = Interval::point(widest).scale(2.0)?.upper;
        for q in members { spreads[q] = Some(spread); position[q] = usize::MAX; }
    }
    Ok((pairs, rates, spreads))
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

#[cfg(test)]
mod tests {
    use super::{ReviewLaw, evaluate};

    fn law(reward: f64, successors: Vec<(usize, f64, f64)>) -> ReviewLaw {
        ReviewLaw {
            reward, seconds: successors.iter().map(|successor| successor.2).sum(),
            successors: successors.iter().map(|&(target, probability, _)| (target, probability)).collect(),
            successor_seconds: successors.iter().map(|successor| successor.2).collect(),
        }
    }

    /// R3 §9 multichain: a transient state 0 that ends in one of two
    /// closed classes of one waiting state each (gains 1 and 3 per second),
    /// with its duration's moments M = (1, 3) by successor (τ = 4, half the
    /// mass each). Closed form: g_0 = ½·1 + ½·3 = 2 and, the anchors' bias
    /// zero, b_0 = r_0 − (M_01 g_1 + M_02 g_2) = 10 − (1 + 9) = 0. The
    /// simplification g_0 τ would give 10 − 8 = 2.
    #[test]
    fn a_transient_state_pays_each_successors_gain_over_its_own_duration() {
        let laws = [law(10.0, vec![(1, 0.5, 1.0), (2, 0.5, 3.0)]), law(1.0, vec![(1, 1.0, 1.0)]), law(6.0, vec![(2, 1.0, 2.0)])];
        let refs: Vec<&ReviewLaw> = laws.iter().collect();
        let solution = evaluate(&refs, 1, &mut usize::MAX).unwrap();
        assert!((solution.gain[1] - 1.0).abs() < 1e-15 && (solution.gain[2] - 3.0).abs() < 1e-15);
        assert!((solution.gain[0] - 2.0).abs() <= 1e-14, "{}", solution.gain[0]);
        assert!(solution.bias[0].abs() <= 1e-13, "{}", solution.bias[0]);
        assert!(solution.forward_error >= solution.bias[0].abs() && solution.gain_error >= (solution.gain[0] - 2.0).abs());
    }

    /// The M-matrix certificate bounds the true error (R3 §9): one class of
    /// three states, anchor 0. With P = [[0, 1, 0], [½, 0, ½], [0, 1, 0]],
    /// τ = 1 everywhere and rewards (0, 3, 6): g = π r = (¼·0 + ½·3 + ¼·6)
    /// = 3 and b = r − g + P b with b_0 = 0 gives b_1 = 3 (from state 0),
    /// b_2 = 6 − 3 + b_1 = 6, and state 1 checks: 3 − 3 + ½·0 + ½·6 = 3.
    #[test]
    fn the_certified_error_bounds_the_true_error() {
        let laws = [law(0.0, vec![(1, 1.0, 1.0)]), law(3.0, vec![(0, 0.5, 0.5), (2, 0.5, 0.5)]), law(6.0, vec![(1, 1.0, 1.0)])];
        let refs: Vec<&ReviewLaw> = laws.iter().collect();
        let solution = evaluate(&refs, 0, &mut usize::MAX).unwrap();
        let exact_bias = [0.0, 3.0, 6.0];
        assert!(solution.gain_error >= (solution.gain[0] - 3.0).abs(), "{:?}", solution.gain);
        for (at, exact) in exact_bias.iter().enumerate() {
            assert!(solution.forward_error >= (solution.bias[at] - exact).abs(), "{at}: {} vs {exact}", solution.bias[at]);
        }
        assert!(solution.forward_error.is_finite() && solution.forward_error < 1e-12, "{}", solution.forward_error);
    }
}
