//! Continuous posterior dynamics for a marked point-process control model.
//! Local hidden queue/execution states are integrated before maximizing.
//! Posterior probabilities are continuous coordinates; a mark updates the entire joint law.
use super::{
    control::Plan,
    controller::Identity,
    qvi::{self, Flow, InformationModel, Intervention, Jump, State},
};
mod alpha;
mod evolution;
pub use alpha::JointAlphaChart;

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
            Err(qvi::COMPUTE_DEADLINE.into())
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
pub struct CommandCompletionBinding {
    pub source_slot: usize,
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
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointLaw {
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
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointOtherBinding {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    pub destination_slots: Vec<Option<usize>>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum JointOrderIdentity {
    Canonical(super::market::OrderKey),
    Planned {
        action: String,
        slot: usize,
        sequence: u64,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointInterventionBinding {
    pub mode: usize,
    pub action: String,
    pub destination_slots: Vec<Option<usize>>,
    pub new_slots: Vec<(usize, i8)>,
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
    pub state: State,
    pub pending: Vec<PendingNotification>,
    pub order_keys: Vec<Option<JointOrderBinding>>,
    pub accrued_wealth: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointPosterior {
    pub known_mode: usize,
    pub known_order_keys: Vec<Option<JointOrderBinding>>,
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
    pub fn validate(&self, model: &Model) -> Result<()> {
        if self.schema != 3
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
            if let Some(completion) = &e.completion {
                use super::parametric::{OrderPending, SideState};
                let (side, source) = self.catalog[e.mode]
                    .sides
                    .get(completion.source_slot)
                    .ok_or("IOC completion slot absent")?;
                let SideState::Order {
                    total_lots,
                    filled_lots,
                    pending: OrderPending::Reduce(super::super::engine::CommandStatus::Attempted),
                    reduce_only: true,
                    ..
                } = source
                else {
                    return Err("completion event requires a sent reduce-only order".into());
                };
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
                    || i128::from(q) * i128::from(*side) >= 0
                    || fills > total_lots - filled_lots
                    || i128::from(fills) > i128::from(q).abs()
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
    pub fn joint_prior(
        &self,
        law: &JointLaw,
        state: State,
        time: f64,
        order_keys: Vec<Option<JointOrderBinding>>,
    ) -> Result<JointPosterior> {
        law.validate(self)?;
        self.probabilities(&state)?;
        let p = JointPosterior {
            known_mode: state.mode,
            known_order_keys: order_keys.clone(),
            known_coordinates: state.coordinates.clone(),
            time,
            branches: vec![JointBranch {
                mass: 1.0,
                state,
                pending: vec![],
                order_keys,
                accrued_wealth: 0.0,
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
        if p.known_mode >= self.modes.len()
            || p.known_coordinates.len() != self.dimension
            || p.known_coordinates.iter().any(|v| !v.is_finite())
            || !p.time.is_finite()
            || p.branches.is_empty()
        {
            return Err("invalid joint posterior dimensions or clock".into());
        }
        if p.branches.len() > law.maximum_branches
            || p.consumed.len() > law.maximum_observations
            || p.confirmed_fills.len() > law.maximum_observations
            || p.received_fills.len() > law.maximum_observations
            || p.completed_commands.len() > law.maximum_observations
            || p.confirmed_completions.len() > law.maximum_observations
            || p.terminal_claims.len() > law.maximum_observations
        {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        let mut total = 0.0;
        for b in &p.branches {
            self.probabilities(&b.state)?;
            if !b.mass.is_finite() || b.mass <= 0.0 || !b.accrued_wealth.is_finite() {
                return Err("invalid joint branch probability or wealth".into());
            }
            if b.pending.len() > law.maximum_pending {
                return Err(qvi::COMPUTE_DEADLINE.into());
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
                            order.price_atoms.is_none_or(|p| p <= 0)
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
                        return Err(qvi::COMPUTE_DEADLINE.into());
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
        let p = self.probabilities(&b.state)?;
        if weights.len() != p.len() || weights.iter().any(|x| !x.is_finite() || *x < 0.0) {
            return Err("invalid joint conditional likelihood".into());
        }
        let mass: Vec<_> = p.iter().zip(weights).map(|(p, w)| p * w).collect();
        let z: f64 = mass.iter().sum();
        if z == 0.0 {
            return Ok(None);
        }
        let mut next = b.clone();
        next.mass *= z;
        store_posterior(&mut next.state, &mass)?;
        Ok(Some(next))
    }
    fn joint_point(&self, b: &JointBranch, hidden: usize, mass: f64) -> Result<JointBranch> {
        let mut out = b.clone();
        out.mass = mass;
        let mut p = vec![0.0; self.hidden_states];
        p[hidden] = 1.0;
        store_posterior(&mut out.state, &p)?;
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
        let mut p = vec![0.0; self.hidden_states];
        p[j] = 1.0;
        store_posterior(&mut base.state, &p)?;
        base.accrued_wealth += mark.wealth[i][j].at(&b.state.coordinates)?;
        let fills = e
            .fill_legs
            .iter()
            .map(|l| {
                Ok(PendingFillLeg {
                    order: b
                        .order_keys
                        .get(l.slot)
                        .and_then(|k| k.clone())
                        .ok_or("physical fill has no stable order binding")?,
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
        if base.pending.len() == law.maximum_pending {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        let mut result = vec![];
        for (phase, weight) in law.delivery.hypotheses[j].initial.iter().enumerate() {
            if *weight == 0.0 {
                continue;
            }
            let mut next = base.clone();
            next.mass *= weight;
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
                            order: b
                                .order_keys
                                .get(completion.source_slot)
                                .and_then(|key| key.clone())
                                .ok_or("IOC completion lacks stable order identity")?,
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
            for (m, probability) in masses.iter_mut().zip(self.probabilities(&branch.state)?) {
                *m += branch.mass * probability;
            }
        }
        store_posterior(&mut state, &masses)?;
        Ok(state)
    }
    pub fn set_known_projection(&self, p: &mut JointPosterior, state: &State) -> Result<()> {
        self.probabilities(state)?;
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
            for rate in &mark.kernel[i] {
                hazard += nonnegative_joint(rate.at(&b.state.coordinates)?)?;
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
    let total: f64 = p.branches.iter().map(|b| b.mass).sum();
    if !total.is_finite() || total <= 0.0 {
        return Err("joint observation has no supported physical path".into());
    }
    for b in &mut p.branches {
        b.mass /= total;
    }
    Ok(total)
}
/// Only identical sufficient states merge; no physical path mass is dropped.
fn compact_joint_branches(branches: &mut Vec<JointBranch>, maximum: usize) -> Result<()> {
    let mut merged: std::collections::BTreeMap<Vec<u8>, JointBranch> =
        std::collections::BTreeMap::new();
    for mut branch in branches.drain(..) {
        if !branch.mass.is_finite() || branch.mass < 0.0 {
            return Err("invalid joint branch mass".into());
        }
        if branch.mass == 0.0 {
            continue;
        }
        // Fully observed fills and an emitted public notification carry no
        // future pending-delivery state. Missing private quantities remain.
        branch.pending.retain(pending_notification_unresolved);
        let mass = branch.mass;
        branch.mass = 1.0;
        let key = serde_json::to_vec(&branch).map_err(|e| e.to_string())?;
        if let Some(existing) = merged.get_mut(&key) {
            existing.mass += mass;
        } else {
            branch.mass = mass;
            merged.insert(key, branch);
        }
        if merged.len() > maximum {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
    }
    *branches = merged.into_values().collect();
    Ok(())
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
        let mut result = prior.clone();
        result.time = end;
        result.branches.clear();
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
            for (i, pi) in self.probabilities(&branch.state)?.into_iter().enumerate() {
                if pi == 0.0 {
                    continue;
                }
                let source = self.joint_point(branch, i, branch.mass * pi)?;
                let hazard = self.joint_hazard(law, &source, flow, i)?;
                let remaining = 1.0 - dt * hazard;
                if !remaining.is_finite() || remaining < 0.0 {
                    return Err("joint propagation step exceeds positive generator bound".into());
                }
                let mut advanced = source.clone();
                for axis in self.hidden_states - 1..self.dimension {
                    advanced.state.coordinates[axis] +=
                        dt * f.drift[axis].at(&source.state.coordinates)?;
                }
                advanced.accrued_wealth += dt * f.wealth_rate[i].at(&source.state.coordinates)?;
                if remaining > 0.0 {
                    let mut stay = advanced.clone();
                    stay.mass *= remaining;
                    result.branches.push(stay);
                }
                for j in 0..self.hidden_states {
                    if i == j {
                        continue;
                    }
                    let rate =
                        nonnegative_joint(f.hidden_rates[i][j].at(&source.state.coordinates)?)?;
                    if rate > 0.0 {
                        let mut next = self.joint_point(&advanced, j, source.mass * dt * rate)?;
                        next.accrued_wealth +=
                            f.hidden_wealth[i][j].at(&source.state.coordinates)?;
                        result.branches.push(next);
                    }
                }
                for (event, binding) in law
                    .events
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.mode == source.state.mode && e.flow == flow)
                {
                    let mark = f
                        .observations
                        .iter()
                        .find(|m| m.label == binding.label)
                        .ok_or("physical mark missing")?;
                    for j in 0..self.hidden_states {
                        let rate =
                            nonnegative_joint(mark.kernel[i][j].at(&source.state.coordinates)?)?;
                        if rate > 0.0 {
                            result.branches.extend(self.joint_physical_path(
                                law,
                                &advanced,
                                event,
                                i,
                                j,
                                result.time,
                                source.mass * dt * rate,
                            )?);
                        }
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
                        next.mass *= dt * rate;
                        next.pending[pending_index].phase = phase;
                        result.branches.push(next);
                    }
                }
            }
        }
        compact_joint_branches(&mut result.branches, law.maximum_branches)?;
        Ok(result)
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
                for (i, pi) in self.probabilities(&branch.state)?.iter().enumerate() {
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
            return Err(qvi::COMPUTE_DEADLINE.into());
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
                for (i, pi) in self.probabilities(&branch.state)?.iter().enumerate() {
                    for j in 0..self.hidden_states {
                        let mass = branch.mass
                            * pi
                            * nonnegative_joint(mark.kernel[i][j].at(&branch.state.coordinates)?)?;
                        if mass == 0.0 {
                            continue;
                        }
                        let mut next = self.joint_point(branch, j, mass)?;
                        next.state = mark.reset.apply(&next.state)?;
                        transport_other_orders(
                            law,
                            branch.state.mode,
                            flow,
                            &mark.label,
                            &mut next,
                        )?;
                        let mut posterior = vec![0.0; self.hidden_states];
                        posterior[j] = 1.0;
                        store_posterior(&mut next.state, &posterior)?;
                        next.accrued_wealth += mark.wealth[i][j].at(&branch.state.coordinates)?;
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
        self.condition_joint_with_evolution(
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
        )
    }
    // Keep evidence identity, duplicate handling, and authoritative event
    // conditioning common to the finite point and hybrid propagation paths.
    fn condition_joint_with_evolution<F>(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        evolve: F,
    ) -> Result<JointTransition>
    where
        F: FnOnce(f64, f64, bool) -> Result<JointTransition>,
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
            posterior.consumed.push(identity.clone());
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
                if posterior.known_mode != known_mode {
                    return Err(
                        "private evidence and canonical known inventory/order projection differ"
                            .into(),
                    );
                }
            }
            JointObservation::Other { label, .. } => {
                posterior.branches = self.joint_other_emission(law, posterior, flow, label)?;
                transition.log_likelihood += normalize_joint(posterior)?.ln();
            }
        }
        if let Some(identity) = observation.identity() {
            posterior.consumed.push(identity.clone());
        }
        posterior.known_mode = known_mode;
        compact_joint_branches(&mut posterior.branches, law.maximum_branches)?;
        self.validate_joint(law, posterior)?;
        transition.expected_wealth = joint_wealth(posterior);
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
                },
                side: *side,
                price_atoms: None,
            });
        }
        for branch in &mut posterior.branches {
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
                    },
                    side: *side,
                    price_atoms: None,
                });
            }
            branch.order_keys = order_keys;
            branch.accrued_wealth += action.wealth.at(&branch.state.coordinates)?;
            branch.state = destination;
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
    pub direct_axes: Vec<usize>,
    pub order_relative_axes: Vec<(usize, i8, usize)>,
    /// Known order edges are derived from common market coordinates and
    /// canonical/planned price anchors; physical order existence stays latent.
    pub quote_edges: Vec<JointQuoteEdgeMap>,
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
    fn axes(&self, model: &Model, state: &JointPosterior) -> Result<Vec<usize>> {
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
        for mark in &f.observations {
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
            transport_other_orders(self.law, branch.state.mode, flow, &mark.label, physical)?;
            next.known_mode = physical.state.mode;
            next.known_coordinates = physical.state.coordinates.clone();
            next.known_order_keys = physical.order_keys.clone();
            self.refresh_known_quote_edges(state, &mut next)?;
            if next.known_coordinates != next.branches[0].state.coordinates
                || next.known_coordinates != state.known_coordinates
            {
                return Ok(None);
            }
            let reward = mark.wealth[0][0].at(&branch.state.coordinates)?;
            next.branches[0].accrued_wealth += reward;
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
    /// Pending notification identifiers, quantities and ages remain sufficient
    /// state: removing them could merge economically distinct information.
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
                    let (axis, offset) = if let Some(previous_map) = self
                        .observation
                        .quote_edges
                        .iter()
                        .find(|m| m.side == map.side && m.rank == rank)
                    {
                        (previous_map.edge_axis, 0.0)
                    } else {
                        let base = self
                            .observation
                            .quote_edges
                            .iter()
                            .find(|m| m.side == map.side && m.rank == 0)
                            .ok_or("planned ladder quote lacks its first price anchor")?;
                        let gap = previous_live.iter().take(rank + 1).skip(1).try_fold(
                            0_i64,
                            |sum, (_, (_, state))| {
                                if let SideState::Order { gap_ticks, .. } = state {
                                    sum.checked_add(*gap_ticks)
                                        .ok_or("known ladder gap overflow")
                                } else {
                                    Err("known ladder order absent")
                                }
                            },
                        )?;
                        (base.edge_axis, gap as f64)
                    };
                    before.known_coordinates[map.mark_axis]
                        - f64::from(map.side) * (before.known_coordinates[axis] + offset)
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
        let mut maximum: f64 = 0.0;
        for branch in &state.branches {
            for flow in &self.model.modes[branch.state.mode].flows {
                for (i, p) in self.model.probabilities(&branch.state)?.iter().enumerate() {
                    if *p > 0.0 {
                        maximum =
                            maximum.max(self.model.joint_hazard(self.law, branch, &flow.id, i)?);
                    }
                }
            }
        }
        let duration = remaining
            .min(self.maximum_review_seconds)
            .min(self.propagation.maximum_step)
            .min(if maximum > 0.0 {
                0.5 / maximum
            } else {
                f64::INFINITY
            });
        if state.time + duration == state.time {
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
            let probabilities = self.model.probabilities(&branch.state)?;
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
                for (i, pi) in probabilities.iter().enumerate() {
                    for j in 0..self.model.hidden_states {
                        let mass = branch.mass
                            * pi
                            * nonnegative_joint(mark.kernel[i][j].at(&branch.state.coordinates)?)?;
                        if mass == 0.0 {
                            continue;
                        }
                        let mut next = self.model.joint_point(branch, j, mass)?;
                        next.state = mark.reset.apply(&next.state)?;
                        transport_other_orders(
                            self.law,
                            branch.state.mode,
                            flow,
                            &mark.label,
                            &mut next,
                        )?;
                        let mut hidden = vec![0.0; self.model.hidden_states];
                        hidden[j] = 1.0;
                        store_posterior(&mut next.state, &hidden)?;
                        next.accrued_wealth += mark.wealth[i][j].at(&branch.state.coordinates)?;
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
        if !state.branches.iter().all(|branch| {
            self.model.modes[branch.state.mode]
                .interventions
                .iter()
                .any(|impulse| impulse.id == id)
        }) {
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
            outcomes.push(qvi::SparseOutcome {
                probability,
                duration: dt,
                state: posterior,
                reward,
            });
        }
        let total: f64 = outcomes.iter().map(|o| o.probability).sum();
        if !total.is_finite() || (total - 1.0).abs() > 1e-9 {
            return Err("joint observable transition does not conserve probability".into());
        }
        Ok(qvi::SparseAction {
            id: flow.into(),
            outcomes,
            local_error: None,
        })
    }
    /// Unnormalized paths from the same positive split used by wait_action.
    /// Keep observation labels and raw mass until all latent source rows have
    /// been combined; alpha extraction consumes these paths directly.
    fn wait_action_raw(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
    ) -> Result<Vec<(String, JointPosterior)>> {
        // Lie splitting of the same K: one positive point-event step, then
        // a positive moment-matching continuous step. This finite operator has
        // no asserted continuous-domain error bound (local_error stays None).
        let point_model = self.model.joint_point_model();
        let silent = point_model.joint_silent_step(self.law, state, flow, dt)?;
        let mut raw = vec![("silent".to_string(), silent.branches)];
        for (label, mut branches) in self.predicted_emissions(state, flow)? {
            for b in &mut branches {
                b.mass *= dt;
            }
            raw.push((label, branches));
        }
        let mut outcomes = Vec::new();
        for (observation, branches) in raw {
            if branches.is_empty() {
                continue;
            }
            let mut destination = state.clone();
            destination.time += dt;
            destination.branches = branches;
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
                let source_mode = destination.known_mode;
                let f = self.model.joint_flow(
                    &State {
                        mode: source_mode,
                        coordinates: destination.known_coordinates.clone(),
                    },
                    flow,
                )?;
                let source = State {
                    mode: source_mode,
                    coordinates: destination.known_coordinates.clone(),
                };
                let mut mapped: Option<(State, Vec<Option<JointOrderBinding>>)> = None;
                for mark in f
                    .observations
                    .iter()
                    .filter(|m| observed_joint_label(&m.label) == label)
                {
                    let binding = self
                        .law
                        .other_events
                        .iter()
                        .find(|e| e.mode == source_mode && e.flow == flow && e.label == mark.label)
                        .ok_or("known command lacks slot transport")?;
                    let keys = binding
                        .destination_slots
                        .iter()
                        .map(|slot| {
                            slot.and_then(|i| {
                                destination.known_order_keys.get(i).cloned().flatten()
                            })
                        })
                        .collect::<Vec<_>>();
                    let state = mark.reset.apply(&source)?;
                    if let Some((previous, previous_keys)) = &mapped {
                        if previous.mode != state.mode
                            || previous.coordinates != state.coordinates
                            || *previous_keys != keys
                        {
                            return Err(
                                "observed command does not determine a unique canonical projection"
                                    .into(),
                            );
                        }
                    } else {
                        mapped = Some((state, keys));
                    }
                }
                let (known, keys) = mapped.ok_or("observed command absent from known catalog")?;
                destination.known_order_keys = keys;
                destination.known_mode = known.mode;
                destination.known_coordinates = known.coordinates;
            }
            self.refresh_known_quote_edges(state, &mut destination)?;
            compact_joint_branches(&mut destination.branches, self.law.maximum_branches)?;
            let axes = self.observation.axes(self.model, &destination)?;
            for (coordinates, mut posterior) in
                self.diffusion_raw_for_axes(&destination, flow, dt, &axes)?
            {
                posterior.time = state.time + dt;
                let key = serde_json::to_string(&(observation.clone(), coordinates))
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
    /// The input state has completed the point-event split and its time is the
    /// endpoint. Its continuous drift, diffusion and running wealth must not
    /// have been advanced yet. This method does not advance that clock again.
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
        let outcomes = self.diffusion_outcomes_for_axes(state, flow, dt, &axes)?;
        let mut next = state.clone();
        next.branches.clear();
        let mut mass = 0.0;
        for (weight, posterior) in outcomes {
            if observed
                .iter()
                .any(|(axis, value)| posterior.known_coordinates[*axis] != *value)
            {
                continue;
            }
            mass += weight;
            for mut branch in posterior.branches {
                branch.mass *= weight;
                next.branches.push(branch);
            }
        }
        if !mass.is_finite() || mass <= 0.0 {
            return Err(qvi::OUTSIDE_SUPPORT.into());
        }
        if mass > 1.0 + 1e-10 {
            return Err("finite joint observation probability exceeds one".into());
        }
        compact_joint_branches(&mut next.branches, self.law.maximum_branches)?;
        normalize_joint(&mut next)?;
        for (axis, value) in observed {
            next.known_coordinates[*axis] = *value;
        }
        self.refresh_known_quote_edges(state, &mut next)?;
        self.model.validate_joint(self.law, &next)?;
        Ok(JointTransition {
            expected_wealth: joint_wealth(&next),
            posterior: next,
            log_likelihood: mass.min(1.0).ln(),
            error: None,
        })
    }
    fn diffusion_outcomes_for_axes(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
        axes: &[usize],
    ) -> Result<Vec<(f64, JointPosterior)>> {
        let mut result = Vec::new();
        for (_, mut posterior) in self.diffusion_raw_for_axes(state, flow, dt, axes)? {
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
    ) -> Result<Vec<(Vec<u64>, JointPosterior)>> {
        if !dt.is_finite() || dt < 0.0 {
            return Err("invalid finite joint diffusion interval".into());
        }
        if let Some(mark) = self.mark_wealth {
            mark.validate(self.model)?;
        }
        let prefix = self.model.hidden_states - 1;
        let n = self.model.dimension;
        let mut groups: std::collections::BTreeMap<Vec<u64>, (Vec<f64>, Vec<JointBranch>)> =
            std::collections::BTreeMap::new();
        for branch in &state.branches {
            if dt == 0.0 {
                // Endpoint disintegration is the identity physical operator:
                // do not split a conditional theta group, evaluate unneeded
                // evolution coefficients, or alter wealth at zero duration.
                let observed: Vec<_> = axes
                    .iter()
                    .map(|axis| {
                        let value = branch.state.coordinates[*axis];
                        if value == 0.0 { 0.0 } else { value }
                    })
                    .collect();
                let key = observed.iter().map(|value| value.to_bits()).collect();
                groups
                    .entry(key)
                    .or_insert_with(|| (observed, Vec::new()))
                    .1
                    .push(branch.clone());
                if groups.len() > self.law.maximum_observations {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                continue;
            }
            for (hidden, probability) in self
                .model
                .probabilities(&branch.state)?
                .into_iter()
                .enumerate()
            {
                if probability == 0.0 {
                    continue;
                }
                let source = self
                    .model
                    .joint_point(branch, hidden, branch.mass * probability)?;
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
                let mut mean = source.clone();
                for axis in prefix..n {
                    mean.state.coordinates[axis] +=
                        dt * f.drift[axis].at(&source.state.coordinates)?;
                }
                mean.accrued_wealth += dt * f.wealth_rate[hidden].at(&source.state.coordinates)?;
                let mut candidates = Vec::new();
                if factors.is_empty() {
                    candidates.push(mean);
                } else {
                    let count = factors.len();
                    for factor in factors {
                        for sign in [-1.0, 1.0] {
                            let mut candidate = mean.clone();
                            candidate.mass /= 2.0 * count as f64;
                            for (coordinate, loading) in
                                candidate.state.coordinates.iter_mut().zip(&factor)
                            {
                                *coordinate += sign * (dt * count as f64).sqrt() * loading;
                            }
                            candidates.push(candidate);
                        }
                    }
                }
                for mut candidate in candidates {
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
                        candidate.accrued_wealth += inventory as f64 * change * mark.tick_lot_value;
                    }
                    self.model.probabilities(&candidate.state)?;
                    if !candidate.accrued_wealth.is_finite() {
                        return Err("nonfinite joint continuous wealth".into());
                    }
                    let observed: Vec<_> = axes
                        .iter()
                        .map(|axis| {
                            let value = candidate.state.coordinates[*axis];
                            if value == 0.0 { 0.0 } else { value }
                        })
                        .collect();
                    let key = observed.iter().map(|value| value.to_bits()).collect();
                    let entry = groups.entry(key).or_insert_with(|| (observed, Vec::new()));
                    entry.1.push(candidate);
                    if groups.len() > self.law.maximum_observations {
                        return Err(qvi::COMPUTE_DEADLINE.into());
                    }
                }
            }
        }
        let mut result = Vec::with_capacity(groups.len());
        for (key, (observed, branches)) in groups {
            let mut posterior = state.clone();
            posterior.branches = branches;
            compact_joint_branches(&mut posterior.branches, self.law.maximum_branches)?;
            for (axis, value) in axes.iter().zip(observed) {
                posterior.known_coordinates[*axis] = value;
            }
            self.refresh_known_quote_edges(state, &mut posterior)?;
            result.push((key, posterior));
        }
        Ok(result)
    }
}
impl qvi::SparseInformationModel for JointKernel<'_> {
    type State = JointPosterior;
    fn state_key(&self, time: f64, state: &JointPosterior) -> Result<(u64, Vec<u8>)> {
        Ok((time.to_bits(), self.value_state_key(state)?.into_bytes()))
    }
    fn version(&self) -> Result<String> {
        super::controller::fingerprint(&(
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
        self.observation.axes(self.model, state)?;
        for branch in &state.branches {
            if !self.model.viable(time, &branch.state, false)? {
                return Err(qvi::RISK_OUTSIDE_SUPPORT.into());
            }
        }
        Ok(())
    }
    fn terminal(&self, time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        let mut value = 0.0;
        for branch in &state.branches {
            value += branch.mass * self.model.terminal(time, &branch.state)?;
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
            if state.branches.iter().all(|branch| {
                self.model.modes[branch.state.mode]
                    .interventions
                    .iter()
                    .any(|candidate| candidate.id == impulse.id)
            }) {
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
            .known_order_keys
            .iter()
            .flatten()
            .any(|o| matches!(o.key, JointOrderIdentity::Planned { .. }))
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
                    .any(|o| matches!(o.key, JointOrderIdentity::Planned { .. }))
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
    branch.order_keys = binding
        .destination_slots
        .iter()
        .map(|slot| slot.and_then(|i| branch.order_keys.get(i).cloned().flatten()))
        .collect();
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
        .find(|o| o.key == identity)
        .ok_or_else(|| "private order absent from known state and terminal claims".into())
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
            .position(|m| m.inventory_lots == inventory && m.sides == current.sides)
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
        .ok_or("observed fill order absent from known state")?;
    let mut sides = current.sides.clone();
    let (side, state) = sides.get_mut(slot).ok_or("known fill slot missing")?;
    let SideState::Order {
        total_lots,
        filled_lots,
        pending,
        reduce_only,
        gap_ticks,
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
            gap_ticks,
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
        let mut first = true;
        for (destination, (mut state, key)) in side_slots.into_iter().zip(ordered) {
            if let SideState::Order { gap_ticks, .. } = &mut state {
                if first {
                    *gap_ticks = 0;
                    first = false;
                }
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
    fn fixture() -> (Model, JointLaw, JointPosterior, Propagation) {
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
                            gap_ticks: 0,
                        }
                    },
                )],
            })
            .collect();
        let law = JointLaw {
            lot_atoms: 1,
            catalog,
            other_events: vec![],
            interventions: vec![],
            schema: 3,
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
                mode: 0,
                flow: "wait".into(),
                label: "physical_fill".into(),
                public_label: Some("trade".into()),
                completion: None,
                fill_legs: vec![NotificationLeg {
                    slot: 0,
                    quantity_atoms: 2,
                    price_offset_atoms: 0,
                }],
                destination_slots: vec![None],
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
                0.0,
                vec![Some(key)],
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
        // The second point step sees x=8.01, rather than the initial x=8.
        let expected = (1.0 - 0.01 * 8.0) * (1.0 - 0.01 * 8.01);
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
            .find(|(key, _)| key == "[\"silent\",[]]")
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
        propagation.maximum_step = 1.0;
        let kernel = JointKernel {
            model: &model,
            law: &law,
            propagation: &propagation,
            maximum_review_seconds: 1.0,
            mark_wealth: None,
            observation: JointObservationMap {
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
        };
        let (chart, initial) = kernel.alpha_chart(&prior).unwrap();
        assert_eq!(chart.basis_len(), 2);
        let stencils = AlphaInformationModel::actions(&kernel, 0.0, 0.5, &chart).unwrap();
        assert_eq!(
            stencils.len(),
            2,
            "support maxima require distinct actual review durations"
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
            let duration = kernel.review_duration(&live, 0.5).unwrap();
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
            let sparse = kernel.selected_action(0.0, 0.5, &live, "wait").unwrap();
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
            });
        }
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
            None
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
            None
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
    fn finite_terminal_guard_requires_float_simplex_bridge() {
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
            },
        };
        let (chart, _) = kernel.alpha_chart(&prior).unwrap();
        let mass = vec![1.0; n];
        let posterior = kernel.alpha_posterior(&chart, &mass).unwrap();
        assert_eq!(
            model
                .expectation(
                    &posterior.branches[0].state,
                    &model.risk_budgets[0].terminal_loss[0]
                )
                .unwrap(),
            0.1_f64.next_up()
        );
        assert!(!AlphaInformationModel::terminal_admissible(&kernel, 0.0, &chart, &mass).unwrap());
        let mass_box = AlphaInformationModel::finite_mass_enclosure(&kernel, 0.0, &chart, &mass)
            .unwrap()
            .unwrap();
        assert_eq!(
            AlphaInformationModel::finite_terminal_admissible(&kernel, 0.0, &chart, &mass_box)
                .unwrap(),
            None
        );
        // A pure conditional theta reconstructs exact 0/1, so equality has
        // the same semantics in finite and production guards without slack.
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
    fn ioc_fixture(filled: i64, combined: f64) -> (Model, JointLaw, JointPosterior, Propagation) {
        let (mut model, mut law, mut prior, propagation) = fixture();
        let pending = OrderPending::Reduce(crate::engine::CommandStatus::Attempted);
        law.catalog[0].inventory_lots = -2;
        law.catalog[0].sides[0].1 = SideState::Order {
            total_lots: 2,
            filled_lots: 0,
            pending,
            reduce_only: true,
            gap_ticks: 0,
        };
        law.catalog[1].inventory_lots = -1;
        law.catalog[1].sides[0].1 = SideState::Order {
            total_lots: 2,
            filled_lots: 1,
            pending,
            reduce_only: true,
            gap_ticks: 0,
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
        model.modes.push(model.modes[2].clone());
        law.events[0].public_label = None;
        law.events[0].completion = Some(CommandCompletionBinding {
            source_slot: 0,
            label: if filled == 2 { "FILLED" } else { "EXPIRED" }.into(),
            arrival_policy: CompletionArrivalPolicy::AfterFillArrivals,
            rates_per_second: vec![vec![5.0]],
            fill_probability: vec![vec![combined]],
        });
        law.events[0].fill_legs = if filled == 0 {
            vec![]
        } else {
            vec![NotificationLeg {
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
        assert!(action.outcomes.iter().any(|o| o.state.known_mode == 4
            && o.state.terminal_claims[0].accounted_atoms == 0));
        assert!(action.outcomes.iter().any(|o| o.state.known_mode == 5
            && o.state.terminal_claims[0].accounted_atoms == 1));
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
                0.0,
                prior.known_order_keys.clone(),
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
    fn finite_generator_extracts_actual_rates_and_rejects_hidden_motion() {
        let (mut model, mut law, prior, propagation) = fixture();
        let map = JointObservationMap {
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
        let action = kernel.wait_action(&prior, "wait", 0.01).unwrap();
        let expected: f64 = action
            .outcomes
            .iter()
            .map(|o| o.probability * o.reward)
            .sum();
        // The actual split pays operating cash at the destination, which the
        // local defect must bound separately from transition probability.
        assert!((expected - 0.1704).abs() < 1e-12);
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
        let (mut model, law, mut prior, propagation) = fixture();
        model.dimension = 3;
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
                            .contains("canonical known inventory/order projection differ")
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
            assert_eq!(
                kernel.value_state_key(&received.posterior).unwrap(),
                kernel.value_state_key(predicted).unwrap()
            );
            assert!((received.expected_wealth - 0.5).abs() < 1e-12);
            assert_eq!(received.posterior.time, prior.time);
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
        for (probability, posterior) in outcomes {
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
                for (i, p) in self.probabilities(&branch.state)?.iter().enumerate() {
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
            let mut next = self.joint_silent_step_at(law, &posterior, flow, dt, next_time)?;
            for branch in &posterior.branches {
                let f = self.joint_flow(&branch.state, flow)?;
                for (i, probability) in self.probabilities(&branch.state)?.iter().enumerate() {
                    if *probability == 0.0 {
                        continue;
                    }
                    let source = self.joint_point(branch, i, branch.mass * probability)?;
                    let mut advanced = source.clone();
                    for axis in self.hidden_states - 1..self.dimension {
                        advanced.state.coordinates[axis] +=
                            dt * f.drift[axis].at(&source.state.coordinates)?;
                    }
                    advanced.accrued_wealth +=
                        dt * f.wealth_rate[i].at(&source.state.coordinates)?;
                    for (k, pending) in source.pending.iter().enumerate() {
                        let phases = &law.delivery.hypotheses[i];
                        if !pending.public_received && !pending.public_lost {
                            let rate = phases.public_rates[pending.phase];
                            if rate > 0.0 {
                                let mut emitted = advanced.clone();
                                emitted.mass *= dt * rate;
                                emitted.pending[k].public_lost = true;
                                next.branches.push(emitted);
                            }
                        }
                        for arrival in private_arrivals(law, pending)? {
                            let rate = arrival.rates[i];
                            if rate == 0.0 {
                                continue;
                            }
                            let mut emitted = advanced.clone();
                            emitted.mass *= dt * rate;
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
                            next.branches.push(emitted);
                        }
                    }
                    for mark in &f.observations {
                        if law.events.iter().any(|e| {
                            e.mode == source.state.mode && e.flow == flow && e.label == mark.label
                        }) {
                            continue;
                        }
                        for j in 0..self.hidden_states {
                            let rate = nonnegative_joint(
                                mark.kernel[i][j].at(&source.state.coordinates)?,
                            )?;
                            if rate == 0.0 {
                                continue;
                            }
                            let mut emitted =
                                self.joint_point(&advanced, j, source.mass * dt * rate)?;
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
                            store_posterior(&mut emitted.state, &hidden)?;
                            emitted.accrued_wealth +=
                                mark.wealth[i][j].at(&source.state.coordinates)?;
                            next.branches.push(emitted);
                        }
                    }
                }
            }
            compact_joint_branches(&mut next.branches, law.maximum_branches)?;
            let total = normalize_joint(&mut next)?;
            if (total - 1.0).abs() > 1e-10 {
                return Err("unobserved joint generator lost probability mass".into());
            }
            posterior = next;
            elapsed = next_elapsed;
        }
        if elapsed != duration || posterior.time != end {
            return Err(qvi::COMPUTE_DEADLINE.into());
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
