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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Observable economic stopping rule inside the fixed horizon. A budget cut
    /// never satisfies this predicate solely because expansion was interrupted.
    fn stopped(&self, _time: f64, _state: &Self::State) -> Result<bool> {
        Ok(false)
    }
    fn terminal(&self, time: f64, state: &Self::State) -> Result<SparseTerminal>;
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        state: &Self::State,
    ) -> Result<Vec<SparseAction<Self::State>>>;
    /// A certified value enclosure for a state the solver will not expand.
    /// Every modeled admissible policy's value from (time, state) lies in
    /// [value − error, value + error]. A missing enclosure or error is a
    /// compute refusal. This method supplies neither a choice nor path risk.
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
    /// Diagnostic root search can omit a failed row and report it separately.
    /// Certified solves leave this disabled so a partial menu cannot bound
    /// the complete optimum.
    fn omit_root_action(&self, _id: &str, _reason: &str) -> bool {
        false
    }
    /// Optionally reorder the unevaluated root rows using complete row values.
    /// This can spend a finite search budget on refinement. It never prunes
    /// a row or changes any continuation action.
    fn refine_root_order(
        &self,
        _valued: &[SparseActionValue],
        _remaining: &mut [SparseAction<Self::State>],
    ) -> Result<bool> {
        Ok(false)
    }
    /// Retain the represented edge weights for downstream policy diagnostics.
    fn retain_edge_weights(&self) -> bool {
        false
    }

    /// A zero-time impulse must strictly decrease this durable resource rank.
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
    /// A proved conditional local Bellman error in money atoms, supplied by
    /// the kernel for the complete stopped row (reward, duration, observation
    /// and successor information state). That continuation class must
    /// include both optimized and fixed-policy continuations for the bounds
    /// exposed by the sparse solver. Missing proof is represented by None.
    pub local_error: Option<f64>,
    /// Sum of local first-arrival CME/FSP L1 bounds on the propagated silent
    /// submeasures. Excludes mark evaluation, observation projection,
    /// mesh timing and valuation error.
    /// None means a bound is unavailable or the diagnostic is inapplicable.
    pub first_arrival_numerical_error: Option<f64>,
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
    /// In-memory diagnostics from the source action. Numeric certificates and
    /// policy identities continue to use only the serialized Bellman values.
    #[serde(skip)]
    pub first_arrival_numerical_error: Option<f64>,
    /// This action followed by the same graph's no-new-risk policy.
    /// A model-domain value, not an executable lower or an all-safe upper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restricted: Option<SparseRestricted>,
    /// Upper bound on expected reviews under the worst subsequent legal policy,
    /// using the exact normalization of the supplied floating weights.
    pub maximum_expected_reviews: f64,
    pub successors: Vec<usize>,
    #[serde(skip)]
    pub(super) edge_weights: Vec<cell_enclosure::Interval>,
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
/// Only reachable states are retained. At capacity, the complete state is
/// replaced by its certified fixed-horizon continuation when available.
/// Missing continuation evidence remains an explicit capacity error.
pub fn solve_sparse<M: SparseInformationModel>(
    model: &M,
    start: f64,
    initial: &M::State,
    options: &SparseOptions,
) -> Result<SparseSolution<M::State>> {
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
    let root = match builder.visit(start, initial, 0) {
        Ok(root) => root,
        Err(reason) if compute_deadline(&reason.to_string()) => {
            builder.nodes.clear();
            builder.depths.clear();
            builder.memo.clear();
            model.validate_state(start, initial)?;
            let key = model.state_key(start, initial)?;
            let leaf = if start == options.end || model.stopped(start, initial)? {
                model.terminal(start, initial)?
            } else {
                model.budget_leaf(start, initial)?
                    .filter(|value| value.error.is_some())
                    .ok_or(COMPUTE_DEADLINE)?
            };
            builder.store_leaf(key, start, initial, leaf)?.0
        }
        Err(reason) => return Err(reason),
    };
    let nodes = builder.nodes.into_iter()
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
pub(super) struct SparseWeights {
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
    pub(super) fn new<S>(outcomes: &[SparseOutcome<S>]) -> Result<Self> {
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

    pub(super) fn mass_bounds(&self, weight: f64) -> cell_enclosure::Interval {
        self.mass(weight).bounds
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
    edge_weights: Option<Vec<cell_enclosure::Interval>>,
}
impl SparseActionAccumulator {
    fn new(local_error: Option<f64>, retain_edge_weights: bool) -> Result<Self> {
        let error = sparse_error(local_error)?;
        Ok(Self {
            value: 0.0,
            error,
            policy_error: error,
            reviews: 1.0,
            successors: Vec::new(),
            edge_weights: retain_edge_weights.then(Vec::new),
        })
    }

    fn push<S>(
        &mut self,
        mass: SparseMass,
        reward: f64,
        child: &SparseNode<S>,
        terminal: bool,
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
        } else if terminal {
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
        if let Some(weights) = &mut self.edge_weights {
            weights.push(mass.bounds);
        }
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
            first_arrival_numerical_error: None,
            restricted: None,
            maximum_expected_reviews: self.reviews,
            successors: self.successors,
            edge_weights: self.edge_weights.unwrap_or_default(),
        })
    }
}
impl SparseRestricted {
    /// Both sides of the same restricted Bellman value. Never interpret a
    /// missing local or successor error as zero at the root.
    pub(crate) fn bounds(&self) -> Result<Option<cell_enclosure::Interval>> {
        let (lower, upper) = sparse_interval(self.value, self.error)?;
        Ok(lower
            .zip(upper)
            .map(|(lower, upper)| cell_enclosure::Interval { lower, upper }))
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
    tracks_restricted: bool,
}
struct SparseEvaluation<S> {
    /// Restricted accumulator when the action is admitted; None otherwise,
    /// or once a successor has no restricted value.
    restricted: Option<SparseRestricted>,
    action: SparseAction<S>,
    weights: SparseWeights,
    node_checkpoint: usize,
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
        // Even a terminal or numerical leaf occupies a distinct graph slot.
        // The caller may collapse an existing frame, but must never allocate
        // an unbounded fan-out of leaves first and check the cap afterwards.
        if self.nodes.len() >= self.options.maximum_states {
            return Err(COMPUTE_DEADLINE.into());
        }
        let terminal = time == self.options.end || self.model.stopped(time, state)?;
        if terminal {
            let value = self.model.terminal(time, state)?;
            return self.store_leaf(key, time, state, value);
        }
        if depth >= self.options.maximum_depth {
            return self.store_budget_leaf(key, time, state);
        }
        let actions = match self.model.actions(time, self.options.end - time, state) {
            Ok(actions) => actions,
            Err(error) if compute_deadline(&error.to_string()) => {
                return self.store_budget_leaf(key, time, state);
            }
            Err(error) => return Err(error),
        };
        if actions.len() > self.options.maximum_actions
            || actions
                .iter()
                .any(|action| action.outcomes.len() > self.options.maximum_outcomes)
        {
            // Cut the whole state. A partial action set cannot upper-bound
            // the value over all modeled continuations.
            return self.store_budget_leaf(key, time, state);
        }
        if actions.is_empty() {
            return Err("empty sparse legal action domain".into());
        }
        let rank = self.model.intervention_rank(state)?;
        let mut ids = std::collections::BTreeSet::new();
        for action in &actions {
            if action.id.is_empty() || !ids.insert(action.id.clone()) || action.outcomes.is_empty()
            {
                return Err("invalid sparse action identity/outcome domain".into());
            }
        }
        let index = self.reserve_node(key);
        Ok((
            index,
            Some(SparseFrame {
                index,
                time,
                state: state.clone(),
                depth,
                rank,
                values: Vec::with_capacity(actions.len()),
                tracks_restricted: false,
                remaining: actions.into_iter(),
                current: None,
            }),
        ))
    }
    fn reserve_node(&mut self, key: (u64, Vec<u8>)) -> usize {
        let index = self.nodes.len();
        self.memo.insert(key, index);
        self.nodes.push(None);
        self.depths.push(0);
        index
    }

    fn store_budget_leaf(
        &mut self,
        key: (u64, Vec<u8>),
        time: f64,
        state: &M::State,
    ) -> Result<(usize, Option<SparseFrame<M::State>>)> {
        let value = self
            .model
            .budget_leaf(time, state)?
            .filter(|value| value.error.is_some())
            .ok_or(COMPUTE_DEADLINE)?;
        self.store_leaf(key, time, state, value)
    }

    fn store_leaf(
        &mut self,
        key: (u64, Vec<u8>),
        time: f64,
        state: &M::State,
        terminal: SparseTerminal,
    ) -> Result<(usize, Option<SparseFrame<M::State>>)> {
        let index = self.reserve_node(key);
        self.finish_leaf(index, time, state, terminal)?;
        Ok((index, None))
    }

    fn finish_leaf(
        &mut self,
        index: usize,
        time: f64,
        state: &M::State,
        terminal: SparseTerminal,
    ) -> Result<()> {
        finite(terminal.value)?;
        sparse_interval(terminal.value, terminal.error)?;
        let error = sparse_error(terminal.error)?;
        self.depths[index] = 0;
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
        Ok(())
    }

    fn visit(&mut self, time: f64, state: &M::State, depth: usize) -> Result<usize> {
        let (root, frame) = self.begin(time, state, depth)?;
        // Legal long event chains use a bounded heap stack rather than
        // overflowing the process stack before the declared capacity.
        let mut stack: Vec<_> = frame.into_iter().collect();
        let mut root_refined = false;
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
                    accumulation: SparseActionAccumulator::new(
                        action.local_error, self.model.retain_edge_weights(),
                    )?,
                    action,
                    weights,
                    outcome: 0,
                    node_checkpoint: self.nodes.len(),
                });
            }
            let current = frame.current.as_mut().ok_or("missing sparse action")?;
            let Some(outcome) = current.action.outcomes.get(current.outcome) else {
                let evaluated = frame.current.take().ok_or("missing sparse action")?;
                let mut value = evaluated.accumulation.finish(evaluated.action.id)?;
                value.first_arrival_numerical_error = evaluated.action.first_arrival_numerical_error;
                value.restricted = evaluated.restricted;
                frame.values.push(value);
                if frame.depth == 0 && !root_refined && frame.remaining.len() > 1 {
                    root_refined = self.model.refine_root_order(
                        &frame.values, frame.remaining.as_mut_slice(),
                    )?;
                }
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
            let successor = self.begin(
                next_time,
                &outcome.state,
                frame.depth.checked_add(1).ok_or(COMPUTE_DEADLINE)?,
            );
            let (next, pending) = match successor {
                Ok(successor) => successor,
                Err(reason) => {
                    let diagnostic = reason.to_string();
                    if compute_deadline(&diagnostic) {
                        // A certified continuation may replace a complete
                        // subtree, but it never certifies a root choice.
                        loop {
                            if frame.depth == 0 && self.omit_failed_root_row(&mut frame, &diagnostic)? {
                                stack.push(frame);
                                break;
                            }
                            match self.model.budget_leaf(frame.time, &frame.state) {
                                Ok(Some(value)) if value.error.is_some() => {
                                    self.finish_leaf(frame.index, frame.time, &frame.state, value)?;
                                    self.rollback_nodes(frame.index + 1);
                                    break;
                                }
                                Ok(_) => (),
                                Err(e) if compute_deadline(&e) => (),
                                Err(e) => return Err(e),
                            }
                            frame = stack.pop().ok_or(COMPUTE_DEADLINE)?;
                        }
                    } else {
                        while let Some(parent) = stack.pop() {
                            frame = parent;
                        }
                        if frame.depth != 0 || !self.omit_failed_root_row(&mut frame, &diagnostic)? {
                            return Err(reason);
                        }
                        stack.push(frame);
                    }
                    continue;
                }
            };
            if let Some(pending) = pending {
                stack.push(frame);
                stack.push(pending);
                continue;
            }
            let child = self.nodes[next]
                .as_ref()
                .ok_or("missing sparse successor")?;
            let mass = current.weights.mass(outcome.probability);
            current.accumulation.push(
                mass,
                outcome.reward,
                child,
                child.time == self.options.end
                    || (child.choice.is_none() && self.model.stopped(child.time, &child.state)?),
                next,
            )?;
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
    fn rollback_nodes(&mut self, keep: usize) {
        self.nodes.truncate(keep);
        self.depths.truncate(keep);
        self.memo.retain(|_, index| *index < keep);
    }

    fn omit_failed_root_row(&mut self, frame: &mut SparseFrame<M::State>, reason: &str) -> Result<bool> {
        let row = frame.current.as_ref().ok_or("missing sparse root action")?;
        if !self.model.omit_root_action(&row.action.id, reason) {
            return Ok(false);
        }
        self.rollback_nodes(row.node_checkpoint);
        frame.current = None;
        Ok(true)
    }

    fn finish(&mut self, frame: SparseFrame<M::State>) -> Result<()> {
        if frame.values.is_empty() {
            return Err(COMPUTE_DEADLINE.into());
        }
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
            let admitted: Vec<&SparseRestricted> = frame
                .values
                .iter()
                .filter_map(|action| action.restricted.as_ref())
                .collect();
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
impl Flow {}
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
    /// Fixed-T Bellman window solved from the live joint posterior.
    JointRootedWindow,
    /// Direct stopped-row comparison on a closed finite model with fixed T/g.
    JointFiniteResidual,
    /// Structural enclosure for the live command-free policy through fixed T/g.
    JointStructuralPolicy,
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

/// Reference measure of the Bayes denominator. A marked density can exceed
/// one; it is not a probability and must never be added to a TV budget.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BellmanEvidenceUnit {
    ProbabilityMass,
    DensityPerSecond,
}

/// Error budget for incremental value at an already observed decision epoch.
/// TV covers the joint law of future-control state, excluding only accrued
/// additive wealth, which is accounted for separately. Escape is included in
/// TV, not an additional error term. Both are dimensionless.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionedBellmanBudget {
    pub evidence_unit: BellmanEvidenceUnit,
    pub normalizer: cell_enclosure::Interval,
    pub posterior_tv_upper: f64,
    pub omitted_probability_upper: f64,
}

