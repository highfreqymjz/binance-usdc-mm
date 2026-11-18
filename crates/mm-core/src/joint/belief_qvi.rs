//! Continuous posterior dynamics for a marked point-process control model.
//! Local hidden queue/execution states are integrated before maximizing.
//! Posterior probabilities are continuous coordinates; a mark updates the entire joint law.
use super::{
    control::Plan,
    controller::Identity,
    qvi::{self, Flow, InformationModel, Intervention, Jump, State},
};
mod alpha;
mod commands;
mod continuous_receipt;
pub mod enclosure;
mod evolution;
mod first_arrival;
mod gaussian;
pub use gaussian::BranchCovariance;
mod path_risk;
mod posterior;
use posterior::{JointBranchMeasure, compact_joint_branches};
mod theta;
mod unnotified;
pub use unnotified::UnnotifiedPublic;
pub use alpha::JointAlphaChart;
pub use theta::ThetaMeasure;
use theta::positive_product;

use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Affine {
    pub intercept: f64,
    pub coefficients: Vec<f64>,
    #[serde(default)]
    pub nonlinear: Vec<Nonlinear>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Nonlinear {
    Product {
        left: Box<Affine>,
        right: Box<Affine>,
    },
    Quotient {
        numerator: Box<Affine>,
        denominator: Box<Affine>,
    },
    Queue {
        probability: Box<super::queue_lift::QueueProbability>,
    },
    Hazard {
        /// Stable calibration target id for this execution-delay edge.
        id: String,
        hazard: Box<super::latency::Hazard>,
        age_axis: usize,
        features: Vec<Affine>,
    },
    Exponential {
        weight: f64,
        field: Box<Affine>,
    },
    Logistic {
        weight: f64,
        field: Box<Affine>,
    },
    /// Uses the existing calibrated QR-Hawkes implementation, including its
    /// conditional cancellation mark law and the same exponential memory.
    HawkesMark {
        weight: f64,
        parameters: Box<super::hawkes::Parameters>,
        features: Vec<Affine>,
        memory_axes: Vec<Vec<usize>>,
        channel: usize,
        mark: Option<super::hawkes::Mark>,
        context: super::hawkes::MarkContext,
    },
}
impl Affine {
    /// Increment of coordinate `axis` over `dt` under this drift field. A
    /// drift that is affine in its own axis only, x' = b + c·x (Hawkes memory
    /// decay, a self-reverting covariate), is integrated exactly:
    /// Δx = (b + c·x)·expm1(c·dt)/c. Explicit Euler would multiply x by
    /// 1 + c·dt, which for Hawkes β·dt > 1 turns a memory negative (Tokyo
    /// 2026-11-18: β ≈ 333/s, dt = 0.01 s). Any other drift keeps the
    /// first-order step dt·f(x); its discretisation error stays Unknown.
    pub fn flow_increment(&self, axis: usize, x: &[f64], dt: f64) -> Result<f64> {
        let rate = self.at(x)?;
        let own = self.coefficients.get(axis).copied().unwrap_or(0.0);
        let self_only = self.nonlinear.is_empty()
            && own != 0.0
            && self
                .coefficients
                .iter()
                .enumerate()
                .all(|(a, c)| a == axis || *c == 0.0);
        let increment = if self_only {
            rate * ((own * dt).exp_m1() / own)
        } else {
            dt * rate
        };
        if !increment.is_finite() {
            return Err("nonfinite drift increment".into());
        }
        Ok(increment)
    }
    pub fn at(&self, x: &[f64]) -> Result<f64> {
        if self.coefficients.len() != x.len() {
            return Err("affine feature dimension mismatch".into());
        }
        let mut v = self.intercept
            + self
                .coefficients
                .iter()
                .zip(x)
                .map(|(a, b)| a * b)
                .sum::<f64>();
        for term in &self.nonlinear {
            v += match term {
                Nonlinear::Product { left, right } => left.at(x)? * right.at(x)?,
                Nonlinear::Quotient {
                    numerator,
                    denominator,
                } => {
                    let d = denominator.at(x)?;
                    let n = numerator.at(x)?;
                    if d < 0.0 {
                        return Err("negative conditional transition intensity".into());
                    }
                    if d == 0.0 {
                        if n != 0.0 {
                            return Err("reward mass without transition mass".into());
                        }
                        0.0
                    } else {
                        n / d
                    }
                }
                Nonlinear::Queue { probability } => probability.at(x)?,
                Nonlinear::Hazard {
                    id: _,
                    hazard,
                    age_axis,
                    features,
                } => {
                    let age = *x.get(*age_axis).ok_or("missing pending-event age axis")?;
                    let features = features
                        .iter()
                        .map(|f| f.at(x))
                        .collect::<Result<Vec<_>>>()?;
                    hazard.instantaneous(age, &features)?
                }
                Nonlinear::Exponential { weight, field } => weight * field.at(x)?.exp(),
                Nonlinear::Logistic { weight, field } => {
                    weight * super::numeric::sigmoid(field.at(x)?)
                }
                Nonlinear::HawkesMark {
                    weight,
                    parameters,
                    features,
                    memory_axes,
                    channel,
                    mark,
                    context,
                } => {
                    // Parameters are validated once with the model
                    // (`Model::validate`), not on every evaluation.
                    if memory_axes.len() != parameters.channels.len()
                        || memory_axes.iter().any(|r| r.len() != parameters.beta.len())
                    {
                        return Err("Hawkes coordinate map dimension mismatch".into());
                    }
                    let memory = super::hawkes::Memory::from_state(
                        parameters,
                        0.0,
                        memory_axes
                            .iter()
                            .map(|r| {
                                r.iter()
                                    .map(|i| {
                                        x.get(*i).copied().ok_or_else(|| {
                                            "Hawkes memory coordinate missing".to_string()
                                        })
                                    })
                                    .collect()
                            })
                            .collect::<Result<_>>()?,
                    )?;
                    let features = features
                        .iter()
                        .map(|f| f.at(x))
                        .collect::<Result<Vec<_>>>()?;
                    let enabled = context.enabled(parameters)?;
                    let rate = *memory
                        .rates(parameters, &features)?
                        .get(*channel)
                        .ok_or("unknown Hawkes channel")?;
                    let probability = if let Some(mark) = mark {
                        context.log_probability(parameters, *channel, mark)?.exp()
                    } else {
                        1.0
                    };
                    if !enabled
                        .get(*channel)
                        .copied()
                        .ok_or("missing Hawkes mark support")?
                    {
                        0.0
                    } else {
                        weight * rate * probability
                    }
                }
            };
        }
        if v.is_finite() {
            Ok(v)
        } else {
            Err("nonfinite affine field".into())
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reset {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub couplings: Vec<Vec<f64>>,
    pub mode: usize,
    pub scale: Vec<f64>,
    pub shift: Vec<f64>,
}
impl Reset {
    fn apply(&self, state: &State) -> Result<State> {
        if self.scale.len() != state.coordinates.len() || self.shift.len() != self.scale.len() {
            return Err("reset dimension mismatch".into());
        }
        if !self.couplings.is_empty()
            && (self.couplings.len() != self.scale.len()
                || self.couplings.iter().any(|r| r.len() != self.scale.len()))
        {
            return Err("affine reset coupling dimension mismatch".into());
        }
        let coordinates: Vec<_> = state
            .coordinates
            .iter()
            .zip(&self.scale)
            .zip(&self.shift)
            .enumerate()
            .map(|(i, ((x, a), b))| {
                x * a
                    + b
                    + self.couplings.get(i).map_or(0.0, |r| {
                        r.iter()
                            .zip(&state.coordinates)
                            .map(|(a, x)| a * x)
                            .sum::<f64>()
                    })
            })
            .collect();
        if coordinates.iter().any(|x| !x.is_finite()) {
            return Err("reset overflow".into());
        }
        Ok(State {
            mode: self.mode,
            coordinates,
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkedObservation {
    pub label: String,
    /// K_ij(x) is the joint intensity of this observable mark and latent i→j.
    /// Includes state-dependent Hawkes intensity, mark law, queue allocation
    /// and execution/private-delivery mechanism. Never multiply the same
    /// observed mark by an independent fill or markout prediction afterward.
    pub kernel: Vec<Vec<Affine>>,
    /// Wealth on the SAME i→j transition, integrated under its conditional law.
    pub wealth: Vec<Vec<Affine>>,
    pub reset: Reset,
}
/// One scheduled delivery interval. Kernel entries are categorical joint
/// weights across ALL labels and next local states, normalized once per source
/// state. They are not event intensities; no Poisson survival factor is applied.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledLaw {
    /// Nominal batch period (the venue's publication cadence), the
    /// duration the offline solve uses for one batch.
    pub interval: f64,
    /// Tolerated difference between the receive-time gap of two consecutive
    /// labelled batches and `interval` (network/scheduling jitter of the
    /// local receive clock). Online, each labelled batch is one step of the
    /// law; a gap outside interval ± jitter (a late or missed batch) is
    /// refused. Must be below interval / 2 so that one batch cannot pass for
    /// zero or two.
    pub receipt_jitter_seconds: f64,
    pub observations: Vec<MarkedObservation>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlowSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled: Option<ScheduledLaw>,
    pub id: String,
    pub plan: Plan,
    /// Hidden transitions with no observable event. Diagonal is ignored and
    /// rebuilt as minus off-diagonal sum.
    pub hidden_rates: Vec<Vec<Affine>>,
    pub hidden_wealth: Vec<Vec<Affine>>,
    pub drift: Vec<Affine>,
    pub variance: Vec<Affine>,
    /// Common Brownian factors (`qvi::Flow::factors`): constant loadings
    /// per coordinate and a state-dependent variance. Own orders at fixed
    /// prices move together with the reference price through one factor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub factors: Vec<FactorSpec>,
    pub wealth_rate: Vec<Affine>,
    pub observations: Vec<MarkedObservation>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactorSpec {
    pub loadings: Vec<f64>,
    pub variance: Affine,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterventionSpec {
    pub id: String,
    pub plan: Plan,
    /// Observable command submission, not a latent effectiveness/ACK event.
    pub reset: Reset,
    pub wealth: Affine,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mode {
    /// Encodes remaining request/risk resources and command/FSM state.
    pub resource_rank: u64,
    pub flows: Vec<FlowSpec>,
    pub interventions: Vec<InterventionSpec>,
    /// Resolved, executable terminal wealth for every hidden state. Account
    /// cash, fees, funding, unresolved orders and exit costs belong here.
    pub terminal: Vec<Affine>,
    pub resolved_boundary: Option<Vec<Affine>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskBudget {
    pub axis: usize,
    /// Terminal path loss (indicator for first-passage probability, or a
    /// tail-loss hinge). Hidden hit flags must be carried in latent states.
    pub terminal_loss: Vec<Vec<Affine>>,
    pub minimum: f64,
    pub maximum: f64,
}
/// How evidence received at model time `end`, after the filter's clock
/// `start`, enters the filter (final design §5.1, §6.2, §9.9; review of
/// 2026-11-15 §6). Model times may be equal; the causal fact order (Core
/// sequence) always advances, and no time is invented to separate them.
/// - `end > start`: an ordinary step (no-arrival survival, then the event).
/// - `end == start` with an event `label` on an unscheduled flow: a
///   conditional update at zero elapsed time. The released state is Markov
///   (it carries the Hawkes memory and the joint posterior), so
///   L(o1, o2 | S) = L(o1 | S) L(o2 | S1) with S1 the state after o1: the
///   second update uses the first's posterior, and the survival over a zero
///   interval is 1 (nothing counted twice). `Ok(true)`.
/// - `end == start` with no label: a zero-length interval without an event
///   carries no information. `Ok(false)`: skipped.
/// - Two scheduled batches at one time, `end < start`, or a non-finite
///   time: refused.
pub fn evidence_step(start: f64, end: f64, label: Option<&str>, scheduled: bool) -> Result<bool> {
    if !start.is_finite() || !end.is_finite() || end < start {
        return Err("duplicate or backward continuous evidence".into());
    }
    if end > start {
        return Ok(true);
    }
    match (label, scheduled) {
        (None, _) => Ok(false),
        (Some(_), false) => Ok(true),
        (Some(_), true) => Err(
            "two scheduled batches at one model time: the release has no joint law for them".into(),
        ),
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HiddenHypothesis {
    pub id: String,
    pub parameter_sha256: String,
    pub memory_basis_sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memory_axes: Vec<usize>,
    pub support_sha256: String,
}
impl HiddenHypothesis {
    fn validate(&self, dimension: usize, posterior_prefix: usize) -> Result<()> {
        let hash = |value: &str| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit());
        let mut axes = self.memory_axes.clone();
        axes.sort_unstable();
        axes.dedup();
        if self.id.trim().is_empty()
            || !hash(&self.parameter_sha256)
            || !hash(&self.memory_basis_sha256)
            || !hash(&self.support_sha256)
            || axes.len() != self.memory_axes.len()
            || axes
                .iter()
                .any(|axis| *axis < posterior_prefix || *axis >= dimension)
        {
            return Err("invalid joint hidden/parameter hypothesis".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_hash: Option<String>,
    pub identity: Identity,
    pub feature_version: String,
    pub observation_version: String,
    pub calibration_version: String,
    pub hidden_states: usize,
    /// One entry per posterior mass. Empty is observation-only/legacy and
    /// cannot qualify a risk-increasing action as BeliefReady.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hypotheses: Vec<HiddenHypothesis>,
    /// First hidden_states-1 coordinates are p_i; the last mass is 1−Σp_i.
    pub dimension: usize,
    pub modes: Vec<Mode>,
    pub risk_budgets: Vec<RiskBudget>,
    /// Axes whose mesh ends are an artificial truncation (price-like and
    /// Hawkes memory coordinates): a move beyond an end is an exit valued
    /// with the close-out (`exit_value`), not a dropped action. Derived by
    /// the compiler from the binding's feature types
    /// (`qvi_runtime::Feature::truncated`) and checked against them by
    /// `Artifact::validate`, never declared by a release.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncated_axes: Vec<usize>,
}
/// Writes the posterior of the unnormalized hidden masses `masses` (all n of
/// them) into the first n − 1 coordinates of `destination`, normalized by
/// the sum of those same masses (not an independently accumulated rate, so
/// that a mass of exactly 0 in the last state gives a prefix of exactly 1
/// up to the rounding of the quotients) and projected to Σ ≤ 1
/// (`qvi::project_posterior_prefix`).
fn store_posterior(destination: &mut State, masses: &[f64]) -> Result<()> {
    let total: f64 = masses.iter().sum();
    if !total.is_finite() || total <= 0.0 || masses.iter().any(|m| *m < 0.0) {
        return Err("invalid posterior event mass".into());
    }
    let prefix = destination
        .coordinates
        .get_mut(..masses.len() - 1)
        .ok_or("posterior dimension mismatch")?;
    for (p, m) in prefix.iter_mut().zip(masses) {
        *p = m / total;
    }
    qvi::project_posterior_prefix(prefix)
}
/// Validates the Hawkes parameters of every `HawkesMark` term under `value`
/// once (stability certificate, mark laws), skipping repeats of a parameter
/// set already seen.
#[derive(Default)]
struct HawkesBindings {
    seen: std::collections::BTreeSet<String>,
    // One observable coordinate has one meaning across every mode and θ.
    axes: std::collections::BTreeMap<usize, (usize, f64, super::hawkes::EventKind, f64)>,
    bases: std::collections::BTreeMap<Vec<usize>, String>,
}
fn validate_hawkes(value: &Affine, bindings: &mut HawkesBindings) -> Result<()> {
    for term in &value.nonlinear {
        match term {
            Nonlinear::Product { left, right } => {
                validate_hawkes(left, bindings)?;
                validate_hawkes(right, bindings)?;
            }
            Nonlinear::Quotient {
                numerator,
                denominator,
            } => {
                validate_hawkes(numerator, bindings)?;
                validate_hawkes(denominator, bindings)?;
            }
            Nonlinear::Hazard { features, .. } => {
                for f in features {
                    validate_hawkes(f, bindings)?;
                }
            }
            Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
                validate_hawkes(field, bindings)?;
            }
            Nonlinear::HawkesMark {
                parameters,
                features,
                memory_axes,
                ..
            } => {
                let key = serde_json::to_string(parameters).map_err(|e| e.to_string())?;
                if bindings.seen.insert(key) {
                    parameters.validate(0.0, 10000)?;
                }
                if memory_axes.len() != parameters.channels.len()
                    || memory_axes.iter().any(|r| r.len() != parameters.beta.len())
                {
                    return Err("Hawkes coordinate map dimension mismatch".into());
                }
                let mut distinct = std::collections::BTreeSet::new();
                for (channel, row) in memory_axes.iter().enumerate() {
                    for (axis, beta) in row.iter().zip(&parameters.beta) {
                        if !distinct.insert(*axis) {
                            return Err("duplicate Hawkes memory coordinate".into());
                        }
                        let c = &parameters.channels[channel];
                        let basis = (channel, *beta, c.kind, c.mark_scale);
                        if bindings
                            .axes
                            .insert(*axis, basis)
                            .is_some_and(|old| old != basis)
                        {
                            return Err("different Hawkes beta/channel/mark bases share one memory coordinate".into());
                        }
                    }
                }
                let basis = super::controller::fingerprint(&(
                    &parameters.beta,
                    parameters
                        .channels
                        .iter()
                        .map(|c| (c.kind, c.mark_scale))
                        .collect::<Vec<_>>(),
                ))?;
                bindings
                    .bases
                    .insert(memory_axes.iter().flatten().copied().collect(), basis);
                for f in features {
                    validate_hawkes(f, bindings)?;
                }
            }
            Nonlinear::Queue { .. } => {}
        }
    }
    Ok(())
}
impl Model {
    pub fn joint_parameter_belief_ready(&self) -> bool {
        self.hypotheses.len() == self.hidden_states
            && !self.hypotheses.is_empty()
            && self
                .hypotheses
                .iter()
                .all(|h| h.validate(self.dimension, self.hidden_states - 1).is_ok())
    }
    pub fn validate(&self) -> Result<()> {
        self.identity.validate()?;
        let mut bindings = HawkesBindings::default();
        for mode in &self.modes {
            for flow in &mode.flows {
                let marks = flow
                    .observations
                    .iter()
                    .chain(flow.scheduled.iter().flat_map(|s| &s.observations));
                for value in flow
                    .hidden_rates
                    .iter()
                    .chain(&flow.hidden_wealth)
                    .flatten()
                    .chain(&flow.drift)
                    .chain(&flow.variance)
                    .chain(flow.factors.iter().map(|f| &f.variance))
                    .chain(&flow.wealth_rate)
                    .chain(marks.flat_map(|m| m.kernel.iter().chain(&m.wealth).flatten()))
                {
                    validate_hawkes(value, &mut bindings)?;
                }
            }
            for value in mode
                .terminal
                .iter()
                .chain(mode.resolved_boundary.iter().flatten())
                .chain(mode.interventions.iter().map(|i| &i.wealth))
            {
                validate_hawkes(value, &mut bindings)?;
            }
        }
        for value in self
            .risk_budgets
            .iter()
            .flat_map(|b| b.terminal_loss.iter().flatten())
        {
            validate_hawkes(value, &mut bindings)?;
        }
        if self.hidden_states == 0
            || self.dimension < self.hidden_states - 1
            || self.modes.is_empty()
            || [
                &self.feature_version,
                &self.observation_version,
                &self.calibration_version,
            ]
            .iter()
            .any(|s| s.is_empty())
        {
            return Err("incomplete continuous belief model".into());
        }
        if !self.hypotheses.is_empty() {
            if self.hypotheses.len() != self.hidden_states {
                return Err("joint hypothesis count differs from posterior masses".into());
            }
            let mut ids = std::collections::BTreeSet::new();
            for hypothesis in &self.hypotheses {
                hypothesis.validate(self.dimension, self.hidden_states - 1)?;
                if !ids.insert(&hypothesis.id) {
                    return Err("duplicate joint hidden/parameter hypothesis".into());
                }
                if !hypothesis.memory_axes.is_empty()
                    && bindings.bases.get(&hypothesis.memory_axes)
                        != Some(&hypothesis.memory_basis_sha256)
                {
                    return Err(
                        "joint hypothesis Hawkes memory basis does not match its intensity law"
                            .into(),
                    );
                }
            }
        }
        // The same H^(θ) coordinates used by intensities must decay under
        // their own β in every action. Equal dimensions or an arbitrary hash
        // cannot justify reusing old-β memory after a model change.
        for mode in &self.modes {
            for flow in &mode.flows {
                for (axis, (_, beta, _, _)) in &bindings.axes {
                    let drift = flow
                        .drift
                        .get(*axis)
                        .ok_or("Hawkes memory axis outside flow")?;
                    let variance = flow
                        .variance
                        .get(*axis)
                        .ok_or("Hawkes memory variance absent")?;
                    let zero = |f: &Affine| {
                        f.intercept == 0.0
                            && f.coefficients.iter().all(|v| *v == 0.0)
                            && f.nonlinear.is_empty()
                    };
                    if *axis < self.hidden_states - 1
                        || drift.intercept != 0.0
                        || !drift.nonlinear.is_empty()
                        || drift.coefficients.len() != self.dimension
                        || drift
                            .coefficients
                            .iter()
                            .enumerate()
                            .any(|(i, v)| *v != if i == *axis { -*beta } else { 0.0 })
                        || !zero(variance)
                        || flow.factors.iter().any(|f| {
                            f.loadings.get(*axis).is_none_or(|v| *v != 0.0) && !zero(&f.variance)
                        })
                    {
                        return Err(
                            "Hawkes memory dynamics differ from the intensity kernel basis".into(),
                        );
                    }
                }
            }
        }
        let mut risk_axes = std::collections::BTreeSet::new();
        for budget in &self.risk_budgets {
            if budget.axis < self.hidden_states - 1
                || budget.axis >= self.dimension
                || !risk_axes.insert(budget.axis)
                || !budget.minimum.is_finite()
                || !budget.maximum.is_finite()
                || budget.minimum < 0.0
                || budget.maximum < budget.minimum
                || budget.terminal_loss.len() != self.modes.len()
                || budget
                    .terminal_loss
                    .iter()
                    .any(|r| r.len() != self.hidden_states)
            {
                return Err("invalid augmented path-risk resource".into());
            }
        }
        if self.truncated_axes.windows(2).any(|w| w[0] >= w[1])
            || self.truncated_axes.iter().any(|a| {
                *a < self.hidden_states - 1 || *a >= self.dimension || risk_axes.contains(a)
            })
        {
            return Err("invalid truncated axis".into());
        }
        for mode in &self.modes {
            if mode.terminal.len() != self.hidden_states
                || mode
                    .resolved_boundary
                    .as_ref()
                    .is_some_and(|v| v.len() != self.hidden_states)
            {
                return Err("terminal hidden-law dimension mismatch".into());
            }
            let mut ids = std::collections::BTreeSet::new();
            for flow in &mode.flows {
                if flow.id.is_empty()
                    || !ids.insert(flow.id.clone())
                    || flow.drift.len() != self.dimension
                    || flow.variance.len() != self.dimension
                    || flow.factors.iter().any(|f| {
                        f.loadings.len() != self.dimension
                            || f.loadings.iter().any(|u| !u.is_finite())
                            || f.loadings[..self.hidden_states - 1]
                                .iter()
                                .any(|u| *u != 0.0)
                    })
                    || flow.wealth_rate.len() != self.hidden_states
                    || flow.hidden_rates.len() != self.hidden_states
                    || flow
                        .hidden_rates
                        .iter()
                        .any(|row| row.len() != self.hidden_states)
                    || flow.hidden_wealth.len() != self.hidden_states
                    || flow
                        .hidden_wealth
                        .iter()
                        .any(|row| row.len() != self.hidden_states)
                {
                    return Err("invalid joint flow structure".into());
                }
                flow.plan.validate()?;
                if !flow.plan.commands.is_empty() {
                    return Err(
                        "command submission must use the resource-decreasing intervention operator"
                            .into(),
                    );
                }
                if flow.scheduled.as_ref().is_some_and(|s| {
                    !s.interval.is_finite()
                        || s.interval <= 0.0
                        || !s.receipt_jitter_seconds.is_finite()
                        || s.receipt_jitter_seconds < 0.0
                        || s.receipt_jitter_seconds >= s.interval / 2.0
                        || s.observations.is_empty()
                        || !flow.observations.is_empty()
                }) {
                    return Err(
                        "invalid scheduled delivery clock or duplicate observation mechanism"
                            .into(),
                    );
                }
                let mut labels = std::collections::BTreeSet::new();
                for mark in flow
                    .observations
                    .iter()
                    .chain(flow.scheduled.iter().flat_map(|s| &s.observations))
                {
                    if mark.label.is_empty()
                        || !labels.insert(&mark.label)
                        || mark.kernel.len() != self.hidden_states
                        || mark.wealth.len() != self.hidden_states
                        || mark.kernel.iter().any(|r| r.len() != self.hidden_states)
                        || mark.wealth.iter().any(|r| r.len() != self.hidden_states)
                        || mark.reset.mode >= self.modes.len()
                        || mark.reset.scale.len() != self.dimension
                        || mark.reset.shift.len() != self.dimension
                        || !mark.reset.couplings.is_empty()
                            && (mark.reset.couplings.len() != self.dimension
                                || mark.reset.couplings.iter().any(|r| {
                                    r.len() != self.dimension || r.iter().any(|v| !v.is_finite())
                                }))
                        || mark
                            .reset
                            .scale
                            .iter()
                            .chain(&mark.reset.shift)
                            .any(|v| !v.is_finite())
                    {
                        return Err("invalid marked observation kernel".into());
                    }
                }
            }
            for intervention in &mode.interventions {
                if intervention.id.is_empty()
                    || !ids.insert(intervention.id.clone())
                    || intervention.reset.mode >= self.modes.len()
                    || self.modes[intervention.reset.mode].resource_rank >= mode.resource_rank
                {
                    return Err("intervention resource cycle".into());
                }
                intervention.plan.validate()?;
            }
        }
        Ok(())
    }
    pub fn probabilities(&self, state: &State) -> Result<Vec<f64>> {
        if state.mode >= self.modes.len()
            || state.coordinates.len() != self.dimension
            || state.coordinates.iter().any(|x| !x.is_finite())
        {
            return Err("invalid continuous information state".into());
        }
        // A prefix over 1 by rounding only (qvi::simplex_slack) is a point
        // on the face p_n = 0: it is rescaled to Σ = 1 and p_n = 0.
        let mut probabilities = state.coordinates[..self.hidden_states - 1].to_vec();
        let last = qvi::posterior_remainder(&probabilities).ok_or("invalid posterior simplex")?;
        if last == 0.0 {
            let total: f64 = probabilities.iter().sum();
            if total > 1.0 {
                probabilities.iter_mut().for_each(|p| *p /= total);
            }
        }
        probabilities.push(last);
        Ok(probabilities)
    }

    fn expectation(&self, state: &State, values: &[Affine]) -> Result<f64> {
        if values.len() != self.hidden_states {
            return Err("hidden value dimension mismatch".into());
        }
        let p = self.probabilities(state)?;
        p.iter()
            .zip(values)
            .try_fold(0.0, |v, (p, f)| Ok(v + p * f.at(&state.coordinates)?))
    }
    pub fn observe(&self, state: &State, flow_id: &str, label: &str) -> Result<State> {
        Ok(self.observe_with_log_likelihood(state, flow_id, label)?.0)
    }
    /// Event likelihood is conditioned on all received information, including
    /// the no-notification posterior. Integrated hidden wealth is never evidence.
    pub fn observe_with_log_likelihood(
        &self,
        state: &State,
        flow_id: &str,
        label: &str,
    ) -> Result<(State, f64)> {
        let flow = self
            .modes
            .get(state.mode)
            .ok_or("unknown mode")?
            .flows
            .iter()
            .find(|f| f.id == flow_id)
            .ok_or("unknown flow")?;
        let mark = flow
            .observations
            .iter()
            .find(|m| m.label == label)
            .ok_or("unsupported observation")?;
        let jump = self
            .mark_jump(state, &self.probabilities(state)?, mark)?
            .ok_or("zero likelihood observation")?;
        Ok((jump.destination, jump.intensity.ln()))
    }
    pub fn receive(
        &self,
        state: &State,
        flow_id: &str,
        start: f64,
        end: f64,
        label: Option<&str>,
        options: &Propagation,
    ) -> Result<(State, f64)> {
        let flow = self
            .modes
            .get(state.mode)
            .and_then(|m| m.flows.iter().find(|f| f.id == flow_id))
            .ok_or("unknown local flow")?;
        if let Some(batch) = &flow.scheduled {
            if !start.is_finite()
                || !end.is_finite()
                || end <= start
                || ((end - start) - batch.interval).abs()
                    > batch.receipt_jitter_seconds.max(1e-12 * batch.interval)
            {
                return Err("observation outside scheduled delivery interval".into());
            }
            let label = label.ok_or("scheduled receipt requires a joint batch label")?;
            let (_, probability, next, _) = self
                .batch_outcomes(state, flow)?
                .into_iter()
                .find(|(name, _, _, _)| name == label)
                .ok_or("unsupported scheduled observation")?;
            Ok((next, probability.ln()))
        } else {
            let (mut next, mut likelihood) =
                self.survive_with_log_likelihood(state, flow_id, start, end, options)?;
            if let Some(label) = label {
                let (posterior, density) =
                    self.observe_with_log_likelihood(&next, flow_id, label)?;
                next = posterior;
                likelihood += density;
            }
            Ok((next, likelihood))
        }
    }
    fn batch_outcomes(
        &self,
        state: &State,
        flow: &FlowSpec,
    ) -> Result<Vec<(String, f64, State, f64)>> {
        let p = self.probabilities(state)?;
        let batch = flow.scheduled.as_ref().ok_or("missing scheduled law")?;
        if !batch.interval.is_finite()
            || batch.interval <= 0.0
            || batch.observations.is_empty()
            || !flow.observations.is_empty()
            || !flow.factors.is_empty()
            || flow.hidden_rates.iter().flatten().any(|f| {
                f.intercept != 0.0
                    || f.coefficients.iter().any(|v| *v != 0.0)
                    || !f.nonlinear.is_empty()
            })
            || flow.variance.iter().chain(&flow.wealth_rate).any(|f| {
                f.intercept != 0.0
                    || f.coefficients.iter().any(|v| *v != 0.0)
                    || !f.nonlinear.is_empty()
            })
        {
            return Err("batch law double counts continuous physical evolution".into());
        }
        let mut before = state.clone();
        for (axis, drift) in flow.drift.iter().enumerate() {
            if !drift.nonlinear.is_empty()
                || drift
                    .coefficients
                    .iter()
                    .enumerate()
                    .any(|(j, v)| j != axis && *v != 0.0)
                || axis < self.hidden_states - 1
                    && (drift.intercept != 0.0 || drift.coefficients.iter().any(|v| *v != 0.0))
            {
                return Err(
                    "scheduled between-receipt evolution must be known diagonal affine drift"
                        .into(),
                );
            }
            let a = drift.coefficients[axis];
            before.coordinates[axis] = if a == 0.0 {
                state.coordinates[axis] + drift.intercept * batch.interval
            } else {
                (a * batch.interval).exp() * state.coordinates[axis]
                    + drift.intercept * (a * batch.interval).exp_m1() / a
            };
        }
        let mut totals = vec![0.0; self.hidden_states];
        let mut labels = std::collections::BTreeSet::new();
        for mark in &batch.observations {
            if mark.label.is_empty()
                || !labels.insert(&mark.label)
                || mark.kernel.len() != self.hidden_states
                || mark.wealth.len() != self.hidden_states
            {
                return Err("invalid scheduled joint mark identity or dimensions".into());
            }
            for (i, total) in totals.iter_mut().enumerate() {
                if mark.kernel[i].len() != self.hidden_states
                    || mark.wealth[i].len() != self.hidden_states
                {
                    return Err("scheduled mark row dimension mismatch".into());
                }
                for field in &mark.kernel[i] {
                    let weight = field.at(&before.coordinates)?;
                    if weight < 0.0 {
                        return Err("negative scheduled joint weight".into());
                    }
                    *total += weight;
                }
            }
        }
        if totals.iter().any(|v| !v.is_finite() || *v <= 0.0) {
            return Err("scheduled conditional law has missing source support".into());
        }
        let mut result = Vec::new();
        for mark in &batch.observations {
            let mut posterior = vec![0.0; self.hidden_states];
            let mut probability = 0.0;
            let mut wealth = 0.0;
            for (i, pi) in p.iter().enumerate() {
                for (j, pj) in posterior.iter_mut().enumerate() {
                    let mass = pi * mark.kernel[i][j].at(&before.coordinates)? / totals[i];
                    *pj += mass;
                    probability += mass;
                    wealth += mass * mark.wealth[i][j].at(&before.coordinates)?;
                }
            }
            if probability == 0.0 {
                continue;
            }
            if !probability.is_finite() || !wealth.is_finite() {
                return Err("scheduled joint reward or probability overflow".into());
            }
            let mut destination = mark.reset.apply(&before)?;
            store_posterior(&mut destination, &posterior)?;
            self.probabilities(&destination)?;
            result.push((
                mark.label.clone(),
                probability,
                destination,
                wealth / probability,
            ));
        }
        for budget in &self.risk_budgets {
            let expected: f64 = result
                .iter()
                .map(|(_, p, s, _)| p * s.coordinates[budget.axis])
                .sum();
            if expected > state.coordinates[budget.axis] + 1e-12 {
                return Err("scheduled law replenishes path-risk resource".into());
            }
        }
        Ok(result)
    }
    fn mark_jump(
        &self,
        state: &State,
        p: &[f64],
        mark: &MarkedObservation,
    ) -> Result<Option<Jump>> {
        let mut destination = mark.reset.apply(state)?;
        let mut posterior = vec![0.0; self.hidden_states];
        let mut rate = 0.0;
        let mut wealth = 0.0;
        for (i, pi) in p.iter().enumerate() {
            for (j, pj) in posterior.iter_mut().enumerate() {
                let intensity = mark.kernel[i][j].at(&state.coordinates)?;
                if intensity < 0.0 {
                    return Err("negative joint marked intensity".into());
                }
                let mass = pi * intensity;
                *pj += mass;
                rate += mass;
                wealth += mass * mark.wealth[i][j].at(&state.coordinates)?;
            }
        }
        if rate == 0.0 {
            return Ok(None);
        }
        if !rate.is_finite() || !wealth.is_finite() || posterior.iter().any(|p| *p < 0.0) {
            return Err("invalid posterior event mass".into());
        }
        store_posterior(&mut destination, &posterior)?;
        Ok(Some(Jump {
            intensity: rate,
            destination,
            wealth_change: wealth / rate,
        }))
    }
    fn check_terminal_risk(&self, state: &State) -> Result<()> {
        for budget in &self.risk_budgets {
            let remaining = state.coordinates[budget.axis];
            let loss = self.expectation(state, &budget.terminal_loss[state.mode])?;
            if remaining < budget.minimum
                || remaining > budget.maximum
                || loss < 0.0
                || loss > remaining
            {
                return Err("terminal path-risk claim exceeds remaining delegated resource".into());
            }
        }
        Ok(())
    }
    pub fn plan(&self, mode: usize, id: &str) -> Result<Plan> {
        let mode = self.modes.get(mode).ok_or("unknown control mode")?;
        mode.flows
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.plan.clone())
            .or_else(|| {
                mode.interventions
                    .iter()
                    .find(|f| f.id == id)
                    .map(|f| f.plan.clone())
            })
            .ok_or_else(|| "unknown QVI action".into())
    }
}
impl InformationModel for Model {
    /// Local generator coefficients are time homogeneous; the authorization
    /// terminal remains one fixed absolute T.
    fn time_homogeneous(&self) -> bool {
        true
    }
    fn viable(&self, _time: f64, state: &State, terminal: bool) -> Result<bool> {
        if state.coordinates.len() != self.dimension || state.mode >= self.modes.len() {
            return Err("invalid information state dimensions".into());
        }
        let probabilities = &state.coordinates[..self.hidden_states - 1];
        if qvi::posterior_remainder(probabilities).is_none() {
            return Ok(false);
        }
        for budget in &self.risk_budgets {
            let resource = state.coordinates[budget.axis];
            if resource < budget.minimum || resource > budget.maximum {
                return Ok(false);
            }
            if terminal {
                let loss = self.expectation(state, &budget.terminal_loss[state.mode])?;
                if !loss.is_finite() || loss < 0.0 {
                    return Err("invalid terminal risk loss".into());
                }
                if loss > resource {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
    fn version(&self) -> Result<String> {
        self.validate()?;
        super::controller::fingerprint(self)
    }
    fn truncated_axes(&self) -> Result<Vec<bool>> {
        if self.truncated_axes.is_empty() {
            return Ok(Vec::new());
        }
        let mut mask = vec![false; self.dimension];
        for axis in &self.truncated_axes {
            *mask.get_mut(*axis).ok_or("invalid truncated axis")? = true;
        }
        Ok(mask)
    }
    /// An immediate exit needs its own resolved law. G_g at the fixed
    /// terminal T cannot be reused at an earlier truncation/stop time.
    fn exit_value(&self, _time: f64, state: &State) -> Result<Option<f64>> {
        let mode = self.modes.get(state.mode).ok_or("unknown exit mode")?;
        if self.check_terminal_risk(state).is_err() {
            return Ok(None);
        }
        mode.resolved_boundary
            .as_ref()
            .map(|law| self.expectation(state, law))
            .transpose()
    }
    fn stopping_value(&self, time: f64, state: &State) -> Result<Option<f64>> {
        self.exit_value(time, state)
    }
    fn terminal(&self, _time: f64, state: &State) -> Result<f64> {
        self.check_terminal_risk(state)?;
        self.expectation(
            state,
            &self
                .modes
                .get(state.mode)
                .ok_or("unknown terminal mode")?
                .terminal,
        )
    }
    fn boundary(&self, _time: f64, state: &State) -> Result<Option<f64>> {
        self.modes
            .get(state.mode)
            .ok_or("unknown boundary mode")?
            .resolved_boundary
            .as_ref()
            .map(|v| {
                self.check_terminal_risk(state)?;
                self.expectation(state, v)
            })
            .transpose()
    }
    fn intervention_rank(&self, state: &State) -> Result<u64> {
        Ok(self
            .modes
            .get(state.mode)
            .ok_or("unknown resource mode")?
            .resource_rank)
    }
    fn batches(&self, _time: f64, state: &State) -> Result<Vec<qvi::BatchAction>> {
        let mut result = Vec::new();
        for flow in &self
            .modes
            .get(state.mode)
            .ok_or("unknown local mode")?
            .flows
        {
            if flow.scheduled.is_some() {
                let outcomes = self.batch_outcomes(state, flow)?;
                result.push(qvi::BatchAction {
                    id: flow.id.clone(),
                    duration: flow.scheduled.as_ref().ok_or("missing batch law")?.interval,
                    outcomes: outcomes.into_iter().map(|(_, p, s, r)| (p, s, r)).collect(),
                });
            }
        }
        Ok(result)
    }
    fn interventions(&self, _time: f64, state: &State) -> Result<Vec<Intervention>> {
        self.modes
            .get(state.mode)
            .ok_or("unknown intervention mode")?
            .interventions
            .iter()
            .map(|a| {
                let destination = a.reset.apply(state)?;
                for budget in &self.risk_budgets {
                    if destination.coordinates[budget.axis] > state.coordinates[budget.axis] {
                        return Err("intervention replenishes path-risk budget".into());
                    }
                }
                Ok(Intervention {
                    id: a.id.clone(),
                    outcomes: vec![(1.0, destination, a.wealth.at(&state.coordinates)?)],
                })
            })
            .collect()
    }
    fn flows(&self, _time: f64, state: &State) -> Result<Vec<Flow>> {
        let p = self.probabilities(state)?;
        let n = self.hidden_states;
        self.modes[state.mode]
            .flows
            .iter()
            .filter(|action| action.scheduled.is_none())
            .map(|action| {
                let mut drift = action
                    .drift
                    .iter()
                    .map(|f| f.at(&state.coordinates))
                    .collect::<Result<Vec<_>>>()?;
                let variance = action
                    .variance
                    .iter()
                    .map(|f| f.at(&state.coordinates))
                    .collect::<Result<Vec<_>>>()?;
                // Point-process filtering is deterministic between observations.
                if variance[..n - 1].iter().any(|v| *v != 0.0)
                    || drift[..n - 1].iter().any(|v| *v != 0.0)
                {
                    return Err(
                        "posterior drift/variance must come from the joint observation law".into(),
                    );
                }
                let mut dp = vec![0.0; n];
                let mut hazard = vec![0.0; n];
                let mut jumps = Vec::new();
                let mut hidden_reward = 0.0;
                for i in 0..n {
                    for j in 0..n {
                        if i != j {
                            let rate = action.hidden_rates[i][j].at(&state.coordinates)?;
                            if rate < 0.0 {
                                return Err("negative latent transition rate".into());
                            }
                            dp[j] += p[i] * rate;
                            dp[i] -= p[i] * rate;
                            hidden_reward +=
                                p[i] * rate * action.hidden_wealth[i][j].at(&state.coordinates)?;
                        }
                    }
                }
                for mark in &action.observations {
                    for (i, h) in hazard.iter_mut().enumerate() {
                        for f in &mark.kernel[i] {
                            let rate = f.at(&state.coordinates)?;
                            if rate < 0.0 {
                                return Err("negative observation rate".into());
                            }
                            *h += rate;
                        }
                    }
                    if let Some(jump) = self.mark_jump(state, &p, mark)? {
                        jumps.push(jump);
                    }
                }
                let mean_hazard: f64 = p.iter().zip(&hazard).map(|(p, h)| p * h).sum();
                for i in 0..n {
                    dp[i] += p[i] * (mean_hazard - hazard[i]);
                    // At p_i = 0 every outflow and hazard term has the factor
                    // p_i = 0 and dp_i is the inflow Σ_k p_k A_ki ≥ 0 exactly
                    // (a sum of nonnegative products); the max only maps a
                    // −0 to +0. This holds for the implicit mass p_n too,
                    // whose drift is passed as computed here (never as
                    // −Σ_{i<n} dp_i, whose rounding is of order ε·h̄).
                    if p[i] == 0.0 {
                        dp[i] = dp[i].max(0.0);
                    }
                    // At a stored p_i = 1 every other mass is 0 at the
                    // resolution of 1 − p_i: h̄ = h_i, the inflow vanishes
                    // and dp_i = −p_i Σ_j A_ij ≤ 0 exactly. A positive
                    // computed dp_i there comes from masses p_j below that
                    // resolution (1 − 2^-k rounds to 1 for k ≥ 54) and is
                    // rounding of order ε·h; with r = 1 − p_i = 0 on the
                    // level 1 it would read as outward drift and drop the
                    // flow. The min is the mirror of the max at p_i = 0 and
                    // covers the implicit mass (remainder 1) too.
                    if p[i] == 1.0 {
                        dp[i] = dp[i].min(0.0);
                    }
                }
                drift[..n - 1].copy_from_slice(&dp[..n - 1]);
                let implicit_drift = (n > 1).then_some(dp[n - 1]);
                let factors = action
                    .factors
                    .iter()
                    .map(|f| {
                        Ok(qvi::Factor {
                            loadings: f.loadings.clone(),
                            variance: f.variance.at(&state.coordinates)?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                for budget in &self.risk_budgets {
                    if factors
                        .iter()
                        .any(|f| f.variance != 0.0 && f.loadings[budget.axis] != 0.0)
                    {
                        return Err("common factor on a path-risk budget axis".into());
                    }
                    let b = state.coordinates[budget.axis];
                    if b < budget.minimum || b > budget.maximum {
                        return Err("path-risk state outside delegated budget".into());
                    }
                    let mut generator = drift[budget.axis];
                    for jump in &jumps {
                        generator +=
                            jump.intensity * (jump.destination.coordinates[budget.axis] - b);
                    }
                    // A nonnegative budget supermartingale bounds expected terminal
                    // risk under an observation-adapted policy; never reset at a review.
                    if !generator.is_finite() || generator > 1e-12 {
                        return Err("flow creates path-risk budget".into());
                    }
                }
                Ok(Flow {
                    id: action.id.clone(),
                    drift,
                    variance,
                    factors,
                    jumps,
                    wealth_rate: self.expectation(state, &action.wealth_rate)? + hidden_reward,
                    implicit_drift,
                })
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub model: Model,
    pub domain: qvi::Domain,
    pub options: qvi::Options,
}
impl Request {
    #[cfg(any(feature = "offline-model-tools", test))]
    pub fn solve(&self) -> Result<qvi::ValueFunction> {
        self.model.validate()?;
        if self.domain.modes != self.model.modes.len()
            || self.domain.axes.len() != self.model.dimension
            || self.domain.simplex_prefix != self.model.hidden_states - 1
        {
            return Err("belief grid/schema mismatch".into());
        }
        qvi::solve(&self.model, &self.domain, &self.options, None)
    }
}

/// Populate exponential memory decay and mark excitation using the same
/// Parameters/Memory convention as inference, likelihood fitting and rollout.
/// The caller supplies the marked observable channel only after its observation
/// mechanism has been identified; latent events cannot be passed off as public.
pub fn attach_hawkes_memory(
    flow: &mut FlowSpec,
    parameters: &super::hawkes::Parameters,
    memory_axes: &[Vec<usize>],
    observed_marks: &[(String, usize, super::hawkes::Mark)],
) -> Result<()> {
    parameters.validate(0.0, 10000)?;
    if memory_axes.len() != parameters.channels.len()
        || memory_axes
            .iter()
            .any(|row| row.len() != parameters.beta.len())
    {
        return Err("Hawkes memory lift dimension mismatch".into());
    }
    let dimension = flow.drift.len();
    let mut bindings = HawkesBindings::default();
    for value in flow
        .hidden_rates
        .iter()
        .chain(&flow.hidden_wealth)
        .flatten()
        .chain(&flow.drift)
        .chain(&flow.variance)
        .chain(&flow.wealth_rate)
        .chain(flow.factors.iter().map(|f| &f.variance))
        .chain(
            flow.observations
                .iter()
                .chain(flow.scheduled.iter().flat_map(|s| &s.observations))
                .flat_map(|m| m.kernel.iter().chain(&m.wealth).flatten()),
        )
    {
        validate_hawkes(value, &mut bindings)?;
    }
    let mut used = std::collections::BTreeSet::new();
    for (channel, row) in memory_axes.iter().enumerate() {
        for (axis, beta) in row.iter().zip(&parameters.beta) {
            if *axis >= dimension || !used.insert(*axis) {
                return Err("invalid or duplicate Hawkes memory axis".into());
            }
            let c = &parameters.channels[channel];
            if bindings
                .axes
                .get(axis)
                .is_some_and(|basis| *basis != (channel, *beta, c.kind, c.mark_scale))
            {
                return Err(
                    "Hawkes memory attachment differs from its intensity kernel basis".into(),
                );
            }
            let mut coefficients = vec![0.0; dimension];
            coefficients[*axis] = -beta;
            flow.drift[*axis] = Affine {
                intercept: 0.0,
                coefficients,
                nonlinear: Vec::new(),
            };
        }
    }
    let mut labels = std::collections::BTreeSet::new();
    for (label, channel, mark) in observed_marks {
        if !labels.insert((label, channel)) {
            return Err("duplicate Hawkes excitation mark".into());
        }
        let c = parameters
            .channels
            .get(*channel)
            .ok_or("unknown excitation channel")?;
        if mark.quantity <= 0 {
            return Err("nonpositive Hawkes excitation mark".into());
        }
        let observations = if let Some(batch) = &mut flow.scheduled {
            &mut batch.observations
        } else {
            &mut flow.observations
        };
        let event = observations
            .iter_mut()
            .find(|m| m.label == *label)
            .ok_or("marked observation absent")?;
        let strength = mark.quantity as f64 / (mark.quantity as f64 + c.mark_scale);
        for (axis, beta) in memory_axes[*channel].iter().zip(&parameters.beta) {
            if event.reset.scale.get(*axis) != Some(&1.0)
                || event.reset.shift.get(*axis) != Some(&0.0)
                || event
                    .reset
                    .couplings
                    .get(*axis)
                    .is_some_and(|r| r.iter().any(|v| *v != 0.0))
            {
                return Err("Hawkes excitation cannot rescale or duplicate existing memory".into());
            }
            *event
                .reset
                .shift
                .get_mut(*axis)
                .ok_or("Hawkes reset dimension mismatch")? += beta * strength;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Propagation {
    pub maximum_step: f64,
    pub maximum_steps: usize,
    pub tolerance: f64,
}
impl Model {
    /// Deterministic no-arrival filtering and Hawkes decay between delivered
    /// marks. RK4 with step doubling preserves the survival information rather
    /// than resampling latency/queue ages at each controller invocation.
    pub fn survive(
        &self,
        state: &State,
        flow_id: &str,
        start: f64,
        end: f64,
        options: &Propagation,
    ) -> Result<State> {
        Ok(self
            .survive_with_log_likelihood(state, flow_id, start, end, options)?
            .0)
    }

    /// Joint survival log likelihood and local posterior. The extra integration
    /// coordinate is internal to this method and is never exposed as a feature.
    pub fn survive_with_log_likelihood(
        &self,
        state: &State,
        flow_id: &str,
        start: f64,
        end: f64,
        options: &Propagation,
    ) -> Result<(State, f64)> {
        self.probabilities(state)?;
        if self
            .modes
            .get(state.mode)
            .and_then(|m| m.flows.iter().find(|f| f.id == flow_id))
            .is_some_and(|f| f.scheduled.is_some())
        {
            return Err("scheduled delivery requires its batch law".into());
        }
        let finish = |mut state: State| -> Result<(State, f64)> {
            let log_survival = state
                .coordinates
                .pop()
                .ok_or("missing integrated survival")?;
            qvi::project_posterior_prefix(&mut state.coordinates[..self.hidden_states - 1])?;
            if !log_survival.is_finite() || log_survival > 0.0 {
                return Err("invalid survival likelihood".into());
            }
            Ok((state, log_survival))
        };
        if !start.is_finite()
            || !end.is_finite()
            || end < start
            || !options.maximum_step.is_finite()
            || options.maximum_step <= 0.0
            || options.maximum_steps == 0
            || !options.tolerance.is_finite()
            || options.tolerance <= 0.0
        {
            return Err("invalid no-arrival propagation contract".into());
        }
        let derivative = |time: f64, s: &State| -> Result<Vec<f64>> {
            let information = State {
                mode: s.mode,
                coordinates: s.coordinates[..self.dimension].to_vec(),
            };
            let flow = self
                .flows(time, &information)?
                .into_iter()
                .find(|f| f.id == flow_id)
                .ok_or("active continuous flow missing")?;
            if flow.variance.iter().any(|v| *v != 0.0)
                || flow
                    .factors
                    .iter()
                    .any(|f| f.variance != 0.0 && f.loadings.iter().any(|u| *u != 0.0))
            {
                return Err("continuous observations require a supplied observation path".into());
            }
            let intensity: f64 = flow.jumps.iter().map(|j| j.intensity).sum();
            if !intensity.is_finite() || intensity < 0.0 {
                return Err("invalid integrated observation hazard".into());
            }
            let mut derivative = flow.drift;
            derivative.push(-intensity);
            Ok(derivative)
        };
        let step = |time: f64, s: &State, h: f64| -> Result<State> {
            let shifted = |k: &[f64], factor: f64| State {
                mode: s.mode,
                coordinates: s
                    .coordinates
                    .iter()
                    .zip(k)
                    .map(|(x, d)| x + factor * d)
                    .collect(),
            };
            let k1 = derivative(time, s)?;
            let k2 = derivative(time + h / 2.0, &shifted(&k1, h / 2.0))?;
            let k3 = derivative(time + h / 2.0, &shifted(&k2, h / 2.0))?;
            let k4 = derivative(time + h, &shifted(&k3, h))?;
            let coordinates = (0..s.coordinates.len())
                .map(|i| s.coordinates[i] + h * (k1[i] + 2.0 * k2[i] + 2.0 * k3[i] + k4[i]) / 6.0)
                .collect();
            Ok(State {
                mode: s.mode,
                coordinates,
            })
        };
        let mut now = start;
        let mut current = state.clone();
        current.coordinates.push(0.0);
        let mut h = options.maximum_step;
        for _ in 0..options.maximum_steps {
            if now == end {
                return finish(current);
            }
            h = h.min(end - now);
            if now + h == now {
                return Err("no-arrival integration underflow".into());
            }
            let trial = (|| {
                let full = step(now, &current, h)?;
                let half = step(now, &current, h / 2.0)?;
                let refined = step(now + h / 2.0, &half, h / 2.0)?;
                self.probabilities(&State {
                    mode: refined.mode,
                    coordinates: refined.coordinates[..self.dimension].to_vec(),
                })?;
                Ok((full, refined))
            })();
            let (full, refined) = match trial {
                Ok(v) => v,
                Err(error) if error == "invalid posterior simplex" => {
                    h *= 0.5;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let error = full
                .coordinates
                .iter()
                .zip(&refined.coordinates)
                .map(|(a, b)| (a - b).abs() / (1.0 + b.abs()))
                .fold(0.0, f64::max);
            if !error.is_finite() {
                return Err("no-arrival integration overflow".into());
            }
            if error > options.tolerance {
                h *= 0.5;
                continue;
            }
            // Project every accepted step, not only the last one. On the
            // face p_n = 0 the exact flow keeps Σ_{i<n} p_i = 1 (the drift
            // sums to 0), but each RK4 step returns 1 + δ_k with
            // |δ_k| = O(nε). Without projection the excess is a random walk
            // Σ_k δ_k that leaves the slack 4nε after a few hundred steps,
            // and from then on every trial is "invalid posterior simplex".
            // project_posterior_prefix maps p ↦ p/Σ when Σ ∈ (1, 1 + 4nε]
            // (a relative change ≤ 4nε, far below the tolerance), so the
            // excess is reset to ≤ 0 after every step and cannot accumulate.
            current = refined;
            qvi::project_posterior_prefix(&mut current.coordinates[..self.hidden_states - 1])?;
            now += h;
            if error < options.tolerance / 16.0 {
                h = (h * 2.0).min(options.maximum_step);
            }
        }
        if now == end {
            finish(current)
        } else {
            Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into())
        }
    }
}

/// Add physically distinct paths sharing the same observable/latent endpoints.
/// The conditional reward must be intensity weighted; averaging path rewards
/// independently would break the joint generator and self-financing identity.
pub fn combine_transition(
    rate: &mut Affine,
    reward: &mut Affine,
    additional_rate: Affine,
    additional_reward: Affine,
) -> Result<()> {
    let dimension = rate.coefficients.len();
    if additional_rate.coefficients.len() != dimension
        || reward.coefficients.len() != dimension
        || additional_reward.coefficients.len() != dimension
    {
        return Err("transition aggregation dimension mismatch".into());
    }
    let zero = |f: &Affine| {
        f.intercept == 0.0 && f.coefficients.iter().all(|v| *v == 0.0) && f.nonlinear.is_empty()
    };
    // Exact simplifications of the rate-weighted reward (r0·w0 + r1·w1)/(r0 + r1):
    // with both rewards zero it is zero; with no prior rate it is w1.
    // Keeping them structural lets a zero-wealth transition stay provably zero.
    if zero(reward) && zero(&additional_reward) || zero(rate) {
        let keep_zero = zero(reward) && zero(&additional_reward);
        let mut sum = rate.clone();
        sum.intercept += additional_rate.intercept;
        for (a, b) in sum
            .coefficients
            .iter_mut()
            .zip(&additional_rate.coefficients)
        {
            *a += b;
        }
        sum.nonlinear.extend(additional_rate.nonlinear.clone());
        if !keep_zero {
            *reward = additional_reward;
        }
        *rate = sum;
        return Ok(());
    }
    let old_rate = rate.clone();
    let old_reward = reward.clone();
    let mut sum = Affine {
        intercept: old_rate.intercept + additional_rate.intercept,
        coefficients: old_rate
            .coefficients
            .iter()
            .zip(&additional_rate.coefficients)
            .map(|(a, b)| a + b)
            .collect(),
        nonlinear: old_rate.nonlinear.clone(),
    };
    sum.nonlinear.extend(additional_rate.nonlinear.clone());
    let numerator = Affine {
        intercept: 0.0,
        coefficients: vec![0.0; dimension],
        nonlinear: vec![
            Nonlinear::Product {
                left: Box::new(old_rate),
                right: Box::new(old_reward),
            },
            Nonlinear::Product {
                left: Box::new(additional_rate),
                right: Box::new(additional_reward),
            },
        ],
    };
    *reward = Affine {
        intercept: 0.0,
        coefficients: vec![0.0; dimension],
        nonlinear: vec![Nonlinear::Quotient {
            numerator: Box::new(numerator),
            denominator: Box::new(sum.clone()),
        }],
    };
    *rate = sum;
    Ok(())
}

#[cfg(test)]
mod reset_tests {
    use super::*;
    #[test]
    fn affine_reset_transfers_execution_cost_between_known_coordinates() {
        let reset = Reset {
            mode: 0,
            scale: vec![1., 1.],
            shift: vec![-0.2, 0.],
            couplings: vec![vec![0., -2.], vec![0., 0.]],
        };
        let next = reset
            .apply(&State {
                mode: 0,
                coordinates: vec![1000., 100.],
            })
            .unwrap();
        assert!((next.coordinates[0] - 799.8).abs() < 1e-12);
        assert_eq!(next.coordinates[1], 100.);
        let invalid = Reset {
            couplings: vec![vec![0.]],
            ..reset
        };
        assert!(
            invalid
                .apply(&State {
                    mode: 0,
                    coordinates: vec![1000., 100.]
                })
                .is_err()
        );
    }
}

#[cfg(test)]
mod simplex_rounding_tests {
    use super::*;
    fn constant(v: f64, dimension: usize) -> Affine {
        Affine {
            intercept: v,
            coefficients: vec![0.0; dimension],
            nonlinear: vec![],
        }
    }
    /// Three hidden states, one flow whose single mark excludes the last
    /// state (the last kernel column is zero), with the kernel and prior
    /// of a case where fl(Σ_{j<2} post_j / rate) = 1 + 2^-52 in the
    /// accumulation order of `mark_jump`.
    fn excluding_model() -> Model {
        let d = 2;
        let kernel = [[0.53, 1.75, 0.0], [2.58, 2.4, 0.0], [2.39, 2.45, 0.0]];
        Model {
            execution_hash: None,
            identity: Identity {
                venue: "synthetic".into(),
                account: "simplex".into(),
                instrument: "rounding".into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            feature_version: "f".into(),
            observation_version: "o".into(),
            calibration_version: "c".into(),
            hidden_states: 3,
            hypotheses: vec![],
            dimension: d,
            modes: vec![Mode {
                resource_rank: 1,
                flows: vec![FlowSpec {
                    scheduled: None,
                    id: "keep".into(),
                    plan: Plan::default(),
                    hidden_rates: vec![vec![constant(0.0, d); 3]; 3],
                    hidden_wealth: vec![vec![constant(0.0, d); 3]; 3],
                    drift: vec![constant(0.0, d); d],
                    variance: vec![constant(0.0, d); d],
                    factors: Vec::new(),
                    wealth_rate: vec![constant(0.0, d); 3],
                    observations: vec![MarkedObservation {
                        label: "fill".into(),
                        kernel: kernel
                            .iter()
                            .map(|r| r.iter().map(|v| constant(*v, d)).collect())
                            .collect(),
                        wealth: vec![vec![constant(0.0, d); 3]; 3],
                        reset: Reset {
                            couplings: vec![],
                            mode: 0,
                            scale: vec![1.0; d],
                            shift: vec![0.0; d],
                        },
                    }],
                }],
                interventions: vec![],
                terminal: vec![constant(0.0, d); 3],
                resolved_boundary: None,
            }],
            risk_budgets: vec![],
            truncated_axes: vec![],
        }
    }
    /// A mark that rules out the last hidden state leaves a posterior on
    /// the face p_3 = 0. Its stored prefix may exceed 1 by a few ulps; it
    /// must still be a valid posterior (and is stored with Σ ≤ 1).
    #[test]
    fn a_posterior_on_the_simplex_face_survives_rounding() {
        let model = excluding_model();
        model.validate().unwrap();
        let prior = State {
            mode: 0,
            coordinates: vec![0.017, 0.092],
        };
        let next = model.observe(&prior, "keep", "fill").unwrap();
        let p = model.probabilities(&next).unwrap();
        assert!(p.iter().all(|x| (0.0..=1.0).contains(x)), "{p:?}");
        assert!(next.coordinates.iter().sum::<f64>() <= 1.0);
        assert_eq!(p[2], 0.0);
        assert!(model.viable(0.0, &next, false).unwrap());
        // Outside the rounding slack is still refused.
        let beyond = State {
            mode: 0,
            coordinates: vec![0.5, 0.5 + 1e-9],
        };
        assert!(model.probabilities(&beyond).is_err());
    }
}

#[cfg(test)]
mod hawkes_basis_tests {
    use super::super::hawkes::{Channel, EventKind, MarkLaw, Parameters};
    use super::*;

    fn constant(intercept: f64) -> Affine {
        Affine {
            intercept,
            coefficients: vec![0.0; 3],
            nonlinear: vec![],
        }
    }
    fn parameters(beta: f64) -> Parameters {
        Parameters {
            beta: vec![beta],
            excitation: vec![vec![vec![0.2]]],
            channels: vec![Channel {
                kind: EventKind::ConsumeAsk,
                cap: 2.0,
                weights: vec![0.0],
                mark_scale: 1.0,
                marks: MarkLaw {
                    bins: vec![],
                    tail_start: 1,
                    tail_probability: 1.0,
                    tail_success: 0.5,
                    tail_offset: 0,
                },
            }],
        }
    }
    fn rate(beta: f64, axis: usize) -> Affine {
        let mut value = constant(0.0);
        value.nonlinear.push(Nonlinear::HawkesMark {
            weight: 1.0,
            parameters: Box::new(parameters(beta)),
            features: vec![constant(1.0)],
            memory_axes: vec![vec![axis]],
            channel: 0,
            mark: None,
            context: super::super::hawkes::MarkContext { bounds: vec![None] },
        });
        value
    }
    fn model() -> Model {
        let mut drift = vec![constant(0.0); 3];
        drift[1].coefficients[1] = -1.0;
        drift[2].coefficients[2] = -2.0;
        Model {
            execution_hash: None,
            identity: Identity {
                venue: "fixed-input".into(),
                account: "basis".into(),
                instrument: "unit".into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            feature_version: "f".into(),
            observation_version: "o".into(),
            calibration_version: "c".into(),
            hidden_states: 2,
            hypotheses: vec![],
            dimension: 3,
            risk_budgets: vec![],
            truncated_axes: vec![],
            modes: vec![Mode {
                resource_rank: 1,
                interventions: vec![],
                terminal: vec![constant(0.0); 2],
                resolved_boundary: None,
                flows: vec![FlowSpec {
                    scheduled: None,
                    id: "wait".into(),
                    plan: Plan::default(),
                    hidden_rates: vec![
                        vec![constant(0.0), constant(0.4)],
                        vec![constant(0.6), constant(0.0)],
                    ],
                    hidden_wealth: vec![vec![constant(0.0); 2]; 2],
                    drift,
                    variance: vec![constant(0.0); 3],
                    factors: vec![],
                    wealth_rate: vec![constant(0.0); 2],
                    observations: vec![MarkedObservation {
                        label: "trade".into(),
                        kernel: vec![
                            vec![rate(1.0, 1), constant(0.0)],
                            vec![constant(0.0), rate(2.0, 2)],
                        ],
                        wealth: vec![vec![constant(0.0); 2]; 2],
                        reset: Reset {
                            couplings: vec![],
                            mode: 0,
                            scale: vec![1.0; 3],
                            shift: vec![0.0; 3],
                        },
                    }],
                }],
            }],
        }
    }
    #[test]
    fn different_beta_memories_and_silence_use_the_same_generator() {
        let model = model();
        model.validate().unwrap();
        let flows = model
            .flows(
                0.0,
                &State {
                    mode: 0,
                    coordinates: vec![0.25, 2.0, 3.0],
                },
            )
            .unwrap();
        // λ=(1.4,1.6), λbar=1.55; A inflow .75*.6-.25*.4.
        let expected = 0.75 * 0.6 - 0.25 * 0.4 + 0.25 * (1.55 - 1.4);
        assert!((flows[0].drift[0] - expected).abs() < 1e-14);
        assert_eq!(&flows[0].drift[1..], &[-2.0, -6.0]);
    }
    #[test]
    fn aliased_beta_or_stale_decay_is_rejected_before_evaluation() {
        let mut aliased = model();
        aliased.modes[0].flows[0].observations[0].kernel[1][1] = rate(2.0, 1);
        assert!(aliased.validate().unwrap_err().contains("share one memory"));
        let mut stale = model();
        stale.modes[0].flows[0].drift[2].coefficients[2] = -1.0;
        assert!(stale.validate().unwrap_err().contains("dynamics differ"));
        let mut stale = model();
        stale.hypotheses = (0..2)
            .map(|k| HiddenHypothesis {
                id: format!("theta{k}"),
                parameter_sha256: "a".repeat(64),
                memory_basis_sha256: "b".repeat(64),
                memory_axes: vec![k + 1],
                support_sha256: "c".repeat(64),
            })
            .collect();
        assert!(
            stale
                .validate()
                .unwrap_err()
                .contains("basis does not match")
        );
    }
    #[test]
    fn attachment_cannot_change_mark_scale_or_apply_an_event_twice() {
        let mut model = model();
        let flow = &mut model.modes[0].flows[0];
        let marks = vec![(
            "trade".into(),
            0,
            super::super::hawkes::Mark {
                quantity: 3,
                offset: 0,
            },
        )];
        let mut wrong = parameters(1.0);
        wrong.channels[0].mark_scale = 2.0;
        assert!(
            attach_hawkes_memory(flow, &wrong, &[vec![1]], &marks)
                .unwrap_err()
                .contains("attachment differs")
        );
        attach_hawkes_memory(flow, &parameters(1.0), &[vec![1]], &marks).unwrap();
        assert_eq!(flow.observations[0].reset.shift[1], 0.75);
        assert!(
            attach_hawkes_memory(flow, &parameters(1.0), &[vec![1]], &marks)
                .unwrap_err()
                .contains("duplicate")
        );
    }
    #[test]
    fn fixed_terminal_value_does_not_imply_an_earlier_exit() {
        let mut model = model();
        let state = State {
            mode: 0,
            coordinates: vec![0.25, 2.0, 3.0],
        };
        model.modes[0].terminal = vec![constant(10.0); 2];
        assert_eq!(model.terminal(10.0, &state).unwrap(), 10.0);
        assert_eq!(model.exit_value(1.0, &state).unwrap(), None);
        assert_eq!(model.stopping_value(1.0, &state).unwrap(), None);
        model.modes[0].resolved_boundary = Some(vec![constant(4.0); 2]);
        assert_eq!(model.stopping_value(1.0, &state).unwrap(), Some(4.0));
    }
}

/// Local observation identity persisted atomically with the joint posterior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationIdentity {
    pub source: String,
    pub epoch: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    pub evidence_sha256: String,
}
/// Record a consumed observation as its source's watermark. Each source's
/// (epoch, sequence) is monotone, so the latest identity alone decides
/// both checks the posterior makes: equal is a duplicate, earlier is a
/// backward watermark. Keeping every past identity would grow without
/// bound on a live feed (and hit `maximum_observations` within minutes).
pub(crate) fn record_consumed(
    consumed: &mut Vec<ObservationIdentity>,
    identity: &ObservationIdentity,
) {
    consumed.retain(|old| {
        old.source != identity.source
            || old.epoch > identity.epoch
            || old.epoch == identity.epoch && old.sequence > identity.sequence
    });
    consumed.push(identity.clone());
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveredFillLeg {
    pub order: super::market::OrderKey,
    pub trade_id: u64,
    pub quantity_atoms: i64,
    pub price_atoms: i64,
    pub fee_atoms: Option<i128>,
    pub fee_residual: i128,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveredCommandCompletion {
    pub order: super::market::OrderKey,
    pub label: String,
    pub total_atoms: i64,
    pub filled_atoms: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum JointObservation {
    Side {
        identity: ObservationIdentity,
    },
    Public {
        identity: ObservationIdentity,
        label: String,
        first_trade_id: Option<u64>,
        last_trade_id: Option<u64>,
    },
    Private {
        identity: ObservationIdentity,
        legs: Vec<DeliveredFillLeg>,
        completions: Vec<DeliveredCommandCompletion>,
    },
    Other {
        identity: ObservationIdentity,
        label: String,
    },
    /// Positive authoritative historical facts queried independently of stream
    /// arrival timing. Missing records or nonterminal status prove no absence.
    Reconciliation {
        identity: ObservationIdentity,
        legs: Vec<DeliveredFillLeg>,
        completions: Vec<DeliveredCommandCompletion>,
    },
    NoMessage {
        receive_ns: u64,
        coverage_complete: bool,
    },
}
impl JointObservation {
    pub fn identity(&self) -> Option<&ObservationIdentity> {
        match self {
            Self::Side { identity }
            | Self::Public { identity, .. }
            | Self::Private { identity, .. }
            | Self::Other { identity, .. }
            | Self::Reconciliation { identity, .. } => Some(identity),
            Self::NoMessage { .. } => None,
        }
    }
    pub fn receive_ns(&self) -> u64 {
        match self {
            Self::NoMessage { receive_ns, .. } => *receive_ns,
            _ => self.identity().expect("observation identity").receive_ns,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PrivateEchoPolicy {
    Reject,
    AncillarySameOrder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CompletionArrivalPolicy {
    AfterFillArrivals,
    IndependentAfterExecution,
}

/// Explicit phase transport. These parameters must be identified jointly with
/// the physical-event law; no deadline or public-only fit implies this law.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationLaw {
    pub evidence_sha256: String,
    /// Whether immutable same-order fields already received are ancillary
    /// echoes of a fresh private arrival. Never another independent hazard.
    pub private_echo_policy: PrivateEchoPolicy,
    /// Identity of physical-time market calibration, distinct from receive-time fitting.
    pub physical_calibration_sha256: String,
    /// Conditional delivery size law; None denotes all remaining atoms.
    pub private_sizes: Vec<NotificationSize>,
    pub hypotheses: Vec<NotificationPhases>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationSize {
    pub quantity_atoms: Option<i64>,
    pub weight: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationPhases {
    pub initial: Vec<f64>,
    pub transitions: Vec<Vec<f64>>,
    pub public_rates: Vec<f64>,
    pub private_rates: Vec<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationLeg {
    pub slot: usize,
    #[serde(deserialize_with = "required_joint_option")]
    pub command: Option<usize>,
    pub quantity_atoms: i64,
    /// Execution price minus the submitted limit, in price atoms. Zero for
    /// a maker at its limit; an IOC may execute at a strictly better price.
    pub price_offset_atoms: i64,
}
fn required_joint_option<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CommandCompletionKind {
    Reduce,
    AmendCancelled,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandCompletionBinding {
    pub kind: CommandCompletionKind,
    pub source_slot: usize,
    #[serde(deserialize_with = "required_joint_option")]
    pub source_command: Option<usize>,
    pub label: String,
    pub arrival_policy: CompletionArrivalPolicy,
    /// Conditional standalone receipt intensities by hypothesis and phase.
    pub rates_per_second: Vec<Vec<f64>>,
    /// Conditional probability that a fill arrival also reports completion.
    /// AfterFillArrivals permits this mark only on the last fill arrival;
    /// IndependentAfterExecution permits it on any fill arrival.
    pub fill_probability: Vec<Vec<f64>>,
}
/// References the physical K, wealth and reset rather than creating another
/// independent fill law. Slot transport preserves stable order identities.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalEventBinding {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    #[serde(deserialize_with = "required_joint_option")]
    pub public_label: Option<String>,
    #[serde(deserialize_with = "required_joint_option")]
    pub completion: Option<CommandCompletionBinding>,
    pub fill_legs: Vec<NotificationLeg>,
    pub destination_slots: Vec<Option<usize>>,
    pub destination_commands: Vec<Option<usize>>,
    pub effect_guard: Vec<(usize, CommandEffect)>,
    pub priority_guard: Vec<usize>,
    pub price_guard: Vec<JointPriceGuard>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointLaw {
    #[serde(deserialize_with = "required_joint_option")]
    pub path_risk: Option<crate::risk::PathRiskContract>,
    pub lot_atoms: i64,
    pub catalog: Vec<super::parametric::CatalogMode>,
    pub other_events: Vec<JointOtherBinding>,
    pub interventions: Vec<JointInterventionBinding>,
    pub schema: u32,
    pub maximum_branches: usize,
    pub maximum_pending: usize,
    pub maximum_observations: usize,
    pub delivery: NotificationLaw,
    pub events: Vec<PhysicalEventBinding>,
    pub command_activations: Vec<CommandActivationBinding>,
    pub local_execution: Vec<JointLocalExecutionBinding>,
    pub order_price_fields: Vec<Vec<Affine>>,
    pub command_price_fields: Vec<Vec<Option<Affine>>>,
    /// Derived, never serialized: see `JointLawCache`.
    #[serde(skip)]
    pub cache: JointLawCache,
}
/// Per-instance memo of facts that depend only on the immutable law (and
/// the immutable model it is released with). A clone starts empty.
#[derive(Debug, Default)]
pub struct JointLawCache {
    /// Address of the model this law instance was fully validated against.
    validated: std::sync::OnceLock<usize>,
    /// Physical event indices by source mode, in law order.
    mode_events: std::sync::OnceLock<Vec<Vec<usize>>>,
    /// The model's point-event part (`Model::joint_point_model`) and the
    /// address of the model it was derived from.
    point_model: std::sync::OnceLock<(usize, Box<Model>)>,
    /// Whether `catalog` equals the execution catalog's own modes at `lot`.
    catalog_checked: std::sync::OnceLock<(usize, i64, bool)>,
}
impl Clone for JointLawCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointOtherBinding {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    pub destination_slots: Vec<Option<usize>>,
    pub destination_commands: Vec<Option<usize>>,
    pub effect_guard: Vec<(usize, CommandEffect)>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CommandEffect {
    NotEffective,
    Effective,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum JointCommandIdentity {
    Canonical(u64),
    Planned {
        action: String,
        index: usize,
        sequence: u64,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointCommandBinding {
    pub identity: JointCommandIdentity,
    #[serde(deserialize_with = "required_joint_option")]
    pub target: Option<JointOrderBinding>,
    #[serde(deserialize_with = "required_joint_option")]
    pub result: Option<JointOrderBinding>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum JointPriceGuard {
    CommandCrossesBook {
        command: usize,
        best_bid_axis: usize,
        best_ask_axis: usize,
        crosses: bool,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandActivationBinding {
    pub price_guard: Vec<JointPriceGuard>,
    pub mode: usize,
    pub command: usize,
    pub rates_per_theta: Vec<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointLocalExecutionBinding {
    pub mode: usize,
    pub command: usize,
    pub status: crate::engine::CommandStatus,
    pub reset: Reset,
    pub destination_slots: Vec<Option<usize>>,
    pub destination_commands: Vec<Option<usize>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointExecutionInitial {
    pub order_keys: Vec<Option<JointOrderBinding>>,
    pub commands: Vec<JointCommandBinding>,
    pub command_effects: Vec<CommandEffect>,
    pub order_priority: Vec<Option<u64>>,
    pub next_priority: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum JointOrderIdentity {
    Canonical(super::market::OrderKey),
    Planned {
        action: String,
        slot: usize,
        sequence: u64,
        generation: u64,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointInterventionBinding {
    pub mode: usize,
    pub action: String,
    pub destination_slots: Vec<Option<usize>>,
    pub new_slots: Vec<(usize, i8)>,
    pub destination_commands: Vec<Option<usize>>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointOrderBinding {
    pub key: JointOrderIdentity,
    pub side: i8,
    pub price_atoms: Option<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingFillLeg {
    pub order: JointOrderBinding,
    pub price_offset_atoms: i64,
    pub quantity_atoms: i64,
    pub delivered_atoms: i64,
    /// Notification quantities emitted during an unobserved source gap.
    pub lost_atoms: i64,
    pub deliveries: Vec<DeliveredFillLeg>,
    /// Historical query records whose stream notifications have not arrived.
    pub reconciliations: Vec<DeliveredFillLeg>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingCommandCompletion {
    pub order: JointOrderBinding,
    pub total_atoms: i64,
    pub filled_atoms: i64,
    /// Authoritative query revealed this physical terminal outcome without
    /// consuming the first stream notification or its hazard.
    pub queried: bool,
    pub received: bool,
    pub lost: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingNotification {
    pub event: usize,
    pub phase: usize,
    /// Diagnostic physical occurrence time. Delivery uses the current phase,
    /// with age represented by that phase rather than this historical stamp.
    pub occurred_at: f64,
    pub public_range: Option<(u64, u64)>,
    pub public_received: bool,
    /// Emitted while the observer had no source coverage; never observed evidence.
    pub public_lost: bool,
    #[serde(deserialize_with = "required_joint_option")]
    pub completion: Option<PendingCommandCompletion>,
    pub fills: Vec<PendingFillLeg>,
}
/// A received terminal claim is not a live quote. Its missing individual
/// fills remain identifiable by the original order generation, side and limit.
/// Only authoritative individual fills advance accounted_atoms and inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownTerminalClaim {
    pub order: JointOrderBinding,
    pub total_atoms: i64,
    pub filled_atoms: i64,
    pub accounted_atoms: i64,
}

/// Conditional theta/effect state times mass is one joint posterior. Physical
/// inventory, price coordinates and risk resources remain branch-specific.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointBranch {
    pub mass: f64,
    /// Complete conditional theta measure; State posterior coordinates are diagnostic only.
    pub theta: ThetaMeasure,
    #[serde(deserialize_with = "required_joint_option")]
    pub path_risk: Option<crate::risk::PathRiskState>,
    pub state: State,
    pub pending: Vec<PendingNotification>,
    pub order_keys: Vec<Option<JointOrderBinding>>,
    pub commands: Vec<JointCommandBinding>,
    pub command_effects: Vec<CommandEffect>,
    pub order_priority: Vec<Option<u64>>,
    pub next_priority: u64,
    pub accrued_wealth: f64,
    /// Conditional covariance of the linear-Gaussian coordinates, whose
    /// conditional mean is in `state.coordinates` (`gaussian`). None: every
    /// coordinate is a point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covariance: Option<BranchCovariance>,
    /// Poisson measure of pure public market events whose notification is
    /// still in flight (`unnotified`), sorted by public label.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unnotified: Vec<UnnotifiedPublic>,
}
fn project_theta(state: &mut State, theta: &ThetaMeasure) -> Result<()> {
    let probabilities = theta.probabilities()?;
    let prefix = state
        .coordinates
        .get_mut(..probabilities.len() - 1)
        .ok_or("joint diagnostic theta dimension mismatch")?;
    prefix.copy_from_slice(&probabilities[..probabilities.len() - 1]);
    qvi::project_posterior_prefix(prefix)
}
impl JointBranch {
    pub fn set_theta(&mut self, theta: ThetaMeasure) -> Result<()> {
        project_theta(&mut self.state, &theta)?;
        self.theta = theta;
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointPosterior {
    pub known_mode: usize,
    pub known_order_keys: Vec<Option<JointOrderBinding>>,
    pub known_commands: Vec<JointCommandBinding>,
    pub known_coordinates: Vec<f64>,
    pub time: f64,
    pub branches: Vec<JointBranch>,
    pub consumed: Vec<ObservationIdentity>,
    pub confirmed_fills: Vec<DeliveredFillLeg>,
    /// Arrival deduplication is distinct from accounting/query confirmation.
    pub received_fills: Vec<DeliveredFillLeg>,
    /// Stable order generation and terminal label; retries are not new arrivals.
    pub completed_commands: Vec<DeliveredCommandCompletion>,
    /// Positive terminal facts confirmed by query or stream, distinct from
    /// completed_commands, which records first stream delivery only.
    pub confirmed_completions: Vec<DeliveredCommandCompletion>,
    pub terminal_claims: Vec<KnownTerminalClaim>,
}
impl JointPosterior {
    /// Reuse the common observable facts when the transition has already
    /// constructed its physical support.
    fn with_branches(&self, branches: Vec<JointBranch>) -> Self {
        Self {
            known_mode: self.known_mode,
            known_order_keys: self.known_order_keys.clone(),
            known_commands: self.known_commands.clone(),
            known_coordinates: self.known_coordinates.clone(),
            time: self.time,
            branches,
            consumed: self.consumed.clone(),
            confirmed_fills: self.confirmed_fills.clone(),
            received_fills: self.received_fills.clone(),
            completed_commands: self.completed_commands.clone(),
            confirmed_completions: self.confirmed_completions.clone(),
            terminal_claims: self.terminal_claims.clone(),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointTransition {
    pub posterior: JointPosterior,
    pub log_likelihood: f64,
    pub expected_wealth: f64,
    /// Numerical convergence diagnostics are not certified operator bounds.
    pub error: Option<f64>,
}
impl JointLaw {
    /// Physical events whose source mode is `mode`, with their law index.
    pub fn events_of(&self, mode: usize) -> impl Iterator<Item = (usize, &PhysicalEventBinding)> {
        let index = self.cache.mode_events.get_or_init(|| {
            let mut index: Vec<Vec<usize>> = Vec::new();
            for (event, binding) in self.events.iter().enumerate() {
                if binding.mode >= index.len() {
                    index.resize(binding.mode + 1, Vec::new());
                }
                index[binding.mode].push(event);
            }
            index
        });
        index
            .get(mode)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .map(|event| (*event, &self.events[*event]))
    }
    /// Whether this law's materialized `catalog` equals `execution`'s modes
    /// at `lot`, computed once per (law instance, catalog instance, lot).
    pub fn catalog_is(&self, execution: &super::parametric::Catalog, lot: i64) -> bool {
        let identity = execution as *const super::parametric::Catalog as usize;
        let (owner, checked_lot, equal) = self.cache.catalog_checked.get_or_init(|| {
            (
                identity,
                lot,
                execution
                    .modes(lot)
                    .is_ok_and(|modes| modes == self.catalog),
            )
        });
        *owner == identity && *checked_lot == lot && *equal
    }
    /// `model.joint_point_model()`, built once per law instance: it clones
    /// every mode of the model and ran on every received frame.
    pub(super) fn point_model<'a>(&'a self, model: &'a Model) -> std::borrow::Cow<'a, Model> {
        let identity = model as *const Model as usize;
        let (owner, point) = self
            .cache
            .point_model
            .get_or_init(|| (identity, Box::new(model.joint_point_model())));
        if *owner == identity {
            std::borrow::Cow::Borrowed(point.as_ref())
        } else {
            std::borrow::Cow::Owned(model.joint_point_model())
        }
    }
    /// The full structural validation, once per (law instance, model
    /// instance): both are immutable inside a released artifact, and this
    /// ran on every received frame (about 0.8 ms each on the Tokyo release).
    pub fn validate(&self, model: &Model) -> Result<()> {
        let identity = model as *const Model as usize;
        if self.cache.validated.get() == Some(&identity) {
            return Ok(());
        }
        self.validate_uncached(model)?;
        let _ = self.cache.validated.set(identity);
        Ok(())
    }
    fn validate_uncached(&self, model: &Model) -> Result<()> {
        if let Some(contract) = &self.path_risk {
            contract.validate()?;
        }
        if self.schema != 4
            || model.hidden_states == 0
            || self.lot_atoms <= 0
            || self.catalog.len() != model.modes.len()
            || self.maximum_branches == 0
            || self.maximum_pending == 0
            || self.maximum_observations == 0
            || self.delivery.evidence_sha256.len() != 64
            || !self
                .delivery
                .evidence_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            || self.delivery.physical_calibration_sha256.len() != 64
            || !self
                .delivery
                .physical_calibration_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            || self.delivery.private_sizes.is_empty()
            || self.delivery.private_sizes.iter().any(|p| {
                p.quantity_atoms.is_some_and(|q| q <= 0) || !p.weight.is_finite() || p.weight < 0.0
            })
            || (self
                .delivery
                .private_sizes
                .iter()
                .map(|p| p.weight)
                .sum::<f64>()
                - 1.0)
                .abs()
                > 1e-12
            || self.delivery.hypotheses.len() != model.hidden_states
            || self.events.is_empty()
        {
            return Err("incomplete joint notification contract".into());
        }
        self.validate_commands(model)?;
        let phases = self.delivery.hypotheses[0].initial.len();
        for law in &self.delivery.hypotheses {
            if phases == 0
                || law.initial.len() != phases
                || law.transitions.len() != phases
                || law.transitions.iter().any(|r| r.len() != phases)
                || law.public_rates.len() != phases
                || law.private_rates.len() != phases
                || law
                    .initial
                    .iter()
                    .chain(law.transitions.iter().flatten())
                    .chain(&law.public_rates)
                    .chain(&law.private_rates)
                    .any(|x| !x.is_finite() || *x < 0.0)
                || (law.initial.iter().sum::<f64>() - 1.0).abs() > 1e-12
            {
                return Err("invalid explicit notification phase law".into());
            }
        }
        let mut sizes = std::collections::BTreeSet::new();
        if self
            .delivery
            .private_sizes
            .iter()
            .any(|p| !sizes.insert(p.quantity_atoms))
        {
            return Err("duplicate private notification size support".into());
        }
        let mut signatures = std::collections::BTreeSet::new();
        if self.catalog.iter().any(|c| {
            c.name.is_empty()
                || c.signature.is_empty()
                || !signatures.insert(c.signature.clone())
                || c.sides.iter().any(|(side, _)| ![-1, 1].contains(side))
        }) {
            return Err("invalid joint catalog identity".into());
        }
        let transport =
            |source: usize, destination: usize, slots: &[Option<usize>]| -> Result<()> {
                let source = self
                    .catalog
                    .get(source)
                    .ok_or("joint transport source absent")?;
                let destination = self
                    .catalog
                    .get(destination)
                    .ok_or("joint transport destination absent")?;
                let mut seen = std::collections::BTreeSet::new();
                if slots.len() != destination.sides.len() {
                    return Err("joint transport dimensions differ".into());
                }
                for (slot, from) in slots.iter().enumerate() {
                    if let Some(from) = from {
                        if *from >= source.sides.len()
                            || source.sides[*from].0 != destination.sides[slot].0
                            || !seen.insert(*from)
                        {
                            return Err("invalid joint slot transport".into());
                        }
                    }
                }
                Ok(())
            };
        let mut seen = std::collections::BTreeSet::new();
        for e in &self.events {
            if e.public_label.as_ref().is_some_and(|s| s.is_empty())
                || e.public_label.is_none() && e.completion.is_none()
                || !seen.insert((e.mode, e.flow.clone(), e.label.clone()))
            {
                return Err("invalid or duplicate physical observation binding".into());
            }
            let mark = model
                .modes
                .get(e.mode)
                .and_then(|m| m.flows.iter().find(|f| f.id == e.flow))
                .and_then(|f| f.observations.iter().find(|m| m.label == e.label))
                .ok_or("physical event absent from joint kernel")?;
            transport(e.mode, mark.reset.mode, &e.destination_slots)?;
            self.command_transport(e.mode, mark.reset.mode, &e.destination_commands)?;
            self.validate_effect_guard(e.mode, &e.effect_guard)?;
            self.validate_price_guards(model, e.mode, &e.price_guard)?;
            let mut priority_slots = std::collections::BTreeSet::new();
            let mut priority_side = None;
            for slot in &e.priority_guard {
                let side = self.catalog[e.mode]
                    .sides
                    .get(*slot)
                    .ok_or("physical priority guard slot absent")?
                    .0;
                if !priority_slots.insert(*slot) || priority_side.is_some_and(|s| s != side) {
                    return Err("physical priority guard mixes sides or repeats slots".into());
                }
                priority_side = Some(side);
            }
            if e.completion.is_none()
                && e.priority_guard.is_empty()
                && e.fill_legs.iter().any(|fill| {
                    self.catalog[e.mode]
                        .sides
                        .get(fill.slot)
                        .is_some_and(|(side, _)| {
                            self.catalog[e.mode]
                                .sides
                                .iter()
                                .filter(|(s, state)| {
                                    s == side
                                        && matches!(
                                            state,
                                            super::parametric::SideState::Order { .. }
                                        )
                                })
                                .count()
                                > 1
                        })
                })
            {
                return Err(
                    "multiple own orders require explicit physical price-time priority guard"
                        .into(),
                );
            }
            if let Some(completion) = &e.completion {
                use super::parametric::{OrderPending, SideState};
                let (side, source) = self.catalog[e.mode]
                    .sides
                    .get(completion.source_slot)
                    .ok_or("IOC completion slot absent")?;
                let SideState::Order {
                    total_lots,
                    filled_lots,
                    pending,
                    reduce_only,
                    ..
                } = source
                else {
                    return Err("completion source requires an order".into());
                };
                match completion.kind {
                    CommandCompletionKind::Reduce => {
                        if !matches!(
                            pending,
                            OrderPending::Reduce(
                                crate::engine::CommandStatus::Attempted
                                    | crate::engine::CommandStatus::Unknown
                            )
                        ) || !reduce_only
                        {
                            return Err(
                                "reduce completion requires a sent reduce-only order".into()
                            );
                        }
                        if let Some(command) = completion.source_command {
                            let descriptor = self.catalog[e.mode]
                                .commands
                                .get(command)
                                .ok_or("completion command absent")?;
                            if !matches!(
                                descriptor.action,
                                super::parametric::CatalogCommandAction::Reduce { .. }
                            ) || commands::command_slot(self, e.mode, descriptor.action.order())?
                                != Some(completion.source_slot)
                                || !e
                                    .effect_guard
                                    .contains(&(command, CommandEffect::Effective))
                            {
                                return Err(
                                    "reduce completion requires its effective command guard".into(),
                                );
                            }
                        } else if !self.catalog[e.mode].commands.is_empty() {
                            return Err("completion command identity omitted".into());
                        }
                    }
                    CommandCompletionKind::AmendCancelled => {
                        let command = completion
                            .source_command
                            .ok_or("amend cancellation command absent")?;
                        let descriptor = self.catalog[e.mode]
                            .commands
                            .get(command)
                            .ok_or("amend cancellation command absent")?;
                        let super::parametric::CatalogCommandAction::Amend {
                            total_lots: requested,
                            ..
                        } = descriptor.action
                        else {
                            return Err("amend cancellation requires an amend command".into());
                        };
                        let mut expected =
                            super::parametric::CatalogTransport::from_mode(&self.catalog[e.mode]);
                        expected.remove_order(completion.source_slot)?;
                        expected.normalize();
                        let destination = &self.catalog[mark.reset.mode];
                        let expected_reset =
                            expected.price_reset(self, e.mode, mark.reset.mode, model.dimension)?;
                        if expected.state.inventory_lots != destination.inventory_lots
                            || expected.state.sides != destination.sides
                            || expected.state.commands != destination.commands
                            || expected.destination_slots != e.destination_slots
                            || expected.destination_commands != e.destination_commands
                            || expected_reset.scale != mark.reset.scale
                            || expected_reset.shift != mark.reset.shift
                            || expected_reset.couplings != mark.reset.couplings
                        {
                            return Err(
                                "amend cancellation differs from physical order removal".into()
                            );
                        }
                        let quantity_cancels = requested <= *filled_lots;
                        let price_cancels = e.price_guard.iter().any(|g| matches!(g, JointPriceGuard::CommandCrossesBook { command: c, crosses: true, .. } if *c == command));
                        let failure = if !matches!(
                            descriptor.status,
                            crate::engine::CommandStatus::Attempted
                                | crate::engine::CommandStatus::Unknown
                        ) {
                            Some("command not in flight")
                        } else if commands::command_slot(self, e.mode, descriptor.action.order())?
                            != Some(completion.source_slot)
                        {
                            Some("command targets another slot")
                        } else if !e
                            .effect_guard
                            .contains(&(command, CommandEffect::NotEffective))
                        {
                            Some("missing not-yet-effective guard")
                        } else if !e.destination_commands.contains(&Some(command)) {
                            Some("command not retained")
                        } else if !quantity_cancels && !price_cancels {
                            Some("neither quantity nor price cancels the order")
                        } else if !e.fill_legs.is_empty() {
                            Some("fill legs on a cancellation")
                        } else if e.public_label.is_some() {
                            Some("public label on a private cancellation")
                        } else if completion
                            .fill_probability
                            .iter()
                            .flatten()
                            .any(|p| *p != 0.0)
                        {
                            Some("nonzero fill probability")
                        } else if mark.wealth.iter().flatten().any(|w| {
                            w.intercept != 0.0
                                || w.coefficients.iter().any(|v| *v != 0.0)
                                || !w.nonlinear.is_empty()
                        }) {
                            Some("nonzero wealth")
                        } else {
                            None
                        };
                        if let Some(failure) = failure {
                            return Err(format!(
                                "invalid physical amend cancellation contract ({failure}; mode {}, label {})",
                                e.mode, e.label
                            ));
                        }
                    }
                }
                let q = self.catalog[e.mode].inventory_lots;
                let fills = e.fill_legs.iter().try_fold(0_i64, |sum, fill| {
                    if fill.slot != completion.source_slot
                        || fill.quantity_atoms % self.lot_atoms != 0
                    {
                        return Err("IOC fill differs from its completion order".to_string());
                    }
                    sum.checked_add(fill.quantity_atoms / self.lot_atoms)
                        .ok_or_else(|| "IOC quantity overflow".to_string())
                })?;
                if completion.label.is_empty()
                    || completion.rates_per_second.len() != model.hidden_states
                    || completion.fill_probability.len() != model.hidden_states
                    || completion
                        .rates_per_second
                        .iter()
                        .any(|row| row.len() != phases)
                    || completion
                        .fill_probability
                        .iter()
                        .any(|row| row.len() != phases)
                    || completion
                        .fill_probability
                        .iter()
                        .flatten()
                        .any(|p| !p.is_finite() || !(0.0..=1.0).contains(p))
                    || completion
                        .rates_per_second
                        .iter()
                        .flatten()
                        .any(|r| !r.is_finite() || *r < 0.0)
                    || matches!(completion.kind, CommandCompletionKind::Reduce)
                        && i128::from(q) * i128::from(*side) >= 0
                    || fills > total_lots - filled_lots
                    || matches!(completion.kind, CommandCompletionKind::Reduce)
                        && i128::from(fills) > i128::from(q).abs()
                    || q.checked_add(i64::from(*side) * fills)
                        != Some(self.catalog[mark.reset.mode].inventory_lots)
                    || e.destination_slots
                        .iter()
                        .any(|slot| *slot == Some(completion.source_slot))
                {
                    return Err("invalid branchwise IOC execution or completion law".into());
                }
            }
            let mut filled = std::collections::BTreeSet::new();
            for fill in &e.fill_legs {
                let side = self.catalog[e.mode]
                    .sides
                    .get(fill.slot)
                    .ok_or("physical fill slot absent")?;
                if fill.quantity_atoms <= 0
                    || !filled.insert(fill.slot)
                    || !matches!(side.1, super::parametric::SideState::Order { .. })
                    || i128::from(side.0) * i128::from(fill.price_offset_atoms) > 0
                    || e.completion.is_none() && fill.price_offset_atoms != 0
                {
                    return Err("invalid physical fill binding".into());
                }
            }
        }
        for e in &self.other_events {
            if !seen.insert((e.mode, e.flow.clone(), e.label.clone())) {
                return Err("duplicate joint event transport".into());
            }
            let mark = model
                .modes
                .get(e.mode)
                .and_then(|m| m.flows.iter().find(|f| f.id == e.flow))
                .and_then(|f| f.observations.iter().find(|m| m.label == e.label))
                .ok_or("other event absent from joint kernel")?;
            transport(e.mode, mark.reset.mode, &e.destination_slots)?;
            self.command_transport(e.mode, mark.reset.mode, &e.destination_commands)?;
            self.validate_effect_guard(e.mode, &e.effect_guard)?;
        }
        for (mode, m) in model.modes.iter().enumerate() {
            for f in &m.flows {
                for mark in &f.observations {
                    if !seen.contains(&(mode, f.id.clone(), mark.label.clone())) {
                        return Err("unbound joint observation event".into());
                    }
                }
            }
        }
        let mut actions = std::collections::BTreeSet::new();
        for e in &self.interventions {
            if !actions.insert((e.mode, e.action.clone())) {
                return Err("duplicate joint intervention transport".into());
            }
            let action = model
                .modes
                .get(e.mode)
                .and_then(|m| m.interventions.iter().find(|a| a.id == e.action))
                .ok_or("joint intervention absent from kernel")?;
            transport(e.mode, action.reset.mode, &e.destination_slots)?;
            self.command_transport(e.mode, action.reset.mode, &e.destination_commands)?;
            let mut new = std::collections::BTreeSet::new();
            for (slot, side) in &e.new_slots {
                if *slot >= e.destination_slots.len()
                    || e.destination_slots[*slot].is_some()
                    || self.catalog[action.reset.mode].sides[*slot].0 != *side
                    || !new.insert(*slot)
                {
                    return Err("invalid new order transport".into());
                }
            }
        }
        for (mode, m) in model.modes.iter().enumerate() {
            for a in &m.interventions {
                if !actions.contains(&(mode, a.id.clone())) {
                    return Err("unbound joint intervention".into());
                }
            }
        }
        Ok(())
    }
}
impl Model {
    /// Production Joint risk consumes the complete conditional measure.
    /// Generic State's simplex prefix is never read back into this predicate.
    pub fn joint_viable(&self, branch: &JointBranch, terminal: bool) -> Result<bool> {
        let state = &branch.state;
        branch.theta.validate(self.hidden_states)?;
        if state.mode >= self.modes.len()
            || state.coordinates.len() != self.dimension
            || state.coordinates.iter().any(|v| !v.is_finite())
        {
            return Err("invalid joint physical state dimensions".into());
        }
        for budget in &self.risk_budgets {
            let resource = state.coordinates[budget.axis];
            if resource < budget.minimum || resource > budget.maximum {
                return Ok(false);
            }
            if terminal {
                let values = budget.terminal_loss[state.mode]
                    .iter()
                    .map(|value| value.at(&state.coordinates))
                    .collect::<Result<Vec<_>>>()?;
                if branch.theta.compare_expectation(&values, 0.0)? == std::cmp::Ordering::Less {
                    return Err("invalid terminal risk loss".into());
                }
                if branch.theta.compare_expectation(&values, resource)?
                    == std::cmp::Ordering::Greater
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
    fn joint_terminal(&self, branch: &JointBranch) -> Result<f64> {
        if !self.joint_viable(branch, true)? {
            return Err("terminal path-risk claim exceeds remaining delegated resource".into());
        }
        let values = self.modes[branch.state.mode]
            .terminal
            .iter()
            .map(|value| value.at(&branch.state.coordinates))
            .collect::<Result<Vec<_>>>()?;
        branch.theta.expectation(&values)
    }
    pub fn joint_prior(
        &self,
        law: &JointLaw,
        mut state: State,
        theta: ThetaMeasure,
        initial_risk: Option<crate::risk::PathRiskInitial>,
        time: f64,
        execution: JointExecutionInitial,
    ) -> Result<JointPosterior> {
        law.validate(self)?;
        theta.validate(self.hidden_states)?;
        project_theta(&mut state, &theta)?;
        let p = JointPosterior {
            known_mode: state.mode,
            known_order_keys: execution.order_keys.clone(),
            known_commands: execution.commands.clone(),
            known_coordinates: state.coordinates.clone(),
            time,
            branches: vec![JointBranch {
                mass: 1.0,
                theta,
                path_risk: path_risk::initial(law, initial_risk)?,
                state,
                pending: vec![],
                order_keys: execution.order_keys,
                commands: execution.commands,
                command_effects: execution.command_effects,
                order_priority: execution.order_priority,
                next_priority: execution.next_priority,
                accrued_wealth: 0.0,
                covariance: None,
                unnotified: vec![],
            }],
            consumed: vec![],
            confirmed_fills: vec![],
            received_fills: vec![],
            completed_commands: vec![],
            confirmed_completions: vec![],
            terminal_claims: vec![],
        };
        self.validate_joint(law, &p)?;
        Ok(p)
    }
    pub fn validate_joint(&self, law: &JointLaw, p: &JointPosterior) -> Result<()> {
        self.validate_joint_support(law, p, Some(law.maximum_branches))
    }

    fn validate_joint_support(
        &self,
        law: &JointLaw,
        p: &JointPosterior,
        maximum_branches: Option<usize>,
    ) -> Result<()> {
        if p.known_mode >= self.modes.len()
            || p.known_coordinates.len() != self.dimension
            || p.known_coordinates.iter().any(|v| !v.is_finite())
            || !p.time.is_finite()
            || p.branches.is_empty()
            || p.known_commands.len()
                != law
                    .catalog
                    .get(p.known_mode)
                    .map_or(usize::MAX, |m| m.commands.len())
        {
            return Err("invalid joint posterior dimensions or clock".into());
        }
        if maximum_branches.is_some_and(|maximum| p.branches.len() > maximum)
            || p.consumed.len() > law.maximum_observations
            || p.confirmed_fills.len() > law.maximum_observations
            || p.received_fills.len() > law.maximum_observations
            || p.completed_commands.len() > law.maximum_observations
            || p.confirmed_completions.len() > law.maximum_observations
            || p.terminal_claims.len() > law.maximum_observations
        {
            return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
        }
        let mut total = 0.0;
        for b in &p.branches {
            b.validate_path(law, p.time)?;
            b.theta.validate(self.hidden_states)?;
            b.validate_commands(law)?;
            if b.state.mode >= self.modes.len()
                || b.state.coordinates.len() != self.dimension
                || b.state.coordinates.iter().any(|v| !v.is_finite())
            {
                return Err("invalid joint physical state dimensions".into());
            }
            let mut diagnostic = b.state.clone();
            project_theta(&mut diagnostic, &b.theta)?;
            if diagnostic.coordinates[..self.hidden_states - 1]
                != b.state.coordinates[..self.hidden_states - 1]
            {
                return Err(
                    "joint diagnostic theta projection disagrees with complete measure".into(),
                );
            }
            if !b.mass.is_finite() || b.mass <= 0.0 || !b.accrued_wealth.is_finite() {
                return Err("invalid joint branch probability or wealth".into());
            }
            b.validate_unnotified(self.hidden_states - 1, self.dimension)?;
            if let Some(covariance) = &b.covariance {
                covariance.validate(self.hidden_states - 1, self.dimension)?;
                if law.path_risk.is_some() {
                    return Err("Gaussian joint branch under a path-risk contract".into());
                }
            }
            if b.pending.len() > law.maximum_pending {
                return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
            }
            if b.order_keys.len() != law.catalog[b.state.mode].sides.len() {
                return Err("physical order binding and catalog dimensions differ".into());
            }
            for order in p
                .known_order_keys
                .iter()
                .flatten()
                .chain(b.order_keys.iter().flatten())
                .chain(b.pending.iter().flat_map(|p| {
                    p.fills
                        .iter()
                        .map(|f| &f.order)
                        .chain(p.completion.iter().map(|c| &c.order))
                }))
            {
                if ![-1, 1].contains(&order.side)
                    || match &order.key {
                        JointOrderIdentity::Canonical(_) => {
                            order.price_atoms.is_some_and(|p| p <= 0)
                        }
                        JointOrderIdentity::Planned { action, .. } => {
                            action.is_empty() || order.price_atoms.is_some()
                        }
                    }
                {
                    return Err("invalid canonical/planned joint order binding".into());
                }
            }
            total += b.mass;
            let mut branch_records = std::collections::BTreeSet::new();
            for pending in &b.pending {
                if pending.event >= law.events.len()
                    || pending.phase >= law.delivery.hypotheses[0].initial.len()
                    || !pending.occurred_at.is_finite()
                    || pending.occurred_at > p.time
                    || pending.public_received && pending.public_lost
                    || pending
                        .public_range
                        .is_some_and(|(first, last)| first > last)
                    || pending.fills.iter().any(|f| {
                        f.quantity_atoms <= 0
                            || f.delivered_atoms < 0
                            || f.lost_atoms < 0
                            || f.delivered_atoms
                                .checked_add(f.lost_atoms)
                                .is_none_or(|q| q > f.quantity_atoms)
                    })
                {
                    return Err("invalid pending joint notification".into());
                }
                let event = &law.events[pending.event];
                if pending.completion.is_some() != event.completion.is_some()
                    || event.public_label.is_none()
                        && (!pending.public_received
                            || pending.public_lost
                            || pending.public_range.is_some())
                    || pending
                        .completion
                        .as_ref()
                        .is_some_and(|c| c.received && c.lost)
                {
                    return Err(
                        "pending completion or public channel differs from event law".into(),
                    );
                }
                if let (Some(completion), Some(contract)) = (&pending.completion, &event.completion)
                {
                    if completion.order.side
                        != law.catalog[event.mode].sides[contract.source_slot].0
                        || (completion.total_atoms, completion.filled_atoms)
                            != completion_quantities(law, pending.event)?
                    {
                        return Err(
                            "pending IOC completion side differs from its physical source".into(),
                        );
                    }
                }
                if let Some(completion) = pending.completion.as_ref().filter(|c| c.queried) {
                    if p.known_order_keys
                        .iter()
                        .flatten()
                        .any(|o| o.key == completion.order.key)
                    {
                        return Err("queried terminal remains an observable live order".into());
                    }
                    let residue = b
                        .pending
                        .iter()
                        .flat_map(|notification| &notification.fills)
                        .filter(|f| f.order.key == completion.order.key)
                        .try_fold(0_i64, |sum, f| {
                            sum.checked_add(available_fill_atoms(f)?)
                                .ok_or_else(|| "queried terminal residue overflow".to_string())
                        })?;
                    if residue > 0
                        && !p.terminal_claims.iter().any(|claim| {
                            claim.order == completion.order
                                && claim.total_atoms == completion.total_atoms
                                && claim.filled_atoms == completion.filled_atoms
                                && claim.filled_atoms - claim.accounted_atoms == residue
                        })
                    {
                        return Err("queried terminal lacks its unresolved accounting claim".into());
                    }
                }
                if pending.fills.len() != event.fill_legs.len() {
                    return Err("pending physical leg count differs from its event".into());
                }
                for (fill, leg) in pending.fills.iter().zip(&event.fill_legs) {
                    if fill.quantity_atoms != leg.quantity_atoms
                        || fill.price_offset_atoms != leg.price_offset_atoms
                        || fill.order.side != law.catalog[event.mode].sides[leg.slot].0
                    {
                        return Err(
                            "pending fill quantity, price or side differs from physical event"
                                .into(),
                        );
                    }
                    if let Some(completion) = &pending.completion {
                        if fill.order != completion.order {
                            return Err("IOC pending fill and terminal identities differ".into());
                        }
                    }
                    pending_fill_price(fill)?;
                    if i128::from(fill.order.side) * i128::from(fill.price_offset_atoms) > 0 {
                        return Err("pending execution price violates submitted limit".into());
                    }
                    if fill.deliveries.len() > law.maximum_observations
                        || fill.reconciliations.len() > law.maximum_observations
                    {
                        return Err(
                            format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into()
                        );
                    }
                    let delivered = recorded_fill_quantity(&fill.deliveries)?;
                    let reconciled = recorded_fill_quantity(&fill.reconciliations)?;
                    if delivered > fill.delivered_atoms
                        || fill
                            .delivered_atoms
                            .checked_add(reconciled)
                            .is_none_or(|quantity| quantity > fill.quantity_atoms)
                    {
                        return Err("joint fill records exceed physical quantity".into());
                    }
                    for record in fill.deliveries.iter().chain(&fill.reconciliations) {
                        validate_fill_record(record)?;
                        if fill.order.key != JointOrderIdentity::Canonical(record.order.clone())
                            || pending_fill_price(fill)? != Some(record.price_atoms)
                            || pending.public_range.is_some_and(|(first, last)| {
                                record.trade_id < first || record.trade_id > last
                            })
                            || !branch_records.insert((record.order.clone(), record.trade_id))
                        {
                            return Err("conflicting joint pending fill identity".into());
                        }
                    }
                }
            }
        }
        for records in [&p.confirmed_fills, &p.received_fills] {
            let mut identities = std::collections::BTreeSet::new();
            for record in records {
                validate_fill_record(record)?;
                if !identities.insert((record.order.clone(), record.trade_id)) {
                    return Err("duplicate joint authoritative fill record".into());
                }
            }
        }
        for records in [&p.completed_commands, &p.confirmed_completions] {
            let mut completed = std::collections::BTreeSet::new();
            for completion in records {
                if completion.label.trim().is_empty()
                    || completion.total_atoms <= 0
                    || completion.filled_atoms < 0
                    || completion.filled_atoms > completion.total_atoms
                    || !completed.insert(completion.order.clone())
                    || !law.events.iter().any(|event| {
                        event
                            .completion
                            .as_ref()
                            .is_some_and(|c| c.label == completion.label)
                    })
                {
                    return Err("invalid or duplicate completed command record".into());
                }
            }
        }
        if p.completed_commands
            .iter()
            .any(|c| !p.confirmed_completions.contains(c))
        {
            return Err("received terminal lacks matching authoritative confirmation".into());
        }
        let mut claim_keys = Vec::new();
        for claim in &p.terminal_claims {
            if claim.total_atoms <= 0
                || claim.filled_atoms < 0
                || claim.filled_atoms > claim.total_atoms
                || claim.accounted_atoms < 0
                || claim.accounted_atoms >= claim.filled_atoms
                || ![-1, 1].contains(&claim.order.side)
                || claim_keys.contains(&claim.order.key)
                || p.known_order_keys
                    .iter()
                    .flatten()
                    .any(|o| o.key == claim.order.key)
                || matches!(claim.order.key, JointOrderIdentity::Canonical(_))
                    && claim.order.price_atoms.is_none_or(|price| price <= 0)
            {
                return Err("invalid unresolved terminal claim".into());
            }
            claim_keys.push(claim.order.key.clone());
            if let JointOrderIdentity::Canonical(key) = &claim.order.key {
                let accounted = p
                    .confirmed_fills
                    .iter()
                    .filter(|f| &f.order == key)
                    .try_fold(0_i64, |sum, f| {
                        sum.checked_add(f.quantity_atoms)
                            .ok_or("terminal accounted quantity overflow")
                    })?;
                if accounted > claim.accounted_atoms
                    || p.confirmed_completions.iter().any(|r| {
                        &r.order == key
                            && (r.total_atoms != claim.total_atoms
                                || r.filled_atoms != claim.filled_atoms)
                    })
                {
                    return Err(
                        "terminal claim conflicts with authoritative accounted fills".into(),
                    );
                }
            }
            for branch in &p.branches {
                if branch
                    .order_keys
                    .iter()
                    .flatten()
                    .any(|o| o.key == claim.order.key)
                {
                    return Err("terminal claim retains a physically live order".into());
                }
                let remaining = branch
                    .pending
                    .iter()
                    .flat_map(|p| &p.fills)
                    .filter(|f| f.order.key == claim.order.key)
                    .try_fold(0_i64, |sum, f| {
                        sum.checked_add(available_fill_atoms(f)?)
                            .ok_or_else(|| "terminal residual quantity overflow".to_string())
                    })?;
                if remaining != claim.filled_atoms - claim.accounted_atoms {
                    return Err("terminal claim and unaccounted physical fills differ".into());
                }
            }
        }
        for received in &p.received_fills {
            if !p.confirmed_fills.iter().any(|confirmed| {
                confirmed.order == received.order
                    && confirmed.trade_id == received.trade_id
                    && confirmed.quantity_atoms == received.quantity_atoms
                    && confirmed.price_atoms == received.price_atoms
                    && (confirmed.fee_atoms.is_none()
                        || received.fee_atoms.is_none()
                        || confirmed.fee_atoms == received.fee_atoms
                            && confirmed.fee_residual == received.fee_residual)
            }) {
                return Err("received fill lacks matching authoritative confirmation".into());
            }
        }
        if !total.is_finite() || (total - 1.0).abs() > 1e-10 {
            return Err("joint posterior is not normalized".into());
        }
        Ok(())
    }
    fn joint_reweight(&self, b: &JointBranch, weights: &[f64]) -> Result<Option<JointBranch>> {
        let p = b.theta.probabilities()?;
        if weights.len() != p.len() || weights.iter().any(|x| !x.is_finite() || *x < 0.0) {
            return Err("invalid joint conditional likelihood".into());
        }
        let mass = p
            .iter()
            .zip(weights)
            .map(|(p, w)| positive_product(*p, *w))
            .collect::<Result<Vec<_>>>()?;
        let z: f64 = mass.iter().sum();
        if z == 0.0 {
            return Ok(None);
        }
        let mut next = b.clone();
        next.mass = positive_product(next.mass, z)?;
        next.set_theta(ThetaMeasure::new(mass)?)?;
        Ok(Some(next))
    }
    fn joint_point(&self, b: &JointBranch, hidden: usize, mass: f64) -> Result<JointBranch> {
        let mut out = b.clone();
        out.mass = mass;
        let mut p = vec![0.0; self.hidden_states];
        p[hidden] = 1.0;
        out.set_theta(ThetaMeasure::new(p)?)?;
        Ok(out)
    }
    fn joint_physical_path(
        &self,
        law: &JointLaw,
        b: &JointBranch,
        event: usize,
        i: usize,
        j: usize,
        time: f64,
        mass: f64,
    ) -> Result<Vec<JointBranch>> {
        let e = &law.events[event];
        if !self.joint_mark_enabled(law, b, &e.flow, &e.label)? {
            return Err("physical event violates command effect or priority guard".into());
        }
        let flow = self.modes[b.state.mode]
            .flows
            .iter()
            .find(|f| f.id == e.flow)
            .ok_or("joint physical flow missing")?;
        let mark = flow
            .observations
            .iter()
            .find(|m| m.label == e.label)
            .ok_or("joint physical mark missing")?;
        let mut base = self.joint_point(b, j, mass)?;
        base.state = mark.reset.apply(&base.state)?;
        base.transform_covariance(&mark.reset)?;
        let mut p = vec![0.0; self.hidden_states];
        p[j] = 1.0;
        base.set_theta(ThetaMeasure::new(p)?)?;
        let wealth_delta = mark.wealth[i][j].at(&b.state.coordinates)?;
        base.advance_path(law, time, 0.0)?;
        base.accrued_wealth += wealth_delta;
        base.physical_path_reset(law, b, &mark.reset, &mark.wealth[i][j], wealth_delta)?;
        let fills = e
            .fill_legs
            .iter()
            .map(|l| {
                Ok(PendingFillLeg {
                    order: if let Some(command) = l.command {
                        if b.command_effects.get(command) != Some(&CommandEffect::Effective) {
                            return Err("fill uses an ineffective command result".into());
                        }
                        b.commands
                            .get(command)
                            .and_then(|c| c.result.clone())
                            .ok_or("physical fill command result absent")?
                    } else {
                        b.order_keys
                            .get(l.slot)
                            .and_then(Clone::clone)
                            .ok_or("physical fill has no stable order binding")?
                    },
                    price_offset_atoms: l.price_offset_atoms,
                    quantity_atoms: l.quantity_atoms,
                    delivered_atoms: 0,
                    lost_atoms: 0,
                    deliveries: vec![],
                    reconciliations: vec![],
                })
            })
            .collect::<Result<Vec<_>>>()?;
        base.order_keys = e
            .destination_slots
            .iter()
            .map(|s| s.and_then(|i| b.order_keys.get(i).cloned().flatten()))
            .collect();
        base.transport_commands(b, &e.destination_commands)?;
        if let Some(completion) = &e.completion {
            if matches!(completion.kind, CommandCompletionKind::AmendCancelled) {
                let source_command = completion
                    .source_command
                    .ok_or("amend cancellation command absent")?;
                let destination_command = e
                    .destination_commands
                    .iter()
                    .position(|c| *c == Some(source_command))
                    .ok_or("amend cancellation lost its command")?;
                base.command_effects[destination_command] = CommandEffect::Effective;
            }
        }
        base.transport_priority(b, &e.destination_slots)?;
        if base.pending.len() == law.maximum_pending {
            return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
        }
        let mut result = vec![];
        for (phase, weight) in law.delivery.hypotheses[j].initial.iter().enumerate() {
            if *weight == 0.0 {
                continue;
            }
            let mut next = base.clone();
            next.mass = positive_product(next.mass, *weight)?;
            next.pending.push(PendingNotification {
                event,
                phase,
                occurred_at: time,
                public_range: None,
                public_received: e.public_label.is_none(),
                public_lost: false,
                completion: e
                    .completion
                    .as_ref()
                    .map(|completion| {
                        Ok::<PendingCommandCompletion, String>(PendingCommandCompletion {
                            order: if let Some(command) = completion.source_command {
                                b.commands
                                    .get(command)
                                    .and_then(|c| match completion.kind {
                                        CommandCompletionKind::Reduce => c.result.clone(),
                                        CommandCompletionKind::AmendCancelled => c.target.clone(),
                                    })
                                    .ok_or("completion command order identity absent")?
                            } else {
                                b.order_keys
                                    .get(completion.source_slot)
                                    .and_then(Clone::clone)
                                    .ok_or("IOC completion lacks stable order identity")?
                            },
                            total_atoms: completion_quantities(law, event)?.0,
                            filled_atoms: completion_quantities(law, event)?.1,
                            queried: false,
                            received: false,
                            lost: false,
                        })
                    })
                    .transpose()?,
                fills: fills.clone(),
            });
            result.push(next);
        }
        Ok(result)
    }
}

impl Model {
    /// Canonical X carrier with a marginal posterior; never mean physical risk.
    pub fn known_projection(&self, p: &JointPosterior) -> Result<State> {
        let mut state = State {
            mode: p.known_mode,
            coordinates: p.known_coordinates.clone(),
        };
        let mut masses = vec![0.0; self.hidden_states];
        for branch in &p.branches {
            for (m, probability) in masses.iter_mut().zip(branch.theta.probabilities()?) {
                *m += positive_product(branch.mass, probability)?;
            }
        }
        store_posterior(&mut state, &masses)?;
        Ok(state)
    }
    pub fn set_known_projection(&self, p: &mut JointPosterior, state: &State) -> Result<()> {
        if state.mode >= self.modes.len()
            || state.coordinates.len() != self.dimension
            || state.coordinates.iter().any(|v| !v.is_finite())
        {
            return Err("invalid known joint physical projection".into());
        }
        p.known_mode = state.mode;
        p.known_coordinates = state.coordinates.clone();
        Ok(())
    }
    fn joint_flow<'a>(&'a self, state: &State, id: &str) -> Result<&'a FlowSpec> {
        self.modes
            .get(state.mode)
            .and_then(|m| m.flows.iter().find(|f| f.id == id))
            .ok_or_else(|| "common joint flow absent in a physical branch".into())
    }
    fn joint_hazard(&self, law: &JointLaw, b: &JointBranch, flow: &str, i: usize) -> Result<f64> {
        let f = self.joint_flow(&b.state, flow)?;
        if f.scheduled.is_some() {
            return Err("joint notification law requires event-time observations".into());
        }
        let mut hazard = 0.0;
        for (j, v) in f.hidden_rates[i].iter().enumerate() {
            if i != j {
                hazard += nonnegative_joint(v.at(&b.state.coordinates)?)?;
            }
        }
        for mark in &f.observations {
            if !self.joint_mark_enabled(law, b, flow, &mark.label)? {
                continue;
            }
            // A pure public market event is absorbed by the branch's
            // unnotified measure: its occurrence is not an exit.
            if let Some((event, _)) = law
                .events_of(b.state.mode)
                .find(|(_, e)| e.flow == flow && e.label == mark.label)
                && self.pure_public(law, b, event, i)?.is_some()
            {
                continue;
            }
            for rate in &mark.kernel[i] {
                hazard += nonnegative_joint(rate.at(&b.state.coordinates)?)?;
            }
        }
        hazard += self.unnotified_rate(law, b, i);
        for activation in law
            .command_activations
            .iter()
            .filter(|a| a.mode == b.state.mode)
        {
            if b.command_effects[activation.command] == CommandEffect::NotEffective
                && law.price_guards_match(
                    b.state.mode,
                    &b.state.coordinates,
                    &activation.price_guard,
                )?
            {
                hazard += activation.rates_per_theta[i];
            }
        }
        for pending in &b.pending {
            let phases = &law.delivery.hypotheses[i];
            for (j, rate) in phases.transitions[pending.phase].iter().enumerate() {
                if j != pending.phase {
                    hazard += rate;
                }
            }
            if !pending.public_received && !pending.public_lost {
                hazard += phases.public_rates[pending.phase];
            }
            for arrival in private_arrivals(law, pending)? {
                hazard += arrival.rates[i];
            }
        }
        nonnegative_joint(hazard)
    }
}
fn pending_fill_price(fill: &PendingFillLeg) -> Result<Option<i64>> {
    fill.order
        .price_atoms
        .map(|limit| {
            limit
                .checked_add(fill.price_offset_atoms)
                .filter(|price| *price > 0)
                .ok_or_else(|| "IOC execution price overflow or nonpositive".into())
        })
        .transpose()
}
fn pending_notification_unresolved(p: &PendingNotification) -> bool {
    !(p.public_received || p.public_lost)
        || p.fills.iter().any(|f| f.delivered_atoms < f.quantity_atoms)
        || p.completion.as_ref().is_some_and(|c| !c.received || c.lost)
}
fn final_private_arrival(p: &PendingNotification, leg: usize, quantity: i64) -> bool {
    p.fills.iter().enumerate().all(|(index, fill)| {
        fill.delivered_atoms
            .checked_add(fill.lost_atoms)
            .and_then(|arrived| arrived.checked_add(if index == leg { quantity } else { 0 }))
            == Some(fill.quantity_atoms)
    })
}
fn completion_quantities(law: &JointLaw, event: usize) -> Result<(i64, i64)> {
    let binding = &law.events[event];
    let contract = binding.completion.as_ref().ok_or("completion law absent")?;
    let super::parametric::SideState::Order {
        total_lots,
        filled_lots,
        ..
    } = law.catalog[binding.mode].sides[contract.source_slot].1
    else {
        return Err("completion source is not an order".into());
    };
    let total = total_lots
        .checked_mul(law.lot_atoms)
        .ok_or("completion total overflow")?;
    let filled = binding.fill_legs.iter().try_fold(
        filled_lots
            .checked_mul(law.lot_atoms)
            .ok_or("completion cumulative overflow")?,
        |sum, leg| {
            sum.checked_add(leg.quantity_atoms)
                .ok_or("completion cumulative overflow")
        },
    )?;
    Ok((total, filled))
}

#[derive(Debug, Clone)]
struct PrivateArrival {
    leg: Option<usize>,
    quantity_atoms: i64,
    completion: bool,
    rates: Vec<f64>,
}

/// One enumeration defines the event-time hazard, observed filter, prediction
/// and lost-source marginalization. Fill plus terminal is a marked single
/// arrival, never a product of independent event hazards.
fn private_arrivals(law: &JointLaw, pending: &PendingNotification) -> Result<Vec<PrivateArrival>> {
    let terminal = law.events[pending.event].completion.as_ref();
    let outstanding = pending
        .completion
        .as_ref()
        .is_some_and(|c| !c.received && !c.lost);
    let all_fills_arrived = pending
        .fills
        .iter()
        .all(|f| f.delivered_atoms.checked_add(f.lost_atoms) == Some(f.quantity_atoms));
    let independent = terminal
        .is_some_and(|c| c.arrival_policy == CompletionArrivalPolicy::IndependentAfterExecution);
    let mut arrivals = Vec::new();
    if outstanding && (independent || all_fills_arrived) {
        let contract = terminal.ok_or("completion law absent")?;
        arrivals.push(PrivateArrival {
            leg: None,
            quantity_atoms: 0,
            completion: true,
            rates: contract
                .rates_per_second
                .iter()
                .map(|row| row[pending.phase])
                .collect(),
        });
    }
    for (leg, fill) in pending.fills.iter().enumerate() {
        let remaining = remaining_fill_atoms(fill)?;
        if remaining == 0 {
            continue;
        }
        let quantities: std::collections::BTreeSet<_> = law
            .delivery
            .private_sizes
            .iter()
            .map(|s| s.quantity_atoms.unwrap_or(remaining))
            .filter(|q| *q <= remaining)
            .collect();
        for quantity_atoms in quantities {
            let size_weight = notification_size_weight(&law.delivery, remaining, quantity_atoms)?;
            let may_complete =
                outstanding && (independent || final_private_arrival(pending, leg, quantity_atoms));
            for completion in [false, true] {
                let rates = law
                    .delivery
                    .hypotheses
                    .iter()
                    .enumerate()
                    .map(|(i, phase)| {
                        let probability = if may_complete {
                            terminal.map_or(0.0, |c| c.fill_probability[i][pending.phase])
                        } else {
                            0.0
                        };
                        phase.private_rates[pending.phase]
                            * size_weight
                            * if completion {
                                probability
                            } else {
                                1.0 - probability
                            }
                    })
                    .collect::<Vec<_>>();
                if rates.iter().any(|rate| *rate > 0.0) {
                    arrivals.push(PrivateArrival {
                        leg: Some(leg),
                        quantity_atoms,
                        completion,
                        rates,
                    });
                }
            }
        }
    }
    Ok(arrivals)
}

fn completion_matches(
    pending: &PendingNotification,
    law: &JointLaw,
    receipt: &DeliveredCommandCompletion,
) -> bool {
    pending.completion.as_ref().is_some_and(|c| {
        c.order.key == JointOrderIdentity::Canonical(receipt.order.clone())
            && c.total_atoms == receipt.total_atoms
            && c.filled_atoms == receipt.filled_atoms
    }) && law.events[pending.event]
        .completion
        .as_ref()
        .is_some_and(|c| c.label == receipt.label)
}

fn available_fill_atoms(fill: &PendingFillLeg) -> Result<i64> {
    let recorded = recorded_fill_quantity(&fill.reconciliations)?;
    fill.quantity_atoms
        .checked_sub(fill.delivered_atoms)
        .and_then(|remaining| remaining.checked_sub(recorded))
        .filter(|remaining| *remaining >= 0)
        .ok_or_else(|| "available pending fill quantity overflow".into())
}
fn remaining_fill_atoms(fill: &PendingFillLeg) -> Result<i64> {
    fill.quantity_atoms
        .checked_sub(fill.delivered_atoms)
        .and_then(|remaining| remaining.checked_sub(fill.lost_atoms))
        .filter(|remaining| *remaining >= 0)
        .ok_or_else(|| "pending fill remaining quantity overflow".into())
}
fn validate_fill_record(leg: &DeliveredFillLeg) -> Result<()> {
    if leg.quantity_atoms <= 0
        || leg.price_atoms <= 0
        || leg.fee_atoms.is_none() && leg.fee_residual != 0
    {
        return Err("invalid authoritative fill quantities or fee".into());
    }
    Ok(())
}
/// Fixed release-relative nanosecond span. At this bound the f64-second
/// spacing remains below one nanosecond, so distinct integer receipts cannot
/// collapse onto one model timestamp. The origin never rolls during a release.
pub const MAX_MODEL_OFFSET_NS: u64 = 1_u64 << 52;
pub fn model_time(time_origin_ns: u64, at_ns: u64) -> Result<f64> {
    let offset = at_ns
        .checked_sub(time_origin_ns)
        .ok_or("model timestamp precedes fixed time origin")?;
    if offset > MAX_MODEL_OFFSET_NS {
        return Err("model timestamp exceeds fixed-origin precision domain".into());
    }
    Ok(offset as f64 / 1_000_000_000.0)
}

/// Strict inverse for actual integer receipt timestamps, not arbitrary
/// solver times. Multiplication supplies only a nearby candidate; equality
/// under the forward map establishes the recovered integer uniquely.
pub fn model_instant_ns(time_origin_ns: u64, time: f64) -> Result<u64> {
    if !time.is_finite() || time < 0.0 || time > model_time(0, MAX_MODEL_OFFSET_NS)? {
        return Err("model timestamp outside invertible precision domain".into());
    }
    let candidate = (time * 1_000_000_000.0).round() as u64;
    let mut result = None;
    for offset in candidate.saturating_sub(2)..=candidate.saturating_add(2).min(MAX_MODEL_OFFSET_NS)
    {
        let Some(at_ns) = time_origin_ns.checked_add(offset) else {
            continue;
        };
        if model_time(time_origin_ns, at_ns)? == time {
            if result.is_some() {
                return Err("ambiguous model timestamp projection".into());
            }
            result = Some(at_ns);
        }
    }
    result.ok_or_else(|| "model timestamp is not an exact integer receipt projection".into())
}

fn validate_completion_records(
    prior: &JointPosterior,
    completions: &[DeliveredCommandCompletion],
) -> Result<()> {
    let mut orders = std::collections::BTreeSet::new();
    if completions.iter().any(|c| !orders.insert(c.order.clone())) {
        return Err("duplicate terminal fields inside one evidence packet".into());
    }
    for completion in completions {
        if completion.label.trim().is_empty()
            || completion.total_atoms <= 0
            || completion.filled_atoms < 0
            || completion.filled_atoms > completion.total_atoms
        {
            return Err("invalid terminal receipt label or cumulative quantity".into());
        }
        if prior
            .confirmed_completions
            .iter()
            .any(|old| old.order == completion.order && old != completion)
        {
            return Err("conflicting duplicate command completion".into());
        }
    }
    Ok(())
}

/// A repeated private receipt carries no new event-time likelihood. This
/// shared predicate also validates immutable fill/status evidence before the
/// runtime decides whether to skip its continuous and no-message operators.
pub fn private_notification_consumed(
    prior: &JointPosterior,
    observation: &JointObservation,
) -> Result<bool> {
    let JointObservation::Private {
        legs, completions, ..
    } = observation
    else {
        return Ok(false);
    };
    if completions.len() > 1 || legs.is_empty() && completions.is_empty() {
        return Err("private completion batch outside single-order joint arrival support".into());
    }
    validate_completion_records(prior, completions)?;
    for leg in legs {
        validate_fill_record(leg)?;
        if prior
            .confirmed_fills
            .iter()
            .chain(&prior.received_fills)
            .any(|old| {
                old.order == leg.order
                    && old.trade_id == leg.trade_id
                    && (old.quantity_atoms != leg.quantity_atoms
                        || old.price_atoms != leg.price_atoms
                        || old.fee_atoms.is_some()
                            && leg.fee_atoms.is_some()
                            && (old.fee_atoms != leg.fee_atoms
                                || old.fee_residual != leg.fee_residual))
            })
        {
            return Err("conflicting duplicate private fill".into());
        }
    }
    let repeated = legs.iter().all(|leg| {
        prior
            .received_fills
            .iter()
            .any(|old| old.order == leg.order && old.trade_id == leg.trade_id)
    }) && completions
        .iter()
        .all(|completion| prior.completed_commands.contains(completion));

    Ok(repeated)
}

fn private_innovation<'a>(
    law: &JointLaw,
    prior: &JointPosterior,
    legs: &'a [DeliveredFillLeg],
    completions: &'a [DeliveredCommandCompletion],
) -> Result<(
    Vec<&'a DeliveredFillLeg>,
    Vec<&'a DeliveredCommandCompletion>,
)> {
    let mut identities = std::collections::BTreeSet::new();
    if legs
        .iter()
        .any(|leg| !identities.insert((leg.order.clone(), leg.trade_id)))
    {
        return Err("duplicate fill fields inside one private packet".into());
    }
    let fresh_legs: Vec<_> = legs
        .iter()
        .filter(|leg| {
            !prior
                .received_fills
                .iter()
                .any(|old| old.order == leg.order && old.trade_id == leg.trade_id)
        })
        .collect();
    let fresh_completions: Vec<_> = completions
        .iter()
        .filter(|c| !prior.completed_commands.contains(c))
        .collect();
    let echoed = fresh_legs.len() != legs.len() || fresh_completions.len() != completions.len();
    if echoed && (!fresh_legs.is_empty() || !fresh_completions.is_empty()) {
        if law.delivery.private_echo_policy != PrivateEchoPolicy::AncillarySameOrder {
            return Err(
                "mixed duplicate/new private fields lack an ancillary echo contract".into(),
            );
        }
        let order = legs
            .first()
            .map(|l| &l.order)
            .or_else(|| completions.first().map(|c| &c.order))
            .ok_or("empty private packet")?;
        if legs.iter().any(|l| &l.order != order) || completions.iter().any(|c| &c.order != order) {
            return Err("ancillary private echoes must identify the same order generation".into());
        }
    }
    if fresh_legs.len() > 1
        || fresh_completions.len() > 1
        || fresh_legs
            .first()
            .zip(fresh_completions.first())
            .is_some_and(|(f, c)| f.order != c.order)
    {
        return Err("private packet requires an unidentified joint batch arrival law".into());
    }
    Ok((fresh_legs, fresh_completions))
}

fn recorded_fill_quantity(records: &[DeliveredFillLeg]) -> Result<i64> {
    records.iter().try_fold(0_i64, |quantity, record| {
        validate_fill_record(record)?;
        quantity
            .checked_add(record.quantity_atoms)
            .ok_or_else(|| "authoritative fill quantity overflow".into())
    })
}
fn nonnegative_joint(value: f64) -> Result<f64> {
    if !value.is_finite() || value < 0.0 {
        Err("invalid joint generator rate".into())
    } else {
        Ok(value)
    }
}
fn joint_wealth(p: &JointPosterior) -> f64 {
    p.branches.iter().map(|b| b.mass * b.accrued_wealth).sum()
}
fn normalize_joint(p: &mut JointPosterior) -> Result<f64> {
    // Preserve small positive components when summing a highly imbalanced
    // posterior. This improves the computed normalizer but does not certify
    // upstream products, discarded tails, or normalization roundoff.
    let mut sum = 0.0_f64;
    let mut correction = 0.0_f64;
    for branch in &p.branches {
        if !branch.mass.is_finite() || branch.mass < 0.0 {
            return Err("invalid joint branch mass during normalization".into());
        }
        let next = sum + branch.mass;
        correction += if sum >= branch.mass {
            (sum - next) + branch.mass
        } else {
            (branch.mass - next) + sum
        };
        sum = next;
    }
    let total = sum + correction;
    if !total.is_finite() || total <= 0.0 {
        return Err("joint observation has no supported physical path".into());
    }
    for b in &mut p.branches {
        let mass = b.mass / total;
        if b.mass > 0.0 && mass == 0.0 {
            return Err("joint normalization loses positive support".into());
        }
        b.mass = mass;
    }
    Ok(total)
}
impl Model {
    /// The point-event part of the same generator used by JointKernel's
    /// positive split. Runtime filtering interleaves this point operator with
    /// continuous drift/covariance/wealth at each propagation substep.
    /// Physical and observation jump kernels, resets and rewards are kept.
    pub fn joint_point_model(&self) -> Self {
        let mut point_model = self.clone();
        for mode in &mut point_model.modes {
            for flow in &mut mode.flows {
                for field in flow
                    .drift
                    .iter_mut()
                    .chain(&mut flow.variance)
                    .chain(&mut flow.wealth_rate)
                {
                    *field = Affine {
                        intercept: 0.0,
                        coefficients: vec![0.0; self.dimension],
                        nonlinear: vec![],
                    };
                }
                flow.factors.clear();
            }
        }
        point_model
    }
    /// Positive sub-Markov step. Observable hazards leave the survival mass;
    /// hidden physical events and phase transitions are reinjected once.
    #[cfg(test)]
    fn joint_silent_step(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
    ) -> Result<JointPosterior> {
        self.joint_silent_step_at(law, prior, flow, dt, prior.time + dt)
    }
    fn joint_silent_step_at(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
    ) -> Result<JointPosterior> {
        let moment_axes = match prior.branches.first() {
            Some(branch) if law.path_risk.is_none() => gaussian::moment_axes(
                self.joint_flow(&branch.state, flow)?,
                self.hidden_states - 1,
            ),
            _ => Vec::new(),
        };
        self.joint_silent_step_with(law, prior, flow, dt, end, moment_axes)
    }
    /// `moment_axes` come from the full model's flow: the point model this
    /// step runs on has no drift or diffusion to derive them from.
    pub(super) fn joint_silent_step_with(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
        moment_axes: Vec<usize>,
    ) -> Result<JointPosterior> {
        let mut measure = JointBranchMeasure::with_moment_axes(law.maximum_branches, moment_axes);
        self.accumulate_joint_silence(law, prior, flow, dt, end, true, &mut measure)?;
        let mut result = prior.with_branches(measure.into_branches());
        result.time = end;
        Ok(result)
    }

    fn accumulate_joint_silence(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
        observed_silence: bool,
        measure: &mut JointBranchMeasure,
    ) -> Result<()> {
        for branch in &prior.branches {
            let f = self.joint_flow(&branch.state, flow)?;
            for v in &f.variance {
                if v.at(&branch.state.coordinates)? != 0.0 {
                    return Err(
                        "joint continuous observations require a supplied observation path".into(),
                    );
                }
            }
            for v in &f.factors {
                if v.variance.at(&branch.state.coordinates)? != 0.0
                    && v.loadings.iter().any(|u| *u != 0.0)
                {
                    return Err(
                        "joint continuous observations require a supplied observation path".into(),
                    );
                }
            }
            for (i, pi) in branch.theta.probabilities()?.into_iter().enumerate() {
                if pi == 0.0 {
                    continue;
                }
                let source = self.joint_point(branch, i, positive_product(branch.mass, pi)?)?;
                let mut hazard = self.joint_hazard(law, &source, flow, i)?;
                if !observed_silence {
                    // Unseen deliveries of the unnotified measure are not exits.
                    hazard -= self.unnotified_rate(law, &source, i);
                }
                let remaining = 1.0 - dt * hazard;
                if !remaining.is_finite() || remaining < 0.0 {
                    return Err("joint propagation step exceeds positive generator bound".into());
                }
                let mut advanced = source.clone();
                for axis in self.hidden_states - 1..self.dimension {
                    advanced.state.coordinates[axis] +=
                        f.drift[axis].flow_increment(axis, &source.state.coordinates, dt)?;
                }
                let wealth_delta = dt * f.wealth_rate[i].at(&source.state.coordinates)?;
                advanced.accrued_wealth += wealth_delta;
                advanced.advance_path(law, end, wealth_delta)?;
                if remaining > 0.0 {
                    let mut stay = advanced.clone();
                    stay.mass = positive_product(stay.mass, remaining)?;
                    // Pure public market events occur inside the staying
                    // branch (`unnotified`), then the in-flight notifications
                    // depart at the public delivery rate.
                    for (event, binding) in law
                        .events_of(source.state.mode)
                        .filter(|(_, e)| e.flow == flow)
                    {
                        if !self.joint_mark_enabled(law, &source, flow, &binding.label)? {
                            continue;
                        }
                        let Some(pure) = self.pure_public(law, &source, event, i)? else {
                            continue;
                        };
                        let mark = f
                            .observations
                            .iter()
                            .find(|m| m.label == binding.label)
                            .ok_or("physical mark missing")?;
                        let rate =
                            nonnegative_joint(mark.kernel[i][i].at(&source.state.coordinates)?)?;
                        if rate > 0.0 {
                            stay.unnotified_occur(&pure, dt * rate);
                        }
                    }
                    let departed = dt
                        * law.delivery.hypotheses[i]
                            .public_rates
                            .first()
                            .copied()
                            .unwrap_or(0.0);
                    if !(0.0..=1.0).contains(&departed) {
                        return Err(
                            "joint propagation step exceeds positive generator bound".into()
                        );
                    }
                    stay.unnotified_depart(departed, observed_silence);
                    measure.insert(stay)?;
                }
                for j in 0..self.hidden_states {
                    if i == j {
                        continue;
                    }
                    let rate =
                        nonnegative_joint(f.hidden_rates[i][j].at(&source.state.coordinates)?)?;
                    if rate > 0.0 {
                        let mut next = self.joint_point(
                            &advanced,
                            j,
                            positive_product(positive_product(source.mass, dt)?, rate)?,
                        )?;
                        let wealth_delta = f.hidden_wealth[i][j].at(&source.state.coordinates)?;
                        next.accrued_wealth += wealth_delta;
                        next.physical_path_jump(law, wealth_delta)?;
                        measure.insert(next)?;
                    }
                }
                for (event, binding) in law
                    .events_of(source.state.mode)
                    .filter(|(_, e)| e.flow == flow)
                {
                    if !self.joint_mark_enabled(law, &source, flow, &binding.label)? {
                        continue;
                    }
                    if self.pure_public(law, &source, event, i)?.is_some() {
                        continue;
                    }
                    let mark = f
                        .observations
                        .iter()
                        .find(|m| m.label == binding.label)
                        .ok_or("physical mark missing")?;
                    for j in 0..self.hidden_states {
                        let rate =
                            nonnegative_joint(mark.kernel[i][j].at(&source.state.coordinates)?)?;
                        if rate > 0.0 {
                            for destination in self.joint_physical_path(
                                law,
                                &advanced,
                                event,
                                i,
                                j,
                                end,
                                positive_product(positive_product(source.mass, dt)?, rate)?,
                            )? {
                                measure.insert(destination)?;
                            }
                        }
                    }
                }
                for activation in law
                    .command_activations
                    .iter()
                    .filter(|a| a.mode == source.state.mode)
                {
                    let rate = activation.rates_per_theta[i];
                    if source.command_effects[activation.command] == CommandEffect::NotEffective
                        && law.price_guards_match(
                            source.state.mode,
                            &source.state.coordinates,
                            &activation.price_guard,
                        )?
                        && rate > 0.0
                    {
                        let mut next = advanced.clone();
                        next.mass = positive_product(positive_product(next.mass, dt)?, rate)?;
                        next.activate_command(law, activation.command)?;
                        measure.insert(next)?;
                    }
                }
                for (pending_index, pending) in source.pending.iter().enumerate() {
                    for (phase, rate) in law.delivery.hypotheses[i].transitions[pending.phase]
                        .iter()
                        .enumerate()
                    {
                        if phase == pending.phase || *rate == 0.0 {
                            continue;
                        }
                        let mut next = advanced.clone();
                        next.mass = positive_product(positive_product(next.mass, dt)?, *rate)?;
                        next.pending[pending_index].phase = phase;
                        measure.insert(next)?;
                    }
                }
            }
        }
        Ok(())
    }
    pub fn joint_survive(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        options: &Propagation,
    ) -> Result<JointTransition> {
        self.joint_survive_duration(law, prior, flow, end, end - prior.time, options)
    }
    fn joint_survive_duration(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        options: &Propagation,
    ) -> Result<JointTransition> {
        law.validate(self)?;
        self.validate_joint(law, prior)?;
        if !end.is_finite()
            || !duration.is_finite()
            || duration < 0.0
            || (duration == 0.0) != (end == prior.time)
            || end < prior.time
            || !options.maximum_step.is_finite()
            || options.maximum_step <= 0.0
            || options.maximum_steps == 0
            || !options.tolerance.is_finite()
            || options.tolerance <= 0.0
        {
            return Err("invalid joint propagation interval or capacity".into());
        }
        let mut posterior = prior.clone();
        let mut elapsed = 0.0;
        let mut log_likelihood = 0.0;
        for _ in 0..options.maximum_steps {
            if elapsed == duration {
                break;
            }
            let mut hazard: f64 = 0.0;
            for branch in &posterior.branches {
                for (i, pi) in branch.theta.probabilities()?.iter().enumerate() {
                    if *pi > 0.0 {
                        hazard = hazard.max(self.joint_hazard(law, branch, flow, i)?);
                    }
                }
            }
            let dt = options
                .maximum_step
                .min(duration - elapsed)
                .min(if hazard > 0.0 {
                    0.5 / hazard
                } else {
                    f64::INFINITY
                });
            let next_elapsed = (elapsed + dt).min(duration);
            let next_time = if next_elapsed == duration {
                end
            } else {
                prior.time + next_elapsed
            };
            if next_elapsed <= elapsed
                || next_time <= posterior.time
                || next_time > end
                || next_elapsed < duration && next_time == end
            {
                return Err("joint propagation step exceeds timestamp precision".into());
            }
            posterior = self.joint_silent_step_at(law, &posterior, flow, dt, next_time)?;
            let mass = normalize_joint(&mut posterior)?;
            log_likelihood += mass.ln();
            elapsed = next_elapsed;
        }
        if elapsed != duration || posterior.time != end {
            return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
        }
        self.validate_joint(law, &posterior)?;
        let expected_wealth = joint_wealth(&posterior);
        Ok(JointTransition {
            posterior,
            log_likelihood,
            expected_wealth,
            error: None,
        })
    }
}

impl Model {
    fn joint_public_emission(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        label: &str,
        range: Option<(u64, u64)>,
    ) -> Result<Vec<JointBranch>> {
        let mut branches = Vec::new();
        for branch in &prior.branches {
            // One notification out of the unnotified Poisson measure.
            let mut arrived = branch.clone();
            if let Some(mean) = arrived.unnotified_arrive(label)? {
                let weights: Vec<_> = law
                    .delivery
                    .hypotheses
                    .iter()
                    .map(|p| p.public_rates.first().copied().unwrap_or(0.0) * mean)
                    .collect();
                if let Some(next) = self.joint_reweight(&arrived, &weights)? {
                    branches.push(next);
                }
            }
            for (k, pending) in branch.pending.iter().enumerate() {
                if pending.public_received
                    || pending.public_lost
                    || law.events[pending.event].public_label.as_deref() != Some(label)
                {
                    continue;
                }
                if let Some((first, last)) = range {
                    if pending
                        .fills
                        .iter()
                        .flat_map(|f| f.deliveries.iter().chain(&f.reconciliations))
                        .any(|d| d.trade_id < first || d.trade_id > last)
                    {
                        continue;
                    }
                } else if pending
                    .fills
                    .iter()
                    .any(|f| !f.deliveries.is_empty() || !f.reconciliations.is_empty())
                {
                    return Err(
                        "public/private correlation requires authoritative trade range".into(),
                    );
                }
                let weights: Vec<_> = law
                    .delivery
                    .hypotheses
                    .iter()
                    .map(|p| p.public_rates[pending.phase])
                    .collect();
                if let Some(mut next) = self.joint_reweight(branch, &weights)? {
                    next.pending[k].public_received = true;
                    next.pending[k].public_range = range;
                    next.pending.retain(pending_notification_unresolved);
                    branches.push(next);
                }
            }
        }
        Ok(branches)
    }
    fn joint_private_emission(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        leg: &DeliveredFillLeg,
        completion: Option<&DeliveredCommandCompletion>,
    ) -> Result<Vec<JointBranch>> {
        if leg.quantity_atoms <= 0
            || leg.price_atoms <= 0
            || leg.fee_atoms.is_none() && leg.fee_residual != 0
        {
            return Err("invalid authoritative private fill quantities or fee".into());
        }
        let mut branches = Vec::new();
        for branch in &prior.branches {
            for (k, pending) in branch.pending.iter().enumerate() {
                if pending.public_received
                    && pending.public_range.is_none()
                    && law.events[pending.event].public_label.is_some()
                {
                    return Err("private correlation requires public trade range".into());
                }
                if pending
                    .public_range
                    .is_some_and(|(first, last)| leg.trade_id < first || leg.trade_id > last)
                {
                    continue;
                }
                for (l, fill) in pending.fills.iter().enumerate() {
                    let queried = branch.pending.iter().flat_map(|p| &p.fills).any(|f| {
                        f.reconciliations
                            .iter()
                            .any(|r| r.order == leg.order && r.trade_id == leg.trade_id)
                    });
                    let matches_query = fill
                        .reconciliations
                        .iter()
                        .any(|r| r.order == leg.order && r.trade_id == leg.trade_id);
                    if queried && !matches_query {
                        continue;
                    }
                    if !matches_query && available_fill_atoms(fill)? < leg.quantity_atoms {
                        continue;
                    }
                    if fill.order.key != JointOrderIdentity::Canonical(leg.order.clone())
                        || pending_fill_price(fill)? != Some(leg.price_atoms)
                        || remaining_fill_atoms(fill)? < leg.quantity_atoms
                    {
                        continue;
                    }
                    if completion.is_some_and(|receipt| !completion_matches(pending, law, receipt))
                    {
                        continue;
                    }
                    let Some(arrival) = private_arrivals(law, pending)?.into_iter().find(|a| {
                        a.leg == Some(l)
                            && a.quantity_atoms == leg.quantity_atoms
                            && a.completion == completion.is_some()
                    }) else {
                        continue;
                    };
                    let weights = arrival.rates;
                    if let Some(mut next) = self.joint_reweight(branch, &weights)? {
                        if completion.is_some() {
                            next.pending[k]
                                .completion
                                .as_mut()
                                .ok_or("completion state absent")?
                                .received = true;
                        }
                        let delivered = &mut next.pending[k].fills[l];
                        delivered.delivered_atoms += leg.quantity_atoms;
                        delivered
                            .reconciliations
                            .retain(|r| r.order != leg.order || r.trade_id != leg.trade_id);
                        delivered.deliveries.push(leg.clone());
                        if completion.is_some()
                            && !pending.completion.as_ref().is_some_and(|c| c.queried)
                        {
                            next.confirm_completion_command(
                                law,
                                pending.event,
                                &pending
                                    .completion
                                    .as_ref()
                                    .ok_or("completion absent")?
                                    .order,
                            )?;
                        }
                        next.pending.retain(pending_notification_unresolved);
                        branches.push(next);
                    }
                }
            }
        }
        Ok(branches)
    }
    fn joint_completion_emission(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        received: &DeliveredCommandCompletion,
    ) -> Result<Vec<JointBranch>> {
        let mut branches = Vec::new();
        for branch in &prior.branches {
            for (index, pending) in branch.pending.iter().enumerate() {
                if !completion_matches(pending, law, received) {
                    continue;
                }
                let Some(arrival) = private_arrivals(law, pending)?
                    .into_iter()
                    .find(|a| a.leg.is_none() && a.completion)
                else {
                    continue;
                };
                if let Some(mut next) = self.joint_reweight(branch, &arrival.rates)? {
                    next.pending[index]
                        .completion
                        .as_mut()
                        .ok_or("completion state absent")?
                        .received = true;
                    if !pending.completion.as_ref().is_some_and(|c| c.queried) {
                        next.confirm_completion_command(
                            law,
                            pending.event,
                            &pending
                                .completion
                                .as_ref()
                                .ok_or("completion absent")?
                                .order,
                        )?;
                    }
                    next.pending.retain(pending_notification_unresolved);
                    branches.push(next);
                }
            }
        }
        if branches.is_empty() {
            return Err(
                "IOC completion identity, label or arrival order outside released support".into(),
            );
        }
        Ok(branches)
    }
    fn joint_other_emission(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        label: &str,
    ) -> Result<Vec<JointBranch>> {
        let mut branches = Vec::new();
        for branch in &prior.branches {
            if law
                .events
                .iter()
                .any(|e| e.mode == branch.state.mode && e.flow == flow && e.label == label)
            {
                return Err(
                    "physical event cannot be conditioned as another independent fill".into(),
                );
            }
            let f = self.joint_flow(&branch.state, flow)?;
            for mark in f
                .observations
                .iter()
                .filter(|m| observed_joint_label(&m.label) == observed_joint_label(label))
            {
                if law
                    .events
                    .iter()
                    .any(|e| e.mode == branch.state.mode && e.flow == flow && e.label == mark.label)
                {
                    return Err(
                        "physical event cannot be conditioned as an independent command".into(),
                    );
                }
                if !self.joint_mark_enabled(law, branch, flow, &mark.label)? {
                    continue;
                }
                for (i, pi) in branch.theta.probabilities()?.iter().enumerate() {
                    for j in 0..self.hidden_states {
                        let mass = positive_product(
                            positive_product(branch.mass, *pi)?,
                            nonnegative_joint(mark.kernel[i][j].at(&branch.state.coordinates)?)?,
                        )?;
                        if mass == 0.0 {
                            continue;
                        }
                        let mut next = self.joint_point(branch, j, mass)?;
                        next.state = mark.reset.apply(&next.state)?;
                        next.transform_covariance(&mark.reset)?;
                        transport_other_orders(
                            law,
                            branch.state.mode,
                            flow,
                            &mark.label,
                            &mut next,
                        )?;
                        let mut posterior = vec![0.0; self.hidden_states];
                        posterior[j] = 1.0;
                        next.set_theta(ThetaMeasure::new(posterior)?)?;
                        let wealth_delta = mark.wealth[i][j].at(&branch.state.coordinates)?;
                        next.accrued_wealth += wealth_delta;
                        next.physical_path_reset(
                            law,
                            branch,
                            &mark.reset,
                            &mark.wealth[i][j],
                            wealth_delta,
                        )?;
                        branches.push(next);
                    }
                }
            }
        }
        Ok(branches)
    }
    pub fn condition_joint(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        options: &Propagation,
    ) -> Result<JointTransition> {
        let transition = self.condition_joint_with_evolution(
            law,
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            |end, duration, unobserved| {
                if unobserved {
                    self.joint_unobserved_duration(law, prior, flow, end, duration, options)
                } else {
                    self.joint_survive_duration(law, prior, flow, end, duration, options)
                }
            },
            |mut transition| {
                compact_joint_branches(&mut transition.posterior.branches, law.maximum_branches)?;
                Ok(transition)
            },
        )?;
        if transition.posterior.known_mode != known_mode {
            return Err("message projection differs from canonical known mode".into());
        }
        Ok(transition)
    }
    // Keep evidence identity, duplicate handling, and authoritative event
    // conditioning common to the finite point and hybrid propagation paths.
    fn condition_joint_with_evolution<F, G>(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        evolve: F,
        finish: G,
    ) -> Result<JointTransition>
    where
        F: FnOnce(f64, f64, bool) -> Result<JointTransition>,
        G: FnOnce(JointTransition) -> Result<JointTransition>,
    {
        law.validate(self)?;
        self.validate_joint(law, prior)?;
        let end = model_time(time_origin_ns, observation.receive_ns())?;
        let prior_ns = model_instant_ns(time_origin_ns, prior.time)?;
        if prior.time < 0.0 || prior.time > model_time(0, MAX_MODEL_OFFSET_NS)? {
            return Err("joint prior outside fixed-origin precision domain".into());
        }
        if let Some(identity) = observation.identity() {
            if identity.source.trim().is_empty()
                || identity.evidence_sha256.len() != 64
                || !identity
                    .evidence_sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit())
            {
                return Err("joint observation lacks source evidence identity".into());
            }
            if let Some(consumed) = prior.consumed.iter().find(|id| {
                id.source == identity.source
                    && id.epoch == identity.epoch
                    && id.sequence == identity.sequence
            }) {
                if consumed != identity {
                    return Err("conflicting duplicate joint observation identity".into());
                }
                return Ok(JointTransition {
                    posterior: prior.clone(),
                    log_likelihood: 0.0,
                    expected_wealth: joint_wealth(prior),
                    error: None,
                });
            }
            if prior.consumed.iter().any(|id| {
                id.source == identity.source
                    && (id.epoch > identity.epoch
                        || id.epoch == identity.epoch && id.sequence >= identity.sequence)
            }) {
                return Err("backward joint source watermark".into());
            }
        }
        if private_notification_consumed(prior, observation)? {
            let JointObservation::Private { identity, legs, .. } = observation else {
                unreachable!("private notification predicate");
            };
            if known_mode != prior.known_mode {
                return Err("duplicate private batch changes known mode".into());
            }
            let mut posterior = prior.clone();
            // A newly supplied fee completes accounting evidence, not a
            // second physical event or a second receipt likelihood.
            for leg in legs.iter().filter(|leg| leg.fee_atoms.is_some()) {
                for old in posterior
                    .confirmed_fills
                    .iter_mut()
                    .chain(&mut posterior.received_fills)
                {
                    if old.order == leg.order && old.trade_id == leg.trade_id {
                        old.fee_atoms = leg.fee_atoms;
                        old.fee_residual = leg.fee_residual;
                    }
                }
            }
            record_consumed(&mut posterior.consumed, identity);
            self.validate_joint(law, &posterior)?;
            return Ok(JointTransition {
                expected_wealth: joint_wealth(&posterior),
                posterior,
                log_likelihood: 0.0,
                error: None,
            });
        }
        let duration_ns = observation
            .receive_ns()
            .checked_sub(prior_ns)
            .ok_or("joint receipt precedes prior integer timestamp")?;
        let duration = duration_ns as f64 / 1_000_000_000.0;
        // A reconciliation request is exogenous to delivery time. Its interval
        // carries no no-message evidence while source coverage is unknown.
        let mut transition = evolve(
            end,
            duration,
            matches!(observation, JointObservation::Reconciliation { .. }),
        )?;
        let posterior = &mut transition.posterior;
        match observation {
            JointObservation::Side { .. } => {}
            JointObservation::NoMessage {
                coverage_complete, ..
            } => {
                if !coverage_complete {
                    return Err("unknown source gap cannot condition no-message survival".into());
                }
            }
            JointObservation::Public {
                label,
                first_trade_id,
                last_trade_id,
                ..
            } => {
                let range = match (first_trade_id, last_trade_id) {
                    (Some(first), Some(last)) if first <= last => Some((*first, *last)),
                    (None, None) => None,
                    _ => return Err("invalid public trade range".into()),
                };
                posterior.branches = self.joint_public_emission(law, posterior, label, range)?;
                transition.log_likelihood += normalize_joint(posterior)?.ln();
            }
            JointObservation::Private { legs, .. }
            | JointObservation::Reconciliation { legs, .. } => {
                let reconciliation = matches!(observation, JointObservation::Reconciliation { .. });
                let completions = match observation {
                    JointObservation::Private { completions, .. }
                    | JointObservation::Reconciliation { completions, .. } => {
                        completions.as_slice()
                    }
                    _ => &[],
                };
                validate_completion_records(posterior, completions)?;
                let (fresh_legs, fresh_completions) = if reconciliation {
                    (
                        legs.iter().collect::<Vec<_>>(),
                        completions
                            .iter()
                            .filter(|c| !posterior.confirmed_completions.contains(c))
                            .collect::<Vec<_>>(),
                    )
                } else {
                    private_innovation(law, posterior, legs, completions)?
                };
                if legs.is_empty() && completions.is_empty() {
                    return Err("empty private evidence".into());
                }
                for leg in legs {
                    validate_fill_record(leg)?;
                    for existing in posterior
                        .confirmed_fills
                        .iter_mut()
                        .chain(&mut posterior.received_fills)
                    {
                        if existing.order != leg.order || existing.trade_id != leg.trade_id {
                            continue;
                        }
                        if existing.quantity_atoms != leg.quantity_atoms
                            || existing.price_atoms != leg.price_atoms
                            || existing.fee_atoms.is_some()
                                && leg.fee_atoms.is_some()
                                && (existing.fee_atoms != leg.fee_atoms
                                    || existing.fee_residual != leg.fee_residual)
                        {
                            return Err("conflicting duplicate private fill".into());
                        }
                        if leg.fee_atoms.is_some() {
                            existing.fee_atoms = leg.fee_atoms;
                            existing.fee_residual = leg.fee_residual;
                        }
                    }
                }
                let completion = if reconciliation {
                    None
                } else {
                    fresh_completions.first().copied()
                };
                if fresh_legs.is_empty() {
                    if let Some(receipt) = completion {
                        posterior.branches =
                            self.joint_completion_emission(law, posterior, receipt)?;
                        transition.log_likelihood += normalize_joint(posterior)?.ln();
                    }
                }
                for leg in fresh_legs {
                    let already_confirmed = posterior
                        .confirmed_fills
                        .iter()
                        .any(|d| d.order == leg.order && d.trade_id == leg.trade_id);
                    if reconciliation && already_confirmed {
                        continue;
                    }
                    posterior.branches = if reconciliation {
                        self.joint_reconcile_fill(posterior, leg)?
                    } else {
                        self.joint_private_emission(law, posterior, leg, completion)?
                    };
                    transition.log_likelihood += normalize_joint(posterior)?.ln();
                    if !already_confirmed {
                        let order = known_order_binding(posterior, &leg.order)?.clone();
                        update_predicted_known_fill(law, posterior, &order, leg.quantity_atoms)?;
                        posterior.confirmed_fills.push(leg.clone());
                    }
                    if !reconciliation {
                        posterior.received_fills.push(leg.clone());
                    }
                }
                for receipt in fresh_completions {
                    if reconciliation {
                        posterior.branches =
                            self.joint_reconcile_completion(law, posterior, receipt)?;
                        transition.log_likelihood += normalize_joint(posterior)?.ln();
                    }
                    if !posterior.confirmed_completions.contains(receipt) {
                        let order = known_order_binding(posterior, &receipt.order)?.clone();
                        update_predicted_known_completion(
                            law,
                            posterior,
                            &order,
                            receipt.total_atoms,
                            receipt.filled_atoms,
                        )?;
                        posterior.confirmed_completions.push(receipt.clone());
                    }
                    if !reconciliation {
                        posterior.completed_commands.push(receipt.clone());
                    }
                }
            }
            JointObservation::Other { label, .. } => {
                posterior.branches = self.joint_other_emission(law, posterior, flow, label)?;
                transition.log_likelihood += normalize_joint(posterior)?.ln();
                update_known_other(self, law, posterior, flow, label)?;
            }
        }
        if let Some(identity) = observation.identity() {
            record_consumed(&mut posterior.consumed, identity);
        }
        // The decoded event can be accompanied by exact coordinate evidence.
        // Validate every intermediate atom but apply the posterior's branch
        // bound only after conditioning on the complete receipt.
        self.validate_joint_support(law, posterior, None)?;
        let mut transition = finish(transition)?;
        self.validate_joint(law, &transition.posterior)?;
        transition.expected_wealth = joint_wealth(&transition.posterior);
        Ok(transition)
    }
}

fn notification_size_weight(law: &NotificationLaw, remaining: i64, quantity: i64) -> Result<f64> {
    let mut total = 0.0;
    let mut weight = 0.0;
    for size in &law.private_sizes {
        let q = size.quantity_atoms.unwrap_or(remaining);
        if q <= remaining {
            total += size.weight;
            if q == quantity {
                weight += size.weight;
            }
        }
    }
    if !total.is_finite() || total <= 0.0 {
        return Err("private notification size has no remaining-quantity support".into());
    }
    Ok(weight / total)
}

impl Model {
    pub fn joint_apply_intervention(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        id: &str,
        known_mode: usize,
    ) -> Result<JointPosterior> {
        let sequence = next_planned_sequence(prior)?;
        self.joint_apply_intervention_with_sequence(law, prior, id, known_mode, sequence)
    }
    fn joint_apply_intervention_with_sequence(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        id: &str,
        known_mode: usize,
        sequence: u64,
    ) -> Result<JointPosterior> {
        self.validate_joint(law, prior)?;
        let mut posterior = prior.clone();
        let known_binding = law
            .interventions
            .iter()
            .find(|b| b.mode == prior.known_mode && b.action == id)
            .ok_or("known impulse has no slot transport")?;
        posterior.known_order_keys = known_binding
            .destination_slots
            .iter()
            .map(|slot| slot.and_then(|i| prior.known_order_keys.get(i).cloned().flatten()))
            .collect();
        for (slot, side) in &known_binding.new_slots {
            posterior.known_order_keys[*slot] = Some(JointOrderBinding {
                key: JointOrderIdentity::Planned {
                    action: id.into(),
                    slot: *slot,
                    sequence,
                    generation: 0,
                },
                side: *side,
                price_atoms: None,
            });
        }
        let canonical_new_indices = known_binding
            .destination_commands
            .iter()
            .enumerate()
            .filter_map(|(index, from)| from.is_none().then_some(index))
            .collect::<Vec<_>>();
        if !canonical_new_indices.is_empty() {
            let known_action = self.modes[prior.known_mode]
                .interventions
                .iter()
                .find(|a| a.id == id)
                .ok_or("known intervention reset absent")?;
            let known = known_action.reset.apply(&State {
                mode: prior.known_mode,
                coordinates: prior.known_coordinates.clone(),
            })?;
            if known.mode != known_mode {
                return Err("known intervention destination disagrees with action".into());
            }
            let mut known_source = prior.branches[0].clone();
            known_source.state = State {
                mode: prior.known_mode,
                coordinates: prior.known_coordinates.clone(),
            };
            known_source.order_keys = prior.known_order_keys.clone();
            known_source.commands = prior.known_commands.clone();
            known_source.command_effects =
                vec![CommandEffect::NotEffective; prior.known_commands.len()];
            let mut known_execution = known_source.clone();
            known_execution.state = known;
            known_execution.order_keys = posterior.known_order_keys.clone();
            known_execution.initialize_intervention_commands(
                law,
                &known_source,
                &known_binding.destination_commands,
                id,
                sequence,
                &canonical_new_indices,
            )?;
            posterior.known_mode = known_mode;
            posterior.known_coordinates = known_execution.state.coordinates.clone();
            posterior.known_commands = known_execution.commands;
            for branch in &mut posterior.branches {
                branch.apply_common_command_bundle(
                    self,
                    law,
                    prior,
                    known_binding,
                    known_action,
                    &posterior.known_commands,
                    &posterior.known_coordinates,
                    &canonical_new_indices,
                )?;
            }
            self.validate_joint(law, &posterior)?;
            return Ok(posterior);
        }
        for branch in &mut posterior.branches {
            let source = branch.clone();
            let action = self.modes[branch.state.mode]
                .interventions
                .iter()
                .find(|a| a.id == id)
                .ok_or("intervention not admissible on every physical branch")?;
            let destination = action.reset.apply(&branch.state)?;
            if self.modes[destination.mode].resource_rank
                >= self.modes[branch.state.mode].resource_rank
            {
                return Err("joint impulse does not consume branch resource rank".into());
            }
            for budget in &self.risk_budgets {
                if destination.coordinates[budget.axis] > branch.state.coordinates[budget.axis] {
                    return Err("joint impulse replenishes path risk".into());
                }
            }
            let binding = law
                .interventions
                .iter()
                .find(|b| b.mode == branch.state.mode && b.action == id)
                .ok_or("joint impulse lacks stable order slot transport")?;
            let mut order_keys = binding
                .destination_slots
                .iter()
                .map(|slot| slot.and_then(|s| branch.order_keys.get(s).cloned().flatten()))
                .collect::<Vec<_>>();
            for side in [-1i8, 1] {
                if binding.new_slots.iter().filter(|(_, s)| *s == side).count()
                    != known_binding
                        .new_slots
                        .iter()
                        .filter(|(_, s)| *s == side)
                        .count()
                {
                    return Err(
                        "common intervention changes order count across hidden branches".into(),
                    );
                }
            }
            for (ordinal, (slot, side)) in binding.new_slots.iter().enumerate() {
                let rank = binding.new_slots[..ordinal]
                    .iter()
                    .filter(|(_, s)| s == side)
                    .count();
                let canonical_slot = known_binding
                    .new_slots
                    .iter()
                    .filter(|(_, s)| s == side)
                    .nth(rank)
                    .ok_or("common intervention lacks canonical new slot")?
                    .0;
                let target = order_keys
                    .get_mut(*slot)
                    .ok_or("planned order slot outside transport")?;
                if target.is_some() {
                    return Err("new joint order overwrites existing physical order".into());
                }
                *target = Some(JointOrderBinding {
                    key: JointOrderIdentity::Planned {
                        action: id.into(),
                        slot: canonical_slot,
                        sequence,
                        generation: 0,
                    },
                    side: *side,
                    price_atoms: None,
                });
            }
            branch.order_keys = order_keys;
            let wealth_delta = action.wealth.at(&branch.state.coordinates)?;
            branch.accrued_wealth += wealth_delta;
            branch.state = destination;
            branch.transform_covariance(&action.reset)?;
            branch.transport_priority(&source, &binding.destination_slots)?;
            branch.initialize_intervention_commands(
                law,
                &source,
                &binding.destination_commands,
                id,
                sequence,
                &canonical_new_indices,
            )?;
            project_theta(&mut branch.state, &branch.theta)?;
            branch.physical_path_reset(
                law,
                &source,
                &action.reset,
                &action.wealth,
                wealth_delta,
            )?;
        }
        let known_action = self.modes[prior.known_mode]
            .interventions
            .iter()
            .find(|a| a.id == id)
            .ok_or("known intervention reset absent")?;
        let known = known_action.reset.apply(&State {
            mode: prior.known_mode,
            coordinates: prior.known_coordinates.clone(),
        })?;
        if known.mode != known_mode {
            return Err("known intervention destination disagrees with action".into());
        }
        posterior.known_coordinates = known.coordinates;
        posterior.known_mode = known_mode;
        // Construct only the deterministic known command identities; hidden
        // effects and priorities remain on their original physical branches.
        let mut known_execution = posterior.branches[0].clone();
        known_execution.state.mode = known_mode;
        known_execution.order_keys = posterior.known_order_keys.clone();
        let mut known_source = known_execution.clone();
        known_source.commands = prior.known_commands.clone();
        known_source.command_effects =
            vec![CommandEffect::NotEffective; prior.known_commands.len()];
        known_execution.initialize_intervention_commands(
            law,
            &known_source,
            &known_binding.destination_commands,
            id,
            sequence,
            &canonical_new_indices,
        )?;
        posterior.known_commands = known_execution.commands;
        for branch in &posterior.branches {
            for command in branch.commands.iter().filter(|c|matches!(&c.identity,JointCommandIdentity::Planned {sequence:seq,..} if *seq==sequence)) {
                let known=posterior.known_commands.iter().find(|c|c.identity==command.identity).ok_or("physical intervention command absent from common action")?;
                if known.target != command.target || known.result != command.result {return Err("common intervention targets different physical order identities".into());}
            }
        }
        self.validate_joint(law, &posterior)?;
        Ok(posterior)
    }
}
/// Explicit local observation map for the finite positive approximation of K.
/// Coordinates not listed here stay latent; branch-specific resources are never
/// copied into known X. Order-relative axes require identical canonical/planned
/// order bindings across all branches before they can be treated as observable.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointObservationMap {
    pub source_axes: Vec<JointSourceAxes>,
    pub clock_axes: Vec<usize>,
    pub direct_axes: Vec<usize>,
    pub order_relative_axes: Vec<(usize, i8, usize)>,
    /// Known order edges are derived from common market coordinates and
    /// canonical/planned price anchors; physical order existence stays latent.
    pub quote_edges: Vec<JointQuoteEdgeMap>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointSourceAxes {
    pub label: String,
    pub axes: Vec<usize>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointQuoteEdgeMap {
    pub edge_axis: usize,
    pub mark_axis: usize,
    pub best_price_axis: usize,
    pub side: i8,
    pub rank: usize,
    pub price_atoms_per_tick: i64,
}
impl JointObservationMap {
    fn allowed_axes(&self, model: &Model) -> Result<Vec<usize>> {
        let axes: Vec<_> = self
            .direct_axes
            .iter()
            .copied()
            .chain(self.order_relative_axes.iter().map(|a| a.0))
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        if axes.iter().any(|axis| {
            *axis < model.hidden_states - 1
                || *axis >= model.dimension
                || !seen.insert(*axis)
                || model.risk_budgets.iter().any(|b| b.axis == *axis)
                || self.quote_edges.iter().any(|e| e.edge_axis == *axis)
        }) {
            return Err("invalid or duplicate joint observable coordinate".into());
        }
        let mut labels = std::collections::BTreeSet::new();
        for source in &self.source_axes {
            let mut source_seen = std::collections::BTreeSet::new();
            if !(source.label.starts_with("public:") || source.label.starts_with("other:"))
                || !labels.insert(&source.label)
                || source
                    .axes
                    .iter()
                    .any(|axis| !seen.contains(axis) || !source_seen.insert(*axis))
            {
                return Err("invalid or duplicate joint source observation map".into());
            }
        }
        let mut clocks = std::collections::BTreeSet::new();
        if self.clock_axes.iter().any(|axis| {
            *axis < model.hidden_states - 1
                || *axis >= model.dimension
                || !clocks.insert(*axis)
                || self.source_axes.iter().any(|s| s.axes.contains(axis))
                || self.order_relative_axes.iter().any(|a| a.0 == *axis)
                || self
                    .quote_edges
                    .iter()
                    .any(|e| [e.edge_axis, e.mark_axis, e.best_price_axis].contains(axis))
                || model.risk_budgets.iter().any(|r| r.axis == *axis)
        }) {
            return Err("invalid or aliased deterministic observation clock".into());
        }
        Ok(axes)
    }
    fn advance_known_clocks(
        &self,
        model: &Model,
        state: &mut JointPosterior,
        flow: &str,
        dt: f64,
    ) -> Result<()> {
        self.allowed_axes(model)?;
        let constant = |field: &Affine, value: f64| {
            field.intercept == value
                && field.coefficients.iter().all(|c| *c == 0.0)
                && field.nonlinear.is_empty()
        };
        for axis in &self.clock_axes {
            for branch in &state.branches {
                let f = model.joint_flow(&branch.state, flow)?;
                if !constant(&f.drift[*axis], 1.0)
                    || !constant(&f.variance[*axis], 0.0)
                    || f.factors.iter().any(|factor| {
                        factor.loadings.get(*axis).is_none_or(|x| *x != 0.0)
                            && !constant(&factor.variance, 0.0)
                    })
                {
                    return Err("known clock lacks deterministic unit-speed physical law".into());
                }
            }
            state.known_coordinates[*axis] += dt;
            if !state.known_coordinates[*axis].is_finite() {
                return Err("known observation clock overflow".into());
            }
        }
        Ok(())
    }
    pub fn axes_for_source(
        &self,
        model: &Model,
        state: &JointPosterior,
        label: &str,
    ) -> Result<Vec<usize>> {
        self.allowed_axes(model)?;
        let private = serde_json::from_str::<serde_json::Value>(label)
            .ok()
            .and_then(|v| v.get(0).and_then(|v| v.as_str()).map(str::to_owned))
            .is_some_and(|tag| {
                matches!(tag.as_str(), "private" | "private-confirmed" | "completion")
            });
        if label == "silent" || private {
            return Ok(vec![]);
        }
        let source = self
            .source_axes
            .iter()
            .find(|s| s.label == label)
            .ok_or("received source lacks an explicit observation-coordinate law")?;
        let selected = Self {
            source_axes: vec![],
            clock_axes: vec![],
            direct_axes: self
                .direct_axes
                .iter()
                .copied()
                .filter(|axis| source.axes.contains(axis))
                .collect(),
            order_relative_axes: self
                .order_relative_axes
                .iter()
                .copied()
                .filter(|(axis, _, _)| source.axes.contains(axis))
                .collect(),
            quote_edges: self.quote_edges.clone(),
        };
        selected.axes(model, state)
    }
    fn axes(&self, model: &Model, state: &JointPosterior) -> Result<Vec<usize>> {
        self.allowed_axes(model)?;
        let mut axes = self.direct_axes.clone();
        let mut edge_axes = std::collections::BTreeSet::new();
        for edge in &self.quote_edges {
            if ![-1, 1].contains(&edge.side)
                || edge.price_atoms_per_tick <= 0
                || edge.price_atoms_per_tick > (1_i64 << 53) - 1
                || [edge.edge_axis, edge.mark_axis, edge.best_price_axis]
                    .iter()
                    .any(|axis| *axis < model.hidden_states - 1 || *axis >= model.dimension)
                || edge.edge_axis == edge.mark_axis
                || edge.edge_axis == edge.best_price_axis
                || edge.mark_axis == edge.best_price_axis
                || !edge_axes.insert(edge.edge_axis)
            {
                return Err("invalid independent market-to-quote observation map".into());
            }
        }
        if self.quote_edges.iter().any(|edge| {
            edge_axes.contains(&edge.mark_axis) || edge_axes.contains(&edge.best_price_axis)
        }) {
            return Err("derived quote edge cannot be an independent market coordinate".into());
        }
        for (axis, side, rank) in &self.order_relative_axes {
            if ![-1, 1].contains(side) {
                return Err("invalid order-relative observation side".into());
            }
            let known = state
                .known_order_keys
                .iter()
                .flatten()
                .filter(|order| order.side == *side)
                .nth(*rank);
            for branch in &state.branches {
                let physical = branch
                    .order_keys
                    .iter()
                    .flatten()
                    .filter(|order| order.side == *side)
                    .nth(*rank);
                if physical != known {
                    return Err(
                        "order-relative observation needs an explicit common market-coordinate map"
                            .into(),
                    );
                }
            }
            axes.push(*axis);
        }
        let mut seen = std::collections::BTreeSet::new();
        if axes.iter().any(|axis| {
            *axis < model.hidden_states - 1
                || *axis >= model.dimension
                || !seen.insert(*axis)
                || edge_axes.contains(axis)
                || model.risk_budgets.iter().any(|budget| budget.axis == *axis)
        }) {
            return Err("invalid or duplicate joint observable coordinate".into());
        }
        Ok(axes)
    }
}

/// Continuous self-financing mark-to-market wealth in contract units.
/// Physical jump wealth remains in the point kernel; this mapping applies
/// only to the continuous increment after that point step.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointMarkWealth {
    pub mark_axis: usize,
    pub tick_lot_value: f64,
}
impl JointMarkWealth {
    pub fn validate(&self, model: &Model) -> Result<()> {
        if model.hidden_states == 0
            || self.mark_axis < model.hidden_states - 1
            || self.mark_axis >= model.dimension
            || model.risk_budgets.iter().any(|b| b.axis == self.mark_axis)
            || !self.tick_lot_value.is_finite()
            || self.tick_lot_value <= 0.0
        {
            return Err("invalid continuous physical mark wealth mapping".into());
        }
        Ok(())
    }
}

/// Dynamic programming on the observable joint posterior. Hidden physical
/// paths with the same observation are summed BEFORE the next maximization.
pub struct JointKernel<'a> {
    pub model: &'a Model,
    pub law: &'a JointLaw,
    pub propagation: &'a Propagation,
    pub maximum_review_seconds: f64,
    pub observation: JointObservationMap,
    pub mark_wealth: Option<&'a JointMarkWealth>,
}
/// One actual observable transition of a fully observed finite generator.
/// Reward is incremental wealth on this transition, in the model's money unit.
pub struct FiniteJointRate {
    pub rate: f64,
    pub reward: f64,
    pub state: JointPosterior,
}
/// A row is only an extraction of K; global closure and future-value bounds
/// must still be established before it can certify a Bellman local error.
pub struct FiniteJointGeneratorRow {
    pub operating_rate: f64,
    pub rates: Vec<FiniteJointRate>,
}
/// Versioned point evaluation of the existing observable joint generator.
pub trait JointGeneratorOnPotential {
    fn generator_on_potential(
        &self,
        state: &JointPosterior,
        flow: &str,
        potential: &dyn Fn(&JointPosterior) -> Result<Option<JointPotentialAtState>>,
    ) -> Result<Option<JointGeneratorEvaluation>>;
}

pub struct JointPotentialAtState {
    pub value: qvi::cell_enclosure::Interval,
    pub time_derivative: qvi::cell_enclosure::Interval,
}

pub struct JointGeneratorEvaluation {
    pub kernel_version: String,
    pub reward_rate: qvi::cell_enclosure::Interval,
    pub potential_rate: qvi::cell_enclosure::Interval,
    pub residual_rate: qvi::cell_enclosure::Interval,
}

impl JointGeneratorOnPotential for JointKernel<'_> {
    fn generator_on_potential(
        &self,
        state: &JointPosterior,
        flow: &str,
        potential: &dyn Fn(&JointPosterior) -> Result<Option<JointPotentialAtState>>,
    ) -> Result<Option<JointGeneratorEvaluation>> {
        use qvi::cell_enclosure::Interval;

        // Path and budget resources can evolve even when market coordinates
        // have zero drift. This row certifies only the fixed-resource domain.
        if self.law.path_risk.is_some()
            || !self.model.risk_budgets.is_empty()
            || !self.observation.clock_axes.is_empty()
        {
            return Ok(None);
        }
        let Some(row) = self.finite_generator_row(state, flow)? else {
            return Ok(None);
        };
        let Some(source) = potential(state)? else {
            return Ok(None);
        };
        source.value.validate()?;
        source.time_derivative.validate()?;
        let mut reward_rate = Interval::point(row.operating_rate);
        reward_rate.validate()?;
        let mut potential_rate = source.time_derivative;
        for transition in row.rates {
            let Some(next) = potential(&transition.state)? else {
                return Ok(None);
            };
            let rate = Interval::point(transition.rate);
            reward_rate = reward_rate.add(rate.mul(Interval::point(transition.reward))?)?;
            potential_rate = potential_rate.add(rate.mul(next.value.sub(source.value)?)?)?;
        }
        Ok(Some(JointGeneratorEvaluation {
            kernel_version: qvi::SparseInformationModel::version(self)?,
            reward_rate,
            potential_rate,
            residual_rate: potential_rate.add(reward_rate)?,
        }))
    }
}

impl JointKernel<'_> {
    /// Extract a genuine fixed-coordinate CTMC row, never rates inferred
    /// from Euler probabilities. Hidden executions, pending deliveries,
    /// scheduled laws and continuous motion have no certificate here.
    pub fn finite_generator_row(
        &self,
        state: &JointPosterior,
        flow: &str,
    ) -> Result<Option<FiniteJointGeneratorRow>> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, state)?;
        if self.model.hidden_states != 1 || state.branches.len() != 1 {
            return Ok(None);
        }
        let branch = &state.branches[0];
        if branch.mass != 1.0
            || !branch.pending.is_empty()
            || state.known_mode != branch.state.mode
            || state.known_coordinates != branch.state.coordinates
            || state.known_order_keys != branch.order_keys
            || state.known_commands != branch.commands
        {
            return Ok(None);
        }
        self.observation.axes(self.model, state)?;
        let f = self.model.joint_flow(&branch.state, flow)?;
        if f.scheduled.is_some()
            || f.drift
                .iter()
                .chain(&f.variance)
                .chain(&f.wealth_rate)
                .chain(f.hidden_rates.iter().flatten())
                .chain(f.hidden_wealth.iter().flatten())
                .chain(
                    f.observations
                        .iter()
                        .flat_map(|m| m.kernel.iter().flatten().chain(m.wealth.iter().flatten())),
                )
                .any(|field| {
                    !field.nonlinear.is_empty() || field.coefficients.iter().any(|c| *c != 0.0)
                })
            || f.factors.iter().any(|factor| {
                !factor.variance.nonlinear.is_empty()
                    || factor.variance.coefficients.iter().any(|c| *c != 0.0)
            })
        {
            return Ok(None);
        }
        for field in f.drift.iter().chain(&f.variance) {
            if field.at(&branch.state.coordinates)? != 0.0 {
                return Ok(None);
            }
        }
        for factor in &f.factors {
            if factor.variance.at(&branch.state.coordinates)? != 0.0
                && factor.loadings.iter().any(|loading| *loading != 0.0)
            {
                return Ok(None);
            }
        }
        // hidden_states=1 eliminates all off-diagonal hidden transitions.
        // No pending record means phase and delivery hazards are absent.
        let mut labels = std::collections::BTreeSet::new();
        let mut rates = Vec::new();
        let mut total_rate = 0.0;
        if self.law.command_activations.iter().any(|a| {
            a.mode == branch.state.mode
                && branch.command_effects[a.command] == CommandEffect::NotEffective
                && a.rates_per_theta[0] > 0.0
        }) {
            return Ok(None);
        }
        for mark in &f.observations {
            if !self
                .model
                .joint_mark_enabled(self.law, branch, flow, &mark.label)?
            {
                continue;
            }
            let rate = nonnegative_joint(mark.kernel[0][0].at(&branch.state.coordinates)?)?;
            let physical =
                self.law.events.iter().any(|e| {
                    e.mode == branch.state.mode && e.flow == flow && e.label == mark.label
                });
            if physical {
                if rate > 0.0 {
                    return Ok(None);
                }
                continue;
            }
            // Even zero-rate aliases enter wait_action's known reset lookup.
            if !labels.insert(observed_joint_label(&mark.label)) {
                return Ok(None);
            }
            if rate == 0.0 {
                continue;
            }
            // Only the identity coordinate reset is certified. A coincident
            // floating result does not establish an exact reset contract.
            if mark.reset.scale.iter().any(|v| *v != 1.0)
                || mark.reset.shift.iter().any(|v| *v != 0.0)
                || mark.reset.couplings.iter().flatten().any(|v| *v != 0.0)
            {
                return Ok(None);
            }
            let mut next = state.clone();
            let physical = &mut next.branches[0];
            physical.state = mark.reset.apply(&branch.state)?;
            physical.transform_covariance(&mark.reset)?;
            transport_other_orders(self.law, branch.state.mode, flow, &mark.label, physical)?;
            next.known_mode = physical.state.mode;
            next.known_coordinates = physical.state.coordinates.clone();
            next.known_order_keys = physical.order_keys.clone();
            next.known_commands = physical.commands.clone();
            self.refresh_known_quote_edges(state, &mut next)?;
            if next.known_coordinates != next.branches[0].state.coordinates
                || next.known_coordinates != state.known_coordinates
            {
                return Ok(None);
            }
            let reward = mark.wealth[0][0].at(&branch.state.coordinates)?;
            next.branches[0].accrued_wealth += reward;
            next.branches[0].physical_path_reset(
                self.law,
                branch,
                &mark.reset,
                &mark.wealth[0][0],
                reward,
            )?;
            self.model.validate_joint(self.law, &next)?;
            total_rate += rate;
            rates.push(FiniteJointRate {
                rate,
                reward,
                state: next,
            });
        }
        // This equality proves no silent physical or delivery hazard was
        // silently omitted from the extracted row.
        if !total_rate.is_finite()
            || total_rate != self.model.joint_hazard(self.law, branch, flow, 0)?
        {
            return Ok(None);
        }
        Ok(Some(FiniteJointGeneratorRow {
            operating_rate: f.wealth_rate[0].at(&branch.state.coordinates)?,
            rates,
        }))
    }

    /// Replay deduplication records do not affect the value transition law.
    /// Retain the full representative pending records for compatibility with
    /// persisted value keys, including their diagnostic timestamps.
    pub fn value_state_key(&self, state: &JointPosterior) -> Result<String> {
        let mut value = state.clone();
        value.consumed.clear();
        value.confirmed_fills.clear();
        value.received_fills.clear();
        value.completed_commands.clear();
        value.confirmed_completions.clear();
        serde_json::to_string(&value).map_err(|e| e.to_string())
    }

    /// Refresh only the known projection, using observed market prices and
    /// the prior known submitted price. A hidden fill cannot change this anchor.
    fn refresh_known_quote_edges(
        &self,
        before: &JointPosterior,
        after: &mut JointPosterior,
    ) -> Result<()> {
        use super::parametric::SideState;
        let previous = self
            .law
            .catalog
            .get(before.known_mode)
            .ok_or("known quote source absent")?;
        let current = self
            .law
            .catalog
            .get(after.known_mode)
            .ok_or("known quote destination absent")?;
        for map in &self.observation.quote_edges {
            let live: Vec<_> = current
                .sides
                .iter()
                .enumerate()
                .filter(|(_, (side, state))| {
                    *side == map.side && matches!(state, SideState::Order { .. })
                })
                .collect();
            let price = if let Some((slot, _)) = live.get(map.rank) {
                let order = after
                    .known_order_keys
                    .get(*slot)
                    .and_then(|key| key.as_ref())
                    .ok_or("known quote lacks submitted identity")?;
                if let Some(price) = order.price_atoms {
                    price as f64 / map.price_atoms_per_tick as f64
                } else {
                    let previous_live: Vec<_> = previous
                        .sides
                        .iter()
                        .enumerate()
                        .filter(|(_, (side, state))| {
                            *side == map.side && matches!(state, SideState::Order { .. })
                        })
                        .collect();
                    let rank = previous_live
                        .iter()
                        .position(|(slot, _)| {
                            before
                                .known_order_keys
                                .get(*slot)
                                .and_then(|key| key.as_ref())
                                .is_some_and(|key| key.key == order.key)
                        })
                        .ok_or("planned quote lacks a prior known price anchor")?;
                    let previous_slot = previous_live[rank].0;
                    self.law
                        .order_price_fields
                        .get(before.known_mode)
                        .and_then(|row| row.get(previous_slot))
                        .ok_or("planned quote lacks absolute submitted price field")?
                        .at(&before.known_coordinates)?
                }
            } else {
                after.known_coordinates[map.best_price_axis]
            };
            if !price.is_finite() || price <= 0.0 {
                return Err("known quote price outside positive support".into());
            }
            after.known_coordinates[map.edge_axis] =
                f64::from(map.side) * (after.known_coordinates[map.mark_axis] - price);
        }
        Ok(())
    }

    pub fn review_duration(&self, state: &JointPosterior, remaining: f64) -> Result<f64> {
        if !remaining.is_finite()
            || remaining <= 0.0
            || !self.maximum_review_seconds.is_finite()
            || self.maximum_review_seconds <= 0.0
            || !self.propagation.maximum_step.is_finite()
            || self.propagation.maximum_step <= 0.0
        {
            return Err("invalid joint review horizon".into());
        }
        // A requested review is an information decision, not a numerical
        // positivity step. Hidden-state rates may refine the internal mesh,
        // but cannot create extra controller observation opportunities.
        let duration = remaining.min(self.maximum_review_seconds);
        if !state.time.is_finite() || state.time + duration <= state.time {
            return Err("joint control time underflow".into());
        }
        Ok(duration)
    }
    fn predicted_emissions(
        &self,
        state: &JointPosterior,
        flow: &str,
    ) -> Result<Vec<(String, Vec<JointBranch>)>> {
        let mut groups: std::collections::BTreeMap<String, Vec<JointBranch>> =
            std::collections::BTreeMap::new();
        for branch in &state.branches {
            let probabilities = branch.theta.probabilities()?;
            for label in branch.unnotified.iter().map(|u| u.label.as_str()) {
                let mut arrived = branch.clone();
                let Some(mean) = arrived.unnotified_arrive(label)? else {
                    continue;
                };
                let weights: Vec<_> = self
                    .law
                    .delivery
                    .hypotheses
                    .iter()
                    .map(|p| p.public_rates.first().copied().unwrap_or(0.0) * mean)
                    .collect();
                if let Some(next) = self.model.joint_reweight(&arrived, &weights)? {
                    groups
                        .entry(format!("public:{label}"))
                        .or_default()
                        .push(next);
                }
            }
            for (k, pending) in branch.pending.iter().enumerate() {
                if !pending.public_received && !pending.public_lost {
                    let weights: Vec<_> = self
                        .law
                        .delivery
                        .hypotheses
                        .iter()
                        .map(|p| p.public_rates[pending.phase])
                        .collect();
                    if let Some(mut next) = self.model.joint_reweight(branch, &weights)? {
                        next.pending[k].public_received = true;
                        next.pending.retain(pending_notification_unresolved);
                        groups
                            .entry(format!(
                                "public:{}",
                                self.law.events[pending.event]
                                    .public_label
                                    .as_deref()
                                    .ok_or("public channel absent from physical event")?
                            ))
                            .or_default()
                            .push(next);
                    }
                }
                for arrival in private_arrivals(self.law, pending)? {
                    let Some(mut next) = self.model.joint_reweight(branch, &arrival.rates)? else {
                        continue;
                    };
                    let completion = if arrival.completion {
                        let terminal = pending
                            .completion
                            .as_ref()
                            .ok_or("completion state absent")?;
                        let label = &self.law.events[pending.event]
                            .completion
                            .as_ref()
                            .ok_or("completion law absent")?
                            .label;
                        next.pending[k]
                            .completion
                            .as_mut()
                            .ok_or("completion state absent")?
                            .received = true;
                        Some((
                            label.clone(),
                            terminal.total_atoms,
                            terminal.filled_atoms,
                            terminal.queried,
                        ))
                    } else {
                        None
                    };
                    let key = if let Some(l) = arrival.leg {
                        let fill = &pending.fills[l];
                        let remaining = remaining_fill_atoms(fill)?;
                        let confirmed_delivery = if fill.reconciliations.is_empty() { None }
                        else if fill.reconciliations.len() == 1 && fill.lost_atoms == 0
                            && fill.reconciliations[0].quantity_atoms == remaining {
                            Some(&fill.reconciliations[0])
                        } else {
                            return Err("predicted queried-fill arrivals lack an identified trade allocation law".into());
                        };
                        if confirmed_delivery.is_some_and(|r| r.quantity_atoms != arrival.quantity_atoms) {
                            return Err("queried trade quantity conflicts with predicted notification support".into());
                        }
                        next.pending[k].fills[l].delivered_atoms += arrival.quantity_atoms;
                        if let Some(record) = confirmed_delivery {
                            next.pending[k].fills[l].reconciliations.clear();
                            next.pending[k].fills[l].deliveries.push(record.clone());
                        }
                        serde_json::to_string(&(
                            if confirmed_delivery.is_some() { "private-confirmed" } else { "private" },
                            &fill.order, arrival.quantity_atoms, fill.price_offset_atoms, completion,
                        ))
                    } else {
                        let terminal = pending.completion.as_ref().ok_or("completion state absent")?;
                        serde_json::to_string(&("completion", &terminal.order, completion))
                    }.map_err(|e| e.to_string())?;
                    if arrival.completion && !pending.completion.as_ref().is_some_and(|c| c.queried)
                    {
                        next.confirm_completion_command(
                            self.law,
                            pending.event,
                            &pending
                                .completion
                                .as_ref()
                                .ok_or("completion absent")?
                                .order,
                        )?;
                    }
                    next.pending.retain(pending_notification_unresolved);
                    groups.entry(key).or_default().push(next);
                }
            }
            let f = self.model.joint_flow(&branch.state, flow)?;
            for mark in &f.observations {
                if self
                    .law
                    .events
                    .iter()
                    .any(|e| e.mode == branch.state.mode && e.flow == flow && e.label == mark.label)
                {
                    continue;
                }
                if !self
                    .model
                    .joint_mark_enabled(self.law, branch, flow, &mark.label)?
                {
                    continue;
                }
                for (i, pi) in probabilities.iter().enumerate() {
                    for j in 0..self.model.hidden_states {
                        let mass = positive_product(
                            positive_product(branch.mass, *pi)?,
                            nonnegative_joint(mark.kernel[i][j].at(&branch.state.coordinates)?)?,
                        )?;
                        if mass == 0.0 {
                            continue;
                        }
                        let mut next = self.model.joint_point(branch, j, mass)?;
                        next.state = mark.reset.apply(&next.state)?;
                        next.transform_covariance(&mark.reset)?;
                        transport_other_orders(
                            self.law,
                            branch.state.mode,
                            flow,
                            &mark.label,
                            &mut next,
                        )?;
                        let mut hidden = vec![0.0; self.model.hidden_states];
                        hidden[j] = 1.0;
                        next.set_theta(ThetaMeasure::new(hidden)?)?;
                        let wealth_delta = mark.wealth[i][j].at(&branch.state.coordinates)?;
                        next.accrued_wealth += wealth_delta;
                        next.physical_path_reset(
                            self.law,
                            branch,
                            &mark.reset,
                            &mark.wealth[i][j],
                            wealth_delta,
                        )?;
                        groups
                            .entry(format!("other:{}", observed_joint_label(&mark.label)))
                            .or_default()
                            .push(next);
                    }
                }
            }
        }
        Ok(groups.into_iter().collect())
    }
    /// Evaluate one explicitly selected policy action without constructing
    /// unrelated alternatives. This is used by fixed disposal g; ordinary
    /// Bellman optimization still enumerates every common action via actions.
    pub fn selected_action(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
        id: &str,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        if time != state.time || !remaining.is_finite() || remaining < 0.0 {
            return Err("joint selected action clock mismatch".into());
        }
        let known = self
            .model
            .modes
            .get(state.known_mode)
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        if known.flows.iter().any(|flow| flow.id == id) {
            if !state.branches.iter().all(|branch| {
                self.model.modes[branch.state.mode]
                    .flows
                    .iter()
                    .any(|flow| flow.id == id)
            }) {
                return Err(qvi::OUTSIDE_SUPPORT.into());
            }
            return self.wait_action(state, id, self.review_duration(state, remaining)?);
        }
        let impulse = known
            .interventions
            .iter()
            .find(|impulse| impulse.id == id)
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        if !self.law.command_intervention(state.known_mode, id)
            && !state.branches.iter().all(|branch| {
                self.model.modes[branch.state.mode]
                    .interventions
                    .iter()
                    .any(|impulse| impulse.id == id)
            })
        {
            return Err(qvi::OUTSIDE_SUPPORT.into());
        }
        let next = self
            .model
            .joint_apply_intervention(self.law, state, id, impulse.reset.mode)?;
        let reward = joint_wealth(&next) - joint_wealth(state);
        Ok(qvi::SparseAction {
            id: id.into(),
            outcomes: vec![qvi::SparseOutcome {
                probability: 1.0,
                duration: 0.0,
                state: next,
                reward,
            }],
            local_error: None,
        })
    }
    /// The same flow with the controller's own review plan δ (final design
    /// §8.1: a = (u, δ)): the next decision is at the first observation, δ,
    /// or the remaining horizon, whichever comes first. δ is capped by the
    /// release's maximum review and never shortens the internal mesh below
    /// what the kernel would use; it only adds a timer observation.
    pub fn selected_review(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
        flow: &str,
        review: f64,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        if time != state.time || !remaining.is_finite() || remaining <= 0.0 {
            return Err("joint review action clock mismatch".into());
        }
        if !review.is_finite() || review <= 0.0 || review > self.maximum_review_seconds {
            return Err("joint review plan outside the release review range".into());
        }
        let known = self
            .model
            .modes
            .get(state.known_mode)
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        if !known.flows.iter().any(|f| f.id == flow)
            || !state.branches.iter().all(|branch| {
                self.model.modes[branch.state.mode]
                    .flows
                    .iter()
                    .any(|f| f.id == flow)
            })
        {
            return Err(qvi::OUTSIDE_SUPPORT.into());
        }
        let dt = remaining.min(review);
        if state.time + dt <= state.time {
            return Err("joint control time underflow".into());
        }
        self.wait_action(state, flow, dt)
    }
    fn wait_action(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        let before = joint_wealth(state);
        let mut outcomes = Vec::new();
        for (_, mut posterior) in self.wait_action_raw(state, flow, dt)? {
            let probability = normalize_joint(&mut posterior)?;
            self.model.validate_joint(self.law, &posterior)?;
            let reward = joint_wealth(&posterior) - before;
            let duration = if posterior.time == state.time + dt {
                dt
            } else {
                posterior.time - state.time
            };
            if !duration.is_finite() || duration <= 0.0 || duration > dt {
                return Err("first-arrival duration outside requested review".into());
            }
            outcomes.push(qvi::SparseOutcome {
                probability,
                duration,
                state: posterior,
                reward,
            });
        }
        let total: f64 = outcomes.iter().map(|o| o.probability).sum();
        if !total.is_finite() || (total - 1.0).abs() > 1e-9 {
            return Err("joint observable transition does not conserve probability".into());
        }
        // The mesh remains the production transition. An unsupported or
        // failed proof cannot certify it or disable an existing safe wait.
        let local_error = self
            .stationary_wait_local_error(state, flow, dt, &outcomes)
            .unwrap_or(None);
        Ok(qvi::SparseAction {
            id: flow.into(),
            outcomes,
            local_error,
        })
    }
    /// First local arrival of the same killed hybrid law used by filtering.
    /// Only silent mass advances to the next quadrature bin; an emitted path
    /// stops immediately and can never receive another event in this action.
    /// Intermediate silent coordinates are latent, never decision epochs.
    ///
    /// Internal bins follow the released mesh; each row verifies positivity.
    /// They do not shorten the requested strategy review. This is a positive
    /// first-arrival quadrature, not an exact continuous arrival-time density;
    /// time discretization, splitting and compression errors remain Unknown.
    /// Raw subprobability masses are retained for alpha extraction.
    fn wait_action_raw(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
    ) -> Result<Vec<(String, JointPosterior)>> {
        let mesh = self.first_arrival_mesh(state, flow, dt)?;
        self.wait_action_raw_on_mesh(state, flow, dt, &mesh)
    }
    /// The released numerical clock is independent of hidden support and
    /// posterior weights. Failed positivity requires a finer maximum_step;
    /// it cannot silently create source-dependent receipt times.
    fn first_arrival_mesh(&self, state: &JointPosterior, _flow: &str, dt: f64) -> Result<Vec<f64>> {
        self.propagation_mesh(state.time, state.time + dt, dt)
    }
    fn propagation_mesh(&self, start: f64, end: f64, duration: f64) -> Result<Vec<f64>> {
        let step = self.propagation.maximum_step;
        if !start.is_finite()
            || !end.is_finite()
            || !duration.is_finite()
            || duration < 0.0
            || end < start
            || (duration == 0.0) != (end == start)
            || !step.is_finite()
            || step <= 0.0
            || self.propagation.maximum_steps == 0
        {
            return Err("invalid released propagation mesh".into());
        }
        let mut mesh = Vec::new();
        let mut elapsed = 0.0;
        for _ in 0..self.propagation.maximum_steps {
            if elapsed == duration {
                return Ok(mesh);
            }
            let dt = step.min(duration - elapsed);
            // The last step lands on `duration` exactly: elapsed + (duration
            // - elapsed) can round one ulp short, and at model times of 1e5 s
            // start + that sum already rounds to `end`, which the check below
            // would refuse as a precision failure.
            let next_elapsed = if dt >= duration - elapsed {
                duration
            } else {
                (elapsed + dt).min(duration)
            };
            let now = if elapsed == 0.0 {
                start
            } else {
                start + elapsed
            };
            let next = if next_elapsed == duration {
                end
            } else {
                start + next_elapsed
            };
            if !dt.is_finite()
                || dt <= 0.0
                || next_elapsed <= elapsed
                || next <= now
                || next > end
                || (next_elapsed < duration && next == end)
            {
                return Err("released propagation mesh exceeds timestamp precision".into());
            }
            mesh.try_reserve(1).map_err(|_| qvi::COMPUTE_DEADLINE)?;
            mesh.push(dt);
            elapsed = next_elapsed;
        }
        if elapsed == duration {
            Ok(mesh)
        } else {
            Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into())
        }
    }
    fn wait_action_raw_on_mesh(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
        mesh: &[f64],
    ) -> Result<Vec<(String, JointPosterior)>> {
        if !dt.is_finite()
            || dt <= 0.0
            || !self.propagation.maximum_step.is_finite()
            || self.propagation.maximum_step <= 0.0
            || self.propagation.maximum_steps == 0
        {
            return Err("invalid first-arrival interval or propagation capacity".into());
        }
        let end = state.time + dt;
        if !end.is_finite() || end <= state.time {
            return Err("first-arrival interval exceeds timestamp precision".into());
        }
        if mesh.is_empty() || mesh.len() > self.propagation.maximum_steps {
            return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
        }
        let point = self.law.point_model(self.model);
        let mut survivor = state.clone();
        let mut survival_mass = 1.0;
        let mut elapsed = 0.0;
        let mut outcomes = Vec::new();
        for step in mesh.iter().copied() {
            if !step.is_finite() || step <= 0.0 || elapsed >= dt {
                return Err("invalid frozen first-arrival mesh".into());
            }
            let next_elapsed = if step >= dt - elapsed {
                dt
            } else {
                elapsed + step
            };
            let next_time = if next_elapsed == dt {
                end
            } else {
                state.time + next_elapsed
            };
            let endpoint = self.latent_continuous_endpoint(&survivor, flow, next_time, step)?;
            if next_time <= survivor.time || step * self.endpoint_hazard(&endpoint, flow)? > 0.5 {
                return Err("frozen first-arrival mesh violates clock or positivity".into());
            }
            let mut silent =
                point.joint_silent_step_with(
                    self.law,
                    &endpoint,
                    flow,
                    step,
                    endpoint.time,
                    self.moment_axes(&endpoint, flow)?,
                )?;
            let mut emissions = self.predicted_emissions(&endpoint, flow)?;
            let emitted_mass: f64 = emissions
                .iter()
                .flat_map(|(_, branches)| branches)
                .map(|branch| branch.mass * step)
                .sum();
            let silent_mass = normalize_joint(&mut silent)?;
            if !emitted_mass.is_finite()
                || emitted_mass < 0.0
                || (silent_mass + emitted_mass - 1.0).abs() > 1e-9
            {
                return Err("first-arrival split does not conserve probability".into());
            }
            for (_, branches) in &mut emissions {
                for branch in branches {
                    branch.mass =
                        positive_product(branch.mass, positive_product(step, survival_mass)?)?;
                }
            }
            outcomes.extend(self.project_first_arrival(&survivor, &endpoint, flow, emissions)?);
            if outcomes.len() > self.law.maximum_observations {
                return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
            }
            survival_mass = positive_product(survival_mass, silent_mass)?;
            self.model.validate_joint(self.law, &silent)?;
            survivor = silent;
            elapsed = next_elapsed;
        }
        if elapsed != dt || survivor.time != end {
            return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
        }
        for branch in &mut survivor.branches {
            branch.mass = positive_product(branch.mass, survival_mass)?;
        }
        let silent = vec![("silent".to_string(), std::mem::take(&mut survivor.branches))];
        outcomes.extend(self.project_first_arrival(state, &survivor, flow, silent)?);
        if outcomes.len() > self.law.maximum_observations {
            return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
        }
        Ok(outcomes)
    }
    fn project_first_arrival(
        &self,
        state: &JointPosterior,
        endpoint: &JointPosterior,
        flow: &str,
        raw: Vec<(String, Vec<JointBranch>)>,
    ) -> Result<Vec<(String, JointPosterior)>> {
        let mut outcomes = Vec::new();
        for (observation, branches) in raw {
            if branches.is_empty() {
                continue;
            }
            let mut destination = endpoint.with_branches(branches);
            if observation.starts_with("[\"private\"")
                || observation.starts_with("[\"private-confirmed\"")
            {
                let (kind, order, quantity, _price_offset, completion): (
                    String,
                    JointOrderBinding,
                    i64,
                    i64,
                    Option<(String, i64, i64, bool)>,
                ) = serde_json::from_str(&observation).map_err(|e| e.to_string())?;
                if kind == "private" {
                    update_predicted_known_fill(self.law, &mut destination, &order, quantity)?;
                }
                if let Some((_label, total, filled, false)) = completion {
                    update_predicted_known_completion(
                        self.law,
                        &mut destination,
                        &order,
                        total,
                        filled,
                    )?;
                }
            } else if observation.starts_with("[\"completion\"") {
                let (_, order, completion): (
                    String,
                    JointOrderBinding,
                    Option<(String, i64, i64, bool)>,
                ) = serde_json::from_str(&observation).map_err(|e| e.to_string())?;
                let (_label, total, filled, queried) =
                    completion.ok_or("predicted terminal receipt absent")?;
                if !queried {
                    update_predicted_known_completion(
                        self.law,
                        &mut destination,
                        &order,
                        total,
                        filled,
                    )?;
                }
            } else if let Some(label) = observation.strip_prefix("other:") {
                update_known_other(self.model, self.law, &mut destination, flow, label)?;
            }
            self.refresh_known_quote_edges(state, &mut destination)?;
            // Apply the posterior cap after disintegration. A collection of
            // different possible observations is not one conditional posterior.
            let axes = self
                .observation
                .axes_for_source(self.model, &destination, &observation)?;
            for (coordinates, mut posterior) in
                self.diffusion_raw_for_axes(&destination, flow, 0.0, &axes, &[])?.0
            {
                // Receipt time belongs to the observable sigma-field. Keep
                // different first-arrival times distinct in alpha extraction.
                posterior.time = endpoint.time;
                let key = serde_json::to_string(&(
                    endpoint.time.to_bits(),
                    observation.clone(),
                    coordinates,
                ))
                .map_err(|e| e.to_string())?;
                outcomes.push((key, posterior));
            }
        }
        Ok(outcomes)
    }
    /// Condition the same finite continuous operator used by control on the
    /// coordinates actually received at this step. An absent coordinate is
    /// integrated out, never replaced by a stale snapshot or a branch mean.
    ///
    /// A positive duration advances this valid starting state to its endpoint.
    /// At zero duration this only selects the already evolved endpoint and
    /// cannot advance physical clocks, wealth, or resources a second time.
    /// The exact atom support is intentional: it is a finite approximation,
    /// not a continuous observation density or a statistical qualification.
    pub fn condition_continuous(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
        observed: &[(usize, f64)],
    ) -> Result<JointTransition> {
        self.model.validate_joint(self.law, state)?;
        self.condition_validated_coordinates(state, flow, dt, observed)
    }

    fn condition_validated_coordinates(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
        observed: &[(usize, f64)],
    ) -> Result<JointTransition> {
        let mut seen = std::collections::BTreeSet::new();
        for (axis, value) in observed {
            if !value.is_finite() || !seen.insert(*axis) {
                return Err("invalid or duplicate received joint coordinate".into());
            }
            if !self.observation.direct_axes.contains(axis)
                && !self
                    .observation
                    .order_relative_axes
                    .iter()
                    .any(|(allowed, _, _)| allowed == axis)
            {
                return Err("received joint coordinate lacks a common observation map".into());
            }
        }
        // Only requested order-relative axes need common identities. Hidden
        // order differences must not block a separate direct market receipt.
        let selected = JointObservationMap {
            clock_axes: vec![],
            source_axes: vec![],
            direct_axes: self
                .observation
                .direct_axes
                .iter()
                .copied()
                .filter(|axis| seen.contains(axis))
                .collect(),
            order_relative_axes: self
                .observation
                .order_relative_axes
                .iter()
                .copied()
                .filter(|(axis, _, _)| seen.contains(axis))
                .collect(),
            quote_edges: self.observation.quote_edges.clone(),
        };
        let axes = selected.axes(self.model, state)?;
        if !dt.is_finite() || dt < 0.0 {
            return Err("invalid continuous conditioning duration".into());
        }
        let mut endpoint = state.clone();
        endpoint.time += dt;
        if dt > 0.0 && (!endpoint.time.is_finite() || endpoint.time <= state.time) {
            return Err("continuous conditioning clock lacks positive resolution".into());
        }
        self.observation
            .advance_known_clocks(self.model, &mut endpoint, flow, dt)?;
        let (mut groups, density_scale) =
            self.diffusion_raw_for_axes(&endpoint, flow, dt, &axes, observed)?;
        let (_, mut next) = groups.pop().ok_or(qvi::OUTSIDE_SUPPORT)?;
        if !groups.is_empty() {
            return Err("received coordinates select more than one observation group".into());
        }
        let mass = normalize_joint(&mut next)?;
        // A point match is a probability; a Gaussian receipt is a density
        // (scale 0 means every received coordinate was a point).
        let density = density_scale.filter(|scale| *scale != 0.0);
        if density.is_none() && mass > 1.0 + 1e-10 {
            return Err("finite joint observation probability exceeds one".into());
        }
        for (axis, value) in observed {
            next.known_coordinates[*axis] = *value;
        }
        self.refresh_known_quote_edges(state, &mut next)?;
        self.model.validate_joint(self.law, &next)?;
        Ok(JointTransition {
            expected_wealth: joint_wealth(&next),
            posterior: next,
            log_likelihood: match density {
                Some(scale) => mass.ln() + scale,
                None => mass.min(1.0).ln(),
            },
            error: None,
        })
    }
    #[cfg(test)]
    fn diffusion_outcomes_for_axes(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
        axes: &[usize],
    ) -> Result<Vec<(f64, JointPosterior)>> {
        let mut result = Vec::new();
        for (_, mut posterior) in self.diffusion_raw_for_axes(state, flow, dt, axes, &[])?.0 {
            let probability = normalize_joint(&mut posterior)?;
            self.model.validate_joint(self.law, &posterior)?;
            result.push((probability, posterior));
        }
        let mass: f64 = result.iter().map(|(weight, _)| weight).sum();
        if !mass.is_finite() || (mass - 1.0).abs() > 1e-10 {
            return Err("finite joint diffusion does not conserve probability".into());
        }
        Ok(result)
    }
    fn diffusion_raw_for_axes(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
        axes: &[usize],
        receipt: &[(usize, f64)],
    ) -> Result<(Vec<(Vec<u64>, JointPosterior)>, Option<f64>)> {
        if !dt.is_finite() || dt < 0.0 {
            return Err("invalid finite joint diffusion interval".into());
        }
        if let Some(mark) = self.mark_wealth {
            mark.validate(self.model)?;
        }
        let prefix = self.model.hidden_states - 1;
        let n = self.model.dimension;
        let mut groups = std::collections::BTreeMap::<Vec<u64>, JointBranchMeasure>::new();
        let moment_axes = match state.branches.first() {
            Some(branch) if self.law.path_risk.is_none() => {
                gaussian::moment_axes(self.model.joint_flow(&branch.state, flow)?, prefix)
            }
            _ => Vec::new(),
        };
        let mut place = |branch: JointBranch| -> Result<()> {
            let key = axes
                .iter()
                .map(|axis| {
                    let value = branch.state.coordinates[*axis];
                    if value == 0.0 {
                        0.0_f64.to_bits()
                    } else {
                        value.to_bits()
                    }
                })
                .collect();
            groups
                .entry(key)
                .or_insert_with(|| {
                    JointBranchMeasure::with_moment_axes(
                        self.law.maximum_branches,
                        moment_axes.clone(),
                    )
                })
                .insert(branch)?;
            if groups.len() > self.law.maximum_observations {
                return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
            }
            Ok(())
        };
        // Branches conditioned on a real receipt, with the predictive
        // log-density of their Gaussian coordinates (0 for a point match).
        let mut scored: Vec<(JointBranch, f64)> = Vec::new();
        let mut accept = |mut branch: JointBranch,
                          scored: &mut Vec<(JointBranch, f64)>|
         -> Result<()> {
            let mark = match self.mark_wealth {
                Some(mark) => Some((
                    mark.mark_axis,
                    self.law
                        .catalog
                        .get(branch.state.mode)
                        .ok_or("physical mark wealth inventory absent")?
                        .inventory_lots as f64
                        * mark.tick_lot_value,
                )),
                None => None,
            };
            if !receipt.is_empty() {
                if let Some(log_density) = branch.condition_received(receipt, mark)? {
                    scored.push((branch, log_density));
                }
                return Ok(());
            }
            if branch.covariance.is_some() && !axes.is_empty() {
                for outcome in branch.observation_outcomes(axes, mark)? {
                    place(outcome)?;
                }
                return Ok(());
            }
            place(branch)
        };
        for branch in &state.branches {
            if dt == 0.0 {
                // Endpoint disintegration is the identity physical operator:
                // do not split a conditional theta group, evaluate unneeded
                // evolution coefficients, or alter wealth at zero duration.
                accept(branch.clone(), &mut scored)?;
                continue;
            }
            for (hidden, probability) in branch.theta.probabilities()?.into_iter().enumerate() {
                if probability == 0.0 {
                    continue;
                }
                let source = self.model.joint_point(
                    branch,
                    hidden,
                    positive_product(branch.mass, probability)?,
                )?;
                let f = self.model.joint_flow(&source.state, flow)?;
                let mut factors = Vec::new();
                for (axis, field) in f.variance.iter().enumerate() {
                    let variance = nonnegative_joint(field.at(&source.state.coordinates)?)?;
                    if variance == 0.0 {
                        continue;
                    }
                    if axis < prefix {
                        return Err(
                            "physical diffusion cannot perturb a posterior simplex coordinate"
                                .into(),
                        );
                    }
                    let mut factor = vec![0.0; n];
                    factor[axis] = variance.sqrt();
                    factors.push(factor);
                }
                for factor in &f.factors {
                    let variance =
                        nonnegative_joint(factor.variance.at(&source.state.coordinates)?)?;
                    if factor.loadings.len() != n || factor.loadings.iter().any(|v| !v.is_finite())
                    {
                        return Err("invalid joint diffusion loading".into());
                    }
                    if variance == 0.0 || factor.loadings.iter().all(|v| *v == 0.0) {
                        continue;
                    }
                    if factor.loadings[..prefix].iter().any(|v| *v != 0.0) {
                        return Err(
                            "physical diffusion cannot perturb a posterior simplex coordinate"
                                .into(),
                        );
                    }
                    factors.push(
                        factor
                            .loadings
                            .iter()
                            .map(|v| v * variance.sqrt())
                            .collect(),
                    );
                }
                if source
                    .path_risk
                    .as_ref()
                    .is_some_and(|risk| risk.at_seconds >= state.time)
                {
                    return Err(
                        "positive continuous risk interval lacks its true starting clock".into(),
                    );
                }
                let proof = source
                    .path_risk
                    .as_ref()
                    .map(|initial| {
                        super::wealth::enclose_deterministic_path(
                            super::wealth::DeterministicPathInput {
                                flow: f,
                                coordinates: &source.state.coordinates,
                                physical_axis_start: prefix,
                                hidden,
                                inventory_lots: self.law.catalog[source.state.mode].inventory_lots,
                                lot_atoms: self.law.lot_atoms,
                                mark_wealth: self.mark_wealth,
                                initial,
                                end_seconds: state.time,
                                contract: self.law.path_risk.as_ref(),
                            },
                        )
                    })
                    .transpose()?
                    .flatten();
                let mut mean = source.clone();
                for axis in prefix..n {
                    mean.state.coordinates[axis] +=
                        f.drift[axis].flow_increment(axis, &source.state.coordinates, dt)?;
                }
                let drift_wealth = dt * f.wealth_rate[hidden].at(&source.state.coordinates)?;
                mean.accrued_wealth += drift_wealth;
                mean.unnotified_decay(f, dt);
                // Linear-Gaussian coordinates advance by their exact moment
                // equations and stay one branch (`gaussian`); a path-risk
                // contract needs the per-atom enclosure of the cubature.
                if self.law.path_risk.is_none()
                    && source.path_risk.is_none()
                    && let Some((moved, covariance)) = gaussian::step(f, &source, prefix, n, dt)?
                {
                    for (axis, value) in moved {
                        mean.state.coordinates[axis] = value;
                    }
                    mean.covariance = covariance;
                    factors.clear();
                }
                let count = factors.len() as f64;
                let directions = factors.iter().flat_map(|factor| {
                    [-1.0, 1.0]
                        .into_iter()
                        .map(move |sign| Some((factor, sign)))
                });
                // One candidate at a time. Keep the positive cubature's
                // mutually exclusive directions, including their joint dependence.
                for step in factors
                    .is_empty()
                    .then_some(None)
                    .into_iter()
                    .chain(directions)
                {
                    let mut candidate = mean.clone();
                    if let Some((factor, sign)) = step {
                        candidate.mass = positive_product(candidate.mass, 1.0 / (2.0 * count))?;
                        let displacement = sign * (dt * count).sqrt();
                        for (coordinate, loading) in
                            candidate.state.coordinates.iter_mut().zip(factor)
                        {
                            *coordinate += displacement * loading;
                        }
                    }
                    let mut path_delta = crate::risk::PathInterval::point(drift_wealth);
                    if let Some(mark) = self.mark_wealth {
                        // The point step has already changed inventory and
                        // booked fills, fees and price jumps. Use that physical
                        // inventory, not the last notified account position.
                        let inventory = self
                            .law
                            .catalog
                            .get(source.state.mode)
                            .ok_or("physical mark wealth inventory absent")?
                            .inventory_lots;
                        let before_mark = source.state.coordinates[mark.mark_axis];
                        let after_mark = candidate.state.coordinates[mark.mark_axis];
                        if !before_mark.is_finite()
                            || !after_mark.is_finite()
                            || before_mark <= 0.0
                            || after_mark <= 0.0
                        {
                            return Err(qvi::OUTSIDE_SUPPORT.into());
                        }
                        let change = after_mark - before_mark;
                        let marked_delta = inventory as f64 * change * mark.tick_lot_value;
                        candidate.accrued_wealth += marked_delta;
                        path_delta =
                            path_delta.add(crate::risk::PathInterval::point(marked_delta))?;
                    }
                    if let (Some(proof), Some(contract), Some(risk)) =
                        (&proof, &self.law.path_risk, &mut candidate.path_risk)
                    {
                        risk.advance_enclosed_segment(contract, proof)?;
                        // Bind the carried true-coordinate enclosure to the
                        // numerical branch representation that produced it.
                        // Any later uncertified coordinate reset breaks this
                        // binding rather than reusing a stale physical tube.
                        risk.physical_coordinate_reference =
                            Some(candidate.state.coordinates.clone());
                    } else {
                        candidate.advance_path_interval(self.law, state.time, path_delta)?;
                    }
                    candidate.theta.validate(self.model.hidden_states)?;
                    if !candidate.accrued_wealth.is_finite() {
                        return Err("nonfinite joint continuous wealth".into());
                    }
                    accept(candidate, &mut scored)?;
                }
            }
        }
        // Receipt weights are mass × predictive density; the common factor
        // exp(scale) is returned so the masses stay representable.
        let mut density_scale = None;
        if !receipt.is_empty() {
            let scale = scored
                .iter()
                .map(|(_, log_density)| *log_density)
                .fold(f64::NEG_INFINITY, f64::max);
            if scale.is_finite() {
                for (mut branch, log_density) in scored {
                    branch.mass *= (log_density - scale).exp();
                    if branch.mass > 0.0 {
                        place(branch)?;
                    }
                }
                density_scale = Some(scale);
            }
        }
        let mut result = Vec::with_capacity(groups.len());
        for (key, measure) in groups {
            let mut posterior = state.with_branches(measure.into_branches());
            for (axis, bits) in axes.iter().zip(&key) {
                posterior.known_coordinates[*axis] = f64::from_bits(*bits);
            }
            self.refresh_known_quote_edges(state, &mut posterior)?;
            result.push((key, posterior));
        }
        Ok((result, density_scale))
    }
}
impl JointKernel<'_> {
    /// Coordinates a moment-preserving merge may average under `flow`.
    pub(super) fn moment_axes(&self, state: &JointPosterior, flow: &str) -> Result<Vec<usize>> {
        Ok(match state.branches.first() {
            Some(branch) if self.law.path_risk.is_none() => gaussian::moment_axes(
                self.model.joint_flow(&branch.state, flow)?,
                self.model.hidden_states - 1,
            ),
            _ => Vec::new(),
        })
    }
}
impl qvi::SparseInformationModel for JointKernel<'_> {
    type State = JointPosterior;
    fn state_key(&self, time: f64, state: &JointPosterior) -> Result<(u64, Vec<u8>)> {
        Ok((time.to_bits(), self.value_state_key(state)?.into_bytes()))
    }
    fn version(&self) -> Result<String> {
        super::controller::fingerprint(&(
            posterior::KEY_VERSION,
            "joint-normalization-neumaier-v1",
            first_arrival::WAIT_PROOF_VERSION,
            self.model,
            self.law,
            self.propagation,
            self.maximum_review_seconds,
            &self.observation,
            &self.mark_wealth,
        ))
    }
    fn validate_state(&self, time: f64, state: &JointPosterior) -> Result<()> {
        if time != state.time {
            return Err("joint control and posterior clocks disagree".into());
        }
        self.model.validate_joint(self.law, state)?;
        if let Some(mark) = self.mark_wealth {
            mark.validate(self.model)?;
            if state.known_coordinates[mark.mark_axis] <= 0.0
                || state.branches.iter().any(|b| {
                    !b.state.coordinates[mark.mark_axis].is_finite()
                        || b.state.coordinates[mark.mark_axis] <= 0.0
                })
            {
                return Err(qvi::OUTSIDE_SUPPORT.into());
            }
        }
        self.observation.allowed_axes(self.model)?;
        for branch in &state.branches {
            if !self.model.joint_viable(branch, false)? {
                return Err(qvi::RISK_OUTSIDE_SUPPORT.into());
            }
        }
        Ok(())
    }
    fn terminal(&self, _time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        let mut value = 0.0;
        for branch in &state.branches {
            value += branch.mass * self.model.joint_terminal(branch)?;
        }
        Ok(qvi::SparseTerminal { value, error: None })
    }
    fn intervention_rank(&self, state: &JointPosterior) -> Result<u64> {
        state
            .branches
            .iter()
            .map(|b| self.model.intervention_rank(&b.state))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max()
            .ok_or_else(|| "empty joint intervention support".into())
    }
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
    ) -> Result<Vec<qvi::SparseAction<JointPosterior>>> {
        let known = self
            .model
            .modes
            .get(state.known_mode)
            .ok_or("unknown canonical control mode")?;
        let mut actions = Vec::new();
        for flow in &known.flows {
            if state.branches.iter().all(|branch| {
                self.model.modes[branch.state.mode]
                    .flows
                    .iter()
                    .any(|candidate| candidate.id == flow.id)
            }) {
                actions.push(self.selected_action(time, remaining, state, &flow.id)?);
            }
        }
        for impulse in &known.interventions {
            if self.law.command_intervention(state.known_mode, &impulse.id)
                || state.branches.iter().all(|branch| {
                    self.model.modes[branch.state.mode]
                        .interventions
                        .iter()
                        .any(|candidate| candidate.id == impulse.id)
                })
            {
                actions.push(self.selected_action(time, remaining, state, &impulse.id)?);
            }
        }
        Ok(actions)
    }
}

impl Model {
    pub fn validate_live_joint(&self, law: &JointLaw, posterior: &JointPosterior) -> Result<()> {
        self.validate_joint(law, posterior)?;
        if posterior
            .known_commands
            .iter()
            .chain(posterior.branches.iter().flat_map(|b| &b.commands))
            .any(|c| {
                matches!(c.identity, JointCommandIdentity::Planned { .. })
                    || c.target.iter().chain(c.result.iter()).any(|o| {
                        matches!(o.key, JointOrderIdentity::Planned { .. })
                            || o.price_atoms.is_none()
                    })
            })
        {
            return Err("planned value-tree commands cannot enter canonical live posterior".into());
        }
        if posterior
            .known_order_keys
            .iter()
            .flatten()
            .any(|o| matches!(o.key, JointOrderIdentity::Planned { .. }) || o.price_atoms.is_none())
            || posterior.branches.iter().any(|b| {
                b.order_keys
                    .iter()
                    .flatten()
                    .chain(b.pending.iter().flat_map(|p| {
                        p.fills
                            .iter()
                            .map(|f| &f.order)
                            .chain(p.completion.iter().map(|c| &c.order))
                    }))
                    .any(|o| {
                        matches!(o.key, JointOrderIdentity::Planned { .. })
                            || o.price_atoms.is_none()
                    })
            })
        {
            return Err("planned value-tree orders cannot enter canonical live posterior".into());
        }
        Ok(())
    }
}

fn observed_joint_label(label: &str) -> &str {
    label.split_once("=>").map_or(label, |(base, _)| base)
}
fn transport_other_orders(
    law: &JointLaw,
    source: usize,
    flow: &str,
    label: &str,
    branch: &mut JointBranch,
) -> Result<()> {
    let binding = law
        .other_events
        .iter()
        .find(|e| e.mode == source && e.flow == flow && e.label == label)
        .ok_or("command event lacks physical order transport")?;
    let before = branch.clone();
    branch.transport_commands(&before, &binding.destination_commands)?;
    branch.transport_priority(&before, &binding.destination_slots)?;
    branch.order_keys = binding
        .destination_slots
        .iter()
        .map(|slot| slot.and_then(|i| branch.order_keys.get(i).cloned().flatten()))
        .collect();
    branch.install_command_orders(law)?;
    Ok(())
}

fn known_order_binding<'a>(
    posterior: &'a JointPosterior,
    key: &super::market::OrderKey,
) -> Result<&'a JointOrderBinding> {
    let identity = JointOrderIdentity::Canonical(key.clone());
    posterior
        .known_order_keys
        .iter()
        .flatten()
        .chain(posterior.terminal_claims.iter().map(|c| &c.order))
        .chain(
            posterior
                .known_commands
                .iter()
                .flat_map(|c| c.target.iter().chain(c.result.iter())),
        )
        .find(|o| o.key == identity)
        .ok_or_else(|| "private order absent from known state and terminal claims".into())
}

fn apply_known_catalog_transport(
    law: &JointLaw,
    posterior: &mut JointPosterior,
    transport: &super::parametric::CatalogTransport,
) -> Result<()> {
    use super::parametric::CatalogPriceSource;
    let mode = law
        .catalog
        .iter()
        .position(|m| {
            m.inventory_lots == transport.state.inventory_lots
                && m.sides == transport.state.sides
                && m.commands == transport.state.commands
        })
        .ok_or("known command lifecycle leaves released catalog")?;
    let keys = transport
        .destination_slots
        .iter()
        .enumerate()
        .map(|(slot, from)| match &transport.order_price_sources[slot] {
            Some(CatalogPriceSource::Command(index)) => posterior
                .known_commands
                .get(*index)
                .and_then(|c| c.result.clone()),
            _ => from.and_then(|i| posterior.known_order_keys.get(i).cloned().flatten()),
        })
        .collect::<Vec<_>>();
    let commands = transport
        .destination_commands
        .iter()
        .map(|from| {
            posterior
                .known_commands
                .get(from.ok_or("known lifecycle unexpectedly creates command")?)
                .cloned()
                .ok_or_else(|| "known command transport absent".to_string())
        })
        .collect::<Result<Vec<_>>>()?;
    let reset = transport.price_reset(
        law,
        posterior.known_mode,
        mode,
        posterior.known_coordinates.len(),
    )?;
    posterior.known_coordinates = reset
        .apply(&State {
            mode: posterior.known_mode,
            coordinates: posterior.known_coordinates.clone(),
        })?
        .coordinates;
    posterior.known_mode = mode;
    posterior.known_order_keys = keys;
    posterior.known_commands = commands;
    Ok(())
}

fn update_known_other(
    model: &Model,
    law: &JointLaw,
    posterior: &mut JointPosterior,
    flow: &str,
    label: &str,
) -> Result<()> {
    let source = State {
        mode: posterior.known_mode,
        coordinates: posterior.known_coordinates.clone(),
    };
    let f = model.joint_flow(&source, flow)?;
    let mut mapped: Option<(
        State,
        Vec<Option<JointOrderBinding>>,
        Vec<JointCommandBinding>,
    )> = None;
    for mark in f
        .observations
        .iter()
        .filter(|m| observed_joint_label(&m.label) == label)
    {
        let binding = law
            .other_events
            .iter()
            .find(|e| e.mode == source.mode && e.flow == flow && e.label == mark.label)
            .ok_or("known command lacks transport")?;
        let state = mark.reset.apply(&source)?;
        let commands = binding
            .destination_commands
            .iter()
            .map(|from| {
                posterior
                    .known_commands
                    .get(from.ok_or("receipt unexpectedly creates command")?)
                    .cloned()
                    .ok_or_else(|| "known receipt command absent".to_string())
            })
            .collect::<Result<Vec<_>>>()?;
        let mut keys = binding
            .destination_slots
            .iter()
            .map(|slot| slot.and_then(|i| posterior.known_order_keys.get(i).cloned().flatten()))
            .collect::<Vec<_>>();
        for (index, command) in posterior.known_commands.iter().enumerate() {
            if binding.destination_commands.contains(&Some(index)) {
                continue;
            }
            if let super::parametric::CatalogCommandAction::Amend { order, .. } =
                &law.catalog[source.mode].commands[index].action
            {
                if let Some(slot) = commands::command_slot(law, source.mode, order)? {
                    if let Some(destination) = binding
                        .destination_slots
                        .iter()
                        .position(|from| *from == Some(slot))
                    {
                        keys[destination] = command.result.clone();
                    }
                }
            }
        }
        for (index, descriptor) in law.catalog[state.mode].commands.iter().enumerate() {
            if let Some(slot) = commands::command_slot(law, state.mode, descriptor.action.order())?
            {
                if keys[slot].is_none() {
                    keys[slot] = commands[index]
                        .result
                        .clone()
                        .or_else(|| commands[index].target.clone());
                }
            }
        }
        if let Some((previous, previous_keys, previous_commands)) = &mapped {
            if previous.mode != state.mode
                || previous.coordinates != state.coordinates
                || *previous_keys != keys
                || *previous_commands != commands
            {
                return Err(
                    "observed command does not determine a unique canonical projection".into(),
                );
            }
        } else {
            mapped = Some((state, keys, commands));
        }
    }
    let (state, keys, commands) = mapped.ok_or("observed command absent from known catalog")?;
    posterior.known_mode = state.mode;
    posterior.known_coordinates = state.coordinates;
    posterior.known_order_keys = keys;
    posterior.known_commands = commands;
    Ok(())
}

fn update_predicted_known_fill(
    law: &JointLaw,
    posterior: &mut JointPosterior,
    order: &JointOrderBinding,
    quantity: i64,
) -> Result<()> {
    use super::parametric::{CommandKind, OrderPending, SideState};
    if quantity <= 0 || quantity % law.lot_atoms != 0 {
        return Err("observed partial fill outside catalog lot support".into());
    }
    let lots = quantity / law.lot_atoms;
    let current = law
        .catalog
        .get(posterior.known_mode)
        .ok_or("known fill catalog mode missing")?;
    if let Some(index) = posterior
        .terminal_claims
        .iter()
        .position(|c| c.order.key == order.key)
    {
        let claim = &mut posterior.terminal_claims[index];
        if claim.order != *order {
            return Err("late fill changed terminal order identity".into());
        }
        let accounted = claim
            .accounted_atoms
            .checked_add(quantity)
            .ok_or("terminal accounting overflow")?;
        if accounted > claim.filled_atoms {
            return Err("late fill exceeds terminal cumulative quantity".into());
        }
        claim.accounted_atoms = accounted;
        let inventory = current
            .inventory_lots
            .checked_add(i64::from(order.side) * lots)
            .ok_or("late fill inventory overflow")?;
        posterior.known_mode = law
            .catalog
            .iter()
            .position(|m| {
                m.inventory_lots == inventory
                    && m.sides == current.sides
                    && m.commands == current.commands
            })
            .ok_or("late fill leaves released catalog")?;
        if accounted == claim.filled_atoms {
            posterior.terminal_claims.remove(index);
        }
        return Ok(());
    }
    let slot = posterior
        .known_order_keys
        .iter()
        .position(|o| o.as_ref().is_some_and(|o| o.key == order.key))
        .or_else(|| {
            posterior
                .known_commands
                .iter()
                .enumerate()
                .find_map(|(index, c)| {
                    if !c.result.as_ref().is_some_and(|r| r.key == order.key) {
                        return None;
                    }
                    super::parametric::catalog_order_slot(
                        &super::parametric::catalog_mode_state(current),
                        current.commands[index].action.order(),
                    )
                })
        })
        .ok_or("observed fill order absent from known state")?;
    if !current.commands.is_empty() {
        let mut transport = super::parametric::CatalogTransport::from_mode(current);
        let (side, state) = transport
            .state
            .sides
            .get_mut(slot)
            .ok_or("known fill slot missing")?;
        let SideState::Order {
            total_lots,
            filled_lots,
            pending,
            ..
        } = state
        else {
            return Err("known fill refers to non-order slot".into());
        };
        let effective_total = match pending {
            OrderPending::Amend { new_total_lots, .. }
                if order.key
                    != posterior.known_order_keys[slot]
                        .as_ref()
                        .ok_or("known order absent")?
                        .key =>
            {
                *new_total_lots
            }
            _ => *total_lots,
        };
        *filled_lots = filled_lots
            .checked_add(lots)
            .ok_or("known fill quantity overflow")?;
        if *filled_lots > effective_total {
            return Err("known fill exceeds command order quantity".into());
        }
        let complete = *filled_lots == effective_total;
        transport.state.inventory_lots = transport
            .state
            .inventory_lots
            .checked_add(i64::from(*side) * lots)
            .ok_or("known inventory overflow")?;
        if complete {
            transport.remove_order(slot)?;
        }
        transport.normalize();
        return apply_known_catalog_transport(law, posterior, &transport);
    }
    let mut sides = current.sides.clone();
    let (side, state) = sides.get_mut(slot).ok_or("known fill slot missing")?;
    let SideState::Order {
        total_lots,
        filled_lots,
        pending,
        reduce_only,
    } = *state
    else {
        return Err("known fill refers to non-order slot".into());
    };
    let filled = filled_lots
        .checked_add(lots)
        .ok_or("known fill quantity overflow")?;
    if filled > total_lots {
        return Err("known fill exceeds catalog order quantity".into());
    }
    *state = if filled < total_lots {
        SideState::Order {
            total_lots,
            filled_lots: filled,
            pending,
            reduce_only,
        }
    } else {
        match pending {
            OrderPending::Resting => SideState::Empty,
            OrderPending::Place(status) => SideState::Orphan(CommandKind::Post, status),
            OrderPending::Cancel(status) => SideState::Orphan(CommandKind::Cancel, status),
            OrderPending::Amend { status, .. } => SideState::Orphan(CommandKind::Amend, status),
            OrderPending::Reduce(status) => SideState::Orphan(CommandKind::Reduce, status),
        }
    };
    let inventory = current
        .inventory_lots
        .checked_add(i64::from(*side) * lots)
        .ok_or("known inventory overflow")?;
    let mut transported = vec![None; sides.len()];
    for side in [-1i8, 1] {
        let side_slots: Vec<_> = sides
            .iter()
            .enumerate()
            .filter(|(_, (s, _))| *s == side)
            .map(|(i, _)| i)
            .collect();
        let mut ordered: Vec<_> = side_slots
            .iter()
            .map(|i| {
                (
                    sides[*i].1,
                    posterior.known_order_keys.get(*i).cloned().flatten(),
                )
            })
            .collect();
        ordered.sort_by_key(|(state, _)| !matches!(state, SideState::Order { .. }));
        for (destination, (mut state, key)) in side_slots.into_iter().zip(ordered) {
            if let SideState::Order { .. } = &mut state {
                transported[destination] = key.clone();
            }
            if matches!(state, SideState::Orphan(CommandKind::Reduce, _)) {
                transported[destination] = key;
            }
            sides[destination].1 = state;
        }
    }
    let mode = law
        .catalog
        .iter()
        .position(|m| m.inventory_lots == inventory && m.sides == sides)
        .ok_or("known private notification leaves released catalog")?;
    posterior.known_mode = mode;
    posterior.known_order_keys = transported;
    Ok(())
}

fn update_predicted_known_completion(
    law: &JointLaw,
    posterior: &mut JointPosterior,
    order: &JointOrderBinding,
    total_atoms: i64,
    filled_atoms: i64,
) -> Result<()> {
    use super::parametric::{CommandKind, OrderPending, SideState};
    let current = law
        .catalog
        .get(posterior.known_mode)
        .ok_or("completion known mode absent")?;
    if !current.commands.is_empty() {
        let index = posterior
            .known_commands
            .iter()
            .enumerate()
            .find_map(|(index, c)| {
                let matches = match current.commands[index].action {
                    super::parametric::CatalogCommandAction::Reduce { .. } => c.result.as_ref(),
                    super::parametric::CatalogCommandAction::Amend { .. } => c.target.as_ref(),
                    _ => None,
                }
                .is_some_and(|r| r.key == order.key);
                matches.then_some(index)
            })
            .ok_or("completion command absent from known state")?;
        let amend_cancelled = matches!(
            current.commands[index].action,
            super::parametric::CatalogCommandAction::Amend { .. }
        );
        let slot = posterior
            .known_order_keys
            .iter()
            .position(|o| o.as_ref().is_some_and(|o| o.key == order.key));
        let expected_total = if amend_cancelled {
            slot.and_then(|slot| match current.sides[slot].1 {
                SideState::Order { total_lots, .. } => total_lots.checked_mul(law.lot_atoms),
                _ => None,
            })
        } else {
            match current.commands[index].action {
                super::parametric::CatalogCommandAction::Reduce { lots, .. } => {
                    lots.checked_mul(law.lot_atoms)
                }
                _ => None,
            }
        };
        if expected_total.is_some_and(|total| total != total_atoms)
            || (!amend_cancelled && expected_total.is_none())
        {
            return Err("terminal total differs from known command or original order".into());
        }
        let accounted_atoms = posterior
            .known_order_keys
            .iter()
            .position(|o| o.as_ref().is_some_and(|o| o.key == order.key))
            .map(|slot| match current.sides[slot].1 {
                SideState::Order { filled_lots, .. } => filled_lots
                    .checked_mul(law.lot_atoms)
                    .ok_or("known terminal fill overflow"),
                _ => Ok(total_atoms),
            })
            .transpose()?
            .unwrap_or(total_atoms);
        if total_atoms <= 0 || filled_atoms < accounted_atoms || filled_atoms > total_atoms {
            return Err("terminal cumulative quantity conflicts with accounted fills".into());
        }
        if filled_atoms > accounted_atoms {
            posterior.terminal_claims.push(KnownTerminalClaim {
                order: order.clone(),
                total_atoms,
                filled_atoms,
                accounted_atoms,
            });
        }
        let mut transport = super::parametric::CatalogTransport::from_mode(current);
        if amend_cancelled {
            if let Some(slot) = slot {
                transport.remove_order(slot)?;
            }
        }
        transport.confirm(index)?;
        return apply_known_catalog_transport(law, posterior, &transport);
    }
    let slot = posterior
        .known_order_keys
        .iter()
        .position(|key| key.as_ref().is_some_and(|key| key.key == order.key))
        .ok_or("completion order absent from known state")?;
    let mut sides = current.sides.clone();
    let accounted_atoms = match sides[slot].1 {
        SideState::Order {
            total_lots,
            filled_lots,
            reduce_only: true,
            pending: OrderPending::Reduce(_),
            ..
        } => {
            if total_lots.checked_mul(law.lot_atoms) != Some(total_atoms) {
                return Err("terminal total differs from known order".into());
            }
            filled_lots
                .checked_mul(law.lot_atoms)
                .ok_or("known terminal fill overflow")?
        }
        SideState::Orphan(CommandKind::Reduce, _) => total_atoms,
        _ => return Err("terminal receipt does not identify an IOC command".into()),
    };
    if total_atoms <= 0 || filled_atoms < accounted_atoms || filled_atoms > total_atoms {
        return Err("terminal cumulative quantity conflicts with accounted fills".into());
    }
    if filled_atoms > accounted_atoms {
        posterior.terminal_claims.push(KnownTerminalClaim {
            order: order.clone(),
            total_atoms,
            filled_atoms,
            accounted_atoms,
        });
    }
    sides[slot].1 = SideState::Empty;
    let mut keys = posterior.known_order_keys.clone();
    keys[slot] = None;
    for side in [-1i8, 1] {
        let slots: Vec<_> = sides
            .iter()
            .enumerate()
            .filter(|(_, (s, _))| *s == side)
            .map(|(i, _)| i)
            .collect();
        let mut ordered: Vec<_> = slots
            .iter()
            .map(|i| (sides[*i].1, keys[*i].clone()))
            .collect();
        ordered.sort_by_key(|(state, _)| !matches!(state, SideState::Order { .. }));
        for (slot, (state, key)) in slots.into_iter().zip(ordered) {
            sides[slot].1 = state;
            keys[slot] = key;
        }
    }
    posterior.known_mode = law
        .catalog
        .iter()
        .position(|mode| mode.inventory_lots == current.inventory_lots && mode.sides == sides)
        .ok_or("completion leaves released known catalog")?;
    posterior.known_order_keys = keys;
    Ok(())
}
fn next_planned_sequence(prior: &JointPosterior) -> Result<u64> {
    prior
        .known_order_keys
        .iter()
        .flatten()
        .chain(prior.branches.iter().flat_map(|b| {
            b.order_keys
                .iter()
                .flatten()
                .chain(b.pending.iter().flat_map(|p| {
                    p.fills
                        .iter()
                        .map(|f| &f.order)
                        .chain(p.completion.iter().map(|c| &c.order))
                }))
        }))
        .filter_map(|o| match o.key {
            JointOrderIdentity::Planned { sequence, .. } => Some(sequence),
            JointOrderIdentity::Canonical(_) => None,
        })
        .chain(
            prior
                .known_commands
                .iter()
                .chain(prior.branches.iter().flat_map(|b| &b.commands))
                .filter_map(|c| match c.identity {
                    JointCommandIdentity::Planned { sequence, .. } => Some(sequence),
                    JointCommandIdentity::Canonical(_) => None,
                }),
        )
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| "planned order identity overflow".into())
}

#[cfg(test)]
mod joint_notification_invariants {
    use super::super::parametric::{CatalogMode, OrderPending, SideState};
    use super::*;

    fn scalar(intercept: f64) -> Affine {
        Affine {
            intercept,
            coefficients: vec![0.0],
            nonlinear: vec![],
        }
    }
    pub(super) fn fixture() -> (Model, JointLaw, JointPosterior, Propagation) {
        let flow = FlowSpec {
            scheduled: None,
            id: "wait".into(),
            plan: Plan::default(),
            hidden_rates: vec![vec![scalar(0.0)]],
            hidden_wealth: vec![vec![scalar(0.0)]],
            drift: vec![scalar(0.0)],
            variance: vec![scalar(0.0)],
            factors: vec![],
            wealth_rate: vec![scalar(0.0)],
            observations: vec![],
        };
        let mut modes: Vec<_> = (0..3)
            .map(|_| Mode {
                resource_rank: 1,
                flows: vec![flow.clone()],
                interventions: vec![],
                terminal: vec![scalar(0.0)],
                resolved_boundary: None,
            })
            .collect();
        modes[0].flows[0].observations.push(MarkedObservation {
            label: "physical_fill".into(),
            kernel: vec![vec![scalar(2.0)]],
            wealth: vec![vec![scalar(7.0)]],
            reset: Reset {
                mode: 2,
                scale: vec![1.0],
                shift: vec![-3.0],
                couplings: vec![],
            },
        });
        let model = Model {
            execution_hash: None,
            identity: Identity {
                venue: "fixed-input".into(),
                account: "invariant".into(),
                instrument: "unit".into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            feature_version: "f".into(),
            observation_version: "o".into(),
            calibration_version: "c".into(),
            hidden_states: 1,
            hypotheses: vec![],
            dimension: 1,
            modes,
            risk_budgets: vec![],
            truncated_axes: vec![],
        };
        let catalog = (0..3)
            .map(|i| CatalogMode {
                name: format!("state{i}"),
                signature: format!("state{i}"),
                inventory_lots: i,
                commands: vec![],
                sides: vec![(
                    1,
                    if i == 2 {
                        SideState::Empty
                    } else {
                        SideState::Order {
                            total_lots: 2,
                            filled_lots: i,
                            pending: OrderPending::Resting,
                            reduce_only: false,
                        }
                    },
                )],
            })
            .collect();
        let law = JointLaw {
            path_risk: None,
            command_activations: vec![],
            local_execution: vec![],
            order_price_fields: vec![vec![scalar(100.0)]; 3],
            command_price_fields: vec![vec![]; 3],
            cache: Default::default(),
            lot_atoms: 1,
            catalog,
            other_events: vec![],
            interventions: vec![],
            schema: 4,
            maximum_branches: 1000,
            maximum_pending: 10,
            maximum_observations: 100,
            delivery: NotificationLaw {
                private_echo_policy: PrivateEchoPolicy::Reject,
                evidence_sha256: "a".repeat(64),
                physical_calibration_sha256: "b".repeat(64),
                private_sizes: vec![NotificationSize {
                    quantity_atoms: Some(1),
                    weight: 1.0,
                }],
                hypotheses: vec![NotificationPhases {
                    initial: vec![1.0],
                    transitions: vec![vec![0.0]],
                    public_rates: vec![3.0],
                    private_rates: vec![4.0],
                }],
            },
            events: vec![PhysicalEventBinding {
                price_guard: vec![],
                mode: 0,
                flow: "wait".into(),
                label: "physical_fill".into(),
                public_label: Some("trade".into()),
                completion: None,
                fill_legs: vec![NotificationLeg {
                    command: None,
                    slot: 0,
                    quantity_atoms: 2,
                    price_offset_atoms: 0,
                }],
                destination_slots: vec![None],
                destination_commands: vec![],
                effect_guard: vec![],
                priority_guard: vec![0],
            }],
        };
        let key = JointOrderBinding {
            key: JointOrderIdentity::Canonical(super::super::market::OrderKey {
                id: 17,
                generation: 2,
            }),
            side: 1,
            price_atoms: Some(100),
        };
        let prior = model
            .joint_prior(
                &law,
                State {
                    mode: 0,
                    coordinates: vec![8.0],
                },
                ThetaMeasure::new(vec![1.0]).unwrap(),
                None,
                0.0,
                JointExecutionInitial {
                    order_keys: vec![Some(key)],
                    commands: vec![],
                    command_effects: vec![],
                    order_priority: vec![Some(0)],
                    next_priority: 1,
                },
            )
            .unwrap();
        let propagation = Propagation {
            maximum_step: 0.01,
            maximum_steps: 1000,
            tolerance: 1e-9,
        };
        (model, law, prior, propagation)
    }
    #[test]
    fn common_cancel_resolves_stable_identity_after_hidden_rank_compression() {
        use super::super::parametric::{CatalogCommand, CatalogCommandAction, CatalogOrderRef};
        use crate::engine::CommandStatus;
        let (mut model, mut law, mut prior, _) = fixture();
        model.dimension = 2;
        let zero = Affine {
            intercept: 0.0,
            coefficients: vec![0.0; 2],
            nonlinear: vec![],
        };
        let axis = |i: usize| {
            let mut a = zero.clone();
            a.coefficients[i] = 1.0;
            a
        };
        let resting = SideState::Order {
            total_lots: 2,
            filled_lots: 0,
            pending: OrderPending::Resting,
            reduce_only: false,
        };
        let cancel = SideState::Order {
            total_lots: 2,
            filled_lots: 0,
            pending: OrderPending::Cancel(CommandStatus::Prepared),
            reduce_only: false,
        };
        let command = |index| CatalogCommand {
            action: CatalogCommandAction::Cancel {
                order: CatalogOrderRef::Active { side: 1, index },
                side: 1,
                generation_offset: 0,
            },
            status: CommandStatus::Prepared,
            after_ack: vec![],
        };
        let base = model.modes[0].clone();
        model.modes = vec![base; 4];
        for (index, mode) in model.modes.iter_mut().enumerate() {
            mode.resource_rank = if index < 2 { 2 } else { 1 };
            mode.terminal = vec![zero.clone()];
            mode.interventions.clear();
            let f = &mut mode.flows[0];
            f.hidden_rates = vec![vec![zero.clone()]];
            f.hidden_wealth = vec![vec![zero.clone()]];
            f.drift = vec![zero.clone(); 2];
            f.variance = vec![zero.clone(); 2];
            f.wealth_rate = vec![zero.clone()];
            f.observations.clear();
        }
        model.modes[0].interventions.push(InterventionSpec {
            id: "cancel-second".into(),
            plan: Plan::default(),
            reset: Reset {
                mode: 2,
                scale: vec![1.0; 2],
                shift: vec![0.0; 2],
                couplings: vec![],
            },
            wealth: zero.clone(),
        });
        law.catalog = (0..4)
            .map(|i| CatalogMode {
                name: format!("identity-{i}"),
                signature: format!("identity-{i}"),
                inventory_lots: i64::from(i % 2 == 1),
                sides: match i {
                    0 => vec![(1, resting), (1, resting)],
                    1 => vec![(1, resting), (1, SideState::Empty)],
                    2 => vec![(1, resting), (1, cancel)],
                    _ => vec![(1, cancel), (1, SideState::Empty)],
                },
                commands: match i {
                    2 => vec![command(1)],
                    3 => vec![command(0)],
                    _ => vec![],
                },
            })
            .collect();
        law.events.clear();
        law.other_events.clear();
        law.local_execution.clear();
        law.command_activations.clear();
        law.interventions = vec![JointInterventionBinding {
            mode: 0,
            action: "cancel-second".into(),
            destination_slots: vec![Some(0), Some(1)],
            new_slots: vec![],
            destination_commands: vec![None],
        }];
        law.order_price_fields = vec![
            vec![axis(0), axis(1)],
            vec![axis(0), zero.clone()],
            vec![axis(0), axis(1)],
            vec![axis(0), zero.clone()],
        ];
        law.command_price_fields = vec![vec![], vec![], vec![None], vec![None]];
        let first = prior.known_order_keys[0].clone().unwrap();
        let mut second = first.clone();
        let JointOrderIdentity::Canonical(key) = &mut second.key else {
            panic!("canonical fixture")
        };
        key.id += 1;
        second.price_atoms = Some(97);
        prior.known_coordinates = vec![100.0, 97.0];
        prior.known_order_keys = vec![Some(first), Some(second.clone())];
        let branch = &mut prior.branches[0];
        branch.state = State {
            mode: 1,
            coordinates: vec![97.0, 0.0],
        };
        branch.order_keys = vec![Some(second.clone()), None];
        branch.order_priority = vec![Some(1), None];
        branch.next_priority = 2;
        model.validate_joint(&law, &prior).unwrap();
        let result = model
            .joint_apply_intervention(&law, &prior, "cancel-second", 2)
            .unwrap();
        assert_eq!(result.known_mode, 2);
        assert_eq!(result.branches[0].state.mode, 3);
        assert_eq!(result.known_commands[0].target, Some(second.clone()));
        assert_eq!(result.branches[0].commands[0].target, Some(second));
        assert_eq!(result.branches[0].state.coordinates, vec![97.0, 0.0]);
        assert_eq!(result.branches[0].order_priority, vec![Some(1), None]);
        assert_eq!(
            result.branches[0].command_effects,
            vec![CommandEffect::NotEffective]
        );
    }

    #[test]
    fn independent_command_effects_preserve_other_order_priority() {
        use super::super::parametric::{CatalogCommand, CatalogCommandAction, CatalogOrderRef};
        use crate::engine::CommandStatus;
        let (_, mut law, prior, _) = fixture();
        let mut branch = prior.branches[0].clone();
        let first = branch.order_keys[0].clone().unwrap();
        let mut second = first.clone();
        let JointOrderIdentity::Canonical(key) = &mut second.key else {
            panic!("canonical fixture")
        };
        key.id += 1;
        let side_slot = law.catalog[0].sides[0];
        law.catalog[0].sides.push(side_slot);
        branch.order_keys.push(Some(second.clone()));
        branch.order_priority = vec![Some(0), Some(1)];
        branch.next_priority = 2;
        branch.commands = vec![
            JointCommandBinding {
                identity: JointCommandIdentity::Canonical(11),
                target: Some(first),
                result: None,
            },
            JointCommandBinding {
                identity: JointCommandIdentity::Canonical(12),
                target: Some(second),
                result: None,
            },
        ];
        branch.command_effects = vec![CommandEffect::NotEffective; 2];
        law.catalog[0].commands = (0..2)
            .map(|index| CatalogCommand {
                action: CatalogCommandAction::Cancel {
                    order: CatalogOrderRef::Active { side: 1, index },
                    side: 1,
                    generation_offset: 0,
                },
                status: CommandStatus::Attempted,
                after_ack: vec![],
            })
            .collect();
        branch.validate_commands(&law).unwrap();
        branch.activate_command(&law, 0).unwrap();
        assert_eq!(
            branch.command_effects,
            vec![CommandEffect::Effective, CommandEffect::NotEffective]
        );
        assert_eq!(branch.order_priority, vec![None, Some(1)]);
        branch.activate_command(&law, 1).unwrap();
        assert_eq!(branch.command_effects, vec![CommandEffect::Effective; 2]);
        assert_eq!(branch.order_priority, vec![None, None]);
        assert!(branch.activate_command(&law, 0).is_err());
    }
    #[test]
    fn effective_amend_changes_generation_price_and_priority_once() {
        use super::super::parametric::{CatalogCommand, CatalogCommandAction, CatalogOrderRef};
        use crate::engine::CommandStatus;
        let (_, mut law, prior, _) = fixture();
        let mut branch = prior.branches[0].clone();
        let original = branch.order_keys[0].clone().unwrap();
        let mut amended = original.clone();
        let JointOrderIdentity::Canonical(key) = &mut amended.key else {
            panic!("canonical fixture")
        };
        key.generation += 1;
        amended.price_atoms = Some(101);
        branch.commands = vec![JointCommandBinding {
            identity: JointCommandIdentity::Canonical(11),
            target: Some(original.clone()),
            result: Some(amended.clone()),
        }];
        branch.command_effects = vec![CommandEffect::NotEffective];
        law.catalog[0].commands = vec![CatalogCommand {
            action: CatalogCommandAction::Amend {
                order: CatalogOrderRef::Active { side: 1, index: 0 },
                side: 1,
                generation_offset: 0,
                new_generation_offset: 1,
                total_lots: 2,
            },
            status: CommandStatus::Attempted,
            after_ack: vec![],
        }];
        law.command_price_fields[0] = vec![Some(scalar(101.0))];
        let priority = branch.next_priority;
        branch.activate_command(&law, 0).unwrap();
        assert_eq!(branch.order_keys[0], Some(amended));
        assert_eq!(branch.commands[0].target, Some(original));
        assert_eq!(branch.order_priority[0], Some(priority));
        assert_eq!(branch.slot_price(&law, 0).unwrap(), 101.0);
        assert_eq!(branch.next_priority, priority + 1);
    }

    #[test]
    fn amend_cancel_preserves_original_identity_pending_fill_and_wealth() {
        use super::super::parametric::{CatalogCommand, CatalogCommandAction, CatalogOrderRef};
        use crate::engine::CommandStatus;
        let (mut model, mut law, mut prior, _) = fixture();
        let original = prior.known_order_keys[0].clone().unwrap();
        let mut amended = original.clone();
        if let JointOrderIdentity::Canonical(key) = &mut amended.key {
            key.generation += 1;
        }
        amended.price_atoms = Some(102);
        let command = JointCommandBinding {
            identity: JointCommandIdentity::Canonical(11),
            target: Some(original.clone()),
            result: Some(amended),
        };
        let descriptor = CatalogCommand {
            action: CatalogCommandAction::Amend {
                order: CatalogOrderRef::Active { side: 1, index: 0 },
                side: 1,
                generation_offset: 0,
                new_generation_offset: 1,
                total_lots: 1,
            },
            status: CommandStatus::Attempted,
            after_ack: vec![],
        };
        for mode in &mut law.catalog {
            mode.inventory_lots = 1;
        }
        law.catalog[0].sides[0].1 = SideState::Order {
            total_lots: 2,
            filled_lots: 1,
            pending: OrderPending::Amend {
                status: CommandStatus::Attempted,
                new_total_lots: 1,
            },
            reduce_only: false,
        };
        law.catalog[0].commands = vec![descriptor.clone()];
        law.catalog[1].sides[0].1 = SideState::Empty;
        let mut absent = descriptor;
        if let CatalogCommandAction::Amend { order, .. } = &mut absent.action {
            *order = CatalogOrderRef::Absent { index: 0 };
        }
        law.catalog[1].commands = vec![absent];
        law.catalog[2].sides[0].1 = SideState::Empty;
        let catalog_price = Affine {
            intercept: 0.0,
            coefficients: vec![1.0],
            nonlinear: vec![],
        };
        let no_price = Affine {
            intercept: 0.0,
            coefficients: vec![0.0],
            nonlinear: vec![],
        };
        law.order_price_fields = vec![
            vec![catalog_price.clone()],
            vec![no_price.clone()],
            vec![no_price],
        ];
        law.command_price_fields[0] = vec![Some(catalog_price.clone())];
        law.command_price_fields[1] = vec![Some(catalog_price)];
        model.modes[0].flows[0].observations[0].reset.scale = vec![0.0];
        law.command_activations = vec![
            CommandActivationBinding {
                mode: 0,
                command: 0,
                rates_per_theta: vec![0.0],
                price_guard: vec![],
            },
            CommandActivationBinding {
                mode: 1,
                command: 0,
                rates_per_theta: vec![0.0],
                price_guard: vec![],
            },
        ];
        model.modes[0].flows[0].observations[0].wealth = vec![vec![scalar(0.0)]];
        model.modes[0].flows[0].observations[0].reset = Reset {
            mode: 1,
            scale: vec![1.0],
            shift: vec![0.0],
            couplings: vec![],
        };
        law.events[0].completion = Some(CommandCompletionBinding {
            kind: CommandCompletionKind::AmendCancelled,
            source_slot: 0,
            source_command: Some(0),
            label: "amend_cancelled".into(),
            arrival_policy: CompletionArrivalPolicy::IndependentAfterExecution,
            rates_per_second: vec![vec![5.0]],
            fill_probability: vec![vec![0.0]],
        });
        law.events[0].public_label = None;
        law.events[0].fill_legs.clear();
        law.events[0].destination_commands = vec![Some(0)];
        law.events[0].effect_guard = vec![(0, CommandEffect::NotEffective)];
        law.events[0].priority_guard.clear();
        prior.known_commands = vec![command.clone()];
        let source = &mut prior.branches[0];
        source.commands = vec![command];
        source.command_effects = vec![CommandEffect::NotEffective];
        source.accrued_wealth = 7.0;
        // An earlier physical execution remains awaiting its own receipt.
        source.pending.push(PendingNotification {
            event: 0,
            phase: 0,
            occurred_at: 0.0,
            public_range: None,
            public_received: true,
            public_lost: false,
            completion: None,
            fills: vec![PendingFillLeg {
                order: original.clone(),
                price_offset_atoms: 0,
                quantity_atoms: 1,
                delivered_atoms: 0,
                lost_atoms: 0,
                deliveries: vec![],
                reconciliations: vec![],
            }],
        });
        let old_pending = serde_json::to_value(&source.pending[0]).unwrap();
        let mut cancelled = model
            .joint_physical_path(&law, source, 0, 0, 0, 0.01, 1.0)
            .unwrap()
            .remove(0);
        assert_eq!(cancelled.order_keys, vec![None]);
        assert_eq!(cancelled.order_priority, vec![None]);
        assert_eq!(cancelled.command_effects, vec![CommandEffect::Effective]);
        assert_eq!(cancelled.accrued_wealth, 7.0);
        assert_eq!(
            serde_json::to_value(&cancelled.pending[0]).unwrap(),
            old_pending
        );
        let completion = cancelled.pending[1].completion.as_ref().unwrap();
        assert_eq!(completion.order, original);
        assert_eq!((completion.total_atoms, completion.filled_atoms), (2, 1));
        law.other_events.push(JointOtherBinding {
            mode: 1,
            flow: "wait".into(),
            label: "receipt".into(),
            destination_slots: vec![None],
            destination_commands: vec![],
            effect_guard: vec![(0, CommandEffect::Effective)],
        });
        assert!(
            !model
                .joint_mark_enabled(&law, &cancelled, "wait", "receipt")
                .unwrap()
        );
        cancelled
            .confirm_completion_command(&law, 0, &original)
            .unwrap();
        assert_eq!(cancelled.state.mode, 2);
        assert!(cancelled.commands.is_empty());
        assert_eq!(cancelled.accrued_wealth, 7.0);
        update_predicted_known_completion(&law, &mut prior, &original, 2, 1).unwrap();
        assert_eq!(prior.known_mode, 2);
        assert_eq!(prior.known_order_keys, vec![None]);
        assert!(prior.known_commands.is_empty());
        // The same frozen price uses physical bid/ask for GTX cancellation.
        law.command_price_fields[0][0] = Some(Affine {
            intercept: 102.0,
            coefficients: vec![0.0; 2],
            nonlinear: vec![],
        });
        let guard = |crosses| {
            vec![JointPriceGuard::CommandCrossesBook {
                command: 0,
                best_bid_axis: 0,
                best_ask_axis: 1,
                crosses,
            }]
        };
        assert!(
            law.price_guards_match(0, &[100.0, 102.0], &guard(true))
                .unwrap()
        );
        assert!(
            !law.price_guards_match(0, &[100.0, 102.0], &guard(false))
                .unwrap()
        );
        assert!(
            law.price_guards_match(0, &[100.0, 103.0], &guard(false))
                .unwrap()
        );
    }

    #[test]
    fn silent_source_does_not_reveal_continuous_cubature() {
        let (mut model, law, prior, propagation) = fixture();
        model.modes[0].flows[0].observations[0].kernel[0][0] = scalar(0.0);
        model.modes[0].flows[0].variance[0] = scalar(1.0);
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                direct_axes: vec![0],
                order_relative_axes: vec![],
                quote_edges: vec![],
                clock_axes: vec![],
                source_axes: vec![JointSourceAxes {
                    label: "public:trade".into(),
                    axes: vec![0],
                }],
            },
        };
        let outcomes = kernel.wait_action_raw(&prior, "wait", 0.01).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].1.known_coordinates, prior.known_coordinates);
        assert_eq!(outcomes[0].1.branches.len(), 2);
        assert!(
            outcomes[0]
                .1
                .branches
                .iter()
                .any(|b| b.state.coordinates[0] < 8.0)
        );
        assert!(
            outcomes[0]
                .1
                .branches
                .iter()
                .any(|b| b.state.coordinates[0] > 8.0)
        );
    }
    #[test]
    fn complete_receipt_conditions_before_applying_the_posterior_cap() {
        let (mut model, mut law, mut prior, propagation) = fixture();
        law.maximum_branches = 1;
        prior.branches[0].state.coordinates[0] = 9.0;
        for (label, rate, reward, scale, shift) in [
            ("receipt=>a", 2.0, 4.0, 1.0, 0.0),
            ("receipt=>b", 3.0, 7.0, 2.0, -8.0),
        ] {
            model.modes[0].flows[0]
                .observations
                .push(MarkedObservation {
                    label: label.into(),
                    kernel: vec![vec![scalar(rate)]],
                    wealth: vec![vec![scalar(reward)]],
                    reset: Reset {
                        mode: 0,
                        scale: vec![scale],
                        shift: vec![shift],
                        couplings: vec![],
                    },
                });
            law.other_events.push(JointOtherBinding {
                mode: 0,
                flow: "wait".into(),
                label: label.into(),
                destination_slots: vec![Some(0)],
                destination_commands: vec![],
                effect_guard: vec![],
            });
        }
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                direct_axes: vec![0],
                order_relative_axes: vec![],
                clock_axes: vec![],
                quote_edges: vec![],
                source_axes: vec![JointSourceAxes {
                    label: "other:receipt".into(),
                    axes: vec![0],
                }],
            },
        };
        let observation = JointObservation::Other {
            identity: ObservationIdentity {
                receive_ns: 0,
                ..identity(1)
            },
            label: "receipt".into(),
        };
        let error = model
            .condition_joint(&law, &prior, "wait", &observation, 0, 0, &propagation)
            .unwrap_err();
        assert!(qvi::compute_deadline(&error));
        let result = kernel
            .condition_received(&prior, "wait", &observation, 0, 0, &[(0, 10.0)])
            .unwrap();
        assert_eq!(result.posterior.branches.len(), 1);
        assert_eq!(result.posterior.branches[0].state.coordinates, [10.0]);
        assert_eq!(result.posterior.branches[0].mass, 1.0);
        assert_eq!(result.expected_wealth, 7.0);
        assert!((result.log_likelihood - 3.0_f64.ln()).abs() < 1e-14);
        assert_eq!(result.posterior.consumed.len(), 1);
        let duplicate = kernel
            .condition_received_with_projection(
                &result.posterior,
                "wait",
                &observation,
                0,
                0,
                &[(0, 9.0)],
                |_| Err("duplicate receipt projection ran".into()),
            )
            .unwrap();
        assert_eq!(duplicate.log_likelihood, 0.0);
        assert_eq!(duplicate.expected_wealth, 7.0);
        assert_eq!(duplicate.posterior.known_coordinates, [10.0]);
    }

    #[test]
    fn receipt_clock_reset_occurs_after_continuous_motion() {
        let (mut model, mut law, prior, propagation) = fixture();
        model.modes[0].flows[0].observations[0].kernel[0][0] = scalar(0.0);
        model.modes[0].flows[0].drift[0] = scalar(1.0);
        model.modes[0].flows[0]
            .observations
            .push(MarkedObservation {
                label: "receipt".into(),
                kernel: vec![vec![scalar(1.0)]],
                wealth: vec![vec![scalar(0.0)]],
                reset: Reset {
                    mode: 0,
                    scale: vec![0.0],
                    shift: vec![0.0],
                    couplings: vec![],
                },
            });
        law.other_events.push(JointOtherBinding {
            mode: 0,
            flow: "wait".into(),
            label: "receipt".into(),
            destination_slots: vec![Some(0)],
            destination_commands: vec![],
            effect_guard: vec![],
        });
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
                clock_axes: vec![0],
                source_axes: vec![
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                ],
            },
        };
        let raw = kernel.wait_action_raw(&prior, "wait", 0.01).unwrap();
        let receipt = raw
            .iter()
            .find(|(label, _)| label.contains("other:receipt"))
            .unwrap();
        assert_eq!(receipt.1.known_coordinates, vec![0.0]);
        assert!(
            receipt
                .1
                .branches
                .iter()
                .all(|b| b.state.coordinates == vec![0.0])
        );
        let actual = kernel
            .condition_received(
                &prior,
                "wait",
                &JointObservation::Other {
                    identity: ObservationIdentity {
                        receive_ns: 10_000_000,
                        ..identity(1)
                    },
                    label: "receipt".into(),
                },
                0,
                0,
                &[],
            )
            .unwrap();
        assert_eq!(actual.posterior.known_coordinates, vec![0.0]);
        assert!(
            actual
                .posterior
                .branches
                .iter()
                .all(|b| b.state.coordinates == vec![0.0])
        );
    }

    #[test]
    fn hybrid_evolution_recomputes_hazard_after_continuous_motion() {
        let (mut model, law, prior, propagation) = fixture();
        for mode in &mut model.modes {
            mode.flows[0].drift[0] = scalar(1.0);
        }
        model.modes[0].flows[0].observations[0].kernel[0][0] = Affine {
            intercept: 0.0,
            coefficients: vec![1.0],
            nonlinear: vec![],
        };
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![0],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let observation = JointObservation::Side {
            identity: ObservationIdentity {
                receive_ns: 20_000_000,
                ..identity(1)
            },
        };
        let result = kernel
            .condition_received(&prior, "wait", &observation, 0, 0, &[])
            .unwrap();
        let no_fill_mass: f64 = result
            .posterior
            .branches
            .iter()
            .filter(|branch| branch.state.mode == 0)
            .map(|branch| branch.mass)
            .sum::<f64>()
            * result.log_likelihood.exp();
        // Endpoint point steps see the continuously advanced x=8.01 and
        // x=8.02. This is the declared continuous-then-point finite split.
        let expected = (1.0 - 0.01 * 8.01) * (1.0 - 0.01 * 8.02);
        assert!((no_fill_mass - expected).abs() < 1e-12);
        assert!((no_fill_mass - (1.0_f64 - 0.01 * 8.0).powi(2)).abs() > 1e-6);
        assert_eq!(result.posterior.known_coordinates, prior.known_coordinates);
        assert!(
            result
                .posterior
                .branches
                .iter()
                .any(|b| b.state.coordinates[0] > 8.0)
        );
        assert!(result.error.is_none());
        // A duplicate source packet must neither advance physical motion nor
        // invoke the authoritative binding callback or select new coordinates.
        let duplicate = kernel
            .condition_received_with_projection(
                &result.posterior,
                "wait",
                &observation,
                0,
                0,
                &[(0, -100.0)],
                |_| Err("duplicate callback must not run".into()),
            )
            .unwrap();
        assert_eq!(duplicate.log_likelihood, 0.0);
        assert_eq!(
            serde_json::to_value(&duplicate.posterior).unwrap(),
            serde_json::to_value(&result.posterior).unwrap()
        );
    }

    #[test]
    fn hybrid_evolution_uses_control_silent_paths_and_keeps_gap_mass() {
        let (mut model, law, prior, propagation) = fixture();
        for mode in &mut model.modes {
            mode.flows[0].drift[0] = scalar(1.0);
            mode.flows[0].variance[0] = scalar(0.25);
            mode.flows[0].wealth_rate[0] = scalar(2.0);
        }
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let received = kernel
            .evolve_hybrid(&prior, "wait", 0.01, 0.01, false)
            .unwrap();
        let mut silent = kernel
            .wait_action_raw(&prior, "wait", 0.01)
            .unwrap()
            .into_iter()
            .find(|(key, _)| {
                serde_json::from_str::<(u64, String, Vec<u64>)>(key).is_ok_and(
                    |(time, label, axes)| {
                        time == 0.01_f64.to_bits() && label == "silent" && axes.is_empty()
                    },
                )
            })
            .unwrap()
            .1;
        let mass = normalize_joint(&mut silent).unwrap();
        assert!((mass.ln() - received.log_likelihood).abs() < 1e-12);
        assert_eq!(
            serde_json::to_value(&silent).unwrap(),
            serde_json::to_value(&received.posterior).unwrap()
        );
        let initial = pending(&model, &law, &prior);
        let gap = kernel
            .evolve_hybrid(&initial, "wait", 0.02, 0.02, true)
            .unwrap();
        assert_eq!(gap.log_likelihood, 0.0);
        assert!((gap.posterior.branches.iter().map(|b| b.mass).sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(gap.posterior.branches.iter().any(|branch| {
            branch
                .pending
                .iter()
                .any(|p| p.public_lost || p.fills.iter().any(|f| f.lost_atoms > 0))
        }));
        assert_eq!(gap.posterior.known_mode, initial.known_mode);
        assert!(gap.posterior.received_fills.is_empty());
        assert!((gap.expected_wealth - 7.04).abs() < 1e-12);
    }

    #[test]
    fn alpha_stencil_reuses_raw_paths_for_mass_changes_and_zero_faces() {
        use qvi::AlphaInformationModel;
        let (mut model, law, mut prior, mut propagation) = fixture();
        for mode in &mut model.modes {
            mode.flows[0].variance[0] = scalar(0.25);
            mode.flows[0].wealth_rate[0] = scalar(1.5);
        }
        let physical = pending(&model, &law, &prior).branches.remove(0);
        prior.branches[0].mass = 0.4;
        let mut physical = physical;
        physical.mass = 0.6;
        prior.branches.push(physical);
        propagation.maximum_step = 0.01;
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 1.0,
            mark_wealth: None,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let (chart, initial) = kernel.alpha_chart(&prior).unwrap();
        assert_eq!(chart.basis_len(), 2);
        let stencils = AlphaInformationModel::actions(&kernel, 0.0, 0.01, &chart).unwrap();
        assert_eq!(
            stencils.len(),
            1,
            "all sources share the same review duration"
        );
        for mass in [initial, vec![0.0, 1.0], vec![1.0, 0.0], vec![0.123, 0.877]] {
            let live = kernel.alpha_posterior(&chart, &mass).unwrap();
            let projected = kernel.alpha_mass(&chart, &live).unwrap();
            for (a, b) in projected.iter().zip(&mass) {
                assert!((a - b).abs() < 1e-14);
            }
            let legal: Vec<_> = stencils
                .iter()
                .filter(|a| {
                    a.source_legal
                        .iter()
                        .zip(&mass)
                        .all(|(legal, m)| *legal || *m == 0.0)
                        && AlphaInformationModel::admissible(&kernel, 0.0, &chart, &a.key, &mass)
                            .unwrap()
                })
                .collect();
            assert_eq!(legal.len(), 1);
            let action = legal[0];
            let duration = kernel.review_duration(&live, 0.01).unwrap();
            let raw: std::collections::BTreeMap<_, _> = kernel
                .wait_action_raw(&live, "wait", duration)
                .unwrap()
                .into_iter()
                .collect();
            let mut extracted_reward = 0.0;
            for outcome in &action.outcomes {
                let mut h = vec![0.0; outcome.chart.basis_len()];
                for entry in &outcome.entries {
                    h[entry.destination] += mass[entry.source] * entry.weight;
                }
                let probability: f64 = h.iter().sum();
                extracted_reward += mass
                    .iter()
                    .zip(&outcome.reward_by_atom)
                    .map(|(m, r)| m * r)
                    .sum::<f64>();
                if probability == 0.0 {
                    assert!(!raw.contains_key(&outcome.observable_key));
                    continue;
                }
                let actual = raw.get(&outcome.observable_key).unwrap();
                let actual_probability: f64 = actual.branches.iter().map(|b| b.mass).sum();
                assert!((probability - actual_probability).abs() < 1e-13);
                let mut normalized = actual.clone();
                normalize_joint(&mut normalized).unwrap();
                let actual_mass = kernel.alpha_mass(&outcome.chart, &normalized).unwrap();
                for (expected, actual) in h.iter().map(|x| x / probability).zip(actual_mass) {
                    assert!((expected - actual).abs() < 1e-13);
                }
            }
            let sparse = kernel.selected_action(0.0, 0.01, &live, "wait").unwrap();
            let sparse_reward: f64 = sparse
                .outcomes
                .iter()
                .map(|o| o.probability * o.reward)
                .sum();
            assert!((extracted_reward - sparse_reward).abs() < 1e-12);
        }
    }

    #[test]
    fn alpha_stencil_includes_terminal_combined_receipts_and_impulses() {
        use qvi::AlphaInformationModel;
        let (mut model, mut law, prior, propagation) = ioc_fixture(1, 0.25);
        let original_modes = model.modes.len();
        for source in 0..original_modes {
            let mut target = model.modes[source].clone();
            target.resource_rank = 0;
            model.modes.push(target);
            law.catalog.push(law.catalog[source].clone());
            model.modes[source].interventions.push(InterventionSpec {
                id: "consume".into(),
                plan: Plan::default(),
                wealth: scalar(-2.0),
                reset: Reset {
                    mode: source + original_modes,
                    scale: vec![1.0],
                    shift: vec![0.0],
                    couplings: vec![],
                },
            });
            law.interventions.push(JointInterventionBinding {
                mode: source,
                action: "consume".into(),
                destination_slots: (0..law.catalog[source].sides.len()).map(Some).collect(),
                new_slots: vec![],
                destination_commands: vec![],
            });
        }
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let (chart, mass) = kernel.alpha_chart(&prior).unwrap();
        let actions = AlphaInformationModel::actions(&kernel, 0.0, 0.1, &chart).unwrap();
        assert_eq!(actions.len(), 2);
        let wait = actions.iter().find(|a| a.id == "wait").unwrap();
        assert_eq!(
            wait.outcomes.len(),
            3,
            "silent, fill-only and one combined receipt mark"
        );
        let total: f64 = wait
            .outcomes
            .iter()
            .flat_map(|o| &o.entries)
            .map(|e| e.weight)
            .sum();
        assert!((total - 1.0).abs() < 1e-14);
        let impulse = actions.iter().find(|a| a.id == "consume").unwrap();
        assert!(
            AlphaInformationModel::admissible(&kernel, 0.0, &chart, &impulse.key, &mass).unwrap()
        );
        assert_eq!(impulse.outcomes.len(), 1);
        assert_eq!(impulse.outcomes[0].duration, 0.0);
        assert_eq!(impulse.outcomes[0].reward_by_atom, vec![-2.0]);
        assert_eq!(impulse.outcomes[0].chart.known_mode(), original_modes);
        assert!(
            AlphaInformationModel::intervention_rank(&kernel, &impulse.outcomes[0].chart).unwrap()
                < AlphaInformationModel::intervention_rank(&kernel, &chart).unwrap()
        );
    }

    #[test]
    fn alpha_mass_preserves_conditional_terminal_risk_groups() {
        use qvi::AlphaInformationModel;
        let (mut model, mut law, mut prior, propagation) = fixture();
        model.hidden_states = 2;
        model.dimension = 2;
        for field in law
            .order_price_fields
            .iter_mut()
            .flatten()
            .chain(law.command_price_fields.iter_mut().flatten().flatten())
        {
            field.coefficients.resize(2, 0.0);
        }
        let field = |value| Affine {
            intercept: value,
            coefficients: vec![0.0, 0.0],
            nonlinear: vec![],
        };
        for mode in &mut model.modes {
            mode.terminal = vec![field(0.0), field(0.0)];
            let flow = &mut mode.flows[0];
            flow.hidden_rates = vec![vec![field(0.0); 2]; 2];
            flow.hidden_wealth = vec![vec![field(0.0); 2]; 2];
            flow.drift = vec![field(0.0); 2];
            flow.variance = vec![field(0.0); 2];
            flow.wealth_rate = vec![field(0.0); 2];
            for mark in &mut flow.observations {
                mark.kernel = vec![vec![field(2.0), field(0.0)], vec![field(0.0), field(2.0)]];
                mark.wealth = vec![vec![field(7.0); 2]; 2];
                mark.reset.scale = vec![1.0, 1.0];
                mark.reset.shift = vec![0.0, -3.0];
            }
        }
        model.risk_budgets.push(RiskBudget {
            axis: 1,
            minimum: 0.0,
            maximum: 1.0,
            terminal_loss: vec![vec![field(0.0), field(1.0)]; model.modes.len()],
        });
        law.delivery
            .hypotheses
            .push(law.delivery.hypotheses[0].clone());
        prior.known_coordinates = vec![0.5, 0.6];
        prior.branches[0].state.coordinates = vec![0.5, 0.6];
        prior.branches[0]
            .set_theta(ThetaMeasure::new(vec![0.5, 0.5]).unwrap())
            .unwrap();
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let endpoint = kernel
            .condition_received(
                &prior,
                "wait",
                &JointObservation::Side {
                    identity: identity(1),
                },
                0,
                0,
                &[],
            )
            .unwrap();
        assert_eq!(endpoint.posterior.branches.len(), 1);
        assert_eq!(
            endpoint.posterior.branches[0].state.coordinates,
            vec![0.5, 0.6]
        );
        assert_eq!(endpoint.log_likelihood, 0.0);
        let (chart, mass) = kernel.alpha_chart(&prior).unwrap();
        assert_eq!(
            kernel.alpha_mass(&chart, &endpoint.posterior).unwrap(),
            mass
        );
        let finite_mass = AlphaInformationModel::finite_mass_enclosure(&kernel, 0.0, &chart, &mass)
            .unwrap()
            .unwrap();
        assert_eq!(
            AlphaInformationModel::finite_terminal_admissible(&kernel, 0.0, &chart, &finite_mass)
                .unwrap(),
            Some(qvi::cell_enclosure::Guard::MustLegal)
        );
        let action = AlphaInformationModel::actions(&kernel, 0.0, 0.1, &chart)
            .unwrap()
            .remove(0);
        assert_eq!(
            AlphaInformationModel::finite_admissible(
                &kernel,
                0.0,
                &chart,
                &action.key,
                &finite_mass
            )
            .unwrap(),
            Some(qvi::cell_enclosure::Guard::MustLegal)
        );
        let face = qvi::cell_enclosure::MassBox {
            probabilities: vec![
                qvi::cell_enclosure::Interval {
                    lower: 0.0,
                    upper: 1.0
                };
                2
            ],
        };
        assert!(
            AlphaInformationModel::finite_admissible(&kernel, 0.0, &chart, &action.key, &face)
                .unwrap()
                .is_none()
        );
        let mut posterior_loss = model.clone();
        posterior_loss.risk_budgets[0].terminal_loss[0][0].coefficients[0] = 1.0;
        let unproved = JointKernel {
            model: &posterior_loss,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: kernel.maximum_review_seconds,
            mark_wealth: kernel.mark_wealth,
            observation: kernel.observation.clone(),
        };
        assert!(
            AlphaInformationModel::finite_terminal_admissible(&unproved, 0.0, &chart, &finite_mass)
                .unwrap()
                .is_none()
        );

        assert!(AlphaInformationModel::terminal_admissible(&kernel, 0.0, &chart, &mass).unwrap());
        assert!(
            !AlphaInformationModel::terminal_admissible(&kernel, 0.0, &chart, &[0.0, 1.0]).unwrap()
        );
        let mut split = prior.clone();
        split.branches = vec![
            model.joint_point(&prior.branches[0], 0, 0.5).unwrap(),
            model.joint_point(&prior.branches[0], 1, 0.5).unwrap(),
        ];
        assert!(
            kernel
                .alpha_mass(&chart, &split)
                .unwrap_err()
                .contains("merges distinct conditional")
        );
        let (split_chart, split_mass) = kernel.alpha_chart(&split).unwrap();
        let split_box =
            AlphaInformationModel::finite_mass_enclosure(&kernel, 0.0, &split_chart, &split_mass)
                .unwrap()
                .unwrap();
        assert_eq!(
            AlphaInformationModel::finite_terminal_admissible(
                &kernel,
                0.0,
                &split_chart,
                &split_box
            )
            .unwrap(),
            Some(qvi::cell_enclosure::Guard::Illegal)
        );
        assert!(
            !AlphaInformationModel::terminal_admissible(&kernel, 0.0, &split_chart, &split_mass)
                .unwrap()
        );
    }

    #[test]
    fn complete_theta_terminal_guard_preserves_seven_state_boundary() {
        use qvi::AlphaInformationModel;
        let (mut model, mut law, mut prior, propagation) = fixture();
        let n = 7;
        let field = |value| Affine {
            intercept: value,
            coefficients: vec![0.0; n],
            nonlinear: vec![],
        };
        model.hidden_states = n;
        model.dimension = n;
        for field in law
            .order_price_fields
            .iter_mut()
            .flatten()
            .chain(law.command_price_fields.iter_mut().flatten().flatten())
        {
            field.coefficients.resize(n, 0.0);
        }
        for mode in &mut model.modes {
            mode.terminal = vec![field(0.0); n];
            let flow = &mut mode.flows[0];
            flow.hidden_rates = vec![vec![field(0.0); n]; n];
            flow.hidden_wealth = vec![vec![field(0.0); n]; n];
            flow.drift = vec![field(0.0); n];
            flow.variance = vec![field(0.0); n];
            flow.wealth_rate = vec![field(0.0); n];
            for mark in &mut flow.observations {
                mark.kernel = vec![vec![field(0.0); n]; n];
                for i in 0..n {
                    mark.kernel[i][i] = field(2.0);
                }
                mark.wealth = vec![vec![field(7.0); n]; n];
                mark.reset.scale = vec![1.0; n];
                mark.reset.shift = vec![0.0; n];
            }
        }
        model.risk_budgets.push(RiskBudget {
            axis: n - 1,
            minimum: 0.0,
            maximum: 1.0,
            terminal_loss: vec![vec![field(0.1); n]; model.modes.len()],
        });
        law.delivery.hypotheses = vec![law.delivery.hypotheses[0].clone(); n];
        prior.known_coordinates = vec![1.0 / n as f64; n];
        prior.known_coordinates[n - 1] = 0.1;
        prior.branches[0].state.coordinates = prior.known_coordinates.clone();
        prior.branches[0]
            .set_theta(ThetaMeasure::new(vec![1.0; n]).unwrap())
            .unwrap();
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let (chart, _) = kernel.alpha_chart(&prior).unwrap();
        let mass = vec![1.0; n];
        let posterior = kernel.alpha_posterior(&chart, &mass).unwrap();
        assert_eq!(posterior.branches[0].theta.masses, mass);
        let mut previous_wire = serde_json::to_value(&posterior).unwrap();
        previous_wire["branches"][0]
            .as_object_mut()
            .unwrap()
            .remove("theta");
        assert!(serde_json::from_value::<JointPosterior>(previous_wire).is_err());
        assert_eq!(
            model
                .expectation(
                    &posterior.branches[0].state,
                    &model.risk_budgets[0].terminal_loss[0]
                )
                .unwrap(),
            0.1_f64.next_up()
        );
        assert!(AlphaInformationModel::terminal_admissible(&kernel, 0.0, &chart, &mass).unwrap());
        let mass_box = AlphaInformationModel::finite_mass_enclosure(&kernel, 0.0, &chart, &mass)
            .unwrap()
            .unwrap();
        assert_eq!(
            AlphaInformationModel::finite_terminal_admissible(&kernel, 0.0, &chart, &mass_box)
                .unwrap(),
            Some(qvi::cell_enclosure::Guard::MustLegal)
        );
        // Exact conditional risk equality agrees for both pure and mixed measures.
        let mut pure = vec![0.0; n];
        pure[0] = 1.0;
        let pure_box = AlphaInformationModel::finite_mass_enclosure(&kernel, 0.0, &chart, &pure)
            .unwrap()
            .unwrap();
        assert!(AlphaInformationModel::terminal_admissible(&kernel, 0.0, &chart, &pure).unwrap());
        assert_eq!(
            AlphaInformationModel::finite_terminal_admissible(&kernel, 0.0, &chart, &pure_box)
                .unwrap(),
            Some(qvi::cell_enclosure::Guard::MustLegal)
        );
        let mut zero_model = model.clone();
        zero_model.risk_budgets[0].terminal_loss = vec![vec![field(0.0); n]; model.modes.len()];
        let zero_kernel = JointKernel {
            model: &zero_model,
            ..kernel
        };
        assert_eq!(
            AlphaInformationModel::finite_terminal_admissible(&zero_kernel, 0.0, &chart, &mass_box)
                .unwrap(),
            Some(qvi::cell_enclosure::Guard::MustLegal)
        );
    }

    #[test]
    fn alpha_guards_distinguish_missing_operator_support_from_risk_rejection() {
        use qvi::AlphaInformationModel;
        let (model, law, mut prior, propagation) = fixture();
        prior.known_coordinates[0] = 0.0;
        prior.branches[0].state.coordinates[0] = 0.0;
        let base = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let (chart, mass) = base.alpha_chart(&prior).unwrap();
        let action = AlphaInformationModel::actions(&base, 0.0, 0.1, &chart)
            .unwrap()
            .remove(0);
        let mark = JointMarkWealth {
            mark_axis: 0,
            tick_lot_value: 1.0,
        };
        let marked = JointKernel {
            mark_wealth: Some(&mark),
            ..base
        };
        let finite_mass = AlphaInformationModel::finite_mass_enclosure(&marked, 0.0, &chart, &mass)
            .unwrap()
            .unwrap();
        assert_eq!(
            AlphaInformationModel::finite_admissible(
                &marked,
                0.0,
                &chart,
                &action.key,
                &finite_mass
            )
            .unwrap_err(),
            qvi::OUTSIDE_SUPPORT
        );
        assert_eq!(
            AlphaInformationModel::finite_terminal_admissible(&marked, 0.0, &chart, &finite_mass)
                .unwrap_err(),
            qvi::OUTSIDE_SUPPORT
        );
        assert_eq!(
            AlphaInformationModel::admissible(&marked, 0.0, &chart, &action.key, &mass)
                .unwrap_err(),
            qvi::OUTSIDE_SUPPORT
        );
        assert_eq!(
            AlphaInformationModel::terminal_admissible(&marked, 0.0, &chart, &mass).unwrap_err(),
            qvi::OUTSIDE_SUPPORT
        );

        let mut budget_model = model.clone();
        budget_model.risk_budgets.push(RiskBudget {
            axis: 0,
            minimum: 1.0,
            maximum: 10.0,
            terminal_loss: vec![vec![scalar(0.0)]; model.modes.len()],
        });
        let risk = JointKernel {
            model: &budget_model,
            mark_wealth: None,
            ..marked
        };
        assert!(
            !AlphaInformationModel::admissible(&risk, 0.0, &chart, &action.key, &mass).unwrap()
        );
        assert!(!AlphaInformationModel::terminal_admissible(&risk, 0.0, &chart, &mass).unwrap());

        let mut unsupported = model.clone();
        unsupported.modes[0].interventions.push(InterventionSpec {
            id: "missing-transport".into(),
            plan: Plan::default(),
            wealth: scalar(0.0),
            reset: Reset {
                mode: 1,
                scale: vec![1.0],
                shift: vec![0.0],
                couplings: vec![],
            },
        });
        let missing = JointKernel {
            model: &unsupported,
            ..risk
        };
        let key = serde_json::json!({ "id": "missing-transport", "duration_bits": 0, "remaining_bits": 0, "sequence": 1 }).to_string();
        assert_eq!(
            AlphaInformationModel::finite_admissible(&missing, 0.0, &chart, &key, &finite_mass)
                .unwrap_err(),
            "unbound joint intervention"
        );
        assert_eq!(
            AlphaInformationModel::admissible(&missing, 0.0, &chart, &key, &mass).unwrap_err(),
            "known impulse has no slot transport"
        );
    }

    #[test]
    fn alpha_stencil_rejects_unproved_posterior_dependence() {
        let (mut model, law, prior, propagation) = fixture();
        model.hidden_states = 2;
        model.modes[0].flows[0].observations[0].kernel[0][0].coefficients[0] = 1.0;
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        assert!(
            kernel
                .alpha_chart(&prior)
                .unwrap_err()
                .contains("posterior-dependent marked")
        );
    }

    fn identity(sequence: u64) -> ObservationIdentity {
        ObservationIdentity {
            source: "fixed-input".into(),
            epoch: 1,
            sequence,
            receive_ns: 0,
            evidence_sha256: "c".repeat(64),
        }
    }
    fn pending(model: &Model, law: &JointLaw, prior: &JointPosterior) -> JointPosterior {
        let mut result = prior.clone();
        result.branches = model
            .joint_physical_path(law, &prior.branches[0], 0, 0, 0, 0.0, 1.0)
            .unwrap();
        result
    }
    fn public(sequence: u64) -> JointObservation {
        JointObservation::Public {
            identity: identity(sequence),
            label: "trade".into(),
            first_trade_id: Some(11),
            last_trade_id: Some(12),
        }
    }
    fn private(sequence: u64, trade_id: u64) -> JointObservation {
        JointObservation::Private {
            identity: identity(sequence),
            completions: vec![],
            legs: vec![DeliveredFillLeg {
                order: super::super::market::OrderKey {
                    id: 17,
                    generation: 2,
                },
                trade_id,
                quantity_atoms: 1,
                price_atoms: 100,
                fee_atoms: Some(0),
                fee_residual: 0,
            }],
        }
    }
    #[test]
    fn physical_path_risk_survives_notification_and_tracks_hidden_inventory() {
        use crate::risk::{
            PathInterval, PathRiskContract, PathRiskInitial, PathRiskState, QuoteSides, RiskMandate,
        };
        let (model, mut law, mut prior, propagation) = fixture();
        let contract = PathRiskContract {
            mandate: RiskMandate {
                capital_product_atoms: 10_000,
                protected_product_atoms: 8_000,
                maximum_loss_product_atoms: 2_000,
                max_absolute_quantity_atoms: 10,
                experiment_loss_product_atoms: 0,
                provenance: "fixed physical resource invariant; no trading authorization".into(),
                expires_ns: Some(100_000_000_000),
                quote_sides: Some(QuoteSides {
                    bid: true,
                    ask: true,
                }),
                max_gross_quantity_atoms: Some(10),
                max_holding_ns: Some(1_000_000_000),
                max_exposure_atom_ns: Some(5_000_000_000),
                exit_policy: Some("fixed invariant".into()),
            },
            time_origin_ns: 0,
            initial_cash_product_atoms: 10_000,
            money_decimals: 2,
            isolated_margin: None,
        };
        prior.branches[0].path_risk = Some(
            PathRiskState::new(
                &contract,
                PathRiskInitial {
                    at_seconds: 0.0,
                    quantity_atoms: 0,
                    wealth: PathInterval::point(100.0),
                    holding_age_seconds: Some(PathInterval::point(0.0)),
                    exposure_atom_seconds: Some(PathInterval::point(0.0)),
                    margin_buffer: Some(PathInterval::point(20.0)),
                },
            )
            .unwrap(),
        );
        law.path_risk = Some(contract);
        model.validate_joint(&law, &prior).unwrap();
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            mark_wealth: None,
            observation: JointObservationMap {
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
                clock_axes: vec![],
                source_axes: vec![JointSourceAxes {
                    label: "public:trade".into(),
                    axes: vec![],
                }],
            },
        };
        let direct = kernel
            .condition_continuous(&prior, "wait", 0.01, &[])
            .unwrap();
        assert_eq!(direct.posterior.time, 0.01);
        assert_eq!(
            direct.posterior.branches[0]
                .path_risk
                .as_ref()
                .unwrap()
                .at_seconds,
            0.01
        );
        assert!(
            direct.posterior.branches[0]
                .path_risk
                .as_ref()
                .unwrap()
                .continuous_path_unknown
        );
        let proved = kernel
            .evolve_hybrid(&prior, "wait", 0.01, 0.01, false)
            .unwrap();
        let unchanged = proved
            .posterior
            .branches
            .iter()
            .find(|b| b.state.mode == 0)
            .unwrap()
            .path_risk
            .as_ref()
            .unwrap();
        assert!(
            unchanged.continuous_path_unknown,
            "an initial margin observation supplies no stationary account margin law"
        );
        assert_eq!(unchanged.margin_buffer, None);
        let physically_filled = pending(&model, &law, &prior);
        let risk = physically_filled.branches[0].path_risk.as_ref().unwrap();
        assert_eq!(risk.quantity_atoms, 2);
        assert!(risk.wealth.lower <= 107.0 && risk.wealth.upper >= 107.0);
        let received = model
            .condition_joint(
                &law,
                &physically_filled,
                "wait",
                &private(1, 1),
                0,
                1,
                &propagation,
            )
            .unwrap();
        assert!(
            received
                .posterior
                .branches
                .iter()
                .all(|b| b.path_risk.as_ref() == Some(risk))
        );
        let evolved = model
            .joint_unobserved(&law, &physically_filled, "wait", 0.01, &propagation)
            .unwrap();
        for branch in &evolved.posterior.branches {
            let risk = branch.path_risk.as_ref().unwrap();
            assert_eq!(risk.at_seconds, 0.01);
            assert_eq!(
                risk.quantity_atoms,
                law.catalog[branch.state.mode].inventory_lots
            );
            assert!(risk.continuous_path_unknown);
            assert!(risk.wealth.lower <= 100.0 + branch.accrued_wealth);
            assert!(risk.wealth.upper >= 100.0 + branch.accrued_wealth);
        }
        let mut old_wire = serde_json::to_value(&prior).unwrap();
        old_wire["branches"][0]
            .as_object_mut()
            .unwrap()
            .remove("path_risk");
        assert!(serde_json::from_value::<JointPosterior>(old_wire).is_err());
        let mut missing = prior.clone();
        missing.branches[0].path_risk = None;
        assert!(model.validate_joint(&law, &missing).is_err());
    }
    fn ioc_fixture(filled: i64, combined: f64) -> (Model, JointLaw, JointPosterior, Propagation) {
        let (mut model, mut law, mut prior, propagation) = fixture();
        let pending = OrderPending::Reduce(crate::engine::CommandStatus::Attempted);
        law.catalog[0].inventory_lots = -2;
        law.catalog[0].sides[0].1 = SideState::Order {
            total_lots: 2,
            filled_lots: 0,
            pending,
            reduce_only: true,
        };
        law.catalog[1].inventory_lots = -1;
        law.catalog[1].sides[0].1 = SideState::Order {
            total_lots: 2,
            filled_lots: 1,
            pending,
            reduce_only: true,
        };
        law.catalog[2].inventory_lots = -2 + filled;
        let mut orphan = law.catalog[2].clone();
        orphan.name = "ioc-orphan".into();
        orphan.signature = "ioc-orphan".into();
        orphan.inventory_lots = 0;
        orphan.sides[0].1 = SideState::Orphan(
            super::super::parametric::CommandKind::Reduce,
            crate::engine::CommandStatus::Attempted,
        );
        law.catalog.push(orphan);
        law.order_price_fields
            .push(law.order_price_fields[2].clone());
        law.command_price_fields
            .push(law.command_price_fields[2].clone());
        model.modes.push(model.modes[2].clone());
        law.events[0].public_label = None;
        law.events[0].completion = Some(CommandCompletionBinding {
            kind: CommandCompletionKind::Reduce,
            source_slot: 0,
            source_command: None,
            label: if filled == 2 { "FILLED" } else { "EXPIRED" }.into(),
            arrival_policy: CompletionArrivalPolicy::AfterFillArrivals,
            rates_per_second: vec![vec![5.0]],
            fill_probability: vec![vec![combined]],
        });
        law.events[0].fill_legs = if filled == 0 {
            vec![]
        } else {
            vec![NotificationLeg {
                command: None,
                slot: 0,
                quantity_atoms: filled,
                price_offset_atoms: -2,
            }]
        };
        model.modes[0].flows[0].observations[0].wealth[0][0] =
            scalar(if filled == 0 { 0.0 } else { 7.0 });
        prior.branches = model
            .joint_physical_path(&law, &prior.branches[0], 0, 0, 0, 0.0, 1.0)
            .unwrap();
        law.validate(&model).unwrap();
        model.validate_joint(&law, &prior).unwrap();
        (model, law, prior, propagation)
    }
    fn ioc_private(sequence: u64, terminal: bool, filled: bool) -> JointObservation {
        let mut observation = private(sequence, 11);
        if let JointObservation::Private {
            legs, completions, ..
        } = &mut observation
        {
            if filled {
                legs[0].price_atoms = 98;
            } else {
                legs.clear();
            }
            if terminal {
                completions.push(DeliveredCommandCompletion {
                    order: super::super::market::OrderKey {
                        id: 17,
                        generation: 2,
                    },
                    label: "EXPIRED".into(),
                    total_atoms: 2,
                    filled_atoms: 1,
                });
            }
        }
        observation
    }
    #[test]
    fn fixed_origin_preserves_epoch_nanoseconds_and_rejects_outside_span() {
        let origin = 1_800_000_000_000_000_000_u64;
        let (model, law, prior, propagation) = fixture();
        let mut previous = 0.0;
        for offset in [1_u64, 100, 129, 1000] {
            let projected = model_time(origin, origin + offset).unwrap();
            assert_eq!(projected, offset as f64 / 1e9);
            assert!(projected > previous);
            let observed = model
                .condition_joint(
                    &law,
                    &prior,
                    "wait",
                    &JointObservation::NoMessage {
                        receive_ns: origin + offset,
                        coverage_complete: true,
                    },
                    origin,
                    prior.known_mode,
                    &propagation,
                )
                .unwrap();
            assert_eq!(observed.posterior.time, projected);
            previous = projected;
        }
        for offset in (MAX_MODEL_OFFSET_NS - 4)..MAX_MODEL_OFFSET_NS {
            assert!(
                model_time(origin, origin + offset).unwrap()
                    < model_time(origin, origin + offset + 1).unwrap()
            );
        }
        for offset in [
            0_u64,
            1,
            100,
            129,
            1000,
            MAX_MODEL_OFFSET_NS - 1,
            MAX_MODEL_OFFSET_NS,
        ] {
            assert_eq!(
                model_instant_ns(origin, model_time(origin, origin + offset).unwrap()).unwrap(),
                origin + offset
            );
        }
        assert!(model_instant_ns(origin, 0.5e-9).is_err());
        assert!(model_instant_ns(origin, f64::NAN).is_err());
        assert!(model_time(origin, origin - 1).is_err());
        assert!(model_time(origin, origin + MAX_MODEL_OFFSET_NS + 1).is_err());
        // Direct epoch conversion demonstrably collapses these real receipts.
        assert_eq!(origin as f64 / 1e9, (origin + 1) as f64 / 1e9);
    }
    #[test]
    fn online_elapsed_uses_integer_difference_near_precision_limit() {
        let origin = 1_800_000_000_000_000_000_u64;
        let (mut model, law, mut prior, propagation) = fixture();
        model.modes[0].flows[0].observations[0].kernel[0][0] = scalar(0.0);
        model.modes[0].flows[0].wealth_rate[0] = scalar(1.0);
        let at_ns = origin + MAX_MODEL_OFFSET_NS;
        for duration_ns in [1_u64, 100, 129, 1000] {
            prior.time = model_time(origin, at_ns - duration_ns).unwrap();
            let observed = model
                .condition_joint(
                    &law,
                    &prior,
                    "wait",
                    &JointObservation::NoMessage {
                        receive_ns: at_ns,
                        coverage_complete: true,
                    },
                    origin,
                    prior.known_mode,
                    &propagation,
                )
                .unwrap();
            assert_eq!(observed.posterior.time, model_time(origin, at_ns).unwrap());
            assert_eq!(observed.expected_wealth, duration_ns as f64 / 1e9);
            let unobserved = model
                .joint_unobserved_duration(
                    &law,
                    &prior,
                    "wait",
                    model_time(origin, at_ns).unwrap(),
                    duration_ns as f64 / 1e9,
                    &propagation,
                )
                .unwrap();
            assert_eq!(unobserved.expected_wealth, duration_ns as f64 / 1e9);
        }
    }
    #[test]
    fn ioc_final_fill_completion_is_one_arrival_and_prices_are_exact() {
        let (model, law, initial, propagation) = ioc_fixture(1, 0.25);
        let mut wrong = ioc_private(1, true, true);
        if let JointObservation::Private { legs, .. } = &mut wrong {
            legs[0].price_atoms = 100;
        }
        assert!(
            model
                .condition_joint(&law, &initial, "wait", &wrong, 0, 2, &propagation)
                .is_err()
        );
        let combined = model
            .condition_joint(
                &law,
                &initial,
                "wait",
                &ioc_private(1, true, true),
                0,
                2,
                &propagation,
            )
            .unwrap();
        // Rate 4 times mark probability .25, never multiplied by terminal rate 5.
        assert!(combined.log_likelihood.abs() < 1e-12);
        assert!(combined.posterior.branches[0].pending.is_empty());
        assert_eq!(combined.expected_wealth, 7.0);
        let plain = model
            .condition_joint(
                &law,
                &initial,
                "wait",
                &ioc_private(1, false, true),
                0,
                1,
                &propagation,
            )
            .unwrap();
        assert!((plain.log_likelihood - 3.0f64.ln()).abs() < 1e-12);
        assert!(plain.posterior.branches[0].pending[0].completion.is_some());
        let terminal = model
            .condition_joint(
                &law,
                &plain.posterior,
                "wait",
                &ioc_private(2, true, false),
                0,
                2,
                &propagation,
            )
            .unwrap();
        assert!((terminal.log_likelihood - 5.0f64.ln()).abs() < 1e-12);
        assert_eq!(terminal.expected_wealth, 7.0);
    }
    #[test]
    fn ioc_terminal_retry_is_idempotent_and_late_fee_is_only_evidence() {
        let (model, law, initial, propagation) = ioc_fixture(1, 0.25);
        let mut first = ioc_private(1, true, true);
        if let JointObservation::Private { legs, .. } = &mut first {
            legs[0].fee_atoms = None;
        }
        let done = model
            .condition_joint(&law, &initial, "wait", &first, 0, 2, &propagation)
            .unwrap();
        assert_eq!(done.posterior.completed_commands.len(), 1);
        let mut retry = ioc_private(2, true, true);
        if let JointObservation::Private { identity, legs, .. } = &mut retry {
            identity.receive_ns = 1_000_000;
            legs[0].fee_atoms = Some(9);
            legs[0].fee_residual = 3;
        }
        let repeated = model
            .condition_joint(&law, &done.posterior, "wait", &retry, 0, 2, &propagation)
            .unwrap();
        assert_eq!(repeated.log_likelihood, 0.0);
        assert_eq!(repeated.expected_wealth, done.expected_wealth);
        assert_eq!(repeated.posterior.time, done.posterior.time);
        assert_eq!(repeated.posterior.completed_commands.len(), 1);
        assert_eq!(repeated.posterior.confirmed_fills[0].fee_atoms, Some(9));
        assert_eq!(repeated.posterior.received_fills[0].fee_residual, 3);
        let terminal_only = model
            .condition_joint(
                &law,
                &repeated.posterior,
                "wait",
                &ioc_private(3, true, false),
                0,
                2,
                &propagation,
            )
            .unwrap();
        assert_eq!(terminal_only.log_likelihood, 0.0);
        assert_eq!(terminal_only.expected_wealth, 7.0);
        let mut conflicting = ioc_private(4, true, false);
        if let JointObservation::Private { completions, .. } = &mut conflicting {
            completions[0].label = "FILLED".into();
            completions[0].filled_atoms = 2;
        }
        assert!(
            model
                .condition_joint(
                    &law,
                    &terminal_only.posterior,
                    "wait",
                    &conflicting,
                    0,
                    2,
                    &propagation
                )
                .unwrap_err()
                .contains("conflicting duplicate command")
        );
        let mut conflicting_fee = retry;
        if let JointObservation::Private { identity, legs, .. } = &mut conflicting_fee {
            identity.sequence = 4;
            legs[0].fee_atoms = Some(10);
        }
        assert!(
            model
                .condition_joint(
                    &law,
                    &terminal_only.posterior,
                    "wait",
                    &conflicting_fee,
                    0,
                    2,
                    &propagation
                )
                .unwrap_err()
                .contains("conflicting duplicate private fill")
        );
        let mut other_generation = ioc_private(4, true, false);
        if let JointObservation::Private { completions, .. } = &mut other_generation {
            completions[0].order.generation += 1;
        }
        assert!(
            model
                .condition_joint(
                    &law,
                    &terminal_only.posterior,
                    "wait",
                    &other_generation,
                    0,
                    2,
                    &propagation
                )
                .is_err()
        );
    }
    #[test]
    fn ioc_prediction_and_source_gap_conserve_the_same_arrival_mass() {
        let (model, law, initial, propagation) = ioc_fixture(1, 0.25);
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            mark_wealth: None,
            maximum_review_seconds: 0.01,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let emitted = kernel.predicted_emissions(&initial, "wait").unwrap();
        assert_eq!(emitted.len(), 2);
        assert!(
            (emitted
                .iter()
                .flat_map(|(_, b)| b)
                .map(|b| b.mass)
                .sum::<f64>()
                - 4.0)
                .abs()
                < 1e-12
        );
        let action = kernel.wait_action(&initial, "wait", 0.01).unwrap();
        assert!((action.outcomes.iter().map(|o| o.probability).sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(
            action
                .outcomes
                .iter()
                .any(|o| o.state.known_mode == 2 && o.state.known_order_keys[0].is_none())
        );
        let lost = model
            .joint_unobserved(&law, &initial, "wait", 0.01, &propagation)
            .unwrap();
        assert!((lost.posterior.branches.iter().map(|b| b.mass).sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(
            lost.posterior
                .branches
                .iter()
                .any(|b| b.pending[0].completion.as_ref().is_some_and(|c| c.lost))
        );
        assert!(
            lost.posterior
                .branches
                .iter()
                .all(|b| b.pending[0].fills[0].delivered_atoms == 0 && b.accrued_wealth == 7.0)
        );
    }
    #[test]
    fn ioc_zero_execution_completion_keeps_identity_and_never_invents_wealth() {
        let (model, law, initial, propagation) = ioc_fixture(0, 0.0);
        let mut receipt = ioc_private(1, true, false);
        if let JointObservation::Private { completions, .. } = &mut receipt {
            completions[0].filled_atoms = 0;
        }
        let mut wrong = receipt.clone();
        if let JointObservation::Private { completions, .. } = &mut wrong {
            completions[0].order.generation += 1;
        }
        assert!(
            model
                .condition_joint(&law, &initial, "wait", &wrong, 0, 2, &propagation)
                .is_err()
        );
        let done = model
            .condition_joint(&law, &initial, "wait", &receipt, 0, 2, &propagation)
            .unwrap();
        assert_eq!(done.expected_wealth, 0.0);
        assert!(done.posterior.branches[0].pending.is_empty());
        assert_eq!(
            law.catalog[done.posterior.branches[0].state.mode].inventory_lots,
            -2
        );
    }
    #[test]
    fn ioc_full_fill_keeps_orphan_identity_until_terminal_notification() {
        let (model, law, initial, propagation) = ioc_fixture(2, 0.0);
        let first = model
            .condition_joint(
                &law,
                &initial,
                "wait",
                &ioc_private(1, false, true),
                0,
                1,
                &propagation,
            )
            .unwrap();
        let mut second = ioc_private(2, false, true);
        if let JointObservation::Private { legs, .. } = &mut second {
            legs[0].trade_id = 12;
        }
        let mut full = model
            .condition_joint(&law, &first.posterior, "wait", &second, 0, 3, &propagation)
            .unwrap()
            .posterior;
        assert_eq!(full.known_mode, 3);
        assert_eq!(full.known_order_keys, initial.known_order_keys);
        let mut receipt = ioc_private(3, true, false);
        if let JointObservation::Private { completions, .. } = &mut receipt {
            completions[0].label = "FILLED".into();
            completions[0].filled_atoms = 2;
        }
        let done = model
            .condition_joint(&law, &full, "wait", &receipt, 0, 2, &propagation)
            .unwrap();
        assert!(done.posterior.branches[0].pending.is_empty());
        assert_eq!(done.expected_wealth, 7.0);
        update_predicted_known_completion(
            &law,
            &mut full,
            initial.known_order_keys[0].as_ref().unwrap(),
            2,
            2,
        )
        .unwrap();
        assert_eq!(full.known_mode, 2);
        assert!(full.known_order_keys[0].is_none());
    }
    fn early_terminal_fixture() -> (Model, JointLaw, JointPosterior, Propagation) {
        let (mut model, mut law, prior, propagation) = ioc_fixture(2, 0.25);
        law.delivery.private_echo_policy = PrivateEchoPolicy::AncillarySameOrder;
        law.events[0].completion.as_mut().unwrap().arrival_policy =
            CompletionArrivalPolicy::IndependentAfterExecution;
        for inventory in [-2, -1] {
            let mut catalog = law.catalog[2].clone();
            catalog.inventory_lots = inventory;
            catalog.name = format!("awaiting-fills-{inventory}");
            catalog.signature = catalog.name.clone();
            law.catalog.push(catalog);
            law.order_price_fields
                .push(law.order_price_fields[2].clone());
            law.command_price_fields
                .push(law.command_price_fields[2].clone());
            model.modes.push(model.modes[2].clone());
        }
        law.validate(&model).unwrap();
        (model, law, prior, propagation)
    }
    fn full_ioc_receipt(sequence: u64, fill: bool) -> JointObservation {
        let mut receipt = ioc_private(sequence, true, fill);
        if let JointObservation::Private { completions, .. } = &mut receipt {
            completions[0].label = "FILLED".into();
            completions[0].filled_atoms = 2;
        }
        receipt
    }
    #[test]
    fn early_terminal_retains_exact_fill_claim_and_mixed_echoes_do_not_repay_wealth() {
        let (model, law, initial, propagation) = early_terminal_fixture();
        let terminal = model
            .condition_joint(
                &law,
                &initial,
                "wait",
                &full_ioc_receipt(1, false),
                0,
                4,
                &propagation,
            )
            .unwrap();
        assert_eq!(terminal.log_likelihood, 5.0_f64.ln());
        assert_eq!(terminal.expected_wealth, 7.0);
        assert!(
            terminal
                .posterior
                .known_order_keys
                .iter()
                .all(Option::is_none)
        );
        let claim = &terminal.posterior.terminal_claims[0];
        assert_eq!(
            (claim.total_atoms, claim.filled_atoms, claim.accounted_atoms),
            (2, 2, 0)
        );
        assert_eq!(claim.order.price_atoms, Some(100));
        assert_eq!(
            law.catalog[terminal.posterior.known_mode].inventory_lots,
            -2
        );
        assert_eq!(
            law.catalog[terminal.posterior.branches[0].state.mode].inventory_lots,
            0
        );
        let mut unsupported = law.clone();
        unsupported.delivery.private_echo_policy = PrivateEchoPolicy::Reject;
        assert!(
            model
                .condition_joint(
                    &unsupported,
                    &terminal.posterior,
                    "wait",
                    &full_ioc_receipt(2, true),
                    0,
                    5,
                    &propagation
                )
                .unwrap_err()
                .contains("ancillary echo contract")
        );
        let first = model
            .condition_joint(
                &law,
                &terminal.posterior,
                "wait",
                &full_ioc_receipt(2, true),
                0,
                5,
                &propagation,
            )
            .unwrap();
        assert_eq!(first.log_likelihood, 4.0_f64.ln());
        assert_eq!(first.expected_wealth, 7.0);
        assert_eq!(first.posterior.terminal_claims[0].accounted_atoms, 1);
        assert_eq!(first.posterior.completed_commands.len(), 1);
        let mut second = full_ioc_receipt(3, true);
        if let JointObservation::Private { legs, .. } = &mut second {
            legs[0].trade_id = 12;
        }
        let done = model
            .condition_joint(&law, &first.posterior, "wait", &second, 0, 2, &propagation)
            .unwrap();
        assert_eq!(done.log_likelihood, 4.0_f64.ln());
        assert_eq!(done.expected_wealth, 7.0);
        assert!(done.posterior.terminal_claims.is_empty());
        assert!(done.posterior.branches[0].pending.is_empty());
        assert_eq!(done.posterior.confirmed_fills.len(), 2);
        let mut conflict = full_ioc_receipt(4, false);
        if let JointObservation::Private { completions, .. } = &mut conflict {
            completions[0].filled_atoms = 1;
        }
        assert!(
            model
                .condition_joint(&law, &done.posterior, "wait", &conflict, 0, 2, &propagation)
                .unwrap_err()
                .contains("conflicting duplicate command")
        );
    }
    #[test]
    fn echoed_old_fill_with_new_terminal_uses_only_terminal_arrival() {
        let (model, law, initial, propagation) = early_terminal_fixture();
        let first = model
            .condition_joint(
                &law,
                &initial,
                "wait",
                &ioc_private(1, false, true),
                0,
                1,
                &propagation,
            )
            .unwrap();
        assert_eq!(first.log_likelihood, 3.0_f64.ln());
        let terminal = model
            .condition_joint(
                &law,
                &first.posterior,
                "wait",
                &full_ioc_receipt(2, true),
                0,
                5,
                &propagation,
            )
            .unwrap();
        assert_eq!(terminal.log_likelihood, 5.0_f64.ln());
        assert_eq!(terminal.posterior.terminal_claims[0].accounted_atoms, 1);
        assert_eq!(terminal.expected_wealth, 7.0);
        let mut mixed = ioc_private(3, false, true);
        if let JointObservation::Private { legs, .. } = &mut mixed {
            let mut new = legs[0].clone();
            new.trade_id = 12;
            legs.push(new);
        }
        let done = model
            .condition_joint(
                &law,
                &terminal.posterior,
                "wait",
                &mixed,
                0,
                2,
                &propagation,
            )
            .unwrap();
        assert_eq!(done.log_likelihood, 4.0_f64.ln());
        assert_eq!(done.posterior.received_fills.len(), 2);
        assert!(done.posterior.terminal_claims.is_empty());
        assert_eq!(done.expected_wealth, 7.0);
        // Two genuinely new trades in one packet have no declared joint batch law.
        assert!(
            model
                .condition_joint(&law, &initial, "wait", &mixed, 0, 3, &propagation)
                .unwrap_err()
                .contains("unidentified joint batch")
        );
    }
    #[test]
    fn early_terminal_prediction_survival_and_source_gap_share_arrival_atoms() {
        let (model, law, initial, propagation) = early_terminal_fixture();
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            mark_wealth: None,
            maximum_review_seconds: 0.01,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        assert_eq!(
            model
                .joint_hazard(&law, &initial.branches[0], "wait", 0)
                .unwrap(),
            9.0
        );
        let emitted = kernel.predicted_emissions(&initial, "wait").unwrap();
        assert_eq!(
            emitted
                .iter()
                .flat_map(|(_, b)| b)
                .map(|b| b.mass)
                .sum::<f64>(),
            9.0
        );
        let action = kernel.wait_action(&initial, "wait", 0.01).unwrap();
        assert!((action.outcomes.iter().map(|o| o.probability).sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(action
            .outcomes
            .iter()
            .any(|o| o.state.known_mode == 4 && o.state.terminal_claims[0].accounted_atoms == 0));
        assert!(action
            .outcomes
            .iter()
            .any(|o| o.state.known_mode == 5 && o.state.terminal_claims[0].accounted_atoms == 1));
        for outcome in &action.outcomes {
            model.validate_joint(&law, &outcome.state).unwrap();
        }
        let lost = model
            .joint_unobserved(&law, &initial, "wait", 0.01, &propagation)
            .unwrap();
        assert!((lost.posterior.branches.iter().map(|b| b.mass).sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(
            lost.posterior
                .branches
                .iter()
                .any(|b| b.pending[0].completion.as_ref().unwrap().lost
                    && b.pending[0].fills[0].lost_atoms == 0)
        );
        assert!(lost.posterior.terminal_claims.is_empty());
        assert_eq!(lost.expected_wealth, 7.0);
        let terminal = model
            .condition_joint(
                &law,
                &initial,
                "wait",
                &full_ioc_receipt(1, false),
                0,
                4,
                &propagation,
            )
            .unwrap();
        let key = kernel.value_state_key(&terminal.posterior).unwrap();
        let mut without_claim = terminal.posterior.clone();
        without_claim.terminal_claims.clear();
        assert_ne!(key, kernel.value_state_key(&without_claim).unwrap());
    }
    fn terminal_query(sequence: u64, fill: bool, cumulative: i64) -> JointObservation {
        let JointObservation::Private {
            identity,
            legs,
            mut completions,
        } = ioc_private(sequence, true, fill)
        else {
            unreachable!()
        };
        completions[0].filled_atoms = cumulative;
        completions[0].label = if cumulative == 2 { "FILLED" } else { "EXPIRED" }.into();
        JointObservation::Reconciliation {
            identity,
            legs,
            completions,
        }
    }

    #[test]
    fn terminal_query_conditions_physical_fact_without_consuming_stream_arrival() {
        let (model, law, mut prior, propagation) = early_terminal_fixture();
        let mut unexecuted = model
            .joint_prior(
                &law,
                State {
                    mode: 0,
                    coordinates: vec![8.0],
                },
                ThetaMeasure::new(vec![1.0]).unwrap(),
                None,
                0.0,
                JointExecutionInitial {
                    order_keys: prior.known_order_keys.clone(),
                    commands: vec![],
                    command_effects: vec![],
                    order_priority: vec![Some(0)],
                    next_priority: 1,
                },
            )
            .unwrap()
            .branches
            .remove(0);
        unexecuted.mass = 0.6;
        prior.branches[0].mass = 0.4;
        prior.branches.push(unexecuted);
        let queried = model
            .condition_joint(
                &law,
                &prior,
                "wait",
                &terminal_query(1, false, 2),
                0,
                4,
                &propagation,
            )
            .unwrap();
        assert!((queried.log_likelihood - 0.4_f64.ln()).abs() < 1e-12);
        assert_eq!(queried.expected_wealth, 7.0);
        assert_eq!(queried.posterior.confirmed_completions.len(), 1);
        assert!(queried.posterior.completed_commands.is_empty());
        let completion = queried.posterior.branches[0].pending[0]
            .completion
            .as_ref()
            .unwrap();
        assert!(completion.queried && !completion.received && !completion.lost);
        assert_eq!(queried.posterior.terminal_claims[0].accounted_atoms, 0);
        // Query evidence does not depend on the stream arrival hazard.
        let mut changed_rate = law.clone();
        changed_rate.events[0]
            .completion
            .as_mut()
            .unwrap()
            .rates_per_second[0][0] = 37.0;
        let changed = model
            .condition_joint(
                &changed_rate,
                &prior,
                "wait",
                &terminal_query(1, false, 2),
                0,
                4,
                &propagation,
            )
            .unwrap();
        assert_eq!(changed.log_likelihood, queried.log_likelihood);
        let streamed = model
            .condition_joint(
                &law,
                &queried.posterior,
                "wait",
                &full_ioc_receipt(2, false),
                0,
                4,
                &propagation,
            )
            .unwrap();
        assert_eq!(streamed.log_likelihood, 5.0_f64.ln());
        assert_eq!(
            streamed.posterior.terminal_claims,
            queried.posterior.terminal_claims
        );
        assert_eq!(streamed.posterior.confirmed_completions.len(), 1);
        assert_eq!(streamed.posterior.completed_commands.len(), 1);
        assert_eq!(streamed.expected_wealth, 7.0);
        let queried_again = model
            .condition_joint(
                &law,
                &streamed.posterior,
                "wait",
                &terminal_query(3, false, 2),
                0,
                4,
                &propagation,
            )
            .unwrap();
        assert_eq!(queried_again.log_likelihood, 0.0);
        assert_eq!(
            queried_again.posterior.terminal_claims,
            streamed.posterior.terminal_claims
        );
        let mut conflict = terminal_query(4, false, 2);
        if let JointObservation::Reconciliation { completions, .. } = &mut conflict {
            completions[0].total_atoms = 3;
        }
        assert!(
            model
                .condition_joint(
                    &law,
                    &queried_again.posterior,
                    "wait",
                    &conflict,
                    0,
                    4,
                    &propagation,
                )
                .unwrap_err()
                .contains("conflicting duplicate command")
        );
    }

    #[test]
    fn query_fill_and_terminal_then_stream_and_reverse_are_idempotent() {
        let (model, law, initial, propagation) = ioc_fixture(1, 0.25);
        for query_first in [true, false] {
            let first = if query_first {
                terminal_query(1, true, 1)
            } else {
                ioc_private(1, true, true)
            };
            let first = model
                .condition_joint(&law, &initial, "wait", &first, 0, 2, &propagation)
                .unwrap();
            assert_eq!(first.log_likelihood, 0.0);
            assert_eq!(first.posterior.confirmed_fills.len(), 1);
            assert_eq!(first.posterior.confirmed_completions.len(), 1);
            assert_eq!(
                first.posterior.received_fills.len(),
                usize::from(!query_first)
            );
            assert_eq!(
                first.posterior.completed_commands.len(),
                usize::from(!query_first)
            );
            assert!(first.posterior.terminal_claims.is_empty());
            if query_first {
                let kernel = JointKernel {
                    model: &model,
                    law: &law,
                    propagation: &propagation,
                    mark_wealth: None,
                    maximum_review_seconds: 0.01,
                    observation: JointObservationMap {
                        clock_axes: vec![],
                        source_axes: vec![
                            JointSourceAxes {
                                label: "public:trade".into(),
                                axes: vec![],
                            },
                            JointSourceAxes {
                                label: "other:receipt".into(),
                                axes: vec![],
                            },
                        ],
                        direct_axes: vec![],
                        order_relative_axes: vec![],
                        quote_edges: vec![],
                    },
                };
                // Query has already removed the known quote and booked the
                // authoritative fill. Forecasted first notifications do neither again.
                let action = kernel.wait_action(&first.posterior, "wait", 0.01).unwrap();
                assert!(
                    (action.outcomes.iter().map(|o| o.probability).sum::<f64>() - 1.0).abs()
                        < 1e-12
                );
                for outcome in &action.outcomes {
                    assert_eq!(outcome.state.known_mode, 2);
                    assert!(outcome.state.terminal_claims.is_empty());
                    assert!(outcome.reward.abs() < 1e-12);
                }
            }
            let second = if query_first {
                ioc_private(2, true, true)
            } else {
                terminal_query(2, true, 1)
            };
            let done = model
                .condition_joint(&law, &first.posterior, "wait", &second, 0, 2, &propagation)
                .unwrap();
            assert_eq!(done.log_likelihood, 0.0);
            assert_eq!(done.expected_wealth, 7.0);
            assert_eq!(done.posterior.confirmed_fills.len(), 1);
            assert_eq!(done.posterior.received_fills.len(), 1);
            assert_eq!(done.posterior.confirmed_completions.len(), 1);
            assert_eq!(done.posterior.completed_commands.len(), 1);
            assert!(done.posterior.branches[0].pending.is_empty());
        }
    }

    #[test]
    fn terminal_query_after_source_gap_preserves_lost_vs_not_yet_delivered() {
        let (model, law, initial, propagation) = early_terminal_fixture();
        let gap = model
            .joint_unobserved(&law, &initial, "wait", 0.01, &propagation)
            .unwrap();
        let mut query = terminal_query(1, false, 2);
        if let JointObservation::Reconciliation { identity, .. } = &mut query {
            identity.receive_ns = 10_000_000;
        }
        let queried = model
            .condition_joint(&law, &gap.posterior, "wait", &query, 0, 4, &propagation)
            .unwrap();
        assert!(queried.log_likelihood.abs() < 1e-12);
        assert_eq!(
            queried.posterior.branches.len(),
            gap.posterior.branches.len()
        );
        for (before, after) in gap
            .posterior
            .branches
            .iter()
            .zip(&queried.posterior.branches)
        {
            let old = before.pending[0].completion.as_ref().unwrap();
            let new = after.pending[0].completion.as_ref().unwrap();
            assert_eq!((new.received, new.lost), (old.received, old.lost));
            assert!(new.queried);
        }
        let not_lost: f64 = queried
            .posterior
            .branches
            .iter()
            .filter(|b| !b.pending[0].completion.as_ref().unwrap().lost)
            .map(|b| b.mass)
            .sum();
        assert!(not_lost > 0.0 && not_lost < 1.0);
        let mut stream = full_ioc_receipt(2, false);
        if let JointObservation::Private { identity, .. } = &mut stream {
            identity.receive_ns = 10_000_000;
        }
        let arrived = model
            .condition_joint(
                &law,
                &queried.posterior,
                "wait",
                &stream,
                0,
                4,
                &propagation,
            )
            .unwrap();
        assert!((arrived.log_likelihood - (5.0 * not_lost).ln()).abs() < 1e-12);
        assert_eq!(arrived.posterior.terminal_claims[0].accounted_atoms, 0);
        assert!((arrived.expected_wealth - 7.0).abs() < 1e-12);
        assert!(arrived.posterior.branches.iter().all(|b| {
            let c = b.pending[0].completion.as_ref().unwrap();
            c.queried && c.received && !c.lost
        }));
    }
    #[test]
    fn compaction_quotients_only_diagnostic_pending_timestamps() {
        let (_, _, prior, _) = fixture();
        let mut early = prior.branches[0].clone();
        early.mass = 0.25;
        early.pending.push(PendingNotification {
            event: 0,
            phase: 0,
            occurred_at: 0.125,
            public_range: None,
            public_received: false,
            public_lost: false,
            completion: None,
            fills: vec![],
        });
        let mut late = early.clone();
        late.mass = 0.75;
        late.pending[0].occurred_at = 0.25;
        let mut compact = vec![late.clone(), early.clone()];
        compact_joint_branches(&mut compact, 1).unwrap();
        assert_eq!(compact[0].mass, 1.0);
        assert_eq!(compact[0].pending[0].occurred_at, 0.125);

        for distinct in [
            {
                let mut changed = late.clone();
                changed.pending[0].phase = 1;
                changed
            },
            {
                let mut changed = late.clone();
                changed.state.coordinates[0] += 1.0;
                changed
            },
            {
                let mut changed = late;
                changed.accrued_wealth += 1.0;
                changed
            },
        ] {
            let error = compact_joint_branches(&mut vec![early.clone(), distinct], 1).unwrap_err();
            assert!(qvi::compute_deadline(&error));
        }
    }

    #[test]
    fn finite_generator_extracts_actual_rates_and_rejects_hidden_motion() {
        let (mut model, mut law, prior, propagation) = fixture();
        let map = JointObservationMap {
            clock_axes: vec![],
            source_axes: vec![
                JointSourceAxes {
                    label: "public:trade".into(),
                    axes: vec![],
                },
                JointSourceAxes {
                    label: "other:receipt".into(),
                    axes: vec![],
                },
            ],
            direct_axes: vec![0],
            order_relative_axes: vec![],
            quote_edges: vec![],
        };
        // A delayed physical execution cannot be certified as observed CTMC.
        assert!(
            JointKernel {
                model: &model,
                law: &law,
                propagation: &propagation,
                maximum_review_seconds: 0.01,
                observation: map.clone(),
                mark_wealth: None,
            }
            .finite_generator_row(&prior, "wait")
            .unwrap()
            .is_none()
        );
        // Keep the physical contract in an unreachable source mode; the
        // certified row is the immediate receipt subdomain of that same K.
        model.modes[1].flows[0].observations = model.modes[0].flows[0].observations.clone();
        law.events[0].mode = 1;
        model.modes[0].flows[0].observations[0].label = "receipt".into();
        law.other_events.push(JointOtherBinding {
            mode: 0,
            flow: "wait".into(),
            label: "receipt".into(),
            destination_slots: vec![None],
            destination_commands: vec![],
            effect_guard: vec![],
        });
        model.modes[0].flows[0].observations[0].reset.shift[0] = 0.0;
        model.modes[0].flows[0].wealth_rate[0] = scalar(3.0);
        model.modes[2].flows[0].wealth_rate[0] = scalar(5.0);
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            observation: map.clone(),
            mark_wealth: None,
        };
        let row = kernel
            .finite_generator_row(&prior, "wait")
            .unwrap()
            .unwrap();
        assert_eq!(row.operating_rate, 3.0);
        assert_eq!(row.rates.len(), 1);
        assert_eq!(row.rates[0].rate, 2.0);
        assert_eq!(row.rates[0].reward, 7.0);
        assert_eq!(row.rates[0].state.known_mode, 2);
        assert_eq!(
            row.rates[0].state.known_coordinates,
            prior.known_coordinates
        );
        assert!(row.rates[0].state.known_order_keys[0].is_none());
        use qvi::cell_enclosure::Interval;
        let evaluation = kernel
            .generator_on_potential(&prior, "wait", &|state| {
                Ok(Some(JointPotentialAtState {
                    value: Interval::point(if state.known_mode == 2 { 11.0 } else { 4.0 }),
                    time_derivative: Interval::point(1.0),
                }))
            })
            .unwrap()
            .unwrap();
        for (interval, expected) in [
            (evaluation.reward_rate, 17.0),
            (evaluation.potential_rate, 15.0),
            (evaluation.residual_rate, 32.0),
        ] {
            assert!(interval.lower <= expected && expected <= interval.upper);
        }
        assert!(
            kernel
                .generator_on_potential(&prior, "wait", &|state| {
                    Ok((state.known_mode == 0).then_some(JointPotentialAtState {
                        value: Interval::point(0.0),
                        time_derivative: Interval::point(0.0),
                    }))
                })
                .unwrap()
                .is_none()
        );
        let action = kernel.wait_action(&prior, "wait", 0.01).unwrap();
        let expected: f64 = action
            .outcomes
            .iter()
            .map(|o| o.probability * o.reward)
            .sum();
        // Continuous evolution pays the source cash rate for the interval,
        // followed by the endpoint jump: 3*.01 + (2*.01)*7.
        assert!((expected - 0.17).abs() < 1e-12);
        model.modes[0].flows[0].drift[0] = scalar(1.0);
        assert!(
            JointKernel {
                model: &model,
                law: &law,
                propagation: &propagation,
                maximum_review_seconds: 0.01,
                observation: map,
                mark_wealth: None,
            }
            .finite_generator_row(&prior, "wait")
            .unwrap()
            .is_none()
        );
    }
    #[test]
    fn independent_bbo_observation_preserves_known_quote_across_hidden_full_fill() {
        let (mut model, mut law, mut prior, propagation) = fixture();
        model.dimension = 3;
        for field in law
            .order_price_fields
            .iter_mut()
            .flatten()
            .chain(law.command_price_fields.iter_mut().flatten().flatten())
        {
            field.coefficients.resize(3, 0.0);
        }
        let affine = |value| Affine {
            intercept: value,
            coefficients: vec![0.0; 3],
            nonlinear: vec![],
        };
        for (index, mode) in model.modes.iter_mut().enumerate() {
            mode.terminal = vec![affine(0.0)];
            let flow = &mut mode.flows[0];
            flow.hidden_rates = vec![vec![affine(0.0)]];
            flow.hidden_wealth = vec![vec![affine(0.0)]];
            flow.drift = vec![affine(0.0); 3];
            flow.variance = vec![affine(0.0); 3];
            flow.wealth_rate = vec![affine(0.0)];
            flow.factors = vec![
                FactorSpec {
                    loadings: vec![if index == 2 { 0.0 } else { 1.0 }, 1.0, 1.0],
                    variance: affine(1.0),
                },
                FactorSpec {
                    loadings: vec![if index == 2 { 1.0 } else { 0.0 }, 0.0, -1.0],
                    variance: affine(1.0),
                },
            ];
            for event in &mut flow.observations {
                event.kernel = vec![vec![affine(2.0)]];
                event.wealth = vec![vec![affine(7.0)]];
                event.reset.scale = vec![0.0, 1.0, 1.0];
                event.reset.shift = vec![0.0; 3];
                event.reset.couplings = vec![vec![0.0, 1.0, -1.0], vec![0.0; 3], vec![0.0; 3]];
            }
        }
        prior.known_coordinates = vec![8.0, 108.0, 101.0];
        prior.branches[0].state.coordinates = prior.known_coordinates.clone();
        let mut filled = model
            .joint_physical_path(&law, &prior.branches[0], 0, 0, 0, 0.0, 0.5)
            .unwrap();
        prior.branches[0].mass = 0.5;
        prior.branches.append(&mut filled);
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            mark_wealth: None,
            maximum_review_seconds: 0.01,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![1, 2],
                order_relative_axes: vec![],
                quote_edges: vec![JointQuoteEdgeMap {
                    edge_axis: 0,
                    mark_axis: 1,
                    best_price_axis: 2,
                    side: 1,
                    rank: 0,
                    price_atoms_per_tick: 1,
                }],
            },
        };
        let outcomes = kernel
            .diffusion_outcomes_for_axes(
                &prior,
                "wait",
                0.5,
                &kernel.observation.axes(&model, &prior).unwrap(),
            )
            .unwrap();
        assert_eq!(outcomes.len(), 4);
        for (_, posterior) in &outcomes {
            assert_eq!(posterior.branches.len(), 2);
            assert_eq!(posterior.known_order_keys, prior.known_order_keys);
            assert_eq!(
                posterior.known_coordinates[0],
                posterior.known_coordinates[1] - 100.0
            );
            for branch in &posterior.branches {
                let price = if branch.state.mode == 2 {
                    branch.state.coordinates[2]
                } else {
                    100.0
                };
                assert_eq!(
                    branch.state.coordinates[0],
                    branch.state.coordinates[1] - price
                );
            }
        }
        let received = kernel
            .condition_continuous(&prior, "wait", 0.5, &[(1, 109.0)])
            .unwrap();
        assert_eq!(received.posterior.branches.len(), 2);
        assert_eq!(received.posterior.known_coordinates[0], 9.0);
        assert_eq!(received.posterior.known_order_keys, prior.known_order_keys);
        assert!(
            received
                .posterior
                .branches
                .iter()
                .any(|branch| branch.state.mode == 2 && branch.state.coordinates[0] == 7.0)
        );
        // Completing a known order projects its edge onto the independently
        // observed BBO; retaining its hidden physical price would be wrong.
        let mut terminal = prior.clone();
        terminal.known_mode = 2;
        terminal.known_order_keys[0] = None;
        kernel
            .refresh_known_quote_edges(&prior, &mut terminal)
            .unwrap();
        assert_eq!(terminal.known_coordinates[0], 7.0);
    }
    #[test]
    fn ioc_contract_rejects_increasing_inventory_and_changed_pending_price() {
        let (model, mut law, mut initial, _) = ioc_fixture(1, 0.25);
        law.catalog[0].inventory_lots = 2;
        assert!(law.validate(&model).is_err());
        law.catalog[0].inventory_lots = -2;
        initial.branches[0].pending[0].fills[0].price_offset_atoms = -3;
        assert!(model.validate_joint(&law, &initial).is_err());
    }
    #[test]
    fn physical_and_observation_step_conserve_total_probability() {
        let (model, law, prior, propagation) = fixture();
        let initial = pending(&model, &law, &prior);
        let dt = 0.01;
        let silent = model.joint_silent_step(&law, &initial, "wait", dt).unwrap();
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            mark_wealth: None,
            maximum_review_seconds: dt,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let emitted: f64 = kernel
            .predicted_emissions(&initial, "wait")
            .unwrap()
            .into_iter()
            .flat_map(|(_, b)| b)
            .map(|b| b.mass * dt)
            .sum();
        let surviving: f64 = silent.branches.iter().map(|b| b.mass).sum();
        assert!((surviving + emitted - 1.0).abs() < 1e-12);
        let first = model
            .joint_survive(&law, &prior, "wait", dt, &propagation)
            .unwrap();
        assert!(
            first
                .posterior
                .branches
                .iter()
                .any(|b| !b.pending.is_empty())
        );
        assert!((first.posterior.branches.iter().map(|b| b.mass).sum::<f64>() - 1.0).abs() < 1e-12);
    }
    #[test]
    fn partial_reverse_and_duplicate_delivery_never_repeat_physical_wealth() {
        let (model, law, prior, propagation) = fixture();
        let initial = pending(&model, &law, &prior);
        for reverse in [false, true] {
            let observations = if reverse {
                vec![private(1, 11), public(2), private(3, 12)]
            } else {
                vec![public(1), private(2, 11), private(3, 12)]
            };
            let mut result = initial.clone();
            let mut accounted_lots = 0;
            for observation in &observations {
                if matches!(observation, JointObservation::Private { .. }) {
                    accounted_lots += 1;
                    assert!(
                        model
                            .condition_joint(
                                &law,
                                &result,
                                "wait",
                                observation,
                                0,
                                accounted_lots - 1,
                                &propagation,
                            )
                            .unwrap_err()
                            .contains("message projection differs from canonical known mode")
                    );
                }
                result = model
                    .condition_joint(
                        &law,
                        &result,
                        "wait",
                        observation,
                        0,
                        accounted_lots,
                        &propagation,
                    )
                    .unwrap()
                    .posterior;
                assert_eq!(joint_wealth(&result), 7.0);
                assert_eq!(
                    law.catalog[result.known_mode].inventory_lots,
                    accounted_lots as i64
                );
                assert_eq!(result.branches[0].state.coordinates, vec![5.0]);
            }
            assert!(result.branches[0].pending.is_empty());
            let duplicate = model
                .condition_joint(&law, &result, "wait", &observations[2], 0, 2, &propagation)
                .unwrap();
            assert_eq!(duplicate.log_likelihood, 0.0);
            assert_eq!(joint_wealth(&duplicate.posterior), 7.0);
            assert_eq!(duplicate.posterior.confirmed_fills.len(), 2);
        }
    }
    #[test]
    fn unobserved_gap_preserves_mass_and_marks_missing_deliveries() {
        let (model, law, prior, propagation) = fixture();
        let initial = pending(&model, &law, &prior);
        let transition = model
            .joint_unobserved(&law, &initial, "wait", 0.01, &propagation)
            .unwrap();
        assert_eq!(transition.log_likelihood, 0.0);
        assert!(
            (transition
                .posterior
                .branches
                .iter()
                .map(|b| b.mass)
                .sum::<f64>()
                - 1.0)
                .abs()
                < 1e-12
        );
        assert!(
            transition
                .posterior
                .branches
                .iter()
                .any(|b| b.pending[0].public_lost)
        );
        assert!(
            transition
                .posterior
                .branches
                .iter()
                .any(|b| b.pending[0].fills[0].lost_atoms == 1)
        );
        assert!(
            transition
                .posterior
                .branches
                .iter()
                .all(|b| !b.pending[0].public_received
                    && b.pending[0].fills[0].delivered_atoms == 0
                    && b.accrued_wealth == 7.0)
        );
        let legs = match private(1, 11) {
            JointObservation::Private { legs, .. } => legs,
            _ => unreachable!(),
        };
        let mut id = identity(1);
        id.receive_ns = 10_000_000;
        let reconciled = model
            .condition_joint(
                &law,
                &transition.posterior,
                "wait",
                &JointObservation::Reconciliation {
                    identity: id,
                    legs,
                    completions: vec![],
                },
                0,
                1,
                &propagation,
            )
            .unwrap();
        assert!((joint_wealth(&reconciled.posterior) - 7.0).abs() < 1e-12);
        assert!(
            reconciled
                .posterior
                .branches
                .iter()
                .all(|b| b.pending[0].fills[0].delivered_atoms == 0
                    && b.pending[0].fills[0].reconciliations.len() == 1)
        );
        assert_eq!(reconciled.posterior.confirmed_fills.len(), 1);
        assert_eq!(
            law.catalog[reconciled.posterior.known_mode].inventory_lots,
            1
        );
    }
    #[test]
    fn queried_fill_still_conditions_its_later_notification() {
        let (model, law, prior, propagation) = fixture();
        let initial = pending(&model, &law, &prior);
        let legs = match private(1, 11) {
            JointObservation::Private { legs, .. } => legs,
            _ => unreachable!(),
        };
        let queried = model
            .condition_joint(
                &law,
                &initial,
                "wait",
                &JointObservation::Reconciliation {
                    identity: identity(1),
                    legs,
                    completions: vec![],
                },
                0,
                1,
                &propagation,
            )
            .unwrap()
            .posterior;
        assert_eq!(queried.branches[0].pending[0].fills[0].delivered_atoms, 0);
        assert!(queried.received_fills.is_empty());
        assert_eq!(queried.confirmed_fills.len(), 1);
        assert_eq!(law.catalog[queried.known_mode].inventory_lots, 1);
        let arrived = model
            .condition_joint(&law, &queried, "wait", &private(2, 11), 0, 1, &propagation)
            .unwrap();
        assert!((arrived.log_likelihood - 4.0f64.ln()).abs() < 1e-12);
        assert_eq!(
            arrived.posterior.branches[0].pending[0].fills[0].delivered_atoms,
            1
        );
        assert!(
            arrived.posterior.branches[0].pending[0].fills[0]
                .reconciliations
                .is_empty()
        );
        assert_eq!(arrived.posterior.received_fills.len(), 1);
        assert_eq!(arrived.posterior.confirmed_fills.len(), 1);
        assert_eq!(joint_wealth(&arrived.posterior), 7.0);
        assert_eq!(law.catalog[arrived.posterior.known_mode].inventory_lots, 1);
        let duplicate = model
            .condition_joint(
                &law,
                &arrived.posterior,
                "wait",
                &private(3, 11),
                0,
                1,
                &propagation,
            )
            .unwrap();
        assert_eq!(duplicate.log_likelihood, 0.0);
        assert_eq!(duplicate.posterior.received_fills.len(), 1);
    }
    #[test]
    fn pending_query_records_reject_overflow_and_duplicate_trade_identity() {
        let (model, law, prior, _) = fixture();
        let mut posterior = pending(&model, &law, &prior);
        let mut record = match private(1, 11) {
            JointObservation::Private { mut legs, .. } => legs.remove(0),
            _ => unreachable!(),
        };
        posterior.branches[0].pending[0].fills[0].reconciliations =
            vec![record.clone(), record.clone()];
        assert!(
            model
                .validate_joint(&law, &posterior)
                .unwrap_err()
                .contains("identity")
        );
        record.quantity_atoms = i64::MAX;
        posterior.branches[0].pending[0].fills[0].reconciliations = vec![record.clone(), record];
        assert!(
            model
                .validate_joint(&law, &posterior)
                .unwrap_err()
                .contains("overflow")
        );
    }
    #[test]
    fn predicted_confirmed_arrival_does_not_increment_known_inventory() {
        let (model, law, prior, propagation) = fixture();
        let initial = pending(&model, &law, &prior);
        let arrived = model
            .condition_joint(&law, &initial, "wait", &private(1, 11), 0, 1, &propagation)
            .unwrap()
            .posterior;
        let legs = match private(2, 12) {
            JointObservation::Private { legs, .. } => legs,
            _ => unreachable!(),
        };
        let queried = model
            .condition_joint(
                &law,
                &arrived,
                "wait",
                &JointObservation::Reconciliation {
                    identity: identity(2),
                    legs,
                    completions: vec![],
                },
                0,
                2,
                &propagation,
            )
            .unwrap()
            .posterior;
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            mark_wealth: None,
            maximum_review_seconds: 0.01,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let outcomes = kernel.predicted_emissions(&queried, "wait").unwrap();
        assert!(
            outcomes
                .iter()
                .any(|(key, _)| key.starts_with("[\"private-confirmed\""))
        );
        assert!(
            !outcomes
                .iter()
                .any(|(key, _)| key.starts_with("[\"private\""))
        );
        let action = kernel.wait_action(&queried, "wait", 0.01).unwrap();
        assert!(
            action
                .outcomes
                .iter()
                .all(|outcome| outcome.state.known_mode == 2)
        );
    }
    #[test]
    fn finite_continuous_filter_uses_the_control_observation_mass() {
        let (mut model, law, prior, propagation) = fixture();
        for mode in &mut model.modes {
            mode.flows[0].variance = vec![scalar(4.0)];
            mode.flows[0].wealth_rate = vec![scalar(2.0)];
        }
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            mark_wealth: None,
            maximum_review_seconds: 0.25,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![0],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let outcomes = kernel
            .diffusion_outcomes_for_axes(
                &prior,
                "wait",
                0.25,
                &kernel.observation.axes(&model, &prior).unwrap(),
            )
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        for (probability, predicted) in &outcomes {
            let value = predicted.known_coordinates[0];
            let received = kernel
                .condition_continuous(&prior, "wait", 0.25, &[(0, value)])
                .unwrap();
            assert!((received.log_likelihood.exp() - probability).abs() < 1e-12);
            let mut predicted_endpoint = predicted.clone();
            predicted_endpoint.time = prior.time + 0.25;
            assert_eq!(
                kernel.value_state_key(&received.posterior).unwrap(),
                kernel.value_state_key(&predicted_endpoint).unwrap()
            );
            assert!((received.expected_wealth - 0.5).abs() < 1e-12);
            assert_eq!(received.posterior.time, prior.time + 0.25);
        }
        let unseen = kernel
            .condition_continuous(&prior, "wait", 0.25, &[])
            .unwrap();
        assert!(unseen.log_likelihood.abs() < 1e-12);
        assert_eq!(unseen.posterior.known_coordinates, prior.known_coordinates);
        assert_eq!(unseen.posterior.branches.len(), 2);
        assert_eq!(
            kernel
                .condition_continuous(&prior, "wait", 0.25, &[(0, prior.known_coordinates[0])])
                .unwrap_err(),
            qvi::OUTSIDE_SUPPORT
        );
        let duplicate = [(0, prior.known_coordinates[0]); 2];
        assert!(
            kernel
                .condition_continuous(&prior, "wait", 0.0, &duplicate)
                .is_err()
        );
        let unchanged = kernel
            .condition_continuous(&prior, "wait", 0.0, &[(0, prior.known_coordinates[0])])
            .unwrap();
        assert_eq!(unchanged.expected_wealth, 0.0);
        assert_eq!(unchanged.log_likelihood, 0.0);
    }
    #[test]
    fn finite_split_books_running_and_physical_wealth_once() {
        let (mut model, law, prior, propagation) = fixture();
        for mode in &mut model.modes {
            mode.flows[0].wealth_rate = vec![scalar(2.0)];
        }
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            mark_wealth: None,
            maximum_review_seconds: 0.01,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let action = kernel.wait_action(&prior, "wait", 0.01).unwrap();
        let reward: f64 = action
            .outcomes
            .iter()
            .map(|outcome| outcome.probability * outcome.reward)
            .sum();
        // Running rate 2 plus one physical intensity 2 with wealth increment 7.
        assert!((reward - 0.01 * (2.0 + 2.0 * 7.0)).abs() < 1e-12);
        assert!(
            action
                .outcomes
                .iter()
                .all(|outcome| outcome.state.time == 0.01)
        );
        assert!(action.local_error.is_none());
    }
    #[test]
    fn continuous_mark_wealth_uses_each_physical_inventory_on_the_same_atom() {
        let (mut model, mut law, mut prior, propagation) = fixture();
        for mode in &mut model.modes {
            mode.flows[0].drift = vec![scalar(2.0)];
            mode.flows[0].factors = vec![FactorSpec {
                variance: scalar(4.0),
                loadings: vec![1.0],
            }];
            mode.flows[0].wealth_rate = vec![scalar(2.0)];
        }
        law.catalog[1].inventory_lots = 3;
        law.catalog[2].inventory_lots = -2;
        prior.branches[0].state.mode = 1;
        prior.branches[0].mass = 0.4;
        prior.branches[0].accrued_wealth = 10.0;
        let mut short = prior.branches[0].clone();
        short.state.mode = 2;
        short.mass = 0.6;
        short.accrued_wealth = 20.0;
        prior.branches.push(short);
        let wealth = JointMarkWealth {
            mark_axis: 0,
            tick_lot_value: 0.25,
        };
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.25,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![0],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
            mark_wealth: Some(&wealth),
        };
        let outcomes = kernel
            .diffusion_outcomes_for_axes(
                &prior,
                "wait",
                0.25,
                &kernel.observation.axes(&model, &prior).unwrap(),
            )
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        for (probability, mut posterior) in outcomes {
            assert!((probability - 0.5).abs() < 1e-12);
            let mark = posterior.known_coordinates[0];
            assert!(mark == 7.5 || mark == 9.5);
            assert_eq!(posterior.branches.len(), 2);
            for branch in &posterior.branches {
                assert_eq!(branch.state.coordinates[0], mark);
                let (start, inventory, mass) = if branch.state.mode == 1 {
                    (10.0, 3.0, 0.4)
                } else {
                    (20.0, -2.0, 0.6)
                };
                let expected = start + 0.5 + inventory * (mark - 8.0) * 0.25;
                assert!((branch.accrued_wealth - expected).abs() < 1e-12);
                assert!((branch.mass - mass).abs() < 1e-12);
            }
            let received = kernel
                .condition_continuous(&prior, "wait", 0.25, &[(0, mark)])
                .unwrap();
            // The low-level cubature helper returns the spatial projection;
            // the public conditioning contract also advances the endpoint clock.
            posterior.time = prior.time + 0.25;
            assert_eq!(
                kernel.value_state_key(&posterior).unwrap(),
                kernel.value_state_key(&received.posterior).unwrap()
            );
            // Expected physical position is zero; both branch risks remain.
            // JointTransition carries total accrued wealth, not its increment.
            assert!((received.expected_wealth - (16.0 + 0.5)).abs() < 1e-12);
        }
    }
    #[test]
    fn continuous_mark_wealth_does_not_rebook_point_jumps_or_fill_notifications() {
        let (mut model, law, prior, propagation) = fixture();
        for mode in &mut model.modes {
            mode.flows[0].drift = vec![scalar(1.0)];
            mode.flows[0].variance = vec![scalar(4.0)];
        }
        let initial = pending(&model, &law, &prior);
        assert_eq!(initial.branches[0].accrued_wealth, 7.0);
        assert_eq!(initial.branches[0].state.coordinates[0], 5.0);
        let wealth = JointMarkWealth {
            mark_axis: 0,
            tick_lot_value: 0.5,
        };
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.25,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![0],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
            mark_wealth: Some(&wealth),
        };
        let point = model.joint_point_model();
        for (_, posterior) in kernel
            .diffusion_outcomes_for_axes(
                &initial,
                "wait",
                0.25,
                &kernel.observation.axes(&model, &initial).unwrap(),
            )
            .unwrap()
        {
            let mark = posterior.known_coordinates[0];
            // Fill and its price jump are already booked: only 2 lots times
            // the new continuous increment from post-jump mark 5 remains.
            let expected = 7.0 + 2.0 * (mark - 5.0) * 0.5;
            assert!((joint_wealth(&posterior) - expected).abs() < 1e-12);
            let partial = point
                .condition_joint(
                    &law,
                    &posterior,
                    "wait",
                    &private(1, 11),
                    0,
                    1,
                    &propagation,
                )
                .unwrap();
            assert!((partial.expected_wealth - expected).abs() < 1e-12);
            assert!((joint_wealth(&partial.posterior) - expected).abs() < 1e-12);
            let complete = point
                .condition_joint(
                    &law,
                    &partial.posterior,
                    "wait",
                    &private(2, 12),
                    0,
                    2,
                    &propagation,
                )
                .unwrap();
            assert!((complete.expected_wealth - expected).abs() < 1e-12);
            let unchanged = kernel
                .condition_continuous(&complete.posterior, "wait", 0.0, &[(0, mark)])
                .unwrap();
            assert!((unchanged.expected_wealth - expected).abs() < 1e-12);
            assert!((joint_wealth(&unchanged.posterior) - expected).abs() < 1e-12);
        }
    }
    #[test]
    fn first_arrival_caps_each_conditional_posterior_after_coordinate_projection() {
        let (model, mut law, prior, propagation) = fixture();
        law.maximum_branches = 1;
        law.maximum_observations = 2;
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 0.01,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![JointSourceAxes {
                    label: "public:trade".into(),
                    axes: vec![0],
                }],
                direct_axes: vec![0],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
            mark_wealth: None,
        };
        let mut a = prior.branches[0].clone();
        a.mass = 0.125;
        let mut b = a.clone();
        b.mass = 0.375;
        b.state.coordinates[0] += 1.0;
        let outcomes = kernel
            .project_first_arrival(
                &prior,
                &prior,
                "wait",
                vec![("public:trade".into(), vec![a, b])],
            )
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes
                .iter()
                .all(|(_, outcome)| outcome.branches.len() == 1)
        );
        assert_eq!(
            outcomes
                .iter()
                .map(|(_, outcome)| outcome.branches[0].mass)
                .sum::<f64>(),
            0.5
        );
    }

    #[test]
    fn sparse_diffusion_recombines_histories_and_conditions_before_group_limit() {
        let (mut model, mut law, prior, propagation) = fixture();
        model.modes[0].flows[0].variance[0] = scalar(1.0);
        law.maximum_branches = 16;
        law.maximum_observations = 1;
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 1.0,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![],
                direct_axes: vec![0],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
            mark_wealth: None,
        };
        let start = prior.branches[0].state.coordinates[0];
        let received = kernel
            .condition_continuous(&prior, "wait", 1.0, &[(0, start + 1.0)])
            .unwrap();
        assert_eq!(received.posterior.branches.len(), 1);
        assert_eq!(received.log_likelihood, 0.5_f64.ln());
        assert_eq!(received.posterior.known_coordinates[0], start + 1.0);
        assert!(qvi::compute_deadline(
            &kernel
                .diffusion_outcomes_for_axes(&prior, "wait", 1.0, &[0])
                .err()
                .unwrap()
        ));

        let mut latent = prior;
        for step in 1..=12 {
            latent = kernel
                .latent_continuous_endpoint(&latent, "wait", f64::from(step), 1.0)
                .unwrap();
            assert_eq!(latent.branches.len(), step as usize + 1);
        }
        assert_eq!(
            latent
                .branches
                .iter()
                .map(|branch| branch.mass)
                .sum::<f64>(),
            1.0
        );
        let at_start = latent
            .branches
            .iter()
            .find(|branch| branch.state.coordinates[0] == start)
            .unwrap();
        assert_eq!(at_start.mass, 924.0 / 4096.0);
        assert_eq!(joint_wealth(&latent), 0.0);

        for step in 13..=15 {
            latent = kernel
                .latent_continuous_endpoint(&latent, "wait", f64::from(step), 1.0)
                .unwrap();
        }
        assert_eq!(latent.branches.len(), law.maximum_branches);
        let error = kernel
            .latent_continuous_endpoint(&latent, "wait", 16.0, 1.0)
            .unwrap_err();
        assert!(qvi::compute_deadline(&error));
    }

    #[test]
    fn finite_diffusion_groups_unobserved_branch_paths_without_projection() {
        let (mut model, law, prior, propagation) = fixture();
        let variance = Affine {
            intercept: 0.0,
            coefficients: vec![1.0],
            nonlinear: vec![],
        };
        for mode in &mut model.modes {
            mode.flows[0].variance = vec![variance.clone()];
        }
        let mut state = prior.clone();
        state.branches[0].mass = 0.5;
        state.branches[0].state.coordinates[0] = 1.0;
        let mut second = state.branches[0].clone();
        second.mass = 0.5;
        second.state.coordinates[0] = 2.0;
        state.branches.push(second);
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            mark_wealth: None,
            maximum_review_seconds: 0.01,
            observation: JointObservationMap {
                clock_axes: vec![],
                source_axes: vec![
                    JointSourceAxes {
                        label: "public:trade".into(),
                        axes: vec![],
                    },
                    JointSourceAxes {
                        label: "other:receipt".into(),
                        axes: vec![],
                    },
                ],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let outcomes = kernel
            .diffusion_outcomes_for_axes(
                &state,
                "wait",
                0.01,
                &kernel.observation.axes(&model, &state).unwrap(),
            )
            .unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!((outcomes[0].0 - 1.0).abs() < 1e-12);
        assert_eq!(outcomes[0].1.known_coordinates, state.known_coordinates);
        assert!((outcomes[0].1.branches.iter().map(|b| b.mass).sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(
            outcomes[0]
                .1
                .branches
                .iter()
                .any(|branch| branch.state.coordinates[0] < 1.0)
        );
        assert!(
            outcomes[0]
                .1
                .branches
                .iter()
                .any(|branch| branch.state.coordinates[0] > 2.0)
        );
        let mean: f64 = outcomes[0]
            .1
            .branches
            .iter()
            .map(|branch| branch.mass * branch.state.coordinates[0])
            .sum();
        let variance: f64 = outcomes[0]
            .1
            .branches
            .iter()
            .map(|branch| branch.mass * (branch.state.coordinates[0] - mean).powi(2))
            .sum();
        assert!((mean - 1.5).abs() < 1e-12);
        // Between-path variance 0.25 plus E[instantaneous variance] * dt.
        assert!((variance - (0.25 + 1.5 * 0.01)).abs() < 1e-12);
    }
    #[test]
    fn known_projection_does_not_average_hidden_physical_resources() {
        let (model, law, prior, _) = fixture();
        let mut posterior = prior.clone();
        posterior.branches[0].mass = 0.5;
        let mut filled = pending(&model, &law, &prior).branches.remove(0);
        filled.mass = 0.5;
        posterior.branches.push(filled);
        let projection = model.known_projection(&posterior).unwrap();
        assert_eq!(projection.mode, 0);
        assert_eq!(projection.coordinates, vec![8.0]);
        assert_eq!(posterior.branches[1].state.coordinates, vec![5.0]);
    }
    #[test]
    fn unknown_coverage_and_planned_live_orders_are_rejected() {
        let (model, law, mut prior, propagation) = fixture();
        assert!(
            model
                .condition_joint(
                    &law,
                    &prior,
                    "wait",
                    &JointObservation::NoMessage {
                        receive_ns: 0,
                        coverage_complete: false
                    },
                    0,
                    0,
                    &propagation
                )
                .unwrap_err()
                .contains("unknown source gap")
        );
        prior.known_order_keys[0] = Some(JointOrderBinding {
            key: JointOrderIdentity::Planned {
                action: "post".into(),
                slot: 0,
                sequence: 1,
                generation: 0,
            },
            side: 1,
            price_atoms: None,
        });
        assert!(
            model
                .validate_live_joint(&law, &prior)
                .unwrap_err()
                .contains("planned value-tree")
        );
    }
}

impl Model {
    /// Propagate an interval for which all notification sources are unobserved.
    /// Unlike survival, every observable jump is reinjected. No source gap is
    /// negative evidence, and lost deliveries never become observed fills.
    pub fn joint_unobserved(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        options: &Propagation,
    ) -> Result<JointTransition> {
        self.joint_unobserved_duration(law, prior, flow, end, end - prior.time, options)
    }
    fn joint_unobserved_duration(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        options: &Propagation,
    ) -> Result<JointTransition> {
        law.validate(self)?;
        self.validate_joint(law, prior)?;
        if !end.is_finite()
            || !duration.is_finite()
            || duration < 0.0
            || (duration == 0.0) != (end == prior.time)
            || end < prior.time
            || !options.maximum_step.is_finite()
            || options.maximum_step <= 0.0
            || options.maximum_steps == 0
            || !options.tolerance.is_finite()
            || options.tolerance <= 0.0
        {
            return Err("invalid unobserved joint interval".into());
        }
        let mut posterior = prior.clone();
        let mut elapsed = 0.0;
        for _ in 0..options.maximum_steps {
            if elapsed == duration {
                break;
            }
            let mut hazard: f64 = 0.0;
            for branch in &posterior.branches {
                for (i, p) in branch.theta.probabilities()?.iter().enumerate() {
                    if *p > 0.0 {
                        hazard = hazard.max(self.joint_hazard(law, branch, flow, i)?);
                    }
                }
            }
            let dt = options
                .maximum_step
                .min(duration - elapsed)
                .min(if hazard > 0.0 {
                    0.5 / hazard
                } else {
                    f64::INFINITY
                });
            let next_elapsed = (elapsed + dt).min(duration);
            let next_time = if next_elapsed == duration {
                end
            } else {
                prior.time + next_elapsed
            };
            if next_elapsed <= elapsed
                || next_time <= posterior.time
                || next_time > end
                || next_elapsed < duration && next_time == end
            {
                return Err("joint propagation step exceeds timestamp precision".into());
            }
            let next = self.joint_unobserved_step_at(law, &posterior, flow, dt, next_time)?;
            posterior = next;
            elapsed = next_elapsed;
        }
        if elapsed != duration || posterior.time != end {
            return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
        }
        self.validate_joint(law, &posterior)?;
        let expected_wealth = joint_wealth(&posterior);
        Ok(JointTransition {
            posterior,
            log_likelihood: 0.0,
            expected_wealth,
            error: None,
        })
    }
    fn joint_unobserved_step_at(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
    ) -> Result<JointPosterior> {
        let moment_axes = match prior.branches.first() {
            Some(branch) if law.path_risk.is_none() => gaussian::moment_axes(
                self.joint_flow(&branch.state, flow)?,
                self.hidden_states - 1,
            ),
            _ => Vec::new(),
        };
        self.joint_unobserved_step_with(law, prior, flow, dt, end, moment_axes)
    }
    /// `moment_axes` come from the full model's flow: the point model this
    /// step runs on has no drift or diffusion to derive them from.
    pub(super) fn joint_unobserved_step_with(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
        moment_axes: Vec<usize>,
    ) -> Result<JointPosterior> {
        let mut measure = JointBranchMeasure::with_moment_axes(law.maximum_branches, moment_axes);
        self.accumulate_joint_silence(law, prior, flow, dt, end, false, &mut measure)?;
        for branch in &prior.branches {
            let f = self.joint_flow(&branch.state, flow)?;
            for (i, probability) in branch.theta.probabilities()?.iter().enumerate() {
                if *probability == 0.0 {
                    continue;
                }
                let source =
                    self.joint_point(branch, i, positive_product(branch.mass, *probability)?)?;
                let mut advanced = source.clone();
                for axis in self.hidden_states - 1..self.dimension {
                    advanced.state.coordinates[axis] +=
                        f.drift[axis].flow_increment(axis, &source.state.coordinates, dt)?;
                }
                let wealth_delta = dt * f.wealth_rate[i].at(&source.state.coordinates)?;
                advanced.accrued_wealth += wealth_delta;
                advanced.advance_path(law, end, wealth_delta)?;
                for (k, pending) in source.pending.iter().enumerate() {
                    let phases = &law.delivery.hypotheses[i];
                    if !pending.public_received && !pending.public_lost {
                        let rate = phases.public_rates[pending.phase];
                        if rate > 0.0 {
                            let mut emitted = advanced.clone();
                            emitted.mass =
                                positive_product(positive_product(emitted.mass, dt)?, rate)?;
                            emitted.pending[k].public_lost = true;
                            measure.insert(emitted)?;
                        }
                    }
                    for arrival in private_arrivals(law, pending)? {
                        let rate = arrival.rates[i];
                        if rate == 0.0 {
                            continue;
                        }
                        let mut emitted = advanced.clone();
                        emitted.mass = positive_product(positive_product(emitted.mass, dt)?, rate)?;
                        if let Some(l) = arrival.leg {
                            emitted.pending[k].fills[l].lost_atoms += arrival.quantity_atoms;
                        }
                        if arrival.completion {
                            emitted.pending[k]
                                .completion
                                .as_mut()
                                .ok_or("completion state absent")?
                                .lost = true;
                        }
                        measure.insert(emitted)?;
                    }
                }
                for mark in &f.observations {
                    if law.events.iter().any(|e| {
                        e.mode == source.state.mode && e.flow == flow && e.label == mark.label
                    }) {
                        continue;
                    }
                    if !self.joint_mark_enabled(law, &source, flow, &mark.label)? {
                        continue;
                    }
                    for j in 0..self.hidden_states {
                        let rate =
                            nonnegative_joint(mark.kernel[i][j].at(&source.state.coordinates)?)?;
                        if rate == 0.0 {
                            continue;
                        }
                        let mut emitted = self.joint_point(
                            &advanced,
                            j,
                            positive_product(positive_product(source.mass, dt)?, rate)?,
                        )?;
                        emitted.state = mark.reset.apply(&emitted.state)?;
                        transport_other_orders(
                            law,
                            source.state.mode,
                            flow,
                            &mark.label,
                            &mut emitted,
                        )?;
                        let mut hidden = vec![0.0; self.hidden_states];
                        hidden[j] = 1.0;
                        emitted.set_theta(ThetaMeasure::new(hidden)?)?;
                        let wealth_delta = mark.wealth[i][j].at(&source.state.coordinates)?;
                        emitted.accrued_wealth += wealth_delta;
                        emitted.physical_path_reset(
                            law,
                            &source,
                            &mark.reset,
                            &mark.wealth[i][j],
                            wealth_delta,
                        )?;
                        measure.insert(emitted)?;
                    }
                }
            }
        }
        let mut next = prior.with_branches(measure.into_branches());
        next.time = end;
        let total = normalize_joint(&mut next)?;
        if (total - 1.0).abs() > 1e-10 {
            return Err("unobserved joint generator lost probability mass".into());
        }
        Ok(next)
    }
    /// A positive authoritative terminal query selects already-occurred
    /// physical outcomes. It does not assert stream delivery or an arrival
    /// time, and contributes no standalone notification hazard.
    fn joint_reconcile_completion(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        receipt: &DeliveredCommandCompletion,
    ) -> Result<Vec<JointBranch>> {
        let mut branches = Vec::new();
        for branch in &prior.branches {
            let candidates: Vec<_> = branch
                .pending
                .iter()
                .enumerate()
                .filter(|(_, pending)| completion_matches(pending, law, receipt))
                .map(|(index, _)| index)
                .collect();
            if candidates.len() > 1 {
                return Err("terminal query has ambiguous physical-event association".into());
            }
            if let Some(&index) = candidates.first() {
                let mut next = branch.clone();
                next.pending[index]
                    .completion
                    .as_mut()
                    .ok_or("completion state absent")?
                    .queried = true;
                if !branch.pending[index]
                    .completion
                    .as_ref()
                    .is_some_and(|c| c.queried)
                {
                    next.confirm_completion_command(
                        law,
                        branch.pending[index].event,
                        &branch.pending[index]
                            .completion
                            .as_ref()
                            .ok_or("completion absent")?
                            .order,
                    )?;
                }
                branches.push(next);
            }
        }
        if branches.is_empty() {
            return Err("terminal query outside occurred physical outcome support".into());
        }
        Ok(branches)
    }

    /// Authoritative historical records reveal physical fills independently of
    /// notification arrival hazards. No synthetic fee, trade ID or wealth is
    /// generated. Ambiguous physical association requires richer evidence.
    fn joint_reconcile_fill(
        &self,
        prior: &JointPosterior,
        leg: &DeliveredFillLeg,
    ) -> Result<Vec<JointBranch>> {
        if leg.quantity_atoms <= 0
            || leg.price_atoms <= 0
            || leg.fee_atoms.is_none() && leg.fee_residual != 0
        {
            return Err("invalid authoritative reconciliation fill".into());
        }
        let mut branches = Vec::new();
        for branch in &prior.branches {
            let mut candidates = Vec::new();
            for (k, pending) in branch.pending.iter().enumerate() {
                if pending
                    .public_range
                    .is_some_and(|(first, last)| leg.trade_id < first || leg.trade_id > last)
                {
                    continue;
                }
                for (l, fill) in pending.fills.iter().enumerate() {
                    if fill.order.key == JointOrderIdentity::Canonical(leg.order.clone())
                        && pending_fill_price(fill)? == Some(leg.price_atoms)
                        && available_fill_atoms(fill)? >= leg.quantity_atoms
                    {
                        candidates.push((k, l));
                    }
                }
            }
            if candidates.len() > 1 {
                return Err("reconciliation fill has ambiguous physical-event association".into());
            }
            let Some((k, l)) = candidates.first().copied() else {
                continue;
            };
            let mut next = branch.clone();
            let fill = &mut next.pending[k].fills[l];
            fill.reconciliations.push(leg.clone());
            branches.push(next);
        }
        Ok(branches)
    }
}
