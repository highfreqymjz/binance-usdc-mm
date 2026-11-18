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

/// An unnormalized operator extracted before conditioning from the same joint
/// physical/observation law. Charts contain physical atoms, never seed masses.
/// Legal but unidentified actions must return an error, not an omitted row.
pub trait AlphaInformationModel {
    type Chart: Clone + Serialize;
    fn version(&self) -> Result<String>;
    fn chart_key(&self, time: f64, chart: &Self::Chart) -> Result<(u64, Vec<u8>)> {
        sparse_key(time, chart)
    }
    fn basis_len(&self, chart: &Self::Chart) -> Result<usize>;
    fn validate_chart(&self, time: f64, chart: &Self::Chart) -> Result<()>;
    fn terminal(&self, time: f64, chart: &Self::Chart) -> Result<AlphaTerminal>;
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        chart: &Self::Chart,
    ) -> Result<Vec<AlphaAction<Self::Chart>>>;
    /// The actual belief-dependent guard. An unresolved guard is an error;
    /// false is reserved for an established inadmissible action.
    fn admissible(
        &self,
        time: f64,
        chart: &Self::Chart,
        action_key: &str,
        mass: &[f64],
    ) -> Result<bool>;
    fn terminal_admissible(&self, time: f64, chart: &Self::Chart, mass: &[f64]) -> Result<bool>;
    fn intervention_rank(&self, chart: &Self::Chart) -> Result<u64>;
    /// Optional enclosure of the exact normalized binary `mass` input for the
    /// represented finite family. This does not recover upstream posterior
    /// rounding and does not certify the actual continuous joint process.
    /// A missing implementation leaves finite bounds unknown.
    fn finite_mass_enclosure(
        &self,
        _time: f64,
        _chart: &Self::Chart,
        _mass: &[f64],
    ) -> Result<Option<cell_enclosure::MassBox>> {
        Ok(None)
    }
    /// Prove the actual action guard on EVERY normalized mass in the box.
    /// Missing evidence is None; missing model support remains an error.
    /// MayLegal keeps the current point value but prevents a finite certificate.
    fn finite_admissible(
        &self,
        _time: f64,
        _chart: &Self::Chart,
        _action_key: &str,
        _mass: &cell_enclosure::MassBox,
    ) -> Result<Option<cell_enclosure::Guard>> {
        Ok(None)
    }
    fn finite_terminal_admissible(
        &self,
        _time: f64,
        _chart: &Self::Chart,
        _mass: &cell_enclosure::MassBox,
    ) -> Result<Option<cell_enclosure::Guard>> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlphaTerminal {
    pub coefficients: Vec<f64>,
    /// Uniform per-atom absolute error of executable terminal wealth in the
    /// chart's certified domain; absence leaves operator bounds unidentified.
    pub error_by_atom: Option<Vec<f64>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlphaEntry {
    pub source: usize,
    pub destination: usize,
    pub weight: f64,
}
#[derive(Debug, Clone)]
pub struct AlphaOutcome<C> {
    pub observable_key: String,
    pub duration: f64,
    pub chart: C,
    pub entries: Vec<AlphaEntry>,
    pub reward_by_atom: Vec<f64>,
}
#[derive(Debug, Clone)]
pub struct AlphaAction<C> {
    /// Internal operator identity, including any support-dependent duration.
    pub key: String,
    /// Executable model action identity, shared by duration variants.
    pub id: String,
    /// False denotes physical illegality, never missing statistical support.
    pub source_legal: Vec<bool>,
    pub outcomes: Vec<AlphaOutcome<C>>,
    pub reward_by_atom: Vec<f64>,
    /// Conditional absolute Bellman residual by source atom, uniformly over
    /// the admitted successor value family and whole certified guard domain.
    /// A refinement difference or a reward-only error does not satisfy this
    /// contract. The producer must cover kernel/quadrature/compression errors.
    pub local_error_by_atom: Option<Vec<f64>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlphaEdge {
    pub observable_key: String,
    pub duration: f64,
    pub child: usize,
    pub entries: Vec<AlphaEntry>,
    pub reward_by_atom: Vec<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlphaFamilyAction {
    pub key: String,
    pub id: String,
    pub source_legal: Vec<bool>,
    pub outcomes: Vec<AlphaEdge>,
    pub reward_by_atom: Vec<f64>,
    pub local_error_by_atom: Option<Vec<f64>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlphaFamilyNode<C> {
    pub time: f64,
    pub chart: C,
    pub basis_len: usize,
    pub terminal: Option<AlphaTerminal>,
    pub actions: Vec<AlphaFamilyAction>,
}
/// A factored family of every supplied contingent policy. Values are evaluated
/// at live masses, rather than looked up at previously solved posterior nodes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlphaFamily<C> {
    model_version: String,
    start: f64,
    end: f64,
    root: usize,
    seeds: Vec<usize>,
    nodes: Vec<AlphaFamilyNode<C>>,
    #[serde(skip)]
    validated: std::sync::OnceLock<()>,
}
impl<C> AlphaFamily<C> {
    /// Verification is reusable because callers can only borrow the compiled
    /// data immutably. Cloning a family cannot expose a mutable node vector.
    pub fn model_version(&self) -> &str {
        &self.model_version
    }
    pub fn start(&self) -> f64 {
        self.start
    }
    pub fn end(&self) -> f64 {
        self.end
    }
    pub fn root(&self) -> usize {
        self.root
    }
    pub fn seeds(&self) -> &[usize] {
        &self.seeds
    }
    pub fn nodes(&self) -> &[AlphaFamilyNode<C>] {
        &self.nodes
    }
}
#[derive(Debug, Clone)]
pub struct AlphaActionValue {
    pub key: String,
    pub id: String,
    pub value: f64,
    pub alpha: Vec<f64>,
    pub error: Option<f64>,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    /// Separate represented-finite-family result, never a production error.
    pub finite_bounds: Option<AlphaFiniteBounds>,
    /// Conditional Bellman enclosure from supplied local/terminal errors.
    /// This is not an action-domain, statistical or production certificate.
    pub operator_bounds: Option<AlphaOperatorBounds>,
    /// Enclosure for this action followed by the actually selected observable policy.
    pub policy_bounds: Option<AlphaPolicyBounds>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlphaFiniteTarget {
    /// Exact stored binary coefficients and conserved transition rows, at the
    /// normalized exact binary query mass. Actual posterior/model/kernel
    /// discretization errors and omitted actions are outside this target.
    RepresentedFiniteFamily,
}
#[derive(Debug, Clone)]
pub struct AlphaFiniteBounds {
    pub target: AlphaFiniteTarget,
    pub normalized_value: cell_enclosure::Interval,
}
/// Enclosure of the optimal value of this guarded family under the supplied
/// conditional Bellman residuals. Every reachable terminal/operator must supply
/// its error and every reachable guard must be decided on the mass enclosure.
/// The lower endpoint concerns the family optimum; it is NOT an executable
/// lower bound for the floating-point policy chosen by the point evaluator.
/// Kernel support, continuous state/action coverage and statistical validity
/// remain separate obligations of the producer of those residuals.
#[derive(Debug, Clone)]
pub struct AlphaOperatorBounds {
    pub normalized_value: cell_enclosure::Interval,
}
/// A common-observation policy chosen by the point pass, enclosed independently
/// of whether floating comparisons chose the exact represented optimum.
#[derive(Debug, Clone)]
pub struct AlphaPolicyBounds {
    pub normalized_value: cell_enclosure::Interval,
}
#[derive(Debug, Clone)]
struct AlphaPolicyTrace {
    choice: Option<String>,
    actions: std::collections::BTreeMap<String, Vec<Option<std::sync::Arc<AlphaPolicyTrace>>>>,
}
#[derive(Debug, Clone)]
pub struct AlphaEvaluation {
    pub value: f64,
    pub alpha: Vec<f64>,
    pub choice: Option<String>,
    pub choice_key: Option<String>,
    pub actions: Vec<AlphaActionValue>,
    pub error: Option<f64>,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    pub finite_bounds: Option<AlphaFiniteBounds>,
    /// Conditional Bellman enclosure from supplied local/terminal errors.
    /// This is not an action-domain, statistical or production certificate.
    pub operator_bounds: Option<AlphaOperatorBounds>,
    pub policy_bounds: Option<AlphaPolicyBounds>,
    // A trace is retained only during this bounded evaluation. It is neither a
    // second released value representation nor selected by hidden-source row.
    policy_trace: std::sync::Arc<AlphaPolicyTrace>,
}

fn alpha_vector(values: &[f64], dimension: usize, nonnegative: bool) -> Result<()> {
    if values.len() != dimension
        || values
            .iter()
            .any(|v| !v.is_finite() || (nonnegative && *v < 0.0))
    {
        return Err("invalid alpha operator vector".into());
    }
    Ok(())
}
fn alpha_error(error: &Option<Vec<f64>>, dimension: usize) -> Result<()> {
    if let Some(error) = error {
        alpha_vector(error, dimension, true)?;
    }
    Ok(())
}

/// Build the complete chart DAG without expanding Cartesian products of child
/// policies. Empty continuation sets are retained for zero-probability faces.
pub fn compile_alpha_family<M: AlphaInformationModel>(
    model: &M,
    start: f64,
    initial: &M::Chart,
    options: &SparseOptions,
) -> Result<AlphaFamily<M::Chart>> {
    compile_alpha_domain(model, &[(start, initial.clone())], options)
}

/// Include every supplied chart, including charts unreachable under a
/// restricted policy. Full/restricted/gated families can share one domain.
pub fn compile_alpha_domain<M: AlphaInformationModel>(
    model: &M,
    seeds: &[(f64, M::Chart)],
    options: &SparseOptions,
) -> Result<AlphaFamily<M::Chart>> {
    let start = seeds
        .iter()
        .map(|(time, _)| *time)
        .min_by(f64::total_cmp)
        .ok_or("empty alpha family seed domain")?;
    if !start.is_finite()
        || !options.end.is_finite()
        || start > options.end
        || !(options.end - start).is_finite()
        || options.maximum_states == 0
        || options.maximum_actions == 0
        || options.maximum_outcomes == 0
        || options.maximum_depth == 0
    {
        return Err("invalid alpha family horizon/capacity".into());
    }
    let model_version = model.version()?;
    if model_version.is_empty() {
        return Err("empty alpha model identity".into());
    }
    let maximum_entries = options
        .maximum_states
        .checked_mul(options.maximum_outcomes)
        .ok_or(COMPUTE_DEADLINE)?;
    let mut entry_count = 0_usize;
    let mut nodes = Vec::new();
    let mut memo = std::collections::BTreeMap::new();
    let mut seed_indices = Vec::new();
    let mut root = None;
    for (time, chart) in seeds {
        if !time.is_finite() || *time < start || *time > options.end {
            return Err("alpha family seed outside fixed horizon".into());
        }
        let key = model.chart_key(*time, chart)?;
        let seed = if let Some(index) = memo.get(&key) {
            *index
        } else {
            if nodes.len() == options.maximum_states {
                return Err(COMPUTE_DEADLINE.into());
            }
            let index = nodes.len();
            memo.insert(key, index);
            nodes.push(AlphaFamilyNode {
                time: *time,
                chart: chart.clone(),
                basis_len: model.basis_len(chart)?,
                terminal: None,
                actions: vec![],
            });
            index
        };
        seed_indices.push(seed);
        if *time == start && root.is_none() {
            root = Some(seed);
        }
    }
    let mut index = 0;
    while index < nodes.len() {
        let time = nodes[index].time;
        let chart = nodes[index].chart.clone();
        let dimension = nodes[index].basis_len;
        if dimension == 0 || dimension > options.maximum_states {
            return Err(COMPUTE_DEADLINE.into());
        }
        model.validate_chart(time, &chart)?;
        if time == options.end {
            let terminal = model.terminal(time, &chart)?;
            alpha_vector(&terminal.coefficients, dimension, false)?;
            alpha_error(&terminal.error_by_atom, dimension)?;
            nodes[index].terminal = Some(terminal);
            index += 1;
            continue;
        }
        let actions = model.actions(time, options.end - time, &chart)?;
        if actions.len() > options.maximum_actions {
            return Err(COMPUTE_DEADLINE.into());
        }
        let rank = model.intervention_rank(&chart)?;
        let mut action_keys = std::collections::BTreeSet::new();
        for action in actions {
            if action.key.is_empty()
                || action.id.is_empty()
                || !action_keys.insert(action.key.clone())
                || action.source_legal.len() != dimension
                || action.outcomes.is_empty()
            {
                return Err("invalid alpha action identity/support".into());
            }
            if action.outcomes.len() > options.maximum_outcomes {
                return Err(COMPUTE_DEADLINE.into());
            }
            alpha_vector(&action.reward_by_atom, dimension, false)?;
            alpha_error(&action.local_error_by_atom, dimension)?;
            let mut row_mass = vec![0.0; dimension];
            let mut observation_keys = std::collections::BTreeSet::new();
            let mut outcomes = Vec::new();
            for outcome in action.outcomes {
                let next_time = time + outcome.duration;
                if outcome.observable_key.is_empty()
                    || !observation_keys.insert(outcome.observable_key.clone())
                    || !outcome.duration.is_finite()
                    || outcome.duration < 0.0
                    || !next_time.is_finite()
                    || next_time > options.end
                    || (outcome.duration > 0.0 && next_time <= time)
                    || (outcome.duration == 0.0 && model.intervention_rank(&outcome.chart)? >= rank)
                {
                    return Err("alpha observation violates identity or causal time/rank".into());
                }
                let child_dimension = model.basis_len(&outcome.chart)?;
                if child_dimension == 0 || child_dimension > options.maximum_states {
                    return Err(COMPUTE_DEADLINE.into());
                }
                alpha_vector(&outcome.reward_by_atom, dimension, false)?;
                entry_count = entry_count
                    .checked_add(outcome.entries.len())
                    .ok_or(COMPUTE_DEADLINE)?;
                if entry_count > maximum_entries {
                    return Err(COMPUTE_DEADLINE.into());
                }
                let mut entries = std::collections::BTreeSet::new();
                let mut outcome_rows = vec![false; dimension];
                for entry in &outcome.entries {
                    if entry.source >= dimension
                        || entry.destination >= child_dimension
                        || !entry.weight.is_finite()
                        || entry.weight <= 0.0
                        || !action.source_legal[entry.source]
                        || !entries.insert((entry.source, entry.destination))
                    {
                        return Err("invalid alpha transition entry".into());
                    }
                    outcome_rows[entry.source] = true;
                    row_mass[entry.source] = finite(row_mass[entry.source] + entry.weight)?;
                }
                for (source, has_path) in outcome_rows.iter().enumerate() {
                    if !has_path && outcome.reward_by_atom[source] != 0.0 {
                        return Err("alpha reward has no physical transition path".into());
                    }
                }
                let key = model.chart_key(next_time, &outcome.chart)?;
                let child = if let Some(child) = memo.get(&key) {
                    if nodes[*child].basis_len != child_dimension {
                        return Err("alpha chart identity changes basis dimension".into());
                    }
                    *child
                } else {
                    if nodes.len() == options.maximum_states {
                        return Err(COMPUTE_DEADLINE.into());
                    }
                    let child = nodes.len();
                    memo.insert(key, child);
                    nodes.push(AlphaFamilyNode {
                        time: next_time,
                        chart: outcome.chart,
                        basis_len: child_dimension,
                        terminal: None,
                        actions: vec![],
                    });
                    child
                };
                outcomes.push(AlphaEdge {
                    observable_key: outcome.observable_key,
                    duration: outcome.duration,
                    child,
                    entries: outcome.entries,
                    reward_by_atom: outcome.reward_by_atom,
                });
            }
            for (source, legal) in action.source_legal.iter().enumerate() {
                // This is a numerical consistency rejection, not a proved
                // probability enclosure. No row is silently renormalized.
                if (*legal && (row_mass[source] - 1.0).abs() > 1e-10)
                    || (!legal && (row_mass[source] != 0.0 || action.reward_by_atom[source] != 0.0))
                {
                    return Err("alpha action does not conserve legal source mass".into());
                }
            }
            nodes[index].actions.push(AlphaFamilyAction {
                key: action.key,
                id: action.id,
                source_legal: action.source_legal,
                outcomes,
                reward_by_atom: action.reward_by_atom,
                local_error_by_atom: action.local_error_by_atom,
            });
        }
        index += 1;
    }
    let mut order = (0..nodes.len())
        .map(|i| Ok((i, nodes[i].time, model.intervention_rank(&nodes[i].chart)?)))
        .collect::<Result<Vec<_>>>()?;
    order.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
    let mut depths = vec![0_usize; nodes.len()];
    for (i, _, _) in order {
        for edge in nodes[i].actions.iter().flat_map(|a| &a.outcomes) {
            depths[i] = depths[i].max(depths[edge.child].checked_add(1).ok_or(COMPUTE_DEADLINE)?);
        }
        if depths[i] > options.maximum_depth {
            return Err(COMPUTE_DEADLINE.into());
        }
    }
    let validated = std::sync::OnceLock::new();
    let _ = validated.set(());
    Ok(AlphaFamily {
        model_version,
        start,
        end: options.end,
        root: root.ok_or("missing alpha family root")?,
        seeds: seed_indices,
        nodes,
        validated,
    })
}

/// Regenerate all charts/actions/edges from K before trusting a persisted family.
pub fn validate_alpha_family<M: AlphaInformationModel>(
    model: &M,
    family: &AlphaFamily<M::Chart>,
    options: &SparseOptions,
) -> Result<()> {
    let seeds = family
        .seeds
        .iter()
        .map(|seed| {
            let node = family.nodes.get(*seed).ok_or("missing alpha family seed")?;
            Ok((node.time, node.chart.clone()))
        })
        .collect::<Result<Vec<_>>>()?;
    let actual = compile_alpha_domain(model, &seeds, options)?;
    if serde_json::to_vec(family).map_err(|e| e.to_string())?
        != serde_json::to_vec(&actual).map_err(|e| e.to_string())?
    {
        return Err("alpha family differs from complete joint operator".into());
    }
    let _ = family.validated.set(());
    Ok(())
}

pub fn alpha_family_index<M: AlphaInformationModel>(
    model: &M,
    family: &AlphaFamily<M::Chart>,
) -> Result<SparseIndex> {
    if family.validated.get().is_none() || family.model_version != model.version()? {
        return Err("alpha family has not been verified against this model".into());
    }
    let mut index = SparseIndex::new();
    for (i, node) in family.nodes.iter().enumerate() {
        if index
            .insert(model.chart_key(node.time, &node.chart)?, i)
            .is_some()
        {
            return Err("duplicate alpha family chart".into());
        }
    }
    Ok(index)
}

fn alpha_dot(mass: &[f64], coefficients: &[f64]) -> Result<f64> {
    let mut value = 0.0;
    for (weight, coefficient) in mass.iter().zip(coefficients) {
        value = finite(value + finite(weight * coefficient)?)?;
    }
    Ok(value)
}

#[cfg(test)]
mod alpha_family_invariants {
    use super::*;

    // A fixed two-atom algebraic information tree; no market/exchange model.
    struct SharedObservation {
        belief_guard: bool,
        dead_child: bool,
        missing_operator: bool,
        finite_enabled: bool,
        missing_finite_terminal: bool,
        rounded_row: bool,
        large_terminal: bool,
    }
    fn identity() -> Vec<AlphaEntry> {
        (0..2)
            .map(|i| AlphaEntry {
                source: i,
                destination: i,
                weight: 1.0,
            })
            .collect()
    }
    fn action(id: &str, chart: u8, reward: [f64; 2]) -> AlphaAction<u8> {
        AlphaAction {
            key: id.into(),
            id: id.into(),
            source_legal: vec![true, true],
            reward_by_atom: reward.to_vec(),
            local_error_by_atom: Some(vec![0.0; 2]),
            outcomes: vec![AlphaOutcome {
                observable_key: "same-observation".into(),
                duration: 1.0,
                chart,
                entries: identity(),
                reward_by_atom: vec![0.0; 2],
            }],
        }
    }
    impl AlphaInformationModel for SharedObservation {
        type Chart = u8;
        fn version(&self) -> Result<String> {
            Ok(format!(
                "fixed-tree-{}-{}-{}-{}-{}-{}-{}",
                self.belief_guard,
                self.dead_child,
                self.missing_operator,
                self.finite_enabled,
                self.missing_finite_terminal,
                self.rounded_row,
                self.large_terminal
            ))
        }
        fn basis_len(&self, _: &u8) -> Result<usize> {
            Ok(2)
        }
        fn validate_chart(&self, _: f64, chart: &u8) -> Result<()> {
            if *chart > 3 {
                return Err("unknown fixed algebraic chart".into());
            }
            Ok(())
        }
        fn terminal(&self, _: f64, _: &u8) -> Result<AlphaTerminal> {
            Ok(AlphaTerminal {
                coefficients: vec![if self.large_terminal { 1e308 } else { 0.0 }; 2],
                error_by_atom: Some(vec![0.0; 2]),
            })
        }
        fn actions(&self, _: f64, _: f64, chart: &u8) -> Result<Vec<AlphaAction<u8>>> {
            if self.missing_operator {
                return Err("legal action lacks K support".into());
            }
            let mut actions = match chart {
                0 if self.dead_child => {
                    let mut split = action("split", 1, [4.0, 0.0]);
                    split.outcomes[0].entries = vec![AlphaEntry {
                        source: 0,
                        destination: 0,
                        weight: 1.0,
                    }];
                    split.outcomes.push(AlphaOutcome {
                        observable_key: "dead-observation".into(),
                        duration: 1.0,
                        chart: 3,
                        entries: vec![AlphaEntry {
                            source: 1,
                            destination: 1,
                            weight: 1.0,
                        }],
                        reward_by_atom: vec![0.0; 2],
                    });
                    vec![split]
                }
                0 => vec![action("observe", 1, [0.0, 0.0])],
                1 => vec![
                    action("left", 2, [2.0, 0.0]),
                    action("right", 2, [0.0, 3.0]),
                ],
                _ => vec![],
            };
            if self.rounded_row && *chart == 0 {
                actions[0].outcomes[0].entries[0].weight = 1.0f64.next_down();
            }
            Ok(actions)
        }
        fn admissible(&self, _: f64, _: &u8, key: &str, mass: &[f64]) -> Result<bool> {
            Ok(!self.belief_guard || key != "right" || mass[1] <= 0.6 * (mass[0] + mass[1]))
        }
        fn terminal_admissible(&self, _: f64, _: &u8, _: &[f64]) -> Result<bool> {
            Ok(true)
        }
        fn intervention_rank(&self, _: &u8) -> Result<u64> {
            Ok(0)
        }
        fn finite_mass_enclosure(
            &self,
            _: f64,
            _: &u8,
            mass: &[f64],
        ) -> Result<Option<cell_enclosure::MassBox>> {
            if !self.finite_enabled {
                return Ok(None);
            }
            Ok(Some(cell_enclosure::normalized_mass_box(mass)?))
        }
        fn finite_admissible(
            &self,
            _: f64,
            _: &u8,
            key: &str,
            mass: &cell_enclosure::MassBox,
        ) -> Result<Option<cell_enclosure::Guard>> {
            use cell_enclosure::Guard;
            if !self.finite_enabled {
                return Ok(None);
            }
            Ok(Some(
                if !self.belief_guard || key != "right" || mass.probabilities[1].upper <= 0.6 {
                    Guard::MustLegal
                } else if mass.probabilities[1].lower > 0.6 {
                    Guard::Illegal
                } else {
                    Guard::MayLegal
                },
            ))
        }
        fn finite_terminal_admissible(
            &self,
            _: f64,
            _: &u8,
            _: &cell_enclosure::MassBox,
        ) -> Result<Option<cell_enclosure::Guard>> {
            Ok((self.finite_enabled && !self.missing_finite_terminal)
                .then_some(cell_enclosure::Guard::MustLegal))
        }
    }
    fn options() -> SparseOptions {
        SparseOptions {
            end: 2.0,
            maximum_states: 16,
            maximum_actions: 4,
            maximum_outcomes: 4,
            maximum_depth: 4,
        }
    }
    fn model() -> SharedObservation {
        SharedObservation {
            belief_guard: false,
            dead_child: false,
            missing_operator: false,
            finite_enabled: false,
            missing_finite_terminal: false,
            rounded_row: false,
            large_terminal: false,
        }
    }
    #[test]
    fn one_observation_selects_one_policy_for_all_atoms_and_new_beliefs() {
        let model = model();
        let family = compile_alpha_family(&model, 0.0, &0, &options()).unwrap();
        let first = evaluate_alpha_family(&model, &family, family.root, &[0.5, 0.5], 16)
            .unwrap()
            .unwrap();
        // Hidden-state-wise optimization would incorrectly return 2.5.
        assert_eq!(first.value, 1.5);
        assert_eq!(first.alpha, vec![0.0, 3.0]);
        let second = evaluate_alpha_family(&model, &family, family.root, &[0.9, 0.1], 16)
            .unwrap()
            .unwrap();
        assert_eq!(second.value, 1.8);
        assert_eq!(second.alpha, vec![2.0, 0.0]);
        assert!(first.error.is_none() && first.lower.is_none() && first.upper.is_none());
        let scaled = evaluate_alpha_family(&model, &family, family.root, &[9.0, 1.0], 16)
            .unwrap()
            .unwrap();
        assert_eq!(scaled.value, 18.0);
    }
    #[test]
    fn dynamic_guard_and_zero_mass_dead_child_do_not_expand_legal_domain() {
        let guarded = SharedObservation {
            belief_guard: true,
            ..model()
        };
        let family = compile_alpha_family(&guarded, 0.0, &0, &options()).unwrap();
        let at_boundary = evaluate_alpha_family(&guarded, &family, 0, &[0.4, 0.6], 16)
            .unwrap()
            .unwrap();
        assert_eq!(at_boundary.alpha, vec![0.0, 3.0]);
        let outside = evaluate_alpha_family(&guarded, &family, 0, &[0.2, 0.8], 16)
            .unwrap()
            .unwrap();
        assert_eq!(outside.alpha, vec![2.0, 0.0]);
        let dead = SharedObservation {
            dead_child: true,
            ..model()
        };
        let family = compile_alpha_family(&dead, 0.0, &0, &options()).unwrap();
        assert_eq!(
            evaluate_alpha_family(&dead, &family, 0, &[1.0, 0.0], 16)
                .unwrap()
                .unwrap()
                .value,
            6.0
        );
        assert!(
            evaluate_alpha_family(&dead, &family, 0, &[1.0, f64::MIN_POSITIVE], 16)
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn persisted_family_requires_same_kernel_and_complete_edges() {
        let model = model();
        let family = compile_alpha_domain(&model, &[(0.0, 0), (1.0, 3)], &options()).unwrap();
        let bytes = serde_json::to_vec(&family).unwrap();
        let restored: AlphaFamily<u8> = serde_json::from_slice(&bytes).unwrap();
        assert!(evaluate_alpha_family(&model, &restored, 0, &[0.5, 0.5], 16).is_err());
        validate_alpha_family(&model, &restored, &options()).unwrap();
        let index = alpha_family_index(&model, &restored).unwrap();
        assert!(index.contains_key(&model.chart_key(1.0, &3).unwrap()));
        let mut forged: AlphaFamily<u8> = serde_json::from_slice(&bytes).unwrap();
        forged.nodes[0].actions.clear();
        assert!(validate_alpha_family(&model, &forged, &options()).is_err());
        let mut forged: AlphaFamily<u8> = serde_json::from_slice(&bytes).unwrap();
        forged.nodes[0].actions[0].outcomes[0].entries[0].weight = 0.5;
        assert!(validate_alpha_family(&model, &forged, &options()).is_err());
    }
    #[test]
    fn missing_operator_and_capacity_never_become_zero_opportunity_cost() {
        let missing = SharedObservation {
            missing_operator: true,
            ..model()
        };
        assert!(compile_alpha_family(&missing, 0.0, &0, &options()).is_err());
        let model = model();
        let mut small = options();
        small.maximum_states = 2;
        assert!(compute_deadline(
            &compile_alpha_family(&model, 0.0, &0, &small).unwrap_err()
        ));
        let family = compile_alpha_family(&model, 0.0, &0, &options()).unwrap();
        assert!(compute_deadline(
            &evaluate_alpha_family(&model, &family, 0, &[0.5, 0.5], 1).unwrap_err()
        ));
    }
    #[test]
    fn finite_alpha_bounds_share_observation() {
        let model = SharedObservation {
            finite_enabled: true,
            ..model()
        };
        let family = compile_alpha_family(&model, 0.0, &0, &options()).unwrap();
        let evaluated = evaluate_alpha_family(&model, &family, 0, &[0.5, 0.5], 16)
            .unwrap()
            .unwrap();
        let bound = evaluated.finite_bounds.unwrap();
        assert_eq!(bound.target, AlphaFiniteTarget::RepresentedFiniteFamily);
        assert!(bound.normalized_value.lower <= 1.5 && bound.normalized_value.upper >= 1.5);
        assert!(bound.normalized_value.upper < 1.5 + 1e-12); // hidden-wise max would be 2.5
        let scaled = evaluate_alpha_family(&model, &family, 0, &[9.0, 1.0], 16)
            .unwrap()
            .unwrap();
        assert_eq!(scaled.value, 18.0);
        let bound = scaled.finite_bounds.unwrap().normalized_value;
        assert!(bound.lower <= 1.8 && bound.upper >= 1.8 && bound.upper < 1.8 + 1e-12);
        // The four point visits consume the whole budget. Optional bounds must
        // not silently double it or turn a successful point result into Err.
        let limited = evaluate_alpha_family(&model, &family, 0, &[0.5, 0.5], 4)
            .unwrap()
            .unwrap();
        assert_eq!(limited.value, 1.5);
        assert!(limited.finite_bounds.is_none());
        // A legitimate terminal value must survive the optional finite pass;
        // the former dual evaluation formed 1e308 + 1e308 before subtracting.
        let large_model = SharedObservation {
            large_terminal: true,
            ..model
        };
        let terminal = compile_alpha_family(&large_model, 2.0, &2, &options()).unwrap();
        let large = evaluate_alpha_family(&large_model, &terminal, 0, &[1.0, 0.0], 4)
            .unwrap()
            .unwrap();
        assert_eq!(large.value, 1e308);
        let interval = large.finite_bounds.unwrap().normalized_value;
        assert!(interval.lower <= 1e308 && interval.upper >= 1e308);
    }
    #[test]
    fn finite_alpha_guard_boundary_and_missing_child_proof_preserve_point_value() {
        let guarded = SharedObservation {
            finite_enabled: true,
            belief_guard: true,
            ..model()
        };
        let family = compile_alpha_family(&guarded, 0.0, &0, &options()).unwrap();
        let interior = evaluate_alpha_family(&guarded, &family, 0, &[0.5, 0.5], 16)
            .unwrap()
            .unwrap();
        assert!(interior.finite_bounds.is_some());
        let boundary = evaluate_alpha_family(&guarded, &family, 0, &[0.4, 0.6], 16)
            .unwrap()
            .unwrap();
        assert_eq!(boundary.alpha, vec![0.0, 3.0]);
        assert!(boundary.finite_bounds.is_none());
        let missing = SharedObservation {
            finite_enabled: true,
            missing_finite_terminal: true,
            ..model()
        };
        let family = compile_alpha_family(&missing, 0.0, &0, &options()).unwrap();
        let result = evaluate_alpha_family(&missing, &family, 0, &[0.5, 0.5], 16)
            .unwrap()
            .unwrap();
        assert_eq!(result.value, 1.5);
        assert!(result.finite_bounds.is_none());
    }
    #[test]
    fn finite_alpha_exact_conservation_and_zero_face_are_required() {
        let rounded = SharedObservation {
            finite_enabled: true,
            rounded_row: true,
            ..model()
        };
        let family = compile_alpha_family(&rounded, 0.0, &0, &options()).unwrap();
        let result = evaluate_alpha_family(&rounded, &family, 0, &[0.5, 0.5], 16)
            .unwrap()
            .unwrap();
        assert!(result.value.is_finite()); // old numerical consistency tolerance accepts row
        assert!(result.finite_bounds.is_none()); // exact represented probability does not
        let zero = SharedObservation {
            finite_enabled: true,
            dead_child: true,
            ..model()
        };
        let family = compile_alpha_family(&zero, 0.0, &0, &options()).unwrap();
        let result = evaluate_alpha_family(&zero, &family, 0, &[1.0, 0.0], 16)
            .unwrap()
            .unwrap();
        let bound = result.finite_bounds.unwrap().normalized_value;
        assert!(bound.lower <= 6.0 && bound.upper >= 6.0);
    }
}
struct AlphaWork {
    node: usize,
    mass: Vec<f64>,
    next_action: usize,
    current: Option<(
        usize,
        usize,
        Vec<f64>,
        Vec<Option<std::sync::Arc<AlphaPolicyTrace>>>,
    )>,
    traces: std::collections::BTreeMap<String, Vec<Option<std::sync::Arc<AlphaPolicyTrace>>>>,
    values: Vec<AlphaActionValue>,
}
fn alpha_work(node: usize, mass: Vec<f64>) -> AlphaWork {
    AlphaWork {
        node,
        mass,
        next_action: 0,
        current: None,
        traces: std::collections::BTreeMap::new(),
        values: vec![],
    }
}

/// Evaluate the complete guarded family at arbitrary masses in this physical
/// chart. A zero-mass edge requires no continuation; a positive-mass dead child
/// makes that policy infeasible. No value is memoized by chart alone.
/// Local error vectors alone are not a complete rounding/guard-boundary proof.
/// The optional finite-bound pass traverses this SAME immutable family and
/// verifies exact represented row conservation plus whole-box guards. Its
/// normalized finite target remains distinct from actual-process error. When
/// every used terminal/operator supplies its uniform residual and all guards
/// are certified on the mass boxes, a selected-policy trace supplies the lower
/// bound and the guarded family supplies the upper bound. Otherwise those
/// bounds remain Unknown. Continuous support and statistics are separate.
pub fn evaluate_alpha_family<M: AlphaInformationModel>(
    model: &M,
    family: &AlphaFamily<M::Chart>,
    node: usize,
    mass: &[f64],
    maximum_evaluations: usize,
) -> Result<Option<AlphaEvaluation>> {
    let root_node = node;
    if family.validated.get().is_none() || family.model_version != model.version()? {
        return Err("alpha family has not been verified against this model".into());
    }
    let root = family
        .nodes
        .get(node)
        .ok_or("unknown alpha evaluation chart")?;
    alpha_vector(mass, root.basis_len, true)?;
    if !mass.iter().any(|p| *p > 0.0) {
        return Err("empty alpha evaluation mass".into());
    }
    if maximum_evaluations == 0 {
        return Err(COMPUTE_DEADLINE.into());
    }
    let mut evaluations = 1_usize;
    let mut stack = vec![alpha_work(node, mass.to_vec())];
    loop {
        let frame = stack.last_mut().ok_or("missing alpha evaluation frame")?;
        let node = &family.nodes[frame.node];
        let completed = if let Some(terminal) = &node.terminal {
            if model.terminal_admissible(node.time, &node.chart, &frame.mass)? {
                Some(Some(AlphaEvaluation {
                    value: alpha_dot(&frame.mass, &terminal.coefficients)?,
                    alpha: terminal.coefficients.clone(),
                    choice: None,
                    choice_key: None,
                    actions: vec![],
                    error: None,
                    lower: None,
                    upper: None,
                    finite_bounds: None,
                    operator_bounds: None,
                    policy_bounds: None,
                    policy_trace: std::sync::Arc::new(AlphaPolicyTrace {
                        choice: None,
                        actions: std::collections::BTreeMap::new(),
                    }),
                }))
            } else {
                Some(None)
            }
        } else if let Some((action_index, outcome_index, alpha, children)) = &mut frame.current {
            let action = &node.actions[*action_index];
            if *outcome_index == action.outcomes.len() {
                frame.values.push(AlphaActionValue {
                    key: action.key.clone(),
                    id: action.id.clone(),
                    value: alpha_dot(&frame.mass, alpha)?,
                    alpha: alpha.clone(),
                    error: None,
                    lower: None,
                    upper: None,
                    finite_bounds: None,
                    operator_bounds: None,
                    policy_bounds: None,
                });
                frame
                    .traces
                    .insert(action.key.clone(), std::mem::take(children));
                frame.current = None;
                None
            } else {
                let edge = &action.outcomes[*outcome_index];
                let mut child_mass = vec![0.0; family.nodes[edge.child].basis_len];
                for entry in &edge.entries {
                    let weight = finite(frame.mass[entry.source] * entry.weight)?;
                    if frame.mass[entry.source] > 0.0 && weight == 0.0 {
                        return Err("alpha propagation underflows positive physical support".into());
                    }
                    child_mass[entry.destination] = finite(child_mass[entry.destination] + weight)?;
                }
                for (coefficient, reward) in alpha.iter_mut().zip(&edge.reward_by_atom) {
                    *coefficient = finite(*coefficient + reward)?;
                }
                *outcome_index += 1;
                if child_mass.iter().any(|p| *p > 0.0) {
                    evaluations = evaluations.checked_add(1).ok_or(COMPUTE_DEADLINE)?;
                    if evaluations > maximum_evaluations {
                        return Err(COMPUTE_DEADLINE.into());
                    }
                    stack.push(alpha_work(edge.child, child_mass));
                } else {
                    children.push(None);
                }
                None
            }
        } else if frame.next_action < node.actions.len() {
            let index = frame.next_action;
            frame.next_action += 1;
            let action = &node.actions[index];
            if !frame
                .mass
                .iter()
                .zip(&action.source_legal)
                .any(|(p, legal)| *p > 0.0 && !legal)
                && model.admissible(node.time, &node.chart, &action.key, &frame.mass)?
            {
                frame.current = Some((index, 0, action.reward_by_atom.clone(), vec![]));
            }
            None
        } else {
            let best = frame
                .values
                .iter()
                .max_by(|a, b| a.value.total_cmp(&b.value).then_with(|| b.key.cmp(&a.key)));
            Some(best.map(|best| AlphaEvaluation {
                value: best.value,
                alpha: best.alpha.clone(),
                choice: Some(best.id.clone()),
                choice_key: Some(best.key.clone()),
                actions: frame.values.clone(),
                error: None,
                lower: None,
                upper: None,
                finite_bounds: None,
                operator_bounds: None,
                policy_bounds: None,
                policy_trace: std::sync::Arc::new(AlphaPolicyTrace {
                    choice: Some(best.key.clone()),
                    actions: frame.traces.clone(),
                }),
            }))
        };
        if let Some(completed) = completed {
            stack.pop();
            let Some(parent) = stack.last_mut() else {
                let mut completed = completed;
                if let Some(value) = completed.as_mut() {
                    if let Some(bounds) = evaluate_finite_alpha_bounds(
                        model,
                        family,
                        root_node,
                        mass,
                        value.policy_trace.clone(),
                        maximum_evaluations.saturating_sub(evaluations),
                    )? {
                        value.policy_bounds = bounds
                            .policy
                            .map(|normalized_value| AlphaPolicyBounds { normalized_value });
                        apply_alpha_error_bounds(
                            value.value,
                            mass,
                            bounds.policy,
                            bounds.operator,
                            &mut value.lower,
                            &mut value.upper,
                            &mut value.error,
                        )?;
                        value.operator_bounds = bounds
                            .operator
                            .map(|normalized_value| AlphaOperatorBounds { normalized_value });
                        value.finite_bounds = Some(AlphaFiniteBounds {
                            target: AlphaFiniteTarget::RepresentedFiniteFamily,
                            normalized_value: bounds.value,
                        });
                        for action in &mut value.actions {
                            let policy = bounds.policy_actions.get(&action.key).copied().flatten();
                            let operator =
                                bounds.operator_actions.get(&action.key).copied().flatten();
                            action.policy_bounds = policy
                                .map(|normalized_value| AlphaPolicyBounds { normalized_value });
                            apply_alpha_error_bounds(
                                action.value,
                                mass,
                                policy,
                                operator,
                                &mut action.lower,
                                &mut action.upper,
                                &mut action.error,
                            )?;
                            action.operator_bounds = bounds
                                .operator_actions
                                .get(&action.key)
                                .copied()
                                .flatten()
                                .map(|normalized_value| AlphaOperatorBounds { normalized_value });
                            action.finite_bounds =
                                bounds
                                    .actions
                                    .get(&action.key)
                                    .copied()
                                    .map(|normalized_value| AlphaFiniteBounds {
                                        target: AlphaFiniteTarget::RepresentedFiniteFamily,
                                        normalized_value,
                                    });
                        }
                    }
                }
                return Ok(completed);
            };
            if let Some(child) = completed {
                let (action, next_outcome, alpha, children) = parent
                    .current
                    .as_mut()
                    .ok_or("missing alpha parent continuation")?;
                children.push(Some(child.policy_trace.clone()));
                let edge = &family.nodes[parent.node].actions[*action].outcomes[*next_outcome - 1];
                for entry in &edge.entries {
                    alpha[entry.source] = finite(
                        alpha[entry.source]
                            + finite(entry.weight * child.alpha[entry.destination])?,
                    )?;
                }
            } else {
                parent.current = None;
            }
        }
    }
}

/// Convert normalized certificates to the evaluator's exact binary input mass.
/// Upper bounds cover the guarded family optimum; lower bounds belong to the
/// selected executable observation policy. Error includes floating arithmetic.
fn apply_alpha_error_bounds(
    estimate: f64,
    mass: &[f64],
    policy: Option<cell_enclosure::Interval>,
    optimum: Option<cell_enclosure::Interval>,
    lower: &mut Option<f64>,
    upper: &mut Option<f64>,
    error: &mut Option<f64>,
) -> Result<()> {
    use cell_enclosure::Interval;
    let Some((policy, optimum)) = policy.zip(optimum) else {
        return Ok(());
    };
    let total = mass.iter().try_fold(Interval::point(0.0), |sum, value| {
        sum.add(Interval::point(*value))
    })?;
    let lo = policy.mul(total)?.lower;
    let hi = optimum.mul(total)?.upper;
    if lo > hi {
        return Err("selected alpha policy exceeds certified family upper bound".into());
    }
    let distance = Interval::point(estimate).sub(Interval {
        lower: lo,
        upper: hi,
    })?;
    *lower = Some(lo);
    *upper = Some(hi);
    *error = Some(distance.lower.abs().max(distance.upper.abs()));
    Ok(())
}

struct FiniteAlphaNode {
    value: cell_enclosure::Interval,
    actions: std::collections::BTreeMap<String, cell_enclosure::Interval>,
    operator: Option<cell_enclosure::Interval>,
    operator_actions: std::collections::BTreeMap<String, Option<cell_enclosure::Interval>>,
    policy: Option<cell_enclosure::Interval>,
    policy_actions: std::collections::BTreeMap<String, Option<cell_enclosure::Interval>>,
}
enum FiniteAlphaResult {
    Known(FiniteAlphaNode),
    Infeasible,
    Unidentified,
}
struct FiniteAlphaActionWork {
    action: usize,
    outcome: usize,
    children: Vec<cell_enclosure::Interval>,
    operator_children: Vec<Option<cell_enclosure::Interval>>,
    policy_children: Vec<Option<cell_enclosure::Interval>>,
    pending_probability: cell_enclosure::Interval,
}
struct FiniteAlphaWork {
    node: usize,
    mass: cell_enclosure::MassBox,
    support: Vec<bool>,
    next_action: usize,
    current: Option<FiniteAlphaActionWork>,
    values: std::collections::BTreeMap<String, cell_enclosure::Interval>,
    operator_values: std::collections::BTreeMap<String, Option<cell_enclosure::Interval>>,
    policy_values: std::collections::BTreeMap<String, Option<cell_enclosure::Interval>>,
    trace: Option<std::sync::Arc<AlphaPolicyTrace>>,
}
fn finite_alpha_work(
    node: usize,
    mass: cell_enclosure::MassBox,
    trace: Option<std::sync::Arc<AlphaPolicyTrace>>,
) -> Result<FiniteAlphaWork> {
    Ok(FiniteAlphaWork {
        node,
        support: mass.possible_support()?,
        mass,
        next_action: 0,
        current: None,
        values: std::collections::BTreeMap::new(),
        operator_values: std::collections::BTreeMap::new(),
        policy_values: std::collections::BTreeMap::new(),
        trace,
    })
}

/// Algebra-only condition for the represented binary transition matrix. This
/// does not normalize a nearly stochastic matrix or certify how it was built.
fn finite_alpha_conserved(action: &AlphaFamilyAction, frame: &FiniteAlphaWork) -> Result<bool> {
    use cell_enclosure::{Interval, MassBox};
    for (source, possible) in frame.support.iter().enumerate() {
        if !possible {
            continue;
        }
        if !action.source_legal[source] {
            return Ok(false);
        }
        let probabilities = action
            .outcomes
            .iter()
            .flat_map(|edge| &edge.entries)
            .filter(|entry| entry.source == source)
            .map(|entry| Interval::point(entry.weight))
            .collect::<Vec<_>>();
        // Compile already checked positivity and dimensions. Failure here is
        // a non-unit EXACT binary sum, so a finite proof is unavailable even
        // when the old floating tolerance accepted the approximation.
        if (MassBox { probabilities }).validate().is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn finite_alpha_child<C>(
    family: &AlphaFamily<C>,
    frame: &FiniteAlphaWork,
    edge: &AlphaEdge,
) -> Result<(cell_enclosure::Interval, Option<cell_enclosure::MassBox>)> {
    use cell_enclosure::{Interval, conditional_mass_box, mass_box_extrema};
    let dimension = family.nodes[edge.child].basis_len;
    let mut masses = Vec::with_capacity(dimension);
    let mut source_totals = vec![Interval::point(0.0); frame.mass.probabilities.len()];
    for destination in 0..dimension {
        let mut coefficients = vec![Interval::point(0.0); frame.mass.probabilities.len()];
        for entry in edge
            .entries
            .iter()
            .filter(|entry| entry.destination == destination && frame.support[entry.source])
        {
            // Entries are unique per (source,destination) on this observation.
            coefficients[entry.source] = Interval::point(entry.weight);
            source_totals[entry.source] =
                source_totals[entry.source].add(Interval::point(entry.weight))?;
        }
        let value = mass_box_extrema(&frame.mass, &coefficients)?;
        masses.push(Interval {
            lower: value.lower.max(0.0),
            upper: value.upper.min(1.0),
        });
    }
    let probability = mass_box_extrema(&frame.mass, &source_totals)?;
    let probability = Interval {
        lower: probability.lower.max(0.0),
        upper: probability.upper.min(1.0),
    };
    if probability.upper == 0.0 {
        return Ok((probability, None));
    }
    Ok((probability, conditional_mass_box(&masses)?))
}

fn finite_alpha_action_value(
    frame: &FiniteAlphaWork,
    action: &AlphaFamilyAction,
    children: &[cell_enclosure::Interval],
    errors: Option<&[f64]>,
) -> Result<cell_enclosure::Interval> {
    use cell_enclosure::{Interval, MassBox, mass_box_extrema};
    let mut by_source = Vec::with_capacity(frame.support.len());
    for (source, possible) in frame.support.iter().enumerate() {
        if !possible {
            by_source.push(Interval::point(0.0));
            continue;
        }
        let mut probabilities = Vec::new();
        let mut values = Vec::new();
        let mut reward = Interval::point(action.reward_by_atom[source]);
        if let Some(errors) = errors {
            reward = reward.add(Interval {
                lower: -errors[source],
                upper: errors[source],
            })?;
        }
        for (edge, child) in action.outcomes.iter().zip(children) {
            reward = reward.add(Interval::point(edge.reward_by_atom[source]))?;
            for entry in edge.entries.iter().filter(|entry| entry.source == source) {
                probabilities.push(Interval::point(entry.weight));
                values.push(*child);
            }
        }
        by_source.push(reward.add(mass_box_extrema(&MassBox { probabilities }, &values)?)?);
    }
    mass_box_extrema(&frame.mass, &by_source)
}

/// The second pass is deliberately private and only called by the existing
/// evaluator. It shares the validated graph, action identities, observation
/// partition, terminal coefficients and capacity discipline with the point
/// pass. No new model, interpolation, policy graph or hidden-wise max is built.
fn evaluate_finite_alpha_bounds<M: AlphaInformationModel>(
    model: &M,
    family: &AlphaFamily<M::Chart>,
    root: usize,
    mass: &[f64],
    trace: std::sync::Arc<AlphaPolicyTrace>,
    maximum_evaluations: usize,
) -> Result<Option<FiniteAlphaNode>> {
    use cell_enclosure::{Guard, Interval, mass_box_extrema, normalized_mass_box};
    if maximum_evaluations == 0 {
        return Ok(None);
    }
    let root_node = &family.nodes[root];
    let Some(initial) = model.finite_mass_enclosure(root_node.time, &root_node.chart, mass)? else {
        return Ok(None);
    };
    initial.validate()?;
    let exact_input = normalized_mass_box(mass)?;
    if initial.probabilities.len() != root_node.basis_len
        || initial
            .probabilities
            .iter()
            .zip(&exact_input.probabilities)
            .any(|(claimed, actual)| claimed.lower > actual.lower || claimed.upper < actual.upper)
    {
        return Err("finite alpha mass enclosure does not cover normalized binary input".into());
    }
    let mut evaluations = 1usize;
    let mut stack = vec![finite_alpha_work(root, initial, Some(trace))?];
    loop {
        let frame = stack.last_mut().ok_or("missing finite alpha frame")?;
        let node = &family.nodes[frame.node];
        let completed = if let Some(terminal) = &node.terminal {
            match model.finite_terminal_admissible(node.time, &node.chart, &frame.mass)? {
                Some(Guard::MustLegal) => {
                    let mut result = FiniteAlphaNode {
                        value: mass_box_extrema(
                            &frame.mass,
                            &terminal
                                .coefficients
                                .iter()
                                .copied()
                                .map(Interval::point)
                                .collect::<Vec<_>>(),
                        )?,
                        actions: std::collections::BTreeMap::new(),
                        operator: terminal
                            .error_by_atom
                            .as_ref()
                            .map(|errors| {
                                let coefficients = terminal
                                    .coefficients
                                    .iter()
                                    .zip(errors)
                                    .map(|(value, error)| {
                                        Interval::point(*value).add(Interval {
                                            lower: -*error,
                                            upper: *error,
                                        })
                                    })
                                    .collect::<Result<Vec<_>>>()?;
                                mass_box_extrema(&frame.mass, &coefficients)
                            })
                            .transpose()?,
                        operator_actions: std::collections::BTreeMap::new(),
                        policy: None,
                        policy_actions: std::collections::BTreeMap::new(),
                    };
                    if frame
                        .trace
                        .as_ref()
                        .is_some_and(|trace| trace.choice.is_none())
                    {
                        result.policy = result.operator;
                    }
                    Some(FiniteAlphaResult::Known(result))
                }
                Some(Guard::Illegal) => Some(FiniteAlphaResult::Infeasible),
                Some(Guard::MayLegal) | None => Some(FiniteAlphaResult::Unidentified),
            }
        } else if frame.current.is_some() {
            let current = frame
                .current
                .as_ref()
                .ok_or("missing finite alpha action")?;
            let action = &node.actions[current.action];
            if current.outcome == action.outcomes.len() {
                let value = finite_alpha_action_value(frame, action, &current.children, None)?;
                let operator = if let Some(errors) = action.local_error_by_atom.as_deref() {
                    current
                        .operator_children
                        .iter()
                        .copied()
                        .collect::<Option<Vec<_>>>()
                        .map(|children| {
                            finite_alpha_action_value(frame, action, &children, Some(errors))
                        })
                        .transpose()?
                } else {
                    None
                };
                let policy = if frame
                    .trace
                    .as_ref()
                    .is_some_and(|trace| trace.actions.contains_key(&action.key))
                {
                    action
                        .local_error_by_atom
                        .as_deref()
                        .and_then(|errors| {
                            current
                                .policy_children
                                .iter()
                                .copied()
                                .collect::<Option<Vec<_>>>()
                                .map(|children| {
                                    finite_alpha_action_value(
                                        frame,
                                        action,
                                        &children,
                                        Some(errors),
                                    )
                                })
                        })
                        .transpose()?
                } else {
                    None
                };
                frame.policy_values.insert(action.key.clone(), policy);
                frame.values.insert(action.key.clone(), value);
                frame.operator_values.insert(action.key.clone(), operator);
                frame.current = None;
                None
            } else {
                let edge = &action.outcomes[current.outcome];
                let (probability, child) = finite_alpha_child(family, frame, edge)?;
                let current = frame
                    .current
                    .as_mut()
                    .ok_or("missing finite alpha action")?;
                let child_trace = frame
                    .trace
                    .as_ref()
                    .and_then(|trace| trace.actions.get(&action.key))
                    .and_then(|children| children.get(current.outcome))
                    .cloned()
                    .flatten();
                current.outcome += 1;
                current.pending_probability = probability;
                if let Some(child) = child {
                    evaluations = evaluations.checked_add(1).ok_or(COMPUTE_DEADLINE)?;
                    if evaluations > maximum_evaluations {
                        return Ok(None);
                    }
                    stack.push(finite_alpha_work(edge.child, child, child_trace)?);
                } else {
                    current.children.push(Interval::point(0.0));
                    current.operator_children.push(Some(Interval::point(0.0)));
                    current.policy_children.push(Some(Interval::point(0.0)));
                }
                None
            }
        } else if frame.next_action < node.actions.len() {
            let action_index = frame.next_action;
            frame.next_action += 1;
            let action = &node.actions[action_index];
            match model.finite_admissible(node.time, &node.chart, &action.key, &frame.mass)? {
                Some(Guard::Illegal) => None,
                Some(Guard::MustLegal) => {
                    if !finite_alpha_conserved(action, frame)? {
                        Some(FiniteAlphaResult::Unidentified)
                    } else {
                        frame.current = Some(FiniteAlphaActionWork {
                            action: action_index,
                            outcome: 0,
                            children: vec![],
                            operator_children: vec![],
                            policy_children: vec![],
                            pending_probability: Interval::point(0.0),
                        });
                        None
                    }
                }
                Some(Guard::MayLegal) | None => Some(FiniteAlphaResult::Unidentified),
            }
        } else if frame.values.is_empty() {
            Some(FiniteAlphaResult::Infeasible)
        } else {
            Some(FiniteAlphaResult::Known(FiniteAlphaNode {
                value: Interval {
                    lower: frame
                        .values
                        .values()
                        .map(|v| v.lower)
                        .fold(f64::NEG_INFINITY, f64::max),
                    upper: frame
                        .values
                        .values()
                        .map(|v| v.upper)
                        .fold(f64::NEG_INFINITY, f64::max),
                },
                operator: frame
                    .operator_values
                    .values()
                    .copied()
                    .collect::<Option<Vec<_>>>()
                    .map(|values| Interval {
                        lower: values
                            .iter()
                            .map(|v| v.lower)
                            .fold(f64::NEG_INFINITY, f64::max),
                        upper: values
                            .iter()
                            .map(|v| v.upper)
                            .fold(f64::NEG_INFINITY, f64::max),
                    }),
                policy: frame
                    .trace
                    .as_ref()
                    .and_then(|trace| trace.choice.as_ref())
                    .and_then(|key| frame.policy_values.get(key))
                    .copied()
                    .flatten(),
                policy_actions: std::mem::take(&mut frame.policy_values),
                operator_actions: std::mem::take(&mut frame.operator_values),
                actions: std::mem::take(&mut frame.values),
            }))
        };
        if let Some(completed) = completed {
            stack.pop();
            let Some(parent) = stack.last_mut() else {
                return Ok(match completed {
                    FiniteAlphaResult::Known(value) => Some(value),
                    FiniteAlphaResult::Infeasible | FiniteAlphaResult::Unidentified => None,
                });
            };
            match completed {
                FiniteAlphaResult::Known(child) => {
                    let current = parent
                        .current
                        .as_mut()
                        .ok_or("missing finite alpha parent")?;
                    current.children.push(child.value);
                    current.operator_children.push(child.operator);
                    current.policy_children.push(child.policy);
                }
                FiniteAlphaResult::Unidentified => return Ok(None),
                FiniteAlphaResult::Infeasible => {
                    if parent
                        .current
                        .as_ref()
                        .ok_or("missing finite alpha parent")?
                        .pending_probability
                        .lower
                        <= 0.0
                    {
                        // A dead child possible only on part of this box changes
                        // the feasible policy set; no whole-box proof yet.
                        return Ok(None);
                    }
                    parent.current = None;
                }
            }
        }
    }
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
    /// Instantaneous variance of coordinate `d`: its own plus every
    /// factor's σ²·u_d².
    pub fn marginal_variance(&self, d: usize) -> f64 {
        self.variance[d]
            + self
                .factors
                .iter()
                .map(|f| f.variance * f.loadings.get(d).map_or(0.0, |u| u * u))
                .sum::<f64>()
    }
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Slice {
    pub time: f64,
    pub value: Vec<f64>,
    pub supported: Vec<bool>,
    /// Not stored by the solver: online decisions recompute their
    /// candidates and never read a stored policy, and one action identity per
    /// node and slice dominated a release's memory. Empty, or one per node
    /// in an older artifact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy: Vec<Choice>,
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
    pub fn unknown_terms(&self) -> Vec<&'static str> {
        self.terms()
            .into_iter()
            .filter_map(|(name, term)| {
                (name != "event_tail"
                    || term
                        .as_ref()
                        .is_none_or(|term| !term.certifies_upper_bound()))
                .then_some(name)
            })
            .collect()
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValueFunction {
    pub model_version: String,
    pub domain: Domain,
    /// Terminal first, then strictly decreasing physical times.
    pub slices: Vec<Slice>,
    pub largest_exit_rate: f64,
    pub error: ErrorBudget,
    /// Interventions left out of this value because a finite outcome fell
    /// off the mesh (counted per solve step, node and action). Each is an
    /// action-domain gap with no known bound: a value with any is not
    /// certified for admitting new risk (`ReadinessCertificate::value`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub off_mesh_exclusions: u64,
    /// Sup-norm bound (money) on what the explicit step (at most one event
    /// of the mesh chain per step) loses against the exact evolution of the
    /// same mesh chain under the same actions held over each step, summed
    /// over the solve's steps. For a generator L of total rate ≤ λ,
    /// ‖Lg‖ ≤ λ·osc g, so ‖(e^{dt·L} − I − dt·L)V‖ ≤ osc V·(e^{2λdt} − 1 −
    /// 2λdt)/2 and the reward integral is off by at most osc r·((e^{2λdt} −
    /// 1)/(2λ) − dt)/2; the Bellman maximum and the intervention closure are
    /// non-expansive, so the steps add. It does not cover the mesh
    /// (interpolation) error or interventions between steps (reviews are
    /// discrete online too).
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub multi_event_bound: f64,
}
fn is_zero(value: &u64) -> bool {
    *value == 0
}
fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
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
    pub fn interpolate(&self, state: &State, values: &[f64]) -> Result<f64> {
        if values.len() != self.size()? {
            return Err("value mesh dimension mismatch".into());
        }
        finite(
            self.weights(state)?
                .into_iter()
                .map(|(i, w)| values[i] * w)
                .sum(),
        )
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
/// (e^{−x}, E(x), P(x)) with E(x) = (1 − e^{−x})/x = ∫_0^1 e^{−xv} dv and
/// P(x) = (1 − e^{−x}(1 + x))/x² = ∫_0^1 v·e^{−xv} dv, for x ≥ 0 (E(0) = 1,
/// P(0) = 1/2). Below x = 1/2, P comes from its alternating series
/// Σ_n (−1)^n (n+1)/(n+2)! xⁿ (terms decrease, so the error is below the
/// first omitted term, < 10^-17 at the stop); above, the closed forms
/// lose at most a few ulps relative to their O(1/x) values.
fn exponential_weights(x: f64) -> (f64, f64, f64) {
    if x <= 0.0 {
        return (1.0, 1.0, 0.5);
    }
    let decay = (-x).exp();
    let e = -(-x).exp_m1() / x;
    let p = if x < 0.5 {
        let mut sum = 0.0;
        let mut term: f64 = 0.5; // n = 0: 1/2!
        let mut n = 0.0;
        while term.abs() > 1e-18 {
            sum += term;
            // term_{n+1} / term_n = −x (n+2)/((n+1)(n+3))
            term *= -x * (n + 2.0) / ((n + 1.0) * (n + 3.0));
            n += 1.0;
        }
        sum
    } else {
        (-(-x).exp_m1() - x * decay) / (x * x)
    };
    (decay, e, p)
}
fn finite(x: f64) -> Result<f64> {
    if x.is_finite() {
        Ok(x)
    } else {
        Err("HJB-QVI arithmetic overflow".into())
    }
}
/// One node's time-independent generator (see `InformationModel::time_homogeneous`).
#[cfg(any(feature = "offline-model-tools", test))]
#[derive(Default)]
struct CachedNode {
    boundary: Option<f64>,
    rows: Vec<Row>,
    batches: Vec<BatchAction>,
    interventions: Vec<PreparedIntervention>,
}
/// One outcome of a same-time intervention, checked and located on the
/// mesh: its interpolation stencil, or off the mesh where the model lets the
/// action be dropped there.
#[cfg(any(feature = "offline-model-tools", test))]
enum PreparedOutcome {
    OnMesh {
        probability: f64,
        reward: f64,
        stencil: Vec<(usize, f64)>,
    },
    OffMesh,
}
/// A node's same-time intervention with every outcome prepared (law,
/// normalization and rank checked once).
#[cfg(any(feature = "offline-model-tools", test))]
struct PreparedIntervention {
    outcomes: Vec<PreparedOutcome>,
}
/// The interventions of node `i` at `at`, checked and located on the mesh
/// (empty where the node is a boundary or not viable). Shared by the cache
/// of a time-homogeneous model and the per-step build of any other.
#[cfg(any(feature = "offline-model-tools", test))]
fn prepare_interventions(
    model: &impl InformationModel,
    domain: &Domain,
    options: &Options,
    at: f64,
    state: &State,
    ranks: &[u64],
    i: usize,
) -> Result<Vec<PreparedIntervention>> {
    let interventions = model.interventions(at, state)?;
    if interventions.len() > options.maximum_actions {
        return Err("intervention action capacity exceeded".into());
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut prepared = Vec::with_capacity(interventions.len());
    for intervention in interventions {
        if intervention.id.is_empty()
            || !ids.insert(intervention.id.clone())
            || intervention.outcomes.is_empty()
            || intervention.outcomes.len() > options.maximum_branches
        {
            return Err("invalid intervention domain".into());
        }
        let mut mass = 0.0;
        let mut outcomes = Vec::with_capacity(intervention.outcomes.len());
        for (probability, destination, reward) in intervention.outcomes {
            if !probability.is_finite() || probability <= 0.0 || !reward.is_finite() {
                return Err("invalid intervention outcome".into());
            }
            mass += probability;
            // A finite outcome off the mesh cannot be valued without
            // extrapolation: where the model allows it the action is not
            // available here; otherwise (the no-new-risk baseline) the mesh
            // is too small.
            let stencil = match domain.weights_on_valid_mesh(&destination) {
                Ok(stencil) => stencil,
                Err(error)
                    if error == OUTSIDE_SUPPORT
                        && !model.drops_off_mesh_interventions(state, &intervention.id)? =>
                {
                    return Err(format!(
                        "intervention {} leaves the value mesh where it may not be dropped (no-new-risk action); widen the mesh",
                        intervention.id
                    ));
                }
                Err(error) if error == OUTSIDE_SUPPORT => {
                    outcomes.push(PreparedOutcome::OffMesh);
                    continue;
                }
                Err(error) => return Err(error),
            };
            if stencil.iter().any(|(j, _)| ranks[*j] >= ranks[i]) {
                return Err(
                    "instantaneous control cycle or missing resource-state augmentation".into(),
                );
            }
            outcomes.push(PreparedOutcome::OnMesh {
                probability,
                reward,
                stencil,
            });
        }
        if !mass.is_finite() || (mass - 1.0).abs() > 1e-12 {
            return Err("intervention law is not normalized".into());
        }
        prepared.push(PreparedIntervention { outcomes });
    }
    Ok(prepared)
}
struct Row {
    id: String,
    rate: f64,
    reward: f64,
    destinations: Vec<(f64, State)>,
    /// Interpolation stencil of each destination, in the same order.
    #[cfg(any(feature = "offline-model-tools", test))]
    stencils: Vec<Vec<(usize, f64)>>,
    /// Moves out of the mesh through a truncated end (rate, destination):
    /// valued with the model's exit value, never interpolated.
    exits: Vec<(f64, State)>,
}
/// The generator row of `flow` at `state`. `truncated[d]` marks an axis
/// whose mesh ends are an artificial truncation (empty: none): there a move
/// beyond the end (outward drift or diffusion at the end node, through a
/// virtual node at the end cell's spacing; a jump beyond) is an exit, not
/// an unsupported operator.
fn row(
    domain: &Domain,
    state: &State,
    flow: Flow,
    capacity: usize,
    truncated: &[bool],
) -> Result<Row> {
    let cut = |d: usize| truncated.get(d).copied().unwrap_or(false);
    if flow.id.is_empty()
        || flow.drift.len() != domain.axes.len()
        || flow.variance.len() != domain.axes.len()
        || !flow.wealth_rate.is_finite()
        || flow.jumps.len() > capacity
    {
        return Err("invalid continuous generator action".into());
    }
    let mut destinations = Vec::new();
    let mut exits = Vec::new();
    let mut rate = 0.0;
    let mut reward = flow.wealth_rate;
    // Upwind transport: the whole drift vector b moves the state to
    // x + b·τ with τ = 1/transport_rate, the time the first coordinate takes
    // to reach its next mesh level. On the posterior simplex all n masses
    // move, including the implicit p_n = 1 − Σ_{i<d} p_i with drift
    // b_n = −Σ_{i<d} b_i (audit qvi.rs:335): its level must bound τ too, or
    // x + b·τ leaves the simplex. With every coordinate (p_n included)
    // stopped at or before its next level, the destination lies in the
    // closed simplex (each p_i ∈ [0, 1] and p_n ≥ 0). Posterior levels use
    // the lattice snap of `simplex_weights`, so a coordinate on a level up
    // to rounding moves one cell, not an ulp at a rate of order 1/ε.
    let simplex = domain.simplex_prefix;
    let cells = if simplex > 0 {
        domain.axes[0].len() - 1
    } else {
        0
    };
    let c = cells as f64;
    let snap = c * (1e-12 + 4.0 * (simplex + 2) as f64 * f64::EPSILON);
    // Near a boundary level (0, or c for a single mass) the snap must not
    // turn a real interior state into "outward drift": no-arrival filter
    // drift is p_i' = p_i(h̄ − h_i), so p_i = 10^-13 decaying is an interior
    // point whose mass never reaches 0, and the level beyond 0 does not
    // exist. There the next level is the boundary itself and the distance
    // is the exact remainder r = |x − level| (> 0): τ = r/|b| is the time
    // the linear transport takes to reach the boundary, so the destination
    // lies in the closed simplex. For filter drift |b| ≤ p_i·max|h̄ − h_i|
    // and r = p_i (level 0) or 1 − p_i = Σ_{j≠i} p_j (level 1, where
    // |b_i| = |Σ_{j≠i} b_j| ≤ Σ_{j≠i} p_j·max|h̄ − h_j|), so the rate
    // |b|/r stays bounded by the hazard spread however small r is. Only a
    // coordinate exactly on the boundary with outward drift (r = 0, a
    // drift no posterior filter produces there) remains an error, as does a
    // rate that overflows.
    let lattice_distance = |x: f64, b: f64| -> Option<f64> {
        let scaled = x * c;
        let nearest = scaled.round();
        let on_level = (scaled - nearest).abs() <= snap;
        let at_boundary = (nearest == 0.0 && b < 0.0) || (nearest == c && b > 0.0);
        if on_level && at_boundary {
            let remainder = if b < 0.0 { scaled } else { c - scaled };
            return (remainder > 0.0 && (b.abs() * c / remainder).is_finite())
                .then_some(remainder / c);
        }
        let target = if b > 0.0 {
            if on_level {
                nearest + 1.0
            } else {
                scaled.ceil()
            }
        } else if on_level {
            nearest - 1.0
        } else {
            scaled.floor()
        };
        (0.0..=c)
            .contains(&target)
            .then(|| (target - scaled).abs() / c)
    };
    let mut transport_rate: f64 = 0.0;
    for (d, axis) in domain.axes.iter().enumerate() {
        let x = state.coordinates[d];
        let b = flow.drift[d];
        if !b.is_finite() {
            return Err("invalid drift".into());
        }
        if b == 0.0 {
            continue;
        }
        let distance = if d < simplex {
            lattice_distance(x, b)
        } else if b > 0.0 {
            axis.iter().find(|v| **v > x).map(|v| *v - x).or_else(|| {
                // A truncated end: the virtual node one end cell beyond.
                (cut(d) && x == axis[axis.len() - 1])
                    .then(|| axis[axis.len() - 1] - axis[axis.len() - 2])
            })
        } else {
            axis.iter()
                .rev()
                .find(|v| **v < x)
                .map(|v| x - *v)
                .or_else(|| (cut(d) && x == axis[0]).then(|| axis[1] - axis[0]))
        }
        .ok_or("outward drift at unresolved truncation boundary")?;
        transport_rate = transport_rate.max(b.abs() / distance);
    }
    // The implicit mass and its drift (third review of 80c7ae4/8e22cf3).
    // The drift of p_n is the model's own b_n (`Flow::implicit_drift`), not
    // the computed −Σ_{i<n} b_i: each b_i = p_i(h̄ − h_i) carries an
    // absolute rounding of order ε·p_i·h̄ from the cancellation in h̄ − h_i,
    // so −Σ b_i is off by about ε·h̄ whatever Σ|b_i| is, and no threshold
    // relative to Σ|b_i| separates that residue from a motion of p_n (near a
    // vertex, or with hazards of a small relative spread, the residue passed
    // the old 4(d + 2)·ε·Σ|b_i| margin and, negative at p_n = 0, dropped the
    // flow as an outward drift). The formula b_n = Σ_i p_i A_in − p_n Σ_j
    // A_nj + p_n(h̄ − h_n) is exactly the inflow (≥ 0) at p_n = 0, so a face
    // posterior keeps its flow; a negative b_n at p_n = 0 is a model that
    // moves mass out of the simplex and stays an unsupported operator.
    let implicit = if simplex > 0 {
        let b_last = flow
            .implicit_drift
            .ok_or("posterior flow without the drift of its implicit mass")?;
        if !b_last.is_finite() {
            return Err("invalid drift".into());
        }
        let x_last = posterior_remainder(&state.coordinates[..simplex])
            .ok_or("interpolation outside posterior simplex")?;
        if b_last != 0.0 {
            let distance = lattice_distance(x_last, b_last)
                .ok_or("outward drift at unresolved truncation boundary")?;
            transport_rate = transport_rate.max(b_last.abs() / distance);
        }
        // The computed Σ_{i≤n} b_i is 0 up to rounding (of order ε·h̄, not
        // of order ε·Σ|b_i|). Over one transport step it moves the total
        // mass by τ·Σ b; τ is capped so that this defect stays below
        // MASS_DEFECT. Any τ is a consistent upwind step (rate 1/τ,
        // displacement b·τ: the generator's first moment is b); a smaller τ
        // only stops the destination before the next level. Near a vertex,
        // where |b| → 0 and the level distance would make τ ~ cell/|b|, this
        // keeps the rounding of b from dominating the destination.
        const MASS_DEFECT: f64 = 1e-9;
        let defect = (flow.drift[..simplex].iter().sum::<f64>() + b_last).abs();
        transport_rate = transport_rate.max(defect / MASS_DEFECT);
        Some((x_last, b_last))
    } else {
        if flow.implicit_drift.is_some() {
            return Err("implicit posterior drift without a posterior mesh".into());
        }
        None
    };
    if transport_rate > 0.0 {
        let mut destination = State {
            mode: state.mode,
            coordinates: state
                .coordinates
                .iter()
                .zip(&flow.drift)
                .map(|(x, b)| x + b / transport_rate)
                .collect(),
        };
        // A posterior coordinate that stops on the level 0 may round to
        // −ulp; it is that level.
        for x in &mut destination.coordinates[..simplex] {
            if *x < 0.0 && *x * c >= -snap {
                *x = 0.0;
            }
        }
        // All n masses move with the model's drifts: y_i = x_i + b_i·τ and
        // y_n = x_n + b_n·τ. In real arithmetic Σ_{i≤n} b_i = 0 and Σ y = 1;
        // in floating point Σ y = 1 + (Σ b)·τ + rounding, with (Σ b)·τ of
        // order ε·h̄·τ, at most MASS_DEFECT by the cap on τ above). The
        // prefix is stored as y_i / Σ y, so that the implied last mass is
        // y_n / Σ y: on the face (x_n = 0, b_n = 0) the destination stays on
        // the face exactly. A defect well above MASS_DEFECT is not rounding.
        if let Some((x_last, b_last)) = implicit {
            let mut y_last = x_last + b_last / transport_rate;
            if y_last < 0.0 && y_last * c >= -snap {
                y_last = 0.0;
            }
            let prefix = &mut destination.coordinates[..simplex];
            let total = prefix.iter().sum::<f64>() + y_last;
            if !total.is_finite() || y_last < 0.0 || (total - 1.0).abs() > 4e-9 {
                return Err("posterior drift does not conserve probability mass".into());
            }
            prefix.iter_mut().for_each(|y| *y /= total);
        }
        // A face transport (p_n on 0, its rounding drift taken as 0) may end
        // with Σ_{i<d} p_i = 1 + O(ulps); that is the face p_n = 0, stored
        // with Σ ≤ 1 exactly (a larger excess stays an error).
        if simplex > 0 && destination.coordinates[..simplex].iter().sum::<f64>() > 1.0 {
            project_posterior_prefix(&mut destination.coordinates[..simplex])?;
        }
        if domain.exits(&destination, truncated)? {
            exits.push((transport_rate, destination));
        } else {
            domain.weights(&destination)?;
            destinations.push((transport_rate, destination));
        }
        rate += transport_rate;
    }
    for (d, axis) in domain.axes.iter().enumerate() {
        let x = state.coordinates[d];
        if !x.is_finite() || x < axis[0] || x > axis[axis.len() - 1] {
            return Err("generator state outside continuous domain".into());
        }
        let upper = axis.partition_point(|a| *a < x);
        let exact = upper < axis.len() && axis[upper] == x;
        let at = if exact { upper } else { upper - 1 };
        let b: f64 = 0.0;
        let variance = flow.variance[d];
        if !b.is_finite() || !variance.is_finite() || variance < 0.0 {
            return Err("invalid drift/covariance".into());
        }
        if !cut(d)
            && ((x == axis[0] && (b < 0.0 || variance > 0.0))
                || (x == axis[axis.len() - 1] && (b > 0.0 || variance > 0.0)))
        {
            return Err("outward generator at unresolved truncation boundary".into());
        }
        let left_index = if exact { at.checked_sub(1) } else { Some(at) };
        let right_index = if exact {
            if at + 1 < axis.len() {
                Some(at + 1)
            } else {
                None
            }
        } else {
            Some(upper)
        };
        // At a truncated end the missing neighbour is the virtual node one
        // end cell beyond (an exit).
        let n = axis.len();
        let left_node = left_index
            .map(|i| axis[i])
            .or_else(|| cut(d).then(|| axis[0] - (axis[1] - axis[0])));
        let right_node = right_index
            .map(|i| axis[i])
            .or_else(|| cut(d).then(|| axis[n - 1] + (axis[n - 1] - axis[n - 2])));
        let left = left_node.map_or(0.0, |v| x - v);
        let right = right_node.map_or(0.0, |v| v - x);
        for side in [-1_i8, 1] {
            let distance = if side < 0 { left } else { right };
            if distance == 0.0 {
                continue;
            }
            let diffusion = if variance == 0.0 {
                0.0
            } else {
                variance / (distance * (left + right))
            };
            let upwind = 0.0;
            let intensity = finite(diffusion + upwind)?;
            if intensity > 0.0 {
                let mut destination = state.clone();
                destination.coordinates[d] = if side < 0 {
                    left_node.ok_or("missing left stencil")?
                } else {
                    right_node.ok_or("missing right stencil")?
                };
                if domain.exits(&destination, truncated)? {
                    exits.push((intensity, destination));
                } else {
                    destinations.push((intensity, destination));
                }
                rate += intensity;
            }
        }
    }
    // Common factors: σ²·(u·∇)² discretized along u (Kushner's chain): the
    // state moves to x + h₊·u or x − h₋·u, h± the step along ±u to the first
    // mesh level (or virtual node beyond a truncated end) of any coordinate
    // it moves, at rates σ²/(h±(h₊ + h₋)). The first moment is 0, the second
    // σ²·u·uᵀ, and every coordinate moves by the same multiple of its
    // loading: differences of coordinates with equal loadings stay fixed.
    // A destination off the mesh in the other loaded coordinates is valued
    // by the positive interpolation stencil (monotone).
    for factor in &flow.factors {
        if factor.loadings.len() != domain.axes.len()
            || factor.loadings.iter().any(|u| !u.is_finite())
            || !factor.variance.is_finite()
            || factor.variance < 0.0
        {
            return Err("invalid common factor".into());
        }
        if factor.variance == 0.0 || factor.loadings.iter().all(|u| *u == 0.0) {
            continue;
        }
        if factor.loadings[..simplex].iter().any(|u| *u != 0.0) {
            return Err("common factor on a posterior coordinate".into());
        }
        // A1–D2 review, A1: a destination off the mesh in some loaded
        // coordinate is valued by positive interpolation, which is monotone
        // but not consistent: with u = (1, 1), spacings h and 2h and
        // φ = (x − y)², the chain gives σ² at the origin for every h while
        // σ²/2·(u·∇)²φ = 0. At a mesh node (the solve) the step must
        // therefore reach a point that is a mesh level (or the virtual node
        // beyond a truncated end) of every loaded coordinate at once: the
        // smallest common step along ±u (a wide stencil on commensurate
        // meshes, e.g. 2h for spacings h and 2h). Then no interpolation
        // enters, the first moment is 0 and the second σ²·u·uᵀ exactly, and
        // the local error is σ²(h₊ − h₋)/6·(u·∇)³φ + O(h²). Without a common
        // level the mesh is refused: the generator must align its meshes (or
        // remove the redundant coordinate). Off the mesh (online hold values
        // of the released V̂) the destination is interpolated as before:
        // that operator is V̂'s own, not a discretization claim.
        let loaded: Vec<usize> = (0..domain.axes.len())
            .filter(|d| factor.loadings[*d] != 0.0)
            .collect();
        let on_mesh = loaded
            .iter()
            .all(|d| domain.axes[*d].contains(&state.coordinates[*d]));
        let levels = |d: usize, u: f64| -> Vec<f64> {
            let axis = &domain.axes[d];
            let x = state.coordinates[d];
            let n = axis.len();
            let mut out: Vec<f64> = if u > 0.0 {
                axis.iter()
                    .filter(|v| **v > x)
                    .map(|v| (*v - x) / u.abs())
                    .collect()
            } else {
                axis.iter()
                    .rev()
                    .filter(|v| **v < x)
                    .map(|v| (x - *v) / u.abs())
                    .collect()
            };
            if out.is_empty() && cut(d) && n >= 2 {
                if u > 0.0 && x == axis[n - 1] {
                    out.push((axis[n - 1] - axis[n - 2]) / u.abs());
                } else if u < 0.0 && x == axis[0] {
                    out.push((axis[1] - axis[0]) / u.abs());
                }
            }
            out
        };
        let mut steps = [f64::INFINITY; 2];
        for (k, sign) in [-1.0_f64, 1.0].into_iter().enumerate() {
            let per_axis: Vec<Vec<f64>> = loaded
                .iter()
                .map(|d| levels(*d, factor.loadings[*d] * sign))
                .collect();
            if per_axis.iter().any(|l| l.is_empty()) {
                return Err("outward generator at unresolved truncation boundary".into());
            }
            steps[k] = if on_mesh {
                let same = |a: f64, b: f64| (a - b).abs() <= 1e-9 * a.abs().max(b.abs());
                per_axis[0]
                    .iter()
                    .copied()
                    .find(|s| per_axis[1..].iter().all(|l| l.iter().any(|t| same(*s, *t))))
                    .ok_or(
                        "common factor has no common mesh level along its direction \
                         (off-mesh interpolation is inconsistent): align the meshes",
                    )?
            } else {
                per_axis.iter().map(|l| l[0]).fold(f64::INFINITY, f64::min)
            };
        }
        let (down, up) = (steps[0], steps[1]);
        if !(down.is_finite() && up.is_finite() && down > 0.0 && up > 0.0) {
            return Err("invalid common factor step".into());
        }
        for (step, sign) in [(down, -1.0_f64), (up, 1.0)] {
            let intensity = finite(factor.variance / (step * (down + up)))?;
            let mut destination = State {
                mode: state.mode,
                coordinates: state
                    .coordinates
                    .iter()
                    .zip(&factor.loadings)
                    .map(|(x, u)| x + sign * step * u)
                    .collect(),
            };
            // The common level exactly (no rounding residue that would
            // reintroduce an interpolation stencil).
            if on_mesh {
                for d in &loaded {
                    let y = destination.coordinates[*d];
                    if let Some(v) = domain.axes[*d]
                        .iter()
                        .copied()
                        .find(|v| (v - y).abs() <= 1e-9 * v.abs().max(y.abs()).max(1e-300))
                    {
                        destination.coordinates[*d] = v;
                    }
                }
            }
            if domain.exits(&destination, truncated)? {
                exits.push((intensity, destination));
            } else {
                domain.weights(&destination)?;
                destinations.push((intensity, destination));
            }
            rate += intensity;
        }
    }
    for jump in flow.jumps {
        if !jump.intensity.is_finite() || jump.intensity < 0.0 || !jump.wealth_change.is_finite() {
            return Err("invalid marked jump law".into());
        }
        if jump.intensity == 0.0 {
            continue;
        }
        reward += jump.intensity * jump.wealth_change;
        rate += jump.intensity;
        if domain.exits(&jump.destination, truncated)? {
            exits.push((jump.intensity, jump.destination));
        } else {
            domain.weights(&jump.destination)?;
            destinations.push((jump.intensity, jump.destination));
        }
    }
    if destinations.len() + exits.len() > capacity {
        return Err("generator stencil capacity exceeded".into());
    }
    #[cfg(any(feature = "offline-model-tools", test))]
    let stencils = destinations
        .iter()
        .map(|(_, s)| domain.weights(s))
        .collect::<Result<_>>()?;
    Ok(Row {
        id: flow.id,
        rate: finite(rate)?,
        reward: finite(reward)?,
        destinations,
        #[cfg(any(feature = "offline-model-tools", test))]
        stencils,
        exits,
    })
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
/// Sampled truncation diagnostic: finite mesh nodes and released slice
/// times supply drift/variance maxima and sampled value amplitude. The
/// maximal inequality is valid only if those quantities bound the entire
/// stopped process and outside continuation; a finite scan does not prove
/// this for arbitrary nonlinear coefficients, controlled impulses or the
/// unresolved outside tail. TruncationExtension therefore remains an
/// estimate and cannot authorize risk through ErrorBudget::total.
pub fn exit_bound(
    model: &impl InformationModel,
    value: &ValueFunction,
) -> Result<Option<ExitBound>> {
    let domain = &value.domain;
    let mask = truncation_mask(model, domain)?;
    let mut axes: Vec<ExitAxis> = mask
        .iter()
        .enumerate()
        .filter(|(_, t)| **t)
        .map(|(d, _)| ExitAxis {
            axis: d,
            lower: domain.axes[d][0],
            upper: domain.axes[d][domain.axes[d].len() - 1],
            drift_up: 0.0,
            drift_down: 0.0,
            variance: 0.0,
            lower_sealed: true,
            upper_sealed: true,
            controlled: false,
        })
        .collect();
    if axes.is_empty() {
        return Ok(None);
    }
    let end = value.slices.first().ok_or("empty QVI value")?.time;
    let nodes = domain.nodes()?;
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    for slice in &value.slices {
        for (v, ok) in slice.value.iter().zip(&slice.supported) {
            if *ok {
                low = low.min(*v);
                high = high.max(*v);
            }
        }
    }
    // (mean, second moment, any move down, any move up) of the jumps.
    let moments = |x: &State, moves: &[(f64, &State)], d: usize| {
        let mut mean = 0.0;
        let mut square = 0.0;
        let (mut down, mut up) = (false, false);
        for (rate, y) in moves {
            let delta = y.coordinates[d] - x.coordinates[d];
            mean += rate * delta;
            square += rate * delta * delta;
            down |= *rate > 0.0 && delta < 0.0;
            up |= *rate > 0.0 && delta > 0.0;
        }
        (mean, square, down, up)
    };
    // The drift at an end node must not point outward for the end to be
    // sealed.
    let seal = |axis: &mut ExitAxis, x: f64, b: f64, down: bool, up: bool, s: f64| {
        if s > 0.0 || down {
            axis.lower_sealed = false;
        }
        if s > 0.0 || up {
            axis.upper_sealed = false;
        }
        if x == axis.lower && b < 0.0 {
            axis.lower_sealed = false;
        }
        if x == axis.upper && b > 0.0 {
            axis.upper_sealed = false;
        }
    };
    for slice in value.slices.iter().skip(1) {
        let time = slice.time;
        for node in &nodes {
            if !model.viable(time, node, false)? || model.boundary(time, node)?.is_some() {
                continue;
            }
            for flow in model.flows(time, node)? {
                let moves: Vec<(f64, &State)> = flow
                    .jumps
                    .iter()
                    .map(|j| (j.intensity, &j.destination))
                    .collect();
                for axis in &mut axes {
                    let (mean, square, down, up) = moments(node, &moves, axis.axis);
                    let drift = flow.drift[axis.axis];
                    let variance = flow.marginal_variance(axis.axis);
                    let b = drift + mean;
                    let s = variance + square;
                    if !b.is_finite() || !s.is_finite() {
                        return Err("truncation exit bound overflow".into());
                    }
                    axis.drift_up = axis.drift_up.max(b);
                    axis.drift_down = axis.drift_down.max(-b);
                    axis.variance = axis.variance.max(s);
                    seal(axis, node.coordinates[axis.axis], drift, down, up, variance);
                }
            }
            for batch in model.batches(time, node)? {
                let moves: Vec<(f64, &State)> = batch
                    .outcomes
                    .iter()
                    .map(|(p, y, _)| (p / batch.duration, y))
                    .collect();
                for axis in &mut axes {
                    let (mean, square, down, up) = moments(node, &moves, axis.axis);
                    axis.drift_up = axis.drift_up.max(mean);
                    axis.drift_down = axis.drift_down.max(-mean);
                    axis.variance = axis.variance.max(square);
                    seal(axis, node.coordinates[axis.axis], 0.0, down, up, 0.0);
                }
            }
            for intervention in model.interventions(time, node)? {
                for (_, y, _) in &intervention.outcomes {
                    for axis in &mut axes {
                        if y.coordinates[axis.axis] != node.coordinates[axis.axis] {
                            axis.controlled = true;
                        }
                    }
                }
            }
            // Exit values one end cell beyond each truncated end.
            for axis in &axes {
                let grid = &domain.axes[axis.axis];
                let n = grid.len();
                let x = node.coordinates[axis.axis];
                let beyond = if x == grid[0] {
                    Some(grid[0] - (grid[1] - grid[0]))
                } else if x == grid[n - 1] {
                    Some(grid[n - 1] + (grid[n - 1] - grid[n - 2]))
                } else {
                    None
                };
                if let Some(beyond) = beyond {
                    let mut exit = node.clone();
                    exit.coordinates[axis.axis] = beyond;
                    if let Some(v) = model.exit_value(time, &exit)? {
                        let v = finite(v)?;
                        low = low.min(v);
                        high = high.max(v);
                    }
                }
            }
        }
    }
    let mut bound = ExitBound {
        end,
        amplitude: if high >= low { high - low } else { 0.0 },
        probability: 0.0,
        axes,
    };
    let mut largest: f64 = 0.0;
    for slice in value.slices.iter().skip(1) {
        for node in &nodes {
            largest = largest.max(bound.probability_at(slice.time, node));
        }
    }
    bound.probability = largest.min(EXIT_PROBABILITY_LIMIT);
    bound.validate()?;
    Ok(Some(bound))
}
/// The truncation mask of `model` on `domain`: empty (no truncated axis)
/// or one flag per axis, never on a posterior axis.
fn truncation_mask(model: &impl InformationModel, domain: &Domain) -> Result<Vec<bool>> {
    let mask = model.truncated_axes()?;
    if !mask.is_empty()
        && (mask.len() != domain.axes.len() || mask[..domain.simplex_prefix].iter().any(|t| *t))
    {
        return Err("invalid truncated axis classification".into());
    }
    Ok(mask)
}
/// Solve max{u_t + sup_a(L^a u + r^a), M u - u}=0 backward
/// on a bounded mesh, with physical-time CFL subdivision and same-time impulse
/// closure in strictly increasing resource rank. No artificial discount.
///
/// If `fixed_times` is `Some`, only those slice times (in decreasing order,
/// all within `[start, end]`) are produced instead of CFL-subdividing.
/// This lets the restricted no-new-risk model share the released model's exact
/// time grid, so `restricted_value` passes the "same mesh" validation.
#[cfg(any(feature = "offline-model-tools", test))]
pub fn solve(
    model: &impl InformationModel,
    domain: &Domain,
    options: &Options,
    fixed_times: Option<&[f64]>,
) -> Result<ValueFunction> {
    let n = domain.size()?;
    if !options.start.is_finite()
        || !options.end.is_finite()
        || options.end <= options.start
        || !options.time_step.is_finite()
        || options.time_step <= 0.0
        || options.maximum_steps == 0
        || options.maximum_actions == 0
        || options.maximum_branches == 0
        || !options.cfl.is_finite()
        || options.cfl <= 0.0
        || options.cfl > 1.0
    {
        return Err("invalid HJB-QVI physical-time/resources contract".into());
    }
    let truncated = truncation_mask(model, domain)?;
    let states: Vec<_> = (0..n).map(|i| domain.point(i)).collect::<Result<_>>()?;
    let ranks: Vec<_> = states
        .iter()
        .map(|s| model.intervention_rank(s))
        .collect::<Result<_>>()?;
    // Time-homogeneous model: every node's generator rows, boundary, batch
    // actions and intervention laws once, with the largest jump rate and
    // shortest batch the CFL step needs (identical to recomputing them at
    // every step).
    let cache = if model.time_homogeneous() {
        let at = options.start;
        let mut cached = Vec::with_capacity(n);
        let (mut maximum, mut minimum_batch) = (0.0_f64, f64::INFINITY);
        for (i, state) in states.iter().enumerate() {
            if !model.viable(at, state, false)? {
                cached.push(CachedNode::default());
                continue;
            }
            if let Some(value) = model.boundary(at, state)? {
                finite(value)?;
                cached.push(CachedNode {
                    boundary: Some(value),
                    ..CachedNode::default()
                });
                continue;
            }
            let flows = model.flows(at, state)?;
            if flows.len() > options.maximum_actions {
                return Err("excessive HJB action domain".into());
            }
            let mut rows = Vec::new();
            let mut ids = std::collections::BTreeSet::new();
            for flow in flows {
                if !ids.insert(flow.id.clone()) {
                    return Err("duplicate HJB action identity".into());
                }
                let row = match row(domain, state, flow, options.maximum_branches, &truncated) {
                    Ok(row) => row,
                    Err(error) if unsupported_operator(&error) => continue,
                    Err(error) => return Err(error),
                };
                maximum = maximum.max(row.rate);
                rows.push(row);
            }
            let scheduled = model.batches(at, state)?;
            if scheduled.len() + rows.len() > options.maximum_actions {
                return Err("excessive joint Bellman action domain".into());
            }
            for batch in &scheduled {
                if batch.id.is_empty()
                    || !ids.insert(batch.id.clone())
                    || !batch.duration.is_finite()
                    || batch.duration <= 0.0
                    || batch.outcomes.len() > options.maximum_branches
                {
                    return Err("invalid scheduled action domain".into());
                }
                minimum_batch = minimum_batch.min(batch.duration);
            }
            let interventions =
                prepare_interventions(model, domain, options, at, state, &ranks, i)?;
            cached.push(CachedNode {
                boundary: None,
                rows,
                batches: scheduled,
                interventions,
            });
        }
        Some((cached, maximum, minimum_batch))
    } else {
        None
    };
    let mut closure_order: Vec<_> = (0..n).collect();
    closure_order.sort_by_key(|&i| ranks[i]);
    let mut output = ValueFunction {
        model_version: model.version()?,
        domain: domain.clone(),
        slices: Vec::new(),
        largest_exit_rate: 0.0,
        error: ErrorBudget::unknown(),
        off_mesh_exclusions: 0,
        multi_event_bound: 0.0,
    };

    let mut times: Vec<f64> = match fixed_times {
        Some(times) => {
            let mut t: Vec<f64> = times.to_vec();
            t.sort_by(|a, b| b.partial_cmp(a).unwrap());
            if t.is_empty() || t[0] > options.end {
                return Err("fixed solve times must not exceed options.end".into());
            }
            if t.last().is_none() || t.last().unwrap() < &options.start {
                return Err("fixed solve times must not precede options.start".into());
            }
            // All fixed times must lie within [start, end].
            if t.iter().any(|&tt| tt < options.start || tt > options.end) {
                return Err("fixed solve times must lie within [start, end]".into());
            }
            t
        }
        None => {
            let mut t = vec![options.end];
            let mut time = options.end;
            let mut required = model.required_times()?;
            required.retain(|t| *t > options.start && *t < options.end);
            required.sort_by(|a, b| b.total_cmp(a));
            while time > options.start {
                if t.len() > options.maximum_steps {
                    return Err("HJB-QVI time capacity exceeded".into());
                }
                // The next required time below `time`, landed on exactly.
                let target = required
                    .iter()
                    .copied()
                    .find(|t| *t < time)
                    .unwrap_or(f64::NEG_INFINITY);
                let earlier = |dt: f64| {
                    if dt >= time - target {
                        target
                    } else {
                        time - dt
                    }
                };
                let mut dt = options
                    .time_step
                    .min(time - options.start)
                    .min(time - target);
                loop {
                    let at = earlier(dt);
                    let mut maximum: f64 = 0.0;
                    let mut minimum_batch = f64::INFINITY;
                    if let Some((_, m, b)) = &cache {
                        maximum = *m;
                        minimum_batch = *b;
                    }
                    for state in states.iter().filter(|_| cache.is_none()) {
                        if !model.viable(at, state, false)? {
                            continue;
                        }
                        if model.boundary(at, state)?.is_some() {
                            continue;
                        }
                        let flows = model.flows(at, state)?;
                        for flow in &flows {
                            let row = row(
                                domain,
                                state,
                                flow.clone(),
                                options.maximum_branches,
                                &truncated,
                            )?;
                            maximum = maximum.max(row.rate);
                        }
                        let scheduled = model.batches(at, state)?;
                        for batch in &scheduled {
                            minimum_batch = minimum_batch.min(batch.duration);
                        }
                    }
                    if minimum_batch < dt {
                        dt = minimum_batch;
                        if dt <= 0.0 || time - dt == time {
                            return Err("scheduled Bellman step underflow".into());
                        }
                        continue;
                    }
                    if maximum * dt <= options.cfl {
                        break;
                    }
                    dt = (dt * 0.5).min(options.cfl / maximum);
                    if dt <= 0.0 || time - dt == time {
                        return Err("HJB-QVI CFL step underflow".into());
                    }
                }
                time = earlier(dt);
                t.push(time);
            }
            t
        }
    };

    // Remove times that are not strictly decreasing or outside the range.
    times.dedup_by(|a, b| (*a - *b).abs() < f64::EPSILON);
    if times.len() < 2 {
        return Err("solve needs at least two time slices".into());
    }
    if times.len() - 1 > options.maximum_steps {
        return Err("HJB-QVI time capacity exceeded".into());
    }

    // Solve backward through each time slice. With fixed_times, each fixed
    // interval is subdivided by CFL internally; only the fixed boundaries are
    // emitted as slices so restricted and released models share one mesh.
    let mut previous_slice: Option<Slice> = None;
    let mut computed_steps = 0usize;
    for k in 0..times.len() - 1 {
        let end_time = times[k];
        let start_time = times[k + 1];
        let dt_fixed = end_time - start_time;
        if dt_fixed <= 0.0 || !dt_fixed.is_finite() {
            continue;
        }
        if output.slices.len() > options.maximum_steps {
            return Err("HJB-QVI time capacity exceeded".into());
        }

        // Terminal slice only at options.end (the first interval's end).
        // Later intervals use the slice computed at the previous interval's
        // end as their "previous" values.
        if k == 0 {
            let terminal_support = states
                .iter()
                .map(|s| model.viable(end_time, s, true))
                .collect::<Result<Vec<_>>>()?;
            let terminal = states
                .iter()
                .zip(&terminal_support)
                .map(|(s, valid)| {
                    if *valid {
                        finite(model.terminal(end_time, s)?)
                    } else {
                        Ok(0.0)
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            output.slices.push(Slice {
                time: end_time,
                value: terminal,
                supported: terminal_support,
                policy: Vec::new(),
            });
            previous_slice = Some(output.slices.last().unwrap().clone());
        }

        // Backward Bellman steps from end_time down to start_time, with CFL
        // sub-steps inside each fixed interval.
        let mut time = end_time;
        while time > start_time {
            let remaining = time - start_time;
            let earlier = |dt: f64| {
                if dt >= remaining {
                    start_time
                } else {
                    time - dt
                }
            };
            let mut dt = options.time_step.min(remaining);
            // CFL subdivision inside this fixed interval.
            loop {
                let at = earlier(dt);
                let mut maximum: f64 = 0.0;
                let mut minimum_batch = f64::INFINITY;
                if let Some((_, m, b)) = &cache {
                    maximum = *m;
                    minimum_batch = *b;
                }
                for state in states.iter().filter(|_| cache.is_none()) {
                    if !model.viable(at, state, false)? {
                        continue;
                    }
                    if model.boundary(at, state)?.is_some() {
                        continue;
                    }
                    let flows = model.flows(at, state)?;
                    for flow in &flows {
                        let row = row(
                            domain,
                            state,
                            flow.clone(),
                            options.maximum_branches,
                            &truncated,
                        )?;
                        maximum = maximum.max(row.rate);
                    }
                    let scheduled = model.batches(at, state)?;
                    for batch in &scheduled {
                        minimum_batch = minimum_batch.min(batch.duration);
                    }
                }
                if minimum_batch < dt {
                    dt = minimum_batch;
                    if dt <= 0.0 || time - dt == time {
                        return Err("scheduled Bellman step underflow".into());
                    }
                    continue;
                }
                if maximum * dt <= options.cfl {
                    break;
                }
                dt = (dt * 0.5).min(options.cfl / maximum);
                if dt <= 0.0 || time - dt == time {
                    return Err("HJB-QVI CFL step underflow".into());
                }
            }
            let at = earlier(dt);
            computed_steps = computed_steps
                .checked_add(1)
                .ok_or("HJB-QVI time capacity exceeded")?;
            if computed_steps > options.maximum_steps {
                return Err("HJB-QVI time capacity exceeded".into());
            }

            let previous_slice_ref = previous_slice.as_ref().ok_or("missing terminal slice")?;
            let previous = &previous_slice_ref.value;
            if previous.len() != n || previous_slice_ref.supported.len() != n {
                return Err("value mesh dimension mismatch".into());
            }
            let mut values = vec![f64::NEG_INFINITY; n];
            let mut supported = vec![false; n];

            let mut owned_rows: Vec<Vec<Row>> = Vec::new();
            let mut boundaries = Vec::with_capacity(n);
            let mut owned_batches: Vec<Vec<BatchAction>> = Vec::new();
            if let Some((cached, _, _)) = &cache {
                boundaries.extend(cached.iter().map(|c| c.boundary));
            }
            let all = &mut owned_rows;
            let batches = &mut owned_batches;
            for state in states.iter().filter(|_| cache.is_none()) {
                if !model.viable(at, state, false)? {
                    boundaries.push(None);
                    all.push(Vec::new());
                    batches.push(Vec::new());
                    continue;
                }
                let boundary = model.boundary(at, state)?;
                if let Some(value) = boundary {
                    finite(value)?;
                    boundaries.push(Some(value));
                    all.push(Vec::new());
                    batches.push(Vec::new());
                    continue;
                }
                boundaries.push(None);
                let flows = model.flows(at, state)?;
                if flows.len() > options.maximum_actions {
                    return Err("excessive HJB action domain".into());
                }
                let mut compiled = Vec::new();
                let mut ids = std::collections::BTreeSet::new();
                for flow in flows {
                    if !ids.insert(flow.id.clone()) {
                        return Err("duplicate HJB action identity".into());
                    }
                    let row = match row(domain, state, flow, options.maximum_branches, &truncated) {
                        Ok(row) => row,
                        Err(error) if unsupported_operator(&error) => continue,
                        Err(error) => return Err(error),
                    };
                    compiled.push(row);
                }
                let scheduled = model.batches(at, state)?;
                if scheduled.len() + compiled.len() > options.maximum_actions {
                    return Err("excessive joint Bellman action domain".into());
                }
                for batch in &scheduled {
                    if batch.id.is_empty()
                        || !ids.insert(batch.id.clone())
                        || !batch.duration.is_finite()
                        || batch.duration <= 0.0
                        || batch.outcomes.len() > options.maximum_branches
                    {
                        return Err("invalid scheduled action domain".into());
                    }
                }
                batches.push(scheduled);
                all.push(compiled);
            }
            let all: Vec<&[Row]> = match &cache {
                Some((cached, _, _)) => cached.iter().map(|c| c.rows.as_slice()).collect(),
                None => owned_rows.iter().map(|r| r.as_slice()).collect(),
            };
            let batches: Vec<&[BatchAction]> = match &cache {
                Some((cached, _, _)) => cached.iter().map(|c| c.batches.as_slice()).collect(),
                None => owned_batches.iter().map(|b| b.as_slice()).collect(),
            };

            // The step's multi-event bound (`ValueFunction::multi_event_bound`):
            // largest total rate, oscillation of the continuation (supported
            // previous values and exit values) and of the reward rates.
            let mut lambda: f64 = 0.0;
            let (mut reward_low, mut reward_high) = (f64::INFINITY, f64::NEG_INFINITY);
            for i in 0..n {
                if boundaries[i].is_some() {
                    continue;
                }
                for row in all[i] {
                    lambda = lambda.max(row.rate);
                    reward_low = reward_low.min(row.reward);
                    reward_high = reward_high.max(row.reward);
                }
            }
            let (mut value_low, mut value_high) = (f64::INFINITY, f64::NEG_INFINITY);
            for i in 0..n {
                if previous_slice_ref.supported[i] {
                    value_low = value_low.min(previous[i]);
                    value_high = value_high.max(previous[i]);
                }
            }
            for i in 0..n {
                if let Some(value) = boundaries[i] {
                    values[i] = value;
                    supported[i] = true;
                    continue;
                }
                for row in all[i] {
                    let prior = &previous_slice_ref.supported;
                    if !prior[i]
                        || row
                            .stencils
                            .iter()
                            .any(|stencil| stencil.iter().any(|(j, _)| !prior[*j]))
                    {
                        continue;
                    }
                    let mut value = (1.0 - dt * row.rate) * previous[i] + dt * row.reward;
                    for ((rate, _), stencil) in row.destinations.iter().zip(&row.stencils) {
                        value += dt
                            * rate
                            * finite(stencil.iter().map(|(j, w)| previous[*j] * w).sum())?;
                    }
                    // Exits through a truncated end carry the model's exit
                    // value at the step's earlier end (the coefficient time).
                    let mut exits_known = true;
                    for (rate, destination) in &row.exits {
                        match model.exit_value(at, destination)? {
                            Some(exit) => {
                                let exit = finite(exit)?;
                                value_low = value_low.min(exit);
                                value_high = value_high.max(exit);
                                value += dt * rate * exit
                            }
                            None => exits_known = false,
                        }
                    }
                    if !exits_known {
                        continue;
                    }
                    finite(value)?;
                    if value > values[i] {
                        values[i] = value;
                        supported[i] = true;
                    }
                }
            }
            if lambda > 0.0 && value_high >= value_low && reward_high >= reward_low {
                let x = 2.0 * lambda * dt;
                let step = (value_high - value_low) * (x.exp_m1() - x) / 2.0
                    + (reward_high - reward_low) * (x.exp_m1() / (2.0 * lambda) - dt) / 2.0;
                output.multi_event_bound = finite(output.multi_event_bound + step.max(0.0))?;
            }
            for i in 0..n {
                for batch in batches[i] {
                    if let Some(value) = output.batch_value(model, at, batch)?
                        && (!supported[i] || value > values[i])
                    {
                        values[i] = value;
                        supported[i] = true;
                    }
                }
            }
            for &i in &closure_order {
                if boundaries[i].is_some() {
                    continue;
                }
                let built;
                let interventions: &[PreparedIntervention] = match &cache {
                    Some((cached, _, _)) => &cached[i].interventions,
                    None => {
                        if !model.viable(at, &states[i], false)? {
                            continue;
                        }
                        built = prepare_interventions(
                            model, domain, options, at, &states[i], &ranks, i,
                        )?;
                        &built
                    }
                };
                for intervention in interventions {
                    let mut value = 0.0;
                    let mut supported_outcomes = true;
                    for outcome in &intervention.outcomes {
                        let PreparedOutcome::OnMesh {
                            probability,
                            reward,
                            stencil,
                        } = outcome
                        else {
                            output.off_mesh_exclusions =
                                output.off_mesh_exclusions.saturating_add(1);
                            supported_outcomes = false;
                            continue;
                        };
                        if stencil.iter().any(|(j, _)| !supported[*j]) {
                            supported_outcomes = false;
                            continue;
                        }
                        let continuation: f64 = stencil.iter().map(|(j, w)| values[*j] * w).sum();
                        value += probability * (reward + finite(continuation)?);
                    }
                    if !supported_outcomes {
                        continue;
                    }
                    finite(value)?;
                    if value > values[i] {
                        values[i] = value;
                        supported[i] = true;
                    }
                }
            }
            for i in 0..n {
                if !supported[i] {
                    values[i] = 0.0;
                } else {
                    finite(values[i])?;
                }
            }
            time = at;
            if (time - start_time).abs() < f64::EPSILON {
                output.slices.push(Slice {
                    time,
                    value: values,
                    supported,
                    policy: Vec::new(),
                });
                previous_slice = Some(output.slices.last().unwrap().clone());
            }
        }
    }

    Ok(output)
}
impl ValueFunction {
    pub fn value(&self, time: f64, state: &State, model_version: &str) -> Result<f64> {
        if model_version != self.model_version || !time.is_finite() {
            return Err("stale HJB-QVI model version".into());
        }
        let first = self.slices.first().ok_or("empty value function")?;
        let last = self.slices.last().ok_or("empty value function")?;
        let clock_tolerance = 8.0 * f64::EPSILON * time.abs().max(first.time.abs()).max(1.0);
        if time > first.time + clock_tolerance || time < last.time - clock_tolerance {
            return Err(TIME_OUTSIDE_SUPPORT.into());
        }
        // Slice times strictly decrease: the slices within the clock
        // tolerance form one run, and the first of them (in slice order) is
        // the first slice not later than `time + tolerance`. The slice before
        // it is also tried so that rounding of `time + tolerance` cannot skip
        // the slice a linear scan would match first.
        let first = self
            .slices
            .partition_point(|s| s.time > time + clock_tolerance);
        if let Some(slice) = (first.saturating_sub(1)..=first)
            .filter_map(|i| self.slices.get(i))
            .find(|s| (time - s.time).abs() <= clock_tolerance)
        {
            if !self_support(&self.domain, state, &slice.supported)? {
                return Err(RISK_OUTSIDE_SUPPORT.into());
            }
            return self.domain.interpolate(state, &slice.value);
        }
        let after = self.slices.partition_point(|s| s.time > time);
        if after >= 1 && after < self.slices.len() {
            let pair = &self.slices[after - 1..=after];
            if pair[0].time > time && time > pair[1].time {
                if !self_support(&self.domain, state, &pair[0].supported)?
                    || !self_support(&self.domain, state, &pair[1].supported)?
                {
                    return Err(CROSSES_UNSUPPORTED.into());
                }
                let w = (time - pair[1].time) / (pair[0].time - pair[1].time);
                return finite(
                    w * self.domain.interpolate(state, &pair[0].value)?
                        + (1.0 - w) * self.domain.interpolate(state, &pair[1].value)?,
                );
            }
        }
        Err("missing time interpolation cell".into())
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
    /// Root of the branch-and-bound over the TEMPLATE action set A_T(S)
    /// (#110 B, #172): with one group G = A_T(S) and a certified
    /// U(G) >= sup_{a in A_T} Q(S, a) (Ū is derived from the templates'
    /// price offsets and lot coefficients, so it bounds only policies whose
    /// commands stay inside them), the out-of-candidate gap within the
    /// template scope is at most max(U(G) − L_best, 0). The full lawful
    /// scope gap stays unknown; this never claims the chosen action is
    /// optimal.
    pub(crate) fn bound_template_scope(&mut self, template_upper: f64) -> Result<()> {
        if !template_upper.is_finite() {
            return Err("nonfinite template-scope upper bound".into());
        }
        let Some(lower) = self.chosen_executable_lower else {
            return Ok(());
        };
        self.template_scope_upper = cell_enclosure::Interval::point(template_upper)
            .sub(cell_enclosure::Interval::point(lower))
            .ok()
            .map(|gap| gap.upper.max(0.0))
            .filter(|gap| gap.is_finite());
        Ok(())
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

/// One candidate's value under the shared Bellman stencil and information state.
/// Values are computed with the same model, configuration and physical time so
/// that pairing cancels common numerical error.
#[derive(Debug, Clone)]
pub struct ActionValue {
    pub id: String,
    pub value: f64,
    pub supported: bool,
}
impl ValueFunction {
    fn batch_value(
        &self,
        model: &impl InformationModel,
        time: f64,
        batch: &BatchAction,
    ) -> Result<Option<f64>> {
        if !batch.duration.is_finite() || batch.duration <= 0.0 || batch.outcomes.is_empty() {
            return Err("invalid scheduled joint transition".into());
        }
        let end = self.slices.first().ok_or("empty continuation value")?.time;
        let future = time + batch.duration;
        if future <= time {
            return Err("scheduled physical clock underflow".into());
        }
        if future > end + 1e-12 * end.abs().max(1.0) {
            return Ok(None);
        }
        let future = future.min(end);
        let mut mass = 0.0;
        let mut value = 0.0;
        let version = &self.model_version;
        let mut supported = true;
        for (probability, destination, reward) in &batch.outcomes {
            if !probability.is_finite() || *probability <= 0.0 || !reward.is_finite() {
                return Err("invalid scheduled transition probability or wealth".into());
            }
            mass += probability;
            if self
                .domain
                .exits(destination, &truncation_mask(model, &self.domain)?)?
            {
                match model.exit_value(future, destination)? {
                    Some(exit) => value += probability * (reward + finite(exit)?),
                    None => supported = false,
                }
                continue;
            }
            if !model.viable(future, destination, future == end)? {
                supported = false;
                continue;
            }
            match self.value(future, destination, version) {
                Ok(next) => value += probability * (reward + next),
                Err(e) if outside_value_support(&e) => supported = false,
                Err(e) => return Err(e),
            }
        }
        if !mass.is_finite() || (mass - 1.0).abs() > 1e-12 {
            return Err("scheduled joint law is not normalized".into());
        }
        if supported {
            Ok(Some(finite(value)?))
        } else {
            Ok(None)
        }
    }
    /// Value of holding each continuous flow at `state` from `time` until
    /// `until` or its first generator event, then acting optimally: the
    /// candidate value of `Choice::Wait(id)` with review time `until`.
    /// `None` where some value it needs is outside the released support.
    ///
    /// Derivation (audit T06 defect 1, qvi.rs:841). Under the flow's
    /// Markov-chain generator at the frozen center s (total exit rate Λ,
    /// reward rate r including Σλ_j·w_j, destinations y_j with rates λ_j,
    /// Σλ_j = Λ) the hold value H solves the linear ODE
    ///   −H'(τ) = r + Σ_j λ_j (V(τ, y_j) − H(τ)),  H(until) = V(until, s),
    /// i.e. H(τ) = e^{−Λh}H(τ+h) + ∫_0^h e^{−Λu}(r + g(τ+u)) du with
    /// g = Σ_j λ_j V(·, y_j). The released V̂ is linear in time between
    /// slices, so on a substep [τ_k, τ_{k+1}] containing no slice time
    /// g(τ_k + u) = g_k + (g_{k+1} − g_k)·u/h exactly and, with x = Λh,
    ///   H_k = e^{−x}H_{k+1} + h·E(x)·(r + g_k) + h·P(x)·(g_{k+1} − g_k),
    ///   E(x) = (1 − e^{−x})/x,  P(x) = (1 − e^{−x}(1 + x))/x²,
    /// is the exact solution for V̂ (no truncation error, for any x).
    /// Substeps are the slice times inside (time, until); coefficients are
    /// evaluated at each substep's earlier end, the convention of the
    /// offline step. The update is monotone and stable for every step: the
    /// weights e^{−x}, Λh·(E − P) on g_k and Λh·P on g_{k+1} are
    /// nonnegative (E ≥ P since ∫_0^h e^{−Λu}(1 − u/h) du ≥ 0) and sum to
    /// e^{−x} + 1 − e^{−x} = 1. Hence |H[V̂] − H[V]| ≤ sup|V̂ − V|: the
    /// candidate inherits the value budget, plus the coefficient-freezing
    /// error measured by `online_step_change` (zero when the generator
    /// does not depend on time). The former single explicit Euler step
    /// (1 − Λ·dt)·V + dt·(r + Σλ_jV_j) with Λ·dt up to 0.9 had local error
    /// ½(Λ·dt)²·osc V outside the budget.
    ///
    /// `split` halves every substep (used only to measure that error).
    fn hold_values(
        &self,
        model: &impl InformationModel,
        version: &str,
        time: f64,
        state: &State,
        until: f64,
        split: bool,
    ) -> Result<Vec<(String, Option<f64>)>> {
        if until.partial_cmp(&time) != Some(std::cmp::Ordering::Greater) {
            return Err("online QVI step underflow".into());
        }
        let tolerance = 8.0 * f64::EPSILON * time.abs().max(until.abs()).max(1.0);
        let mut grid = vec![time];
        for slice in self.slices.iter().rev() {
            if slice.time > time + tolerance && slice.time < until - tolerance {
                grid.push(slice.time);
            }
        }
        grid.push(until);
        if split {
            let mut halved = Vec::with_capacity(2 * grid.len());
            for w in grid.windows(2) {
                halved.push(w[0]);
                let mid = w[0] + (w[1] - w[0]) / 2.0;
                if mid > w[0] && mid < w[1] {
                    halved.push(mid);
                }
            }
            halved.push(until);
            grid = halved;
        }
        let supported = |value: Result<f64>| -> Result<Option<f64>> {
            match value {
                Ok(v) => Ok(Some(v)),
                Err(error) if outside_value_support(&error) => Ok(None),
                Err(error) => Err(error),
            }
        };
        // Generator rows of every flow at each substep's earlier end.
        let mut rows: Vec<std::collections::BTreeMap<String, Row>> = Vec::new();
        // Candidate order is the model's flow order at `time` (it breaks
        // ties between non-baseline candidates).
        let mut order = Vec::new();
        let truncated = truncation_mask(model, &self.domain)?;
        for &at in &grid[..grid.len() - 1] {
            let mut map = std::collections::BTreeMap::new();
            for flow in model.flows(at, state)? {
                match row(
                    &self.domain,
                    state,
                    flow,
                    self.domain.maximum_nodes,
                    &truncated,
                ) {
                    Ok(r) => {
                        if rows.is_empty() {
                            order.push(r.id.clone());
                        }
                        map.insert(r.id.clone(), r);
                    }
                    Err(error) if unsupported_operator(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            rows.push(map);
        }
        let center = supported(self.value(until, state, version))?;
        let mut result = Vec::new();
        for id in &order {
            let mut hold = center;
            for k in (0..grid.len() - 1).rev() {
                let Some(h_next) = hold else { break };
                let Some(r) = rows[k].get(id) else {
                    hold = None;
                    break;
                };
                let (start, finish) = (grid[k], grid[k + 1]);
                let h = finish - start;
                let mut g = [0.0, 0.0];
                let mut inside = true;
                for (intensity, destination) in &r.destinations {
                    for (slot, at) in [start, finish].into_iter().enumerate() {
                        match supported(self.value(at, destination, version))? {
                            Some(v) => g[slot] += intensity * v,
                            None => inside = false,
                        }
                    }
                    if !inside {
                        break;
                    }
                }
                // Exits: the model's exit value at both ends of the substep
                // (linear in between, as the released value is).
                for (intensity, destination) in &r.exits {
                    for (slot, at) in [start, finish].into_iter().enumerate() {
                        match model.exit_value(at, destination)? {
                            Some(v) => g[slot] += intensity * finite(v)?,
                            None => inside = false,
                        }
                    }
                }
                if !inside {
                    hold = None;
                    break;
                }
                let x = r.rate * h;
                let (decay, e, p) = exponential_weights(x);
                hold = Some(finite(
                    decay * h_next + h * e * (r.reward + g[0]) + h * p * (g[1] - g[0]),
                )?);
            }
            result.push((id.clone(), hold));
        }
        Ok(result)
    }
    /// Largest change of the online hold values when every substep of
    /// `hold_values` is split at its midpoint, over every mesh node and up
    /// to 64 slice times (evenly spaced, the earliest included), each held
    /// for `review` seconds (or to the end). For V̂ linear in time the
    /// update is exact, so the change measures only rounding and the
    /// freezing of time-dependent generator coefficients over a substep
    /// (zero, up to rounding, for a time-independent generator). `None`
    /// when nothing was compared.
    pub fn online_step_change(
        &self,
        model: &impl InformationModel,
        review: f64,
    ) -> Result<Option<(f64, usize)>> {
        if !review.is_finite() || review <= 0.0 {
            return Err("invalid online review bound".into());
        }
        let version = model.version()?;
        if version != self.model_version {
            return Err("stale HJB-QVI model version".into());
        }
        let end = self.slices.first().ok_or("empty QVI value")?.time;
        let times: Vec<f64> = self.slices[1..].iter().map(|s| s.time).collect();
        let samples = 64.min(times.len());
        let mut largest: f64 = 0.0;
        let mut compared = 0;
        let nodes = self.domain.nodes()?;
        for j in 0..samples {
            // Evenly spaced indices, the last (earliest) slice included.
            let index = if samples == 1 {
                times.len() - 1
            } else {
                j * (times.len() - 1) / (samples - 1)
            };
            let time = times[index];
            let until = (time + review).min(end);
            if until <= time {
                continue;
            }
            for state in &nodes {
                if !model.viable(time, state, false)? || model.boundary(time, state)?.is_some() {
                    continue;
                }
                match self.value(time, state, &version) {
                    Ok(_) => {}
                    Err(error) if outside_value_support(&error) => continue,
                    Err(error) => return Err(error),
                }
                let coarse = self.hold_values(model, &version, time, state, until, false)?;
                let fine = self.hold_values(model, &version, time, state, until, true)?;
                for ((_, a), (_, b)) in coarse.iter().zip(&fine) {
                    if let (Some(a), Some(b)) = (a, b) {
                        largest = largest.max(finite((a - b).abs())?);
                        compared += 1;
                    }
                }
            }
        }
        Ok((compared > 0).then_some((largest, compared)))
    }
    /// (choice, value, next review, supported) of every candidate at
    /// `(time, state)` valued with this value function as the
    /// continuation: each flow held for `dt` (exact hold integral), each
    /// scheduled batch, each same-time intervention.
    #[allow(clippy::too_many_arguments)]
    fn candidates(
        &self,
        model: &impl InformationModel,
        version: &str,
        time: f64,
        state: &State,
        dt: f64,
        maximum_step: f64,
        batches: &[BatchAction],
    ) -> Result<Vec<(Choice, f64, f64, bool)>> {
        // (choice, value, next review, supported) of every candidate.
        let mut candidates: Vec<(Choice, f64, f64, bool)> = Vec::new();
        for (id, value) in self.hold_values(model, version, time, state, time + dt, false)? {
            candidates.push((
                Choice::Wait(id),
                value.unwrap_or(f64::NAN),
                time + dt,
                value.is_some(),
            ));
        }
        for batch in batches {
            if batch.duration > maximum_step {
                return Err(
                    "scheduled batch longer than the review bound: online and offline action sets differ"
                        .into(),
                );
            }
            if let Some(candidate) = self.batch_value(model, time, batch)? {
                candidates.push((
                    Choice::Wait(batch.id.clone()),
                    candidate,
                    time + batch.duration,
                    true,
                ));
            }
        }
        let rank = model.intervention_rank(state)?;
        for action in model.interventions(time, state)? {
            let mut candidate = 0.0;
            let mut mass = 0.0;
            let mut supported = true;
            for (probability, destination, reward) in action.outcomes {
                if !probability.is_finite()
                    || probability <= 0.0
                    || !reward.is_finite()
                    || model.intervention_rank(&destination)? >= rank
                {
                    return Err("invalid online intervention law/rank".into());
                }
                mass += probability;
                let stencil = match self.domain.weights(&destination) {
                    Ok(stencil) => stencil,
                    Err(error) if error == OUTSIDE_SUPPORT => {
                        supported = false;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                for (node, _) in stencil {
                    if model.intervention_rank(&self.domain.point(node)?)? >= rank {
                        return Err("interpolated intervention creates resource cycle".into());
                    }
                }
                match self.value(time, &destination, version) {
                    Ok(next) => candidate += probability * (reward + next),
                    Err(error) if outside_value_support(&error) => supported = false,
                    Err(error) => return Err(error),
                }
            }
            if (mass - 1.0).abs() > 1e-12 {
                return Err("online intervention probability defect".into());
            }
            if supported {
                finite(candidate)?;
            }
            candidates.push((
                Choice::Intervene(action.id),
                candidate,
                time + dt,
                supported,
            ));
        }

        Ok(candidates)
    }
    /// Recompute the maximization at the actual continuous state, instead of
    /// rounding to a neighboring mesh policy. Waiting is valued by the exact
    /// hold integral of `hold_values` over the review step.
    ///
    /// Decision gate (design 7.5, T06 defect 2): a candidate that adds risk
    /// (`gate.increases_risk`) is admissible only when
    /// `Q̂(a) − Ŵ(t, s) − (B_V + B_W) > 0`, Ŵ the released no-new-risk
    /// value (see the derivation at the gate below); with an unknown bound,
    /// no or an unsupported restricted value, or a nonpositive lower bound
    /// it is not. Among admissible candidates the highest value wins and
    /// the baseline wins every tie. Every candidate is ranked with the
    /// gated value Û as continuation (`value` is Q̂_U of the choice), so the
    /// ranking never counts on an action the gate refuses later; without Û
    /// no new risk is admitted and Ŵ is the continuation (`value` is then
    /// Q̂_Ŵ of the choice). `advantage` is Q̂_V − Ŵ. The candidate set is the one the
    /// offline solve used: a scheduled batch longer than `maximum_step` is an
    /// error here (the build refuses such a release), not silently dropped.
    pub fn decide(
        &self,
        model: &impl InformationModel,
        time: f64,
        state: &State,
        maximum_step: f64,
        gate: &Gate<'_>,
    ) -> Result<Decision> {
        let version = model.version()?;
        if version != self.model_version || !maximum_step.is_finite() || maximum_step <= 0.0 {
            return Err("invalid online QVI contract".into());
        }
        if gate
            .value_bound
            .into_iter()
            .chain(gate.restricted.map(|(_, b)| b))
            .any(|e| !e.is_finite() || e < 0.0)
        {
            return Err("invalid paired advantage error bound".into());
        }
        if let Some((restricted, _)) = gate.restricted
            && (restricted.model_version != self.model_version
                || restricted.domain.axes != self.domain.axes
                || restricted.domain.modes != self.domain.modes
                || restricted.domain.simplex_prefix != self.domain.simplex_prefix)
        {
            return Err("restricted value of another model or mesh".into());
        }
        let end = self.slices.first().ok_or("empty QVI value")?.time;
        self.value(time, state, &version)?;
        if time >= end {
            return Err("terminal state requires resolved session closure".into());
        }
        if let Some(value) = model.boundary(time, state)? {
            return Ok(Decision {
                time,
                state: state.clone(),
                choice: Choice::Boundary,
                value,
                continuation_value: value,
                next_review: end,
                advantage: None,
                epsilon_a: None,
                error_report: DecisionErrorReport::from_bounds(
                    DecisionContinuation::Boundary,
                    vec![],
                    None,
                    None,
                    vec!["boundary value supplies no full lawful-action coverage proof".into()],
                )?,
                residual: None,
                unidentified: false,
            });
        }
        let batches = model.batches(time, state)?;
        // The review step no longer depends on the generator rates (nor on
        // the distance of an off-mesh state to its next node, audit
        // qvi.rs:335): the hold value below is exact for any step.
        let dt = maximum_step.min(end - time);
        if dt <= 0.0 || time + dt == time {
            return Err("online QVI step underflow".into());
        }

        let candidates =
            self.candidates(model, &version, time, state, dt, maximum_step, &batches)?;
        let id = |c: &Choice| match c {
            Choice::Wait(id) | Choice::Intervene(id) => Some(id.clone()),
            _ => None,
        };
        // Gate (T06 defect 2): a risk-increasing candidate a is compared
        // with the no-new-risk value Ŵ(t, s), the solution of the same
        // problem restricted to actions that add no risk (keep, cancel,
        // reduce), not with holding the baseline for one review step. Q̂(a)
        // is "take a now, then act optimally"; Ŵ is the best that can be
        // had without ever adding risk. With |Q̂(a) − Q(a)| ≤ B_V (the value
        // budget, the online step included) and |Ŵ − W| ≤ B_W (the
        // restricted solve's own budget),
        //   Q̂(a) − Ŵ − (B_V + B_W) > 0  ⇒  Q(a) > W,
        // i.e. adding risk then is proven better than never adding it. This
        // advantage does not shrink with the review step (against "hold the
        // baseline one step, then optimal" it is O(step) and never passed
        // the bound). Unknown bounds or an unsupported Ŵ admit no new risk.
        let restricted = match gate.restricted {
            Some((w, bound)) => match w.value(time, state, &version) {
                Ok(v) => Some((w, finite(v)?, bound)),
                Err(error) if outside_value_support(&error) => None,
                Err(error) => return Err(error),
            },
            None => None,
        };
        let epsilon = gate
            .value_bound
            .zip(restricted)
            .and_then(|(v, (wfn, _, w))| {
                // The paired advantage is certified only where both value
                // functions' state-truncation budgets cover this state. A known
                // scalar total alone does not extend a certificate beyond its
                // declared exit-probability domain.
                let certified_v = self.error.total()?;
                let certified_w = wfn.error.total()?;
                if v < certified_v
                    || w < certified_w
                    || !self.error.covers(time, state)
                    || !wfn.error.covers(time, state)
                {
                    return None;
                }
                let paired = v + w;
                paired.is_finite().then_some(paired)
            });
        // Highest supported candidate (the baseline wins ties); a
        // risk-increasing one only when `admit(name, value)` passes it.
        // Returns the index, its value and whether it adds risk.
        let select = |candidates: &[(Choice, f64, f64, bool)],
                      admit: &dyn Fn(&str, f64) -> bool|
         -> Result<Option<(usize, f64, bool)>> {
            let mut best: Option<(usize, f64, bool)> = None;
            for (i, (c, value, _, supported)) in candidates.iter().enumerate() {
                if !*supported || !value.is_finite() {
                    continue;
                }
                let name = id(c).ok_or("candidate without an action identity")?;
                let is_baseline = name == gate.baseline;
                let risky = !is_baseline && (gate.increases_risk)(&name)?;
                if risky && !admit(&name, *value) {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some((j, v, _)) => {
                        *value > v
                            || (*value == v && is_baseline && id(&candidates[j].0) != Some(name))
                    }
                };
                if better {
                    best = Some((i, *value, risky));
                }
            }
            Ok(best)
        };
        // The admitted risk-increasing candidates: Q̂_V(a) − Ŵ − ε > 0.
        let mut admitted = std::collections::BTreeSet::new();
        if let (Some((_, w, _)), Some(e)) = (restricted, epsilon) {
            for (c, value, _, ok) in &candidates {
                let name = id(c).ok_or("candidate without an action identity")?;
                if *ok
                    && value.is_finite()
                    && name != gate.baseline
                    && (gate.increases_risk)(&name)?
                    && value - w - e - gate.far_penalty > 0.0
                {
                    admitted.insert(name);
                }
            }
        }
        // Ranking continuation (second review of T06 defect 2). The gate
        // decides which risk-increasing candidates may be taken; the
        // continuation every candidate is ranked with must be that of the
        // policy the gate lets the system follow, or the ranking counts on
        // actions the gate refuses later. V̂ assumes every action is
        // available: in a state without a risk candidate, V̂ ranks waiting
        // for a post above the no-new-risk exit although the gate refuses
        // that post in the next state, and a cycle between the two states
        // loses r − c/ρ per turn (review problem e). The released gated
        // value Û (the problem with only no-new-risk actions and the gate's
        // admissions A(t, s), see `Gated`) is that continuation: every
        // candidate b is valued Q̂_U(b), hold integrals, batches and
        // interventions continued with Û (the same operators), and the
        // highest admissible one wins. U ≥ W, since never adding risk is
        // feasible in U. Without Û (absent, or solved with another bound)
        // no new risk is admitted and the candidates are ranked with Ŵ (the
        // restricted problem's own policy); without a supported Ŵ either,
        // with V̂ and no new risk (no other information).
        let mut choice_set = candidates.clone();
        let mut best = None;
        let mut table: &ValueFunction = self;
        if let (Some(u), Some((w, _, _)), Some(e)) = (gate.gated, restricted, epsilon) {
            if u.model_version != self.model_version
                || u.domain.axes != self.domain.axes
                || u.domain.modes != self.domain.modes
                || u.domain.simplex_prefix != self.domain.simplex_prefix
            {
                return Err("gated value of another model or mesh".into());
            }
            // U is the continuation used to rank the admitted policy. Its
            // own bound must be known and cover this state; otherwise a
            // nominally known V-W advantage is insufficient to trust the
            // policy ranking. Fall back to W below, which admits no risk.
            if u.error.total().is_some() && u.error.covers(time, state) {
                // Online half of the erosion (third review, see `Gated`;
                // A1–D2 review, A4): a is admitted at x iff every stencil
                // node u of x admits it at every admission layer τ of t,
                // m(τ, u, a) > B (plus the far-horizon charge before the
                // window). No test at x itself: a pointwise test at x can
                // refuse inside a cell whose nodes and centre all admit
                // (m(x) = ε − M[x(x − h/2)(x − h)]² passes at 0, h/2, h and
                // fails between), and Û, interpolating node values that all
                // count on a, would then count on a refused action. With the
                // admission a function of the stencil alone, every action Û
                // counts on at x passes online (lemma at `Gated`) with no
                // claim about inf over the cell of m: the admitted policy
                // class is cell-constant by definition, and U ≥ W holds by
                // inclusion (never adding risk stays feasible).
                admitted.clear();
                for (c, value, _, ok) in &candidates {
                    let name = id(c).ok_or("candidate without an action identity")?;
                    if *ok
                        && value.is_finite()
                        && name != gate.baseline
                        && (gate.increases_risk)(&name)?
                    {
                        admitted.insert(name);
                    }
                }
                let layers = admission_layers(self, time, false);
                let nodes: Vec<State> = self
                    .domain
                    .weights(state)?
                    .into_iter()
                    .map(|(node, _)| self.domain.point(node))
                    .collect::<Result<_>>()?;
                if layers.is_empty() {
                    admitted.clear();
                }
                'layers: for &layer in &layers {
                    for node in &nodes {
                        if admitted.is_empty() {
                            break 'layers;
                        }
                        let margins = gate_margins(
                            self,
                            w,
                            model,
                            &version,
                            layer,
                            node,
                            maximum_step,
                            gate.baseline,
                            gate.increases_risk,
                        )?;
                        admitted.retain(|name| {
                            margins
                                .get(name)
                                .is_some_and(|m| *m - e - gate.far_penalty > 0.0)
                        });
                    }
                }
                let ranked =
                    u.candidates(model, &version, time, state, dt, maximum_step, &batches)?;
                if let Some(found) = select(&ranked, &|name, _| admitted.contains(name))? {
                    choice_set = ranked;
                    best = Some(found);
                    table = u;
                }
            }
        }
        if best.is_none()
            && let Some((w, _, _)) = restricted
        {
            let ranked = w.candidates(model, &version, time, state, dt, maximum_step, &batches)?;
            if let Some(found) = select(&ranked, &|_, _| false)? {
                choice_set = ranked;
                best = Some(found);
                table = w;
            }
        }
        if best.is_none() {
            choice_set = candidates.clone();
            best = select(&choice_set, &|_, _| false)?;
        }
        // Greedy residual at the actual random review times. For a ranking
        // table T, exact one-step Q_T, integrable rewards and a justified
        // stopping value, telescoping gives T(t0,x0)-J =
        // E sum_k [T(tk,xk)-Q_T(tk,xk,ak)] plus terminal/exit mismatch.
        // The observed rho = T-Qhat_T is only an algebraic diagnostic:
        // sup E sum_k |Qhat_T-Q_T| and any stopping shortfall are separate
        // proof obligations. A fixed T/dt count cannot bound event-triggered
        // reviews, and a persistent ledger of rho+ alone proves no global
        // performance bound. Unproven error sources leave epsilon unknown
        // and block new risk; protection remains independently feasible.
        // Identification before the window (review of #130): the chosen
        // candidate must lead every other candidate the same selection
        // could have taken by more than the ranking margin of its table.
        let margin = if std::ptr::eq(table, self) {
            gate.ranking_margin[0]
        } else if gate.restricted.is_some_and(|(w, _)| std::ptr::eq(table, w)) {
            gate.ranking_margin[1]
        } else {
            gate.ranking_margin[2]
        };
        let mut unidentified = false;
        if let Some((chosen, found, _)) = best
            && margin != 0.0
        {
            let gated_table = gate.gated.is_some_and(|u| std::ptr::eq(table, u));
            for (i, (c, value, _, supported)) in choice_set.iter().enumerate() {
                if i == chosen || !*supported || !value.is_finite() {
                    continue;
                }
                let name = id(c).ok_or("candidate without an action identity")?;
                let risky = name != gate.baseline && (gate.increases_risk)(&name)?;
                if risky && !(gated_table && admitted.contains(&name)) {
                    continue;
                }
                if !(found - value > margin) {
                    unidentified = true;
                    break;
                }
            }
        }
        let mut residual = None;
        let mut exit: Option<(Choice, f64, f64)> = None;
        let safe_exit = |exit: &mut Option<(Choice, f64, f64)>| -> Result<()> {
            for action in model.interventions(time, state)? {
                if action.id != gate.baseline && (gate.increases_risk)(&action.id)? {
                    continue;
                }
                let mut worth = 0.0;
                let mut closed = true;
                for (probability, destination, reward) in &action.outcomes {
                    if *probability == 0.0 {
                        continue;
                    }
                    match model.stopping_value(time, destination)? {
                        Some(close) if close.is_finite() => worth += probability * (reward + close),
                        _ => closed = false,
                    }
                }
                if closed && exit.as_ref().is_none_or(|(_, v, _)| worth > *v) {
                    *exit = Some((Choice::Intervene(action.id), worth, time + dt));
                }
            }
            Ok(())
        };
        if unidentified {
            safe_exit(&mut exit)?;
            if exit.is_none() && best.is_some_and(|(_, _, risky)| risky) {
                best = select(&choice_set, &|_, _| false)?;
            }
        }
        if let (Some((_, found, _)), Some(_), false) = (best, epsilon, unidentified) {
            let start = self.slices.last().ok_or("empty QVI value")?.time;
            let at = match table.value(time, state, &version) {
                Ok(v) => Some(finite(v)?),
                Err(error) if outside_value_support(&error) => None,
                Err(error) => return Err(error),
            };
            if let Some(at) = at
                && end > start
            {
                let rho = at - found;
                residual = Some(rho);
                let certified = gate
                    .residual_remaining
                    .is_some_and(|remaining| remaining.is_finite() && rho <= remaining);
                if !certified {
                    safe_exit(&mut exit)?;
                    if exit.is_none() && best.is_some_and(|(_, _, risky)| risky) {
                        best = select(&choice_set, &|_, _| false)?;
                    }
                }
            }
        }
        let continuation_value = choice_set
            .iter()
            .filter(|(c, value, _, ok)| matches!(c, Choice::Wait(_)) && *ok && value.is_finite())
            .map(|(_, value, _, _)| *value)
            .fold(f64::NEG_INFINITY, f64::max);
        let (index, value, _) = best.ok_or("no admissible online action")?;
        finite(value)?;
        let gated_table = gate.gated.is_some_and(|u| std::ptr::eq(table, u));
        let report_candidates = choice_set
            .iter()
            .enumerate()
            .map(|(i, (choice, estimate, review, supported))| {
                let name = id(choice).ok_or("candidate without an action identity")?;
                let risky = name != gate.baseline && (gate.increases_risk)(&name)?;
                Ok(DecisionCandidateBound {
                    key: serde_json::to_string(&(choice, review, i)).map_err(|e| e.to_string())?,
                    estimate: (*supported && estimate.is_finite()).then_some(*estimate),
                    // A table-wide value error does not establish a bound on
                    // each online action or its executable stopping policy.
                    upper: None,
                    selectable: *supported
                        && estimate.is_finite()
                        && (!risky || gated_table && admitted.contains(&name)),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let chosen_candidate = exit.is_none().then(|| report_candidates[index].key.clone());
        let error_report = DecisionErrorReport::from_bounds(
            if std::ptr::eq(table, self) {
                DecisionContinuation::DenseUnconstrained
            } else if gated_table {
                DecisionContinuation::DenseGated
            } else {
                DecisionContinuation::DenseRestricted
            },
            report_candidates,
            chosen_candidate,
            None,
            vec![
                "supplied model flows, batches and interventions only; full price/quantity/layer action coverage is unverified".into(),
                "flows use the numerical review step; omitted review times have no Q upper bound".into(),
                "unsupported batches may be absent; unsupported or admission-excluded listed candidates remain explicit and have no inferred upper bound".into(),
                "dense value budgets and stopping values do not supply same-semantics per-action/executable-policy bounds".into(),
            ],
        )?;
        let (choice, value, next_review) = match exit {
            Some(exit) => exit,
            None => {
                let (choice, _, next_review, _) = choice_set.swap_remove(index);
                (choice, value, next_review)
            }
        };
        finite(value)?;
        let chosen_is_baseline = id(&choice).as_deref() == Some(gate.baseline);
        // The advantage the gate measured: Q̂_V(choice) − Ŵ (the reported
        // `value` is that of the ranking continuation).
        let advantage = match restricted {
            Some((_, w, _)) if !chosen_is_baseline => candidates
                .iter()
                .find(|(c, q, _, ok)| *c == choice && *ok && q.is_finite())
                .map(|(_, q, _, _)| q - w),
            _ => None,
        };
        let continuation_value = if continuation_value.is_finite() {
            continuation_value
        } else {
            value
        };
        Ok(Decision {
            time,
            state: state.clone(),
            choice,
            value,
            continuation_value,
            next_review,
            advantage,
            epsilon_a: epsilon,
            error_report,
            residual,
            unidentified,
        })
    }
}
/// What the online decision compares every risk-increasing candidate with.
pub struct Gate<'a> {
    /// Released baseline action (normally the flow that keeps resting
    /// orders untouched). It wins every tie and never needs a lower bound.
    pub baseline: &'a str,
    /// Bound on |Q̂(a) − Q(a)| of every candidate value, in money (the
    /// release budget total, online step included); None = unknown, which
    /// admits no risk-increasing candidate.
    pub value_bound: Option<f64>,
    /// The released no-new-risk value Ŵ (the same problem solved with only
    /// actions that add no risk) and its own error bound; None = absent or
    /// unknown, which admits no risk-increasing candidate.
    pub restricted: Option<(&'a ValueFunction, f64)>,
    /// The released gated value Û (see [`Gated`]), solved with the bound
    /// `value_bound + restricted.1` this gate uses: the continuation every
    /// candidate is ranked with. None admits no risk-increasing candidate
    /// (the candidates are then ranked with Ŵ).
    pub gated: Option<&'a ValueFunction>,
    /// Whether the plan of the named action adds risk (posts or amends).
    pub increases_risk: &'a dyn Fn(&str) -> Result<bool>,
    /// Penalty (≥ 0, money) on every gate margin: infinite before the
    /// released value window (no new risk there, `FarHorizon`), 0 inside.
    pub far_penalty: f64,
    /// Before the window: the most the ranking of two candidates read from
    /// V̂, Ŵ, Û (in that order) can change over the remaining time
    /// (`FarHorizon::ranking_rate` times it; infinite when a bound is
    /// unknown, 0 inside the window). A chosen candidate whose lead over
    /// every other admissible one is not above it is not identified: the
    /// decision then takes the safe exit (`Decision::unidentified`).
    pub ranking_margin: [f64; 3],
    /// What is left of the session's residual budget D = B_V + B_W after
    /// the residuals of every earlier review under the same authorization
    /// (the kernel's `ResidualLedger`, persisted and never reset by a
    /// restart or a model switch). A review is certified only if its
    /// residual fits in it. None: no ledger, nothing is certified.
    pub residual_remaining: Option<f64>,
}
/// `model` with only the actions `admits` accepts (by information state
/// and action id): the restricted problem whose value is the gate's
/// no-new-risk baseline. Same version, terminal, boundary and resources.
pub struct Restricted<'a, M> {
    pub model: &'a M,
    pub admits: &'a dyn Fn(&State, &str) -> Result<bool>,
}
impl<M: InformationModel> InformationModel for Restricted<'_, M> {
    fn version(&self) -> Result<String> {
        self.model.version()
    }
    fn drops_off_mesh_interventions(&self, _state: &State, _action: &str) -> Result<bool> {
        Ok(false)
    }
    /// The restriction `admits(state, action)` has no time argument, so the
    /// restricted model is time-homogeneous exactly when the model is (and
    /// the solver may build its generator rows once).
    fn time_homogeneous(&self) -> bool {
        self.model.time_homogeneous()
    }
    fn viable(&self, time: f64, state: &State, terminal: bool) -> Result<bool> {
        self.model.viable(time, state, terminal)
    }
    fn terminal(&self, time: f64, state: &State) -> Result<f64> {
        self.model.terminal(time, state)
    }
    fn stopping_value(&self, time: f64, state: &State) -> Result<Option<f64>> {
        self.model.stopping_value(time, state)
    }
    fn boundary(&self, time: f64, state: &State) -> Result<Option<f64>> {
        self.model.boundary(time, state)
    }
    fn flows(&self, time: f64, state: &State) -> Result<Vec<Flow>> {
        let mut kept = Vec::new();
        for flow in self.model.flows(time, state)? {
            if (self.admits)(state, &flow.id)? {
                kept.push(flow);
            }
        }
        Ok(kept)
    }
    fn batches(&self, time: f64, state: &State) -> Result<Vec<BatchAction>> {
        let mut kept = Vec::new();
        for batch in self.model.batches(time, state)? {
            if (self.admits)(state, &batch.id)? {
                kept.push(batch);
            }
        }
        Ok(kept)
    }
    fn interventions(&self, time: f64, state: &State) -> Result<Vec<Intervention>> {
        let mut kept = Vec::new();
        for intervention in self.model.interventions(time, state)? {
            if (self.admits)(state, &intervention.id)? {
                kept.push(intervention);
            }
        }
        Ok(kept)
    }
    fn intervention_rank(&self, state: &State) -> Result<u64> {
        self.model.intervention_rank(state)
    }
    fn required_times(&self) -> Result<Vec<f64>> {
        self.model.required_times()
    }
    fn truncated_axes(&self) -> Result<Vec<bool>> {
        self.model.truncated_axes()
    }
    fn exit_value(&self, time: f64, state: &State) -> Result<Option<f64>> {
        self.model.exit_value(time, state)
    }
}

/// Slice times of `value` around `time` (see [`Gated`]). With `adjacent`
/// (the offline layers T(t)): for a slice time t_k, t_{k−1}, t_k and
/// t_{k+1}. Without (the online time stencil S(t), the slices `value(t, ·)`
/// interpolates): t_k alone. Strictly between t_k and t_{k−1}, those two
/// in both cases. The terminal slice is left out (no action is taken at the
/// end, so no value counts on one there). Empty outside the value's time
/// support.
fn admission_layers(value: &ValueFunction, time: f64, adjacent: bool) -> Vec<f64> {
    let slices = &value.slices;
    let Some(first) = slices.first() else {
        return Vec::new();
    };
    let tolerance = 8.0 * f64::EPSILON * time.abs().max(first.time.abs()).max(1.0);
    let pick = |indices: &[usize]| -> Vec<f64> {
        indices
            .iter()
            .filter(|&&k| k >= 1 && k < slices.len())
            .map(|&k| slices[k].time)
            .collect()
    };
    if let Some(k) = slices
        .iter()
        .position(|s| (s.time - time).abs() <= tolerance)
    {
        return if adjacent {
            pick(&[k.wrapping_sub(1), k, k + 1])
        } else {
            pick(&[k])
        };
    }
    match slices.iter().position(|s| s.time < time) {
        Some(k) if k >= 1 => pick(&[k - 1, k]),
        _ => Vec::new(),
    }
}
/// Mesh nodes of `domain` within one lattice index of a stencil node of
/// `state` on every axis: on a rectangular axis the node's index ±1, on the
/// posterior lattice every barycentric coordinate (the implicit one
/// included) ±1 with the coordinates still summing to the cell count. Each
/// stencil node v of a point x has, per axis, the index ⌊x⌋ or ⌊x⌋ + 1
/// (multilinear cell, dependent rounding on the lattice), so the whole
/// stencil of every point whose stencil contains v lies within one index
/// of v: this set contains every node that shares an interpolation stencil
/// with a stencil node of `state`. Same mode.
fn cell_neighbourhood(domain: &Domain, state: &State) -> Result<Vec<usize>> {
    let mut nodes = std::collections::BTreeSet::new();
    for (index, _) in domain.weights(state)? {
        lattice_neighbours(domain, index, false, &mut |node| {
            nodes.insert(node);
        })?;
    }
    Ok(nodes.into_iter().collect())
}
/// Calls `found` with every mesh node within one lattice index of node
/// `index` on every axis (see [`cell_neighbourhood`]), `index` included.
/// With `diagonal`, only the nodes that differ from `index` on every
/// rectangular axis of more than one node: the far corners of the cells
/// that have `index` as a corner (on the posterior lattice any lattice
/// offset is kept).
fn lattice_neighbours(
    domain: &Domain,
    index: usize,
    diagonal: bool,
    found: &mut dyn FnMut(usize),
) -> Result<()> {
    let d = domain.simplex_prefix;
    let cells = if d > 0 { domain.axes[0].len() - 1 } else { 0 };
    let point = domain.point(index)?;
    let mode = point.mode;
    let digits: Vec<usize> = domain
        .axes
        .iter()
        .zip(&point.coordinates)
        .map(|(axis, x)| axis.partition_point(|value| value < x))
        .collect();
    // Enumerate only feasible posterior prefixes. A rectangular 3^d scan
    // is exponential even when a one-cell simplex has only d + 1 nodes.
    // Suffix bounds discard every prefix that cannot complete a valid
    // barycentric neighbor, including the implicit coordinate's +/-1 limit.
    let mut posterior = Vec::new();
    if d == 0 {
        posterior.push(0);
    } else {
        let used: usize = digits[..d].iter().sum();
        let minimum = used.saturating_sub(1);
        let maximum = used.saturating_add(1).min(cells);
        let low: Vec<usize> = digits[..d].iter().map(|k| k.saturating_sub(1)).collect();
        let high: Vec<usize> = digits[..d]
            .iter()
            .map(|k| k.saturating_add(1).min(cells))
            .collect();
        let mut suffix_low = vec![0usize; d + 1];
        let mut suffix_high = vec![0usize; d + 1];
        for i in (0..d).rev() {
            suffix_low[i] = suffix_low[i + 1].saturating_add(low[i]);
            suffix_high[i] = suffix_high[i + 1].saturating_add(high[i]);
        }
        let mut next = low.clone();
        let mut chosen = vec![0; d];
        let mut prefix = vec![0usize; d + 1];
        let mut level = 0usize;
        loop {
            if next[level] > high[level] {
                if level == 0 {
                    break;
                }
                level -= 1;
                continue;
            }
            let digit = next[level];
            next[level] += 1;
            let sum = prefix[level].saturating_add(digit);
            if sum.saturating_add(suffix_low[level + 1]) > maximum
                || sum.saturating_add(suffix_high[level + 1]) < minimum
            {
                continue;
            }
            chosen[level] = digit;
            if level + 1 == d {
                posterior.push(simplex_rank(cells, &chosen)?);
            } else {
                prefix[level + 1] = sum;
                level += 1;
                next[level] = low[level];
            }
        }
    }
    // The rectangular suffix retains every adjacent cell corner. Its
    // intermediate products cannot exceed the already validated domain.
    let mut rectangular = vec![0usize];
    let mut stride = 1usize;
    for (axis, digit) in domain.axes.iter().zip(&digits).skip(d) {
        let mut next = Vec::new();
        for moved in digit.saturating_sub(1)..=digit.saturating_add(1).min(axis.len() - 1) {
            if diagonal && moved == *digit {
                continue;
            }
            for base in &rectangular {
                next.push(base + moved * stride);
            }
        }
        rectangular = next;
        stride *= axis.len();
    }
    let count = if d == 0 { 1 } else { simplex_count(cells, d)? };
    for rectangle in rectangular {
        for belief in &posterior {
            found(mode + domain.modes * (belief + count * rectangle));
        }
    }
    Ok(())
}
/// The midpoints of every stencil node v of `state` and every far corner u
/// of a cell that has v as a corner ([`lattice_neighbours`] with
/// `diagonal`): on rectangular axes the centres of the cells around v, on
/// the posterior lattice the midpoints of v and its lattice neighbours.
/// The off-mesh sample points of the gated erosion (see [`Gated`]).
fn cell_samples(domain: &Domain, state: &State) -> Result<Vec<State>> {
    let mut seen = std::collections::BTreeSet::new();
    let mut samples = Vec::new();
    for (index, _) in domain.weights(state)? {
        let v = domain.point(index)?;
        let mut corners = Vec::new();
        lattice_neighbours(domain, index, true, &mut |u| corners.push(u))?;
        for u in corners {
            if u == index {
                continue;
            }
            let u = domain.point(u)?;
            let mid = State {
                mode: v.mode,
                coordinates: v
                    .coordinates
                    .iter()
                    .zip(&u.coordinates)
                    .map(|(a, b)| 0.5 * (a + b))
                    .collect(),
            };
            let key: Vec<u64> = mid.coordinates.iter().map(|x| x.to_bits()).collect();
            if seen.insert((mid.mode, key)) {
                samples.push(mid);
            }
        }
    }
    Ok(samples)
}
/// The gate margins m(t, s, a) = Q̂_V(t, s, a) − Ŵ(t, s) of every supported
/// risk-increasing candidate a at (t, s) (online candidate values of
/// `value` with review step `review`). Empty where Ŵ or the state has no
/// support.
#[allow(clippy::too_many_arguments)]
/// Long-run rate bounds of a backward value recursion (Odoni bounds),
/// from its two earliest slices `v_a` (time t_a) and `v_b` (t_b > t_a):
/// `(min_i, max_i)` of `(v_a(i) − v_b(i)) / (t_b − t_a)` over the nodes
/// supported in both. For the monotone step operator L of a
/// time-homogeneous model with every exit and boundary value fixed,
/// `L(v + c) ≤ L v + c` for `c ≥ 0` and `≥` for `c ≤ 0`, so by induction
/// the value with `m` more seconds to go satisfies
/// `v_a + m·min(lower, 0) ≤ v ≤ v_a + m·max(upper, 0)` at every node
/// (exactly `[v_a + m·lower, v_a + m·upper]` when no value is fixed). These
/// are the bounds `FarHorizon` charges a decision before the window starts
/// with; how tight they are depends on how far the recursion has converged,
/// their validity does not. None: fewer than two slices or no node
/// supported in both.
pub fn rate_bounds(value: &ValueFunction) -> Result<Option<(f64, f64)>> {
    let n = value.slices.len();
    if n < 2 {
        return Ok(None);
    }
    let (a, b) = (&value.slices[n - 1], &value.slices[n - 2]);
    let span = b.time - a.time;
    if !(span.is_finite() && span > 0.0) {
        return Err("value slices are not strictly increasing in time".into());
    }
    // A1–D2 review, A3: the induction v_n + k·l⁻ ≤ v_{n+k} ≤ v_n + k·u⁺ needs
    // l, u over the whole state space of the step operator. A node
    // unsupported in either slice may enter an optimal path later, so its
    // rate is unbounded and so is every bracket: no bounds (the far-horizon
    // decision is then DecisionUnidentified and adds no risk).
    if a.value.len() != b.value.len()
        || a.supported.len() != a.value.len()
        || b.supported.len() != b.value.len()
        || a.supported.iter().chain(&b.supported).any(|s| !*s)
    {
        return Ok(None);
    }
    let mut bounds: Option<(f64, f64)> = None;
    for i in 0..a.value.len() {
        let rate = finite((a.value[i] - b.value[i]) / span)?;
        bounds = Some(match bounds {
            None => (rate, rate),
            Some((lo, hi)) => (lo.min(rate), hi.max(rate)),
        });
    }
    Ok(bounds)
}
fn gate_margins(
    value: &ValueFunction,
    restricted: &ValueFunction,
    model: &impl InformationModel,
    version: &str,
    time: f64,
    state: &State,
    review: f64,
    baseline: &str,
    increases_risk: &dyn Fn(&str) -> Result<bool>,
) -> Result<std::collections::BTreeMap<String, f64>> {
    let mut margins = std::collections::BTreeMap::new();
    let end = value.slices.first().ok_or("empty QVI value")?.time;
    let dt = review.min(end - time);
    // Where the truncation term does not cover the state (its exit
    // probability is above the one the term was computed with), no margin
    // is proven. The restricted value has its own certificate and coverage;
    // subset actions alone do not prove its numerical bound at this state.
    if dt <= 0.0
        || time + dt == time
        || !value.error.covers(time, state)
        || !restricted.error.covers(time, state)
    {
        return Ok(margins);
    }
    let w = match restricted.value(time, state, version) {
        Ok(w) => finite(w)?,
        Err(error) if outside_value_support(&error) => return Ok(margins),
        Err(error) => return Err(error),
    };
    let batches = model.batches(time, state)?;
    let candidates = match value.candidates(model, version, time, state, dt, review, &batches) {
        Ok(c) => c,
        Err(error) if outside_value_support(&error) => return Ok(margins),
        Err(error) => return Err(error),
    };
    for (choice, q, _, supported) in candidates {
        let (Choice::Wait(id) | Choice::Intervene(id)) = choice else {
            continue;
        };
        if supported && q.is_finite() && id != baseline && increases_risk(&id)? {
            margins.insert(id, q - w);
        }
    }
    Ok(margins)
}
/// The gate's own problem U (second and third reviews of T06 defect 2):
/// `model` with every action that adds no risk and, at (t, s), only the
/// risk-increasing actions the online gate grants at every state whose
/// released value Û can count on that admission.
///
/// Notation. B = B_V + B_W; the gate margin m(t, s, a) = Q̂_V(t, s, a) −
/// Ŵ(t, s) (`gate_margins`); the raw admissions at a mesh node u,
/// R(t, u) = {a : m(t, u, a) > B}; T(t) the admission layers of V̂ at t
/// and S(t) ⊆ T(t) its time stencil (`admission_layers`); N(s) the mesh
/// nodes within one lattice index of a
/// stencil node of s (`cell_neighbourhood`).
///
/// Offline (this problem): a ∈ A_U(t, s) iff a ∈ R(τ, u) for every
/// τ ∈ T(t) and every u ∈ N(s) ∪ C(s); at a node v, the raw admissions of
/// every node sharing a cell with v and of the centre of every cell around
/// v, at t and the adjacent slice times of V̂. C(s) are the off-mesh sample
/// points of `cell_samples` (on rectangular axes the centres of the cells
/// with a stencil node of s as a corner, on the posterior lattice the
/// midpoints of lattice neighbours), where R is the same margin test the
/// online gate applies at x.
///
/// Online (`ValueFunction::decide`): a is admitted at (t, x) iff
/// a ∈ R(τ, u) for every τ ∈ S(t) and every stencil node u of x (the
/// interpolation stencil of Û(t, x) in time and space). The admitted
/// policy class is defined by that stencil, not by a separate point test.
///
/// Why. Û(t, x) interpolates node values Û(t_j, v), v in the stencil of x
/// and t_j the slices of Û around t; before this erosion A_U was R at the
/// node alone, so between a node that admits a and one that refuses it Û
/// carried the admitted node's value of a with its interpolation weight
/// while the online gate refused a at x (U jumps by about B across the
/// admission boundary). Ranking with Û then counted on a refused action
/// and review problem e's cycle returned off the mesh (third review: −0.539
/// against W = −0.306 with 2(B_V + B_W) = 0.06).
///
/// Lemma (every admission Û counts on near x passes the online stencil
/// test). Û is solved on a time grid containing every slice time of V̂
/// (`required_times`). Let a ∈ A_U(t_j, v) for a stencil node v of x and a
/// slice t_j of Û with Û(t_j, ·) used at t (t within one Û step of t_j).
/// Every stencil node u of x lies within one index of v (see
/// `cell_neighbourhood`), so u ∈ N(v); and S(t) ⊆ T(t_j): if t_j is a
/// slice time t_k of V̂, T(t_k) = {t_{k−1}, t_k, t_{k+1}} contains S(t) for
/// every t in (t_{k+1}, t_{k−1}); otherwise t_j and t lie in the same V̂
/// cell (t_j strictly inside it, t in it or on one of its ends) and S(t)
/// is part of that cell's two ends, T(t_j). Hence a ∈ R(τ, u) for all
/// τ ∈ S(t), u in the stencil of x.
///
/// This stencil inclusion is a policy consistency statement, not a global
/// policy-loss theorem. With exact conditional Q, an integrable stopping
/// contract and the appropriate terminal condition, telescoping at the
/// random review times yields the expected sum of one-step residuals. With
/// numerical Qhat, a separate bound on sup_pi E sum_k |Qhat-Q| and the
/// stopping shortfall is required. The number of reviews is random and
/// cannot be replaced by T divided by a configured review interval.
///
/// The persisted residual ledger accounts for observed algebraic rho+ only.
/// Empirical refinement differences, sampled cell margins and source hashes
/// do not discharge those proof obligations. They remain diagnostic;
/// ErrorBudget::total withholds certification and new-risk admission.
/// Never adding risk stays in the action set, but no empirical interpolation
/// or sampled admission test is advertised as a continuous-state loss bound.
pub struct Gated<'a, M> {
    pub model: &'a M,
    pub value: &'a ValueFunction,
    pub restricted: &'a ValueFunction,
    /// B_V + B_W, the bound the online gate uses.
    pub bound: f64,
    /// The online review step (`maximum_review_seconds`).
    pub review: f64,
    pub baseline: &'a str,
    /// Whether action `id` adds risk at `state` (offline rule).
    pub increases_risk: &'a dyn Fn(&State, &str) -> Result<bool>,
    /// The model version (a fingerprint of the whole model: computed once,
    /// not at every admission).
    version: String,
    /// The eroded admissions of the last (time, state) asked: the solver
    /// asks flows, batches and interventions of a node in turn.
    last: std::cell::RefCell<Option<(f64, State, std::collections::BTreeSet<String>)>>,
    /// Raw admissions R(τ, u) by slice time τ (bits) and node u, for the
    /// few most recent slice times (the solve runs backward in time).
    raw: std::cell::RefCell<RawAdmissions>,
}
type RawAdmissions = Vec<(
    u64,
    std::collections::HashMap<AdmissionPoint, std::collections::BTreeSet<String>>,
)>;
/// Where a raw admission was evaluated: a mesh node, or an off-mesh sample
/// point (mode, coordinate bits) of [`cell_samples`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum AdmissionPoint {
    Node(usize),
    Sample(usize, Vec<u64>),
}
/// Slice times of raw admissions kept (three layers plus room).
const RAW_ADMISSION_LAYERS: usize = 6;
impl<'a, M: InformationModel> Gated<'a, M> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        model: &'a M,
        value: &'a ValueFunction,
        restricted: &'a ValueFunction,
        bound: f64,
        review: f64,
        baseline: &'a str,
        increases_risk: &'a dyn Fn(&State, &str) -> Result<bool>,
    ) -> Result<Self> {
        if !bound.is_finite() || bound < 0.0 || !review.is_finite() || review <= 0.0 {
            return Err("invalid gated problem contract".into());
        }
        if restricted.model_version != value.model_version
            || restricted.domain.axes != value.domain.axes
            || restricted.domain.modes != value.domain.modes
            || restricted.domain.simplex_prefix != value.domain.simplex_prefix
        {
            return Err("restricted value of another model or mesh".into());
        }
        Ok(Self {
            // Admissions are evaluated against these released value tables.
            // Error estimation may rebuild the physical model on a wider
            // numerical mesh; that must not change the identity expected by
            // `ValueFunction::value` for the released tables.
            version: value.model_version.clone(),
            model,
            value,
            restricted,
            bound,
            review,
            baseline,
            increases_risk,
            last: std::cell::RefCell::new(None),
            raw: std::cell::RefCell::new(Vec::new()),
        })
    }
    /// R(τ, u): the raw admissions at `point` (a mesh node u of V̂, or an
    /// off-mesh sample point, `state` its coordinates) at slice time τ.
    fn raw(
        &self,
        time: f64,
        point: AdmissionPoint,
        state: &State,
    ) -> Result<std::collections::BTreeSet<String>> {
        if let Some(found) = self
            .raw
            .borrow()
            .iter()
            .find(|(t, _)| *t == time.to_bits())
            .and_then(|(_, m)| m.get(&point))
        {
            return Ok(found.clone());
        }
        let risk = |name: &str| (self.increases_risk)(state, name);
        let admitted: std::collections::BTreeSet<String> = gate_margins(
            self.value,
            self.restricted,
            self.model,
            &self.version,
            time,
            state,
            self.review,
            self.baseline,
            &risk,
        )?
        .into_iter()
        .filter(|(_, m)| *m - self.bound > 0.0)
        .map(|(id, _)| id)
        .collect();
        let mut raw = self.raw.borrow_mut();
        let layer = match raw.iter().position(|(t, _)| *t == time.to_bits()) {
            Some(k) => k,
            None => {
                if raw.len() >= RAW_ADMISSION_LAYERS {
                    // Drop the latest time: the solve moves backward.
                    let latest = raw
                        .iter()
                        .enumerate()
                        .max_by(|a, b| f64::from_bits(a.1.0).total_cmp(&f64::from_bits(b.1.0)))
                        .map(|(k, _)| k)
                        .ok_or("empty admission cache")?;
                    raw.swap_remove(latest);
                }
                raw.push((time.to_bits(), Default::default()));
                raw.len() - 1
            }
        };
        raw[layer].1.insert(point, admitted.clone());
        Ok(admitted)
    }
    /// A_U(t, s): the raw admissions of every node of N(s) and of every
    /// cell sample around the stencil of s ([`cell_samples`]) at every
    /// layer of T(t).
    fn eroded(&self, time: f64, state: &State) -> Result<std::collections::BTreeSet<String>> {
        let layers = admission_layers(self.value, time, true);
        let domain = &self.value.domain;
        let points = match cell_neighbourhood(domain, state).and_then(|nodes| {
            let mut points = nodes
                .into_iter()
                .map(|node| Ok((AdmissionPoint::Node(node), domain.point(node)?)))
                .collect::<Result<Vec<_>>>()?;
            for sample in cell_samples(domain, state)? {
                let key = sample.coordinates.iter().map(|x| x.to_bits()).collect();
                points.push((AdmissionPoint::Sample(sample.mode, key), sample));
            }
            Ok(points)
        }) {
            Ok(points) => points,
            Err(error) if unsupported_operator(&error) || outside_value_support(&error) => {
                return Ok(Default::default());
            }
            Err(error) => return Err(error),
        };
        let mut admitted: Option<std::collections::BTreeSet<String>> = None;
        for &layer in &layers {
            for (point, at) in &points {
                let raw = self.raw(layer, point.clone(), at)?;
                let next = match admitted {
                    None => raw,
                    Some(current) => current.intersection(&raw).cloned().collect(),
                };
                if next.is_empty() {
                    return Ok(next);
                }
                admitted = Some(next);
            }
        }
        Ok(admitted.unwrap_or_default())
    }
    fn admits(&self, time: f64, state: &State, id: &str) -> Result<bool> {
        if id == self.baseline || !(self.increases_risk)(state, id)? {
            return Ok(true);
        }
        let cached = self
            .last
            .borrow()
            .as_ref()
            .filter(|(t, s, _)| {
                t.to_bits() == time.to_bits()
                    && s.mode == state.mode
                    && s.coordinates.len() == state.coordinates.len()
                    && s.coordinates
                        .iter()
                        .zip(&state.coordinates)
                        .all(|(a, b)| a.to_bits() == b.to_bits())
            })
            .map(|(_, _, a)| a.contains(id));
        if let Some(admitted) = cached {
            return Ok(admitted);
        }
        let admitted = self.eroded(time, state)?;
        let answer = admitted.contains(id);
        *self.last.borrow_mut() = Some((time, state.clone(), admitted));
        Ok(answer)
    }
}
impl<M: InformationModel> InformationModel for Gated<'_, M> {
    fn version(&self) -> Result<String> {
        Ok(self.version.clone())
    }
    fn drops_off_mesh_interventions(&self, state: &State, action: &str) -> Result<bool> {
        (self.increases_risk)(state, action)
    }
    fn viable(&self, time: f64, state: &State, terminal: bool) -> Result<bool> {
        self.model.viable(time, state, terminal)
    }
    fn terminal(&self, time: f64, state: &State) -> Result<f64> {
        self.model.terminal(time, state)
    }
    fn stopping_value(&self, time: f64, state: &State) -> Result<Option<f64>> {
        self.model.stopping_value(time, state)
    }
    fn boundary(&self, time: f64, state: &State) -> Result<Option<f64>> {
        self.model.boundary(time, state)
    }
    fn flows(&self, time: f64, state: &State) -> Result<Vec<Flow>> {
        let mut kept = Vec::new();
        for flow in self.model.flows(time, state)? {
            if self.admits(time, state, &flow.id)? {
                kept.push(flow);
            }
        }
        Ok(kept)
    }
    fn batches(&self, time: f64, state: &State) -> Result<Vec<BatchAction>> {
        let mut kept = Vec::new();
        for batch in self.model.batches(time, state)? {
            if self.admits(time, state, &batch.id)? {
                kept.push(batch);
            }
        }
        Ok(kept)
    }
    fn interventions(&self, time: f64, state: &State) -> Result<Vec<Intervention>> {
        let mut kept = Vec::new();
        for intervention in self.model.interventions(time, state)? {
            if self.admits(time, state, &intervention.id)? {
                kept.push(intervention);
            }
        }
        Ok(kept)
    }
    fn intervention_rank(&self, state: &State) -> Result<u64> {
        self.model.intervention_rank(state)
    }
    /// Every slice time of V̂ (and whatever the model itself needs): the
    /// admission layers are V̂'s, so Û must have a slice at each of them
    /// (see the lemma above).
    fn truncated_axes(&self) -> Result<Vec<bool>> {
        self.model.truncated_axes()
    }
    fn exit_value(&self, time: f64, state: &State) -> Result<Option<f64>> {
        self.model.exit_value(time, state)
    }
    fn required_times(&self) -> Result<Vec<f64>> {
        let mut times = self.model.required_times()?;
        times.extend(self.value.slices.iter().skip(1).map(|s| s.time));
        Ok(times)
    }
}

fn self_support(domain: &Domain, state: &State, supported: &[bool]) -> Result<bool> {
    if supported.len() != domain.size()? {
        return Err("viability mask dimension mismatch".into());
    }
    Ok(domain.weights(state)?.iter().all(|(i, _)| supported[*i]))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Refinement {
    pub maximum_rounds: usize,
    pub maximum_cells_per_axis: usize,
    pub value_tolerance: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveValue {
    pub value: ValueFunction,
    pub rounds: usize,
    /// Nested-grid empirical change in money units, not a global error proof.
    pub last_grid_change: Option<f64>,
    pub stabilized: bool,
}
/// Nested monotone meshes retain the same generator, terminal, observation and
/// intervention law. Refinement never changes model parameters to improve a
/// numerical residual. Capacity limits remain explicit in the returned status.
#[cfg(any(feature = "offline-model-tools", test))]
pub fn solve_adaptive(
    model: &impl InformationModel,
    initial: &Domain,
    options: &Options,
    refinement: &Refinement,
) -> Result<AdaptiveValue> {
    if refinement.maximum_rounds == 0
        || refinement.maximum_cells_per_axis < 2
        || !refinement.value_tolerance.is_finite()
        || refinement.value_tolerance <= 0.0
    {
        return Err("invalid continuous-state refinement contract".into());
    }
    let mut value = solve(model, initial, options, None)?;
    let mut change = None;
    for round in 1..=refinement.maximum_rounds {
        let mut domain = value.domain.clone();
        let mut capacity = false;
        for axis in &mut domain.axes {
            let size = axis
                .len()
                .checked_mul(2)
                .and_then(|n| n.checked_sub(1))
                .ok_or("refined mesh overflow")?;
            if size > refinement.maximum_cells_per_axis {
                capacity = true;
                break;
            }
            *axis = refine_axis(axis)?;
        }
        if capacity || domain.size().is_err() {
            return Ok(AdaptiveValue {
                value,
                rounds: round - 1,
                last_grid_change: change,
                stabilized: false,
            });
        }
        let fine = solve(model, &domain, options, None)?;
        let coarse_start = value.slices.last().ok_or("empty coarse solution")?;
        let fine_start = fine.slices.last().ok_or("empty fine solution")?;
        let mut maximum: f64 = 0.0;
        let mut compared = 0;
        let mut support_changed = false;
        for i in 0..value.domain.size()? {
            let state = value.domain.point(i)?;
            let fine_supported = self_support(&fine.domain, &state, &fine_start.supported)?;
            if fine_supported != coarse_start.supported[i] {
                support_changed = true;
                continue;
            }
            if !fine_supported {
                continue;
            }
            maximum = maximum.max(
                (fine.domain.interpolate(&state, &fine_start.value)? - coarse_start.value[i]).abs(),
            );
            compared += 1;
        }
        value = fine;
        change = if compared > 0 && !support_changed {
            Some(maximum)
        } else {
            None
        };
        if change.is_some_and(|v| v <= refinement.value_tolerance) {
            return Ok(AdaptiveValue {
                value,
                rounds: round,
                last_grid_change: change,
                stabilized: true,
            });
        }
    }
    Ok(AdaptiveValue {
        value,
        rounds: refinement.maximum_rounds,
        last_grid_change: change,
        stabilized: false,
    })
}

/// The axis with a midpoint inserted in every cell.
pub fn refine_axis(axis: &[f64]) -> Result<Vec<f64>> {
    let mut refined = Vec::with_capacity(axis.len() * 2);
    for cell in axis.windows(2) {
        refined.push(cell[0]);
        let midpoint = cell[0] + (cell[1] - cell[0]) / 2.0;
        if midpoint == cell[0] || midpoint == cell[1] {
            return Err("continuous mesh refinement underflow".into());
        }
        refined.push(midpoint);
    }
    refined.push(*axis.last().ok_or("empty mesh axis")?);
    Ok(refined)
}

/// Largest |base − other| over `points`, at every slice time of `base`, for
/// two solutions of the same model. Points outside the support of both are
/// skipped. `None` when the support differs at some point (the comparison
/// then says nothing about the error there), or when nothing was compared.
pub fn largest_value_change(
    base: &ValueFunction,
    other: &ValueFunction,
    points: &[State],
) -> Result<Option<(f64, usize)>> {
    if base.model_version != other.model_version {
        return Err("value comparison across different models".into());
    }
    let version = &base.model_version;
    let mut largest: f64 = 0.0;
    let mut compared = 0;
    for slice in &base.slices {
        for point in points {
            let a = base.value(slice.time, point, version);
            let b = other.value(slice.time, point, version);
            match (a, b) {
                (Ok(a), Ok(b)) => {
                    largest = largest.max(finite((a - b).abs())?);
                    compared += 1;
                }
                (Err(a), Err(b)) if outside_value_support(&a) && outside_value_support(&b) => {}
                (Err(e), _) | (_, Err(e)) if outside_value_support(&e) => return Ok(None),
                (Err(e), _) | (_, Err(e)) => return Err(e),
            }
        }
    }
    Ok((compared > 0).then_some((largest, compared)))
}

fn unsupported_operator(error: &str) -> bool {
    matches!(
        error,
        "outward drift at unresolved truncation boundary"
            | "outward generator at unresolved truncation boundary"
            | OUTSIDE_SUPPORT
            | "interpolation outside posterior simplex"
    )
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
        report.bound_template_scope(4.0).unwrap();
        assert!(report.template_scope_upper.unwrap() >= 2.5);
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

    /// Posterior drift moves all n masses, including the implicit last one
    /// p_n = 1 − Σp_i whose drift is −Σb_i: the upwind transport step must
    /// stop at its next lattice level too, or the destination leaves the
    /// simplex and the flow is silently dropped (audit qvi.rs:335).
    #[test]
    fn posterior_transport_stops_at_the_implicit_coordinate_level() {
        let domain = simplex_domain(10, 2);
        let state = State {
            mode: 0,
            coordinates: vec![0.4, 0.5],
        };
        let flow = Flow {
            id: "keep".into(),
            drift: vec![0.04, 0.05],
            variance: vec![0.0, 0.0],
            factors: Vec::new(),
            jumps: vec![],
            wealth_rate: 0.0,
            implicit_drift: Some(-0.09),
        };
        let row = super::row(&domain, &state, flow, 16, &[]).unwrap();
        assert_eq!(row.destinations.len(), 1);
        let (rate, destination) = &row.destinations[0];
        // The implicit mass 0.1 falls at rate 0.09 to its next level 0: τ = 0.1/0.09.
        assert!((rate - 0.9).abs() < 1e-12, "{rate}");
        let sum: f64 = destination.coordinates.iter().sum();
        assert!(sum <= 1.0 + simplex_slack(3), "{destination:?}");
        assert!((destination.coordinates[0] - (0.4 + 0.04 / 0.9)).abs() < 1e-12);
        // A node whose implicit mass sits on a level up to rounding moves a
        // whole cell, not an ulp (no artificial rate of order 1/ε).
        let state = State {
            mode: 0,
            coordinates: vec![0.2, 0.7],
        };
        let flow = Flow {
            id: "keep".into(),
            drift: vec![0.01, 0.01],
            variance: vec![0.0, 0.0],
            factors: Vec::new(),
            jumps: vec![],
            wealth_rate: 0.0,
            implicit_drift: Some(-0.02),
        };
        let row = super::row(&domain, &state, flow, 16, &[]).unwrap();
        assert!((row.rate - 0.2).abs() < 1e-9, "{}", row.rate);
    }

    /// A common factor moves the loaded coordinates together: the row's
    /// first moment is 0, its second σ²·u·uᵀ, and two coordinates with the
    /// same loading keep their difference in every destination (two own
    /// orders at fixed prices moving with the mark), on an uneven mesh and
    /// off the nodes of the other axis.
    #[test]
    fn common_factor_keeps_differences_and_moments() {
        let domain = Domain {
            axes: vec![
                vec![0.0, 1.0, 3.0, 4.0],
                vec![0.0, 0.5, 2.0, 5.0],
                vec![0.0, 2.0],
            ],
            modes: 1,
            simplex_prefix: 0,
            maximum_nodes: 1000,
        };
        let state = State {
            mode: 0,
            coordinates: vec![1.0, 1.2, 1.0],
        };
        let (sigma2, u) = (0.7, vec![1.0, 1.0, -1.0]);
        let flow = Flow {
            id: "hold".into(),
            drift: vec![0.0; 3],
            variance: vec![0.0; 3],
            factors: vec![Factor {
                loadings: u.clone(),
                variance: sigma2,
            }],
            jumps: vec![],
            wealth_rate: 0.0,
            implicit_drift: None,
        };
        let row = super::row(&domain, &state, flow, 16, &[]).unwrap();
        assert_eq!(row.destinations.len(), 2);
        assert!(row.exits.is_empty());
        let mut first = [0.0; 3];
        let mut second = [[0.0; 3]; 3];
        for (rate, y) in &row.destinations {
            let dx: Vec<f64> = y
                .coordinates
                .iter()
                .zip(&state.coordinates)
                .map(|(a, b)| a - b)
                .collect();
            assert!((dx[0] - dx[1]).abs() < 1e-15, "{y:?}");
            assert!((dx[0] + dx[2]).abs() < 1e-15, "{y:?}");
            for i in 0..3 {
                first[i] += rate * dx[i];
                for j in 0..3 {
                    second[i][j] += rate * dx[i] * dx[j];
                }
            }
        }
        for i in 0..3 {
            assert!(first[i].abs() < 1e-12, "{first:?}");
            for j in 0..3 {
                assert!(
                    (second[i][j] - sigma2 * u[i] * u[j]).abs() < 1e-12,
                    "{second:?}"
                );
            }
        }
        // The step is the nearest level along ±u: 0.8 up (axis 1 reaches
        // 2.0), 0.7 down (axis 1 reaches 0.5).
        let rate: f64 = row.destinations.iter().map(|(r, _)| r).sum();
        assert!((rate - sigma2 / (0.8 * 0.7)).abs() < 1e-12, "{rate}");
    }

    /// Two modes: quoting (mode 0) earns `running` and is filled at rate
    /// `fill` (wealth `spread`, then mode 1); mode 1 earns `after`.
    struct Fill {
        running: f64,
        fill: f64,
        spread: f64,
        after: f64,
    }
    impl InformationModel for Fill {
        fn version(&self) -> Result<String> {
            Ok("fill".into())
        }
        fn terminal(&self, _: f64, _: &State) -> Result<f64> {
            Ok(0.0)
        }
        fn boundary(&self, _: f64, _: &State) -> Result<Option<f64>> {
            Ok(None)
        }
        fn flows(&self, _: f64, state: &State) -> Result<Vec<Flow>> {
            let (wealth_rate, jumps) = if state.mode == 0 {
                (
                    self.running,
                    vec![Jump {
                        intensity: self.fill,
                        destination: State {
                            mode: 1,
                            coordinates: state.coordinates.clone(),
                        },
                        wealth_change: self.spread,
                    }],
                )
            } else {
                (self.after, vec![])
            };
            Ok(vec![Flow {
                id: "keep".into(),
                drift: vec![0.0],
                variance: vec![0.0],
                factors: Vec::new(),
                jumps,
                wealth_rate,
                implicit_drift: None,
            }])
        }
        fn interventions(&self, _: f64, _: &State) -> Result<Vec<Intervention>> {
            Ok(vec![])
        }
        fn intervention_rank(&self, _: &State) -> Result<u64> {
            Ok(0)
        }
    }
    fn fill_value(model: &Fill) -> ValueFunction {
        solve(
            model,
            &Domain {
                axes: vec![vec![0.0, 1.0]],
                modes: 2,
                simplex_prefix: 0,
                maximum_nodes: 16,
            },
            &Options {
                start: 0.0,
                end: 1.0,
                time_step: 0.01,
                maximum_steps: 10_000,
                maximum_actions: 4,
                maximum_branches: 4,
                cfl: 0.5,
            },
            None,
        )
        .unwrap()
    }

    /// The fixed-T counterexample of the #130 review: in mode 0 `exit` pays
    /// 1 now (mode 1 earns nothing); `keep` earns 0.1/s, and at rate 0.5 the
    /// exit option is lost (mode 2 keeps earning 0.1/s), so deferring the
    /// exit costs. Solved on the window [T − 1, T], exit wins at the window
    /// start. At t = T − 100 staying is worth about 10 > 1, so the
    /// window-start ranking is wrong there: with the ranking margin
    /// m·(max(u, 0) − min(l, 0)) of the value's rate bounds the decision is
    /// flagged unidentified. 1 ms before the window the lead stays
    /// identified.
    #[test]
    fn a_far_decision_ranked_at_the_window_start_is_unidentified() {
        struct ExitOrStay;
        impl InformationModel for ExitOrStay {
            fn version(&self) -> Result<String> {
                Ok("exit-or-stay".into())
            }
            fn time_homogeneous(&self) -> bool {
                true
            }
            fn terminal(&self, _: f64, _: &State) -> Result<f64> {
                Ok(0.0)
            }
            fn boundary(&self, _: f64, _: &State) -> Result<Option<f64>> {
                Ok(None)
            }
            fn flows(&self, _: f64, state: &State) -> Result<Vec<Flow>> {
                Ok(vec![Flow {
                    id: "keep".into(),
                    drift: vec![0.0],
                    variance: vec![0.0],
                    factors: Vec::new(),
                    jumps: if state.mode == 0 {
                        vec![Jump {
                            intensity: 0.5,
                            destination: State {
                                mode: 2,
                                coordinates: state.coordinates.clone(),
                            },
                            wealth_change: 0.0,
                        }]
                    } else {
                        vec![]
                    },
                    wealth_rate: if state.mode == 1 { 0.0 } else { 0.1 },
                    implicit_drift: None,
                }])
            }
            fn interventions(&self, _: f64, state: &State) -> Result<Vec<Intervention>> {
                Ok(if state.mode == 0 {
                    vec![Intervention {
                        id: "exit".into(),
                        outcomes: vec![(
                            1.0,
                            State {
                                mode: 1,
                                coordinates: state.coordinates.clone(),
                            },
                            1.0,
                        )],
                    }]
                } else {
                    vec![]
                })
            }
            fn intervention_rank(&self, state: &State) -> Result<u64> {
                Ok(if state.mode == 0 { 1 } else { 0 })
            }
        }
        let model = ExitOrStay;
        let (start, end) = (99.0, 100.0);
        let value = solve(
            &model,
            &Domain {
                axes: vec![vec![0.0, 1.0]],
                modes: 3,
                simplex_prefix: 0,
                maximum_nodes: 16,
            },
            &Options {
                start,
                end,
                time_step: 0.01,
                maximum_steps: 10_000,
                maximum_actions: 4,
                maximum_branches: 4,
                cfl: 0.5,
            },
            None,
        )
        .unwrap();
        let rate =
            crate::joint::qvi_runtime::FarHorizon::ranking_rate(rate_bounds(&value).unwrap());
        assert!(rate.is_finite() && rate > 0.0, "{rate}");
        let s = State {
            mode: 0,
            coordinates: vec![0.5],
        };
        let never = |_: &str| Ok(false);
        let decide = |m: f64| {
            value
                .decide(
                    &model,
                    start,
                    &s,
                    0.01,
                    &Gate {
                        baseline: "keep",
                        value_bound: None,
                        restricted: None,
                        gated: None,
                        increases_risk: &never,
                        residual_remaining: None,
                        far_penalty: if m > 0.0 { f64::INFINITY } else { 0.0 },
                        ranking_margin: [m * rate; 3],
                    },
                )
                .unwrap()
        };
        // Inside the window: exit, identified.
        let inside = decide(0.0);
        assert_eq!(inside.choice, Choice::Intervene("exit".into()));
        assert!(!inside.unidentified);
        // 100 s before T (99 s before the window): flagged.
        assert!(decide(start - 1.0).unidentified);
        // 1 ms before the window: the lead stays identified.
        let near = decide(1e-3);
        assert!(!near.unidentified, "rate {rate}");
        assert_eq!(near.choice, Choice::Intervene("exit".into()));
        // The ranking really flips: solved on [0, T], keep wins at t = 0.
        let whole = solve(
            &model,
            &Domain {
                axes: vec![vec![0.0, 1.0]],
                modes: 3,
                simplex_prefix: 0,
                maximum_nodes: 16,
            },
            &Options {
                start: 0.0,
                end,
                time_step: 0.01,
                maximum_steps: 100_000,
                maximum_actions: 4,
                maximum_branches: 4,
                cfl: 0.5,
            },
            None,
        )
        .unwrap();
        let far = whole
            .decide(
                &model,
                0.0,
                &s,
                0.01,
                &Gate {
                    baseline: "keep",
                    value_bound: None,
                    restricted: None,
                    gated: None,
                    increases_risk: &never,
                    residual_remaining: None,
                    far_penalty: 0.0,
                    ranking_margin: [0.0; 3],
                },
            )
            .unwrap();
        assert_eq!(far.choice, Choice::Wait("keep".into()));
        assert!(far.value > 5.0, "{}", far.value);
    }

    /// The multi-event step bound covers the explicit step's error against
    /// the exact solution: for `Fill` (rate λ to mode 1, rewards 0.3 / 0.2,
    /// fill wealth 1, horizon 1) V₀(τ) = a + 0.2τ − a·e^{−λτ} with
    /// a = 1 + 0.1/λ, and |V̂₀(0) − V₀(1)| ≤ `multi_event_bound`. The bound
    /// is worst case per step (global λ and oscillation): here about 140
    /// times the actual error (1.5e-3 against 0.21), conservative but not
    /// vacuous.
    #[test]
    fn the_multi_event_bound_covers_the_explicit_step_error() {
        let model = Fill {
            running: 0.3,
            fill: 4.0,
            spread: 1.0,
            after: 0.2,
        };
        let value = fill_value(&model);
        let version = model.version().unwrap();
        let lambda = model.fill;
        let a = 1.0 + 0.1 / lambda;
        let exact = a + 0.2 - a * (-lambda).exp();
        let s = State {
            mode: 0,
            coordinates: vec![0.5],
        };
        let numerical = value.value(0.0, &s, &version).unwrap();
        let error = (numerical - exact).abs();
        let bound = value.multi_event_bound;
        assert!(bound > 0.0 && error <= bound, "error {error} bound {bound}");
        assert!(
            bound < 1000.0 * error.max(1e-12),
            "error {error} bound {bound}"
        );
    }

    /// The online wait candidate is the hold integral
    ///   H = e^{−λd}V̂(t+d, s) + ∫_0^d e^{−λu}(r + λ(w + V̂(t+u, y))) du
    /// over the released value V̂, for a review step d with λd = 1 (where a
    /// single explicit step is off by ½(λd)²·osc V). The integral is
    /// computed here independently by composite Simpson on V̂; a 5 % bias
    /// in the step reward r·d (3.75e-3 here) is 10^5 times the tolerance.
    #[test]
    fn the_online_wait_value_is_the_exact_hold_integral_of_the_released_value() {
        let model = Fill {
            running: 0.3,
            fill: 4.0,
            spread: 1.0,
            after: 0.2,
        };
        let value = fill_value(&model);
        let version = model.version().unwrap();
        let (t, d) = (0.203, 0.25);
        let s = State {
            mode: 0,
            coordinates: vec![0.5],
        };
        let y = State {
            mode: 1,
            coordinates: vec![0.5],
        };
        let never = |_: &str| Ok(false);
        let decision = value
            .decide(
                &model,
                t,
                &s,
                d,
                &Gate {
                    baseline: "keep",
                    value_bound: None,
                    restricted: None,
                    gated: None,
                    increases_risk: &never,
                    residual_remaining: None,
                    far_penalty: 0.0,
                    ranking_margin: [0.0; 3],
                },
            )
            .unwrap();
        assert_eq!(decision.next_review, t + d);
        let lambda = model.fill;
        let integrand = |u: f64| {
            (-lambda * u).exp()
                * (model.running
                    + lambda * (model.spread + value.value(t + u, &y, &version).unwrap()))
        };
        let n = 20_000;
        let h = d / n as f64;
        let mut integral = integrand(0.0) + integrand(d);
        for k in 1..n {
            integral += integrand(k as f64 * h) * if k % 2 == 1 { 4.0 } else { 2.0 };
        }
        integral *= h / 3.0;
        let exact = (-lambda * d).exp() * value.value(t + d, &s, &version).unwrap() + integral;
        assert!(
            (decision.value - exact).abs() < 1e-9,
            "decide {} vs hold integral {exact}",
            decision.value
        );
    }

    /// Mode 0: no order, `post` (a small test-only immediate credit, adds
    /// risk) moves to mode 1, where a fill at rate 2 earns 1 and returns to
    /// mode 0. The credit keeps `post` valuable even at the terminal layer,
    /// so the eroded gate can admit it at every future review point.
    struct Post;
    impl InformationModel for Post {
        fn version(&self) -> Result<String> {
            Ok("post".into())
        }
        fn terminal(&self, _: f64, _: &State) -> Result<f64> {
            Ok(0.0)
        }
        fn boundary(&self, _: f64, _: &State) -> Result<Option<f64>> {
            Ok(None)
        }
        fn flows(&self, _: f64, state: &State) -> Result<Vec<Flow>> {
            let jumps = if state.mode == 1 {
                vec![Jump {
                    intensity: 2.0,
                    destination: State {
                        mode: 0,
                        coordinates: state.coordinates.clone(),
                    },
                    wealth_change: 1.0,
                }]
            } else {
                vec![]
            };
            Ok(vec![Flow {
                id: "keep".into(),
                drift: vec![0.0],
                variance: vec![0.0],
                factors: Vec::new(),
                jumps,
                wealth_rate: 0.0,
                implicit_drift: None,
            }])
        }
        fn interventions(&self, _: f64, state: &State) -> Result<Vec<Intervention>> {
            Ok(if state.mode == 0 {
                vec![Intervention {
                    id: "post".into(),
                    outcomes: vec![(
                        1.0,
                        State {
                            mode: 1,
                            coordinates: state.coordinates.clone(),
                        },
                        0.01,
                    )],
                }]
            } else {
                vec![]
            })
        }
        fn intervention_rank(&self, state: &State) -> Result<u64> {
            Ok(1 - state.mode as u64)
        }
    }

    /// Unverified source strings are usable diagnostic fixtures but must
    /// never authorize new risk, even if a caller supplies a zero Gate bound.
    fn attach_unverified_estimate_fixture(value: &mut ValueFunction) {
        let term = || ErrorTerm {
            money: 1e-12,
            source: ErrorSource::Declared {
                evidence_sha256: "e".repeat(64),
                description: "test-only synthetic QVI certificate".into(),
            },
        };
        value.error = ErrorBudget {
            interpolation: Some(term()),
            time_discretization: Some(term()),
            state_truncation: Some(term()),
            action_restriction: Some(term()),
            belief_compression: Some(term()),
            statistical: Some(term()),
            structural: Some(term()),
            event_tail: Some(term()),
            online_step: Some(term()),
        };
    }

    #[test]
    fn declared_source_text_cannot_authorize_new_risk() {
        let domain = Domain {
            axes: vec![vec![0.0, 1.0]],
            modes: 2,
            simplex_prefix: 0,
            maximum_nodes: 16,
        };
        let options = Options {
            start: 0.0,
            end: 1.0,
            time_step: 0.01,
            maximum_steps: 10_000,
            maximum_actions: 4,
            maximum_branches: 4,
            cfl: 0.5,
        };
        let mut value = solve(&Post, &domain, &options, None).unwrap();
        attach_unverified_estimate_fixture(&mut value);
        let admits = |_: &State, id: &str| Ok(id != "post");
        let mut restricted = solve(
            &Restricted {
                model: &Post,
                admits: &admits,
            },
            &domain,
            &options,
            None,
        )
        .unwrap();
        attach_unverified_estimate_fixture(&mut restricted);
        let s = State {
            mode: 0,
            coordinates: vec![0.5],
        };
        let posts = |id: &str| Ok(id == "post");
        let risk = |_: &State, id: &str| Ok(id == "post");
        let decide = |step: f64, value_bound: Option<f64>, restricted_bound: Option<f64>| {
            // The gated value is solved with the bound this gate uses.
            let mut gated = value_bound
                .zip(restricted_bound)
                .map(|(v, w)| {
                    let model = Gated::new(&Post, &value, &restricted, v + w, step, "keep", &risk)?;
                    solve(&model, &domain, &options, None)
                })
                .transpose()
                .unwrap();
            if let Some(gated) = gated.as_mut() {
                attach_unverified_estimate_fixture(gated);
            }
            value
                .decide(
                    &Post,
                    0.0,
                    &s,
                    step,
                    &Gate {
                        baseline: "keep",
                        value_bound,
                        restricted: restricted_bound.map(|b| (&restricted, b)),
                        gated: gated.as_ref(),
                        increases_risk: &posts,
                        // A fresh session: the whole budget D is left.
                        residual_remaining: value_bound.zip(restricted_bound).map(|(v, w)| v + w),
                        far_penalty: 0.0,
                        ranking_margin: [0.0; 3],
                    },
                )
                .unwrap()
        };
        assert!(value.error.estimated_total().is_some());
        assert!(value.error.total().is_none());
        assert!(restricted.error.total().is_none());
        for (v, w) in [
            (Some(0.0), Some(0.0)),
            (Some(10.0), Some(10.0)),
            (None, Some(0.0)),
            (Some(0.0), None),
        ] {
            let decision = decide(0.01, v, w);
            assert_eq!(decision.choice, Choice::Wait("keep".into()));
            assert!(decision.epsilon_a.is_none());
        }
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

    #[test]
    fn restricted_certificate_must_cover_gate_margin_state() {
        let model = Fill {
            running: 0.0,
            fill: 1.0,
            spread: 1.0,
            after: 0.0,
        };
        let value = fill_value(&model);
        let mut restricted = value.clone();
        restricted.error.state_truncation = Some(ErrorTerm {
            money: 0.01,
            source: ErrorSource::TruncationExtension {
                extended_axes: vec![0],
                compared_points: 1,
                observed_change: 0.0,
                factor: 2.0,
                exit: Some(ExitBound {
                    end: 1.0,
                    amplitude: 1.0,
                    probability: 0.01,
                    axes: vec![ExitAxis {
                        axis: 0,
                        lower: 0.0,
                        upper: 1.0,
                        drift_up: 1.0,
                        drift_down: 0.0,
                        variance: 0.0,
                        lower_sealed: true,
                        upper_sealed: false,
                        controlled: false,
                    }],
                }),
            },
        });
        let margins = gate_margins(
            &value,
            &restricted,
            &model,
            &model.version().unwrap(),
            0.0,
            &State {
                mode: 0,
                coordinates: vec![0.5],
            },
            0.1,
            "other",
            &|_| Ok(true),
        )
        .unwrap();
        assert!(margins.is_empty());
    }

    #[test]
    fn early_safe_exit_cannot_reuse_terminal_at_a_different_time() {
        struct TimeDependentTerminal;
        impl InformationModel for TimeDependentTerminal {
            fn version(&self) -> Result<String> {
                Ok("terminal-time-contract".into())
            }
            fn terminal(&self, time: f64, state: &State) -> Result<f64> {
                Ok(if state.mode == 0 {
                    0.0
                } else if time < 1.0 {
                    100.0
                } else {
                    -100.0
                })
            }
            fn boundary(&self, _: f64, _: &State) -> Result<Option<f64>> {
                Ok(None)
            }
            fn flows(&self, _: f64, _: &State) -> Result<Vec<Flow>> {
                Ok(vec![Flow {
                    id: "keep".into(),
                    drift: vec![0.0],
                    variance: vec![0.0],
                    factors: vec![],
                    jumps: vec![],
                    wealth_rate: 0.0,
                    implicit_drift: None,
                }])
            }
            fn interventions(&self, _: f64, state: &State) -> Result<Vec<Intervention>> {
                Ok(if state.mode == 0 {
                    vec![Intervention {
                        id: "close".into(),
                        outcomes: vec![(
                            1.0,
                            State {
                                mode: 1,
                                coordinates: state.coordinates.clone(),
                            },
                            0.0,
                        )],
                    }]
                } else {
                    vec![]
                })
            }
            fn intervention_rank(&self, state: &State) -> Result<u64> {
                Ok(u64::from(state.mode == 0))
            }
        }
        let model = TimeDependentTerminal;
        let domain = Domain {
            axes: vec![vec![0.0, 1.0]],
            modes: 2,
            simplex_prefix: 0,
            maximum_nodes: 4,
        };
        let options = Options {
            start: 0.0,
            end: 1.0,
            time_step: 0.1,
            maximum_steps: 100,
            maximum_actions: 4,
            maximum_branches: 4,
            cfl: 0.5,
        };
        let value = solve(&model, &domain, &options, None).unwrap();
        let decision = value
            .decide(
                &model,
                0.0,
                &State {
                    mode: 0,
                    coordinates: vec![0.5],
                },
                0.1,
                &Gate {
                    baseline: "keep",
                    value_bound: None,
                    restricted: None,
                    gated: None,
                    increases_risk: &|_| Ok(false),
                    far_penalty: 0.0,
                    ranking_margin: [1000.0; 3],
                    residual_remaining: None,
                },
            )
            .unwrap();
        assert!(decision.unidentified);
        assert_eq!(decision.choice, Choice::Wait("keep".into()));
        assert_eq!(decision.value, 0.0);
    }
}

#[cfg(test)]
mod sparse_bellman_invariants {
    use super::*;

    #[test]
    fn compact_simplex_indexes_only_real_posteriors_and_preserves_all_coordinates() {
        let domain = Domain {
            axes: vec![vec![0.0, 0.5, 1.0], vec![0.0, 0.5, 1.0], vec![10.0, 20.0]],
            modes: 3,
            simplex_prefix: 2,
            maximum_nodes: 36,
        };
        assert_eq!(domain.size().unwrap(), 36); // 3 modes * 6 beliefs * 2 features.
        for index in 0..domain.size().unwrap() {
            let state = domain.point(index).unwrap();
            assert!(state.coordinates[..2].iter().sum::<f64>() <= 1.0);
            assert_eq!(domain.weights(&state).unwrap(), vec![(index, 1.0)]);
            for diagonal in [false, true] {
                let mut found = std::collections::BTreeSet::new();
                lattice_neighbours(&domain, index, diagonal, &mut |i| {
                    found.insert(i);
                })
                .unwrap();
                let expected: std::collections::BTreeSet<_> = (0..domain.size().unwrap())
                    .filter(|i| {
                        let other = domain.point(*i).unwrap();
                        other.mode == state.mode
                            && other.coordinates[..2]
                                .iter()
                                .zip(&state.coordinates[..2])
                                .all(|(a, b)| (a - b).abs() <= 0.5)
                            && (other.coordinates[..2].iter().sum::<f64>()
                                - state.coordinates[..2].iter().sum::<f64>())
                            .abs()
                                <= 0.5
                            && (!diagonal || other.coordinates[2] != state.coordinates[2])
                    })
                    .collect();
                assert_eq!(found, expected);
            }
        }
        let state = State {
            mode: 2,
            coordinates: vec![0.2, 0.3, 15.0],
        };
        let weights = domain.weights(&state).unwrap();
        for axis in 0..3 {
            let mean: f64 = weights
                .iter()
                .map(|(i, w)| domain.point(*i).unwrap().coordinates[axis] * w)
                .sum();
            assert!((mean - state.coordinates[axis]).abs() < 1e-12);
        }
        let many_hidden = Domain {
            axes: vec![vec![0.0, 1.0]; 63],
            modes: 1,
            simplex_prefix: 63,
            maximum_nodes: 64,
        };
        assert_eq!(many_hidden.size().unwrap(), 64);
        let mut neighbors = std::collections::BTreeSet::new();
        lattice_neighbours(&many_hidden, 0, false, &mut |i| {
            neighbors.insert(i);
        })
        .unwrap();
        assert_eq!(neighbors, (0..64).collect());
        assert_eq!(
            cell_samples(&many_hidden, &many_hidden.point(0).unwrap())
                .unwrap()
                .len(),
            63
        );
    }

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
