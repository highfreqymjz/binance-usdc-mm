//! Finite-horizon HJB-QVI on a continuous information-state domain.
//! Monotone Markov-chain approximation of drift/diffusion, nonlocal jump and
//! intervention operators. Inventory, order/FSM and resource modes stay discrete.
//! A grid solution is an approximation; unbounded-domain and model errors are
//! never inferred from a small algebraic residual.
use crate::Result;
use serde::{Deserialize, Serialize};

pub mod cell_enclosure;

/// Error of an interpolation at a finite state outside the mesh range.
pub const OUTSIDE_SUPPORT: &str = "continuous state outside value support";
/// Error of a value lookup at a time outside the released slices.
pub const TIME_OUTSIDE_SUPPORT: &str = "time outside value support";
/// Error of a value lookup at a state the released risk resources exclude.
pub const RISK_OUTSIDE_SUPPORT: &str = "state outside risk-feasible value support";
/// Error of a time interpolation between slices one of which is unsupported.
pub const CROSSES_UNSUPPORTED: &str = "time interpolation crosses infeasible value support";
/// Whether `error` says only that a finite (time, state) lies outside the
/// value's support: the value there is unknown, which callers may treat as
/// unsupported. Exact classification of the four support errors; every
/// other error (a non-finite state included) is a fault.
pub fn outside_value_support(error: &str) -> bool {
    matches!(
        error,
        OUTSIDE_SUPPORT | TIME_OUTSIDE_SUPPORT | RISK_OUTSIDE_SUPPORT | CROSSES_UNSUPPORTED
    )
}
/// Exhausting computation resources does not falsify a model or remove an
/// otherwise legal action. Callers classify this separately from model faults.
pub const COMPUTE_DEADLINE: &str = "sparse Bellman compute capacity/deadline exceeded";
/// A capacity/deadline refusal. Sites may append ": <where>" so an operator
/// can tell which capacity was exhausted; the semantics are the same.
pub fn compute_deadline(error: &str) -> bool {
    error
        .strip_prefix(COMPUTE_DEADLINE)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(": "))
}
pub type SparseIndex = std::collections::BTreeMap<(u64, Vec<u8>), usize>;
pub fn sparse_key<S: Serialize>(time: f64, state: &S) -> Result<(u64, Vec<u8>)> {
    if !time.is_finite() {
        return Err(NON_FINITE_STATE.into());
    }
    Ok((
        time.to_bits(),
        serde_json::to_vec(state).map_err(|e| e.to_string())?,
    ))
}
/// Error of an interpolation at a NaN or infinite coordinate: a numerical
/// fault, never an action that is merely unavailable.
pub const NON_FINITE_STATE: &str = "non-finite continuous state";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Domain {
    pub axes: Vec<Vec<f64>>,
    pub modes: usize,
    #[serde(default)]
    pub simplex_prefix: usize,
    pub maximum_nodes: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub mode: usize,
    pub coordinates: Vec<f64>,
}
/// A Bellman state is the complete observable information state, including
/// its joint hidden posterior. Each outcome must already condition/merge all
/// hidden branches with the same locally observable result. Maximizing per
/// physical branch would grant information the controller does not have.
pub trait SparseInformationModel {
    type State: Clone + Serialize;
    fn version(&self) -> Result<String>;
    /// Exact sufficient state identity for value lookup. An implementation
    /// may omit provenance only after establishing it does not change its
    /// future operators or legal actions; this is never a distance metric.
    fn state_key(&self, time: f64, state: &Self::State) -> Result<(u64, Vec<u8>)> {
        sparse_key(time, state)
    }
    fn validate_state(&self, time: f64, state: &Self::State) -> Result<()>;
    fn terminal(&self, time: f64, state: &Self::State) -> Result<SparseTerminal>;
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        state: &Self::State,
    ) -> Result<Vec<SparseAction<Self::State>>>;
    /// A zero-time impulse must strictly decrease this durable resource rank.
    /// A certified value enclosure for a state the solver will not expand
    /// (node or depth budget exhausted): every admissible policy's value
    /// from (time, state) lies in [value − error, value + error]. None: the
    /// budget is a hard ComputeDeadline, as before.
    fn budget_leaf(&self, _time: f64, _state: &Self::State) -> Result<Option<SparseTerminal>> {
        Ok(None)
    }
    /// Whether `action` belongs to the restricted policy tracked on the same
    /// graph. None (the default): no restricted value is computed.
    fn restricted_allows(
        &self,
        _time: f64,
        _state: &Self::State,
        _action: &str,
    ) -> Result<Option<bool>> {
        Ok(None)
    }
    fn intervention_rank(&self, _state: &Self::State) -> Result<u64> {
        Ok(0)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseTerminal {
    pub value: f64,
    /// Conditional two-sided error under the supplied kernel/exit contract.
    /// None remains unknown. This is not statistical or market qualification.
    pub error: Option<f64>,
}
#[derive(Debug, Clone)]
pub struct SparseOutcome<S> {
    pub probability: f64,
    pub duration: f64,
    pub state: S,
    pub reward: f64,
}
#[derive(Debug, Clone)]
pub struct SparseAction<S> {
    pub id: String,
    pub outcomes: Vec<SparseOutcome<S>>,
    /// A proved conditional operator-error bound for this state/action and
    /// continuation function class, supplied by the kernel. That class must
    /// include both optimized and fixed-policy continuations for the bounds
    /// exposed by the sparse solver. Missing proof is represented by None.
    pub local_error: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseOptions {
    pub end: f64,
    pub maximum_states: usize,
    pub maximum_actions: usize,
    pub maximum_outcomes: usize,
    pub maximum_depth: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseActionValue {
    pub id: String,
    pub value: f64,
    pub error: Option<f64>,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    /// Error for this action followed by the graph's recorded choices.
    /// Missing error on a competing action affects the optimum enclosure,
    /// while certification of the recorded policy uses only its own edges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_error: Option<f64>,
    /// Upper bound on expected reviews under the worst subsequent legal policy,
    /// using the exact normalization of the supplied floating weights.
    pub maximum_expected_reviews: f64,
    pub successors: Vec<usize>,
}
// Not consumed by any production decision path yet: the online gate still
// refuses new risk (`OnlineContinuationUnbound`). Built for its checks only.
#[cfg(test)]
impl SparseActionValue {
    pub(crate) fn executable_policy_lower(&self) -> Option<f64> {
        let error = sparse_error(self.policy_error).ok()??;
        finite((self.value - error).next_down()).ok()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseNode<S> {
    pub time: f64,
    pub state: S,
    pub value: f64,
    pub error: Option<f64>,
    pub choice: Option<String>,
    pub actions: Vec<SparseActionValue>,
    pub maximum_expected_reviews: f64,
    /// Value of the restricted policy (only the actions the model's
    /// `restricted_allows` admits, followed by the restricted policy) on the
    /// SAME graph (#110: shared Full/Restricted solve). None when the model
    /// does not track it or no admitted action exists here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restricted: Option<SparseRestricted>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseRestricted {
    pub value: f64,
    pub error: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseSolution<S> {
    pub model_version: String,
    pub start: f64,
    pub end: f64,
    pub root: usize,
    pub nodes: Vec<SparseNode<S>>,
}

/// Exact dynamic programming on the supplied finite observable transition
/// graph; no convex interpolation and no hidden-state-specific maximization.
/// Different action/outcome holding times are evaluated at their own times.
/// Error recursion is epsilon(s,a) + E[B(next)] followed by the legal-action
/// maximum: it is the random-step expected accumulated Bellman error, not a
/// deterministic horizon/review ratio. Continuous-event quadrature and kernel
/// compression must supply their own conditional local errors.
///
/// Only reachable states are materialized. Exhausting a declared capacity
/// returns an explicit error without discarding actions, lots or outcomes.
pub fn solve_sparse<M: SparseInformationModel>(
    model: &M,
    start: f64,
    initial: &M::State,
    options: &SparseOptions,
) -> Result<SparseSolution<M::State>> {
    solve_sparse_domain(model, &[(start, initial.clone())], options)
}
/// Build one shared closed support from several observable seeds, preserving
/// all legal actions. This lets full/restricted/gated continuations cover
/// exactly the same posterior nodes without rebuilding each root separately.
pub fn solve_sparse_domain<M: SparseInformationModel>(
    model: &M,
    seeds: &[(f64, M::State)],
    options: &SparseOptions,
) -> Result<SparseSolution<M::State>> {
    let start = seeds
        .iter()
        .map(|(t, _)| *t)
        .min_by(f64::total_cmp)
        .ok_or("empty sparse continuation seed domain")?;
    if !start.is_finite()
        || !options.end.is_finite()
        || start > options.end
        || !(options.end - start).is_finite()
        || options.maximum_states == 0
        || options.maximum_actions == 0
        || options.maximum_outcomes == 0
        || options.maximum_depth == 0
    {
        return Err("invalid sparse Bellman horizon/capacity".into());
    }
    let model_version = model.version()?;
    if model_version.is_empty() {
        return Err("empty sparse model identity".into());
    }
    let mut builder = SparseBuilder {
        model,
        options,
        nodes: Vec::new(),
        depths: Vec::new(),
        memo: std::collections::BTreeMap::new(),
    };
    let mut root = None;
    for (time, initial) in seeds {
        if !time.is_finite() || *time < start || *time > options.end {
            return Err("sparse seed outside fixed horizon".into());
        }
        let index = builder.visit(*time, initial, 0)?;
        if *time == start && root.is_none() {
            root = Some(index);
        }
    }
    let root = root.ok_or("missing sparse root")?;
    let nodes = builder
        .nodes
        .into_iter()
        .map(|node| node.ok_or_else(|| "unfinished sparse Bellman node".to_owned()))
        .collect::<Result<_>>()?;
    Ok(SparseSolution {
        model_version,
        start,
        end: options.end,
        root,
        nodes,
    })
}
/// Validate a reusable, closed finite observable-state domain against the
/// actual immutable kernel. Every action and successor is regenerated; the
/// optimum and recorded-policy errors, values and review counts are recomputed.
/// This does not certify the online `restricted` by-product or open budget
/// leaves. A None operator error remains unknown.
pub fn validate_sparse<M: SparseInformationModel>(
    model: &M,
    solution: &SparseSolution<M::State>,
    options: &SparseOptions,
) -> Result<SparseIndex> {
    if solution.model_version.is_empty()
        || solution.model_version != model.version()?
        || solution.end != options.end
        || !solution.start.is_finite()
        || !solution.end.is_finite()
        || solution.start > solution.end
        || solution.root >= solution.nodes.len()
        || !(solution.end - solution.start).is_finite()
        || options.maximum_states == 0
        || options.maximum_actions == 0
        || options.maximum_outcomes == 0
        || options.maximum_depth == 0
    {
        return Err("sparse continuation model, horizon or root mismatch".into());
    }
    if solution.nodes.len() > options.maximum_states {
        return Err(COMPUTE_DEADLINE.into());
    }
    let mut index = SparseIndex::new();
    let mut order = Vec::with_capacity(solution.nodes.len());
    for (i, node) in solution.nodes.iter().enumerate() {
        if !node.time.is_finite() || node.time < solution.start || node.time > solution.end {
            return Err("sparse continuation node outside fixed horizon".into());
        }
        model.validate_state(node.time, &node.state)?;
        if index
            .insert(model.state_key(node.time, &node.state)?, i)
            .is_some()
        {
            return Err("duplicate sparse continuation state".into());
        }
        let rank = if node.time == solution.end {
            0 // Terminal rank is not needed by the solver either.
        } else {
            model.intervention_rank(&node.state)?
        };
        order.push((i, node.time, rank));
    }
    if solution.nodes[solution.root].time != solution.start {
        return Err("sparse continuation root time mismatch".into());
    }
    // Check successors before consumers. Finite time comparison must treat
    // -0 and +0 as the same instant, so rank orders impulses between them.
    order.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap().then_with(|| a.2.cmp(&b.2)));
    let mut depths = vec![None::<usize>; solution.nodes.len()];
    for (i, _, rank) in order {
        let node = &solution.nodes[i];
        let mut depth = 0;
        let mut values = Vec::new();
        let (value, error, choice, reviews) = if node.time == solution.end {
            let terminal = model.terminal(node.time, &node.state)?;
            (terminal.value, terminal.error, None, 0.0)
        } else {
            let actions = model.actions(node.time, solution.end - node.time, &node.state)?;
            if actions.len() > options.maximum_actions {
                return Err(COMPUTE_DEADLINE.into());
            }
            let mut ids = std::collections::BTreeSet::new();
            values.reserve(actions.len());
            for action in actions {
                if action.outcomes.len() > options.maximum_outcomes {
                    return Err(COMPUTE_DEADLINE.into());
                }
                if action.id.is_empty() || !ids.insert(action.id.clone()) {
                    return Err("invalid sparse continuation action".into());
                }
                let weights = SparseWeights::new(&action.outcomes)?;
                let mut accumulation = SparseActionAccumulator::new(action.local_error)?;
                for outcome in action.outcomes {
                    if outcome.probability == 0.0 {
                        continue;
                    }
                    let time =
                        sparse_successor_time(model, node.time, solution.end, rank, &outcome)?;
                    let next = *index.get(&model.state_key(time, &outcome.state)?).ok_or(
                        "sparse continuation domain is not closed under its legal actions",
                    )?;
                    let child = &solution.nodes[next];
                    let child_depth = depths[next]
                        .filter(|_| child.time == time)
                        .ok_or("sparse continuation violates causal time/rank")?;
                    depth = depth.max(child_depth.checked_add(1).ok_or(COMPUTE_DEADLINE)?);
                    if depth > options.maximum_depth {
                        return Err(COMPUTE_DEADLINE.into());
                    }
                    accumulation.push(
                        weights.mass(outcome.probability),
                        outcome.reward,
                        child,
                        solution.end,
                        next,
                    )?;
                }
                values.push(accumulation.finish(action.id)?);
            }
            let (best, error, reviews) = sparse_maximum(&values)?;
            (best.value, error, Some(best.id.as_str()), reviews)
        };
        finite(value)?;
        sparse_interval(value, error)?;
        // Compare typed values (including the sign of zero). JSON maps
        // nonfinite Some(f64) to null, which can alias an unknown error.
        if node.value.to_bits() != value.to_bits()
            || !sparse_same_bound(node.error, error)
            || node.choice.as_deref() != choice
            || node.maximum_expected_reviews.to_bits() != reviews.to_bits()
            || node.actions.len() != values.len()
            || !node.actions.iter().zip(&values).all(|(a, b)| {
                a.id == b.id
                    && a.value.to_bits() == b.value.to_bits()
                    && sparse_same_bound(a.error, b.error)
                    && sparse_same_bound(a.lower, b.lower)
                    && sparse_same_bound(a.upper, b.upper)
                    && sparse_same_bound(a.policy_error, b.policy_error)
                    && a.maximum_expected_reviews.to_bits() == b.maximum_expected_reviews.to_bits()
                    && a.successors == b.successors
            })
        {
            return Err("sparse continuation Bellman values or certificates mismatch".into());
        }
        depths[i] = Some(depth);
    }
    Ok(index)
}

fn sparse_same_bound(a: Option<f64>, b: Option<f64>) -> bool {
    a.map(f64::to_bits) == b.map(f64::to_bits)
}

fn sparse_successor_time<M: SparseInformationModel>(
    model: &M,
    now: f64,
    end: f64,
    rank: u64,
    outcome: &SparseOutcome<M::State>,
) -> Result<f64> {
    let time = now + outcome.duration;
    if !time.is_finite()
        || time > end
        || (outcome.duration > 0.0 && time <= now)
        || (outcome.duration == 0.0 && model.intervention_rank(&outcome.state)? >= rank)
    {
        return Err("sparse outcome violates fixed horizon or impulse rank".into());
    }
    Ok(time)
}

fn sparse_maximum(actions: &[SparseActionValue]) -> Result<(&SparseActionValue, Option<f64>, f64)> {
    let best = actions
        .iter()
        .max_by(|a, b| a.value.total_cmp(&b.value).then_with(|| b.id.cmp(&a.id)))
        .ok_or("missing sparse maximum")?;
    let error = actions
        .iter()
        .try_fold(0.0_f64, |bound, action| action.error.map(|e| bound.max(e)));
    let reviews = actions
        .iter()
        .map(|a| a.maximum_expected_reviews)
        .fold(0.0, f64::max);
    Ok((best, error, reviews))
}

struct SparseBuilder<'a, M: SparseInformationModel> {
    model: &'a M,
    options: &'a SparseOptions,
    nodes: Vec<Option<SparseNode<M::State>>>,
    /// Longest remaining causal path from an already solved node.
    depths: Vec<usize>,
    memo: std::collections::BTreeMap<(u64, Vec<u8>), usize>,
}
fn sparse_error(error: Option<f64>) -> Result<Option<f64>> {
    if error.is_some_and(|value| !value.is_finite() || value < 0.0) {
        return Err("invalid conditional sparse Bellman error".into());
    }
    Ok(error)
}
/// The nominal weights preserve the point solver's arithmetic. The bounds
/// enclose normalization by the exact sum of the represented binary weights,
/// not a missing probability branch or an error in the physical kernel.
struct SparseWeights {
    sum: f64,
    lower: f64,
    upper: f64,
}
#[derive(Clone, Copy)]
struct SparseMass {
    nominal: f64,
    bounds: cell_enclosure::Interval,
}
impl SparseWeights {
    fn new<S>(outcomes: &[SparseOutcome<S>]) -> Result<Self> {
        let mut row = Self {
            sum: 0.0,
            lower: 0.0,
            upper: 0.0,
        };
        for outcome in outcomes {
            let weight = outcome.probability;
            if !weight.is_finite()
                || weight < 0.0
                || !outcome.duration.is_finite()
                || outcome.duration < 0.0
                || !outcome.reward.is_finite()
            {
                return Err("invalid sparse outcome".into());
            }
            row.sum += weight;
            row.lower = sparse_nonnegative_sum(row.lower, weight, false)?;
            row.upper = sparse_nonnegative_sum(row.upper, weight, true)?;
        }
        if !row.sum.is_finite() || (row.sum - 1.0).abs() > 1e-12 || row.lower <= 0.0 {
            return Err("sparse observable outcomes do not conserve probability".into());
        }
        Ok(row)
    }

    fn mass(&self, weight: f64) -> SparseMass {
        let (lower, upper) = if weight == self.lower && weight == self.upper {
            (1.0, 1.0)
        } else {
            let lower = if self.upper == 1.0 {
                weight
            } else {
                (weight / self.upper).next_down().max(0.0)
            };
            let upper = if self.lower == 1.0 {
                weight
            } else {
                (weight / self.lower).next_up().min(1.0)
            };
            (lower, upper)
        };
        SparseMass {
            nominal: weight / self.sum,
            bounds: cell_enclosure::Interval { lower, upper },
        }
    }
}

/// Point update and the distance to the corresponding exact normalized step.
/// The interval product uses both weight endpoints for signed continuation
/// values. The propagated absolute error instead always uses the upper weight.
struct SparseBellmanStep {
    value: f64,
    roundoff: Result<f64>,
}
impl SparseBellmanStep {
    fn new(
        previous: f64,
        mass: SparseMass,
        reward: f64,
        child: f64,
        certify: bool,
    ) -> Result<Self> {
        let addition = finite(reward + child)?;
        let product = finite(mass.nominal * addition)?;
        let value = finite(previous + product)?;
        let roundoff = if certify {
            use cell_enclosure::Interval;
            let point = Interval::point;
            point(reward)
                .add(point(child))
                .and_then(|addition| mass.bounds.mul(addition))
                .and_then(|product| point(previous).add(product))
                .and_then(|exact| point(value).sub(exact))
                .map(|distance| distance.lower.abs().max(distance.upper.abs()))
        } else {
            Ok(0.0)
        };
        Ok(Self { value, roundoff })
    }

    fn propagate(
        &self,
        local: Option<f64>,
        future: Option<f64>,
        mass: SparseMass,
    ) -> Result<Option<f64>> {
        let (Some(local), Some(future)) = (local, future) else {
            return Ok(None);
        };
        let roundoff = *self.roundoff.as_ref().map_err(Clone::clone)?;
        let propagated = sparse_nonnegative_product_upper(mass.bounds.upper, future)?;
        let error = sparse_nonnegative_sum(local, propagated, true)?;
        Ok(Some(sparse_nonnegative_sum(error, roundoff, true)?))
    }
}

struct SparseActionAccumulator {
    value: f64,
    error: Option<f64>,
    policy_error: Option<f64>,
    reviews: f64,
    successors: Vec<usize>,
}
impl SparseActionAccumulator {
    fn new(local_error: Option<f64>) -> Result<Self> {
        let error = sparse_error(local_error)?;
        Ok(Self {
            value: 0.0,
            error,
            policy_error: error,
            reviews: 1.0,
            successors: Vec::new(),
        })
    }

    fn push<S>(
        &mut self,
        mass: SparseMass,
        reward: f64,
        child: &SparseNode<S>,
        end: f64,
        next: usize,
    ) -> Result<()> {
        let child_policy_error = if self.policy_error.is_none() {
            None
        } else if let Some(choice) = &child.choice {
            child
                .actions
                .iter()
                .find(|a| &a.id == choice)
                .and_then(|a| a.policy_error)
        } else if child.time == end {
            child.error
        } else {
            // An unexpanded budget leaf bounds value, not a recorded continuation.
            None
        };
        let step = SparseBellmanStep::new(
            self.value,
            mass,
            reward,
            child.value,
            (self.error.is_some() && child.error.is_some()) || child_policy_error.is_some(),
        )?;
        self.value = step.value;
        self.error = step.propagate(self.error, child.error, mass)?;
        // An unrepresentable optional policy error must not become a bound.
        self.policy_error = step
            .propagate(self.policy_error, child_policy_error, mass)
            .unwrap_or(None);
        let future_reviews =
            sparse_nonnegative_product_upper(mass.bounds.upper, child.maximum_expected_reviews)?;
        self.reviews = sparse_nonnegative_sum(self.reviews, future_reviews, true)?;
        self.successors.push(next);
        Ok(())
    }

    fn finish(self, id: String) -> Result<SparseActionValue> {
        let (lower, upper) = sparse_interval(self.value, self.error)?;
        Ok(SparseActionValue {
            id,
            value: self.value,
            error: self.error,
            lower,
            upper,
            policy_error: self.policy_error,
            maximum_expected_reviews: self.reviews,
            successors: self.successors,
        })
    }
}
fn sparse_interval(value: f64, error: Option<f64>) -> Result<(Option<f64>, Option<f64>)> {
    match sparse_error(error)? {
        Some(error) => Ok((
            Some(finite(finite(value - error)?.next_down())?),
            Some(finite(finite(value + error)?.next_up())?),
        )),
        None => Ok((None, None)),
    }
}
/// Directed nonnegative addition without inflating an exactly represented sum.
/// With large=max(a,b), sum-large is exact by Sterbenz's lemma: both lie
/// within a factor of two. Comparing that difference with small determines
/// the rounding direction, including subnormal operands.
fn sparse_nonnegative_sum(a: f64, b: f64, upward: bool) -> Result<f64> {
    if !a.is_finite() || !b.is_finite() || a < 0.0 || b < 0.0 {
        return Err("invalid nonnegative sparse accumulation".into());
    }
    let sum = finite(a + b)?;
    let remainder = sum - a.max(b);
    let small = a.min(b);
    finite(if upward && remainder < small {
        sum.next_up()
    } else if !upward && remainder > small {
        sum.next_down()
    } else {
        sum
    })
}
/// Upper bound for a nonnegative product, preserving exact zero and identity.
fn sparse_nonnegative_product_upper(a: f64, b: f64) -> Result<f64> {
    if a == 0.0 || b == 0.0 {
        Ok(0.0)
    } else if a == 1.0 {
        Ok(b)
    } else if b == 1.0 {
        Ok(a)
    } else {
        finite(finite(a * b)?.next_up())
    }
}
struct SparseFrame<S> {
    index: usize,
    time: f64,
    state: S,
    depth: usize,
    rank: u64,
    remaining: std::vec::IntoIter<SparseAction<S>>,
    current: Option<SparseEvaluation<S>>,
    values: Vec<SparseActionValue>,
    /// Restricted value of each evaluated action, parallel to `values`.
    restricted_values: Vec<Option<SparseRestricted>>,
    tracks_restricted: bool,
}
struct SparseEvaluation<S> {
    /// Restricted accumulator when the action is admitted; None otherwise,
    /// or once a successor has no restricted value.
    restricted: Option<SparseRestricted>,
    action: SparseAction<S>,
    weights: SparseWeights,
    outcome: usize,
    accumulation: SparseActionAccumulator,
}
impl<M: SparseInformationModel> SparseBuilder<'_, M> {
    fn begin(
        &mut self,
        time: f64,
        state: &M::State,
        depth: usize,
    ) -> Result<(usize, Option<SparseFrame<M::State>>)> {
        self.model.validate_state(time, state)?;
        let key = self.model.state_key(time, state)?;
        // Anytime: a state past the node or depth budget becomes a leaf with
        // the model's certified enclosure instead of failing the decision.
        // At depth == maximum_depth the leaf keeps its parent within the
        // causal depth bound checked when the parent finishes.
        let over =
            depth > self.options.maximum_depth || self.nodes.len() >= self.options.maximum_states;
        let leaf = if (over || depth == self.options.maximum_depth)
            && time < self.options.end
            && !self.memo.contains_key(&key)
        {
            self.model.budget_leaf(time, state)?
        } else {
            None
        };
        if over && leaf.is_none() && !self.memo.contains_key(&key) {
            return Err(COMPUTE_DEADLINE.into());
        }
        if let Some(leaf) = leaf {
            finite(leaf.value)?;
            sparse_interval(leaf.value, leaf.error)?;
            let error = sparse_error(leaf.error)?;
            let index = self.nodes.len();
            self.memo.insert(key, index);
            self.depths.push(0);
            self.nodes.push(Some(SparseNode {
                time,
                state: state.clone(),
                value: leaf.value,
                error,
                choice: None,
                actions: Vec::new(),
                maximum_expected_reviews: 0.0,
                restricted: Some(SparseRestricted {
                    value: leaf.value,
                    error,
                }),
            }));
            return Ok((index, None));
        }
        if let Some(index) = self.memo.get(&key) {
            if self.nodes[*index].is_none() {
                return Err("sparse Bellman causal cycle".into());
            }
            if depth
                .checked_add(self.depths[*index])
                .is_none_or(|total| total > self.options.maximum_depth)
            {
                return Err(COMPUTE_DEADLINE.into());
            }
            return Ok((*index, None));
        }
        let index = self.nodes.len();
        self.memo.insert(key, index);
        self.nodes.push(None);
        self.depths.push(0);
        if time == self.options.end {
            let terminal = self.model.terminal(time, state)?;
            finite(terminal.value)?;
            sparse_interval(terminal.value, terminal.error)?;
            let error = sparse_error(terminal.error)?;
            self.nodes[index] = Some(SparseNode {
                time,
                state: state.clone(),
                value: terminal.value,
                error,
                choice: None,
                actions: Vec::new(),
                maximum_expected_reviews: 0.0,
                restricted: Some(SparseRestricted {
                    value: terminal.value,
                    error,
                }),
            });
            return Ok((index, None));
        }
        let actions = self.model.actions(time, self.options.end - time, state)?;
        if actions.len() > self.options.maximum_actions {
            return Err(COMPUTE_DEADLINE.into());
        }
        if actions.is_empty() {
            return Err("empty sparse legal action domain".into());
        }
        let rank = self.model.intervention_rank(state)?;
        let mut ids = std::collections::BTreeSet::new();
        for action in &actions {
            if action.outcomes.len() > self.options.maximum_outcomes {
                return Err(COMPUTE_DEADLINE.into());
            }
            if action.id.is_empty() || !ids.insert(action.id.clone()) || action.outcomes.is_empty()
            {
                return Err("invalid sparse action identity/outcome domain".into());
            }
        }
        Ok((
            index,
            Some(SparseFrame {
                index,
                time,
                state: state.clone(),
                depth,
                rank,
                values: Vec::with_capacity(actions.len()),
                restricted_values: Vec::with_capacity(actions.len()),
                tracks_restricted: false,
                remaining: actions.into_iter(),
                current: None,
            }),
        ))
    }
    fn visit(&mut self, time: f64, state: &M::State, depth: usize) -> Result<usize> {
        let (root, frame) = self.begin(time, state, depth)?;
        // Legal long event chains use a bounded heap stack rather than
        // overflowing the process stack before the declared capacity.
        let mut stack: Vec<_> = frame.into_iter().collect();
        while let Some(mut frame) = stack.pop() {
            if frame.current.is_none() {
                let Some(action) = frame.remaining.next() else {
                    self.finish(frame)?;
                    continue;
                };
                let weights = SparseWeights::new(&action.outcomes)?;
                let admitted =
                    self.model
                        .restricted_allows(frame.time, &frame.state, &action.id)?;
                frame.tracks_restricted |= admitted.is_some();
                frame.current = Some(SparseEvaluation {
                    restricted: (admitted == Some(true)).then(|| SparseRestricted {
                        value: 0.0,
                        error: action.local_error,
                    }),
                    accumulation: SparseActionAccumulator::new(action.local_error)?,
                    action,
                    weights,
                    outcome: 0,
                });
            }
            let current = frame.current.as_mut().ok_or("missing sparse action")?;
            let Some(outcome) = current.action.outcomes.get(current.outcome) else {
                let evaluated = frame.current.take().ok_or("missing sparse action")?;
                frame.restricted_values.push(evaluated.restricted);
                frame
                    .values
                    .push(evaluated.accumulation.finish(evaluated.action.id)?);
                stack.push(frame);
                continue;
            };
            if outcome.probability == 0.0 {
                current.outcome += 1;
                stack.push(frame);
                continue;
            }
            let next_time = sparse_successor_time(
                self.model,
                frame.time,
                self.options.end,
                frame.rank,
                outcome,
            )?;
            let (next, pending) = self.begin(
                next_time,
                &outcome.state,
                frame.depth.checked_add(1).ok_or(COMPUTE_DEADLINE)?,
            )?;
            if let Some(pending) = pending {
                stack.push(frame);
                stack.push(pending);
                continue;
            }
            let child = self.nodes[next]
                .as_ref()
                .ok_or("missing sparse successor")?;
            let mass = current.weights.mass(outcome.probability);
            current
                .accumulation
                .push(mass, outcome.reward, child, self.options.end, next)?;
            // The restricted policy follows the same successor with its own
            // (restricted) continuation value and the same weight enclosure.
            current.restricted = match (current.restricted.take(), child.restricted.as_ref()) {
                (Some(own), Some(next)) => {
                    let step = SparseBellmanStep::new(
                        own.value,
                        mass,
                        outcome.reward,
                        next.value,
                        own.error.is_some() && next.error.is_some(),
                    )?;
                    Some(SparseRestricted {
                        value: step.value,
                        error: step.propagate(own.error, next.error, mass)?,
                    })
                }
                _ => None,
            };
            current.outcome += 1;
            stack.push(frame);
        }
        Ok(root)
    }
    fn finish(&mut self, frame: SparseFrame<M::State>) -> Result<()> {
        // No convexity or continuity of the belief-dependent legal set is
        // assumed: every node obtains its exact current legal actions.
        let (best, error, maximum_expected_reviews) = sparse_maximum(&frame.values)?;
        let value = best.value;
        let choice = Some(best.id.clone());
        sparse_interval(value, error)?;
        let remaining_depth = frame
            .values
            .iter()
            .flat_map(|action| &action.successors)
            .map(|next| self.depths[*next].checked_add(1).ok_or(COMPUTE_DEADLINE))
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .max()
            .unwrap_or(0);
        if frame
            .depth
            .checked_add(remaining_depth)
            .is_none_or(|total| total > self.options.maximum_depth)
        {
            return Err(COMPUTE_DEADLINE.into());
        }
        self.depths[frame.index] = remaining_depth;
        let restricted = if frame.tracks_restricted {
            let admitted: Vec<&SparseRestricted> =
                frame.restricted_values.iter().flatten().collect();
            admitted
                .iter()
                .max_by(|a, b| a.value.total_cmp(&b.value))
                .map(|best| SparseRestricted {
                    value: best.value,
                    error: admitted
                        .iter()
                        .try_fold(0.0_f64, |bound, r| r.error.map(|e| bound.max(e))),
                })
        } else {
            None
        };
        self.nodes[frame.index] = Some(SparseNode {
            time: frame.time,
            state: frame.state,
            value,
            error,
            choice,
            actions: frame.values,
            maximum_expected_reviews,
            restricted,
        });
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Jump {
    pub intensity: f64,
    pub destination: State,
    pub wealth_change: f64,
}
/// One common Brownian factor of a flow (see `Flow::factors`).
#[derive(Debug, Clone)]
pub struct Factor {
    pub loadings: Vec<f64>,
    pub variance: f64,
}
#[derive(Debug, Clone)]
pub struct Flow {
    pub id: String,
    pub drift: Vec<f64>,
    /// Diagonal instantaneous covariance. Correlated motion goes in
    /// `factors`, not here.
    pub variance: Vec<f64>,
    /// Common factors: each moves every coordinate with a nonzero loading
    /// by the same scalar Brownian increment, so the instantaneous
    /// covariance adds σ²·u·uᵀ (u the loadings). Several own orders at
    /// fixed prices all move with the reference price: their price
    /// differences then have zero variance, which independent per-axis
    /// diffusion would not keep.
    pub factors: Vec<Factor>,
    pub jumps: Vec<Jump>,
    pub wealth_rate: f64,
    /// Drift of the implicit last posterior mass p_n = 1 − Σ_{i<n} p_i,
    /// computed by the model from its own formula (for a point-process
    /// filter b_n = Σ_i p_i A_in − p_n Σ_j A_nj + p_n(h̄ − h_n)), not as
    /// −Σ_{i<n} b_i. Required on a posterior mesh (`simplex_prefix > 0`),
    /// `None` elsewhere. At p_n = 0 the formula gives the inflow Σ_i p_i A_in
    /// ≥ 0 exactly (every other term has the factor p_n = 0), so a mass on
    /// the face never reads as moving outward, whatever the size of the
    /// rounding of −Σ b_i.
    pub implicit_drift: Option<f64>,
}
impl Flow {
}
#[derive(Debug, Clone)]
pub struct Intervention {
    pub id: String,
    /// Observable post-command state, including in-flight execution uncertainty.
    pub outcomes: Vec<(f64, State, f64)>,
}
#[derive(Debug, Clone)]
pub struct BatchAction {
    pub id: String,
    pub duration: f64,
    pub outcomes: Vec<(f64, State, f64)>,
}
/// Implementations operate on information states, not simulator truth. Their
/// generator must jointly describe observations, posterior evolution, wealth,
/// queue/execution and risk-resource evolution under the selected action.
pub trait InformationModel {
    fn version(&self) -> Result<String>;
    fn viable(&self, _time: f64, _state: &State, _terminal: bool) -> Result<bool> {
        Ok(true)
    }
    fn terminal(&self, time: f64, state: &State) -> Result<f64>;
    /// Certified resolved wealth for stopping now under the actual exit
    /// contract g, including outstanding execution and disposal risk. The
    /// terminal value at T does not establish this at an earlier time.
    /// None leaves stopping wealth unidentified; protective actions remain
    /// available through their ordinary feasible continuation values.
    fn stopping_value(&self, _time: f64, _state: &State) -> Result<Option<f64>> {
        Ok(None)
    }
    /// A resolved boundary value, or None for an interior point. Reaching an
    /// artificial truncation edge does not itself create a boundary value.
    fn boundary(&self, time: f64, state: &State) -> Result<Option<f64>>;
    fn flows(&self, time: f64, state: &State) -> Result<Vec<Flow>>;
    fn batches(&self, _time: f64, _state: &State) -> Result<Vec<BatchAction>> {
        Ok(Vec::new())
    }
    fn interventions(&self, time: f64, state: &State) -> Result<Vec<Intervention>>;
    /// Same-time interventions must strictly decrease a nonnegative resource
    /// rank (for example requests remaining). Waiting replenishes resources
    /// through the generator, not through an instantaneous control cycle.
    fn intervention_rank(&self, state: &State) -> Result<u64>;
    /// True when no operator of the model depends on the time argument
    /// (viability, boundary, flows, batches, interventions): the solver then
    /// builds each node's generator rows and intervention laws once instead
    /// of on every time step.
    fn time_homogeneous(&self) -> bool {
        false
    }
    /// Physical times strictly inside (start, end) that the backward solve
    /// must land on exactly (it shortens a step to reach the next one; CFL
    /// and batch limits still apply). Empty for an ordinary model; the
    /// gated problem ([`Gated`]) needs the slice times of the value its
    /// admissions come from.
    fn required_times(&self) -> Result<Vec<f64>> {
        Ok(Vec::new())
    }
    /// Per axis, whether its mesh ends are an artificial truncation (the
    /// state can physically leave the range: price-like and Hawkes memory
    /// axes); empty for none. A move beyond a truncated end is valued with
    /// [`InformationModel::exit_value`] instead of being dropped, and the
    /// probability of such a move before the horizon enters the release's
    /// truncation error ([`exit_bound`]). The other ends are hard limits
    /// (inventory, order and resource axes: a move beyond is an action the
    /// model forbids there) or natural (the posterior simplex), as before.
    /// The class follows from the axis type, never from a release field.
    fn truncated_axes(&self) -> Result<Vec<bool>> {
        Ok(Vec::new())
    }
    /// Conservative value of leaving the mesh through a truncated end at
    /// (`time`, `state`): the value of exiting at once and adding no risk
    /// afterwards, or a lower explicit bound. `None`: unknown, and the move
    /// stays unsupported.
    fn exit_value(&self, _time: f64, _state: &State) -> Result<Option<f64>> {
        Ok(None)
    }
    /// Whether intervention `action` at `state`, with a finite outcome
    /// outside the mesh, is unavailable at that node (true; counted in
    /// `ValueFunction::off_mesh_exclusions`) or fails the solve (false).
    /// Dropping an action can only lower a value, so it is allowed where a
    /// lower value is the conservative side. The no-new-risk baseline Ŵ
    /// ([`Restricted`]) must not be underestimated, or the gate `Q - Ŵ`
    /// would admit too much: there it always fails, and the mesh has to be
    /// widened. The gated value Û ([`Gated`]) may drop only risk-increasing
    /// actions, so its action set keeps every action of Ŵ wherever Ŵ is
    /// solved (inclusion A_0 ⊆ A_U, needed for Û ≥ Ŵ).
    fn drops_off_mesh_interventions(&self, _state: &State, _action: &str) -> Result<bool> {
        Ok(true)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Options {
    pub start: f64,
    pub end: f64,
    pub time_step: f64,
    pub maximum_steps: usize,
    pub maximum_actions: usize,
    pub maximum_branches: usize,
    pub cfl: f64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Choice {
    Boundary,
    Terminal,
    Wait(String),
    Intervene(String),
}
/// Money (settlement-currency) error budget of a released value function.
///
/// Every term is either unknown (`None`) or a number carried together with
/// the evidence it came from ([`ErrorSource`]). There is no bare number: a
/// value without a source cannot be represented, so an unknown error cannot
/// be silently written as zero. The whole budget, sources included, is part
/// of the artifact and therefore of its hash.
///
/// The numerical terms (interpolation, time discretization, state
/// truncation) are *estimates* from re-solving the same model on a finer
/// mesh, a halved time step and a wider domain (see
/// `compile::Program::compile_release`). They are empirical, not proofs of a
/// global bound. The other terms cannot be computed from the solver and must
/// be declared by the release with an evidence hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorBudget {
    /// Mesh interpolation, as a magnitude |V̂ − V| (two-sided). On the
    /// posterior simplex the error is not zero-mean (audit qvi.rs:284):
    /// when kernels, rewards and the feasible set do not depend on the
    /// posterior, V(t, ·) is convex in p, so the mean-preserving vertex
    /// interpolation gives I\[V\](p) = Σw_k V(v_k) ≥ V(p) (Jensen) and the
    /// monotone scheme carries the bias upward. A grid value is therefore
    /// never a lower bound by itself; the decision gate uses it only with
    /// this two-sided term (Q̂ − B_V, Ŵ + B_W).
    pub interpolation: Option<ErrorTerm>,
    pub time_discretization: Option<ErrorTerm>,
    pub state_truncation: Option<ErrorTerm>,
    pub action_restriction: Option<ErrorTerm>,
    pub belief_compression: Option<ErrorTerm>,
    pub statistical: Option<ErrorTerm>,
    pub structural: Option<ErrorTerm>,
    /// Error from truncating the random number of events in a fixed physical
    /// horizon (the certificate's `event_tail`), in the same money budget.
    pub event_tail: Option<ErrorTerm>,
    /// Error of the online decision step beyond the value error: the wait
    /// candidate is the exact hold integral for the released (piecewise
    /// linear in time) value (`ValueFunction::decide`), so what remains is
    /// the freezing of time-dependent generator coefficients over a
    /// substep, measured by splitting every substep
    /// ([`ErrorSource::OnlineStepHalving`]).
    #[serde(default)]
    pub online_step: Option<ErrorTerm>,
}
/// One error term: an upper estimate in money and where it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorTerm {
    pub money: f64,
    pub source: ErrorSource,
}
/// How an [`ErrorTerm`] was obtained. Every variant can be re-checked from
/// the release inputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ErrorSource {
    /// Same model re-solved with every axis refined at its midpoints. The
    /// change is the largest value difference at the refined nodes over the
    /// released slice times; `money = factor * observed_change`.
    GridRefinement {
        nodes: usize,
        refined_nodes: usize,
        compared_points: usize,
        observed_change: f64,
        factor: f64,
    },
    /// Same model re-solved with the time step and the CFL number halved.
    TimeStepHalving {
        time_step: f64,
        cfl: f64,
        compared_points: usize,
        observed_change: f64,
        factor: f64,
    },
    /// Same model re-solved with the listed (truncated) axes widened on both
    /// sides. An empty list means no axis is truncated (simplex and path-risk
    /// axes are complete by construction), and the change is zero. With
    /// truncated axes (`InformationModel::truncated_axes`), `exit` carries
    /// the bound on the probability of leaving through a truncated end
    /// before the horizon and the value amplitude it multiplies
    /// ([`exit_bound`]): `money ≥ factor * observed_change + amplitude *
    /// probability`, valid where `ErrorBudget::covers`.
    TruncationExtension {
        extended_axes: Vec<usize>,
        compared_points: usize,
        observed_change: f64,
        factor: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit: Option<ExitBound>,
    },
    /// The online hold values at every mesh node and sampled slice times,
    /// held for the review bound, recomputed with every substep split in
    /// two (`ValueFunction::online_step_change`); `money = factor *
    /// observed_change`.
    OnlineStepHalving {
        maximum_review_seconds: f64,
        compared_points: usize,
        observed_change: f64,
        factor: f64,
    },
    /// The solve's own multi-event bound (`ValueFunction::multi_event_bound`):
    /// a fixed-T window ending at T truncates no horizon, but the explicit
    /// step's at-most-one-event approximation is not exact. `money ≥ bound`.
    MultiEventStep { bound: f64 },
    /// A release-declared estimate with provenance, not a checked proof.
    /// Hash and description alone cannot certify the bound's hypotheses or
    /// scope. Must be strictly positive; zero cannot stand for unknown.
    Declared {
        evidence_sha256: String,
        description: String,
    },
}
impl ErrorTerm {
    /// Whether this source establishes a mathematical upper bound within
    /// its stated scope. Mesh differences and a declaration's hash/text do
    /// not prove a bound. The multi-event theorem covers only evolution of
    /// the same finite mesh chain, not interpolation, action scope or model
    /// error; ErrorBudget validates that it occupies only event_tail.
    pub fn certifies_upper_bound(&self) -> bool {
        self.validate().is_ok() && matches!(self.source, ErrorSource::MultiEventStep { .. })
    }
    pub fn validate(&self) -> Result<()> {
        if !self.money.is_finite() || self.money < 0.0 {
            return Err("error term is not a finite nonnegative money amount".into());
        }
        let measured_plus =
            |compared: usize, change: f64, factor: f64, empty: bool, extra: f64| -> Result<()> {
                if !change.is_finite()
                || change < 0.0
                || !factor.is_finite()
                || factor < 1.0
                || (compared == 0 && !(empty && change == 0.0))
                // The money claimed may round, but never under-reports.
                || self.money < (factor * change + extra) * (1.0 - 1e-12)
                {
                    return Err("error estimate does not match its measured change".into());
                }
                Ok(())
            };
        let measured = |compared: usize, change: f64, factor: f64, empty: bool| -> Result<()> {
            measured_plus(compared, change, factor, empty, 0.0)
        };
        match &self.source {
            ErrorSource::GridRefinement {
                nodes,
                refined_nodes,
                compared_points,
                observed_change,
                factor,
            } => {
                if refined_nodes <= nodes {
                    return Err("grid refinement did not refine the mesh".into());
                }
                measured(*compared_points, *observed_change, *factor, false)
            }
            ErrorSource::TimeStepHalving {
                time_step,
                cfl,
                compared_points,
                observed_change,
                factor,
            } => {
                if !time_step.is_finite() || *time_step <= 0.0 || !cfl.is_finite() || *cfl <= 0.0 {
                    return Err("invalid halved time step".into());
                }
                measured(*compared_points, *observed_change, *factor, false)
            }
            ErrorSource::OnlineStepHalving {
                maximum_review_seconds,
                compared_points,
                observed_change,
                factor,
            } => {
                if !maximum_review_seconds.is_finite() || *maximum_review_seconds <= 0.0 {
                    return Err("invalid online review bound".into());
                }
                measured(*compared_points, *observed_change, *factor, false)
            }
            ErrorSource::TruncationExtension {
                extended_axes,
                compared_points,
                observed_change,
                factor,
                exit,
            } => {
                if let Some(exit) = exit {
                    exit.validate()?;
                }
                measured_plus(
                    *compared_points,
                    *observed_change,
                    *factor,
                    extended_axes.is_empty(),
                    exit.as_ref().map_or(0.0, |e| e.amplitude * e.probability),
                )
            }
            ErrorSource::MultiEventStep { bound } => {
                if !bound.is_finite() || *bound < 0.0 || self.money <= 0.0 || self.money < *bound {
                    return Err("multi-event step term does not match its bound".into());
                }
                Ok(())
            }
            ErrorSource::Declared {
                evidence_sha256,
                description,
            } => {
                if self.money <= 0.0
                    || evidence_sha256.len() != 64
                    || !evidence_sha256.bytes().all(|b| b.is_ascii_hexdigit())
                    || description.trim().is_empty()
                {
                    return Err(
                        "declared error needs a positive bound, an evidence sha256 and a description"
                            .into(),
                    );
                }
                Ok(())
            }
        }
    }
}
impl ErrorBudget {
    /// Every term unknown: what a bare solve produces.
    pub fn unknown() -> Self {
        Self {
            interpolation: None,
            time_discretization: None,
            state_truncation: None,
            action_restriction: None,
            belief_compression: None,
            statistical: None,
            structural: None,
            event_tail: None,
            online_step: None,
        }
    }
    pub fn terms(&self) -> [(&'static str, &Option<ErrorTerm>); 9] {
        [
            ("interpolation", &self.interpolation),
            ("time_discretization", &self.time_discretization),
            ("state_truncation", &self.state_truncation),
            ("action_restriction", &self.action_restriction),
            ("belief_compression", &self.belief_compression),
            ("statistical", &self.statistical),
            ("structural", &self.structural),
            ("event_tail", &self.event_tail),
            ("online_step", &self.online_step),
        ]
    }
    /// Supplied estimates must be structurally valid. Missing or unproven
    /// terms remain unknown for admission even when diagnostics carry money.
    pub fn validate(&self) -> Result<()> {
        for (name, term) in self.terms() {
            if let Some(term) = term {
                term.validate()
                    .map_err(|e| format!("invalid error certificate: {name}: {e}"))?;
                if name != "event_tail" && matches!(term.source, ErrorSource::MultiEventStep { .. })
                {
                    return Err(format!("multi-event theorem cannot certify {name}"));
                }
            }
        }
        Ok(())
    }
    /// Whether the budget covers (`time`, `state`): true unless its
    /// truncation term carries an exit bound whose probability at the state
    /// exceeds the one the term was computed with (the error there may be
    /// larger than the term). The decision admits no new risk where it does
    /// not.
    pub fn covers(&self, time: f64, state: &State) -> bool {
        match &self.state_truncation {
            Some(ErrorTerm {
                source:
                    ErrorSource::TruncationExtension {
                        exit: Some(exit), ..
                    },
                ..
            }) => exit.probability_at(time, state) <= exit.probability,
            _ => true,
        }
    }
    /// Sum of supplied numerical/declared estimates for diagnostics only.
    /// This does not establish an admission bound, even if every term is
    /// present and the observed mesh difference is zero.
    pub fn estimated_total(&self) -> Option<f64> {
        self.validate().ok()?;
        let mut total = 0.0;
        for (_, term) in self.terms() {
            total += term.as_ref()?.money;
        }
        total.is_finite().then_some(total)
    }
    /// Certified upper bound on one action value, or None if any component
    /// is unknown or merely empirical. The current source variants provide
    /// no general theorem for interpolation, scope, or statistical/model
    /// error, so a complete set of estimates alone cannot authorize risk.
    pub fn total(&self) -> Option<f64> {
        self.validate().ok()?;
        for (_, term) in self.terms() {
            if !term.as_ref()?.certifies_upper_bound() {
                return None;
            }
        }
        self.estimated_total()
    }
}
/// Count weak compositions of at most `cells` into `dimensions` entries.
/// The omitted last posterior mass receives the unused cells.
fn simplex_count(cells: usize, dimensions: usize) -> Result<usize> {
    let n = cells
        .checked_add(dimensions)
        .ok_or("simplex cardinality overflow")?;
    let k = cells.min(dimensions);
    let mut count = 1_u128;
    for i in 1..=k {
        count = count
            .checked_mul((n - k + i) as u128)
            .ok_or("simplex cardinality overflow")?
            / i as u128;
        if count > usize::MAX as u128 {
            return Err("simplex cardinality overflow".into());
        }
    }
    Ok(count as usize)
}

/// Colexicographic rank: the first posterior coordinate varies fastest.
/// Unlike a rectangular index, every stored vertex has total mass <= one.
fn simplex_rank(cells: usize, digits: &[usize]) -> Result<usize> {
    let mut remaining = cells;
    let mut rank = 0usize;
    for d in (1..=digits.len()).rev() {
        let digit = digits[d - 1];
        if digit > remaining {
            return Err("lattice point outside posterior simplex".into());
        }
        let skipped = simplex_count(remaining, d)?
            .checked_sub(simplex_count(remaining - digit, d)?)
            .ok_or("simplex rank underflow")?;
        rank = rank.checked_add(skipped).ok_or("simplex rank overflow")?;
        remaining -= digit;
    }
    Ok(rank)
}

fn simplex_digits(cells: usize, dimensions: usize, mut rank: usize) -> Result<Vec<usize>> {
    if rank >= simplex_count(cells, dimensions)? {
        return Err("simplex index outside domain".into());
    }
    let mut remaining = cells;
    let mut digits = vec![0; dimensions];
    for d in (1..=dimensions).rev() {
        let count = simplex_count(remaining, d)?;
        let mut lo = 0usize;
        let mut hi = remaining;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            let skipped = count - simplex_count(remaining - mid, d)?;
            if skipped <= rank {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        rank -= count - simplex_count(remaining - lo, d)?;
        digits[d - 1] = lo;
        remaining -= lo;
    }
    Ok(digits)
}

impl Domain {
    pub fn size(&self) -> Result<usize> {
        if self.modes == 0 || self.maximum_nodes == 0 || self.axes.is_empty() {
            return Err("empty continuous-state domain".into());
        }
        if self.simplex_prefix > self.axes.len() {
            return Err("simplex dimension exceeds domain".into());
        }
        if self.simplex_prefix > 0 {
            let axis = &self.axes[0];
            if axis.len() < 2 || axis[0] != 0.0 || axis[axis.len() - 1] != 1.0 {
                return Err("posterior mesh must span the closed unit simplex".into());
            }
            let cells = axis.len() - 1;
            for other in self.axes.iter().take(self.simplex_prefix) {
                if other.len() != axis.len()
                    || other
                        .iter()
                        .enumerate()
                        .any(|(i, x)| (*x - i as f64 / cells as f64).abs() > 1e-12)
                {
                    return Err("posterior mesh requires a common barycentric lattice".into());
                }
            }
        }
        for axis in &self.axes {
            if axis.len() < 2
                || axis.iter().any(|x| !x.is_finite())
                || axis.windows(2).any(|w| w[0] >= w[1])
            {
                return Err("invalid continuous-state mesh".into());
            }
        }
        let posterior_nodes = if self.simplex_prefix == 0 {
            1
        } else {
            simplex_count(self.axes[0].len() - 1, self.simplex_prefix)?
        };
        let mut n = self
            .modes
            .checked_mul(posterior_nodes)
            .ok_or("mesh cardinality overflow")?;
        if n > self.maximum_nodes {
            return Err("continuous-state capacity exceeded".into());
        }
        for axis in self.axes.iter().skip(self.simplex_prefix) {
            n = n
                .checked_mul(axis.len())
                .ok_or("mesh cardinality overflow")?;
            if n > self.maximum_nodes {
                return Err("continuous-state capacity exceeded".into());
            }
        }
        Ok(n)
    }
    /// Every mesh node, in index order.
    pub fn nodes(&self) -> Result<Vec<State>> {
        (0..self.size()?).map(|i| self.point(i)).collect()
    }
    pub fn point(&self, index: usize) -> Result<State> {
        let n = self.size()?;
        if index >= n {
            return Err("mesh index outside domain".into());
        }
        let mut digit = index / self.modes;
        let mut coordinates = Vec::with_capacity(self.axes.len());
        if self.simplex_prefix > 0 {
            let cells = self.axes[0].len() - 1;
            let count = simplex_count(cells, self.simplex_prefix)?;
            for (d, k) in simplex_digits(cells, self.simplex_prefix, digit % count)?
                .into_iter()
                .enumerate()
            {
                coordinates.push(self.axes[d][k]);
            }
            digit /= count;
        }
        for axis in self.axes.iter().skip(self.simplex_prefix) {
            coordinates.push(axis[digit % axis.len()]);
            digit /= axis.len();
        }
        Ok(State {
            mode: index % self.modes,
            coordinates,
        })
    }
    /// Positive multilinear interpolation. No extrapolation or clipping.
    pub fn weights(&self, state: &State) -> Result<Vec<(usize, f64)>> {
        self.size()?;
        self.weights_on_valid_mesh(state)
    }
    /// [`Self::weights`] on a mesh already accepted by [`Self::size`] (the
    /// solver checks its immutable domain once instead of at every lookup).
    fn weights_on_valid_mesh(&self, state: &State) -> Result<Vec<(usize, f64)>> {
        if state.mode >= self.modes || state.coordinates.len() != self.axes.len() {
            return Err("continuous state dimension mismatch".into());
        }
        let (mut stencil, mut stride) = if self.simplex_prefix > 0 {
            self.simplex_weights(state)?
        } else {
            (vec![(state.mode, 1.0)], self.modes)
        };
        for (axis, x) in self
            .axes
            .iter()
            .zip(&state.coordinates)
            .skip(self.simplex_prefix)
        {
            if !x.is_finite() {
                return Err(NON_FINITE_STATE.into());
            }
            if *x < axis[0] || *x > axis[axis.len() - 1] {
                return Err(OUTSIDE_SUPPORT.into());
            }
            let upper = axis.partition_point(|v| v < x);
            let (lo, hi, w) = if upper < axis.len() && axis[upper] == *x {
                (upper, upper, 0.0)
            } else {
                let lo = upper.checked_sub(1).ok_or("invalid interpolation cell")?;
                (lo, upper, (*x - axis[lo]) / (axis[upper] - axis[lo]))
            };
            let mut next = Vec::new();
            for (base, mass) in stencil {
                if w < 1.0 {
                    next.push((base + lo * stride, mass * (1.0 - w)));
                }
                if w > 0.0 {
                    next.push((base + hi * stride, mass * w));
                }
            }
            if next.len() > self.maximum_nodes {
                return Err("interpolation stencil capacity exceeded".into());
            }
            stencil = next;
            stride = stride
                .checked_mul(axis.len())
                .ok_or("mesh stride overflow")?;
        }
        Ok(stencil)
    }
    /// Dependent rounding on the barycentric lattice: each vertex stays in
    /// the simplex, masses are nonnegative, and expected coordinates equal the
    /// requested posterior. No rectangular cell reaches an impossible belief.
    ///
    /// Lattice arithmetic (audit qvi.rs:231). With c = cells and the scaled
    /// prefix x_i = c·p_i (i < d):
    /// - x_i within τ = c·(10^-12 + 4(d+2)ε) of an integer is that integer
    ///   (τ covers the 10^-12 mesh tolerance of [`Domain::size`] and the
    ///   rounding of k/c·c), so a lattice point has zero fractional parts and
    ///   one vertex of weight 1; moving a query point by at most τ/c changes
    ///   an interpolated value by at most τ/c times its local slope;
    /// - the fractional parts f_i = x_i − ⌊x_i⌋ (i < d) sum to S; the
    ///   implicit last coordinate is c − Σ⌊x_i⌋ − S, i.e. ⌊x_d⌋ =
    ///   c − Σ_{i<d}⌊x_i⌋ − m and f_d = m − S with m = ⌈S⌉ (S within τ of
    ///   an integer is that integer), and the cumulative fractions end at
    ///   exactly m. Each of the m points u + j
    ///   (j = 0..m−1) falls in exactly one coordinate's interval, so every
    ///   vertex has Σ_{i≤d} v_i = Σ⌊x_i⌋ + m = c exactly: no vertex outside
    ///   the simplex, whatever the rounding of the fractions (a rounding
    ///   sliver of [0, 1) where this fails, width O(d²ε), is dropped and the
    ///   rest renormalized; see the loop);
    /// - a prefix sum above 1 within [`simplex_slack`] is a point on the
    ///   face p_n = 0 and is rescaled to Σ = 1 first.
    fn simplex_weights(&self, state: &State) -> Result<(Vec<(usize, f64)>, usize)> {
        let d = self.simplex_prefix;
        let cells = self.axes[0].len() - 1;
        let mut p = state.coordinates[..d].to_vec();
        if posterior_remainder(&p).is_none() {
            return Err("interpolation outside posterior simplex".into());
        }
        let sum: f64 = p.iter().sum();
        if sum > 1.0 {
            p.iter_mut().for_each(|x| *x /= sum);
        }
        let c = cells as f64;
        let snap = c * (1e-12 + 4.0 * (d + 2) as f64 * f64::EPSILON);
        let mut floors = Vec::with_capacity(d + 1);
        let mut fractions = Vec::with_capacity(d + 1);
        for x in &p {
            let scaled = (x * c).min(c);
            let nearest = scaled.round();
            let (floor, fraction) = if (scaled - nearest).abs() <= snap {
                (nearest, 0.0)
            } else {
                (scaled.floor(), scaled - scaled.floor())
            };
            floors.push(floor as usize);
            fractions.push(fraction);
        }
        // S within the snap of an integer is that integer (the fractions of
        // a point on a lattice face sum to an integer up to rounding).
        let fraction_sum: f64 = fractions.iter().sum();
        let m = if (fraction_sum - fraction_sum.round()).abs() <= snap {
            fraction_sum.round()
        } else {
            fraction_sum.ceil()
        };
        let used = floors.iter().sum::<usize>() + m as usize;
        let last_floor = cells
            .checked_sub(used)
            .ok_or("interpolation outside posterior simplex")?;
        floors.push(last_floor);
        fractions.push((m - fraction_sum).max(0.0));
        let mut cumulative = vec![0.0];
        for x in &fractions {
            // Clamped to m: no point u + j with j ≥ m can be selected.
            cumulative.push((cumulative.last().copied().unwrap_or(0.0) + x).min(m));
        }
        // Exactly m, whatever the rounding of the running sum.
        *cumulative.last_mut().ok_or("empty simplex stencil")? = m;
        let mut breaks = vec![0.0, 1.0];
        for x in &cumulative {
            let fraction = x - x.floor();
            if fraction > 0.0 && fraction < 1.0 {
                breaks.push(fraction);
            }
        }
        breaks.sort_by(f64::total_cmp);
        breaks.dedup();
        let mut vertices = std::collections::BTreeMap::<usize, f64>::new();
        let full_stride = self
            .modes
            .checked_mul(simplex_count(cells, d)?)
            .ok_or("simplex stride overflow")?;
        // An interval whose vertex (implicit coordinate included) does not
        // sum to c selects some point u + j twice or never: that happens
        // only between two cumulative fractions that coincide in exact
        // arithmetic and are separated by the rounding of the running sums
        // (each within (d + 1)·m·ε ≤ (d + 1)²·ε of its exact value), so its
        // width is below `sliver` = 4(d + 2)²·ε. Such slivers are dropped
        // and the rest renormalized by 1/(1 − dropped): every kept vertex
        // has Σ v_i = c exactly, and the mean moves by at most `dropped`
        // (O(ε)) in each coordinate. A wider inconsistent interval is an
        // error, not rounding.
        let sliver = 4.0 * ((d + 2) * (d + 2)) as f64 * f64::EPSILON;
        let mut dropped = 0.0;
        for interval in breaks.windows(2) {
            let u = (interval[0] + interval[1]) / 2.0;
            let mass = interval[1] - interval[0];
            if mass == 0.0 {
                continue;
            }
            let mut digits = Vec::with_capacity(d);
            let mut total = 0;
            for i in 0..=d {
                let a = cumulative[i];
                let b = cumulative[i + 1];
                let point = u + (a - u).ceil();
                let selected = point >= a && point < b;
                let vertex = floors[i] + usize::from(selected);
                if vertex > cells {
                    return Err("simplex interpolation vertex overflow".into());
                }
                total += vertex;
                if i < d {
                    digits.push(vertex);
                }
            }
            if total != cells {
                if mass > sliver {
                    return Err("simplex interpolation vertex off the lattice".into());
                }
                dropped += mass;
                continue;
            }
            let index = state.mode + self.modes * simplex_rank(cells, &digits)?;
            *vertices.entry(index).or_default() += mass;
        }
        // Likewise a consistent vertex whose whole weight is below the
        // sliver width comes only from such a rounding interval (for
        // example the running sum overshooting m by an ulp on the face
        // p_n = 0); keeping it would couple a neighbouring node's support
        // into the stencil for a weight of order ε. It is dropped too.
        vertices.retain(|_, w| {
            let keep = *w > sliver;
            if !keep {
                dropped += *w;
            }
            keep
        });
        if vertices.is_empty() {
            return Err("empty simplex stencil".into());
        }
        if dropped > 0.0 {
            let kept: f64 = vertices.values().sum();
            vertices.values_mut().for_each(|w| *w /= kept);
        }
        Ok((vertices.into_iter().collect(), full_stride))
    }
    /// Whether `state` lies outside the mesh along some axis marked in
    /// `truncated` and inside it along every other rectangular axis (with a
    /// valid posterior): a move out through a truncated end. `false` for a
    /// state inside the mesh, or outside along a hard axis (its
    /// interpolation then fails as before).
    pub fn exits(&self, state: &State, truncated: &[bool]) -> Result<bool> {
        if state.mode >= self.modes || state.coordinates.len() != self.axes.len() {
            return Err("continuous state dimension mismatch".into());
        }
        let mut out = false;
        for (d, (axis, x)) in self
            .axes
            .iter()
            .zip(&state.coordinates)
            .enumerate()
            .skip(self.simplex_prefix)
        {
            if !x.is_finite() {
                return Ok(false);
            }
            if *x < axis[0] || *x > axis[axis.len() - 1] {
                if truncated.get(d).copied().unwrap_or(false) {
                    out = true;
                } else {
                    return Ok(false);
                }
            }
        }
        Ok(out
            && (self.simplex_prefix == 0
                || posterior_remainder(&state.coordinates[..self.simplex_prefix]).is_some()))
    }
}
/// Rounding slack of a posterior over `masses` hidden states stored as its
/// first `masses − 1` probabilities.
///
/// A stored coordinate is c_j = fl(m_j / R) with R = fl(Σ_k m_k) over the
/// n = `masses` nonnegative masses. With unit roundoff u = ε/2,
/// |fl(Σ) − Σ| ≤ γ_{n−1}·Σ, each quotient adds a factor (1 + u) and
/// summing the n − 1 stored coordinates again adds γ_{n−2}, so the
/// computed prefix sum is at most (Σ_{j<n} m_j / Σ m)·(1 + 2n·u + O(u²))
/// ≤ 1 + n·ε + O(ε²) (γ_k = k·u/(1 − k·u)). A prefix exceeding 1 by at
/// most 4·n·ε (twice that bound, with room for the second-order terms and
/// the reuse of 1 − Σ) is rounding of a point on the face p_n = 0, not a
/// posterior outside the simplex.
pub fn simplex_slack(masses: usize) -> f64 {
    4.0 * masses.max(2) as f64 * f64::EPSILON
}
/// The implied last mass 1 − Σ of a posterior prefix: `None` when a
/// coordinate is not finite or negative, or Σ exceeds 1 by more than
/// [`simplex_slack`]; within the slack the last mass is 0, never negative.
pub fn posterior_remainder(prefix: &[f64]) -> Option<f64> {
    if prefix.iter().any(|p| !p.is_finite() || *p < 0.0) {
        return None;
    }
    let total: f64 = prefix.iter().sum();
    (total <= 1.0 + simplex_slack(prefix.len() + 1)).then(|| (1.0 - total).max(0.0))
}
/// Stores a posterior prefix with Σ ≤ 1 exactly: a sum above 1 within
/// [`simplex_slack`] (rounding of a point on the face p_n = 0) is rescaled
/// by 1/Σ, then, if rounding of that product still leaves Σ > 1, the
/// largest coordinate is lowered one ulp at a time (at most a few ulps:
/// the rescaled sum is 1 + O(n·ε)). A larger excess is an error.
pub fn project_posterior_prefix(prefix: &mut [f64]) -> Result<()> {
    if posterior_remainder(prefix).is_none() {
        return Err("invalid posterior simplex".into());
    }
    let total: f64 = prefix.iter().sum();
    if total > 1.0 {
        for p in prefix.iter_mut() {
            *p /= total;
        }
        for _ in 0..64 * (prefix.len() + 1) {
            if prefix.iter().sum::<f64>() <= 1.0 {
                return Ok(());
            }
            let largest = prefix
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, _)| i)
                .ok_or("empty posterior prefix")?;
            prefix[largest] = prefix[largest].next_down().max(0.0);
        }
        return Err("posterior prefix projection did not converge".into());
    }
    Ok(())
}
fn finite(x: f64) -> Result<f64> {
    if x.is_finite() {
        Ok(x)
    } else {
        Err("HJB-QVI arithmetic overflow".into())
    }
}
/// Largest exit probability a release's truncation term covers: online, no
/// new risk is admitted at a state whose bound exceeds the one the budget
/// was computed with (`ErrorBudget::covers`), and that one is at most this.
pub const EXIT_PROBABILITY_LIMIT: f64 = 1e-3;
/// Generator bounds of one truncated axis d over the mesh, every slice time
/// and every action, with m = b_d + Σ_j λ_j Δ_j the compensated drift
/// (jumps' means included): m ≤ `drift_up`, −m ≤ `drift_down` (both ≥ 0),
/// and σ²_d + Σ_j λ_j Δ_j² ≤ `variance` (the rate of the martingale part's
/// quadratic variation); a scheduled batch counts as jumps at rate
/// 1/duration. An end is `sealed` when nothing can cross it: no diffusion
/// on the axis, no jump towards it anywhere, and a drift at its nodes that
/// is zero or points inward (the drift fields are Lipschitz, so the flow
/// cannot cross a level where it does not point outward). `controlled`:
/// some intervention moves the axis (nothing then bounds where the policy
/// puts it, and an axis with any motion is taken to exit with probability
/// 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitAxis {
    pub axis: usize,
    pub lower: f64,
    pub upper: f64,
    pub drift_up: f64,
    pub drift_down: f64,
    pub variance: f64,
    pub lower_sealed: bool,
    pub upper_sealed: bool,
    pub controlled: bool,
}
/// Exit diagnostic under the supplied drift/variance/amplitude hypotheses.
/// A scan at finite mesh nodes does not prove those hypotheses globally.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitBound {
    /// Horizon end T.
    pub end: f64,
    /// sup − inf of the released value over its supported nodes and slices
    /// and of the exit values at the truncated ends.
    pub amplitude: f64,
    /// The exit probability the term covers: min(EXIT_PROBABILITY_LIMIT,
    /// sup over mesh nodes and slice times of `probability_at`).
    pub probability: f64,
    pub axes: Vec<ExitAxis>,
}
impl ExitBound {
    /// Upper bound on P(X leaves the mesh along a truncated axis in
    /// [t, T] | X_t = x), uniform over policies that leave the truncated
    /// axes to the generator.
    ///
    /// Per axis d, X_s − x = A_s + M_s with −D⁻ ≤ dA/ds ≤ D⁺ (`drift_down`,
    /// `drift_up`) and M a martingale with d⟨M⟩/ds ≤ S (`variance`), both
    /// while X is in the mesh (the bounds are maxima over it; the process
    /// stopped at the exit is all that matters). With τ = T − t and
    /// r⁺ = upper − x_d, an exit through the upper end needs
    /// sup_{s≤τ} M_s ≥ r⁺ − D⁺τ, and by Doob's L² maximal (Kolmogorov)
    /// inequality
    ///     P(sup_{s≤τ} |M_s| ≥ a) ≤ E\[M_τ²\]/a² ≤ S·τ/a²,
    /// so P⁺ ≤ S·τ/(r⁺ − D⁺τ)² for r⁺ > D⁺τ (1 otherwise); likewise through
    /// the lower end with r⁻ = x_d − lower and D⁻. A sealed end contributes
    /// 0, and so does a static axis (D⁺ = D⁻ = S = 0). The union bound over
    /// ends and axes gives min(1, Σ_d (P⁺ + P⁻)). The bound is convex in x on
    /// a mesh cell where every r > Dτ (a sum of convex terms of separate
    /// coordinates) and increases with τ, so its value at a point is at most
    /// the largest at the stencil nodes and slices around it.
    pub fn probability_at(&self, time: f64, state: &State) -> f64 {
        let tau = (self.end - time).max(0.0);
        let mut total = 0.0;
        for axis in &self.axes {
            let Some(x) = state.coordinates.get(axis.axis).copied() else {
                return 1.0;
            };
            if axis.controlled || !x.is_finite() || x < axis.lower || x > axis.upper {
                return 1.0;
            }
            if axis.drift_up == 0.0 && axis.drift_down == 0.0 && axis.variance == 0.0 {
                continue;
            }
            for (r, drift, sealed) in [
                (axis.upper - x, axis.drift_up, axis.upper_sealed),
                (x - axis.lower, axis.drift_down, axis.lower_sealed),
            ] {
                if sealed {
                    continue;
                }
                let margin = r - drift * tau;
                total += if margin <= 0.0 {
                    1.0
                } else {
                    axis.variance * tau / (margin * margin)
                };
            }
            if total >= 1.0 {
                return 1.0;
            }
        }
        total.min(1.0)
    }
    fn validate(&self) -> Result<()> {
        if !self.end.is_finite()
            || !self.amplitude.is_finite()
            || self.amplitude < 0.0
            || !self.probability.is_finite()
            || !(0.0..=EXIT_PROBABILITY_LIMIT).contains(&self.probability)
            || self.axes.windows(2).any(|w| w[0].axis >= w[1].axis)
            || self.axes.iter().any(|a| {
                !a.lower.is_finite()
                    || !a.upper.is_finite()
                    || a.lower >= a.upper
                    || !a.drift_up.is_finite()
                    || a.drift_up < 0.0
                    || !a.drift_down.is_finite()
                    || a.drift_down < 0.0
                    || !a.variance.is_finite()
                    || a.variance < 0.0
            })
        {
            return Err("invalid truncation exit bound".into());
        }
        Ok(())
    }
}

/// The continuation used by every Q in a decision report. These labels describe
/// the comparison, and do not certify its model or executable policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionContinuation {
    JointGated,
    /// Fixed-T Bellman window solved from the live joint posterior.
    JointRootedWindow,
    DenseUnconstrained,
    DenseRestricted,
    DenseGated,
    Boundary,
}

pub(crate) fn required_report_option<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionCandidateBound {
    /// Full action key, including its duration/sequence when applicable.
    pub key: String,
    #[serde(deserialize_with = "required_report_option")]
    pub estimate: Option<f64>,
    /// Upper bound for the declared continuation, never a finite-coefficient
    /// bound promoted to the continuous physical problem.
    #[serde(deserialize_with = "required_report_option")]
    pub upper: Option<f64>,
    /// Whether this evaluation was eligible for this decision's selection.
    /// This does not assert exchange authorization or production qualification.
    pub selectable: bool,
}

/// Economic dominance for one executable policy over the entire safe
/// policy class in the same problem. Its scope is independent of search
/// over risk-adding alternatives and it carries no execution authorization.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafePolicyAdvantage {
    pub executable_policy_lower: f64,
    pub all_safe_policies_upper: f64,
}

#[cfg(test)]
impl SafePolicyAdvantage {
    /// Both inputs must already be certified endpoints for the same root,
    /// horizon, disposal and mandate. Comparing endpoints avoids any
    /// rounding in the strict-sign test.
    pub(crate) fn certify(lower: Option<f64>, upper: Option<f64>) -> Option<Self> {
        let (lower, upper) = lower.zip(upper)?;
        (lower.is_finite() && upper.is_finite() && lower > upper).then_some(Self {
            executable_policy_lower: lower,
            all_safe_policies_upper: upper,
        })
    }
}

/// Candidate comparison and omitted-action uncertainty are separate from the
/// paired V-W advantage and from the random-review residual ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionErrorReport {
    pub continuation: DecisionContinuation,
    pub candidates: Vec<DecisionCandidateBound>,
    /// None when the selected exit/boundary has different continuation
    /// semantics from the evaluated candidates.
    #[serde(deserialize_with = "required_report_option")]
    pub chosen_candidate: Option<String>,
    #[serde(deserialize_with = "required_report_option")]
    pub chosen_executable_lower: Option<f64>,
    /// Verified comparison for the chosen candidate, when available. Old
    /// reports omit this field; neither action gap is needed to populate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_policy_advantage: Option<SafePolicyAdvantage>,
    /// max_a Q_upper(a) - J_lower(chosen), rounded upwards, over ALL reported
    /// candidates. Unknown if any upper or the same-semantics policy lower is
    /// absent. This is not a global optimality or production certificate.
    #[serde(deserialize_with = "required_report_option")]
    pub candidate_gap: Option<f64>,
    #[serde(deserialize_with = "required_report_option")]
    pub candidate_gap_unknown: Option<String>,
    /// No full lawful-action coverage verifier exists; current construction
    /// always leaves this unknown, including for a single supplied candidate.
    /// Prices, quantities and levels outside the release's execution
    /// templates are outside every bound reported here (#172).
    #[serde(deserialize_with = "required_report_option")]
    pub scope_gap: Option<f64>,
    /// max(Ū_template − L_best, 0): an upper bound on what any policy whose
    /// commands stay inside the release's execution templates (their price
    /// offsets and lot coefficients, the inputs of Ū) could gain over the
    /// chosen action's certified lower bound. It says nothing about lawful
    /// actions outside those templates; `scope_gap` stays unknown for them.
    #[serde(deserialize_with = "required_report_option")]
    pub template_scope_upper: Option<f64>,
    pub omissions: Vec<String>,
}

