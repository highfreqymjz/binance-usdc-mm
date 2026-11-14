//! Finite-horizon HJB-QVI on a continuous information-state domain.
//! Monotone Markov-chain approximation of drift/diffusion, nonlocal jump and
//! intervention operators. Inventory, order/FSM and resource modes stay discrete.
//! A grid solution is an approximation; unbounded-domain and model errors are
//! never inferred from a small algebraic residual.
use crate::Result;
use serde::{Deserialize, Serialize};

/// Worker threads a release build may use for the solver: the
/// `MM_SOLVER_THREADS` environment variable when set (at least 1), else
/// [`set_solver_threads`] when called, else the available cores minus 2 (at
/// least 1). The calling thread counts as one of them. Results never depend
/// on this number: work is split into fixed index ranges whose results are
/// combined in index order.
pub fn solver_threads() -> usize {
    use std::sync::atomic::Ordering;
    let configured = SOLVER_THREADS.load(Ordering::Relaxed);
    if configured > 0 {
        return configured;
    }
    let threads = std::env::var("MM_SOLVER_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .saturating_sub(2)
                .max(1)
        });
    SOLVER_THREADS.store(threads, Ordering::Relaxed);
    threads
}
/// Set the solver thread count for this process (0: back to the default of
/// [`solver_threads`]).
pub fn set_solver_threads(threads: usize) {
    SOLVER_THREADS.store(threads, std::sync::atomic::Ordering::Relaxed);
}
static SOLVER_THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Extra worker threads running now, process-wide (nested parallel regions
/// share one budget of `solver_threads() − 1` extra threads).
static BUSY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Reserve up to `want` extra threads from the budget.
fn reserve(want: usize) -> usize {
    use std::sync::atomic::Ordering;
    let limit = solver_threads().saturating_sub(1);
    let mut busy = BUSY.load(Ordering::Relaxed);
    loop {
        let take = want.min(limit.saturating_sub(busy));
        if take == 0 {
            return 0;
        }
        match BUSY.compare_exchange_weak(busy, busy + take, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return take,
            Err(now) => busy = now,
        }
    }
}
struct Reserved(usize);
impl Drop for Reserved {
    fn drop(&mut self) {
        BUSY.fetch_sub(self.0, std::sync::atomic::Ordering::AcqRel);
    }
}
/// `work` over `0..len` split into contiguous ranges of at least
/// `minimum` items, run on the calling thread plus whatever extra threads
/// the budget has free; the results in range order. The first error in
/// range order is returned.
pub(crate) fn split_range<T: Send>(
    len: usize,
    minimum: usize,
    work: &(dyn Fn(std::ops::Range<usize>) -> Result<T> + Sync),
) -> Result<Vec<T>> {
    let wanted = (len / minimum.max(1)).saturating_sub(1);
    let extra = Reserved(if wanted == 0 { 0 } else { reserve(wanted) });
    let parts = extra.0 + 1;
    if parts == 1 {
        return Ok(vec![work(0..len)?]);
    }
    let bounds: Vec<usize> = (0..=parts).map(|k| k * len / parts).collect();
    let results: Vec<Result<T>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (1..parts)
            .map(|k| {
                let range = bounds[k]..bounds[k + 1];
                scope.spawn(move || work(range))
            })
            .collect();
        let mut results = vec![work(bounds[0]..bounds[1])];
        for handle in handles {
            results.push(
                handle
                    .join()
                    .unwrap_or_else(|_| Err("solver worker panicked".into())),
            );
        }
        results
    });
    drop(extra);
    results.into_iter().collect()
}
/// One independent piece of work for [`run_tasks`].
pub(crate) type Task<'a, T> = Box<dyn FnOnce() -> Result<T> + Send + 'a>;
/// Run independent `tasks` concurrently: each task after the first on its
/// own thread while the budget has room (the thread's slot is returned when
/// its task ends), the others in order on the calling thread; results in
/// task order.
pub(crate) fn run_tasks<T: Send>(tasks: Vec<Task<'_, T>>) -> Vec<Result<T>> {
    let count = tasks.len();
    let mut tasks: Vec<_> = tasks.into_iter().map(Some).collect();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (k, slot) in tasks.iter_mut().enumerate().skip(1) {
            if reserve(1) == 0 {
                break;
            }
            let guard = Reserved(1);
            let task = slot.take().expect("task taken once");
            handles.push((
                k,
                scope.spawn(move || {
                    let _guard = guard;
                    task()
                }),
            ));
        }
        let mut results: Vec<Option<Result<T>>> = (0..count).map(|_| None).collect();
        for (k, slot) in tasks.iter_mut().enumerate() {
            if let Some(task) = slot.take() {
                results[k] = Some(task());
            }
        }
        for (k, handle) in handles {
            results[k] = Some(
                handle
                    .join()
                    .unwrap_or_else(|_| Err("solver task panicked".into())),
            );
        }
        results
            .into_iter()
            .map(|r| r.expect("every task ran"))
            .collect()
    })
}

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
#[derive(Debug, Clone)]
pub struct Jump {
    pub intensity: f64,
    pub destination: State,
    pub wealth_change: f64,
}
#[derive(Debug, Clone)]
pub struct Flow {
    pub id: String,
    pub drift: Vec<f64>,
    /// Diagonal instantaneous covariance. Correlated factors must first be
    /// represented in a basis admitting a positive monotone stencil.
    pub variance: Vec<f64>,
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
    /// A model `base` whose generator data do not depend on the time and
    /// are this model's at every time up to a filter of the actions: at
    /// every (t, s), `viable(t, s, false)`, `boundary`, `exit_value` are
    /// base's, and `flows`, `batches` and `interventions` are base's (in
    /// base's order) with only those whose id [`InformationModel::admitted`]
    /// accepts at (t, s). The solver then evaluates base's generators once
    /// per solve instead of once per coefficient time. None (the default):
    /// the model is evaluated at every coefficient time.
    fn time_invariant_base(&self) -> Option<&(dyn InformationModel + Sync)> {
        None
    }
    /// Whether [`InformationModel::admitted`] refuses some action and
    /// whether it depends on the time (read with a time-invariant base).
    fn action_filter(&self) -> ActionFilter {
        ActionFilter::None
    }
    /// Whether the action `id` of the time-invariant base is an action of
    /// this model at (`time`, `state`) (see
    /// [`InformationModel::time_invariant_base`]).
    fn admitted(&self, _time: f64, _state: &State, _id: &str) -> Result<bool> {
        Ok(true)
    }
}
/// How a model's actions are filtered from its time-invariant base
/// ([`InformationModel::time_invariant_base`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActionFilter {
    /// Every action of the base.
    None,
    /// A filter that does not depend on the time.
    Static,
    /// A filter that depends on the time.
    Timed,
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
    /// A bound the solver cannot compute (statistical, structural, ...),
    /// declared by the release. Must be strictly positive: a declared zero is
    /// indistinguishable from an unknown written as zero.
    Declared {
        evidence_sha256: String,
        description: String,
    },
}
impl ErrorTerm {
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
            .filter_map(|(name, term)| term.is_none().then_some(name))
            .collect()
    }
    /// Known terms must be valid; unknown terms are allowed (they block new
    /// risk at decision time instead).
    pub fn validate(&self) -> Result<()> {
        for (name, term) in self.terms() {
            if let Some(term) = term {
                term.validate()
                    .map_err(|e| format!("invalid error certificate: {name}: {e}"))?;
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
    /// Sum of all terms: a bound on the error of one action value Q, or None
    /// when any term is unknown.
    pub fn total(&self) -> Option<f64> {
        let mut total = 0.0;
        for (_, term) in self.terms() {
            total += term.as_ref()?.money;
        }
        total.is_finite().then_some(total)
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
        let mut n = self.modes;
        for axis in &self.axes {
            if axis.len() < 2
                || axis.iter().any(|x| !x.is_finite())
                || axis.windows(2).any(|w| w[0] >= w[1])
            {
                return Err("invalid continuous-state mesh".into());
            }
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
        let coordinates = self
            .axes
            .iter()
            .map(|axis| {
                let value = axis[digit % axis.len()];
                digit /= axis.len();
                value
            })
            .collect();
        Ok(State {
            mode: index % self.modes,
            coordinates,
        })
    }
    /// Positive multilinear interpolation. No extrapolation or clipping.
    pub fn weights(&self, state: &State) -> Result<Vec<(usize, f64)>> {
        self.size()?;
        self.stencil(state)
    }
    /// [`Domain::weights`] on a mesh already validated by [`Domain::size`]
    /// (the solver validates it once per solve instead of once per query).
    fn stencil(&self, state: &State) -> Result<Vec<(usize, f64)>> {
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
            if !x.is_finite() || *x < axis[0] || *x > axis[axis.len() - 1] {
                return Err("continuous state outside value support".into());
            }
            let upper = axis.partition_point(|v| v < x);
            let (lo, hi, w) = if upper < axis.len() && axis[upper] == *x {
                (upper, upper, 0.0)
            } else {
                let lo = upper.checked_sub(1).ok_or("invalid interpolation cell")?;
                (lo, upper, (*x - axis[lo]) / (axis[upper] - axis[lo]))
            };
            let mut next = Vec::with_capacity(2 * stencil.len());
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
    /// [`Domain::stencil`] without allocating, on a rectangular mesh (no
    /// posterior axes, at most [`CORNER_AXES`] axes): the same (node,
    /// weight) pairs in the same order with the same products. `None` where
    /// it does not apply (use `stencil`).
    fn corners(&self, state: &State) -> Option<Result<Corners>> {
        if self.simplex_prefix > 0 || self.axes.len() > CORNER_AXES {
            return None;
        }
        if state.mode >= self.modes || state.coordinates.len() != self.axes.len() {
            return Some(Err("continuous state dimension mismatch".into()));
        }
        let mut corners = Corners {
            axes: self.axes.len(),
            options: [[(0, 0.0); 2]; CORNER_AXES],
            counts: [0; CORNER_AXES],
            choice: [0; CORNER_AXES],
            base: state.mode,
            done: false,
        };
        let mut stride = self.modes;
        let mut count = 1usize;
        for (d, (axis, x)) in self.axes.iter().zip(&state.coordinates).enumerate() {
            if !x.is_finite() || *x < axis[0] || *x > axis[axis.len() - 1] {
                return Some(Err("continuous state outside value support".into()));
            }
            let upper = axis.partition_point(|v| v < x);
            let (lo, hi, w) = if upper < axis.len() && axis[upper] == *x {
                (upper, upper, 0.0)
            } else {
                let Some(lo) = upper.checked_sub(1) else {
                    return Some(Err("invalid interpolation cell".into()));
                };
                (lo, upper, (*x - axis[lo]) / (axis[upper] - axis[lo]))
            };
            let mut k = 0;
            if w < 1.0 {
                corners.options[d][k] = (lo * stride, 1.0 - w);
                k += 1;
            }
            if w > 0.0 {
                corners.options[d][k] = (hi * stride, w);
                k += 1;
            }
            corners.counts[d] = k;
            count *= k;
            if count > self.maximum_nodes {
                return Some(Err("interpolation stencil capacity exceeded".into()));
            }
            stride *= axis.len();
        }
        corners.done = count == 0;
        Some(Ok(corners))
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
        let mut full_stride = self.modes;
        for _ in 0..d {
            full_stride = full_stride
                .checked_mul(cells + 1)
                .ok_or("simplex stride overflow")?;
        }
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
            let mut index = state.mode;
            let mut stride = self.modes;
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
                    index += vertex * stride;
                    stride *= cells + 1;
                }
            }
            if total != cells {
                if mass > sliver {
                    return Err("simplex interpolation vertex off the lattice".into());
                }
                dropped += mass;
                continue;
            }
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
        weighted(&self.stencil(state)?, values)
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
/// The generator rows of every flow by substep time (bits), with the
/// model's flow order there (see `ValueFunction::hold_on`).
#[derive(Default)]
struct HoldRows {
    at: std::collections::HashMap<u64, (std::collections::BTreeMap<String, Row>, Vec<String>)>,
}
/// Axes [`Domain::corners`] handles without allocating.
const CORNER_AXES: usize = 12;
/// The (node, weight) pairs of a rectangular stencil in `Domain::stencil`'s
/// order (first axis most significant), each weight the left-to-right
/// product of its axes' factors, as `stencil` forms it.
#[derive(Clone)]
struct Corners {
    axes: usize,
    /// Per axis, its one or two (index offset, factor) choices.
    options: [[(usize, f64); 2]; CORNER_AXES],
    counts: [usize; CORNER_AXES],
    /// The current choice per axis (an odometer, last axis fastest).
    choice: [usize; CORNER_AXES],
    base: usize,
    done: bool,
}
impl Iterator for Corners {
    type Item = (usize, f64);
    fn next(&mut self) -> Option<(usize, f64)> {
        if self.done {
            return None;
        }
        let mut index = self.base;
        let mut mass = 1.0;
        for d in 0..self.axes {
            let (offset, factor) = self.options[d][self.choice[d]];
            index += offset;
            mass *= factor;
        }
        // Advance the odometer.
        let mut d = self.axes;
        loop {
            if d == 0 {
                self.done = true;
                break;
            }
            d -= 1;
            self.choice[d] += 1;
            if self.choice[d] < self.counts[d] {
                break;
            }
            self.choice[d] = 0;
        }
        Some((index, mass))
    }
}
/// Σ values[i]·w over a stencil, in stencil order (what
/// [`Domain::interpolate`] computes once the stencil is known).
fn weighted(stencil: &[(usize, f64)], values: &[f64]) -> Result<f64> {
    finite(stencil.iter().map(|(i, w)| values[*i] * w).sum())
}
/// Whether every node of a stencil is supported (what `self_support`
/// computes once the stencil is known).
fn stencil_supported(stencil: &[(usize, f64)], supported: &[bool]) -> bool {
    stencil.iter().all(|(i, _)| supported[*i])
}
fn finite(x: f64) -> Result<f64> {
    if x.is_finite() {
        Ok(x)
    } else {
        Err("HJB-QVI arithmetic overflow".into())
    }
}
struct Row {
    id: String,
    rate: f64,
    reward: f64,
    destinations: Vec<(f64, State)>,
    /// The interpolation stencil of each destination, in the same order,
    /// as a span (start, length) of `weights` (`Domain::weights`; an error
    /// is kept, not raised, where the row itself does not validate the
    /// destination). One buffer per row instead of one vector per
    /// destination.
    spans: Vec<Result<(usize, usize)>>,
    weights: Vec<(usize, f64)>,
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
    validated: bool,
) -> Result<Row> {
    let cut = |d: usize| truncated.get(d).copied().unwrap_or(false);
    // `validated`: the caller has checked the mesh with `Domain::size`.
    // The stencil of a destination appended to `weights`, its span returned
    // (rectangular meshes without allocating, `Domain::corners`).
    let mut weights: Vec<(usize, f64)> = Vec::new();
    let mut spans: Vec<Result<(usize, usize)>> = Vec::new();
    let stencil = |state: &State, weights: &mut Vec<(usize, f64)>| -> Result<(usize, usize)> {
        if !validated {
            domain.size()?;
        }
        let start = weights.len();
        match domain.corners(state) {
            Some(corners) => weights.extend(corners?),
            None => weights.extend(domain.stencil(state)?),
        }
        Ok((start, weights.len() - start))
    };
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
            spans.push(Ok(stencil(&destination, &mut weights)?));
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
                    spans.push(stencil(&destination, &mut weights));
                    destinations.push((intensity, destination));
                }
                rate += intensity;
            }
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
            spans.push(Ok(stencil(&jump.destination, &mut weights)?));
            destinations.push((jump.intensity, jump.destination));
        }
    }
    if destinations.len() + exits.len() > capacity {
        return Err("generator stencil capacity exceeded".into());
    }
    Ok(Row {
        id: flow.id,
        rate: finite(rate)?,
        reward: finite(reward)?,
        destinations,
        spans,
        weights,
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
/// Bound on the probability of leaving the mesh through a truncated end
/// before the horizon, and the value amplitude it multiplies (see
/// [`exit_bound`]).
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
            if axis.drift_up == 0.0 && axis.drift_down == 0.0 && axis.variance == 0.0 {
                continue;
            }
            let Some(x) = state.coordinates.get(axis.axis).copied() else {
                return 1.0;
            };
            if axis.controlled || !x.is_finite() || x < axis.lower || x > axis.upper {
                return 1.0;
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
/// The truncation exit bound of `value` (a solution of `model`): `None`
/// when the model has no truncated axis. The generator bounds are maxima
/// over every viable mesh node, slice time and action (flows, scheduled
/// batches; an intervention that moves a truncated axis marks it
/// controlled), the amplitude spans the released values and the exit
/// values one end cell beyond every truncated end, and the probability is
/// the largest [`ExitBound::probability_at`] over the nodes and slice times,
/// capped at [`EXIT_PROBABILITY_LIMIT`]. The truncation error at a state x
/// with exit probability P_x is at most P_x × amplitude (the value with and
/// without the truncation differ only on paths that exit, by at most the
/// amplitude there); the budget term is `probability × amplitude`, valid
/// wherever P_x ≤ `probability` (`ErrorBudget::covers`).
pub fn exit_bound(
    model: &(impl InformationModel + Sync),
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
    // Every (slice after the terminal, node) pair, split across threads;
    // each range accumulates its own maxima, minima and flags, combined
    // exactly (max, min, and, or do not depend on the split).
    let pairs = (value.slices.len() - 1) * nodes.len();
    let template = axes.clone();
    let parts = split_range(pairs, PARALLEL_NODES, &|range| {
        let mut axes = template.clone();
        let mut low = f64::INFINITY;
        let mut high = f64::NEG_INFINITY;
        for k in range {
            let time = value.slices[1 + k / nodes.len()].time;
            let node = &nodes[k % nodes.len()];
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
                    let variance = flow.variance[axis.axis];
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
        Ok((axes, low, high))
    })?;
    for (part, part_low, part_high) in parts {
        low = low.min(part_low);
        high = high.max(part_high);
        for (axis, other) in axes.iter_mut().zip(part) {
            axis.drift_up = axis.drift_up.max(other.drift_up);
            axis.drift_down = axis.drift_down.max(other.drift_down);
            axis.variance = axis.variance.max(other.variance);
            axis.lower_sealed &= other.lower_sealed;
            axis.upper_sealed &= other.upper_sealed;
            axis.controlled |= other.controlled;
        }
    }
    let mut bound = ExitBound {
        end,
        amplitude: if high >= low { high - low } else { 0.0 },
        probability: 0.0,
        axes,
    };
    let bound_ref = &bound;
    let largest = split_range(pairs, PARALLEL_NODES, &|range| {
        let mut largest: f64 = 0.0;
        for k in range {
            let time = value.slices[1 + k / nodes.len()].time;
            largest = largest.max(bound_ref.probability_at(time, &nodes[k % nodes.len()]));
        }
        Ok(largest)
    })?
    .into_iter()
    .fold(0.0_f64, f64::max);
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
/// If `fixed_times` is `Some`, the solve still runs over the whole horizon
/// `[start, end]` from the terminal law at `end`, with the same CFL
/// subdivision, landing exactly on every fixed time; only the slices at the
/// fixed times are kept. This lets the restricted no-new-risk model share
/// the released model's exact slice times (`restricted_value` passes the
/// "same mesh" validation) with the released horizon, even when the
/// released value keeps only an early window of its slices.
pub fn solve(
    model: &(impl InformationModel + Sync),
    domain: &Domain,
    options: &Options,
    fixed_times: Option<&[f64]>,
) -> Result<ValueFunction> {
    solve_recording(model, domain, options, fixed_times, true)
}
/// [`solve`] without the policy: the same slice times, values and support,
/// every slice's `policy` empty. For comparison re-solves (the error
/// estimates read values only), which then neither build nor keep one
/// action name per node and slice.
pub fn solve_values(
    model: &(impl InformationModel + Sync),
    domain: &Domain,
    options: &Options,
    fixed_times: Option<&[f64]>,
) -> Result<ValueFunction> {
    solve_recording(model, domain, options, fixed_times, false)
}
/// Which slices of a solve its caller reads: the solve keeps only those
/// (and its first and last slice), and the values it keeps are the same
/// bits. A solve whose model has scheduled batches, or is not
/// time-invariant ([`InformationModel::time_invariant_base`]), keeps every
/// slice (a batch reads the slices up to its duration ahead).
#[derive(Debug, Clone, Copy)]
pub enum Keep<'a> {
    /// Every slice.
    All,
    /// The slices at or before `top` and the last one at or after it: the
    /// receding-horizon window (`Program::compile_value`) and what reads
    /// only times at or before `top`.
    Below(f64),
    /// What [`ValueFunction::value`] reads at the given times: the slices
    /// within a band around each and their neighbours.
    Around(&'a [f64]),
}
impl Keep<'_> {
    /// Whether a slice at `time` whose neighbours in the full sequence are
    /// at `upper` (later) and `lower` (earlier) is read.
    fn keeps(&self, time: f64, upper: f64, lower: f64, end: f64) -> bool {
        match self {
            Keep::All => true,
            Keep::Below(top) => time <= *top || lower < *top,
            Keep::Around(times) => times.iter().any(|&q| {
                // Far wider than the value lookup's clock tolerance
                // (8 ε max(|t|, |end|, 1)): every slice that lookup can
                // match, and the neighbours it interpolates between.
                let band = 1e-9 * q.abs().max(end.abs()).max(1.0);
                lower <= q + band && upper >= q - band
            }),
        }
    }
}
/// [`solve`] or [`solve_values`] keeping only the slices `keep` names (and
/// those at `fixed_times`, as there); with the times of every slice the
/// full solve would return (in slice order).
pub fn solve_keeping(
    model: &(impl InformationModel + Sync),
    domain: &Domain,
    options: &Options,
    fixed_times: Option<&[f64]>,
    record_policy: bool,
    keep: Keep<'_>,
) -> Result<(ValueFunction, Vec<f64>)> {
    solve_kept(model, domain, options, fixed_times, record_policy, keep)
}
fn solve_recording(
    model: &(impl InformationModel + Sync),
    domain: &Domain,
    options: &Options,
    fixed_times: Option<&[f64]>,
    record_policy: bool,
) -> Result<ValueFunction> {
    solve_kept(
        model,
        domain,
        options,
        fixed_times,
        record_policy,
        Keep::All,
    )
    .map(|(v, _)| v)
}
/// The slices a pruning solve has produced: the one not yet decided (its
/// lower neighbour unknown) and its upper neighbour, the fixed time to
/// match next, the first fixed-time error, and the times of every slice the
/// full solve returns.
struct Pruning<'a> {
    keep: Keep<'a>,
    end: f64,
    fixed: Option<&'a [f64]>,
    pending: Option<Slice>,
    upper: f64,
    first: bool,
    next_fixed: usize,
    fixed_error: Option<String>,
    times: Vec<f64>,
}
impl Pruning<'_> {
    /// Decide the pending slice now that its lower neighbour is at `lower`
    /// (−∞ for the last), into `kept`, and make `slice` the pending one.
    fn push(&mut self, slice: Option<Slice>, kept: &mut Vec<Slice>) {
        let lower = slice.as_ref().map_or(f64::NEG_INFINITY, |s| s.time);
        if let Some(previous) = self.pending.take() {
            let time = previous.time;
            // The fixed-time filter, run as the slices come (the same
            // test as the one after a full solve).
            let matched = match self.fixed {
                None => true,
                Some(times) => match times.get(self.next_fixed) {
                    None => false,
                    Some(_) if self.fixed_error.is_some() => false,
                    Some(&t) if (time - t).abs() < f64::EPSILON => {
                        self.next_fixed += 1;
                        true
                    }
                    Some(&t) if time > t => false,
                    Some(_) => {
                        self.fixed_error = Some("fixed solve time not on the solved grid".into());
                        false
                    }
                },
            };
            if matched {
                self.times.push(time);
            }
            let read = self.first
                || lower == f64::NEG_INFINITY
                || self.keep.keeps(time, self.upper, lower, self.end);
            if matched && read {
                kept.push(previous);
            }
            self.first = false;
            self.upper = time;
        }
        self.pending = slice;
    }
}
fn solve_kept(
    model: &(impl InformationModel + Sync),
    domain: &Domain,
    options: &Options,
    fixed_times: Option<&[f64]>,
    record_policy: bool,
    keep: Keep<'_>,
) -> Result<(ValueFunction, Vec<f64>)> {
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
    let mut closure_order: Vec<_> = (0..n).collect();
    closure_order.sort_by_key(|&i| ranks[i]);
    let mut output = ValueFunction {
        model_version: model.version()?,
        domain: domain.clone(),
        slices: Vec::new(),
        largest_exit_rate: 0.0,
        error: ErrorBudget::unknown(),
    };
    let mesh = Mesh {
        domain,
        states: &states,
        options,
        truncated: &truncated,
        record_policy,
        invariant: model
            .time_invariant_base()
            .map(|base| (base, model.action_filter())),
    };
    // The generators of every node at the last coefficient time asked (of
    // a time-invariant model: once per solve, its actions filtered at each
    // time): the step-size search and the Bellman step at the accepted
    // time read the same evaluation.
    let mut cache = StepCache::default();

    // Slice times: the physical-time CFL subdivision from `options.end`
    // down to `options.start`, landing on every required time (and every
    // fixed time), produced one step at a time as the backward solve
    // consumes it; consecutive times closer than ε are one time.
    let fixed: Option<Vec<f64>> = match fixed_times {
        Some(times) => {
            let mut t: Vec<f64> = times.to_vec();
            if t.iter().any(|x| !x.is_finite()) {
                return Err("fixed solve times must be finite".into());
            }
            t.sort_by(|a, b| b.total_cmp(a));
            if t.is_empty() || t[0] > options.end {
                return Err("fixed solve times must not exceed options.end".into());
            }
            if t.last().is_none() || t.last().unwrap() < &options.start {
                return Err("fixed solve times must not precede options.start".into());
            }
            t.dedup_by(|a, b| (*a - *b).abs() < f64::EPSILON);
            if t.len() < 2 {
                return Err("solve needs at least two time slices".into());
            }
            Some(t)
        }
        None => None,
    };
    let mut required = model.required_times()?;
    if let Some(times) = &fixed {
        required.extend(times.iter().copied());
    }
    required.retain(|t| *t > options.start && *t < options.end);
    required.sort_by(|a, b| b.total_cmp(a));
    // The last generated time and the last kept one.
    let mut generated = options.end;
    let mut kept = options.end;
    // Every Bellman step (CFL substeps included), against maximum_steps.
    let mut steps = 0usize;

    // The terminal slice at options.end.
    let terminal_support = states
        .iter()
        .map(|s| model.viable(options.end, s, true))
        .collect::<Result<Vec<_>>>()?;
    let terminal = states
        .iter()
        .zip(&terminal_support)
        .map(|(s, valid)| {
            if *valid {
                finite(model.terminal(options.end, s)?)
            } else {
                Ok(0.0)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let terminal = Slice {
        time: options.end,
        value: terminal,
        supported: terminal_support,
        policy: if record_policy {
            vec![Choice::Terminal; n]
        } else {
            Vec::new()
        },
    };
    // Pruning: only where no batch reads slices ahead, which a
    // time-invariant model's generators show before the first step.
    let mut pruning = None;
    if mesh.invariant.is_some() && (fixed.is_some() || !matches!(keep, Keep::All)) {
        mesh.base(model, &mut cache, options.end)?;
        let batches = cache.generators.as_ref().is_some_and(|g| {
            g.nodes.iter().any(
                |node| matches!(node, NodeGenerator::Inside { batches, .. } if !batches.is_empty()),
            )
        });
        if !batches {
            pruning = Some(Pruning {
                keep,
                end: options.end,
                fixed: fixed.as_deref(),
                pending: None,
                upper: f64::INFINITY,
                first: true,
                next_fixed: 0,
                fixed_error: None,
                times: Vec::new(),
            });
        }
    }
    // Every slice produced (the terminal one included).
    let mut produced = 1usize;
    match &mut pruning {
        Some(pruning) => pruning.push(Some(terminal), &mut output.slices),
        None => output.slices.push(terminal),
    }
    loop {
        let mut next = None;
        while generated > options.start {
            // The next required time below `generated`, landed on exactly.
            let target = required
                .iter()
                .copied()
                .find(|t| *t < generated)
                .unwrap_or(f64::NEG_INFINITY);
            let dt = options
                .time_step
                .min(generated - options.start)
                .min(generated - target);
            let (_, at) = mesh.cfl_step(model, &mut cache, generated, target, dt)?;
            generated = at;
            if (at - kept).abs() < f64::EPSILON {
                continue;
            }
            next = Some(at);
            break;
        }
        let Some(start_time) = next else {
            break;
        };
        let end_time = kept;
        kept = start_time;
        // Backward Bellman steps from end_time down to start_time. The grid
        // step passes the CFL test at start_time, so this is one step except
        // where rounding of end_time − start_time fails it; then each
        // substep starts from the previous substep's values.
        let mut time = end_time;
        let mut substep: Option<Slice> = None;
        while time > start_time {
            steps += 1;
            if steps > options.maximum_steps {
                return Err("HJB-QVI time capacity exceeded".into());
            }
            let remaining = time - start_time;
            let dt = options.time_step.min(remaining);
            let (dt, at) = mesh.cfl_step(model, &mut cache, time, start_time, dt)?;
            output.largest_exit_rate = output.largest_exit_rate.max(cache.active()?.largest_exit);
            let previous = match (&substep, &pruning) {
                (Some(slice), _) => slice,
                (None, Some(pruning)) => {
                    pruning.pending.as_ref().ok_or("missing terminal slice")?
                }
                (None, None) => output.slices.last().ok_or("missing terminal slice")?,
            };
            let (values, supported, policy) = mesh.bellman(
                model,
                &output,
                &cache,
                previous,
                &ranks,
                &closure_order,
                at,
                dt,
            )?;
            time = at;
            let slice = Slice {
                time,
                value: values,
                supported,
                policy,
            };
            if (time - start_time).abs() < f64::EPSILON {
                produced += 1;
                match &mut pruning {
                    Some(pruning) => pruning.push(Some(slice), &mut output.slices),
                    None => output.slices.push(slice),
                }
                substep = None;
            } else {
                substep = Some(slice);
            }
        }
    }
    if let Some(mut pruning) = pruning {
        pruning.push(None, &mut output.slices);
        if produced < 2 {
            return Err("solve needs at least two time slices".into());
        }
        if let Some(error) = pruning.fixed_error {
            return Err(error);
        }
        if fixed.as_ref().is_some_and(|t| pruning.next_fixed < t.len()) {
            return Err("fixed solve time not on the solved grid".into());
        }
        return Ok((output, pruning.times));
    }
    if output.slices.len() < 2 {
        return Err("solve needs at least two time slices".into());
    }
    if let Some(times) = &fixed {
        // Keep the slices at the fixed times, each of which the grid landed
        // on (a fixed time at options.end is the terminal slice).
        let mut slices = Vec::with_capacity(times.len());
        let mut found = std::mem::take(&mut output.slices).into_iter().peekable();
        for &t in times {
            loop {
                match found.next() {
                    Some(slice) if (slice.time - t).abs() < f64::EPSILON => {
                        slices.push(slice);
                        break;
                    }
                    Some(slice) if slice.time > t => continue,
                    _ => return Err("fixed solve time not on the solved grid".into()),
                }
            }
        }
        output.slices = slices;
    }
    let times = output.slices.iter().map(|s| s.time).collect();
    Ok((output, times))
}
/// Nodes per parallel chunk at least (smaller meshes run on one thread).
const PARALLEL_NODES: usize = 128;
/// What one solve shares across its steps.
struct Mesh<'a> {
    domain: &'a Domain,
    states: &'a [State],
    options: &'a Options,
    truncated: &'a [bool],
    /// Whether slices carry the policy (see [`solve_values`]).
    record_policy: bool,
    /// The model's time-invariant base and how its actions are filtered
    /// ([`InformationModel::time_invariant_base`]): None re-evaluates the
    /// model itself at every coefficient time.
    invariant: Option<(&'a (dyn InformationModel + Sync), ActionFilter)>,
}
/// One outcome of a same-time intervention: (probability, reward, stencil
/// of the destination; None outside the value support).
type ImpulseOutcome = (f64, f64, Option<Vec<(usize, f64)>>);
/// One intervention of a node: its id, its outcome count and its outcomes
/// (an outcome error kept, raised only where the intervention is an
/// action of the step, as the per-step evaluation raised it).
struct Impulse {
    id: String,
    count: usize,
    outcomes: Result<Vec<ImpulseOutcome>>,
}
/// One continuous flow of a node: its id, its generator row (None where
/// the operator is not supported there, as for the step-size rule) and the
/// model's exit value of each of the row's exits (kept, raised where used).
struct FlowRow {
    id: String,
    row: Option<Row>,
    exit_values: Vec<Result<Option<f64>>>,
}
/// One node's generator data (every action of the model, before a filter).
enum NodeGenerator {
    /// Not viable at that time: no value, no action.
    Outside,
    /// The model's boundary value there.
    Boundary(f64),
    Inside {
        flows: Vec<FlowRow>,
        batches: Vec<BatchAction>,
        /// The node's interventions (an error of the model's list kept).
        interventions: Result<Vec<Impulse>>,
    },
}
/// Which actions of a node are actions at a coefficient time (filtered
/// models): one flag per flow, batch and intervention of its generator.
#[derive(Default)]
struct Mask {
    flows: Vec<bool>,
    batches: Vec<bool>,
    interventions: Vec<bool>,
}
/// Every node's generator data: of the model at time `at` (bits), or of
/// its time-invariant base (`at` None), with the masks of a static filter.
struct Generators {
    at: Option<u64>,
    nodes: Vec<NodeGenerator>,
    /// The step-size data and masks when they do not depend on the time:
    /// unfiltered, or a static filter.
    fixed: Option<Active>,
    /// Whether the action-domain checks of `fixed` passed (flows and
    /// batches, interventions).
    checked: std::sync::atomic::AtomicBool,
    checked_interventions: std::sync::atomic::AtomicBool,
}
/// The actions of every node at a coefficient time: their masks (None:
/// every action of the generator) and the largest total rate, the largest
/// exit rate and the shortest scheduled batch of the step-size rule.
struct Active {
    at: u64,
    masks: Option<Vec<Mask>>,
    maximum: f64,
    /// The largest total rate of moves out through a truncated end.
    largest_exit: f64,
    minimum_batch: f64,
}
/// What the step-size search and the Bellman step read at a coefficient
/// time: the generators and, where they depend on the time, the actions.
#[derive(Default)]
struct StepCache {
    generators: Option<Generators>,
    active: Option<Active>,
}
impl StepCache {
    fn active(&self) -> Result<&Active> {
        let generators = self
            .generators
            .as_ref()
            .ok_or("missing generator evaluation")?;
        generators
            .fixed
            .as_ref()
            .or(self.active.as_ref())
            .ok_or_else(|| "missing generator evaluation".into())
    }
}
impl Mask {
    fn flow(masks: &Option<Vec<Mask>>, node: usize, k: usize) -> bool {
        masks.as_ref().is_none_or(|m| m[node].flows[k])
    }
    fn batch(masks: &Option<Vec<Mask>>, node: usize, k: usize) -> bool {
        masks.as_ref().is_none_or(|m| m[node].batches[k])
    }
    fn intervention(masks: &Option<Vec<Mask>>, node: usize, k: usize) -> bool {
        masks.as_ref().is_none_or(|m| m[node].interventions[k])
    }
}
impl Mesh<'_> {
    /// The generator data of every node of `model` at `at`, in node order;
    /// a row error is an error (as the step-size rule always required).
    fn generators(
        &self,
        model: &(dyn InformationModel + Sync),
        at: f64,
    ) -> Result<Vec<NodeGenerator>> {
        let parts = split_range(self.states.len(), PARALLEL_NODES, &|range| {
            let mut nodes = Vec::with_capacity(range.len());
            for state in &self.states[range] {
                if !model.viable(at, state, false)? {
                    nodes.push(NodeGenerator::Outside);
                    continue;
                }
                if let Some(value) = model.boundary(at, state)? {
                    nodes.push(NodeGenerator::Boundary(value));
                    continue;
                }
                let found = model.flows(at, state)?;
                let mut flows = Vec::with_capacity(found.len());
                for flow in found {
                    let id = flow.id.clone();
                    // A flow whose generator is not supported here (for
                    // example outward motion at an untruncated end) is not
                    // an action at this node, in the step-size rule as in
                    // the Bellman step.
                    let mut row = match row(
                        self.domain,
                        state,
                        flow,
                        self.options.maximum_branches,
                        self.truncated,
                        true,
                    ) {
                        Ok(row) => row,
                        Err(error) if unsupported_operator(&error) => {
                            flows.push(FlowRow {
                                id,
                                row: None,
                                exit_values: Vec::new(),
                            });
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    // Exits through a truncated end carry the model's exit
                    // value at the coefficient time.
                    let exit_values = row
                        .exits
                        .iter()
                        .map(|(_, destination)| model.exit_value(at, destination))
                        .collect();
                    // The Bellman step reads the destinations' stencils
                    // and the exit values only: coordinates are freed here.
                    for (_, destination) in &mut row.destinations {
                        destination.coordinates = Vec::new();
                    }
                    for (_, destination) in &mut row.exits {
                        destination.coordinates = Vec::new();
                    }
                    flows.push(FlowRow {
                        id,
                        row: Some(row),
                        exit_values,
                    });
                }
                let batches = model.batches(at, state)?;
                let interventions = self.impulses(model, at, state);
                nodes.push(NodeGenerator::Inside {
                    flows,
                    batches,
                    interventions,
                });
            }
            Ok(nodes)
        })?;
        Ok(parts.into_iter().flatten().collect())
    }
    /// The interventions of `model` at (`at`, `state`) with their outcomes'
    /// stencils. They do not depend on the values.
    fn impulses(
        &self,
        model: &(dyn InformationModel + Sync),
        at: f64,
        state: &State,
    ) -> Result<Vec<Impulse>> {
        let interventions = model.interventions(at, state)?;
        Ok(interventions
            .into_iter()
            .map(|intervention| {
                let count = intervention.outcomes.len();
                let outcomes = intervention
                    .outcomes
                    .into_iter()
                    .map(|(probability, destination, reward)| {
                        if !probability.is_finite() || probability <= 0.0 || !reward.is_finite() {
                            return Err("invalid intervention outcome".to_string());
                        }
                        // An outcome outside the value support (a post
                        // behind the touch from the top of the edge axis)
                        // makes its intervention no action at this node,
                        // as an unsupported flow is not in the step-size
                        // rule.
                        let stencil = match self.domain.stencil(&destination) {
                            Ok(stencil) => Some(stencil),
                            Err(e) if *e == *"continuous state outside value support" => None,
                            Err(e) => return Err(e),
                        };
                        Ok((probability, reward, stencil))
                    })
                    .collect::<Result<Vec<_>>>();
                Impulse {
                    id: intervention.id,
                    count,
                    outcomes,
                }
            })
            .collect())
    }
    /// The masks of `filter` at `at` (None: no filter) and the step-size
    /// data of the actions they keep.
    fn activate(
        &self,
        model: &(impl InformationModel + Sync),
        nodes: &[NodeGenerator],
        filter: bool,
        at: f64,
    ) -> Result<Active> {
        let parts = split_range(nodes.len(), PARALLEL_NODES, &|range| {
            let mut masks = Vec::with_capacity(if filter { range.len() } else { 0 });
            let mut maximum: f64 = 0.0;
            let mut largest_exit: f64 = 0.0;
            let mut minimum_batch = f64::INFINITY;
            for i in range {
                let NodeGenerator::Inside {
                    flows,
                    batches,
                    interventions,
                } = &nodes[i]
                else {
                    if filter {
                        masks.push(Mask::default());
                    }
                    continue;
                };
                let state = &self.states[i];
                let mut mask = Mask::default();
                for flow in flows {
                    let kept = !filter || model.admitted(at, state, &flow.id)?;
                    if filter {
                        mask.flows.push(kept);
                    }
                    if let (true, Some(row)) = (kept, &flow.row) {
                        maximum = maximum.max(row.rate);
                        largest_exit = largest_exit.max(row.exits.iter().map(|(r, _)| r).sum());
                    }
                }
                for batch in batches {
                    let kept = !filter || model.admitted(at, state, &batch.id)?;
                    if filter {
                        mask.batches.push(kept);
                    }
                    if kept {
                        minimum_batch = minimum_batch.min(batch.duration);
                    }
                }
                if filter {
                    // The model's list error is raised by the Bellman step
                    // (an unfiltered list error is an error whatever the
                    // filter keeps).
                    if let Ok(interventions) = interventions {
                        for intervention in interventions {
                            mask.interventions
                                .push(model.admitted(at, state, &intervention.id)?);
                        }
                    }
                    masks.push(mask);
                }
            }
            Ok((masks, maximum, largest_exit, minimum_batch))
        })?;
        // max and min are exact, so the split does not change them.
        let mut masks = Vec::with_capacity(if filter { nodes.len() } else { 0 });
        let mut maximum: f64 = 0.0;
        let mut largest_exit: f64 = 0.0;
        let mut minimum_batch = f64::INFINITY;
        for (part, part_maximum, part_exit, part_minimum) in parts {
            masks.extend(part);
            maximum = maximum.max(part_maximum);
            largest_exit = largest_exit.max(part_exit);
            minimum_batch = minimum_batch.min(part_minimum);
        }
        Ok(Active {
            at: at.to_bits(),
            masks: filter.then_some(masks),
            maximum,
            largest_exit,
            minimum_batch,
        })
    }
    /// Make `cache` hold the generators and actions at `at`: a
    /// time-invariant model's base is evaluated once per solve (and a
    /// static filter's masks with it), a timed filter's masks at each time,
    /// any other model at each time.
    fn evaluate(
        &self,
        model: &(impl InformationModel + Sync),
        cache: &mut StepCache,
        at: f64,
    ) -> Result<()> {
        match self.invariant {
            Some((_, filter)) => {
                self.base(model, cache, at)?;
                if filter == ActionFilter::Timed
                    && cache.active.as_ref().is_none_or(|a| a.at != at.to_bits())
                {
                    cache.active = None;
                    let nodes = &cache
                        .generators
                        .as_ref()
                        .ok_or("missing generator evaluation")?
                        .nodes;
                    cache.active = Some(self.activate(model, nodes, true, at)?);
                }
            }
            None => {
                if cache
                    .generators
                    .as_ref()
                    .is_none_or(|g| g.at != Some(at.to_bits()))
                {
                    // Free the previous evaluation before building the next.
                    cache.generators = None;
                    let nodes = self.generators(model, at)?;
                    let fixed = self.activate(model, &nodes, false, at)?;
                    cache.generators = Some(Generators {
                        at: Some(at.to_bits()),
                        nodes,
                        fixed: Some(fixed),
                        checked: false.into(),
                        checked_interventions: false.into(),
                    });
                }
            }
        }
        Ok(())
    }
    /// Make `cache` hold the generators of the time-invariant base
    /// (evaluated at `at` the first time), with a static filter's masks.
    fn base(
        &self,
        model: &(impl InformationModel + Sync),
        cache: &mut StepCache,
        at: f64,
    ) -> Result<()> {
        let Some((base, filter)) = self.invariant else {
            return Err("no time-invariant base".into());
        };
        if cache.generators.is_none() {
            let nodes = self.generators(base, at)?;
            let fixed = match filter {
                ActionFilter::Timed => None,
                _ => Some(self.activate(model, &nodes, filter == ActionFilter::Static, at)?),
            };
            cache.generators = Some(Generators {
                at: None,
                nodes,
                fixed,
                checked: false.into(),
                checked_interventions: false.into(),
            });
        }
        Ok(())
    }
    /// The step from `time` towards `target` (landed on exactly): starting
    /// from `dt`, shortened to the shortest scheduled batch and halved
    /// until the CFL condition holds at the step's earlier end. Returns
    /// (dt, earlier end); `cache` then holds the generators at that end.
    fn cfl_step(
        &self,
        model: &(impl InformationModel + Sync),
        cache: &mut StepCache,
        time: f64,
        target: f64,
        mut dt: f64,
    ) -> Result<(f64, f64)> {
        let earlier = |dt: f64| {
            if dt >= time - target {
                target
            } else {
                time - dt
            }
        };
        loop {
            let at = earlier(dt);
            self.evaluate(model, cache, at)?;
            let active = cache.active()?;
            let (maximum, minimum_batch) = (active.maximum, active.minimum_batch);
            if minimum_batch < dt {
                dt = minimum_batch;
                if dt <= 0.0 || time - dt == time {
                    return Err("scheduled Bellman step underflow".into());
                }
                continue;
            }
            if maximum * dt <= self.options.cfl {
                return Ok((dt, at));
            }
            dt = (dt * 0.5).min(self.options.cfl / maximum);
            if dt <= 0.0 || time - dt == time {
                return Err("HJB-QVI CFL step underflow".into());
            }
        }
    }
    /// The action-domain checks of every node's actions, in node order.
    fn check_domain(&self, nodes: &[NodeGenerator], masks: &Option<Vec<Mask>>) -> Result<()> {
        let options = self.options;
        for (i, node) in nodes.iter().enumerate() {
            let NodeGenerator::Inside { flows, batches, .. } = node else {
                if let NodeGenerator::Boundary(value) = node {
                    finite(*value)?;
                }
                continue;
            };
            let admitted = (0..flows.len())
                .filter(|&k| Mask::flow(masks, i, k))
                .count();
            if admitted > options.maximum_actions {
                return Err("excessive HJB action domain".into());
            }
            let mut ids = std::collections::BTreeSet::new();
            let mut rows = 0;
            for (k, flow) in flows.iter().enumerate() {
                if flow.row.is_none() || !Mask::flow(masks, i, k) {
                    continue;
                }
                rows += 1;
                if !ids.insert(flow.id.as_str()) {
                    return Err("duplicate HJB action identity".into());
                }
            }
            let kept = (0..batches.len())
                .filter(|&k| Mask::batch(masks, i, k))
                .count();
            if kept + rows > options.maximum_actions {
                return Err("excessive joint Bellman action domain".into());
            }
            for (k, batch) in batches.iter().enumerate() {
                if !Mask::batch(masks, i, k) {
                    continue;
                }
                if batch.id.is_empty()
                    || !ids.insert(batch.id.as_str())
                    || !batch.duration.is_finite()
                    || batch.duration <= 0.0
                    || batch.outcomes.len() > options.maximum_branches
                {
                    return Err("invalid scheduled action domain".into());
                }
            }
        }
        Ok(())
    }
    /// One explicit Bellman step of length `dt` at coefficient time `at`
    /// from `previous_slice`, then the same-time impulse closure in
    /// increasing resource rank: (values, support, policy).
    #[allow(clippy::too_many_arguments)]
    fn bellman(
        &self,
        model: &(impl InformationModel + Sync),
        output: &ValueFunction,
        cache: &StepCache,
        previous_slice: &Slice,
        ranks: &[u64],
        closure_order: &[usize],
        at: f64,
        dt: f64,
    ) -> Result<(Vec<f64>, Vec<bool>, Vec<Choice>)> {
        let n = self.states.len();
        let options = self.options;
        let previous = &previous_slice.value;
        let generators = cache
            .generators
            .as_ref()
            .ok_or("missing generator evaluation")?;
        let nodes = &generators.nodes;
        let active = cache.active()?;
        let masks = &active.masks;
        let mut values = vec![f64::NEG_INFINITY; n];
        let mut supported = vec![false; n];
        let mut policy = vec![Choice::Boundary; n];
        // The action-domain checks of every node first, in node order (once
        // per solve where the actions do not depend on the time).
        let fixed = generators.fixed.is_some() && generators.at.is_none();
        if !fixed
            || !generators
                .checked
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.check_domain(nodes, masks)?;
            generators
                .checked
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // Continuous flows, then scheduled batches, of each node: a node's
        // candidates read only the previous slice and its own row.
        let waits = split_range(n, PARALLEL_NODES, &|range| {
            let mut result = Vec::with_capacity(range.len());
            for i in range {
                let mut best = (f64::NEG_INFINITY, false, Choice::Boundary);
                let (flows, batches) = match &nodes[i] {
                    NodeGenerator::Outside => {
                        result.push(best);
                        continue;
                    }
                    NodeGenerator::Boundary(value) => {
                        result.push((*value, true, Choice::Boundary));
                        continue;
                    }
                    NodeGenerator::Inside { flows, batches, .. } => (flows, batches),
                };
                for (k, flow) in flows.iter().enumerate() {
                    let Some(row) = &flow.row else {
                        continue;
                    };
                    if !Mask::flow(masks, i, k) {
                        continue;
                    }
                    if !previous_slice.supported[i]
                        || row.spans.iter().any(|span| {
                            span.as_ref().is_ok_and(|&(a, l)| {
                                !stencil_supported(
                                    &row.weights[a..a + l],
                                    &previous_slice.supported,
                                )
                            })
                        })
                    {
                        continue;
                    }
                    let mut value = (1.0 - dt * row.rate) * previous[i] + dt * row.reward;
                    for ((rate, _), span) in row.destinations.iter().zip(&row.spans) {
                        let &(a, l) = span.as_ref().map_err(Clone::clone)?;
                        value += dt * rate * weighted(&row.weights[a..a + l], previous)?;
                    }
                    // Exits through a truncated end carry the model's exit
                    // value at the step's earlier end (the coefficient time).
                    let mut exits_known = true;
                    for ((rate, _), exit) in row.exits.iter().zip(&flow.exit_values) {
                        match exit.as_ref().map_err(Clone::clone)? {
                            Some(exit) => value += dt * rate * finite(*exit)?,
                            None => exits_known = false,
                        }
                    }
                    if !exits_known {
                        continue;
                    }
                    finite(value)?;
                    if value > best.0 {
                        best = (value, true, self.choice(|| Choice::Wait(row.id.clone())));
                    }
                }
                for (k, batch) in batches.iter().enumerate() {
                    if !Mask::batch(masks, i, k) {
                        continue;
                    }
                    if let Some(value) = output.batch_value(model, at, batch)?
                        && (!best.1 || value > best.0)
                    {
                        best = (value, true, self.choice(|| Choice::Wait(batch.id.clone())));
                    }
                }
                result.push(best);
            }
            Ok(result)
        })?;
        for (i, (value, support, choice)) in waits.into_iter().flatten().enumerate() {
            values[i] = value;
            supported[i] = support;
            policy[i] = choice;
        }
        // Same-time interventions in increasing resource rank: the
        // interventions and their destinations' stencils do not depend on
        // the values (evaluated with the generators); the action-domain
        // checks of the step's interventions first, in node order (once per
        // solve where the actions do not depend on the time), then the
        // closure in rank order, with the same arithmetic in the same order.
        let check = !fixed
            || !generators
                .checked_interventions
                .load(std::sync::atomic::Ordering::Relaxed);
        for (i, node) in nodes.iter().enumerate().filter(|_| check) {
            let NodeGenerator::Inside { interventions, .. } = node else {
                continue;
            };
            let interventions = interventions.as_ref().map_err(Clone::clone)?;
            let admitted = (0..interventions.len())
                .filter(|&k| Mask::intervention(masks, i, k))
                .count();
            if admitted > options.maximum_actions {
                return Err("intervention action capacity exceeded".into());
            }
            let mut ids = std::collections::BTreeSet::new();
            for (k, intervention) in interventions.iter().enumerate() {
                if !Mask::intervention(masks, i, k) {
                    continue;
                }
                if intervention.id.is_empty()
                    || !ids.insert(intervention.id.as_str())
                    || intervention.count == 0
                    || intervention.count > options.maximum_branches
                {
                    return Err("invalid intervention domain".into());
                }
                intervention.outcomes.as_ref().map_err(Clone::clone)?;
            }
        }
        generators
            .checked_interventions
            .store(true, std::sync::atomic::Ordering::Relaxed);
        for &i in closure_order {
            let NodeGenerator::Inside { interventions, .. } = &nodes[i] else {
                continue;
            };
            let interventions = interventions.as_ref().map_err(Clone::clone)?;
            for (k, intervention) in interventions.iter().enumerate() {
                if !Mask::intervention(masks, i, k) {
                    continue;
                }
                let outcomes = intervention.outcomes.as_ref().map_err(Clone::clone)?;
                let mut mass = 0.0;
                let mut value = 0.0;
                let mut supported_outcomes = true;
                for (probability, reward, stencil) in outcomes {
                    let Some(stencil) = stencil else {
                        mass += probability;
                        supported_outcomes = false;
                        continue;
                    };
                    if stencil.iter().any(|(j, _)| ranks[*j] >= ranks[i]) {
                        return Err(
                            "instantaneous control cycle or missing resource-state augmentation"
                                .into(),
                        );
                    }
                    mass += probability;
                    if !stencil_supported(stencil, &supported) {
                        supported_outcomes = false;
                        continue;
                    }
                    value += probability * (reward + weighted(stencil, &values)?);
                }
                if !mass.is_finite() || (mass - 1.0).abs() > 1e-12 {
                    return Err("intervention law is not normalized".into());
                }
                if !supported_outcomes {
                    continue;
                }
                finite(value)?;
                if value > values[i] {
                    values[i] = value;
                    supported[i] = true;
                    policy[i] = self.choice(|| Choice::Intervene(intervention.id.clone()));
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
        if !self.record_policy {
            policy = Vec::new();
        }
        Ok((values, supported, policy))
    }
    /// The policy entry `make` builds, or a placeholder (never stored) when
    /// the solve records no policy.
    fn choice(&self, make: impl FnOnce() -> Choice) -> Choice {
        if self.record_policy {
            make()
        } else {
            Choice::Boundary
        }
    }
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
            return Err("time outside value support".into());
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
            // `self_support` then `Domain::interpolate`, with one stencil.
            let n = self.domain.size()?;
            if slice.supported.len() != n {
                return Err("viability mask dimension mismatch".into());
            }
            if let Some(corners) = self.domain.corners(state) {
                let corners = corners?;
                if !corners.clone().all(|(i, _)| slice.supported[i]) {
                    return Err("state outside risk-feasible value support".into());
                }
                if slice.value.len() != n {
                    return Err("value mesh dimension mismatch".into());
                }
                return finite(corners.map(|(i, w)| slice.value[i] * w).sum());
            }
            let stencil = self.domain.stencil(state)?;
            if !stencil_supported(&stencil, &slice.supported) {
                return Err("state outside risk-feasible value support".into());
            }
            if slice.value.len() != n {
                return Err("value mesh dimension mismatch".into());
            }
            return weighted(&stencil, &slice.value);
        }
        let after = self.slices.partition_point(|s| s.time > time);
        if after >= 1 && after < self.slices.len() {
            let pair = &self.slices[after - 1..=after];
            if pair[0].time > time && time > pair[1].time {
                let n = self.domain.size()?;
                if pair.iter().any(|s| s.supported.len() != n) {
                    return Err("viability mask dimension mismatch".into());
                }
                let w = (time - pair[1].time) / (pair[0].time - pair[1].time);
                if let Some(corners) = self.domain.corners(state) {
                    let corners = corners?;
                    if !corners
                        .clone()
                        .all(|(i, _)| pair[0].supported[i] && pair[1].supported[i])
                    {
                        return Err("time interpolation crosses infeasible value support".into());
                    }
                    if pair.iter().any(|s| s.value.len() != n) {
                        return Err("value mesh dimension mismatch".into());
                    }
                    let at =
                        |values: &[f64]| finite(corners.clone().map(|(i, w)| values[i] * w).sum());
                    return finite(w * at(&pair[0].value)? + (1.0 - w) * at(&pair[1].value)?);
                }
                let stencil = self.domain.stencil(state)?;
                if !stencil_supported(&stencil, &pair[0].supported)
                    || !stencil_supported(&stencil, &pair[1].supported)
                {
                    return Err("time interpolation crosses infeasible value support".into());
                }
                if pair.iter().any(|s| s.value.len() != n) {
                    return Err("value mesh dimension mismatch".into());
                }
                return finite(
                    w * weighted(&stencil, &pair[0].value)?
                        + (1.0 - w) * weighted(&stencil, &pair[1].value)?,
                );
            }
        }
        Err("missing time interpolation cell".into())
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
    /// Bound B_V + B_W on |Â − A| used by the gate (value budget plus the
    /// restricted value's budget, in money); `None` when either is
    /// unknown. Numerical terms are estimates (see `ErrorBudget`).
    pub epsilon_a: Option<f64>,
    /// One-step residual ρ = T(t, x) − max_b Q̂_T(t, x, b) of the ranking
    /// table T (Û, else Ŵ, else V̂) at the decided state: what the greedy
    /// policy loses against T at this review (see
    /// `ValueFunction::decide`). `None` where T has no support or no bound
    /// B_V + B_W is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residual: Option<f64>,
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
                Err(e) if e.contains("value support") => supported = false,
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
        let grid = self.hold_grid(time, until, split)?;
        let mut rows = HoldRows::default();
        let center = self.hold_center(version, state, until)?;
        self.hold_on(model, version, state, &grid, &mut rows, center)
    }
    /// The substep times of `hold_values` over (time, until): `time`, the
    /// slice times strictly inside, `until`; with `split`, every substep
    /// halved at its midpoint.
    fn hold_grid(&self, time: f64, until: f64, split: bool) -> Result<Vec<f64>> {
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
        Ok(grid)
    }
    /// V̂(until, state), `None` outside the released support.
    fn hold_center(&self, version: &str, state: &State, until: f64) -> Result<Option<f64>> {
        match self.value(until, state, version) {
            Ok(v) => Ok(Some(v)),
            Err(error) if error.contains("value support") => Ok(None),
            Err(error) => Err(error),
        }
    }
    /// The hold values on `grid` (see `hold_values`), with the generator
    /// rows of every flow at each substep's earlier end taken from `rows`
    /// (computed there once per time, so that a coarse and a split grid
    /// share the rows of their common times).
    fn hold_on(
        &self,
        model: &impl InformationModel,
        version: &str,
        state: &State,
        grid: &[f64],
        rows: &mut HoldRows,
        center: Option<f64>,
    ) -> Result<Vec<(String, Option<f64>)>> {
        let supported = |value: Result<f64>| -> Result<Option<f64>> {
            match value {
                Ok(v) => Ok(Some(v)),
                Err(error) if error.contains("value support") => Ok(None),
                Err(error) => Err(error),
            }
        };
        let truncated = truncation_mask(model, &self.domain)?;
        for &at in &grid[..grid.len() - 1] {
            if rows.at.contains_key(&at.to_bits()) {
                continue;
            }
            let mut map = std::collections::BTreeMap::new();
            let mut order = Vec::new();
            for flow in model.flows(at, state)? {
                match row(
                    &self.domain,
                    state,
                    flow,
                    self.domain.maximum_nodes,
                    &truncated,
                    false,
                ) {
                    Ok(r) => {
                        order.push(r.id.clone());
                        map.insert(r.id.clone(), r);
                    }
                    Err(error) if unsupported_operator(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            rows.at.insert(at.to_bits(), (map, order));
        }
        let row_at = |k: usize| &rows.at[&grid[k].to_bits()];
        // Candidate order is the model's flow order at `time` (it breaks
        // ties between non-baseline candidates).
        let order = &row_at(0).1;
        let mut result = Vec::new();
        for id in order {
            let mut hold = center;
            for k in (0..grid.len() - 1).rev() {
                let Some(h_next) = hold else { break };
                let Some(r) = row_at(k).0.get(id) else {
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
        model: &(impl InformationModel + Sync),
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
            // Nodes split across threads; max and count do not depend on
            // the split.
            let parts = split_range(nodes.len(), PARALLEL_NODES, &|range| {
                let mut largest: f64 = 0.0;
                let mut compared = 0;
                for state in &nodes[range] {
                    if !model.viable(time, state, false)? || model.boundary(time, state)?.is_some()
                    {
                        continue;
                    }
                    match self.value(time, state, &version) {
                        Ok(_) => {}
                        Err(error) if error.contains("value support") => continue,
                        Err(error) => return Err(error),
                    }
                    // One row evaluation per substep time for both grids.
                    let mut rows = HoldRows::default();
                    let center = self.hold_center(&version, state, until)?;
                    let coarse = self.hold_grid(time, until, false)?;
                    let coarse =
                        self.hold_on(model, &version, state, &coarse, &mut rows, center)?;
                    let fine = self.hold_grid(time, until, true)?;
                    let fine = self.hold_on(model, &version, state, &fine, &mut rows, center)?;
                    for ((_, a), (_, b)) in coarse.iter().zip(&fine) {
                        if let (Some(a), Some(b)) = (a, b) {
                            largest = largest.max(finite((a - b).abs())?);
                            compared += 1;
                        }
                    }
                }
                Ok((largest, compared))
            })?;
            for (part_largest, part_compared) in parts {
                largest = largest.max(part_largest);
                compared += part_compared;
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
                for (node, _) in self.domain.weights(&destination)? {
                    if model.intervention_rank(&self.domain.point(node)?)? >= rank {
                        return Err("interpolated intervention creates resource cycle".into());
                    }
                }
                mass += probability;
                match self.value(time, &destination, version) {
                    Ok(next) => candidate += probability * (reward + next),
                    Err(error) if error.contains("value support") => supported = false,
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
    /// The decision after the session's residual ledger exceeded its budget
    /// D (design 7.5, ruling B): no new risk, and the safe exit, the
    /// no-new-risk intervention of the largest close-out value
    /// Σ p·(reward + terminal(t, destination)) (no interpolated
    /// continuation, so no further greedy residual); without one, the best
    /// no-new-risk candidate of `decide` with no bound. Then
    ///   J ≥ W − (B_W + B_U) − D − (W − exit value at the latch),
    /// the last term the exit shortfall.
    pub fn decide_exit(
        &self,
        model: &impl InformationModel,
        time: f64,
        state: &State,
        maximum_step: f64,
        gate: &Gate<'_>,
    ) -> Result<Decision> {
        let closed = Gate {
            baseline: gate.baseline,
            value_bound: None,
            restricted: None,
            gated: None,
            increases_risk: gate.increases_risk,
        };
        let mut decision = self.decide(model, time, state, maximum_step, &closed)?;
        if matches!(decision.choice, Choice::Boundary | Choice::Terminal) {
            return Ok(decision);
        }
        let mut exit: Option<(String, f64)> = None;
        for action in model.interventions(time, state)? {
            if action.id != gate.baseline && (gate.increases_risk)(&action.id)? {
                continue;
            }
            let mut worth = 0.0;
            let mut closes = true;
            for (probability, destination, reward) in &action.outcomes {
                match model.terminal(time, destination) {
                    Ok(close) if close.is_finite() => worth += probability * (reward + close),
                    _ => closes = false,
                }
            }
            if closes && exit.as_ref().is_none_or(|(_, v)| worth > *v) {
                exit = Some((action.id, worth));
            }
        }
        if let Some((id, worth)) = exit {
            decision.choice = Choice::Intervene(id);
            decision.value = finite(worth)?;
            decision.advantage = None;
            decision.epsilon_a = None;
            decision.residual = None;
        }
        Ok(decision)
    }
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
                residual: None,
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
                Err(error) if error.contains("value support") => None,
                Err(error) => return Err(error),
            },
            None => None,
        };
        let epsilon = gate
            .value_bound
            .zip(restricted.map(|(_, _, b)| b))
            .map(|(v, w)| v + w);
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
                    && value - w - e > 0.0
                    && self.error.covers(time, state)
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
            // Online half of the erosion (third review, see `Gated`): a is
            // admitted at x only if every stencil node u of x admits it at
            // every admission layer τ of t, m(τ, u, a) > B, besides the
            // margin test at x above. Every admission Û counts on near x
            // then passes this test (the lemma at `Gated`).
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
                    admitted.retain(|name| margins.get(name).is_some_and(|m| *m - e > 0.0));
                }
            }
            let ranked = u.candidates(model, &version, time, state, dt, maximum_step, &batches)?;
            if let Some(found) = select(&ranked, &|name, _| admitted.contains(name))? {
                choice_set = ranked;
                best = Some(found);
                table = u;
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
        // Greedy residual (fifth review). For any policy π that takes a_k at
        // the reviews t_k, U(t_0, x_0) − J^π(t_0, x_0) = E Σ_k [T(t_k, x_k) −
        // Q_T(t_k, x_k, a_k)] for the table T it ranks with (telescoping the
        // continuation; the model error of Q̂_T against Q_T is what the
        // budgets estimate). A sup-norm bound on T − U does not bound that
        // sum: off the mesh T interpolates node values of different actions
        // and over-states max_b Q̂_T at x (a static axis between a node where
        // a cycle pays and one where it does not: every turn loses). With
        // D = B_V + B_W, a review whose residual ρ = T(t, x) − Q̂_T(t, x, a)
        // stays within δ = D·dt/(end − start) keeps the session total
        // within D. A review above δ is not certified: it adds no new risk
        // (the best no-new-risk candidate of T). It is not forced into a
        // close-out: that exit (the earlier fifth-review rule) closed the
        // position at every uncertified review of problem b and lost the
        // whole optimal value, which no budget covers. The test is per
        // review and stateless; ρ is reported in the decision so that the
        // runtime can keep the session ledger Σ ρ_k against D (a residual
        // spread over states whose own reviews pass is caught only there).
        let mut residual = None;
        if let (Some((_, found, _)), Some(d)) = (best, epsilon) {
            let start = self.slices.last().ok_or("empty QVI value")?.time;
            let at = match table.value(time, state, &version) {
                Ok(v) => Some(finite(v)?),
                Err(error) if error.contains("value support") => None,
                Err(error) => return Err(error),
            };
            if let Some(at) = at
                && end > start
            {
                let rho = at - found;
                residual = Some(rho);
                let allowance = d * dt / (end - start);
                if rho > allowance && best.is_some_and(|(_, _, risky)| risky) {
                    best = select(&choice_set, &|_, _| false)?;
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
        let (choice, _, next_review, _) = choice_set.swap_remove(index);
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
            residual,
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
}
/// `model` with only the actions `admits` accepts (by information state
/// and action id): the restricted problem whose value is the gate's
/// no-new-risk baseline. Same version, terminal, boundary and resources.
pub struct Restricted<'a, M> {
    pub model: &'a M,
    pub admits: &'a (dyn Fn(&State, &str) -> Result<bool> + Sync),
}
impl<M: InformationModel> InformationModel for Restricted<'_, M> {
    fn version(&self) -> Result<String> {
        self.model.version()
    }
    fn viable(&self, time: f64, state: &State, terminal: bool) -> Result<bool> {
        self.model.viable(time, state, terminal)
    }
    fn terminal(&self, time: f64, state: &State) -> Result<f64> {
        self.model.terminal(time, state)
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
    fn time_invariant_base(&self) -> Option<&(dyn InformationModel + Sync)> {
        self.model.time_invariant_base()
    }
    fn action_filter(&self) -> ActionFilter {
        self.model.action_filter().max(ActionFilter::Static)
    }
    fn admitted(&self, time: f64, state: &State, id: &str) -> Result<bool> {
        Ok(self.model.admitted(time, state, id)? && (self.admits)(state, id)?)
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
        });
    }
    Ok(nodes.into_iter().collect())
}
/// Calls `found` with every mesh node within one lattice index of node
/// `index` on every axis (see [`cell_neighbourhood`]), `index` included.
/// With `diagonal`, only the nodes that differ from `index` on every
/// rectangular axis of more than one node: the far corners of the cells
/// that have `index` as a corner (on the posterior lattice any lattice
/// offset is kept).
fn lattice_neighbours(domain: &Domain, index: usize, diagonal: bool, found: &mut dyn FnMut(usize)) {
    let d = domain.simplex_prefix;
    let cells = if d > 0 { domain.axes[0].len() - 1 } else { 0 };
    let mode = index % domain.modes;
    let mut digit = index / domain.modes;
    let digits: Vec<usize> = domain
        .axes
        .iter()
        .map(|axis| {
            let k = digit % axis.len();
            digit /= axis.len();
            k
        })
        .collect();
    // Every per-axis offset in {−1, 0, 1}, filtered.
    let mut offsets = vec![-1_i64; domain.axes.len()];
    loop {
        let moved: Vec<i64> = digits
            .iter()
            .zip(&offsets)
            .map(|(k, o)| *k as i64 + o)
            .collect();
        let inside = moved
            .iter()
            .zip(&domain.axes)
            .all(|(k, axis)| *k >= 0 && (*k as usize) < axis.len());
        let lattice = d == 0 || {
            let used: i64 = moved[..d].iter().sum();
            let last = cells as i64 - used;
            let before = cells as i64 - digits[..d].iter().sum::<usize>() as i64;
            last >= 0 && (last - before).abs() <= 1
        };
        let corner = !diagonal
            || offsets
                .iter()
                .zip(&domain.axes)
                .skip(d)
                .all(|(o, axis)| axis.len() == 1 || *o != 0);
        if inside && lattice && corner {
            let mut node = 0usize;
            for (k, axis) in moved.iter().zip(&domain.axes).rev() {
                node = node * axis.len() + *k as usize;
            }
            found(mode + domain.modes * node);
        }
        let mut i = 0;
        while i < offsets.len() {
            offsets[i] += 1;
            if offsets[i] <= 1 {
                break;
            }
            offsets[i] = -1;
            i += 1;
        }
        if i == offsets.len() {
            break;
        }
    }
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
        lattice_neighbours(domain, index, true, &mut |u| corners.push(u));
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
    // is proven. W's and U's bounds come from subsets of the same actions,
    // so V̂'s cover implies theirs.
    if dt <= 0.0 || time + dt == time || !value.error.covers(time, state) {
        return Ok(margins);
    }
    let w = match restricted.value(time, state, version) {
        Ok(w) => finite(w)?,
        Err(error) if error.contains("value support") => return Ok(margins),
        Err(error) => return Err(error),
    };
    let batches = model.batches(time, state)?;
    let candidates = match value.candidates(model, version, time, state, dt, review, &batches) {
        Ok(c) => c,
        Err(error) if error.contains("value support") => return Ok(margins),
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
/// interpolation stencil of Û(t, x) in time and space), and m(t, x, a) > B
/// at x itself.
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
/// Consequence. Where the margin test at x also passes for every such a,
/// every action Û's scheme counts on at the stencil of x is available to
/// the online policy π (which takes the best of the no-new-risk actions N
/// and the admitted ones, ranked by Q̂_U). That alone does not bound J^π by
/// Û − B_U (fifth review: the earlier claim J^π ≥ Û − B_U ≥ W − (B_W +
/// B_U) is not a theorem). Exactly, telescoping the continuation,
///     Û(t_0, x_0) − J^π(t_0, x_0) = E Σ_k [Û(t_k, x_k) − Q_U(t_k, x_k, a_k)],
/// so the greedy policy loses its one-step residual at every review, and
/// the sum over a session's reviews is not bounded by sup|Û − U| (a static
/// axis between a node where a cycle pays and one where it does not: −0.569
/// against W = −0.306 with a sup-norm error of 0.046 and no admission at
/// all). `ValueFunction::decide` therefore measures the residual ρ of every
/// review and certifies it only within δ = D·dt/(end − start), D = B_V +
/// B_W, so that certified reviews lose at most D in a session; a review
/// above δ adds no risk and takes the safe exit. What is then claimed is
///     J^π ≥ Û − B_U − D − (exit shortfall)
/// along paths whose reviews are all certified, with Û ≥ Ŵ (the monotone
/// scheme maximizes over a superset of the actions: N is admitted
/// everywhere) and |Ŵ − W| ≤ B_W. A residual spread over states whose own
/// reviews pass is not caught by the per-review test (a session ledger of
/// Σ ρ_k in the runtime would be).
///
/// Why the cell samples (fifth review): the online margin test at x
/// refuses an a that every node around x admits whenever m(t, x, a) ≤ B at
/// x itself (a posting fee that vanishes at the nodes and not between them:
/// V̂ interpolates it away). Û(t, x), the interpolation of node values that
/// all count on a, then still counts on the refused action, and the ranking
/// with Û cycles as in the third review (−0.854 against W = −0.306, 2B =
/// 0.13): the loss is paid at every turn of the cycle, not once. Refusing a
/// offline at every node of a cell whose centre refuses it removes that gap
/// where a sample sees it. Between the samples it is an assumption of the
/// same kind as the refined-mesh terms of `ErrorBudget` (measured at cell
/// midpoints): that the margin does not dip below B and back between a
/// cell's nodes and its centre.
///
/// Never adding risk stays feasible in U (U ≥ W) and U ≤ V.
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
    pub increases_risk: &'a (dyn Fn(&State, &str) -> Result<bool> + Sync),
    /// The version of the tables V̂ and Ŵ the admissions read (their own,
    /// not `model`'s: an error estimate solves this problem on a model
    /// rebuilt for a refined or widened mesh, whose version differs, while
    /// the gate it reproduces reads the released tables).
    version: String,
    /// The eroded admissions of the last (time, state) each solver thread
    /// asked: a thread asks flows and batches of a node in turn.
    last: std::sync::Mutex<LastAdmissions>,
    /// Raw admissions R(τ, u) by slice time τ (bits) and node u, for the
    /// few most recent slice times (the solve runs backward in time).
    raw: std::sync::Mutex<RawAdmissions>,
}
type LastAdmissions = std::collections::HashMap<
    std::thread::ThreadId,
    (f64, State, std::collections::BTreeSet<String>),
>;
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
        increases_risk: &'a (dyn Fn(&State, &str) -> Result<bool> + Sync),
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
            version: value.model_version.clone(),
            model,
            value,
            restricted,
            bound,
            review,
            baseline,
            increases_risk,
            last: std::sync::Mutex::new(Default::default()),
            raw: std::sync::Mutex::new(Vec::new()),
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
            .lock()
            .map_err(|_| "poisoned admission cache")?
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
        let mut raw = self.raw.lock().map_err(|_| "poisoned admission cache")?;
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
        // No layer (outside V̂'s window): nothing is admitted, whatever the
        // points (`admitted` below stays None).
        if layers.is_empty() {
            return Ok(Default::default());
        }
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
            Err(error) if unsupported_operator(&error) || error.contains("value support") => {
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
            .lock()
            .map_err(|_| "poisoned admission cache")?
            .get(&std::thread::current().id())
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
        self.last
            .lock()
            .map_err(|_| "poisoned admission cache")?
            .insert(std::thread::current().id(), (time, state.clone(), admitted));
        Ok(answer)
    }
}
impl<M: InformationModel> InformationModel for Gated<'_, M> {
    fn version(&self) -> Result<String> {
        self.model.version()
    }
    fn viable(&self, time: f64, state: &State, terminal: bool) -> Result<bool> {
        self.model.viable(time, state, terminal)
    }
    fn terminal(&self, time: f64, state: &State) -> Result<f64> {
        self.model.terminal(time, state)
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
    fn time_invariant_base(&self) -> Option<&(dyn InformationModel + Sync)> {
        self.model.time_invariant_base()
    }
    fn action_filter(&self) -> ActionFilter {
        ActionFilter::Timed
    }
    fn admitted(&self, time: f64, state: &State, id: &str) -> Result<bool> {
        Ok(self.model.admitted(time, state, id)? && self.admits(time, state, id)?)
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
pub fn solve_adaptive(
    model: &(impl InformationModel + Sync),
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
                (Err(a), Err(b)) if a.contains("value support") && b.contains("value support") => {}
                (Err(e), _) | (_, Err(e)) if e.contains("value support") => return Ok(None),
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
            | "continuous state outside value support"
            | "interpolation outside posterior simplex"
    )
}

#[cfg(test)]
mod tests {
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
        k.iter().rev().fold(0, |index, k| index * (cells + 1) + k)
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
            jumps: vec![],
            wealth_rate: 0.0,
            implicit_drift: Some(-0.09),
        };
        let row = super::row(&domain, &state, flow, 16, &[], false).unwrap();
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
            jumps: vec![],
            wealth_rate: 0.0,
            implicit_drift: Some(-0.02),
        };
        let row = super::row(&domain, &state, flow, 16, &[], false).unwrap();
        assert!((row.rate - 0.2).abs() < 1e-9, "{}", row.rate);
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

    /// Mode 0: no order, `post` (cost 0.01, adds risk) moves to mode 1,
    /// where a fill at rate 2 earns 1 and returns to mode 0.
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
                        -0.01,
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

    /// The gate admits a risk-increasing action exactly when its value
    /// beats the no-new-risk value by more than the sum of both bounds, and
    /// the advantage it tests does not shrink with the review step. Fails
    /// if either bound is dropped (or the gate's ε set to 0), or if the
    /// baseline is "keep for one step" again.
    #[test]
    fn the_gate_admits_new_risk_only_beyond_both_error_bounds() {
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
        let value = solve(&Post, &domain, &options, None).unwrap();
        let admits = |_: &State, id: &str| Ok(id != "post");
        let restricted = solve(
            &Restricted {
                model: &Post,
                admits: &admits,
            },
            &domain,
            &options,
            None,
        )
        .unwrap();
        let s = State {
            mode: 0,
            coordinates: vec![0.5],
        };
        let posts = |id: &str| Ok(id == "post");
        let risk = |_: &State, id: &str| Ok(id == "post");
        let decide = |step: f64, value_bound: Option<f64>, restricted_bound: Option<f64>| {
            // The gated value is solved with the bound this gate uses.
            let gated = value_bound
                .zip(restricted_bound)
                .map(|(v, w)| {
                    let model = Gated::new(&Post, &value, &restricted, v + w, step, "keep", &risk)?;
                    solve(&model, &domain, &options, None)
                })
                .transpose()
                .unwrap();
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
                    },
                )
                .unwrap()
        };
        let free = decide(0.01, Some(0.0), Some(0.0));
        assert_eq!(free.choice, Choice::Intervene("post".into()));
        let advantage = free.advantage.unwrap();
        // Posting is worth about the expected spread over the horizon, and
        // never posting is worth 0: the advantage is O(1), not O(step).
        assert!(advantage > 0.5, "{advantage}");
        let short = decide(0.0001, Some(0.0), Some(0.0)).advantage.unwrap();
        assert!((short - advantage).abs() < 1e-12, "{short} vs {advantage}");
        let half = advantage / 2.0;
        let chosen = |v: Option<f64>, w: Option<f64>| decide(0.01, v, w).choice;
        let keep = Choice::Wait("keep".into());
        let post = Choice::Intervene("post".into());
        assert_eq!(chosen(Some(0.99 * half), Some(0.99 * half)), post);
        assert_eq!(chosen(Some(1.01 * half), Some(1.01 * half)), keep);
        assert_eq!(chosen(Some(1.01 * advantage), Some(0.0)), keep);
        assert_eq!(chosen(Some(0.0), Some(1.01 * advantage)), keep);
        assert_eq!(chosen(None, Some(0.0)), keep);
        assert_eq!(chosen(Some(0.0), None), keep);
        let gated = decide(0.01, Some(0.3 * half), Some(0.4 * half));
        assert!((gated.epsilon_a.unwrap() - 0.7 * half).abs() < 1e-15);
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
}