impl ConditionedBellmanBudget {
    /// Transport a value enclosure to the enclosed conditional law. The range
    /// is in the model's wealth units and must bound the expected *remaining*
    /// payoff on every physical state of both laws, including escaped states,
    /// for the SAME first action, feedback class and T/g. A range of nominal
    /// candidate estimates is not such a proof. Past wealth is handled apart.
    pub(crate) fn transport_value(
        self,
        nominal: cell_enclosure::Interval,
        complete_payoff_range: cell_enclosure::Interval,
    ) -> Result<cell_enclosure::Interval> {
        use cell_enclosure::Interval;
        self.normalizer.validate()?;
        nominal.validate()?;
        complete_payoff_range.validate()?;
        if self.normalizer.lower <= 0.0
            || (self.evidence_unit == BellmanEvidenceUnit::ProbabilityMass
                && self.normalizer.upper > 1.0)
            || !(0.0..=1.0).contains(&self.posterior_tv_upper)
            || !(0.0..=1.0).contains(&self.omitted_probability_upper)
        {
            return Err("invalid conditioned Bellman measure budget".into());
        }
        // |E_p f - E_q f| <= TV(p,q) * osc(f). In particular this costs
        // zero for a proved constant functional even with nonzero TV.
        let radius = if self.posterior_tv_upper == 0.0 {
            0.0
        } else {
            Interval::point(complete_payoff_range.upper)
                .sub(Interval::point(complete_payoff_range.lower))?
                .mul(Interval::point(self.posterior_tv_upper))?
                .upper
        };
        let expanded = nominal.add(Interval {
            lower: -radius,
            upper: radius,
        })?;
        let result = Interval {
            lower: expanded.lower.max(complete_payoff_range.lower),
            upper: expanded.upper.min(complete_payoff_range.upper),
        };
        result.validate()?;
        Ok(result)
    }
}