impl DecisionErrorReport {
    pub(crate) fn from_bounds(
        continuation: DecisionContinuation,
        candidates: Vec<DecisionCandidateBound>,
        chosen_candidate: Option<String>,
        chosen_executable_lower: Option<f64>,
        omissions: Vec<String>,
    ) -> Result<Self> {
        let mut keys = std::collections::BTreeSet::new();
        for candidate in &candidates {
            if candidate.key.is_empty()
                || !keys.insert(&candidate.key)
                || candidate
                    .estimate
                    .into_iter()
                    .chain(candidate.upper)
                    .any(|v| !v.is_finite())
            {
                return Err("invalid decision candidate report".into());
            }
        }
        if chosen_executable_lower.is_some_and(|v| !v.is_finite())
            || omissions.is_empty()
            || omissions.iter().any(String::is_empty)
        {
            return Err("invalid decision bound or missing scope explanation".into());
        }
        let chosen = chosen_candidate
            .as_ref()
            .and_then(|key| candidates.iter().find(|c| &c.key == key));
        if chosen_candidate.is_some() && chosen.is_none_or(|c| !c.selectable)
            || chosen_executable_lower.is_some() && chosen.is_none()
            || chosen
                .and_then(|c| c.upper)
                .zip(chosen_executable_lower)
                .is_some_and(|(upper, lower)| lower > upper)
        {
            return Err("decision lower bound has no matching selectable candidate".into());
        }
        let (candidate_gap, candidate_gap_unknown) = if candidates.is_empty() {
            (
                None,
                Some("no candidate comparison at this boundary".into()),
            )
        } else if chosen.is_none() {
            (
                None,
                Some("selected exit has no same-continuation candidate bound".into()),
            )
        } else if chosen_executable_lower.is_none() {
            (
                None,
                Some("selected executable-policy lower bound is unknown".into()),
            )
        } else if candidates.iter().any(|c| c.upper.is_none()) {
            (
                None,
                Some("at least one candidate Q upper bound is unknown".into()),
            )
        } else {
            let upper = candidates
                .iter()
                .filter_map(|c| c.upper)
                .max_by(f64::total_cmp)
                .ok_or("empty candidate upper bound")?;
            match cell_enclosure::Interval::point(upper).sub(cell_enclosure::Interval::point(
                chosen_executable_lower.ok_or("missing chosen lower")?,
            )) {
                Ok(gap) if gap.upper.is_finite() => (Some(gap.upper.max(0.0)), None),
                _ => (
                    None,
                    Some("candidate gap exceeds numerical reporting range".into()),
                ),
            }
        };
        Ok(Self {
            continuation,
            candidates,
            chosen_candidate,
            chosen_executable_lower,
            safe_policy_advantage: None,
            candidate_gap,
            candidate_gap_unknown,
            scope_gap: None,
            template_scope_upper: None,
            omissions,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decision {
    pub time: f64,
    pub state: State,
    pub choice: Choice,
    pub value: f64,
    pub continuation_value: f64,
    pub next_review: f64,
    /// Advantage of the chosen action over the no-new-risk value:
    /// Q̂(S,a) − Ŵ(S). `None` when the baseline itself is chosen or no
    /// supported restricted value was given.
    pub advantage: Option<f64>,
    /// Certified B_V + B_W for the paired advantage, or None when a
    /// component is missing or only supported by empirical estimates.
    pub epsilon_a: Option<f64>,
    /// Required in serialized decisions; legacy output without a scope report
    /// cannot silently acquire a new completeness claim.
    pub error_report: DecisionErrorReport,
    /// Algebraic residual rho = T - Qhat_T of the numerical candidate.
    /// Cumulative error at random review times and an unresolved stopping
    /// shortfall are separate; this is not a global policy-loss certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residual: Option<f64>,
    /// The ranking was not identified before the value window (lead not
    /// above `Gate::ranking_margin`): the safe exit was taken instead.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unidentified: bool,
}




#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Refinement {
    pub maximum_rounds: usize,
    pub maximum_cells_per_axis: usize,
    pub value_tolerance: f64,
}




#[cfg(test)]
mod tests {
    #[test]
    fn decision_gap_requires_every_upper_and_the_selected_policy_lower() {
        let candidates = vec![
            super::DecisionCandidateBound {
                key: "keep:0.1".into(),
                estimate: Some(1.5),
                upper: Some(2.0),
                selectable: true,
            },
            super::DecisionCandidateBound {
                key: "cancel:now".into(),
                estimate: Some(2.5),
                upper: Some(3.0),
                selectable: true,
            },
        ];
        let report = |rows, chosen, lower| {
            super::DecisionErrorReport::from_bounds(
                super::DecisionContinuation::JointGated,
                rows,
                chosen,
                lower,
                vec!["uncovered prices, sizes and review times".into()],
            )
        };
        let bounded = report(candidates.clone(), Some("keep:0.1".into()), Some(1.0)).unwrap();
        assert!(bounded.candidate_gap.unwrap() >= 2.0);
        assert!(bounded.scope_gap.is_none());
        assert!(bounded.candidate_gap_unknown.is_none());
        let mut incomplete = candidates.clone();
        incomplete[1].upper = None;
        incomplete[1].selectable = false;
        let unknown = report(incomplete, Some("keep:0.1".into()), Some(1.0)).unwrap();
        assert!(unknown.candidate_gap.is_none());
        assert!(unknown.candidate_gap_unknown.unwrap().contains("upper"));
        assert!(
            report(candidates.clone(), Some("keep:0.1".into()), None)
                .unwrap()
                .candidate_gap
                .is_none()
        );
        assert!(
            report(candidates.clone(), None, None)
                .unwrap()
                .candidate_gap
                .is_none()
        );
        assert!(report(candidates.clone(), None, Some(1.0)).is_err());
        assert!(report(candidates, Some("keep:0.1".into()), Some(4.0)).is_err());
    }

    #[test]
    fn selected_policy_lower_skips_unrelated_errors_and_rejects_truncated_paths() {
        struct Graph;

        impl SparseInformationModel for Graph {
            type State = u8;

            fn version(&self) -> Result<String> {
                Ok("selected-policy-test".into())
            }

            fn validate_state(&self, time: f64, state: &u8) -> Result<()> {
                if time != f64::from(*state) {
                    return Err("test state clock mismatch".into());
                }
                Ok(())
            }

            fn terminal(&self, _: f64, _: &u8) -> Result<SparseTerminal> {
                Ok(SparseTerminal {
                    value: 0.0,
                    error: Some(0.0),
                })
            }

            fn budget_leaf(&self, _: f64, _: &u8) -> Result<Option<SparseTerminal>> {
                Ok(Some(SparseTerminal {
                    value: 0.0,
                    error: Some(4.0),
                }))
            }

            fn actions(&self, _: f64, _: f64, state: &u8) -> Result<Vec<SparseAction<u8>>> {
                let action = |id: &str, reward, local_error| SparseAction {
                    id: id.into(),
                    outcomes: vec![SparseOutcome {
                        probability: 1.0,
                        duration: 1.0,
                        state: *state + 1,
                        reward,
                    }],
                    local_error,
                };
                Ok(if *state == 0 {
                    vec![action("post", 0.0, Some(0.0))]
                } else {
                    vec![
                        action("keep", 3.0, Some(0.0)),
                        action("alternative", 0.0, None),
                    ]
                })
            }
        }

        let mut options = SparseOptions {
            end: 2.0,
            maximum_states: 10,
            maximum_actions: 2,
            maximum_outcomes: 1,
            maximum_depth: 3,
        };
        let solution = solve_sparse(&Graph, 0.0, &0, &options).unwrap();
        validate_sparse(&Graph, &solution, &options).unwrap();
        let mut forged = solution.clone();
        forged.nodes[forged.root].actions[0].policy_error = Some(0.25);
        assert!(validate_sparse(&Graph, &forged, &options).is_err());
        let mut forged = solution.clone();
        forged.nodes[forged.root].actions[0].policy_error = None;
        assert!(validate_sparse(&Graph, &forged, &options).is_err());
        let candidate = &solution.nodes[solution.root].actions[0];
        assert!(candidate.lower.is_none(), "the optimum error is unknown");
        let lower = candidate.executable_policy_lower();
        assert!(lower.is_some_and(|lower| lower > 2.9 && lower <= 3.0));
        assert!(SafePolicyAdvantage::certify(lower, Some(1.0)).is_some());

        options.maximum_depth = 1;
        let truncated = solve_sparse(&Graph, 0.0, &0, &options).unwrap();
        let candidate = &truncated.nodes[truncated.root].actions[0];
        assert!(candidate.lower.is_some(), "the value leaf has an enclosure");
        assert!(candidate.executable_policy_lower().is_none());
    }

    #[test]
    fn positive_policy_advantage_is_independent_of_both_action_gaps() {
        let mut report = super::DecisionErrorReport::from_bounds(
            super::DecisionContinuation::JointRootedWindow,
            vec![
                super::DecisionCandidateBound {
                    key: "post:1".into(),
                    estimate: Some(2.0),
                    upper: None,
                    selectable: true,
                },
                super::DecisionCandidateBound {
                    key: "post:2".into(),
                    estimate: None,
                    upper: None,
                    selectable: false,
                },
            ],
            Some("post:1".into()),
            Some(1.5),
            vec!["full price, size and review scope is unknown".into()],
        )
        .unwrap();
        report.safe_policy_advantage =
            super::SafePolicyAdvantage::certify(report.chosen_executable_lower, Some(1.0));
        assert!(report.safe_policy_advantage.is_some());
        assert!(report.candidate_gap.is_none());
        assert!(report.scope_gap.is_none());
        assert!(report.scope_gap.is_none());

        let wire = serde_json::to_value(&report).unwrap();
        let decoded: super::DecisionErrorReport = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, report);
        for (lower, upper) in [
            (Some(1.0), Some(1.0)),
            (Some(0.0), Some(1.0)),
            (Some(1.5), None),
            (None, Some(1.0)),
            (Some(f64::INFINITY), Some(1.0)),
        ] {
            assert!(super::SafePolicyAdvantage::certify(lower, upper).is_none());
        }
        assert!(super::SafePolicyAdvantage::certify(Some(1.0_f64.next_up()), Some(1.0)).is_some());
    }

    #[test]
    fn decision_serialization_requires_explicit_unknown_scope_and_bounds() {
        let decision = super::Decision {
            time: 0.0,
            state: super::State {
                mode: 0,
                coordinates: vec![],
            },
            choice: super::Choice::Boundary,
            value: 0.0,
            continuation_value: 0.0,
            next_review: 1.0,
            advantage: None,
            epsilon_a: None,
            residual: None,
            unidentified: true,
            error_report: super::DecisionErrorReport::from_bounds(
                super::DecisionContinuation::Boundary,
                vec![],
                None,
                None,
                vec!["no lawful-action coverage proof".into()],
            )
            .unwrap(),
        };
        let encoded = serde_json::to_value(&decision).unwrap();
        assert!(encoded["error_report"]["scope_gap"].is_null());
        assert!(serde_json::from_value::<super::Decision>(encoded.clone()).is_ok());
        let mut legacy = encoded.clone();
        legacy.as_object_mut().unwrap().remove("error_report");
        assert!(serde_json::from_value::<super::Decision>(legacy).is_err());
        for required in [
            "candidate_gap",
            "scope_gap",
            "template_scope_upper",
            "chosen_executable_lower",
            "candidate_gap_unknown",
        ] {
            let mut incomplete = encoded.clone();
            incomplete["error_report"]
                .as_object_mut()
                .unwrap()
                .remove(required);
            assert!(
                serde_json::from_value::<super::Decision>(incomplete).is_err(),
                "{required}"
            );
        }
    }

    use super::*;

    fn simplex_domain(cells: usize, prefix: usize) -> Domain {
        Domain {
            axes: vec![(0..=cells).map(|i| i as f64 / cells as f64).collect(); prefix],
            modes: 1,
            simplex_prefix: prefix,
            maximum_nodes: 1 << 24,
        }
    }
    fn lattice_index(cells: usize, k: &[usize]) -> usize {
        simplex_rank(cells, k).unwrap()
    }

    /// A lattice point of the posterior mesh interpolates to itself alone:
    /// no rounding vertex (in particular none outside the simplex), and no
    /// refusal of a lattice point whose coordinate sum rounds above 1.
    #[test]
    fn posterior_lattice_points_interpolate_to_their_own_vertex() {
        let mut failures = vec![];
        for (prefix, cells_range) in [(1, 2..=40), (2, 2..=40), (3, 2..=30)] {
            for cells in cells_range {
                let domain = simplex_domain(cells, prefix);
                let mut k = vec![0; prefix];
                loop {
                    if k.iter().sum::<usize>() <= cells {
                        let state = State {
                            mode: 0,
                            coordinates: k.iter().map(|k| *k as f64 / cells as f64).collect(),
                        };
                        let expected = vec![(lattice_index(cells, &k), 1.0)];
                        match domain.weights(&state) {
                            Ok(w) if w == expected => {}
                            other => failures.push(format!("cells={cells} k={k:?}: {other:?}")),
                        }
                    }
                    // Next multi-index in [0, cells]^prefix.
                    let mut i = 0;
                    while i < prefix {
                        k[i] += 1;
                        if k[i] <= cells {
                            break;
                        }
                        k[i] = 0;
                        i += 1;
                    }
                    if i == prefix {
                        break;
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} lattice points, e.g. {:?}",
            failures.len(),
            &failures[..failures.len().min(5)]
        );
    }










    /// Off the lattice the stencil is a probability law on simplex vertices
    /// whose mean is the posterior (dependent rounding).
    #[test]
    fn posterior_stencil_is_a_mean_preserving_law_on_the_simplex() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut uniform = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        for (prefix, cells) in [(1, 7), (2, 25), (3, 28), (3, 30)] {
            let domain = simplex_domain(cells, prefix);
            for _ in 0..2000 {
                let mut masses: Vec<f64> = (0..=prefix).map(|_| uniform()).collect();
                let total: f64 = masses.iter().sum();
                masses.iter_mut().for_each(|m| *m /= total);
                let state = State {
                    mode: 0,
                    coordinates: masses[..prefix].to_vec(),
                };
                let weights = domain.weights(&state).unwrap();
                let mass: f64 = weights.iter().map(|(_, w)| w).sum();
                assert!((mass - 1.0).abs() < 1e-12);
                let mut mean = vec![0.0; prefix];
                for (index, w) in &weights {
                    assert!(*w > 0.0);
                    let vertex = domain.point(*index).unwrap();
                    assert!(vertex.coordinates.iter().sum::<f64>() <= 1.0 + 1e-12);
                    for (m, x) in mean.iter_mut().zip(&vertex.coordinates) {
                        *m += w * x;
                    }
                }
                for (m, p) in mean.iter().zip(&state.coordinates) {
                    assert!((m - p).abs() < 1e-12, "{mean:?} vs {:?}", state.coordinates);
                }
            }
        }
    }

    /// Independent review (simplex_weights, minor residue): off the lattice
    /// about 0.4% of queries got an extra vertex of weight ~2.2e-16 whose
    /// bookkeeping coordinates (implicit one included) summed to c − 1:
    /// with cells = 7 at p = (0.27465…, 0.06028…, 0.66506…) the interval
    /// stencil produced (1, 1, 4 | implicit 0), stored as the lattice node
    /// (1, 1, 4), which couples a neighbouring node's support into the
    /// stencil. The rounding stencil has at most d + 1 vertices (one per
    /// break interval of [0, 1), at most d + 1 breaks), each of weight far
    /// above rounding.
    #[test]
    fn posterior_stencil_has_no_rounding_vertex_off_the_lattice() {
        let domain = simplex_domain(7, 3);
        let state = State {
            mode: 0,
            coordinates: vec![0.2746536119626621, 0.06028411043897601, 0.6650622775983619],
        };
        let weights = domain.weights(&state).unwrap();
        assert!(weights.len() <= 4, "{weights:?}");
        assert!(weights.iter().all(|(_, w)| *w > 1e-12), "{weights:?}");
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut uniform = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let mut bad = vec![];
        let mut checked = 0;
        while checked < 100_000 {
            let cells = 2 + (uniform() * 39.0) as usize;
            let prefix = 1 + (uniform() * 4.0) as usize;
            let mut masses: Vec<f64> = (0..=prefix).map(|_| -uniform().max(1e-300).ln()).collect();
            if uniform() < 0.3 {
                masses[prefix] = 0.0;
            }
            if uniform() < 0.2 {
                masses[(uniform() * prefix as f64) as usize] = 0.0;
            }
            let total: f64 = masses.iter().sum();
            if total == 0.0 {
                continue;
            }
            let domain = simplex_domain(cells, prefix);
            let state = State {
                mode: 0,
                coordinates: masses[..prefix].iter().map(|m| m / total).collect(),
            };
            let weights = domain.weights(&state).unwrap();
            checked += 1;
            if weights.len() > prefix + 1 || weights.iter().any(|(_, w)| *w <= 1e-12) {
                bad.push((cells, state.coordinates, weights));
            }
        }
        assert!(
            bad.is_empty(),
            "{} stencils, e.g. {:?}",
            bad.len(),
            &bad[..bad.len().min(2)]
        );
    }
    #[test]
    fn empirical_changes_and_declared_text_are_not_upper_bound_proofs() {
        let terms = [
            ErrorTerm {
                money: 0.0,
                source: ErrorSource::GridRefinement {
                    nodes: 2,
                    refined_nodes: 3,
                    compared_points: 3,
                    observed_change: 0.0,
                    factor: 4.0,
                },
            },
            ErrorTerm {
                money: 1.0,
                source: ErrorSource::Declared {
                    evidence_sha256: "a".repeat(64),
                    description: "a source is not a theorem".into(),
                },
            },
        ];
        for term in terms {
            term.validate().unwrap();
            assert!(!term.certifies_upper_bound());
        }
        let event = ErrorTerm {
            money: 1.0,
            source: ErrorSource::MultiEventStep { bound: 1.0 },
        };
        assert!(event.certifies_upper_bound());
        let mut wrong_scope = ErrorBudget::unknown();
        wrong_scope.interpolation = Some(event);
        assert!(wrong_scope.validate().is_err());
        assert!(wrong_scope.total().is_none());
    }

    #[test]
    fn controlled_static_axis_does_not_claim_zero_exit_probability() {
        let bound = ExitBound {
            end: 1.0,
            amplitude: 1.0,
            probability: 0.01,
            axes: vec![ExitAxis {
                axis: 0,
                lower: 0.0,
                upper: 1.0,
                drift_up: 0.0,
                drift_down: 0.0,
                variance: 0.0,
                lower_sealed: true,
                upper_sealed: true,
                controlled: true,
            }],
        };
        let state = State {
            mode: 0,
            coordinates: vec![0.5],
        };
        assert_eq!(bound.probability_at(0.0, &state), 1.0);
        let mut budget = ErrorBudget::unknown();
        budget.state_truncation = Some(ErrorTerm {
            money: 0.01,
            source: ErrorSource::TruncationExtension {
                extended_axes: vec![0],
                compared_points: 1,
                observed_change: 0.0,
                factor: 2.0,
                exit: Some(bound),
            },
        });
        assert!(!budget.covers(0.0, &state));
    }


}

#[cfg(test)]
mod sparse_bellman_invariants {
    use super::*;


    #[test]
    fn sparse_error_intervals_reject_overflow_and_preserve_unknown() {
        assert_eq!(sparse_interval(3.0, None).unwrap(), (None, None));
        assert_eq!(
            sparse_interval(3.0, Some(0.5)).unwrap(),
            (Some(2.5_f64.next_down()), Some(3.5_f64.next_up()))
        );
        assert!(sparse_interval(f64::MAX, Some(f64::MAX)).is_err());
        assert!(sparse_interval(f64::MAX, Some(0.0)).is_err());
        assert!(sparse_interval(0.0, Some(-1.0)).is_err());
        assert!(sparse_interval(0.0, Some(f64::NAN)).is_err());
    }

    #[test]
    fn normalized_sparse_weights_bound_signed_values_and_future_errors() {
        let small = 2_f64.powi(-53);
        let outcomes = vec![
            SparseOutcome {
                probability: 1.0,
                duration: 1.0,
                state: 0,
                reward: 0.0,
            },
            SparseOutcome {
                probability: small,
                duration: 1.0,
                state: 0,
                reward: 0.0,
            },
        ];
        let weights = SparseWeights::new(&outcomes).unwrap();
        assert_eq!(weights.sum, 1.0);
        assert_eq!(weights.mass(1.0).nominal, 1.0);
        assert!(weights.mass(1.0).bounds.lower < 1.0);
        // Exact weight is 1/(1+2^-53), below 1. A value or error
        // propagated using only the rounded nominal weight misses this gap.
        for child in [1.0, -1.0] {
            let step = SparseBellmanStep::new(0.0, weights.mass(1.0), 0.0, child, true).unwrap();
            let error = step
                .propagate(Some(0.0), Some(0.0), weights.mass(1.0))
                .unwrap()
                .unwrap();
            assert!(error >= small / 2.0);
        }
        // The second exact normalized weight is positive even though the
        // nominal denominator rounded to one, and future uncertainty follows it.
        let tiny = weights.mass(small);
        let step = SparseBellmanStep::new(0.0, tiny, 0.0, 0.0, true).unwrap();
        assert!(step.propagate(Some(0.0), Some(1.0), tiny).unwrap().unwrap() >= tiny.bounds.upper);
    }

    #[test]
    fn validation_orders_signed_zero_impulses_and_does_not_require_terminal_rank() {
        struct Impulse;
        impl SparseInformationModel for Impulse {
            type State = u8;
            fn version(&self) -> Result<String> {
                Ok("signed-zero-impulse".into())
            }
            fn validate_state(&self, _: f64, _: &u8) -> Result<()> {
                Ok(())
            }
            fn intervention_rank(&self, state: &u8) -> Result<u64> {
                if *state == 2 {
                    Err("terminal rank unavailable".into())
                } else {
                    Ok(u64::from(1 - state))
                }
            }
            fn terminal(&self, _: f64, _: &u8) -> Result<SparseTerminal> {
                Ok(SparseTerminal {
                    value: 1.0,
                    error: Some(0.0),
                })
            }
            fn actions(&self, _: f64, _: f64, state: &u8) -> Result<Vec<SparseAction<u8>>> {
                Ok(vec![SparseAction {
                    id: "advance".into(),
                    local_error: Some(0.0),
                    outcomes: vec![SparseOutcome {
                        probability: 1.0,
                        duration: if *state == 0 { 0.0 } else { 1.0 },
                        state: state + 1,
                        reward: 0.0,
                    }],
                }])
            }
        }
        let options = options(1.0);
        let solved = solve_sparse(&Impulse, -0.0, &0, &options).unwrap();
        validate_sparse(&Impulse, &solved, &options).unwrap();
    }

    struct CausalClock;
    impl SparseInformationModel for CausalClock {
        type State = u64;
        fn version(&self) -> Result<String> {
            Ok("causal-clock-invariant".into())
        }
        fn validate_state(&self, _: f64, _: &u64) -> Result<()> {
            Ok(())
        }
        fn terminal(&self, _: f64, state: &u64) -> Result<SparseTerminal> {
            Ok(SparseTerminal {
                value: *state as f64,
                error: None,
            })
        }
        fn actions(&self, _: f64, remaining: f64, state: &u64) -> Result<Vec<SparseAction<u64>>> {
            Ok(vec![SparseAction {
                id: "advance".into(),
                outcomes: vec![SparseOutcome {
                    probability: 1.0,
                    duration: remaining.min(1.0),
                    state: state + 1,
                    reward: 0.0,
                }],
                local_error: Some(0.0),
            }])
        }
    }
    #[test]
    fn sparse_long_causal_chain_uses_declared_capacity_and_keeps_unknown_error() {
        let options = SparseOptions {
            end: 10_000.0,
            maximum_states: 10_001,
            maximum_actions: 1,
            maximum_outcomes: 1,
            maximum_depth: 10_000,
        };
        let solution = solve_sparse(&CausalClock, 0.0, &0, &options).unwrap();
        assert_eq!(solution.nodes.len(), 10_001);
        let root = &solution.nodes[solution.root];
        assert_eq!(root.value, 10_000.0);
        assert_eq!(root.maximum_expected_reviews, 10_000.0);
        assert_eq!(root.error, None);
        let mut shallow = options;
        shallow.maximum_depth = 2;
        assert!(
            solve_sparse(&CausalClock, 0.0, &0, &shallow)
                .unwrap_err()
                .contains("capacity")
        );
    }

    struct FiniteObservationContract {
        constrained: bool,
        random_reviews: bool,
    }
    impl SparseInformationModel for FiniteObservationContract {
        type State = f64; // Posterior mass, never a sampled physical state.
        fn version(&self) -> Result<String> {
            Ok("fixed-kernel-invariant".into())
        }
        fn validate_state(&self, time: f64, state: &f64) -> Result<()> {
            if !time.is_finite() || !state.is_finite() || !(0.0..=1.0).contains(state) {
                return Err("invalid posterior".into());
            }
            Ok(())
        }
        fn terminal(&self, _: f64, _: &f64) -> Result<SparseTerminal> {
            Ok(SparseTerminal {
                value: 0.0,
                error: Some(if self.random_reviews { 0.2 } else { 0.0 }),
            })
        }
        fn actions(
            &self,
            time: f64,
            remaining: f64,
            state: &f64,
        ) -> Result<Vec<SparseAction<f64>>> {
            let one = |id: &str, reward| SparseAction {
                id: id.into(),
                local_error: Some(0.0),
                outcomes: vec![SparseOutcome {
                    probability: 1.0,
                    duration: remaining,
                    state: *state,
                    reward,
                }],
            };
            if self.random_reviews {
                let outcomes = if time == 0.0 {
                    vec![
                        SparseOutcome {
                            probability: 0.5,
                            duration: 1.0,
                            state: *state,
                            reward: 0.0,
                        },
                        SparseOutcome {
                            probability: 0.5,
                            duration: 2.0,
                            state: *state,
                            reward: 0.0,
                        },
                    ]
                } else {
                    vec![SparseOutcome {
                        probability: 1.0,
                        duration: remaining,
                        state: *state,
                        reward: 0.0,
                    }]
                };
                return Ok(vec![SparseAction {
                    id: "wait".into(),
                    outcomes,
                    local_error: Some(0.1),
                }]);
            }
            if self.constrained {
                let mut actions = vec![one("baseline", 0.0)];
                if *state >= 0.5 {
                    actions.push(one("qualified", 1.0));
                }
                return Ok(actions);
            }
            Ok(vec![one("left", *state), one("right", 1.0 - state)])
        }
    }
    fn options(end: f64) -> SparseOptions {
        SparseOptions {
            end,
            maximum_states: 16,
            maximum_actions: 2,
            maximum_outcomes: 2,
            maximum_depth: 4,
        }
    }
    #[test]
    fn hidden_physical_states_share_one_action_and_nonconvex_legal_sets_remain_local() {
        let model = FiniteObservationContract {
            constrained: false,
            random_reviews: false,
        };
        let solved = solve_sparse(&model, 0.0, &0.5, &options(1.0)).unwrap();
        assert_eq!(solved.nodes[solved.root].value, 0.5); // Clairvoyant per-branch max would be 1.
        let constrained = FiniteObservationContract {
            constrained: true,
            random_reviews: false,
        };
        for (posterior, expected) in [(0.49, 0.0), (0.5, 1.0), (0.51, 1.0)] {
            let solved = solve_sparse(&constrained, 0.0, &posterior, &options(1.0)).unwrap();
            assert_eq!(solved.nodes[solved.root].value, expected);
        }
    }
    #[test]
    fn reusable_continuation_rechecks_domain_values_and_conditional_errors() {
        let model = FiniteObservationContract {
            constrained: false,
            random_reviews: true,
        };
        let options = options(2.0);
        let solved = solve_sparse(&model, 0.0, &0.5, &options).unwrap();
        let index = validate_sparse(&model, &solved, &options).unwrap();
        assert_eq!(index.len(), solved.nodes.len());
        assert_eq!(index[&model.state_key(0.0, &0.5).unwrap()], solved.root);
        let mut forged = solved.clone();
        forged.nodes[forged.root].error = Some(0.0);
        assert!(validate_sparse(&model, &forged, &options).is_err());
        let mut forged = solved.clone();
        forged.nodes[forged.root].actions[0].value += 1.0;
        assert!(validate_sparse(&model, &forged, &options).is_err());
        let mut forged = solved.clone();
        forged.nodes[forged.root].actions[0].policy_error = Some(f64::NAN);
        assert!(validate_sparse(&model, &forged, &options).is_err());
        let mut forged = solved.clone();
        forged.nodes[forged.root].actions[0].policy_error = Some(f64::INFINITY);
        assert!(validate_sparse(&model, &forged, &options).is_err());
        let mut open = solved.clone();
        open.nodes.pop();
        assert!(validate_sparse(&model, &open, &options).is_err());
        let mut stale = solved.clone();
        stale.model_version.push('x');
        assert!(validate_sparse(&model, &stale, &options).is_err());
        let mut limited = options.clone();
        limited.maximum_states = 1;
        assert!(compute_deadline(
            &validate_sparse(&model, &solved, &limited).unwrap_err()
        ));
    }
    #[test]
    fn memoized_suffix_still_counts_toward_longest_path_capacity() {
        struct UnequalPaths;
        impl SparseInformationModel for UnequalPaths {
            type State = u8;
            fn version(&self) -> Result<String> {
                Ok("unequal-path-contract".into())
            }
            fn validate_state(&self, _: f64, state: &u8) -> Result<()> {
                if *state > 3 {
                    return Err("invalid finite state".into());
                }
                Ok(())
            }
            fn terminal(&self, _: f64, _: &u8) -> Result<SparseTerminal> {
                Ok(SparseTerminal {
                    value: 0.0,
                    error: Some(0.0),
                })
            }
            fn actions(&self, _: f64, _: f64, state: &u8) -> Result<Vec<SparseAction<u8>>> {
                let outcome = |probability, duration, state| SparseOutcome {
                    probability,
                    duration,
                    state,
                    reward: 0.0,
                };
                Ok(vec![SparseAction {
                    id: "review".into(),
                    local_error: Some(0.0),
                    outcomes: match state {
                        // The shared suffix is first cached through a short path.
                        0 => vec![outcome(0.5, 2.0, 2), outcome(0.5, 1.0, 1)],
                        1 => vec![outcome(1.0, 1.0, 2)],
                        2 => vec![outcome(1.0, 1.0, 3)],
                        _ => return Err("terminal has no action".into()),
                    },
                }])
            }
        }
        let mut capacity = options(3.0);
        capacity.maximum_depth = 2;
        assert!(compute_deadline(
            &solve_sparse(&UnequalPaths, 0.0, &0, &capacity).unwrap_err()
        ));
        capacity.maximum_depth = 3;
        let solved = solve_sparse(&UnequalPaths, 0.0, &0, &capacity).unwrap();
        validate_sparse(&UnequalPaths, &solved, &capacity).unwrap();
        // Later-first multi-seed construction must enforce the same budget.
        capacity.maximum_depth = 2;
        assert!(compute_deadline(
            &solve_sparse_domain(&UnequalPaths, &[(2.0, 2), (0.0, 0)], &capacity).unwrap_err()
        ));
    }
    #[test]
    fn shared_seed_support_preserves_discontinuous_legal_sets() {
        let model = FiniteObservationContract {
            constrained: true,
            random_reviews: false,
        };
        let options = options(1.0);
        let solved = solve_sparse_domain(&model, &[(0.0, 0.49), (0.0, 0.5)], &options).unwrap();
        let index = validate_sparse(&model, &solved, &options).unwrap();
        assert_eq!(
            solved.nodes[index[&model.state_key(0.0, &0.49).unwrap()]].value,
            0.0
        );
        assert_eq!(
            solved.nodes[index[&model.state_key(0.0, &0.5).unwrap()]].value,
            1.0
        );
    }
    #[test]
    fn random_review_counts_and_errors_follow_each_outcomes_own_duration() {
        let model = FiniteObservationContract {
            constrained: false,
            random_reviews: true,
        };
        let solved = solve_sparse(&model, 0.0, &0.5, &options(2.0)).unwrap();
        let root = &solved.nodes[solved.root];
        assert_eq!(solved.nodes.len(), 3); // The same terminal posterior is memoized.
        assert_eq!(root.maximum_expected_reviews, 1.5);
        assert!((root.error.unwrap() - 0.35).abs() < 1e-12);
        assert_eq!(root.actions[0].successors.len(), 2);
        let mut limited = options(2.0);
        limited.maximum_states = 2;
        assert!(
            solve_sparse(&model, 0.0, &0.5, &limited)
                .unwrap_err()
                .contains("capacity")
        );
    }

    #[test]
    fn rare_positive_review_branch_cannot_round_its_count_away() {
        struct RareReview;
        impl SparseInformationModel for RareReview {
            type State = u8;
            fn version(&self) -> Result<String> {
                Ok("rare-review-count-invariant".into())
            }
            fn validate_state(&self, _: f64, state: &u8) -> Result<()> {
                if *state <= 2 {
                    Ok(())
                } else {
                    Err("invalid fixed review state".into())
                }
            }
            fn terminal(&self, _: f64, _: &u8) -> Result<SparseTerminal> {
                Ok(SparseTerminal {
                    value: 0.0,
                    error: Some(0.0),
                })
            }
            fn actions(&self, _: f64, remaining: f64, state: &u8) -> Result<Vec<SparseAction<u8>>> {
                let p = 2_f64.powi(-53);
                let outcomes = if *state == 0 {
                    vec![
                        SparseOutcome {
                            probability: 1.0 - p,
                            duration: remaining,
                            state: 2,
                            reward: 0.0,
                        },
                        SparseOutcome {
                            probability: p,
                            duration: 1.0,
                            state: 1,
                            reward: 0.0,
                        },
                    ]
                } else {
                    vec![SparseOutcome {
                        probability: 1.0,
                        duration: remaining,
                        state: 2,
                        reward: 0.0,
                    }]
                };
                Ok(vec![SparseAction {
                    id: "review".into(),
                    local_error: Some(0.0),
                    outcomes,
                }])
            }
        }
        let options = options(2.0);
        let mut solved = solve_sparse(&RareReview, 0.0, &0, &options).unwrap();
        let root = &solved.nodes[solved.root];
        // Exact E[N]=1+2^-53, which rounds to 1 with nearest-even addition.
        assert_eq!(1.0 + 2_f64.powi(-53), 1.0);
        assert_eq!(root.maximum_expected_reviews, 1.0_f64.next_up());
        validate_sparse(&RareReview, &solved, &options).unwrap();
        solved.nodes[solved.root].maximum_expected_reviews = 1.0;
        solved.nodes[solved.root].actions[0].maximum_expected_reviews = 1.0;
        assert!(validate_sparse(&RareReview, &solved, &options).is_err());

        // Exact zero contributions stay zero, while the denominator uses a
        // lower enclosure of the full weight sum rather than its rounded sum.
        assert_eq!(sparse_nonnegative_product_upper(0.0, 1.0).unwrap(), 0.0);
        assert_eq!(sparse_nonnegative_product_upper(1.0, 0.0).unwrap(), 0.0);
        let lower = sparse_nonnegative_sum(1.0, 2_f64.powi(-53), false).unwrap();
        assert_eq!(lower, 1.0);
        assert_eq!(sparse_nonnegative_sum(1.0, 1.0, true).unwrap(), 2.0);
    }
}
