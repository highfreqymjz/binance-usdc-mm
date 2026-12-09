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
//! A state whose row is not built, or that reaches one, has no value: it
//! is marked unavailable; every other state's successors are available,
//! so the available states form a closed subsystem.

use super::inventory::{SolverWork, reserve_solver_items, solver_resource_exhausted};
use super::kernel::generator::{JointRows, RowStatus};
use crate::Result;

const EPS: f64 = f64::EPSILON;

fn gamma_bound(terms: usize) -> f64 {
    let k = terms as f64 * EPS;
    k / (1.0 - k)
}

/// ln Γ(z) for z ≥ 1 (Lanczos, g = 7, nine terms) with an absolute
/// error bound: the approximation's 1e−15 relative accuracy on Γ plus the
/// rounding of its largest terms.
fn ln_gamma(z: f64) -> (f64, f64) {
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

/// Stable tails of one Poisson mean along m = 0, 1, 2, … . Below the mean
/// the lower CDF is accumulated as a positive sum, and
/// M1 = (x − m)S + x p_m, M2 = ((x − m)² + m)S + x(x − m)p_m are sums of
/// nonnegative terms. Above the mean the three tails are summed upward
/// directly, with a geometric remainder bound once the term ratio is
/// below one. No moment is formed as a difference of tails.
#[derive(Clone, Debug)]
pub(crate) struct PoissonTails {
    mean: f64,
    next: u64,
    cdf: f64,
    cdf_error: f64,
}

impl PoissonTails {
    pub(crate) fn new(mean: f64) -> Result<Self> {
        if !(mean.is_finite() && mean >= 0.0) {
            return Err("invalid Poisson mean".into());
        }
        Ok(Self { mean, next: 0, cdf: 0.0, cdf_error: 0.0 })
    }

    /// The tail at the next m (0 on the first call).
    pub(crate) fn advance(&mut self) -> Result<PoissonTail> {
        let m = self.next;
        self.next = m.checked_add(1).ok_or("Poisson tail index overflow")?;
        let x = self.mean;
        if x == 0.0 {
            return Ok(PoissonTail { survival: 0.0, survival_error: 0.0, m1: 0.0, m1_error: 0.0, m2: 0.0, m2_error: 0.0 });
        }
        let (p, p_relative) = poisson_pmf(m, x);
        let mf = m as f64;
        if mf <= x {
            // Underflowed early terms are below the smallest normal each.
            self.cdf_error += EPS * (self.cdf + p) + p_relative * p + f64::MIN_POSITIVE;
            self.cdf += p;
            let survival = (1.0 - self.cdf).max(0.0);
            let survival_error = self.cdf_error + EPS;
            let gap = x - mf;
            let m1 = gap * survival + x * p;
            let m1_error = gap * survival_error + x * p * p_relative + 4.0 * EPS * m1;
            let m2 = (gap * gap + mf) * survival + x * gap * p;
            let m2_error = (gap * gap + mf) * survival_error + x * gap * p * p_relative + 8.0 * EPS * m2;
            return Ok(PoissonTail { survival, survival_error, m1, m1_error, m2, m2_error });
        }
        // Keep the CDF current for completeness of the state.
        self.cdf += p;
        let (mut survival, mut m1, mut m2) = (0.0, 0.0, 0.0);
        let mut term = p;
        let mut relative = p_relative;
        let mut j = m;
        loop {
            j = j.checked_add(1).ok_or("Poisson tail index overflow")?;
            term *= x / j as f64;
            relative += 2.0 * EPS;
            let offset = (j - m) as f64;
            survival += term;
            m1 += offset * term;
            m2 += offset * (offset - 1.0) * term;
            // a_j = offset² p_j dominates every term from here on; its
            // ratio is decreasing in j.
            let ratio = ((offset + 1.0) / offset).powi(2) * x / (j + 1) as f64;
            let dominant = offset * offset * term;
            if ratio < 1.0 {
                let remainder = dominant * ratio / (1.0 - ratio);
                if remainder <= EPS * survival || dominant == 0.0 || remainder < f64::MIN_POSITIVE {
                    let rounding = (relative + 4.0 * EPS * (j - m) as f64)
                        .max(relative);
                    return Ok(PoissonTail {
                        survival,
                        survival_error: survival * rounding + remainder,
                        m1,
                        m1_error: m1 * rounding + remainder,
                        m2,
                        m2_error: m2 * rounding + remainder,
                    });
                }
            }
        }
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
    /// Λ = laziness · max departure, laziness ≥ 1 (a larger Λ breaks the
    /// stalling of a periodic P; it changes no event rate).
    pub laziness: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TailRule {
    /// L = 0: V = G + s b exactly.
    Direct,
    Drop,
    Hold,
    /// The work stopped: the partial sum with its valid drop tail bound.
    Partial,
}

#[derive(Clone, Debug)]
pub(crate) struct NodeValue {
    pub seconds: f64,
    /// C V at this node, per row; meaningful only where available.
    pub values: Vec<f64>,
    /// Span bound on C V − (returned values): tail plus rounding plus input.
    pub span_error: f64,
    pub terms: usize,
    pub rule: TailRule,
}

impl NodeValue {
    pub(crate) fn within(&self, budget: f64) -> bool {
        self.span_error <= budget
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CenteredValues {
    pub available: Vec<bool>,
    pub anchor: usize,
    pub uniformization: f64,
    pub nodes: Vec<NodeValue>,
}

impl CenteredValues {
    /// Σ_j w_j V_j at one node for nonnegative weights summing to one
    /// over available rows.
    pub(crate) fn read(&self, node: usize, weights: &[(usize, f64)]) -> Result<f64> {
        let node = self.nodes.get(node).ok_or("unknown value node")?;
        let mut total = 0.0;
        let mut value = 0.0;
        for &(row, weight) in weights {
            if !self.available.get(row).copied().unwrap_or(false) {
                return Err(format!("Unknown: value of row {row} is unavailable"));
            }
            if !(weight.is_finite() && weight >= 0.0) {
                return Err("value read weight must be nonnegative".into());
            }
            total += weight;
            value += weight * node.values[row];
        }
        if (total - 1.0).abs() > 4.0 * EPS * weights.len().max(1) as f64 {
            return Err("value read weights do not sum to one".into());
        }
        Ok(value)
    }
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

/// The available sub-generator in compressed indices.
struct Available {
    index: Vec<usize>,
    position: Vec<Option<usize>>,
    row_start: Vec<usize>,
    column: Vec<usize>,
    rate: Vec<f64>,
    diagonal: Vec<f64>,
    longest_row: usize,
}

fn available(rows: &JointRows, terminal_available: Option<&[bool]>) -> Result<Available> {
    let n = rows.len();
    // Reverse reachability from every row that is not built.
    let mut predecessors = vec![Vec::new(); n];
    for i in 0..n {
        for entry in rows.row_start[i]..rows.row_start[i + 1] {
            predecessors[rows.column[entry]].push(i);
        }
    }
    let mut blocked = vec![false; n];
    let mut stack: Vec<usize> = (0..n)
        .filter(|&i| rows.status[i] != RowStatus::Built || terminal_available.is_some_and(|mask| !mask[i]))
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

/// One node's accumulation state.
struct NodeState {
    seconds: f64,
    tails: PoissonTails,
    value: Vec<f64>,
    /// Sup bound of the accumulation's own rounding and weight errors.
    accumulation: f64,
    /// Σ_k S(k) E_d(k): the increments' errors carried by the weights.
    carried: f64,
    input: f64,
    done: Option<NodeValue>,
}

/// Evaluate one segment at every node of its time strip.
pub(crate) fn evaluate(segment: &Segment<'_>, work: &mut dyn SolverWork) -> Result<CenteredValues> {
    let rows = segment.rows;
    rows.validate()?;
    let n = rows.len();
    if segment.terminal.len() != n
        || segment.terminal.iter().enumerate().any(|(i, value)| {
            !value.is_finite() && segment.terminal_available.is_none_or(|mask| mask[i])
        })
        || !(segment.terminal_span_error.is_finite() && segment.terminal_span_error >= 0.0)
        || !(segment.budget.is_finite() && segment.budget > 0.0)
        || !(segment.laziness.is_finite() && segment.laziness >= 1.0)
        || segment.nodes.is_empty()
        || segment.nodes.iter().any(|s| !(s.is_finite() && *s >= 0.0))
        || segment.nodes.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err("invalid value segment".into());
    }
    if segment.terminal_available.is_some_and(|mask| mask.len() != n) {
        return Err("invalid value segment terminal availability".into());
    }
    let sub = available(rows, segment.terminal_available)?;
    let d = sub.index.len();
    let anchor_compact = 0;
    let anchor = *sub.index.first().ok_or("Unknown: no row of the segment has a value")?;
    reserve_solver_items::<f64>(work, (6 + segment.nodes.len()) * d)?;
    let reward: Vec<f64> = sub.index.iter().map(|&i| rows.reward[i].midpoint()).collect();
    let reward_half = sub.index.iter()
        .map(|&i| (rows.reward[i].upper - rows.reward[i].lower) / 2.0)
        .fold(0.0_f64, f64::max) * (1.0 + 2.0 * EPS);
    let terminal: Vec<f64> = sub.index.iter().map(|&i| segment.terminal[i]).collect();
    if terminal.iter().any(|value| !value.is_finite()) {
        return Err("value segment terminal is not finite".into());
    }
    let center = |vector: &mut [f64]| {
        let base = vector[anchor_compact];
        for value in vector.iter_mut() {
            *value -= base;
        }
    };
    let mut centered_terminal = terminal.clone();
    center(&mut centered_terminal);
    let terminal_center_error = 2.0 * EPS * sup(&centered_terminal);
    let departure = sub.diagonal.iter().map(|value| -value).fold(0.0, f64::max);
    let expand = |values: &[f64]| -> Vec<f64> {
        let mut out = vec![0.0; n];
        for (compact, &i) in sub.index.iter().enumerate() {
            out[i] = values[compact];
        }
        out
    };
    let mut available_mask = vec![false; n];
    for &i in &sub.index {
        available_mask[i] = true;
    }
    if departure == 0.0 {
        // L = 0 on the available rows: V = G + s b.
        let nodes = segment.nodes.iter().map(|&seconds| {
            let mut values: Vec<f64> = terminal.iter().zip(&reward).map(|(g, b)| g + seconds * b).collect();
            center(&mut values);
            let rounding = 2.0 * 4.0 * EPS * (sup(&terminal) + seconds * sup(&reward));
            NodeValue {
                seconds,
                values: expand(&values),
                span_error: segment.terminal_span_error + 2.0 * seconds * reward_half + rounding,
                terms: 0,
                rule: TailRule::Direct,
            }
        }).collect();
        return Ok(CenteredValues { available: available_mask, anchor, uniformization: 0.0, nodes });
    }
    let uniform = segment.laziness * departure;
    // d₀ = C((L G + b)/Λ) with its per-row rounding bound.
    let row_gamma = gamma_bound(sub.longest_row + 3);
    let mut increment = vec![0.0; d];
    let mut first_error = 0.0_f64;
    for i in 0..d {
        let (start, end) = (sub.row_start[i], sub.row_start[i + 1]);
        let mut sum = sub.diagonal[i] * terminal[i] + reward[i];
        let mut magnitude = (sub.diagonal[i] * terminal[i]).abs() + reward[i].abs();
        for entry in start..end {
            sum += sub.rate[entry] * terminal[sub.column[entry]];
            magnitude += (sub.rate[entry] * terminal[sub.column[entry]]).abs();
        }
        increment[i] = sum / uniform;
        first_error = first_error.max((row_gamma * magnitude + EPS * sum.abs()) / uniform);
    }
    center(&mut increment);
    // Span of an error vector is at most twice its sup.
    let mut increment_error = 2.0 * (first_error + EPS * sup(&increment));
    let mut states: Vec<NodeState> = segment.nodes.iter().map(|&seconds| {
        Ok(NodeState {
            seconds,
            tails: PoissonTails::new(uniform * seconds)?,
            value: centered_terminal.clone(),
            accumulation: terminal_center_error / 2.0,
            carried: 0.0,
            input: segment.terminal_span_error + 2.0 * seconds * reward_half,
            done: None,
        })
    }).collect::<Result<_>>()?;
    let stay: Vec<f64> = sub.diagonal.iter().map(|value| 1.0 + value / uniform).collect();
    let matvec_gamma = gamma_bound(sub.longest_row + 2) + 2.0 * EPS;
    let mut next = vec![0.0; d];
    let mut terms = 0usize;
    let mut stopped = false;
    while states.iter().any(|state| state.done.is_none()) {
        match work.charge(sub.column.len() + d) {
            Ok(()) => {}
            Err(error) if solver_resource_exhausted(&error) => {
                stopped = true;
                break;
            }
            Err(error) => return Err(error),
        }
        for i in 0..d {
            let mut sum = stay[i] * increment[i];
            for entry in sub.row_start[i]..sub.row_start[i + 1] {
                sum += sub.rate[entry] / uniform * increment[sub.column[entry]];
            }
            next[i] = sum;
        }
        center(&mut next);
        let next_error = increment_error + 2.0 * (matvec_gamma * sup(&increment) + EPS * sup(&next));
        let increment_span = span(&increment);
        let change: Vec<f64> = next.iter().zip(&increment).map(|(a, b)| a - b).collect();
        let change_span = span(&change) * (1.0 + 2.0 * EPS);
        for state in states.iter_mut().filter(|state| state.done.is_none()) {
            let tail = state.tails.advance()?;
            let accumulated = 2.0 * state.accumulation + state.carried + state.input;
            let drop = tail.m1_upper() * (increment_span + increment_error);
            let hold = tail.m2_upper() / 2.0 * (change_span + next_error + increment_error);
            let hold_rounding = tail.m1_error * increment_span + tail.m1 * increment_error
                + 2.0 * 2.0 * EPS * (sup(&state.value) + tail.m1 * sup(&increment));
            if drop + accumulated <= segment.budget {
                state.done = Some(NodeValue {
                    seconds: state.seconds,
                    values: expand(&state.value),
                    span_error: (drop + accumulated) * (1.0 + 4.0 * EPS),
                    terms,
                    rule: TailRule::Drop,
                });
                continue;
            }
            if hold + hold_rounding + accumulated <= segment.budget {
                let mut values: Vec<f64> = state.value.iter().zip(&increment).map(|(v, d)| v + tail.m1 * d).collect();
                center(&mut values);
                state.done = Some(NodeValue {
                    seconds: state.seconds,
                    values: expand(&values),
                    span_error: (hold + hold_rounding + accumulated) * (1.0 + 4.0 * EPS),
                    terms,
                    rule: TailRule::Hold,
                });
                continue;
            }
            for (value, d) in state.value.iter_mut().zip(&increment) {
                *value += tail.survival * d;
            }
            state.accumulation += 2.0 * EPS * (sup(&state.value) + tail.survival * sup(&increment))
                + tail.survival_error * sup(&increment);
            state.carried += tail.survival * increment_error;
        }
        std::mem::swap(&mut increment, &mut next);
        increment_error = next_error;
        terms += 1;
    }
    let nodes = states.into_iter().map(|state| match state.done {
        Some(done) => Ok(done),
        None => {
            debug_assert!(stopped);
            // The valid drop tail of the partial sum at the current m.
            let mut tails = state.tails;
            let tail = tails.advance()?;
            let span_error = (tail.m1_upper() * (span(&increment) + increment_error)
                + 2.0 * state.accumulation + state.carried + state.input) * (1.0 + 4.0 * EPS);
            Ok(NodeValue { seconds: state.seconds, values: expand(&state.value), span_error, terms, rule: TailRule::Partial })
        }
    }).collect::<Result<_>>()?;
    Ok(CenteredValues { available: available_mask, anchor, uniformization: uniform, nodes })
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
        if successors.iter().any(|&(row, _)| !after.available.get(row).copied().unwrap_or(false)) {
            continue;
        }
        let mut sum = reward.midpoint();
        let mut magnitude = sum.abs();
        for &(row, weight) in successors {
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
/// of the segment. Returns ρ per available row and its rounding bound;
/// only a full-domain nonnegative residual proves improvement.
#[derive(Clone, Debug)]
pub(crate) struct ImprovementResidual {
    pub residual: Vec<f64>,
    pub error: Vec<f64>,
    /// Every row's residual is at least minus its error bound.
    pub proven: bool,
}

/// Only the rows marked `available` are compared (a closed subsystem of
/// both row sets: every successor of an available row is available); the
/// other rows have no value and no residual (NaN, error ∞).
pub(crate) fn improvement_residual(
    current: &JointRows, proposed: &JointRows, value: &[f64], value_span_error: f64, available: &[bool],
) -> Result<ImprovementResidual> {
    current.validate()?;
    proposed.validate()?;
    let n = current.len();
    if proposed.len() != n || value.len() != n || available.len() != n
        || (0..n).any(|i| available[i] && !value[i].is_finite())
        || !(value_span_error.is_finite() && value_span_error >= 0.0)
    {
        return Err("invalid improvement residual input".into());
    }
    if let Some(row) = (0..n).find(|&i| available[i] && (current.status[i] != RowStatus::Built || proposed.status[i] != RowStatus::Built)) {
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
    let mut residual = Vec::with_capacity(n);
    let mut error = Vec::with_capacity(n);
    for i in 0..n {
        if !available[i] {
            residual.push(f64::NAN);
            error.push(f64::INFINITY);
            continue;
        }
        let (new, new_rounding, new_departure) = apply(proposed, i);
        let (old, old_rounding, old_departure) = apply(current, i);
        let reward = proposed.reward[i].sub(current.reward[i])?;
        let value_part = new - old;
        let rho = reward.midpoint() + value_part;
        residual.push(rho);
        error.push((reward.width() / 2.0 + new_rounding + old_rounding
            + (new_departure + old_departure) * value_span_error
            + 4.0 * EPS * (reward.midpoint().abs() + value_part.abs())) * (1.0 + 4.0 * EPS));
    }
    let proven = (0..n).filter(|&i| available[i]).all(|i| residual[i] >= -error[i]);
    Ok(ImprovementResidual { residual, error, proven })
}

/// Linear interpolation inside one frozen segment between strip nodes Δs
/// apart: span error ≤ Δs² span(L(LG + b))/8 (V'' = e^{sL} L(LG + b) and
/// e^{sL} is span non-expansive); endpoint errors are added by the reader.
/// Over the `available` rows (closed: no available row reaches another).
pub(crate) fn interpolation_span_error(rows: &JointRows, terminal: &[f64], spacing: f64, available: &[bool]) -> Result<f64> {
    rows.validate()?;
    let n = rows.len();
    if terminal.len() != n || available.len() != n || !(spacing.is_finite() && spacing >= 0.0)
        || (0..n).any(|i| available[i] && (rows.status[i] != RowStatus::Built || !terminal[i].is_finite()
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
    let terminal: Vec<f64> = (0..n).map(|i| if available[i] { terminal[i] } else { 0.0 }).collect();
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
mod tests {
    use super::*;
    use crate::control::interval::Interval;
    use crate::control::kernel::generator::JointRows;
    use crate::control::reward::ValueVector;

    /// A JointRows from dense rates and point rewards.
    fn chain(rates: &[&[f64]], reward: &[f64]) -> JointRows {
        let n = rates.len();
        let mut rows = JointRows {
            row_start: vec![0],
            column: Vec::new(),
            rate: Vec::new(),
            diagonal: Vec::new(),
            reward: Vec::new(),
            components: Vec::new(),
            tilt: None,
            status: Vec::new(),
        };
        for i in 0..n {
            let mut departure = 0.0;
            for j in 0..n {
                if i != j && rates[i][j] > 0.0 {
                    rows.column.push(j);
                    rows.rate.push(rates[i][j]);
                    departure += rates[i][j];
                }
            }
            rows.row_start.push(rows.column.len());
            rows.diagonal.push(-departure);
            rows.reward.push(Interval::point(reward[i]));
            rows.components.push(ValueVector::zero());
            rows.status.push(RowStatus::Built);
        }
        rows
    }

    /// Dense reference: V(s) = e^{sL}G + ∫₀ˢ e^{uL} b du by a high-order
    /// Taylor series on the augmented system with fine sub-steps.
    fn reference(rows: &JointRows, terminal: &[f64], seconds: f64) -> Vec<f64> {
        let n = rows.len();
        let mut dense = vec![0.0; n * n];
        for i in 0..n {
            dense[i * n + i] = rows.diagonal[i];
            for entry in rows.row_start[i]..rows.row_start[i + 1] {
                dense[i * n + rows.column[entry]] = rows.rate[entry];
            }
        }
        let reward: Vec<f64> = rows.reward.iter().map(|r| r.midpoint()).collect();
        let departure = rows.diagonal.iter().map(|v| -v).fold(0.0, f64::max);
        let steps = ((seconds * departure * 4.0).ceil() as usize).max(1);
        let h = seconds / steps as f64;
        let mut value = terminal.to_vec();
        for _ in 0..steps {
            // y' = L y + b over h by Taylor to order 30.
            let mut term = value.clone();
            let mut derivative: Vec<f64> = (0..n).map(|i| (0..n).map(|j| dense[i * n + j] * term[j]).sum::<f64>() + reward[i]).collect();
            let mut next = value.clone();
            let mut factor = 1.0;
            for k in 1..40 {
                factor *= h / k as f64;
                for i in 0..n {
                    next[i] += factor * derivative[i];
                }
                term = derivative.clone();
                derivative = (0..n).map(|i| (0..n).map(|j| dense[i * n + j] * term[j]).sum::<f64>()).collect();
            }
            value = next;
        }
        value
    }

    fn centered(values: &[f64], anchor: usize) -> Vec<f64> {
        values.iter().map(|v| v - values[anchor]).collect()
    }

    fn check(rows: &JointRows, terminal: &[f64], nodes: &[f64], budget: f64, laziness: f64) -> CenteredValues {
        let segment = Segment { rows, terminal, terminal_span_error: 0.0, terminal_available: None, nodes, budget, laziness };
        let values = evaluate(&segment, &mut usize::MAX.clone()).unwrap();
        for node in &values.nodes {
            let exact = centered(&reference(rows, terminal, node.seconds), values.anchor);
            let error = span(&exact.iter().zip(&node.values).map(|(a, b)| a - b).collect::<Vec<_>>());
            assert!(error <= node.span_error + 1e-12, "s={} rule={:?} error={error} bound={}", node.seconds, node.rule, node.span_error);
            assert!(node.within(budget), "{node:?}");
        }
        values
    }

    /// §8 small chain L = [−λ λ; 0 0], G = (0, 1): V₀ − V₁ = −e^{−λs}
    /// (the fill probability 1 − e^{−λs} less one), short and long times.
    #[test]
    fn two_state_fill_chain_matches_the_closed_form() {
        let lambda = 2.5;
        let rows = chain(&[&[0.0, lambda], &[0.0, 0.0]], &[0.0, 0.0]);
        let nodes = [0.0, 0.01, 0.3, 1.0, 4.0, 400.0];
        let values = check(&rows, &[0.0, 1.0], &nodes, 1e-10, 1.0);
        for node in &values.nodes {
            let difference = node.values[1] - node.values[0];
            assert!((difference - (-lambda * node.seconds).exp()).abs() <= node.span_error + 1e-15, "{node:?}");
        }
        assert!(values.nodes.iter().any(|node| node.rule == TailRule::Drop));
        // Λs = 1000 at 400 s: a huge Poisson mean without underflow.
        assert!(values.nodes[5].span_error < 1e-10);
    }

    /// Constant reward on a real self-loop-free chain, a fast–slow mix, a
    /// non-symmetric chain and two closed classes with different gains
    /// (the hold tail keeps their different long-run rates).
    #[test]
    fn mixed_asymmetric_and_multi_class_chains_match_the_reference() {
        let fast_slow = chain(&[&[0.0, 50.0, 0.0], &[0.01, 0.0, 0.02], &[0.0, 3.0, 0.0]], &[1.0, -2.0, 0.5]);
        check(&fast_slow, &[0.0, 0.3, -0.1], &[0.05, 0.5, 2.0], 1e-8, 1.0);
        let asymmetric = chain(&[&[0.0, 1.0, 0.2], &[0.0, 0.0, 4.0], &[0.7, 0.0, 0.0]], &[0.3, 0.0, -1.0]);
        check(&asymmetric, &[1.0, 0.0, 2.0], &[0.1, 1.0, 10.0], 1e-9, 1.0);
        // Two closed classes {0,1} and {2,3} with gains 1 and −1.
        let classes = chain(
            &[&[0.0, 2.0, 0.0, 0.0], &[1.0, 0.0, 0.0, 0.0], &[0.0, 0.0, 0.0, 3.0], &[0.0, 0.0, 3.0, 0.0]],
            &[1.0, 1.0, -1.0, -1.0],
        );
        let values = check(&classes, &[0.0; 4], &[1.0, 20.0, 200.0], 1e-8, 1.0);
        // Different long-run gains: the increments tend to a nonzero
        // constant split, which only the hold tail closes early.
        assert!(values.nodes.iter().any(|node| node.rule == TailRule::Hold), "{:?}", values.nodes.iter().map(|n| n.rule).collect::<Vec<_>>());
        let last = &values.nodes[2];
        assert!((last.values[2] - last.values[0] + 400.0).abs() < 1e-6 + last.span_error);
    }

    /// A periodic P (two-state flip with Λ = departure) stalls the
    /// increments; the hold tail or a lazier Λ both meet the budget.
    #[test]
    fn periodic_chain_meets_the_budget_with_either_tail() {
        let rows = chain(&[&[0.0, 1.0], &[1.0, 0.0]], &[1.0, 0.0]);
        let values = check(&rows, &[0.0, 0.0], &[0.5, 3.0, 50.0], 1e-9, 1.0);
        assert!(values.nodes.iter().all(|node| node.rule != TailRule::Partial));
        check(&rows, &[0.0, 0.0], &[0.5, 3.0, 50.0], 1e-9, 2.0);
    }

    /// L = 0: V = G + s b exactly.
    #[test]
    fn zero_generator_is_direct() {
        let rows = chain(&[&[0.0, 0.0], &[0.0, 0.0]], &[1.0, 3.0]);
        let values = check(&rows, &[2.0, 0.0], &[0.0, 2.0], 1e-12, 1.0);
        assert_eq!(values.nodes[1].rule, TailRule::Direct);
        assert!((values.nodes[1].values[1] - 2.0).abs() < 1e-15);
    }

    struct Budget(usize);
    impl SolverWork for Budget {
        fn remaining(&self) -> usize { self.0 }
        fn charge(&mut self, amount: usize) -> Result<()> {
            if amount > self.0 {
                return Err("inventory solver budget exhausted: test".into());
            }
            self.0 -= amount;
            Ok(())
        }
        fn reserve(&mut self, _: usize) -> Result<()> { Ok(()) }
    }

    /// Out of work: the partial sum carries its valid drop tail bound,
    /// which still encloses the exact value.
    #[test]
    fn a_stopped_solve_keeps_a_valid_tail_bound() {
        let rows = chain(&[&[0.0, 1.0, 0.0], &[0.0, 0.0, 2.0], &[0.5, 0.0, 0.0]], &[1.0, 0.0, -1.0]);
        let terminal = [0.0, 1.0, 0.0];
        let segment = Segment { rows: &rows, terminal: &terminal, terminal_span_error: 0.0, terminal_available: None, nodes: &[5.0], budget: 1e-12, laziness: 1.0 };
        let values = evaluate(&segment, &mut Budget(5 * 6)).unwrap();
        let node = &values.nodes[0];
        assert_eq!(node.rule, TailRule::Partial);
        let exact = centered(&reference(&rows, &terminal, 5.0), values.anchor);
        let error = span(&exact.iter().zip(&node.values).map(|(a, b)| a - b).collect::<Vec<_>>());
        assert!(error <= node.span_error, "{error} {}", node.span_error);
        assert!(!node.within(1e-12));
    }

    /// A row that is not built makes exactly the rows reaching it
    /// unavailable; the closed rest is solved.
    #[test]
    fn unbuilt_rows_block_only_their_predecessors() {
        let mut rows = chain(&[&[0.0, 1.0, 0.0], &[0.0, 0.0, 0.0], &[0.0, 1.0, 0.0]], &[0.0, 1.0, 0.0]);
        rows.status[1] = RowStatus::Unbuilt;
        rows.row_start = vec![0, 1, 1, 2];
        let terminal = [0.0, 0.0, 0.0];
        let segment = Segment { rows: &rows, terminal: &terminal, terminal_span_error: 0.0, terminal_available: None, nodes: &[1.0], budget: 1e-9, laziness: 1.0 };
        let values = evaluate(&segment, &mut usize::MAX.clone());
        // Every row reaches row 1 here: no value at all.
        assert!(values.unwrap_err().starts_with("Unknown"));
        let independent = chain(&[&[0.0, 1.0, 0.0], &[0.0, 0.0, 0.0], &[0.0, 0.0, 0.0]], &[0.0, 0.0, 2.0]);
        let mut independent = independent;
        independent.status[0] = RowStatus::Missing("Unknown: test".into());
        independent.row_start = vec![0, 0, 0, 0];
        independent.column.clear();
        independent.rate.clear();
        independent.diagonal = vec![0.0; 3];
        let segment = Segment { rows: &independent, terminal: &terminal, terminal_span_error: 0.0, terminal_available: None, nodes: &[1.0], budget: 1e-9, laziness: 1.0 };
        let values = evaluate(&segment, &mut usize::MAX.clone()).unwrap();
        assert_eq!(values.available, vec![false, true, true]);
        assert!(values.read(0, &[(0, 1.0)]).unwrap_err().starts_with("Unknown"));
        assert!((values.read(0, &[(2, 1.0)]).unwrap() - values.read(0, &[(1, 1.0)]).unwrap() - 2.0).abs() < 1e-12);
    }

    /// Poisson tails against direct summation, including both moment
    /// identities across the mean and a huge mean.
    #[test]
    fn poisson_tails_match_direct_sums() {
        for mean in [0.3, 4.0, 37.5, 2_000.0] {
            let mut tails = PoissonTails::new(mean).unwrap();
            let limit = (mean + 12.0 * mean.sqrt() + 40.0) as u64;
            let pmf: Vec<f64> = (0..limit + 200).map(|k| poisson_pmf(k, mean).0).collect();
            for m in 0..limit {
                let tail = tails.advance().unwrap();
                let (mut s, mut m1, mut m2) = (0.0, 0.0, 0.0);
                for (j, p) in pmf.iter().enumerate().skip(m as usize + 1) {
                    let offset = (j as u64 - m) as f64;
                    s += p;
                    m1 += offset * p;
                    m2 += offset * (offset - 1.0) * p;
                }
                let scale = 1e-9 * (1.0 + mean * mean);
                assert!((tail.survival - s).abs() <= tail.survival_error + 1e-12 * (1.0 + mean), "{mean} {m} {} {s}", tail.survival);
                assert!((tail.m1 - m1).abs() <= tail.m1_error + scale, "{mean} {m} {} {m1}", tail.m1);
                assert!((tail.m2 - m2).abs() <= tail.m2_error + scale * mean, "{mean} {m} {} {m2}", tail.m2);
            }
        }
        let mut huge = PoissonTails::new(1e6).unwrap();
        let first = huge.advance().unwrap();
        assert!((first.m1 - 1e6).abs() / 1e6 < 1e-9 && first.m1_error.is_finite());
    }

    /// Two segments joined by a Funding jump: the backward chain equals
    /// the dense reference of the same piecewise problem, the jump reward
    /// is counted once, and an unavailable successor blocks exactly the
    /// rows that jump into it.
    #[test]
    fn a_calendar_jump_joins_two_segments() {
        let late = chain(&[&[0.0, 1.5], &[0.4, 0.0]], &[0.2, -0.1]);
        let early = chain(&[&[0.0, 0.7], &[2.0, 0.0]], &[0.0, 0.3]);
        let terminal = [0.0, 1.0];
        let late_values = check(&late, &terminal, &[2.0], 1e-11, 1.0);
        let reward = [Interval::point(-0.05), Interval::point(0.05)];
        let successors = vec![vec![(0, 0.75), (1, 0.25)], vec![(1, 1.0)]];
        let at_jump = calendar_jump(&late_values, 0, &CalendarJump { reward: &reward, successors: &successors }).unwrap();
        assert_eq!(at_jump.available, vec![true, true]);
        let segment = Segment {
            rows: &early, terminal: &at_jump.values, terminal_span_error: at_jump.span_error,
            terminal_available: Some(&at_jump.available), nodes: &[1.0], budget: 1e-10, laziness: 1.0,
        };
        let early_values = evaluate(&segment, &mut usize::MAX.clone()).unwrap();
        // Dense reference with the uncentered late values.
        let late_exact = reference(&late, &terminal, 2.0);
        let jumped = [-0.05 + 0.75 * late_exact[0] + 0.25 * late_exact[1], 0.05 + late_exact[1]];
        let exact = centered(&reference(&early, &jumped, 1.0), 0);
        let node = &early_values.nodes[0];
        let error = span(&exact.iter().zip(&node.values).map(|(a, b)| a - b).collect::<Vec<_>>());
        assert!(error <= node.span_error, "{error} {}", node.span_error);
        // Row 1 of the late segment unavailable: both pre-jump rows reach it.
        let mut blocked = late_values.clone();
        blocked.available[1] = false;
        let at_jump = calendar_jump(&blocked, 0, &CalendarJump { reward: &reward, successors: &successors }).unwrap();
        assert_eq!(at_jump.available, vec![false, false]);
        let only_first = vec![vec![(0, 1.0)], vec![(1, 1.0)]];
        let at_jump = calendar_jump(&blocked, 0, &CalendarJump { reward: &reward, successors: &only_first }).unwrap();
        assert_eq!(at_jump.available, vec![true, false]);
        let segment = Segment {
            rows: &early, terminal: &at_jump.values, terminal_span_error: at_jump.span_error,
            terminal_available: Some(&at_jump.available), nodes: &[1.0], budget: 1e-10, laziness: 1.0,
        };
        // Row 0 reaches row 1 in the early segment: nothing has a value.
        assert!(evaluate(&segment, &mut usize::MAX.clone()).unwrap_err().starts_with("Unknown"));
    }

    /// A proposal whose residual is nonnegative everywhere improves V at
    /// every horizon (checked against the reference); a proposal that
    /// helps one state and hurts another is not proven.
    #[test]
    fn a_nonnegative_improvement_residual_proves_improvement() {
        let current = chain(&[&[0.0, 1.0, 0.0], &[0.0, 0.0, 1.0], &[1.0, 0.0, 0.0]], &[0.0, 0.0, 0.0]);
        let terminal = [0.0, 0.0, 1.0];
        let s = 2.0;
        let value = reference(&current, &terminal, s);
        // Better: a direct move from 0 to 2 at extra rate, and more reward at 1.
        let better = chain(&[&[0.0, 1.0, 0.5], &[0.0, 0.0, 1.0], &[1.0, 0.0, 0.0]], &[0.0, 0.1, 0.0]);
        let all = vec![true; value.len()];
        let check_better = improvement_residual(&current, &better, &value, 0.0, &all).unwrap();
        assert!(check_better.proven, "{check_better:?}");
        for horizon in [0.5, 1.0, 2.0] {
            let old = reference(&current, &terminal, horizon);
            let new = reference(&better, &terminal, horizon);
            assert!(old.iter().zip(&new).all(|(a, b)| b >= &(a - 1e-12)));
        }
        let mixed = chain(&[&[0.0, 1.0, 0.5], &[0.0, 0.0, 1.0], &[1.0, 0.0, 0.0]], &[0.0, -0.5, 0.0]);
        assert!(!improvement_residual(&current, &mixed, &value, 0.0, &all).unwrap().proven);
    }

    #[test]
    fn action_error_uses_the_weight_difference() {
        let error = action_difference_error(&[(0, 0.5), (1, 0.5)], &[(0, 1.0)], 0.02, 0.001).unwrap();
        assert!((error - (1.0 * 0.02 / 2.0 + 0.001)).abs() < 1e-15);
    }

    #[test]
    fn interpolation_bound_encloses_the_midpoint_error() {
        let rows = chain(&[&[0.0, 2.0], &[0.5, 0.0]], &[1.0, -1.0]);
        let terminal = [0.0, 3.0];
        let (a, b) = (1.0, 1.5);
        let bound = interpolation_span_error(&rows, &terminal, b - a, &vec![true; terminal.len()]).unwrap();
        let (va, vb, vm) = (reference(&rows, &terminal, a), reference(&rows, &terminal, b), reference(&rows, &terminal, 1.25));
        let interpolated: Vec<f64> = va.iter().zip(&vb).map(|(x, y)| (x + y) / 2.0).collect();
        let error = span(&vm.iter().zip(&interpolated).map(|(x, y)| x - y).collect::<Vec<_>>());
        assert!(error <= bound, "{error} {bound}");
    }
}