/// The same weighted endpoint measure used by the filter and the live QVI.
/// Incremental value is what Bellman compares. Final wealth includes the
/// conditioned accrued component, in the kernel's retained accounting units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilteredBellmanBounds {
    pub record_hash: String,
    pub measure: ConditionedBellmanBudget,
    pub incremental_value: cell_enclosure::Interval,
    pub final_wealth: cell_enclosure::Interval,
    /// Separate same-model candidate bounds used for ranking. If a sparse
    /// row is not certified, these can use an independent complete structural
    /// envelope instead. They assert neither execution nor reconciliation.
    pub modeled_candidates: std::collections::BTreeMap<String, cell_enclosure::Interval>,
    /// Selected modeled row minus the released baseline row (default review).
    /// A positive lower endpoint proves this pairwise comparison only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modeled_baseline_difference: Option<cell_enclosure::Interval>,
}

impl FilteredBellmanBounds {
    pub(crate) fn compare_to_baseline(&mut self, selected: &str, baseline: &str) -> Result<()> {
        self.modeled_baseline_difference = match (
            self.modeled_candidates.get(selected),
            self.modeled_candidates.get(baseline),
        ) {
            (Some(_), Some(_)) if selected == baseline => Some(cell_enclosure::Interval::point(0.0)),
            (Some(selected), Some(baseline)) => Some(selected.sub(*baseline)?),
            _ => None,
        };
        Ok(())
    }
}

