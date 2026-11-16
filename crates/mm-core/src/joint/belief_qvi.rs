//! Continuous posterior dynamics for a marked point-process control model.
//! Local hidden queue/execution states are integrated before maximizing.
//! Posterior probabilities are continuous coordinates; a mark updates the entire joint law.
use super::{
    control::Plan,
    controller::Identity,
    qvi::{self, Flow, InformationModel, Intervention, Jump, State},
};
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
fn validate_hawkes(value: &Affine, seen: &mut std::collections::BTreeSet<String>) -> Result<()> {
    for term in &value.nonlinear {
        match term {
            Nonlinear::Product { left, right } => {
                validate_hawkes(left, seen)?;
                validate_hawkes(right, seen)?;
            }
            Nonlinear::Quotient {
                numerator,
                denominator,
            } => {
                validate_hawkes(numerator, seen)?;
                validate_hawkes(denominator, seen)?;
            }
            Nonlinear::Hazard { features, .. } => {
                for f in features {
                    validate_hawkes(f, seen)?;
                }
            }
            Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
                validate_hawkes(field, seen)?;
            }
            Nonlinear::HawkesMark {
                parameters,
                features,
                ..
            } => {
                let key = serde_json::to_string(parameters).map_err(|e| e.to_string())?;
                if seen.insert(key) {
                    parameters.validate(0.0, 10000)?;
                }
                for f in features {
                    validate_hawkes(f, seen)?;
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
        let mut seen = std::collections::BTreeSet::new();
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
                    validate_hawkes(value, &mut seen)?;
                }
            }
            for value in mode
                .terminal
                .iter()
                .chain(mode.interventions.iter().map(|i| &i.wealth))
            {
                validate_hawkes(value, &mut seen)?;
            }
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
    /// Every operator of this model ignores the time argument (the
    /// receding-horizon clock relies on that, `qvi_runtime::Clock`).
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
    /// The close-out of `state`: the mode's resolved boundary value when it
    /// has one, else its terminal law (the release's executable wealth of
    /// closing the session at the state: cash, fees, unresolved orders and
    /// exit costs), i.e. exiting now and adding no risk afterwards. `None`
    /// where the path-risk claim at the state is not covered.
    fn exit_value(&self, _time: f64, state: &State) -> Result<Option<f64>> {
        let mode = self.modes.get(state.mode).ok_or("unknown exit mode")?;
        if self.check_terminal_risk(state).is_err() {
            return Ok(None);
        }
        let law = mode.resolved_boundary.as_ref().unwrap_or(&mode.terminal);
        self.expectation(state, law).map(Some)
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
    let mut used = std::collections::BTreeSet::new();
    for row in memory_axes {
        for (axis, beta) in row.iter().zip(&parameters.beta) {
            if *axis >= dimension || !used.insert(*axis) {
                return Err("invalid or duplicate Hawkes memory axis".into());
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
    for (label, channel, mark) in observed_marks {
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
                || event
                    .reset
                    .couplings
                    .get(*axis)
                    .is_some_and(|r| r.iter().any(|v| *v != 0.0))
            {
                return Err("Hawkes excitation cannot rescale existing memory".into());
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
            Err("no-arrival integration capacity exceeded".into())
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