/// Candidate comparison and omitted-action uncertainty are separate from the
/// paired V-W advantage and from the random-review residual ledger.
/// A pairwise comparison in joint-kernel wealth units. `None` denotes
/// unavailable evidence. These fields never authorize a send.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RootActionComparison {
    pub action: String,
    pub plan: super::control::Plan,
    pub review_seconds: f64,
    pub model_delta: Option<f64>,
    /// Bellman and arithmetic error at the represented posterior, before
    /// transporting the root filtering error or applying calibration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_delta: Option<cell_enclosure::Interval>,
    pub numerical_delta: Option<cell_enclosure::Interval>,
    pub qualified_delta: Option<cell_enclosure::Interval>,
    pub statistical_report: Option<String>,
    pub calibration_error: Option<cell_enclosure::Interval>,
    pub statistical_coordinates: Option<Vec<cell_enclosure::Interval>>,
    pub paired_payoff_range: Option<cell_enclosure::Interval>,
    /// Breach interval on the frozen comparison graph, including unknown
    /// represented suffixes. This interval is diagnostic only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_path_risk: Option<cell_enclosure::Interval>,
    /// Independently qualified through disposal for the exact compared root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_policy_path_risk: Option<cell_enclosure::Interval>,
    /// Current Core prefix only. Full-horizon path risk is reported separately.
    pub prefix_risk_refusal: Option<String>,
    pub execution_assumption: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RootComparison {
    pub policy_sha256: String,
    pub baseline: String,
    /// Best calibrated candidate, even when its independent hard gates fail.
    pub economic_candidate: String,
    pub posterior_budget: Option<ConditionedBellmanBudget>,
    pub protection_due: bool,
    pub candidates: Vec<RootActionComparison>,
}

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
    /// Same-K/T/g upper over the complete verified no-new-risk policy class,
    /// including predictable switching. It remains present when the intervals
    /// overlap. A strict comparison and same-policy risk are separate checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_safe_policies_upper: Option<f64>,
    /// Verified comparison for the chosen candidate, when available. Old
    /// reports omit this field; neither action gap is needed to populate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_policy_advantage: Option<SafePolicyAdvantage>,
    /// Probability of any physical mandate breach through the same fixed T/g
    /// under the chosen actual feedback policy, including its past prefix.
    /// None if its future continuation or physical history is unidentified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_horizon_path_risk: Option<cell_enclosure::Interval>,
    /// Actual consumption of a bound conditioned endpoint measure. Not a
    /// substitute for a same-policy path proof or an execution authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filtered_bellman: Option<FilteredBellmanBounds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_comparison: Option<RootComparison>,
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
    /// Attach a verified upper on all safe policies to the matching lower.
    /// The runtime caller owns the common K, fixed T/g, action identity and
    /// complete safe scope. This only performs the strict numerical comparison.
    pub(crate) fn with_safe_policy_upper(mut self, upper: f64) -> Result<Self> {
        if !upper.is_finite() {
            return Err("safe policy upper is not finite".into());
        }
        self.all_safe_policies_upper = Some(upper);
        self.safe_policy_advantage = self
            .chosen_executable_lower
            .filter(|lower| *lower > upper)
            .map(|lower| SafePolicyAdvantage {
                executable_policy_lower: lower,
                all_safe_policies_upper: upper,
            });
        Ok(self)
    }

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
            all_safe_policies_upper: None,
            safe_policy_advantage: None,
            full_horizon_path_risk: None,
            filtered_bellman: None,
            root_comparison: None,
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
    /// Required in serialized decisions; output without a scope report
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
