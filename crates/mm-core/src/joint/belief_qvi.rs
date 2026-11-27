//! Continuous posterior dynamics for a marked point-process control model.
//! Local hidden queue/execution states are integrated before maximizing.
//! Posterior probabilities are continuous coordinates; a mark updates the entire joint law.
use super::{
    controller::Identity,
    qvi::{self, Flow, Jump, State},
};
pub mod cme_fsp;
pub mod outcome;
mod commands;
mod continuous_receipt;
mod delivery_evidence;
mod slot_growth;
use delivery_evidence::{DeliveryPacket, PublicOwner};
pub mod enclosure;
mod evolution;
mod event_reference;
pub use event_reference::{PhysicalEventAddress, PhysicalEventReference};
mod first_arrival;
pub use first_arrival::{
    CoordinateBarrier, FirstHitClock, MarkedBoundaryEvidence, MarkedPacketDensity,
};
mod gaussian;
pub use gaussian::BranchCovariance;
mod blocks;
pub(super) mod path_risk;
pub use blocks::JointBelief;
mod posterior;
use posterior::JointBranchMeasure;
pub(crate) mod projection;
mod theta;
mod birth_clock;
pub use projection::{
    JointOperatorError, JointSupportProjection, MarkedWealthCorrection, PropagationRoute,
};
mod unnotified;
pub use theta::ThetaMeasure;
use theta::positive_product;
pub use unnotified::UnnotifiedPublic;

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
        parameters: super::shared::Shared<super::hawkes::Parameters>,
        features: Vec<Affine>,
        memory_axes: Vec<Vec<usize>>,
        channel: usize,
        mark: Option<super::hawkes::Mark>,
        context: super::hawkes::MarkContext,
        /// The state-independent part of this term, computed once.
        #[serde(skip)]
        cache: HawkesMarkCache,
    },
}
/// Mark support and mark probability of one `HawkesMark` term under its own
/// context. Neither depends on the state, yet a hazard row is evaluated for
/// every successor of every visited branch; each evaluation used to repeat
/// the bounded mark mass of every channel twice. The cache is bound to the
/// parameter allocation it was computed from and is never serialized, so it
/// changes no value, error or model identity.
#[derive(Debug, Clone, Default)]
pub struct HawkesMarkCache(
    std::sync::OnceLock<(
        super::shared::Shared<super::hawkes::Parameters>,
        Result<Vec<bool>>,
        Result<f64>,
    )>,
);
impl HawkesMarkCache {
    fn get(
        &self,
        parameters: &super::shared::Shared<super::hawkes::Parameters>,
        channel: usize,
        mark: Option<&super::hawkes::Mark>,
        context: &super::hawkes::MarkContext,
    ) -> (Result<Vec<bool>>, Result<f64>) {
        let compute = || {
            (
                context.enabled(parameters),
                match mark {
                    Some(mark) => context
                        .log_probability(parameters, channel, mark)
                        .map(f64::exp),
                    None => Ok(1.0),
                },
            )
        };
        let (bound, enabled, probability) = self.0.get_or_init(|| {
            let (enabled, probability) = compute();
            (parameters.clone(), enabled, probability)
        });
        if bound.same(parameters) {
            (enabled.clone(), probability.clone())
        } else {
            compute()
        }
    }
}
impl Affine {
    /// Every Hawkes parameter set under this field, however nested.
    fn hawkes_parameters_mut<'a>(
        &'a mut self,
        out: &mut Vec<&'a mut super::shared::Shared<super::hawkes::Parameters>>,
    ) {
        for term in &mut self.nonlinear {
            match term {
                Nonlinear::Product { left, right } => {
                    left.hawkes_parameters_mut(out);
                    right.hawkes_parameters_mut(out);
                }
                Nonlinear::Quotient {
                    numerator,
                    denominator,
                } => {
                    numerator.hawkes_parameters_mut(out);
                    denominator.hawkes_parameters_mut(out);
                }
                Nonlinear::Queue { .. } => {}
                Nonlinear::Hazard { features, .. } => {
                    for feature in features {
                        feature.hawkes_parameters_mut(out);
                    }
                }
                Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
                    field.hawkes_parameters_mut(out);
                }
                Nonlinear::HawkesMark {
                    parameters,
                    features,
                    cache,
                    ..
                } => {
                    *cache = HawkesMarkCache::default();
                    out.push(parameters);
                    for feature in features {
                        feature.hawkes_parameters_mut(out);
                    }
                }
            }
        }
    }
    /// Uncoupled affine slope, including zero for a constant field.
    pub(super) fn own_axis_slope(&self, axis: usize) -> Option<f64> {
        let slope = *self.coefficients.get(axis)?;
        (self.nonlinear.is_empty()
            && self
                .coefficients
                .iter()
                .enumerate()
                .all(|(a, c)| a == axis || *c == 0.0))
        .then_some(slope)
    }
    /// Increment of coordinate `axis` over `dt` under this drift field. A
    /// drift that is affine in its own axis only, x' = b + c·x (Hawkes memory
    /// decay, a self-reverting covariate), is integrated exactly:
    /// Δx = (b + c·x)·expm1(c·dt)/c. Explicit Euler would multiply x by
    /// 1 + c·dt, which for Hawkes β·dt > 1 turns a memory negative (Tokyo
    /// 2026-11-18: β ≈ 333/s, dt = 0.01 s). Any other drift keeps the
    /// first-order step dt·f(x); its discretisation error stays Unknown.
    pub fn flow_increment(&self, axis: usize, x: &[f64], dt: f64) -> Result<f64> {
        let rate = self.at(x)?;
        let increment = if let Some(own) = self.own_axis_slope(axis).filter(|c| *c != 0.0) {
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
                    cache,
                } => {
                    // Parameters are validated once with the model
                    // (`Model::validate`), not on every evaluation.
                    if memory_axes.len() != parameters.channels.len()
                        || memory_axes.iter().any(|r| r.len() != parameters.beta.len())
                    {
                        return Err("Hawkes coordinate map dimension mismatch".into());
                    }
                    let memory = memory_axes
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
                        .collect::<Result<Vec<Vec<f64>>>>()?;
                    let features = features
                        .iter()
                        .map(|f| f.at(x))
                        .collect::<Result<Vec<_>>>()?;
                    let (enabled, probability) =
                        cache.get(parameters, *channel, mark.as_ref(), context);
                    let enabled = enabled?;
                    let rate = super::hawkes::public_channel_rate(parameters, memory, features, *channel)?;
                    let probability = probability?;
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
    /// The one form of an identical map: an axis copied from itself by its
    /// coupling row (scale 0, coefficient 1 on itself) becomes scale 1
    /// without a row, and a map with no remaining coupling holds none. The
    /// image of every point is the same; producers and the validators that
    /// recompute a reset use this form, so they compare equal.
    pub fn canonical(mut self) -> Self {
        let d = self.scale.len();
        if self.couplings.len() != d {
            return self;
        }
        for (i, row) in self.couplings.iter_mut().enumerate() {
            if self.scale[i] == 0.0
                && row.len() == d
                && row[i] == 1.0
                && row.iter().enumerate().all(|(j, v)| j == i || *v == 0.0)
            {
                self.scale[i] = 1.0;
                row[i] = 0.0;
            }
        }
        if self.couplings.iter().all(|row| row.iter().all(|v| *v == 0.0)) {
            self.couplings = vec![];
        }
        self
    }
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
    /// Held once per distinct kernel of the model (`Model::share_repeated`).
    pub kernel: super::shared::Shared<Vec<Vec<Affine>>>,
    /// Wealth on the SAME i→j transition, integrated under its conditional law.
    /// Held once per distinct matrix, like `kernel`: most marks carry none.
    pub wealth: super::shared::Shared<Vec<Vec<Affine>>>,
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
    /// Stable execution coordinate shared by different market regimes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_coordinate_sha256: Option<String>,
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
            || self.execution_coordinate_sha256.as_ref().is_some_and(|key| !hash(key))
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
    /// One entry per posterior mass. Empty is observation-only and
    /// cannot qualify a risk-increasing action as BeliefReady.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hypotheses: Vec<HiddenHypothesis>,
    /// First hidden_states-1 coordinates are p_i; the last mass is 1−Σp_i.
    pub dimension: usize,
    pub modes: Vec<super::shared::Shared<Mode>>,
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
    /// Every flow decays each Hawkes memory coordinate under the beta of
    /// the intensity basis that reads it, with no other drift or noise.
    fn check_memory_dynamics(
        &self,
        axes: &std::collections::BTreeMap<usize, (usize, f64, super::hawkes::EventKind, f64)>,
    ) -> Result<()> {
        for mode in &self.modes {
            for flow in &mode.flows {
                for (axis, (_, beta, _, _)) in axes {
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
        Ok(())
    }
    /// The Hawkes law of the model's physical rows: the parameter set of
    /// the first Hawkes term of any observation kernel. The release builder
    /// puts one physical law in every such row.
    pub fn physical_hawkes(&self) -> Option<&super::hawkes::Parameters> {
        self.physical_hawkes_shared().map(|law| &**law)
    }
    pub fn physical_hawkes_shared(&self) -> Option<&super::shared::Shared<super::hawkes::Parameters>> {
        self.modes
            .iter()
            .flat_map(|mode| &mode.flows)
            .flat_map(|flow| &flow.observations)
            .flat_map(|observation| observation.kernel.iter().flatten())
            .flat_map(|row| &row.nonlinear)
            .find_map(|term| match term {
                Nonlinear::HawkesMark { parameters, .. } => Some(parameters),
                _ => None,
            })
    }
    /// Identity of the Hawkes parameters in all physical observation kernels.
    /// A single component qualification cannot cover different parameter sets.
    pub fn physical_hawkes_identity(&self) -> Result<Option<String>> {
        let mut bindings = HawkesBindings::default();
        for mode in &self.modes {
            for flow in &mode.flows {
                for observation in flow.observations.iter()
                    .chain(flow.scheduled.iter().flat_map(|scheduled| &scheduled.observations))
                {
                    for field in observation.kernel.iter().flatten() {
                        validate_hawkes(field, &mut bindings)?;
                    }
                }
            }
        }
        if bindings.seen.len() > 1 {
            return Err("physical observation kernels use multiple Hawkes parameter sets".into());
        }
        bindings.seen.into_iter().next().map(|encoded| {
            let parameters: super::hawkes::Parameters =
                serde_json::from_str(&encoded).map_err(|e| e.to_string())?;
            super::controller::fingerprint(&parameters)
        }).transpose()
    }
    /// Holds every distinct observation kernel, and every distinct Hawkes
    /// parameter set inside them, once. A compiled model repeats a few
    /// kernels over thousands of observations; after this they are one
    /// allocation each. Nothing a reader, a validation or the model's
    /// identity sees changes: equal values are equal serialized bytes.
    pub fn share_repeated(&mut self) -> Result<()> {
        let mut parameters = super::shared::Interner::new();
        let mut kernels = super::shared::Interner::new();
        let mut wealth = super::shared::Interner::new();
        for mode in &mut self.modes {
            for flow in &mut mode.flows {
                let scheduled = flow
                    .scheduled
                    .iter_mut()
                    .flat_map(|law| law.observations.iter_mut());
                for observation in flow.observations.iter_mut().chain(scheduled) {
                    wealth.intern(&mut observation.wealth)?;
                    let key = super::shared::Interner::key(&*observation.kernel)?;
                    if let Some(first) = kernels.first(&key) {
                        observation.kernel = first;
                        continue;
                    }
                    // First of its kind: its parameter sets are shared with
                    // those of the kernels before it, then it is registered.
                    let mut found = Vec::new();
                    for row in observation.kernel.iter_mut().flatten() {
                        row.hawkes_parameters_mut(&mut found);
                    }
                    for shared in found {
                        parameters.intern(shared)?;
                    }
                    kernels.register(key, &observation.kernel);
                }
            }
        }
        Ok(())
    }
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
        self.validate_modes(0..self.modes.len())
    }
    /// `validate` with the per-mode checks restricted to `modes`: the
    /// model-wide checks always run.
    pub(crate) fn validate_modes(&self, modes: impl IntoIterator<Item = usize>) -> Result<()> {
        self.identity.validate()?;
        let mut bindings = HawkesBindings::default();
        for mode in modes.into_iter().map(|m| self.modes.get(m).ok_or_else(|| "validated mode outside the model".to_string())).collect::<Result<Vec<_>>>()? {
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
                // Rows of this model that read the hypothesis' memory
                // coordinates must use its basis. A model whose physical
                // intensities live in its law's parametric FIFO
                // (`JointLaw::fifo`) has no such row: the law checks the
                // basis against those rates (`JointLaw::validate_scoped`).
                if !hypothesis.memory_axes.is_empty()
                    && bindings
                        .bases
                        .get(&hypothesis.memory_axes)
                        .is_some_and(|basis| basis != &hypothesis.memory_basis_sha256)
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
        self.check_memory_dynamics(&bindings.axes)?;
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
        let changes_execution_coordinate = |kernel: &[Vec<Affine>]| {
            kernel.iter().enumerate().any(|(from, row)| {
                row.iter().enumerate().any(|(to, rate)| {
                    let coordinate = |index: usize| {
                        self.hypotheses.get(index).and_then(|h| h.execution_coordinate_sha256.as_ref())
                    };
                    coordinate(from) != coordinate(to)
                        && (rate.intercept != 0.0
                            || rate.coefficients.iter().any(|&value| value != 0.0)
                            || !rate.nonlinear.is_empty())
                })
            })
        };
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
                if changes_execution_coordinate(&flow.hidden_rates) {
                    return Err("hidden transition changes a stable execution coordinate".into());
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
                    if changes_execution_coordinate(&mark.kernel) {
                        return Err("marked transition changes a stable execution coordinate".into());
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
}
impl Model {
    pub(crate) fn version(&self) -> Result<String> {
        self.validate()?;
        super::controller::fingerprint(self)
    }
    pub(crate) fn intervention_rank(&self, state: &State) -> Result<u64> {
        Ok(self
            .modes
            .get(state.mode)
            .ok_or("unknown resource mode")?
            .resource_rank)
    }
    pub(crate) fn flows(&self, _time: f64, state: &State) -> Result<Vec<Flow>> {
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
        let strength = c.excitation_strength(mark.quantity)?;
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
        trade: crate::facts::PublicTrade,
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
    /// One exchange funding settlement. The signed cash amount per lot is
    /// `mark * rate * tick_lot_value`, and each physical branch books
    /// `-q * M * F` exactly once at this absolute event time.
    Funding {
        identity: ObservationIdentity,
        settlement_id: String,
        cash_per_lot: f64,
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
            | Self::Reconciliation { identity, .. }
            | Self::Funding { identity, .. } => Some(identity),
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

/// Where a law's numbers come from (docs/PARAMETER_PROVENANCE.md): a fit
/// on real data, named by its evidence, or an explicit uncertainty that
/// the available evidence does not identify. A NotIdentified law is used
/// to value (its numbers are a stated prior domain), but it qualifies no
/// risk-increasing action: the readiness certificate blocks new risk on
/// a release that values with one (`Artifact::unidentified_laws`). A
/// placeholder hash is neither and is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum LawProvenance {
    Fitted { evidence_sha256: String },
    NotIdentified { reason: String },
}
impl LawProvenance {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Fitted { evidence_sha256 } => {
                if evidence_sha256.len() != 64
                    || !evidence_sha256.bytes().all(|b| b.is_ascii_hexdigit())
                    || evidence_sha256.bytes().all(|b| b == b'0')
                {
                    return Err("a fitted law must name its real evidence (a placeholder hash is not evidence)".into());
                }
            }
            Self::NotIdentified { reason } => {
                if reason.trim().is_empty() {
                    return Err("a NotIdentified law must state why".into());
                }
            }
        }
        Ok(())
    }
    pub fn identified(&self) -> bool {
        matches!(self, Self::Fitted { .. })
    }
}
/// Explicit phase transport. These parameters must be identified jointly with
/// the physical-event law; no deadline or public-only fit implies this law.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationLaw {
    pub provenance: LawProvenance,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CommandCompletionKind {
    Reduce,
    AmendCancelled,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
/// Mark interval selected at physical jump time. The source row has already
/// integrated its mass; a delayed exact quantity uses the conditional PMF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepQuantity {
    pub channel: usize,
    pub side: i8,
    pub lower: i64,
    pub upper: Option<i64>,
}
impl SweepQuantity {
    fn matching_quantity(self, law: &JointLaw, trade: &crate::facts::PublicTrade) -> Option<i64> {
        if trade.side != self.side || trade.quantity % law.lot_atoms != 0 {
            return None;
        }
        let q = trade.quantity / law.lot_atoms;
        (q >= self.lower && self.upper.is_none_or(|hi| q <= hi)).then_some(q)
    }
    fn likelihood(self, law: &JointLaw, trade: &crate::facts::PublicTrade) -> Result<f64> {
        let Some(q) = self.matching_quantity(law, trade) else {
            return Ok(0.0);
        };
        self.conditional_mass(law, q, Some(q))
    }
    fn likelihood_enclosure(
        self,
        law: &JointLaw,
        trade: &crate::facts::PublicTrade,
    ) -> Result<qvi::cell_enclosure::Interval> {
        use qvi::cell_enclosure::Interval as I;
        let Some(q) = self.matching_quantity(law, trade) else {
            return Ok(I::point(0.0));
        };
        if self.upper == Some(self.lower) {
            return Ok(I::point(1.0));
        }
        let marks = law
            .sweep_marks
            .get(self.channel)
            .ok_or("missing physical sweep law")?;
        let mut p = marks
            .quantity_mass_enclosure(0, q, Some(q))?
            .div_positive(marks.quantity_mass_enclosure(0, self.lower, self.upper)?)?;
        p.lower = p.lower.max(0.0);
        p.upper = p.upper.min(1.0);
        p.validate()?;
        Ok(p)
    }
    fn conditional_mass(self, law: &JointLaw, lo: i64, hi: Option<i64>) -> Result<f64> {
        if lo == self.lower && hi == self.upper {
            return Ok(1.0);
        }
        let marks = law
            .sweep_marks
            .get(self.channel)
            .ok_or("missing physical sweep law")?;
        // A sub-cell deep in the tail can be below the f64 range while the
        // released interval is not; it is a zero row the caller drops.
        let point = marks.quantity_interval_mass_below_range(0, lo, hi)?;
        let total = marks.quantity_interval_mass(0, self.lower, self.upper)?;
        if total <= 0.0 {
            return Err("empty released sweep interval".into());
        }
        Ok((point / total).min(1.0))
    }
}
/// References the physical K, wealth and reset rather than creating another
/// independent fill law. Slot transport preserves stable order identities.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalEventBinding {
    #[serde(deserialize_with = "required_joint_option")]
    pub sweep: Option<SweepQuantity>,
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
pub const JOINT_LAW_SCHEMA: u32 = 9;
/// Relative bound between a committed sweep mass and its evaluation on the
/// validating platform: the rounding of three elementary functions and a few
/// products is a handful of units in the last place (about 1e-15); no other
/// interval of a mark law has a mass this close.
pub const SWEEP_MASS_ENVELOPE: f64 = 1e-12;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointLaw {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fifo: Option<super::market::FifoParameters>,
    /// Maximum absolute error of one sweep memory increment, per basis (1/s).
    pub maximum_sweep_jump_error: f64,
    pub sweep_marks: Vec<super::hawkes::MarkLaw>,
    /// Scale of the physical Hawkes intensity under each hidden hypothesis
    /// (a market activity regime): a sweep row out of hypothesis i carries
    /// its quantity mass times `intensity_scales[i]`. Empty: every
    /// hypothesis runs the fitted law itself (scale 1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intensity_scales: Vec<f64>,
    /// The quantity mass of each event's sweep interval as the build
    /// computed it, parallel to `events` (0 for an event without a sweep).
    /// The geometric tail of that mass goes through `ln_1p`, `exp` and
    /// `exp_m1`, which are not correctly rounded and differ in the last
    /// place between platforms. The release therefore commits to the value:
    /// a sweep row's weight must equal the committed mass times the
    /// hypothesis scale exactly (one IEEE multiplication, the same
    /// everywhere), and the committed mass must agree with this platform's
    /// own evaluation within [`SWEEP_MASS_ENVELOPE`]. Empty: a law built
    /// before the commitment, checked against this platform's evaluation
    /// alone, as it was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sweep_masses: Vec<f64>,
    #[serde(deserialize_with = "required_joint_option")]
    pub path_risk: Option<crate::risk::PathRiskContract>,
    pub lot_atoms: i64,
    /// Observed conservative request units. Every locally prepared command
    /// consumes a unit in both the known state and the hidden branches.
    #[serde(deserialize_with = "required_joint_option")]
    pub request_headroom_axis: Option<usize>,
    pub catalog: Vec<super::parametric::CatalogMode>,
    /// Catalog addresses of execution states that a compiled row reaches
    /// but whose own rows were not compiled (ascending). A frontier row
    /// carries the continuous dynamics only, so no transition out of it is
    /// modeled: a posterior with mass there is outside the materialized
    /// support, and a solver must close it with a certified enclosure or
    /// refuse. Empty: every catalog state is compiled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frontier: Vec<usize>,
    pub other_events: imbl::Vector<JointOtherBinding>,
    pub interventions: imbl::Vector<JointInterventionBinding>,
    pub schema: u32,
    pub maximum_branches: usize,
    pub maximum_pending: usize,
    pub maximum_observations: usize,
    pub delivery: NotificationLaw,
    pub events: imbl::Vector<PhysicalEventBinding>,
    pub command_activations: imbl::Vector<CommandActivationBinding>,
    pub local_execution: imbl::Vector<JointLocalExecutionBinding>,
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
    point_rows: std::sync::Mutex<std::collections::HashMap<(usize, String), std::sync::Arc<commands::FifoRows>>>,
    /// Address of the model this law instance was fully validated against.
    validated: std::sync::OnceLock<usize>,
    /// Look up the rows of one validated execution state.
    rows: std::sync::OnceLock<JointRowIndex>,
    /// Anonymous public labels in the immutable receipt contract.
    anonymous_public_labels:
        std::sync::OnceLock<std::collections::BTreeSet<(String, Option<SweepQuantity>)>>,
    /// Per flow: the bounded diffusing axes and their supports, when every
    /// mode's variance field on the axis is the same function of that axis
    /// alone (computed once, not on the propagation's hot path).
    bounded_supports:
        std::sync::Mutex<std::collections::BTreeMap<String, Option<Vec<(usize, f64, f64)>>>>,
    /// (model address, whether any flow of the model can diffuse).
    potential_diffusion: std::sync::OnceLock<(usize, bool)>,
    /// Frontier states a filter or solver step of this law reached and was
    /// refused at (`FRONTIER_SUPPORT`): the rows the owner compiles next
    /// (`Artifact::extend_frontier`). A record of demand, never a value.
    frontier_demand: std::sync::Mutex<std::collections::BTreeSet<usize>>,
    /// Per public FIFO channel and receipt bin: the pooled mark statistics
    /// of the whole bin (`PooledRun`), or None where its cells are not one
    /// contiguous run. Used when no own order rests on the swept side.
    pooled_bins: std::sync::OnceLock<Vec<Vec<Option<PooledRun>>>>,
}
/// Mark statistics of a contiguous run of public sweep cells: its interval,
/// mark probability, the midpoint `g_bar` of the enclosure of the
/// conditional mean of g over it, and an upper bound on E|g - g_bar|.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PooledRun {
    lower: i64,
    upper: Option<i64>,
    probability: f64,
    g_bar: f64,
    deviation: f64,
}
impl PooledRun {
    /// From the run's pieces (lower, upper, probability), in order.
    fn of(source: &super::hawkes::Channel, pieces: &[(i64, Option<i64>, f64)]) -> Result<Self> {
        let (Some(first), Some(last)) = (pieces.first(), pieces.last()) else {
            return Err("empty pooled public sweep run".into());
        };
        let mut probability = 0.0;
        let mut low = 0.0;
        let mut high = 0.0;
        let mut enclosures = Vec::with_capacity(pieces.len());
        for &(lo, hi, p) in pieces {
            let g = source.excitation_interval(lo, hi, 1.0)?;
            probability += p;
            low += p * g.lower;
            high += p * g.upper;
            enclosures.push((p, g));
        }
        if !(probability > 0.0) || !probability.is_finite() {
            return Err("pooled public sweep has no mass".into());
        }
        let g_bar = 0.5 * (low / probability + high / probability);
        if !(g_bar > 0.0 && g_bar <= 1.0) {
            return Err("pooled public sweep mean excitation outside (0, 1]".into());
        }
        let deviation = enclosures.iter()
            .map(|(p, g)| p * (g_bar - g.lower).abs().max((g.upper - g_bar).abs()))
            .sum::<f64>() / probability;
        Ok(Self { lower: first.0, upper: last.1, probability, g_bar, deviation })
    }
}
impl JointLaw {
    fn pooled_bins(&self, params: &super::market::FifoParameters) -> Result<&Vec<Vec<Option<PooledRun>>>> {
        if let Some(bins) = self.cache.pooled_bins.get() {
            return Ok(bins);
        }
        let mut channels = Vec::with_capacity(params.cells.len());
        for (channel, bins) in params.cells.iter().enumerate() {
            let field = params.rates.get(channel).ok_or("public FIFO channel absent")?;
            let [Nonlinear::HawkesMark { parameters, .. }] = field.nonlinear.as_slice() else {
                return Err("public FIFO intensity has no Hawkes source".into());
            };
            let source = parameters.channels.get(channel).ok_or("FIFO source absent")?;
            let mut runs = Vec::with_capacity(bins.len());
            for cells in bins {
                let contiguous = cells.windows(2).all(|w| w[0].upper.and_then(|hi| hi.checked_add(1)) == Some(w[1].lower));
                let pieces: Vec<_> = cells.iter().map(|c| (c.lower, c.upper, c.probability)).collect();
                runs.push(if contiguous && !pieces.is_empty() { Some(PooledRun::of(source, &pieces)?) } else { None });
            }
            channels.push(runs);
        }
        let _ = self.cache.pooled_bins.set(channels);
        self.cache.pooled_bins.get().ok_or_else(|| "pooled bin cache absent".into())
    }
    /// Takes the frontier states reached since the last call, ascending.
    /// Takes the frontier states reached since the last call, ascending.
    pub fn take_frontier_demand(&self) -> Vec<usize> {
        let mut demand = self.cache.frontier_demand.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *demand).into_iter().filter(|&m| self.is_frontier(m)).collect()
    }
    fn record_frontier_demand(&self, modes: &[usize]) {
        self.cache
            .frontier_demand
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(modes.iter().copied());
    }
    /// Whether some flow of `model` has a non-constant-zero variance or a
    /// loaded common factor: an immutable property of the installed model.
    pub(super) fn has_potential_diffusion(&self, model: &Model) -> bool {
        let address = model as *const Model as usize;
        if let Some(&(cached, value)) = self.cache.potential_diffusion.get()
            && cached == address
        {
            return value;
        }
        let dim = model.dimension;
        let constant = |field: &Affine| {
            (field.coefficients.len() == dim
                && field.coefficients.iter().all(|c| *c == 0.0)
                && field.nonlinear.is_empty())
            .then_some(field.intercept)
        };
        let value = model.modes.iter().flat_map(|m| &m.flows).any(|f| {
            f.variance.iter().any(|v| constant(v) != Some(0.0))
                || f.factors.iter().any(|factor| match constant(&factor.variance) {
                    Some(0.0) => false,
                    Some(v) if v > 0.0 => {
                        factor.loadings.len() != dim || factor.loadings.iter().any(|l| *l != 0.0)
                    }
                    _ => true,
                })
        });
        let _ = self.cache.potential_diffusion.set((address, value));
        value
    }
}
/// A compact secondary index. Entries retain wire ordinals for persisted
/// notifications and preserve each source's original joint row order.
#[derive(Debug)]
struct RowIndex<K>(Vec<(K, usize)>);

impl<K: Copy + Ord> RowIndex<K> {
    fn from_keys(keys: impl Iterator<Item = K>) -> Self {
        let mut entries = keys.enumerate().map(|(i, key)| (key, i)).collect::<Vec<_>>();
        entries.sort_unstable();
        Self(entries)
    }

    fn get(&self, key: K) -> &[(K, usize)] {
        let start = self.0.partition_point(|&(entry, _)| entry < key);
        let rows = &self.0[start..];
        &rows[..rows.partition_point(|&(entry, _)| entry == key)]
    }
}

#[derive(Debug)]
pub(super) struct JointRowIndex {
    /// (mode, flow, label) → index of its physical event row: the lookup a
    /// guard check and a hazard sum make once per row and branch (a linear
    /// scan over the mode's rows made both quadratic in the row count).
    event_rows: std::collections::HashMap<usize, std::collections::HashMap<String, std::collections::HashMap<String, usize>>>,
    events: RowIndex<usize>,
    receipts: RowIndex<usize>,
    interventions: RowIndex<usize>,
    activations: RowIndex<usize>,
    local: RowIndex<usize>,
    structure: RowIndex<u64>,
    event_addresses: event_reference::AddressCache,
    /// Row counts of the law the index was built from (`JointLaw::row_counts`).
    counts: [usize; 6],
}

fn execution_state_hash(
    inventory: i64,
    sides: &[(i8, super::parametric::SideState)],
    commands: &[super::parametric::CatalogCommand],
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (inventory, sides, commands).hash(&mut hasher);
    hasher.finish()
}

impl JointRowIndex {
    fn new(law: &JointLaw) -> Self {
        let mut event_rows: std::collections::HashMap<usize, std::collections::HashMap<String, std::collections::HashMap<String, usize>>> =
            std::collections::HashMap::new();
        for (index, row) in law.events.iter().enumerate() {
            // The first row of a (mode, flow, label) is the one a scan finds.
            event_rows
                .entry(row.mode)
                .or_default()
                .entry(row.flow.clone())
                .or_default()
                .entry(row.label.clone())
                .or_insert(index);
        }
        Self {
            event_rows,
            events: RowIndex::from_keys(law.events.iter().map(|row| row.mode)),
            receipts: RowIndex::from_keys(law.other_events.iter().map(|row| row.mode)),
            interventions: RowIndex::from_keys(law.interventions.iter().map(|row| row.mode)),
            activations: RowIndex::from_keys(law.command_activations.iter().map(|row| row.mode)),
            local: RowIndex::from_keys(law.local_execution.iter().map(|row| row.mode)),
            structure: RowIndex::from_keys(law.catalog.iter().map(|row| {
                execution_state_hash(row.inventory_lots, &row.sides, &row.commands)
            })),
            event_addresses: event_reference::AddressCache::new(law),
            counts: law.row_counts(),
        }
    }
}

impl Clone for JointLawCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointOtherBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_receipt: Option<CommandReceipt>,
    pub mode: usize,
    pub flow: String,
    pub label: String,
    pub destination_slots: Vec<Option<usize>>,
    pub destination_commands: Vec<Option<usize>>,
    pub effect_guard: Vec<(usize, CommandEffect)>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandReceipt {
    Confirmed(usize),
    Rejected(usize),
}

impl CommandReceipt {
    fn apply(self, transport: &mut super::parametric::CatalogTransport) -> Result<()> {
        let index = match self { Self::Confirmed(i) | Self::Rejected(i) => i };
        let command = transport.state.commands.get(index).ok_or("receipt command absent")?;
        if !matches!(command.status, crate::engine::CommandStatus::Attempted | crate::engine::CommandStatus::Unknown) {
            return Err("receipt names an unsent command".into());
        }
        match self {
            Self::Confirmed(i) => transport.confirm(i),
            Self::Rejected(i) => transport.reject(i),
        }
    }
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
        action: std::sync::Arc<str>,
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
    /// The resting order whose frozen price is the coordinate `price_axis`
    /// lies between `lower_ticks` and `upper_ticks` (None: unbounded) price
    /// levels behind its own side's best quote `best_axis`. An aggressor
    /// trade reaches such an order only after the market volume resting at
    /// the better levels: the physical sweep rows of each distance cell carry
    /// that volume ahead, and exactly one cell's rows are enabled at a state.
    /// An order at or inside the touch is zero levels behind.
    OrderBehindTouch {
        price_axis: usize,
        best_axis: usize,
        side: i8,
        lower_ticks: i64,
        upper_ticks: Option<i64>,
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

pub(super) fn command_activations<'a>(
    mode: usize,
    sides: &'a [(i8, super::parametric::SideState)],
    commands: &'a [super::parametric::CatalogCommand],
    normal: &'a [f64],
    amend: &'a [f64],
    touch: [usize; 2],
) -> impl Iterator<Item = CommandActivationBinding> + 'a {
    use super::parametric::{CatalogCommandAction, CatalogOrderRef, SideState};
    use crate::engine::CommandStatus;
    commands.iter().enumerate().filter_map(move |(index, descriptor)| {
                if !matches!(descriptor.status, CommandStatus::Attempted | CommandStatus::Unknown) {
                    return None;
                }
                let mut price_guard = Vec::new();
                let rates = match descriptor.action.order() {
                    CatalogOrderRef::Absent { .. } => vec![0.0; normal.len()],
                    CatalogOrderRef::Active { side, index: rank } => match &descriptor.action {
                        CatalogCommandAction::Amend { total_lots, .. } => {
                            let order = sides.iter().filter(|(s, state)| s == side && matches!(state, SideState::Order { .. })).nth(*rank);
                            if matches!(order, Some((_, SideState::Order { filled_lots, .. })) if total_lots > filled_lots) {
                                price_guard.push(JointPriceGuard::CommandCrossesBook {
                                    command: index, best_bid_axis: touch[1],
                                    best_ask_axis: touch[0], crosses: false,
                                });
                                amend.to_vec()
                            } else {
                                vec![0.0; normal.len()]
                            }
                        }
                        _ => normal.to_vec(),
                    },
                };
                Some(CommandActivationBinding { mode, command: index, rates_per_theta: rates, price_guard })
            })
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
        action: std::sync::Arc<str>,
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingNotification {
    pub event: PhysicalEventReference,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<std::sync::Arc<super::parametric::CatalogState>>,
    /// Physical inventory carried by this branch, in exchange quantity atoms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_atoms: Option<i64>,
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
    /// Conditional first moment of additive accrued wealth. When
    /// `wealth_is_mean` is true, nonlinear historical-wealth payoffs require
    /// a richer conditional distribution.
    pub accrued_wealth: f64,
    pub wealth_is_mean: bool,
    /// Outward enclosure of the represented conditional reward mean.
    /// Model and time-discretization errors are tracked separately.
    pub accrued_wealth_bounds: qvi::cell_enclosure::Interval,
    /// Conditional covariance of the linear-Gaussian coordinates, whose
    /// conditional mean is in `state.coordinates` (`gaussian`). None: every
    /// coordinate is a point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covariance: Option<BranchCovariance>,
    /// Conditional binomial cohorts, ordered by label, sweep mark and presence probability.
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
    pub(crate) fn load_execution(&mut self, law: &JointLaw) -> Result<()> {
        let mode = law.catalog.get(self.state.mode).ok_or("physical execution mode absent")?;
        self.execution = Some(std::sync::Arc::new(super::parametric::catalog_mode_state(mode)));
        Ok(())
    }

    fn execution_transport(&self, law: &JointLaw) -> Result<super::parametric::CatalogTransport> {
        match &self.execution {
            Some(state) => Ok(super::parametric::CatalogTransport::from_state(state.as_ref().clone())),
            None => Ok(super::parametric::CatalogTransport::from_mode(
                law.catalog.get(self.state.mode).ok_or("physical execution mode absent")?
            )),
        }
    }

    fn orders_and_commands<'a>(&'a self, law: &'a JointLaw) -> Result<(&'a [(i8, super::parametric::SideState)], &'a [super::parametric::CatalogCommand])> {
        if let Some(state) = &self.execution {
            return Ok((&state.sides, &state.commands));
        }
        let mode = law.catalog.get(self.state.mode).ok_or("physical execution mode absent")?;
        Ok((&mode.sides, &mode.commands))
    }

    pub(crate) fn physical_quantity(&self, law: &JointLaw) -> Result<i64> {
        match self.inventory_atoms {
            Some(atoms) => Ok(atoms),
            None => path_risk::quantity(law, self.state.mode),
        }
    }

    pub(crate) fn inventory_lots(&self, law: &JointLaw) -> Result<i64> {
        let atoms = self.physical_quantity(law)?;
        if law.lot_atoms <= 0 || atoms % law.lot_atoms != 0 {
            return Err("branch inventory is not a whole number of lots".into());
        }
        Ok(atoms / law.lot_atoms)
    }

    pub(super) fn reset_accrued_wealth(&mut self) {
        self.accrued_wealth = 0.0;
        self.accrued_wealth_bounds = qvi::cell_enclosure::Interval::point(0.0);
        self.wealth_is_mean = false;
    }

    pub(crate) fn add_accrued_wealth(&mut self, delta: f64) -> Result<()> {
        use qvi::cell_enclosure::Interval;
        let bounds = if self.accrued_wealth_bounds == Interval::point(self.accrued_wealth)
            && let Some(exact) = first_arrival::exact_sum(self.accrued_wealth, delta)
        {
            Interval::point(exact)
        } else {
            self.accrued_wealth_bounds.add(Interval::point(delta))?
        };
        let mean = self.accrued_wealth + delta;
        if !mean.is_finite() {
            return Err("joint accrued wealth overflow".into());
        }
        self.accrued_wealth = mean;
        self.accrued_wealth_bounds = qvi::cell_enclosure::Interval {
            lower: bounds.lower.min(mean),
            upper: bounds.upper.max(mean),
        };
        Ok(())
    }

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
    pub branches: JointBelief,
    pub consumed: Vec<ObservationIdentity>,
    /// Exchange settlement identities already applied to physical wealth.
    pub funding_settlements: Vec<String>,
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
    fn with_branches(&self, branches: impl Into<JointBelief>) -> Self {
        Self {
            known_mode: self.known_mode,
            known_order_keys: self.known_order_keys.clone(),
            known_commands: self.known_commands.clone(),
            known_coordinates: self.known_coordinates.clone(),
            time: self.time,
            branches: branches.into(),
            consumed: self.consumed.clone(),
            funding_settlements: self.funding_settlements.clone(),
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
    /// Structured filtering/operator error. Unknown components remain
    /// `None` and cannot authorize new risk.
    #[serde(default)]
    pub operator_error: JointOperatorError,
    /// Escaped grid support of this conditioning result.
    #[serde(deserialize_with = "required_joint_option")]
    pub support_projection: Option<JointSupportProjection>,
}
/// Which observable arrivals `predicted_emissions` produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Emitted {
    /// Only the arrivals of anonymous public count cohorts (the PGF law the
    /// step's start transforms over the whole step).
    Counts,
    /// Every arrival but the anonymous counts: the observable transitions a
    /// uniformized silent row kills (pending public and private
    /// notifications, immediate marks), at their instantaneous rates.
    Notifications,
}
/// A state reached inside a uniformized step has a jump hazard above the
/// stage rate. The shared clock must select the rate before visiting a row.
const UNIFORMIZATION_BELOW_HAZARD: &str = "uniformization rate below a reached hazard";
/// Why a posterior on a frontier execution state has no modeled successor.
/// The refusal names the states: `<FRONTIER_SUPPORT> at <m>,<m>,...`.
pub const FRONTIER_SUPPORT: &str =
    "posterior reaches an execution state outside the materialized joint support";
/// The frontier states a `FRONTIER_SUPPORT` refusal names, wherever in a
/// (possibly prefixed) error it occurs.
pub fn frontier_demand(error: &str) -> Option<Vec<usize>> {
    let rest = &error[error.find(FRONTIER_SUPPORT)? + FRONTIER_SUPPORT.len()..];
    let list = rest.strip_prefix(" at ")?;
    let end = list.find(|c: char| !(c.is_ascii_digit() || c == ',')).unwrap_or(list.len());
    let modes = list[..end]
        .split(',')
        .map(str::parse)
        .collect::<std::result::Result<Vec<usize>, _>>()
        .ok()?;
    (!modes.is_empty()).then_some(modes)
}

impl JointLaw {
    /// Whether `mode` is addressed but not compiled (see `frontier`).
    pub fn is_frontier(&self, mode: usize) -> bool {
        self.frontier.binary_search(&mode).is_ok()
    }

    pub(crate) fn prepare_row_index(&self) {
        self.cache.rows.get_or_init(|| JointRowIndex::new(self));
    }

    fn row_counts(&self) -> [usize; 6] {
        [
            self.events.len(),
            self.other_events.len(),
            self.interventions.len(),
            self.command_activations.len(),
            self.local_execution.len(),
            self.catalog.len(),
        ]
    }

    /// The row index of this law instance, built on first use. A clone
    /// starts without one (`JointLawCache`), and a law that was cloned but
    /// not validated again (a solver snapshot, an extended artifact) used to
    /// scan every row of the law per lookup: on the 2026-11-25 Tokyo replay
    /// of a live shadow-u decision, 77% of the decision's CPU. Rows are only
    /// ever appended (`Artifact::extend_frontier`, on a fresh clone); an
    /// index whose row counts differ from the law's is not used.
    pub(super) fn row_index(&self) -> Option<&JointRowIndex> {
        let index = self.cache.rows.get_or_init(|| JointRowIndex::new(self));
        (index.counts == self.row_counts()).then_some(index)
    }

    fn mode_rows<'a, T: Clone>(
        &'a self,
        rows: &'a imbl::Vector<T>,
        mode: usize,
        select: fn(&JointRowIndex) -> &RowIndex<usize>,
        source: fn(&T) -> usize,
    ) -> impl Iterator<Item = (usize, &'a T)> + 'a {
        let index = self.row_index();
        let cached = index.map(|index| select(index).get(mode));
        let scan = index.is_none().then_some(0..rows.len());
        cached.into_iter().flatten().map(|&(_, i)| i).chain(scan.into_iter().flatten())
            .filter_map(move |i| rows.get(i).filter(|row| source(row) == mode).map(|row| (i, row)))
    }

    /// Physical events whose source mode is `mode`, with their law index.
    pub fn events_of(&self, mode: usize) -> impl Iterator<Item = (usize, &PhysicalEventBinding)> {
        self.mode_rows(&self.events, mode, |rows| &rows.events, |row| row.mode)
    }

    /// Resolve a physical event within its source mode. Labels are unique
    /// per flow of a validated mode.
    pub(crate) fn physical_event(
        &self, mode: usize, flow: &str, label: &str,
    ) -> Option<(usize, &PhysicalEventBinding)> {
        if let Some(index) = self.row_index() {
            return index
                .event_rows
                .get(&mode)
                .and_then(|flows| flows.get(flow))
                .and_then(|labels| labels.get(label))
                .and_then(|&i| self.events.get(i).map(|row| (i, row)));
        }
        self.events_of(mode).find(|(_, row)| row.flow == flow && row.label == label)
    }

    pub(super) fn receipts_of(&self, mode: usize) -> impl Iterator<Item = &JointOtherBinding> {
        self.mode_rows(&self.other_events, mode, |rows| &rows.receipts, |row| row.mode)
            .map(|(_, row)| row)
    }

    fn intervention_binding(&self, mode: usize, id: &str) -> Option<&JointInterventionBinding> {
        self.mode_rows(&self.interventions, mode, |rows| &rows.interventions, |row| row.mode)
            .map(|(_, row)| row)
            .find(|row| row.action == id)
    }

    pub(super) fn activations_of(&self, mode: usize) -> impl Iterator<Item = std::borrow::Cow<'_, CommandActivationBinding>> {
        let catalog = &self.catalog[mode];
        self.execution_activations(mode, &catalog.sides, &catalog.commands)
    }

    fn execution_activations<'a>(
        &'a self, mode: usize, sides: &'a [(i8, super::parametric::SideState)],
        commands: &'a [super::parametric::CatalogCommand],
    ) -> impl Iterator<Item = std::borrow::Cow<'a, CommandActivationBinding>> {
        use std::borrow::Cow;
        let params = self.fifo.as_ref().filter(|p| !p.activation_rates.is_empty());
        let legacy = self.mode_rows(&self.command_activations, mode, |rows| &rows.activations, |row| row.mode)
            .filter(move |_| params.is_none()).map(|(_, row)| Cow::Borrowed(row));
        let dynamic = params.into_iter().filter(move |_| !self.is_frontier(mode)).flat_map(move |params| {
            command_activations(mode, sides, commands, &params.activation_rates, &params.amend_activation_rates, params.touch_axes)
                .map(Cow::Owned)
        });
        legacy.chain(dynamic)
    }

    pub(super) fn local_execution_of(
        &self,
        mode: usize,
    ) -> impl Iterator<Item = &JointLocalExecutionBinding> {
        self.mode_rows(&self.local_execution, mode, |rows| &rows.local, |row| row.mode)
            .map(|(_, row)| row)
    }

    fn local_transport(&self, mode: usize, index: usize, status: crate::engine::CommandStatus)
        -> Result<(usize, super::parametric::CatalogTransport)> {
        let mut transport = super::parametric::CatalogTransport::from_mode(
            self.catalog.get(mode).ok_or("local command source absent")?
        );
        transport.local_phase(index, status)?;
        let destination = self.transport_destinations(&transport.state).next()
            .ok_or("local command destination absent")?;
        Ok((destination, transport))
    }

    /// Look up the exact image of a transport. The hash selects candidates
    /// only: the retained inventory, order states and command DAG must match.
    fn transport_destinations<'a>(
        &'a self,
        state: &'a super::parametric::CatalogState,
    ) -> impl Iterator<Item = usize> + 'a {
        let index = self.row_index();
        let cached = index.map(|index| {
            let key = execution_state_hash(state.inventory_lots, &state.sides, &state.commands);
            index.structure.get(key)
        });
        let scan = index.is_none().then_some(0..self.catalog.len());
        cached.into_iter().flatten().map(|&(_, i)| i).chain(scan.into_iter().flatten())
            .filter(move |&i| {
                self.catalog.get(i).is_some_and(|row| {
                    row.inventory_lots == state.inventory_lots
                        && row.sides == state.sides
                        && row.commands == state.commands
                })
            })
    }

    /// The full structural validation, once per (law instance, model
    /// instance): both are immutable inside a released artifact, and this
    /// ran on every received frame (about 0.8 ms each on the Tokyo release).
    /// Validate only the rows of `scope` (`validate_scoped`) and record the
    /// law as validated against `model`: for an extension of a law that was
    /// validated whole.
    pub(crate) fn validate_extension(
        &self,
        model: &Model,
        scope: &std::collections::BTreeSet<usize>,
    ) -> Result<()> {
        self.validate_scoped(model, Some(scope))?;
        self.prepare_row_index();
        let _ = self.cache.validated.set(model as *const Model as usize);
        Ok(())
    }
    pub fn validate(&self, model: &Model) -> Result<()> {
        let identity = model as *const Model as usize;
        if self.cache.validated.get() == Some(&identity) {
            return Ok(());
        }
        self.validate_uncached(model)?;
        self.prepare_row_index();
        let _ = self.cache.validated.set(identity);
        Ok(())
    }
    fn validate_uncached(&self, model: &Model) -> Result<()> {
        self.validate_scoped(model, None)
    }
    /// The structural validation of the rows of the modes in `scope` (all
    /// modes when None), with every law-wide check. An online extension
    /// (`Artifact::extend_frontier`) changes only the rows of the modes it
    /// compiled or appended, and every row-level check is keyed by its
    /// mode, so validating those modes keeps the law's invariants where the
    /// rest was validated before.
    pub(crate) fn validate_scoped(
        &self,
        model: &Model,
        scope: Option<&std::collections::BTreeSet<usize>>,
    ) -> Result<()> {
        if let Some(fifo) = &self.fifo {
            // The FIFO rates are the physical intensities: every hypothesis
            // memory basis must be theirs, and a hypothesis that reads
            // memory needs a row or rate that binds it.
            let mut bindings = HawkesBindings::default();
            for rate in &fifo.rates {
                validate_hawkes(rate, &mut bindings)?;
            }
            for hypothesis in &model.hypotheses {
                if !hypothesis.memory_axes.is_empty()
                    && bindings.bases.get(&hypothesis.memory_axes)
                        != Some(&hypothesis.memory_basis_sha256)
                {
                    return Err("joint hypothesis Hawkes memory basis does not match the FIFO intensity law".into());
                }
            }
            model.check_memory_dynamics(&bindings.axes)?;
            if !self.intensity_scales.is_empty() && (self.intensity_scales.len() != model.hidden_states
                || self.intensity_scales.iter().any(|s| !s.is_finite() || *s <= 0.0)) {
                return Err("invalid hypothesis intensity scales".into());
            }
            if fifo.cells.len() != 2 || fifo.rates.len() != 2 || fifo.flow.is_empty() || fifo.maximum_outcomes == 0
                || fifo.loss_axis >= model.dimension || !fifo.reserve_per_lot.is_finite() || fifo.reserve_per_lot < 0.0
                || fifo.tick_atoms.is_some_and(|tick| tick <= 0)
                || !fifo.maker_fee_rate.is_finite() || fifo.wealth.mark_axis >= model.dimension
                || !fifo.wealth.tick_lot_value.is_finite() || fifo.wealth.tick_lot_value <= 0.0
                || fifo.touch_axes[0] == fifo.touch_axes[1]
                || fifo.touch_axes.iter().any(|axis| *axis >= model.dimension)
                || fifo.depth_ahead.iter().any(|depth| *depth < 0)
                || fifo.queues.len() != model.hidden_states
                || fifo.queues.iter().any(|queue| queue.len() != fifo.depth_ahead.len() + 1 || queue.iter().any(|q| *q < 0))
            {
                return Err("invalid conditional FIFO parameters".into());
            }
            for rates in [&fifo.activation_rates, &fifo.amend_activation_rates] {
                if !rates.is_empty() && (rates.len() != model.hidden_states || rates.iter().any(|r| !r.is_finite() || *r < 0.0)) {
                    return Err("invalid conditional command activation rates".into());
                }
            }
            if !fifo.activation_rates.is_empty() && !self.command_activations.is_empty() {
                return Err("duplicate command activation laws".into());
            }
            let mut bindings = HawkesBindings::default();
            for (channel, field) in fifo.rates.iter().enumerate() {
                let [Nonlinear::HawkesMark { parameters, weight, channel: source, memory_axes,
                    features, mark: None, context, .. }] = field.nonlinear.as_slice() else {
                    return Err("missing public FIFO channel".into());
                };
                if *source != channel || *weight != 1.0 || field.intercept != 0.0
                    || field.coefficients.len() != model.dimension || field.coefficients.iter().any(|x| *x != 0.0)
                    || features.len() != parameters.channels.get(channel).ok_or("FIFO source absent")?.weights.len()
                    || features.iter().any(|f| f.coefficients.len() != model.dimension)
                    || parameters.channels.len() != 2 || parameters.beta.len() != 1
                    || context.bounds != [None, None]
                    || memory_axes.iter().flatten().any(|axis| *axis >= model.dimension)
                    || self.sweep_marks.get(channel) != Some(&parameters.channels[channel].marks)
                {
                    return Err("FIFO intensity and public mark law disagree".into());
                }
                validate_hawkes(field, &mut bindings)?;
                let mut end = Some(0);
                let mut mass = 0.0;
                for cell in fifo.cells[channel].iter().flatten() {
                    if end.is_none_or(|previous| previous >= cell.lower) {
                        return Err("overlapping public FIFO mark intervals".into());
                    }
                    end = cell.upper;
                    let actual = self.sweep_marks[channel].quantity_interval_mass(0, cell.lower, cell.upper)?;
                    if actual <= 0.0 || !cell.probability.is_finite()
                        || (actual - cell.probability).abs() > SWEEP_MASS_ENVELOPE * actual {
                        return Err("invalid public FIFO interval probability".into());
                    }
                    let source = &parameters.channels[channel];
                    let beta = parameters.beta[0];
                    if source.excitation_error(cell.lower, cell.upper, beta, beta * source.excitation_strength(cell.lower)?)?
                        > self.maximum_sweep_jump_error {
                        return Err("public FIFO mark exceeds memory tolerance".into());
                    }
                    mass += cell.probability;
                }
                if (mass - 1.0).abs() > 1e-10 { return Err("incomplete public FIFO mark law".into()); }
            }
        }
        let skip = |mode: usize| scope.is_some_and(|s| !s.contains(&mode));
        if self.frontier.windows(2).any(|w| w[0] >= w[1])
            || self.frontier.last().is_some_and(|&m| m >= self.catalog.len())
            || self.events.iter().map(|r| r.mode)
                .chain(self.other_events.iter().map(|r| r.mode))
                .chain(self.interventions.iter().map(|r| r.mode))
                .chain(self.command_activations.iter().map(|r| r.mode))
                .chain(self.local_execution.iter().map(|r| r.mode))
                .any(|m| self.is_frontier(m))
        {
            return Err("joint frontier is unordered, outside the catalog or has compiled rows".into());
        }
        if let Some(contract) = &self.path_risk {
            contract.validate()?;
        }
        for marks in &self.sweep_marks {
            marks.validate()?;
        }
        if self.schema != JOINT_LAW_SCHEMA
            || self.request_headroom_axis.is_some_and(|axis| {
                axis < model.hidden_states.saturating_sub(1)
                    || axis >= model.dimension
                    || model.risk_budgets.iter().any(|budget| budget.axis == axis)
            })
            || !self.maximum_sweep_jump_error.is_finite()
            || self.maximum_sweep_jump_error <= 0.0
            || model.hidden_states == 0
            || self.lot_atoms <= 0
            || self.catalog.len() != model.modes.len()
            || self.maximum_branches == 0
            || self.maximum_pending == 0
            || self.maximum_observations == 0
            || self.delivery.provenance.validate().is_err()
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
            || self.events.is_empty() && self.fifo.is_none()
        {
            return Err("incomplete joint notification contract".into());
        }
        self.validate_commands(model, scope)?;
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
        if !self.sweep_masses.is_empty() && self.sweep_masses.len() != self.events.len() {
            return Err("committed sweep masses are not parallel to the physical events".into());
        }
        for (event_index, e) in self.events.iter().enumerate() {
            if skip(e.mode) {
                continue;
            }
            if let Some(sweep) = e.sweep {
                let marks = self
                    .sweep_marks
                    .get(sweep.channel)
                    .ok_or("physical sweep law absent")?;
                if !matches!(sweep.side, -1 | 1)
                    || e.public_label.is_none()
                    || e.completion.is_some()
                    || marks.quantity_interval_mass(0, sweep.lower, sweep.upper)? <= 0.0
                {
                    return Err("invalid physical sweep receipt law".into());
                }
            }
            if e.public_label.as_ref().is_some_and(|s| s.is_empty())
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
            if let Some(sweep) = e.sweep {
                let marks = &self.sweep_marks[sweep.channel];
                let evaluated = marks.quantity_interval_mass(0, sweep.lower, sweep.upper)?;
                let mass = match self.sweep_masses.get(event_index) {
                    None => evaluated,
                    Some(committed) => {
                        if !committed.is_finite()
                            || *committed <= 0.0
                            || (*committed - evaluated).abs() > SWEEP_MASS_ENVELOPE * evaluated
                        {
                            return Err(
                                "committed sweep mass differs from the mark law's interval mass"
                                    .into(),
                            );
                        }
                        *committed
                    }
                };
                let mut supported = false;
                if !self.intensity_scales.is_empty()
                    && (self.intensity_scales.len() != mark.kernel.len()
                        || self
                            .intensity_scales
                            .iter()
                            .any(|scale| !scale.is_finite() || *scale <= 0.0))
                {
                    return Err("invalid hypothesis intensity scales".into());
                }
                for (row, scale) in mark.kernel.iter().enumerate().flat_map(|(from, rows)| {
                    let scale = self.intensity_scales.get(from).copied().unwrap_or(1.0);
                    rows.iter().map(move |row| (row, scale))
                }) {
                    if row.intercept != 0.0 || row.coefficients.iter().any(|v| *v != 0.0) {
                        return Err("sweep rate has independent additive component".into());
                    }
                    if row.nonlinear.is_empty() {
                        continue;
                    }
                    let [
                        Nonlinear::HawkesMark {
                            weight,
                            parameters,
                            channel,
                            memory_axes,
                            mark: None,
                            context,
                            ..
                        },
                    ] = row.nonlinear.as_slice()
                    else {
                        return Err(
                            "sweep receipt requires the same integrated physical Hawkes row".into(),
                        );
                    };
                    let source = parameters
                        .channels
                        .get(*channel)
                        .ok_or("missing sweep channel")?;
                    let kind = if sweep.side > 0 {
                        super::hawkes::EventKind::ConsumeAsk
                    } else {
                        super::hawkes::EventKind::ConsumeBid
                    };
                    if *weight != mass * scale
                        || *channel != sweep.channel
                        || source.marks != *marks
                        || source.kind != kind
                        || context.bounds.iter().any(Option::is_some)
                    {
                        return Err("sweep quantity law differs from physical row".into());
                    }
                    let axes = memory_axes
                        .get(*channel)
                        .ok_or("missing sweep memory axes")?;
                    if axes.len() != parameters.beta.len() {
                        return Err("sweep memory basis mismatch".into());
                    }
                    for (&axis, &beta) in axes.iter().zip(&parameters.beta) {
                        let shift = *mark
                            .reset
                            .shift
                            .get(axis)
                            .ok_or("missing sweep memory reset")?;
                        if mark.reset.scale.get(axis) != Some(&1.0)
                            || mark
                                .reset
                                .couplings
                                .get(axis)
                                .is_some_and(|row| row.iter().any(|x| *x != 0.0))
                            || source.excitation_error(sweep.lower, sweep.upper, beta, shift)?
                                > self.maximum_sweep_jump_error
                        {
                            return Err(
                                "compiled physical sweep exceeds its memory increment error bound"
                                    .into(),
                            );
                        }
                    }
                    supported = true;
                }
                if !supported {
                    return Err("sweep receipt has no physical source".into());
                }
            }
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
        for e in self.other_events.iter().filter(|e| !skip(e.mode)) {
            if !seen.insert((e.mode, e.flow.clone(), e.label.clone())) {
                return Err("duplicate joint event transport".into());
            }
            let mark = model
                .modes
                .get(e.mode)
                .and_then(|m| m.flows.iter().find(|f| f.id == e.flow))
                .and_then(|f| f.observations.iter().find(|m| m.label == e.label))
                .ok_or("other event absent from joint kernel")?;
            if let Some(receipt) = e.command_receipt {
                let mut expected = super::parametric::CatalogTransport::from_mode(&self.catalog[e.mode]);
                receipt.apply(&mut expected)?;
                if self.transport_destinations(&expected.state).all(|mode| mode != mark.reset.mode)
                    || expected.destination_slots != e.destination_slots
                    || expected.destination_commands != e.destination_commands {
                    return Err("receipt transport disagrees with the released successor".into());
                }
            }
            transport(e.mode, mark.reset.mode, &e.destination_slots)?;
            self.command_transport(e.mode, mark.reset.mode, &e.destination_commands)?;
            self.validate_effect_guard(e.mode, &e.effect_guard)?;
        }
        for (mode, m) in model.modes.iter().enumerate().filter(|(mode, _)| !skip(*mode)) {
            for f in &m.flows {
                for mark in &f.observations {
                    if !seen.contains(&(mode, f.id.clone(), mark.label.clone())) {
                        return Err("unbound joint observation event".into());
                    }
                }
            }
        }
        let mut actions = std::collections::BTreeSet::new();
        for e in self.interventions.iter().filter(|e| !skip(e.mode)) {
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
        for (mode, m) in model.modes.iter().enumerate().filter(|(mode, _)| !skip(*mode)) {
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
                execution: Some(std::sync::Arc::new(super::parametric::catalog_mode_state(law.catalog.get(state.mode).ok_or("seed execution mode absent")?))),
                inventory_atoms: Some(path_risk::quantity(law, state.mode)?),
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
                wealth_is_mean: false,
                accrued_wealth_bounds: qvi::cell_enclosure::Interval::point(0.0),
                covariance: None,
                unnotified: vec![],
            }]
            .into(),
            consumed: vec![],
            funding_settlements: vec![],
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
        // `maximum_branches` is an execution-memory budget for callers that
        // explicitly request bounded projection. It is not a theorem about
        // the law's support and must not reject an otherwise valid posterior.
        self.validate_joint_support(law, p, None)
    }

    fn validate_joint_support(
        &self,
        law: &JointLaw,
        p: &JointPosterior,
        maximum_branches: Option<usize>,
    ) -> Result<()> {
        let reached: std::collections::BTreeSet<usize> = std::iter::once(p.known_mode)
            .chain(p.branches.iter().map(|b| b.state.mode))
            .filter(|&m| law.is_frontier(m))
            .collect();
        if !reached.is_empty() {
            let reached: Vec<usize> = reached.into_iter().collect();
            law.record_frontier_demand(&reached);
            let list = reached.iter().map(usize::to_string).collect::<Vec<_>>().join(",");
            return Err(format!("{}: {FRONTIER_SUPPORT} at {list}", qvi::COMPUTE_DEADLINE));
        }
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
            if let Some(execution) = &b.execution {
                let mode = law.catalog.get(b.state.mode).ok_or("physical execution mode absent")?;
                if execution.sides != mode.sides || execution.commands != mode.commands
                    || execution.inventory_lots != mode.inventory_lots {
                    return Err("physical execution differs from released reset".into());
                }
            }
            if let Some(atoms) = b.inventory_atoms
                && atoms != path_risk::quantity(law, b.state.mode)?
            {
                return Err("physical fill inventory disagrees with execution state".into());
            }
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
            b.accrued_wealth_bounds.validate()?;
            if b.accrued_wealth < b.accrued_wealth_bounds.lower
                || b.accrued_wealth > b.accrued_wealth_bounds.upper
            {
                return Err("joint reward mean outside its enclosure".into());
            }
            b.validate_unnotified(law)?;
            if let Some(covariance) = &b.covariance {
                covariance.validate(self.hidden_states - 1, self.dimension)?;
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
            let mut print_endpoints = std::collections::BTreeSet::new();
            for (index, pending) in b.pending.iter().enumerate() {
                let event = law.delivery_mark(&pending.event)?;
                let facts = law.execution_facts(&pending.event)?;
                if pending.phase >= law.delivery.hypotheses[0].initial.len()
                    || !pending.occurred_at.is_finite()
                    || pending.occurred_at > p.time
                    || pending.public_received && pending.public_lost
                    || pending.public_range.is_some_and(|(first, last)| {
                        !pending.public_received
                            || first > last
                            || !print_endpoints.insert(first)
                            || last != first && !print_endpoints.insert(last)
                    })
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
                if pending.completion.is_some() != facts.completion.is_some() {
                    return Err("pending terminal facts differ from its physical event".into());
                }
                if let (Some(completion), Some(expected)) = (&pending.completion, facts.completion) {
                    if (completion.order.side, completion.total_atoms, completion.filled_atoms) != expected {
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
                if pending.fills.len() != facts.legs.len() {
                    return Err("pending physical leg count differs from its event".into());
                }
                for (fill, leg) in pending.fills.iter().zip(&facts.legs) {
                    if fill.quantity_atoms != leg.quantity_atoms
                        || fill.price_offset_atoms != leg.price_offset_atoms
                        || fill.order.side != leg.side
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
                            || !b.possible_fill_owner(
                                law,
                                index,
                                record.trade_id,
                                b.print_owner(record.trade_id),
                            )?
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
    /// Destination of one latent theta jump, shared by the point generator and
    /// the enclosed clock. The caller evaluates the reward at the jump source.
    fn joint_hidden_switch(&self, law: &JointLaw, source: &JointBranch, theta: usize,
        mass: f64, wealth_delta: f64) -> Result<JointBranch> {
        let mut next = self.joint_point(source, theta, mass)?;
        next.add_accrued_wealth(wealth_delta)?;
        next.physical_path_jump(law, wealth_delta)?;
        Ok(next)
    }
    fn joint_physical_path(
        &self,
        law: &JointLaw,
        b: &JointBranch,
        e: &PhysicalEventBinding,
        successor: Option<super::parametric::CatalogState>,
        reference: impl FnOnce() -> Result<PhysicalEventReference>,
        reset: &Reset,
        wealth: &Affine,
        intensity: &Affine,
        j: usize,
        time: f64,
        mass: f64,
    ) -> Result<Vec<JointBranch>> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::PhysicalPath);
        let mut base = b.clone();
        base.mass = mass;
        base.state = {
            let _timer = qvi::profile::stage(qvi::profile::Stage::ResetApply);
            reset.apply(&b.state)?
        };
        base.transform_covariance(reset)?;
        let mut p = vec![0.0; self.hidden_states];
        p[j] = 1.0;
        base.set_theta(ThetaMeasure::new(p)?)?;
        let legs = &e.fill_legs;
        let fills = legs.iter()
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
        let inventory = fills.iter().try_fold(b.physical_quantity(law)?, |qty, fill| {
            qty.checked_add(i64::from(fill.order.side) * fill.quantity_atoms)
                .ok_or("physical fill inventory overflow")
        })?;
        base.inventory_atoms = Some(inventory);
        let maker_wealth;
        let wealth = if let (Some(params), Some(sweep)) = (&law.fifo, e.sweep) {
            let side = -sweep.side;
            let mut priced = Vec::with_capacity(legs.len());
            for (leg, fill) in legs.iter().zip(&fills) {
                let frozen_ticks = params.order_ticks(fill.order.price_atoms)?;
                let axis = if frozen_ticks.is_some() {
                    None
                } else {
                    let price = match leg.command {
                        Some(command) => law.command_price_fields[b.state.mode][command].as_ref()
                            .ok_or("FIFO command price absent")?,
                        None => &law.order_price_fields[b.state.mode][leg.slot],
                    };
                    let axis = price.coefficients.iter().position(|v| *v != 0.0)
                        .filter(|&axis| price.intercept == 0.0 && price.nonlinear.is_empty()
                            && price.coefficients[axis] == 1.0 && single_axis(price, axis))
                        .ok_or("FIFO price coordinate absent")?;
                    Some(axis)
                };
                priced.push(super::wealth::FillLeg {
                    liquidity: Some(super::wealth::Liquidity::Maker), side,
                    lots: leg.quantity_atoms / law.lot_atoms, price_axis: axis,
                    price_ticks: frozen_ticks.unwrap_or(0.0), fee_rate: Some(params.maker_fee_rate), fee: 0.0,
                });
            }
            let mut mark = Affine { intercept: 0.0, coefficients: vec![0.0; self.dimension], nonlinear: vec![] };
            mark.coefficients[params.wealth.mark_axis] = 1.0;
            maker_wealth = params.wealth.transition_at_inventory(self.dimension,
                (b.inventory_lots(law)?, base.inventory_lots(law)?), &mark, &priced,
                &Affine {
                    intercept: 0.0,
                    coefficients: vec![0.0; self.dimension],
                    nonlinear: Vec::new(),
                })?;
            &maker_wealth
        } else {
            wealth
        };
        let wealth_delta = wealth.at(&b.state.coordinates)?;
        base.advance_path(law, time, 0.0)?;
        base.add_accrued_wealth(wealth_delta)?;
        base.physical_path_reset(
            law,
            b,
            reset,
            wealth,
            wealth_delta,
            e.sweep.map(|sweep| (sweep, intensity)),
        )?;
        if let Some(state) = successor {
            base.execution = Some(std::sync::Arc::new(state));
        } else {
            base.load_execution(law)?;
        }
        let slots = &e.destination_slots;
        let commands = &e.destination_commands;
        base.order_keys = slots.iter()
            .map(|s| s.and_then(|i| b.order_keys.get(i).cloned().flatten()))
            .collect();
        base.transport_commands(b, commands)?;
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
        base.transport_priority(b, slots)?;
        if let Some(label) = unnotified::anonymous_label(law, e) {
            unnotified::add_count(&mut base.unnotified, label, time)?;
            return Ok(vec![base]);
        }
        if e.public_label.is_none() && fills.is_empty() && e.completion.is_none() {
            // This physical transition has no delivery channel. Its reset,
            // wealth, Hawkes memory and execution transport have already run.
            return Ok(vec![base]);
        }
        let event_reference = reference()?;
        let facts = law.execution_facts(&event_reference)?;
        let completion = e
            .completion
            .as_ref()
            .map(|completion| {
                let (_, total_atoms, filled_atoms) = facts.completion.ok_or("terminal execution facts absent")?;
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
                    total_atoms,
                    filled_atoms,
                    queried: false,
                    received: false,
                    lost: false,
                })
            })
            .transpose()?;
        let mut result = vec![];
        for (phase, weight) in law.delivery.hypotheses[j].initial.iter().enumerate() {
            if *weight == 0.0 {
                continue;
            }
            let mut next = base.clone();
            next.mass = positive_product(next.mass, *weight)?;
            next.pending.push(PendingNotification {
                event: event_reference.clone(),
                phase,
                occurred_at: time,
                public_range: None,
                public_received: e.public_label.is_none(),
                public_lost: false,
                completion: completion.clone(),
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
        self.joint_mode_flow(state.mode, id)
    }

    fn joint_mode_flow(&self, mode: usize, id: &str) -> Result<&FlowSpec> {
        self.modes
            .get(mode)
            .and_then(|m| m.flows.iter().find(|f| f.id == id))
            .ok_or_else(|| "common joint flow absent in a physical branch".into())
    }
    fn joint_hazard(&self, law: &JointLaw, b: &JointBranch, flow: &str, i: usize) -> Result<f64> {
        self.joint_hazard_at(law, b, flow, i, &b.state.coordinates, None)
    }
    /// The hazard and row rates of point source `b` under θ = `i` at its
    /// own coordinates, from `memo` when this step already evaluated them.
    fn joint_source_row(
        &self,
        law: &JointLaw,
        b: &JointBranch,
        flow: &str,
        i: usize,
        memo: Option<&SourceRowMemo>,
    ) -> Result<std::rc::Rc<SourceRow>> {
        let key = memo.map(|_| SourceRowMemo::key(b, i)).transpose()?;
        if let (Some(memo), Some(key)) = (memo, key.as_ref()) {
            if let Some(row) = memo.rows.borrow().get(key) {
                return Ok(std::rc::Rc::clone(row));
            }
        }
        let mut rows = SourceRates::default();
        let hazard = self.joint_hazard_at(law, b, flow, i, &b.state.coordinates, Some(&mut rows))?;
        let row = std::rc::Rc::new(SourceRow { hazard, rows });
        if let (Some(memo), Some(key)) = (memo, key) {
            let mut cache = memo.rows.borrow_mut();
            if cache.len() < law.maximum_branches {
                cache.insert(key, std::rc::Rc::clone(&row));
            }
        }
        Ok(row)
    }
    /// The jump hazard of `b` with its intensity fields evaluated at
    /// `rates_at` (the step-averaged coordinates, `Model::rate_coordinates`;
    /// guards and resets stay at the state's own coordinates).
    ///
    /// `record`, when given, receives every row rate the hazard summed, so
    /// the same source's jumps (`joint_hidden_jumps`, `immediate_mark_row`)
    /// read them instead of evaluating the rows again.
    fn joint_hazard_at(
        &self,
        law: &JointLaw,
        b: &JointBranch,
        flow: &str,
        i: usize,
        rates_at: &[f64],
        mut record: Option<&mut SourceRates>,
    ) -> Result<f64> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::Hazard);
        // Mesh selection can pass a mixture; the row being bounded is the
        // one actually propagated at delta-i, not its mean diagnostic prefix.
        if b.theta
            .masses
            .iter()
            .enumerate()
            .any(|(j, m)| j != i && *m > 0.0)
        {
            let point = self.joint_point(b, i, b.mass)?;
            return self.joint_hazard_at(law, &point, flow, i, rates_at, record);
        }
        let f = self.joint_flow(&b.state, flow)?;
        if f.scheduled.is_some() {
            return Err("joint notification law requires event-time observations".into());
        }
        if let Some(record) = record.as_deref_mut() {
            record.theta = i;
            record.physical.clear();
            record.hidden = vec![0.0; f.hidden_rates[i].len()];
            record.marks = vec![None; f.observations.len()];
        }
        let mut hazard = 0.0;
        for (j, v) in f.hidden_rates[i].iter().enumerate() {
            if i != j {
                let rate = nonnegative_joint(v.at(rates_at)?)?;
                if let Some(record) = record.as_deref_mut() {
                    record.hidden[j] = rate;
                }
                hazard += rate;
            }
        }
        let fifo = law.fifo.as_ref().filter(|params| params.flow == flow);
        if let Some(params) = fifo {
            let scale = law.intensity_scales.get(i).copied().unwrap_or(1.0);
            for rate in &params.rates {
                hazard += nonnegative_joint(rate.at(rates_at)? * scale)?;
            }
        }
        for index in self.point_mark_indices(law, b, f)? {
            let mark = &f.observations[index];
            qvi::profile::tally(qvi::profile::Stage::EventRowScanned);
            let mut rates = Vec::with_capacity(mark.kernel[i].len());
            for rate in &mark.kernel[i] {
                let rate = nonnegative_joint(rate.at(rates_at)?)?;
                rates.push(rate);
                hazard += rate;
            }
            if let Some(record) = record.as_deref_mut() {
                if let Some((event, _)) = law.physical_event(b.state.mode, flow, &mark.label) {
                    if rates.iter().any(|r| *r > 0.0) {
                        record.physical.push((event, index));
                    }
                }
                record.marks[index] = Some(rates);
            }
        }
        if let Some(record) = record {
            record.physical.sort_unstable();
        }
        let (sides, commands) = b.orders_and_commands(law)?;
        for activation in law.execution_activations(b.state.mode, sides, commands) {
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
/// How public FIFO sweeps enter a propagation (final design §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublicSweeps {
    /// Hidden physical jumps with delayed anonymous receipts (CME/FSP and
    /// first-arrival consumers).
    Hidden,
    /// Hidden on an uncovered interval: no receipt will report them.
    Unreported,
    /// Covered interval: every sweep is an observed event, not a successor.
    Observed,
}
/// The row rates of one point source, as its hazard evaluated them
/// (`Model::joint_hazard_at`): per hidden destination, and per observation of
/// the flow (in the flow's order) whose mark is enabled for that source,
/// `None` where it is not. Read by that same source's jumps only.
#[derive(Debug, Default)]
pub(super) struct SourceRates {
    physical: Vec<(usize, usize)>,
    theta: usize,
    hidden: Vec<f64>,
    marks: Vec<Option<Vec<f64>>>,
}
/// A point source's jump hazard and the row rates it summed.
#[derive(Debug)]
pub(super) struct SourceRow {
    hazard: f64,
    rows: SourceRates,
}
/// Source rows already evaluated within one propagation step. A
/// uniformized step revisits every state of its earlier terms (each term
/// keeps the stay mass of the one before), and the successor pre-pass
/// evaluates the hazards of the states the first term visits; the rows
/// depend on neither the mass nor the accrued wealth, so each distinct
/// source is evaluated once per step. Keyed by everything else the branch
/// carries and by θ, so no row is ever read for a different state.
#[derive(Debug, Default)]
pub(super) struct SourceRowMemo {
    rows: std::cell::RefCell<std::collections::HashMap<Vec<u8>, std::rc::Rc<SourceRow>>>,
    // Scoped to one law, flow, endpoint and observation regime.
    successors: std::cell::RefCell<std::collections::HashMap<Vec<u8>, (Vec<JointBranch>, qvi::cell_enclosure::Interval, f64)>>,
}
impl SourceRowMemo {
    fn key(b: &JointBranch, i: usize) -> Result<Vec<u8>> {
        super::key_bytes::to_key(&(
            i,
            &b.theta,
            &b.path_risk,
            &b.state,
            &b.pending,
            &b.order_keys,
            &b.commands,
            &b.command_effects,
            &b.order_priority,
            b.next_priority,
            &b.covariance,
            &b.unnotified,
        ))
        .map_err(|e| format!("source row key: {e}"))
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
fn completion_quantities(law: &JointLaw, binding: &PhysicalEventBinding) -> Result<(i64, i64)> {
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

/// Lost packets close their notification clock, without confirming the
/// command or adding a second physical fill or wealth increment.
fn apply_private_loss(
    pending: &mut PendingNotification,
    leg: Option<usize>,
    quantity: i64,
    completion: bool,
) -> Result<()> {
    if let Some(l) = leg {
        let fill = &mut pending.fills[l];
        fill.lost_atoms = fill
            .lost_atoms
            .checked_add(quantity)
            .ok_or("unobserved fill quantity overflow")?;
    }
    if completion {
        pending
            .completion
            .as_mut()
            .ok_or("completion state absent")?
            .lost = true;
    }
    Ok(())
}

/// Return the terminal mark law for this clock, not a second arrival rate.
/// A queried terminal can still be delivered; only received/lost closes its clock.
fn eligible_completion<'a>(
    law: &'a JointLaw,
    pending: &'a PendingNotification,
    fill: Option<(usize, i64)>,
) -> Result<Option<&'a CommandCompletionBinding>> {
    if !pending
        .completion
        .as_ref()
        .is_some_and(|c| !c.received && !c.lost)
    {
        return Ok(None);
    }
    let contract = law.delivery_mark(&pending.event)?
        .completion
        .ok_or("completion law absent")?;
    let eligible = contract.arrival_policy == CompletionArrivalPolicy::IndependentAfterExecution
        || match fill {
            Some((leg, quantity)) => final_private_arrival(pending, leg, quantity),
            None => pending
                .fills
                .iter()
                .all(|f| f.delivered_atoms.checked_add(f.lost_atoms) == Some(f.quantity_atoms)),
        };
    Ok(eligible.then_some(contract))
}

fn private_sizes(law: &NotificationLaw, remaining: i64) -> impl Iterator<Item = (i64, f64)> + '_ {
    law.private_sizes.iter().filter_map(move |s| {
        let q = s.quantity_atoms.unwrap_or(remaining);
        (q <= remaining).then_some((q, s.weight))
    })
}

fn private_fill_rates(
    law: &JointLaw,
    pending: &PendingNotification,
    leg: usize,
    quantity: i64,
    completion: bool,
    size_weight: f64,
) -> Result<Vec<f64>> {
    let terminal = eligible_completion(law, pending, Some((leg, quantity)))?;
    Ok(law
        .delivery
        .hypotheses
        .iter()
        .enumerate()
        .map(|(i, phase)| {
            let p = terminal.map_or(0.0, |c| c.fill_probability[i][pending.phase]);
            phase.private_rates[pending.phase] * size_weight * if completion { p } else { 1.0 - p }
        })
        .collect())
}

/// Sum of all private *first receipt* intensities on this phase, without
/// multiplying then re-summing rounded size and completion mark probabilities.
/// On each leg the size law is normalized over the remaining quantity;
/// completion bundled with a fill is a mark of that same clock.
fn private_receipt_rate(
    law: &JointLaw,
    pending: &PendingNotification,
    theta: usize,
) -> Result<qvi::cell_enclosure::Interval> {
    use qvi::cell_enclosure::Interval;
    let mut rate = if let Some(contract) = eligible_completion(law, pending, None)? {
        Interval::point(contract.rates_per_second[theta][pending.phase])
    } else {
        Interval::point(0.0)
    };
    for fill in &pending.fills {
        let remaining = remaining_fill_atoms(fill)?;
        if remaining == 0 {
            continue;
        }
        let mut compatible = private_sizes(&law.delivery, remaining).peekable();
        if compatible.peek().is_none() {
            continue;
        }
        if !compatible.any(|(_, w)| w > 0.0) {
            return Err("private size law has zero compatible mass".into());
        }
        rate = rate.add(Interval::point(
            law.delivery.hypotheses[theta].private_rates[pending.phase],
        ))?;
    }
    Ok(rate)
}

/// One enumeration defines the event-time hazard, observed filter, prediction
/// and lost-source marginalization. Fill plus terminal is a marked single
/// arrival, never a product of independent event hazards.
fn private_arrivals(law: &JointLaw, pending: &PendingNotification) -> Result<Vec<PrivateArrival>> {
    let mut arrivals = Vec::new();
    if let Some(contract) = eligible_completion(law, pending, None)? {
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
        let quantities: std::collections::BTreeSet<_> = private_sizes(&law.delivery, remaining)
            .map(|(q, _)| q)
            .collect();
        for quantity_atoms in quantities {
            let size_weight = notification_size_weight(&law.delivery, remaining, quantity_atoms)?;
            for completion in [false, true] {
                let rates =
                    private_fill_rates(law, pending, leg, quantity_atoms, completion, size_weight)?;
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

/// Apply the identified receipt to its physical owner only after selecting its clock.
fn apply_private_receipt(
    law: &JointLaw,
    next: &mut JointBranch,
    owner: usize,
    fill: Option<(usize, &DeliveredFillLeg)>,
    completed: bool,
) -> Result<()> {
    let pending = &mut next.pending[owner];
    if let Some((index, receipt)) = fill {
        let leg = &mut pending.fills[index];
        leg.delivered_atoms = leg
            .delivered_atoms
            .checked_add(receipt.quantity_atoms)
            .ok_or("delivered fill quantity overflow")?;
        leg.reconciliations
            .retain(|r| r.order != receipt.order || r.trade_id != receipt.trade_id);
        leg.deliveries.push(receipt.clone());
    }
    if completed {
        let terminal = pending
            .completion
            .as_mut()
            .ok_or("completion state absent")?;
        terminal.received = true;
        if !terminal.queried {
            let contract = law.delivery_mark(&pending.event)?.completion.ok_or("terminal contract absent")?.clone();
            let order = terminal.order.clone();
            next.confirm_completion_command(law, &contract, &order)?;
        }
    }
    next.pending.retain(pending_notification_unresolved);
    Ok(())
}

fn completion_matches(
    pending: &PendingNotification,
    law: &JointLaw,
    receipt: &DeliveredCommandCompletion,
) -> Result<bool> {
    Ok(pending.completion.as_ref().is_some_and(|c| {
        c.order.key == JointOrderIdentity::Canonical(receipt.order.clone())
            && c.total_atoms == receipt.total_atoms
            && c.filled_atoms == receipt.filled_atoms
    }) && law.delivery_mark(&pending.event)?
        .completion
        .is_some_and(|c| c.label == receipt.label))
}

fn apply_terminal_query(
    law: &JointLaw,
    branch: &mut JointBranch,
    receipt: &DeliveredCommandCompletion,
    require_exact: bool,
) -> Result<bool> {
    let mut owner = None;
    for (index, pending) in branch.pending.iter().enumerate() {
        if completion_matches(pending, law, receipt)? && owner.replace((index, pending)).is_some() {
            return Err("terminal query has ambiguous physical-event association".into());
        }
    }
    let Some((index, pending)) = owner else { return Ok(false) };
    let completion = pending.completion.as_ref().ok_or("completion state absent")?;
    if !completion.queried {
        let contract = law.delivery_mark(&pending.event)?.completion.ok_or("terminal contract absent")?.clone();
        let order = completion.order.clone();
        branch.confirm_completion_command_with_reset(law, &contract, &order, require_exact)?;
    }
    branch.pending[index].completion.as_mut().ok_or("completion state absent")?.queried = true;
    Ok(true)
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
    unique_fill_identities(legs)?;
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

fn unique_fill_identities(legs: &[DeliveredFillLeg]) -> Result<()> {
    let mut identities = std::collections::BTreeSet::new();
    if legs
        .iter()
        .any(|leg| !identities.insert((&leg.order, leg.trade_id)))
    {
        return Err("duplicate fill fields inside one private packet".into());
    }
    Ok(())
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
    unique_fill_identities(legs)?;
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
/// The two points of a one-axis diffusion factor whose symmetric points
/// `mean[axis] ± step` would leave the support {v ≥ 0} of the axis' own
/// variance field `v` (a bounded diffusion such as σ²(1 − x²) near ±1).
/// None: both symmetric points are inside and the cubature is unchanged.
/// Otherwise ((low, low_mass), (high, high_mass)) with low·high = step²,
/// masses summing to `mass` in the ratio high : low, so the pair has the
/// same mean and variance as the symmetric one, and both points inside the
/// support (Bhatia–Davis: possible when step² is below the product of the
/// two distances to its ends). A step beyond that is a mesh too coarse for
/// the bounded axis: a compute refusal, never a point outside it.
fn bounded_pair(
    variance: &Affine,
    mean: &[f64],
    axis: usize,
    step: f64,
    mass: f64,
) -> Result<Option<((f64, f64), (f64, f64))>> {
    let mut at = mean.to_vec();
    let mut value = |x: f64| -> Result<f64> {
        at[axis] = x;
        variance.at(&at)
    };
    let centre = mean[axis];
    if !(value(centre)? >= 0.0) {
        return Err(format!(
            "{}: diffusion mean outside its variance support",
            qvi::COMPUTE_DEADLINE
        ));
    }
    let inside = |v: f64| v >= 0.0;
    let low_ok = inside(value(centre - step)?);
    let high_ok = inside(value(centre + step)?);
    if low_ok && high_ok {
        return Ok(None);
    }
    // Distance from the centre to the end of the support towards `sign`,
    // by bisection between an inside and an outside point.
    let mut room = |sign: f64| -> Result<f64> {
        let (mut inner, mut outer) = (0.0_f64, step);
        while inside(value(centre + sign * outer)?) {
            outer *= 2.0;
            if !outer.is_finite() || outer > 1e300 {
                return Ok(f64::INFINITY);
            }
        }
        for _ in 0..200 {
            let middle = 0.5 * (inner + outer);
            if middle <= inner || middle >= outer {
                break;
            }
            if inside(value(centre + sign * middle)?) {
                inner = middle;
            } else {
                outer = middle;
            }
        }
        Ok(inner)
    };
    let shrink = 1.0 - f64::EPSILON * 1024.0;
    let (low, high) = if !low_ok && !high_ok {
        let (lo, hi) = (room(-1.0)? * shrink, room(1.0)? * shrink);
        // Both ends are near: the product of the distances bounds step².
        if lo * hi < step * step {
            return Err(format!(
                "{}: diffusion step exceeds the bounded axis' moment bound; refine model maximum_step",
                qvi::COMPUTE_DEADLINE
            ));
        }
        // Any low in [step²/hi, lo] puts both points inside; the one
        // nearest the symmetric step.
        let low = step.clamp(step * step / hi, lo);
        (low, step * step / low)
    } else if !low_ok {
        let low = room(-1.0)? * shrink;
        (low, step * step / low)
    } else {
        let high = room(1.0)? * shrink;
        (step * step / high, high)
    };
    if !(low > 0.0 && high > 0.0 && low.is_finite() && high.is_finite())
        || !inside(value(centre - low)?)
        || !inside(value(centre + high)?)
    {
        return Err(format!(
            "{}: diffusion step exceeds the bounded axis' moment bound; refine model maximum_step",
            qvi::COMPUTE_DEADLINE
        ));
    }
    let total = low + high;
    Ok(Some(((low, mass * high / total), (high, mass * low / total))))
}
/// Whether `field` reads coordinate `axis` only (constant, linear and
/// product terms in it), so its support does not depend on other state.
fn single_axis(field: &Affine, axis: usize) -> bool {
    field.coefficients.iter().enumerate().all(|(j, c)| j == axis || *c == 0.0)
        && field.nonlinear.iter().all(|term| match term {
            Nonlinear::Product { left, right } => single_axis(left, axis) && single_axis(right, axis),
            _ => false,
        })
}

/// The ends of the support {v >= 0} of a one-axis variance field `v`
/// around `coordinates[axis]`, if both are finite (a bounded diffusion);
/// None for a field without an end within 2^40 of the coordinate.
fn support_ends(variance: &Affine, coordinates: &[f64], axis: usize) -> Result<Option<(f64, f64)>> {
    if variance.nonlinear.is_empty() {
        return Ok(None);
    }
    let mut at = coordinates.to_vec();
    let centre = coordinates[axis];
    let mut value = |x: f64| -> Result<f64> {
        at[axis] = x;
        variance.at(&at)
    };
    if !(value(centre)? >= 0.0) {
        return Ok(None);
    }
    let mut end = |sign: f64| -> Result<Option<f64>> {
        let (mut inner, mut outer) = (0.0_f64, 1.0_f64);
        while value(centre + sign * outer)? >= 0.0 {
            outer *= 2.0;
            if outer > (1u64 << 40) as f64 {
                return Ok(None);
            }
        }
        for _ in 0..200 {
            let middle = 0.5 * (inner + outer);
            if middle <= inner || middle >= outer {
                break;
            }
            if value(centre + sign * middle)? >= 0.0 {
                inner = middle;
            } else {
                outer = middle;
            }
        }
        Ok(Some(centre + sign * inner))
    };
    Ok(match (end(-1.0)?, end(1.0)?) {
        (Some(low), Some(high)) => Some((low, high)),
        _ => None,
    })
}
fn nonnegative_joint(value: f64) -> Result<f64> {
    if !value.is_finite() || value < 0.0 {
        Err("invalid joint generator rate".into())
    } else {
        Ok(value)
    }
}
pub(super) fn joint_wealth(p: &JointPosterior) -> f64 {
    let mut total = 0.0_f64;
    let mut correction = 0.0_f64;
    for branch in &p.branches {
        let reward = branch.mass * branch.accrued_wealth;
        let next = total + reward;
        correction += if total.abs() >= reward.abs() {
            (total - next) + reward
        } else {
            (reward - next) + total
        };
        total = next;
    }
    total + correction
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
    pub(super) fn joint_silent_step_with(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
        tail: f64,
    ) -> Result<(JointPosterior, qvi::cell_enclosure::Interval, f64)> {
        let mut measure = JointBranchMeasure::new(law.maximum_branches)
            .retain_bounded()
            .with_pooled_sweeps()
            .with_observed_public()
            .at_stage("silence", end);
        self.accumulate_joint_point_row(law, prior, flow, dt, end, true, tail, &mut measure)?;
        let escaped = measure.escaped();
        let approximation = measure.approximated();
        let mut result = prior.with_branches(measure.into_belief());
        result.time = end;
        Ok((result, escaped, approximation))
    }

    fn bounded_joint_point_step(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
        observed_silence: bool,
        tail: f64,
    ) -> Result<(JointPosterior, qvi::cell_enclosure::Interval, f64)> {
        let mut measure = JointBranchMeasure::new(law.maximum_branches).retain_bounded().with_pooled_sweeps()
            .with_observed_public();
        self.accumulate_joint_point_row(law, prior, flow, dt, end, observed_silence, tail, &mut measure)?;
        let escaped = measure.escaped();
        let approximation = measure.approximated();
        let mut result = prior.with_branches(measure.into_belief());
        result.time = end;
        Ok((result, escaped, approximation))
    }

    /// The start of a uniformized step: per-θ atoms with the anonymous
    /// count law advanced over the whole step, the largest jump hazard among
    /// them (the first uniformization rate), and the mass the bounded
    /// projection of the atoms omitted.
    pub(super) fn uniformization_start(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        observed_silence: bool,
        memo: &SourceRowMemo,
    ) -> Result<(JointPosterior, f64, qvi::cell_enclosure::Interval)> {
        let mut start = JointBranchMeasure::new(law.maximum_branches).retain_bounded();
        let mut rate = 0.0_f64;
        for branch in &prior.branches {
            for (i, pi) in branch.theta.probabilities()?.into_iter().enumerate() {
                if pi == 0.0 {
                    continue;
                }
                let mut source = self.joint_point(branch, i, positive_product(branch.mass, pi)?)?;
                let public_rate = law.delivery.hypotheses[i].public_rates[0];
                source.advance_public_counts(public_rate, dt, observed_silence)?;
                rate = rate.max(self.joint_source_row(law, &source, flow, i, Some(memo))?.hazard);
                start.insert(source)?;
            }
        }
        let escaped = start.escaped();
        Ok((prior.with_branches(start.into_belief()), rate, escaped))
    }
    fn accumulate_joint_point_row(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
        observed_silence: bool,
        tail: f64,
        measure: &mut JointBranchMeasure,
    ) -> Result<()> {
        self.accumulate_absorbing(law, prior, flow, dt, end, observed_silence, tail, measure, None)
    }
    /// Apply the silent or unconditional chain. Marked absorption integrates
    /// the instantaneous emission rate against each stage's occupation time.
    #[allow(clippy::too_many_arguments)]
    fn accumulate_absorbing(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
        observed_silence: bool,
        tail: f64,
        measure: &mut JointBranchMeasure,
        mut absorb: Option<&mut dyn FnMut(&JointPosterior, f64) -> Result<()>>,
    ) -> Result<()> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::PointRows);
        // The Poisson series is cut where its tail is below the release's
        // numerical tolerance (`Propagation::tolerance`); the cut mass is
        // escaped on a bounded measure, in the step's error account.
        // A measure without an escape account (an unobserved interval, which
        // must conserve mass to rounding) keeps the series to rounding.
        let tail_bound = if measure.bounded() && tail.is_finite() && tail > 0.0 {
            tail
        } else {
            f64::EPSILON
        };
        if !dt.is_finite() || dt <= 0.0 {
            return Err("invalid joint point step".into());
        }
        let memo = SourceRowMemo::default();
        // Unfilled sweeps are pooled only where their error has an account.
        let pooled = measure.pools();
        let observed_public = measure.observes_public();
        if absorb.is_none()
            && self.theta_chain_step(law, prior, flow, dt, observed_public && observed_silence, tail_bound, &memo, measure)?
        {
            return Ok(());
        }
        let (start, rate, start_escaped) =
            self.uniformization_start(law, prior, flow, dt, observed_silence, &memo)?;
        if start_escaped.upper > 0.0 {
            measure.escape(start_escaped)?;
        }
        birth_clock::propagate(start, rate, dt, tail_bound, measure,
            |measure, current, weight, occupation, stop, departure_upper| {
            for branch in &current.branches {
                let mut term = branch.clone();
                term.mass = positive_product(term.mass, weight)?;
                if term.mass > 0.0 {
                    measure.insert(term)?;
                }
            }
            if occupation > 0.0 && let Some(sink) = absorb.as_mut() {
                sink(current, occupation)?;
            }
            if stop && departure_upper > 0.0 && measure.bounded() {
                let reach = current.branches.iter().try_fold(0.0, |sum, branch| {
                    super::numeric::nonnegative_add_upper(sum, branch.mass)
                })?;
                measure.escape(qvi::cell_enclosure::Interval {
                        lower: 0.0,
                        upper: super::numeric::nonnegative_product_upper(departure_upper, reach)?,
                })?;
            }
            Ok(())
        }, |measure, current, uniform, departure_upper| {
            let mut next = JointBranchMeasure::new(law.maximum_branches).retain_bounded();
            let (projected, approximated) = self.visit_joint_point_row_memo(law, &current, flow, uniform, end, observed_silence, pooled, observed_public, &memo, |_, branch| {
                if branch.pending.len() > law.maximum_pending {
                    return next.escape(qvi::cell_enclosure::Interval::point(branch.mass));
                }
                next.insert(branch)
            })?;
            let omitted = next.escaped().add(projected)?.upper;
            if omitted > 0.0 {
                measure.escape(qvi::cell_enclosure::Interval { lower: 0.0, upper: super::numeric::nonnegative_product_upper(omitted, departure_upper)? })?;
            }
            // A pooled successor enters every later term, whose total
            // weight is at most the probability of this departure.
            if approximated > 0.0 {
                measure.approximate(super::numeric::nonnegative_product_upper(approximated, departure_upper)?)?;
            }
            let next = current.with_branches(next.into_belief());
            if next.branches.is_empty() {
                return Ok(None);
            }
            let rate = self.reached_rate(law, &next, flow, &memo)?;
            Ok(Some((next, rate)))
        })
    }

    /// The chain of `accumulate_absorbing` when no branch has an own order,
    /// command, pending notification, unnotified receipt, path-risk state or
    /// interval wealth, and every source row's only jumps are θ switches
    /// with zero wealth (no mark or physical row; public sweeps, if any, are
    /// observed events killed by the silence, `PublicSweeps::Observed`).
    /// A jump then changes θ alone, so the uniformized chain acts on each
    /// branch's θ vector: the same Poisson series, cut by the same birth
    /// clock bound with its departure mass escaped, applied to the
    /// substochastic matrix P = I + M/U (U the branch's largest θ hazard)
    /// instead of one JointBranch per θ path. Returns false, having inserted
    /// nothing, when any branch has another jump.
    #[allow(clippy::too_many_arguments)]
    fn theta_chain_step(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        public_observed: bool,
        tail_bound: f64,
        memo: &SourceRowMemo,
        measure: &mut JointBranchMeasure,
    ) -> Result<bool> {
        use qvi::cell_enclosure::Interval;
        let h = self.hidden_states;
        if law.fifo.as_ref().is_some_and(|params| params.flow == flow) && !public_observed {
            return Ok(false);
        }
        struct Plan<'a> {
            branch: &'a JointBranch,
            hazards: Vec<f64>,
            rates: Vec<Vec<f64>>,
        }
        let mut plans = Vec::with_capacity(prior.branches.len());
        for branch in &prior.branches {
            qvi::check_decision_deadline()?;
            if !branch.pending.is_empty()
                || branch.order_keys.iter().any(Option::is_some)
                || !branch.commands.is_empty()
                || !branch.command_effects.is_empty()
                || !branch.unnotified.is_empty()
                || branch.path_risk.is_some()
                || branch.accrued_wealth_bounds != Interval::point(branch.accrued_wealth)
            {
                return Ok(false);
            }
            let f = self.joint_flow(&branch.state, flow)?;
            if f.scheduled.is_some() {
                return Ok(false);
            }
            let mut hazards = vec![0.0; h];
            let mut rates = vec![vec![0.0; h]; h];
            for i in 0..h {
                let point = self.joint_point(branch, i, 1.0)?;
                let row = self.joint_source_row(law, &point, flow, i, Some(memo))?;
                if !row.rows.physical.is_empty()
                    || row.rows.marks.iter().any(Option::is_some)
                    || row.rows.hidden.len() != h
                    || row.rows.theta != i
                {
                    return Ok(false);
                }
                for j in 0..h {
                    let rate = row.rows.hidden[j];
                    if j != i && rate > 0.0 {
                        if f.hidden_wealth[i][j].at(&point.state.coordinates)? != 0.0 {
                            return Ok(false);
                        }
                        rates[i][j] = rate;
                    }
                }
                hazards[i] = row.hazard;
            }
            plans.push(Plan { branch, hazards, rates });
        }
        // The cut tails of all branches, escaped once as one [0, upper].
        let mut departed = 0.0_f64;
        for plan in plans {
            let branch = plan.branch;
            let mut current = Vec::with_capacity(h);
            for pi in branch.theta.probabilities()? {
                current.push(if pi == 0.0 { 0.0 } else { positive_product(branch.mass, pi)? });
            }
            let uniform = plan.hazards.iter().copied().fold(0.0_f64, f64::max);
            let mut reached = vec![0.0; h];
            if dt == 0.0 || uniform == 0.0 {
                reached.clone_from(&current);
            } else {
                let mut step = vec![vec![0.0; h]; h];
                for i in 0..h {
                    let exit = plan.hazards[i] / uniform;
                    if exit > 1.0 {
                        return Err(UNIFORMIZATION_BELOW_HAZARD.into());
                    }
                    let remaining = 1.0 - exit;
                    if !remaining.is_finite() || remaining < 0.0 {
                        return Err("joint propagation step exceeds positive generator bound".into());
                    }
                    step[i][i] = remaining;
                    for j in 0..h {
                        if j != i && plan.rates[i][j] > 0.0 {
                            let probability = plan.rates[i][j] / uniform;
                            if probability == 0.0 {
                                return Err("physical transition probability underflow".into());
                            }
                            step[i][j] = probability;
                        }
                    }
                }
                let mut clock = birth_clock::BirthClock::default();
                loop {
                    let (endpoint, _) = clock.weights(uniform, dt)?;
                    let departure_upper = clock.departure_upper();
                    let stop = departure_upper <= tail_bound;
                    qvi::profile::tally(qvi::profile::Stage::UniformTerm);
                    for (total, mass) in reached.iter_mut().zip(&current) {
                        if *mass > 0.0 {
                            *total += positive_product(*mass, endpoint)?;
                        }
                    }
                    if stop {
                        if departure_upper > 0.0 && measure.bounded() {
                            let reach = current.iter().try_fold(0.0, |sum, mass| {
                                super::numeric::nonnegative_add_upper(sum, *mass)
                            })?;
                            departed = super::numeric::nonnegative_add_upper(
                                departed,
                                super::numeric::nonnegative_product_upper(departure_upper, reach)?,
                            )?;
                        }
                        break;
                    }
                    let mut next = vec![0.0; h];
                    for i in 0..h {
                        if current[i] == 0.0 {
                            continue;
                        }
                        for j in 0..h {
                            if step[i][j] > 0.0 {
                                next[j] += positive_product(current[i], step[i][j])?;
                            }
                        }
                    }
                    if next.iter().all(|mass| *mass == 0.0) {
                        break;
                    }
                    current = next;
                }
            }
            for (j, mass) in reached.into_iter().enumerate() {
                if mass > 0.0 {
                    measure.insert(self.joint_point(branch, j, mass)?)?;
                }
            }
        }
        if departed > 0.0 {
            measure.escape(Interval { lower: 0.0, upper: departed })?;
        }
        Ok(true)
    }

    fn reached_rate(&self, law: &JointLaw, prior: &JointPosterior, flow: &str, memo: &SourceRowMemo) -> Result<f64> {
        let mut maximum = 0.0_f64;
        for b in &prior.branches {
            qvi::check_decision_deadline()?;
            for (i, p) in b.theta.probabilities()?.into_iter().enumerate() {
                if p > 0.0 {
                    let point = self.joint_point(b, i, 1.0)?;
                    maximum = maximum.max(self.joint_source_row(law, &point, flow, i, Some(memo))?.hazard);
                }
            }
        }
        Ok(maximum)
    }
    #[allow(clippy::too_many_arguments)]
    fn visit_joint_point_row_memo(
        &self, law: &JointLaw, prior: &JointPosterior, flow: &str, uniform: f64, end: f64,
        observed_silence: bool,
        pool_unfilled: bool,
        observed_public: bool,
        memo: &SourceRowMemo,
        mut visit: impl FnMut(&JointBranch, JointBranch) -> Result<()>,
    ) -> Result<(qvi::cell_enclosure::Interval, f64)> {
        use qvi::cell_enclosure::Interval;
        let mut escaped = Interval::point(0.0);
        // L1 approximation mass of pooled successors, per unit chain step.
        let mut approximation = 0.0_f64;
        let _timer = qvi::profile::stage(qvi::profile::Stage::PointRowVisit);
        for branch in &prior.branches {
            qvi::check_decision_deadline()?;
            for (i, pi) in branch.theta.probabilities()?.into_iter().enumerate() {
                if pi == 0.0 {
                    continue;
                }
                let source = self.joint_point(branch, i, positive_product(branch.mass, pi)?)?;
                // Rates at the state's own coordinates, the ones its
                // emissions and successors use. The memory's decay inside a
                // step is frozen at the endpoint, an error the hazard step
                // bound keeps at its earlier level (a bound at the memory's
                // e-folding time made the live filter fall behind ingress).
                let row = self.joint_source_row(law, &source, flow, i, Some(memo))?;
                let rows = &row.rows;
                let exit = row.hazard / uniform;
                if exit > 1.0 {
                    return Err(UNIFORMIZATION_BELOW_HAZARD.into());
                }
                let remaining = 1.0 - exit;
                if !remaining.is_finite() || remaining < 0.0 {
                    return Err("joint propagation step exceeds positive generator bound".into());
                }
                if remaining > 0.0 {
                    let mut stay = source.clone();
                    stay.mass = positive_product(stay.mass, remaining)?;
                    visit(&source, stay)?;
                }
                let mut unit = source.clone();
                unit.mass = 1.0;
                let key = super::key_bytes::to_key(&unit).map_err(|e| format!("physical row key: {e}"))?;
                let mut apply = |mut next: JointBranch| {
                    let probability = next.mass / uniform;
                    if next.mass > 0.0 && probability == 0.0 {
                        return Err("physical transition probability underflow".into());
                    }
                    next.mass = positive_product(source.mass, probability)?;
                    visit(&source, next)
                };
                let weighted_escape = |rate: Interval| {
                    rate.div_positive(Interval::point(uniform))?.mul(Interval::point(source.mass))
                };
                let weighted_approximation = |rate: f64| -> Result<f64> {
                    super::numeric::nonnegative_product_upper(
                        Interval::point(rate).div_positive(Interval::point(uniform))?.upper, source.mass)
                };
                if let Some((destinations, rate, pooled)) = memo.successors.borrow().get(&key) {
                    qvi::profile::tally(qvi::profile::Stage::PhysicalRowReused);
                    for next in destinations {
                        apply(next.clone())?;
                    }
                    escaped = escaped.add(weighted_escape(*rate)?)?;
                    approximation = super::numeric::nonnegative_add_upper(approximation, weighted_approximation(*pooled)?)?;
                    continue;
                }
                let cache = memo.successors.borrow().len() < law.maximum_branches;
                qvi::profile::tally(qvi::profile::Stage::PhysicalRowGenerated);
                let mut destinations = Vec::new();
                let (rate, pooled) = self.visit_off_diagonal(law, flow, &unit, i, 1.0, end, observed_silence, pool_unfilled, observed_public, rows, |next| {
                    if cache {
                        destinations.push(next.clone());
                    }
                    apply(next)
                })?;
                if cache {
                    memo.successors.borrow_mut().insert(key, (destinations, rate, pooled));
                }
                escaped = escaped.add(weighted_escape(rate)?)?;
                approximation = super::numeric::nonnegative_add_upper(approximation, weighted_approximation(pooled)?)?;
            }
        }
        Ok((escaped, approximation))
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_off_diagonal(
        &self, law: &JointLaw, flow: &str, source: &JointBranch, i: usize, dt: f64,
        end: f64, observed_silence: bool, pool_unfilled: bool, observed_public: bool, rows: &SourceRates,
        mut emit: impl FnMut(JointBranch) -> Result<()>,
    ) -> Result<(qvi::cell_enclosure::Interval, f64)> {
        let f = self.joint_flow(&source.state, flow)?;
        let rates_at = &source.state.coordinates;
        // Observation-driven public market: on a covered interval a public
        // sweep is an observed event (killed by silence, applied at its
        // receipt by `observed_public_sweep`); uncovered, it stays hidden
        // but births no anonymous receipt.
        let public = match (observed_public, observed_silence) {
            (false, _) => PublicSweeps::Hidden,
            (true, true) => PublicSweeps::Observed,
            (true, false) => PublicSweeps::Unreported,
        };
        let hidden = self.joint_hidden_jumps(law, flow, source, rates_at, Some(rows), i, dt, end, pool_unfilled, public, |next, _, _, _| {
            emit(next)
        })?;
        // No source coverage: emissions do not kill mass. Use the same
        // already-advanced physical branch, not a second propagation.
        if observed_silence {
            return Ok(hidden);
        }
        for (k, pending) in source.pending.iter().enumerate() {
            let phases = &law.delivery.hypotheses[i];
            if !pending.public_received && !pending.public_lost {
                let rate = phases.public_rates[pending.phase];
                if rate > 0.0 {
                    let mut emitted = source.clone();
                    emitted.mass =
                        positive_product(positive_product(emitted.mass, dt)?, rate)?;
                    emitted.pending[k].public_lost = true;
                    emit(emitted)?;
                }
            }
            for arrival in private_arrivals(law, pending)? {
                let rate = arrival.rates[i];
                if rate == 0.0 {
                    continue;
                }
                let mut emitted = source.clone();
                emitted.mass = positive_product(positive_product(emitted.mass, dt)?, rate)?;
                apply_private_loss(
                    &mut emitted.pending[k],
                    arrival.leg,
                    arrival.quantity_atoms,
                    arrival.completion,
                )?;
                emit(emitted)?;
            }
        }
        for (index, mark) in f.observations.iter().enumerate() {
            if law.physical_event(source.state.mode, flow, &mark.label).is_some()
            {
                continue;
            }
            self.immediate_mark_row_with(law, flow, source, rates_at, i, mark, Some(rows.marks[index].as_deref()), dt, |next, _| {
                emit(next)
            })?;
        }
        Ok(hidden)
    }

    /// Public FIFO sweeps out of one source. With `pool_unfilled` (the
    /// caller keeps an escape account), the sweeps of one receipt bin that
    /// fill none of our orders are one successor: they leave the execution
    /// state, the mode and the price reset unchanged and differ only in the
    /// memory jump `beta * g(q)`, so the successor jumps by the conditional
    /// mean of `g` over the pooled quantities (Rao-Blackwellised over the
    /// mark) and its cohort carries the pooled interval, whose exact
    /// quantity the receipt still conditions on. The intensity is linear in
    /// the memory with nonnegative kernels, so on every path the pooled
    /// intensity is at least `s * sum_k A_eck * beta_k * g_bar * e^(-beta_k t)`
    /// and the future path law of a jump `g` against the pooled `g_bar`
    /// satisfies KL <= s (g - g_bar)^2 sum_ek A_eck / g_bar. By Pinsker and
    /// convexity the pooled successor's total-variation error is at most
    /// `E|g - g_bar| sqrt(s sum A / (2 g_bar))`, s the largest intensity
    /// scale. The represented successor is not a submeasure of the exact
    /// one, so the error is returned separately from the escaped rate, as
    /// the rate of an L1 bound on the signed difference (twice the TV). A
    /// caller that cannot carry it (`pool_unfilled` false) keeps every cell.
    #[allow(clippy::too_many_arguments)]
    fn live_sweep_jumps(
        &self, law: &JointLaw, params: &super::market::FifoParameters, branch: &JointBranch,
        rates_at: &[f64], theta: usize, dt: f64, end: f64, pool_unfilled: bool, unreported: bool,
        observed_arrival: bool,
        mut emit: impl FnMut(JointBranch, Option<(&str, Option<SweepQuantity>)>, f64, f64) -> Result<()>,
    ) -> Result<(qvi::cell_enclosure::Interval, f64)> {
        // An unreported sweep (uncovered interval) has no later public
        // receipt; an observed arrival (first arrival under the
        // observation-driven law) is its own report, emitted with its mark.
        let public_label = |label: &String| (!unreported && !observed_arrival).then(|| label.clone());
        let mark_of = |binding: &PhysicalEventBinding| -> Option<(String, Option<SweepQuantity>)> {
            if observed_arrival {
                Some((binding.label.clone(), binding.sweep))
            } else {
                unnotified::anonymous_label(law, binding).map(|(l, s)| (l.to_owned(), s))
            }
        };
        use qvi::cell_enclosure::Interval;
        let mut escaped = Interval::point(0.0);
        // Rate of the L1 mass by which pooled successors may differ from the
        // exact ones (two-sided; not omitted mass).
        let mut approximation = 0.0_f64;
        let scale = law.intensity_scales.get(theta).copied().unwrap_or(1.0);
        let largest_scale = law.intensity_scales.iter().fold(1.0_f64, |m, s| m.max(*s));
        for (channel, side, prefix) in [(0, -1, "tb"), (1, 1, "ts")] {
            let field = &params.rates[channel];
            let intensity = nonnegative_joint(field.at(rates_at)?)?;
            if intensity == 0.0 { continue; }
            let [Nonlinear::HawkesMark { parameters, memory_axes, .. }] = field.nonlinear.as_slice() else {
                return Err("public FIFO intensity has no Hawkes source".into());
            };
            let positions = branch.resting_positions(law, params, side, theta)?;
            let thresholds: Vec<_> = positions.iter().map(|p| (p.ahead, p.remaining)).collect();
            // A sweep that fills none of our orders leaves the execution
            // state and its mode unchanged: its transport and price reset
            // are the same for every quantity cell of this branch and
            // channel, so they are built once (before, once per cell and
            // allocation: the bulk of a no-order public Shadow's filter).
            let mut unfilled: Option<(super::parametric::CatalogTransport, Reset)> = None;
            let source_law = parameters.channels.get(channel).ok_or("FIFO source absent")?;
            // sum_e sum_k A_eck: every Hawkes channel this channel's memory excites.
            let excitation_sum = parameters.excitation.iter()
                .map(|row| row.get(channel).map_or(0.0, |a| a.iter().sum::<f64>()))
                .sum::<f64>();
            // With no own order on the swept side every sweep is unfilled:
            // a bin's pooled statistics are the law's, computed once.
            let whole_bins = if pool_unfilled && thresholds.is_empty() { Some(law.pooled_bins(params)?) } else { None };
            for (bin, cells) in params.cells[channel].iter().enumerate() {
                let label = format!("{prefix}:v{bin}");
                // (run statistics, rate) of the pooled successors of this bin.
                let mut runs: Vec<(PooledRun, f64)> = Vec::new();
                if let Some(Some(run)) = whole_bins.and_then(|bins| bins.get(channel)).and_then(|bins| bins.get(bin)) {
                    let rate = nonnegative_joint((run.probability * scale) * intensity)?;
                    if rate > 0.0 {
                        runs.push((*run, rate));
                    } else {
                        let mass = law.sweep_marks[channel].quantity_mass_enclosure(0, run.lower, run.upper)?;
                        escaped = escaped.add(mass.mul(Interval::point(scale))?.mul(Interval::point(intensity))?)?;
                    }
                } else {
                // (lower, upper, probability, rate) of the unfilled pieces, in order.
                let mut pooled: Vec<(i64, Option<i64>, f64, f64)> = Vec::new();
                for cell in cells {
                    let memory = parameters.channels[channel]
                        .conditional_excitation(cell.lower, cell.upper)?;
                    let marks = &law.sweep_marks[channel];
                    let mut project = |lower, upper| -> Result<()> {
                        let mass = marks.quantity_mass_enclosure(0, lower, upper)?;
                        let rate = mass.mul(Interval::point(scale))?.mul(Interval::point(intensity))?;
                        escaped = escaped.add(rate)?;
                        Ok(())
                    };
                    let remainder = super::market::visit_fifo_allocations(&thresholds, cell.lower, cell.upper, params.maximum_outcomes, marks,
                        |lower, upper, fills| {
                            let probability = if lower == cell.lower && upper == cell.upper { cell.probability } else {
                                law.sweep_marks[channel].quantity_interval_mass_below_range(0, lower, upper)?
                            };
                            let rate = nonnegative_joint((probability * scale) * intensity)?;
                            if rate == 0.0 { return project(lower, upper); }
                            if pool_unfilled && fills.iter().all(|quantity| *quantity == 0) {
                                pooled.push((lower, upper, probability, rate));
                                return Ok(());
                            }
                            let mut lots = Vec::new();
                            let mut legs = Vec::new();
                            for (order, quantity) in positions.iter().zip(fills) {
                                if quantity == 0 { continue; }
                                lots.push((order.slot, quantity, order.command));
                                legs.push(NotificationLeg { slot: order.slot, command: order.command,
                                    quantity_atoms: quantity.checked_mul(law.lot_atoms).ok_or("FIFO quantity overflow")?,
                                    price_offset_atoms: 0 });
                            }
                            let (transport, mut reset) = if lots.is_empty() {
                                if unfilled.is_none() {
                                    let mut transport = branch.execution_transport(law)?;
                                    transport.apply_sweep(side, &lots)?;
                                    let reset = transport.price_reset(law, branch.state.mode, branch.state.mode, self.dimension)?;
                                    unfilled = Some((transport, reset));
                                }
                                let (transport, reset) = unfilled.as_ref().ok_or("unfilled sweep transport absent")?;
                                (transport.clone(), reset.clone())
                            } else {
                                let mut transport = branch.execution_transport(law)?;
                                transport.apply_sweep(side, &lots)?;
                                let mode = law.transport_destinations(&transport.state).next().ok_or("FIFO destination absent")?;
                                let reset = transport.price_reset(law, branch.state.mode, mode, self.dimension)?;
                                (transport, reset)
                            };
                            for (&axis, &beta) in memory_axes[channel].iter().zip(&parameters.beta) {
                                reset.shift[axis] = beta * memory;
                            }
                            if !legs.is_empty() {
                                reset.shift[params.loss_axis] = -(transport.state.inventory_lots.unsigned_abs() as f64) * params.reserve_per_lot;
                            }
                            let binding = PhysicalEventBinding { mode: branch.state.mode, flow: params.flow.clone(),
                                label: label.clone(), public_label: public_label(&label), sweep: Some(SweepQuantity {
                                    channel, side: -side, lower, upper
                                }), completion: None, fill_legs: legs, destination_slots: transport.destination_slots,
                                destination_commands: transport.destination_commands, effect_guard: vec![],
                                priority_guard: vec![], price_guard: vec![] };
                            for destination in self.joint_physical_path(law, branch, &binding, Some(transport.state),
                                || law.sweep_reference(&binding), &reset, field, field, theta, end,
                                positive_product(positive_product(branch.mass, dt)?, rate)?)? {
                                let phase = destination.pending.get(branch.pending.len()).map_or(1.0, |p| law.delivery.hypotheses[theta].initial[p.phase]);
                                let mark = mark_of(&binding);
                        emit(destination, mark.as_ref().map(|(l, s)| (l.as_str(), *s)), rate, phase)?;
                            }
                            Ok(())
                        })?;
                    if let Some((lower, upper)) = remainder {
                        project(lower, upper)?;
                    }
                }
                // Contiguous runs of unfilled pieces become one successor each.
                let mut start = 0;
                while start < pooled.len() {
                    let mut stop = start + 1;
                    while stop < pooled.len()
                        && pooled[stop - 1].1.and_then(|hi| hi.checked_add(1)) == Some(pooled[stop].0)
                    {
                        stop += 1;
                    }
                    let run = &pooled[start..stop];
                    start = stop;
                    let pieces: Vec<_> = run.iter().map(|&(lo, hi, p, _)| (lo, hi, p)).collect();
                    let rate = run.iter().map(|piece| piece.3).sum::<f64>();
                    if !rate.is_finite() || rate <= 0.0 {
                        return Err("pooled public sweep has no rate".into());
                    }
                    runs.push((PooledRun::of(source_law, &pieces)?, rate));
                }
                }
                for (run, rate) in runs {
                    let PooledRun { lower, upper, g_bar, deviation, .. } = run;
                    let error = (deviation * (largest_scale * excitation_sum / (2.0 * g_bar)).sqrt()
                        * (1.0 + 16.0 * f64::EPSILON)).min(1.0);
                    if !error.is_finite() || error < 0.0 {
                        return Err("invalid pooled public sweep error bound".into());
                    }
                    // TV of the pooled successor's future law, as an L1 mass
                    // of the signed difference: twice the TV.
                    approximation = super::numeric::nonnegative_add_upper(approximation,
                        super::numeric::nonnegative_product_upper(rate, 2.0 * error)?)?;
                    if unfilled.is_none() {
                        let mut transport = branch.execution_transport(law)?;
                        transport.apply_sweep(side, &[])?;
                        let reset = transport.price_reset(law, branch.state.mode, branch.state.mode, self.dimension)?;
                        unfilled = Some((transport, reset));
                    }
                    let (transport, reset) = unfilled.as_ref().ok_or("unfilled sweep transport absent")?;
                    let (transport, mut reset) = (transport.clone(), reset.clone());
                    for (&axis, &beta) in memory_axes[channel].iter().zip(&parameters.beta) {
                        reset.shift[axis] = beta * g_bar;
                    }
                    let binding = PhysicalEventBinding { mode: branch.state.mode, flow: params.flow.clone(),
                        label: label.clone(), public_label: public_label(&label), sweep: Some(SweepQuantity {
                            channel, side: -side, lower, upper
                        }), completion: None, fill_legs: vec![], destination_slots: transport.destination_slots,
                        destination_commands: transport.destination_commands, effect_guard: vec![],
                        priority_guard: vec![], price_guard: vec![] };
                    for destination in self.joint_physical_path(law, branch, &binding, Some(transport.state),
                        || law.sweep_reference(&binding), &reset, field, field, theta, end,
                        positive_product(positive_product(branch.mass, dt)?, rate)?)? {
                        let phase = destination.pending.get(branch.pending.len()).map_or(1.0, |p| law.delivery.hypotheses[theta].initial[p.phase]);
                        let mark = mark_of(&binding);
                        emit(destination, mark.as_ref().map(|(l, s)| (l.as_str(), *s)), rate, phase)?;
                    }
                }
            }
        }
        escaped.lower = escaped.lower.max(0.0);
        Ok((escaped, approximation))
    }

    /// Shared latent transitions. `rate` and `phase_weight` are emitted
    /// separately so the CME can enclose their product before any rounding.
    #[allow(clippy::too_many_arguments)]
    fn joint_hidden_jumps(
        &self,
        law: &JointLaw,
        flow: &str,
        source: &JointBranch,
        rates_at: &[f64],
        rows: Option<&SourceRates>,
        i: usize,
        dt: f64,
        end: f64,
        pool_unfilled: bool,
        public: PublicSweeps,
        mut emit: impl FnMut(
            JointBranch,
            Option<(&str, Option<SweepQuantity>)>,
            f64,
            f64,
        ) -> Result<()>,
    ) -> Result<(qvi::cell_enclosure::Interval, f64)> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::HiddenJumps);
        let f = self.joint_flow(&source.state, flow)?;
        if rows.is_some_and(|rows| {
            rows.theta != i
                || rows.hidden.len() != self.hidden_states
                || rows.marks.len() != f.observations.len()
        }) {
            return Err("source row rates of another source".into());
        }
        for j in 0..self.hidden_states {
            if i == j {
                continue;
            }
            let rate = match rows {
                Some(rows) => rows.hidden[j],
                None => nonnegative_joint(f.hidden_rates[i][j].at(rates_at)?)?,
            };
            if rate > 0.0 {
                let wealth_delta = f.hidden_wealth[i][j].at(&source.state.coordinates)?;
                let next = self.joint_hidden_switch(law, source, j,
                    positive_product(positive_product(source.mass, dt)?, rate)?, wealth_delta)?;
                emit(next, None, rate, 1.0)?;
            }
        }
        let fifo = law.fifo.as_ref().filter(|params| params.flow == flow);
        let (escaped, approximation) = match fifo {
            Some(_) if public == PublicSweeps::Observed => (qvi::cell_enclosure::Interval::point(0.0), 0.0),
            Some(params) => self.live_sweep_jumps(law, params, source, rates_at, i, dt, end, pool_unfilled,
                public == PublicSweeps::Unreported, false, &mut emit)?,
            None => (qvi::cell_enclosure::Interval::point(0.0), 0.0),
        };
        let mut enabled = Vec::new();
        let physical = if let Some(rows) = rows {
            &rows.physical
        } else {
            for index in self.point_mark_indices(law, source, f)? {
                let mark = &f.observations[index];
                if let Some((event, _)) = law.physical_event(source.state.mode, flow, &mark.label) {
                    enabled.push((event, index));
                }
            }
            enabled.sort_unstable();
            &enabled
        };
        for &(event, index) in physical {
            let binding = &law.events[event];
            let mark = &f.observations[index];
            let recorded = rows.and_then(|rows| rows.marks[index].as_deref());
            qvi::profile::tally(qvi::profile::Stage::EventRowEnabled);
            for j in 0..self.hidden_states {
                let rate = match recorded {
                    Some(rates) => *rates.get(j).ok_or("source row rates dimension")?,
                    None => nonnegative_joint(mark.kernel[i][j].at(rates_at)?)?,
                };
                if rate > 0.0 {
                    for destination in self.joint_physical_path(
                        law,
                        source,
                        binding,
                        None,
                        || law.event_reference(event),
                        &mark.reset,
                        &mark.wealth[i][j],
                        &mark.kernel[i][j],
                        j,
                        end,
                        positive_product(positive_product(source.mass, dt)?, rate)?,
                    )? {
                        let weight = if destination.pending.len() > source.pending.len() {
                            law.delivery.hypotheses[j].initial
                                [destination.pending[source.pending.len()].phase]
                        } else {
                            1.0
                        };
                        emit(
                            destination,
                            unnotified::anonymous_label(law, binding),
                            rate,
                            weight,
                        )?;
                    }
                }
            }
        }
        let (sides, commands) = source.orders_and_commands(law)?;
        for activation in law.execution_activations(source.state.mode, sides, commands) {
            let rate = activation.rates_per_theta[i];
            if source.command_effects[activation.command] == CommandEffect::NotEffective
                && law.price_guards_match(
                    source.state.mode,
                    &source.state.coordinates,
                    &activation.price_guard,
                )?
                && rate > 0.0
            {
                let mut next = source.clone();
                next.mass = positive_product(positive_product(next.mass, dt)?, rate)?;
                next.activate_command(law, activation.command)?;
                emit(next, None, rate, 1.0)?;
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
                let mut next = source.clone();
                next.mass = positive_product(positive_product(next.mass, dt)?, *rate)?;
                next.pending[pending_index].phase = phase;
                emit(next, None, *rate, 1.0)?;
            }
        }
        Ok((escaped, approximation))
    }
}

// A live aggregate identifies its first and last native executions. Interior
// IDs need a venue membership law. Numeric containment alone is insufficient
// to positively identify those executions. The range still excludes IDs
// outside it. Private-only events carry no aggregate association contract.
fn is_print_endpoint(id: u64, (first, last): (u64, u64)) -> bool {
    id == first || id == last
}

impl JointBranch {
    fn print_owner(&self, id: u64) -> Option<usize> {
        self.pending.iter().position(|p| {
            p.public_range
                .is_some_and(|range| is_print_endpoint(id, range))
        })
    }

    fn possible_fill_owner(
        &self,
        law: &JointLaw,
        index: usize,
        id: u64,
        owner: Option<usize>,
    ) -> Result<bool> {
        let pending = &self.pending[index];
        Ok(law.delivery_mark(&pending.event)?.public_label.is_none()
            || (owner.is_none_or(|k| k == index)
                && pending
                    .public_range
                    .is_none_or(|(first, last)| first <= id && id <= last)))
    }
}

impl Model {
    /// Observation-driven public market (final design §3, §5.2): a public
    /// trade is the sweep itself, applied at its receipt to every branch and
    /// hidden hypothesis with its exact side and quantity: the FIFO map of
    /// that quantity on the branch's resting orders, the exact Hawkes memory
    /// jump beta * g(q), and the event density scale * lambda_c(x) * P(q).
    /// No anonymous receipt is born; own fills keep their private delivery.
    fn observed_public_sweep(
        &self,
        law: &JointLaw,
        params: &super::market::FifoParameters,
        prior: &JointPosterior,
        label: &str,
        trade: &crate::facts::PublicTrade,
        mut emit: impl FnMut(JointBranch) -> Result<()>,
    ) -> Result<()> {
        if trade.quantity <= 0 || trade.quantity % law.lot_atoms != 0 {
            return Err("public trade quantity is not a whole lot".into());
        }
        let q = trade.quantity / law.lot_atoms;
        // Channel 0 ("tb") consumes bids and reports side +1; channel 1
        // ("ts") consumes asks and reports side -1 (`live_sweep_jumps`).
        let (channel, side) = match trade.side {
            1 => (0usize, -1i8),
            -1 => (1usize, 1i8),
            _ => return Err("public trade side is not a sweep side".into()),
        };
        let field = params.rates.get(channel).ok_or("public FIFO channel absent")?;
        let [Nonlinear::HawkesMark { parameters, memory_axes, .. }] = field.nonlinear.as_slice() else {
            return Err("public FIFO intensity has no Hawkes source".into());
        };
        let marks = &law.sweep_marks[channel];
        let mark = marks.quantity_interval_mass_below_range(0, q, Some(q))?;
        if !(mark > 0.0) {
            return Ok(());
        }
        let strength = parameters.channels.get(channel).ok_or("FIFO source absent")?.excitation_strength(q)?;
        for branch in &prior.branches {
            for (i, pi) in branch.theta.probabilities()?.into_iter().enumerate() {
                if pi == 0.0 {
                    continue;
                }
                qvi::check_decision_deadline()?;
                let source = self.joint_point(branch, i, positive_product(branch.mass, pi)?)?;
                let scale = law.intensity_scales.get(i).copied().unwrap_or(1.0);
                let intensity = nonnegative_joint(field.at(&source.state.coordinates)?)?;
                let rate = nonnegative_joint((mark * scale) * intensity)?;
                if rate == 0.0 {
                    continue;
                }
                // The aggregate trade's single price decides which own
                // orders it can serve and the queue ahead of them.
                let tick = params.tick_atoms.filter(|t| *t > 0).ok_or("FIFO tick size absent")?;
                if trade.price % tick != 0 {
                    return Err("public trade price is not on the tick grid".into());
                }
                let positions = source.observed_trade_positions(law, params, side, i, trade.price / tick)?;
                let thresholds: Vec<_> = positions.iter().map(|p| (p.ahead, p.remaining)).collect();
                let mut allocation = None;
                super::market::visit_fifo_allocations(&thresholds, q, Some(q), params.maximum_outcomes.max(1), marks,
                    |lower, upper, fills| {
                        if lower != q || upper != Some(q) || allocation.is_some() {
                            return Err("observed sweep has no single FIFO allocation".into());
                        }
                        allocation = Some(fills);
                        Ok(())
                    })?;
                let fills = allocation.ok_or("observed sweep has no FIFO allocation")?;
                let mut lots = Vec::new();
                let mut legs = Vec::new();
                for (order, quantity) in positions.iter().zip(fills) {
                    if quantity == 0 { continue; }
                    lots.push((order.slot, quantity, order.command));
                    legs.push(NotificationLeg { slot: order.slot, command: order.command,
                        quantity_atoms: quantity.checked_mul(law.lot_atoms).ok_or("FIFO quantity overflow")?,
                        price_offset_atoms: 0 });
                }
                let mut transport = source.execution_transport(law)?;
                transport.apply_sweep(side, &lots)?;
                let mode = if lots.is_empty() {
                    source.state.mode
                } else {
                    law.transport_destinations(&transport.state).next().ok_or("FIFO destination absent")?
                };
                let mut reset = transport.price_reset(law, source.state.mode, mode, self.dimension)?;
                for (&axis, &beta) in memory_axes[channel].iter().zip(&parameters.beta) {
                    reset.shift[axis] = beta * strength;
                }
                if !legs.is_empty() {
                    reset.shift[params.loss_axis] = -(transport.state.inventory_lots.unsigned_abs() as f64) * params.reserve_per_lot;
                }
                let binding = PhysicalEventBinding { mode: source.state.mode, flow: params.flow.clone(),
                    label: label.to_owned(), public_label: None, sweep: Some(SweepQuantity {
                        channel, side: -side, lower: q, upper: Some(q)
                    }), completion: None, fill_legs: legs, destination_slots: transport.destination_slots,
                    destination_commands: transport.destination_commands, effect_guard: vec![],
                    priority_guard: vec![], price_guard: vec![] };
                for destination in self.joint_physical_path(law, &source, &binding, Some(transport.state),
                    || law.sweep_reference(&binding), &reset, field, field, i, prior.time,
                    positive_product(source.mass, rate)?)? {
                    emit(destination)?;
                }
            }
        }
        Ok(())
    }

    /// Upper bound on the probability that a state sharing the represented
    /// Hawkes memory and covariates (any hidden hypothesis or execution
    /// phase) sees no public trade over `dt`: exp(-dt * lambda_min), lambda_min
    /// the smallest total public FIFO intensity over the represented states
    /// at the step's end times the smallest intensity scale. With no public
    /// event inside a covered step the memory only decays, so the endpoint
    /// intensity is a lower bound over the step. 1 without a FIFO law.
    pub(super) fn public_survival_upper(
        &self,
        law: &JointLaw,
        endpoint: &JointPosterior,
        flow: &str,
        dt: f64,
    ) -> Result<f64> {
        let Some(params) = law.fifo.as_ref().filter(|p| p.flow == flow) else { return Ok(1.0) };
        if !dt.is_finite() || dt < 0.0 {
            return Err("invalid public survival interval".into());
        }
        let scale = if law.intensity_scales.is_empty() {
            1.0
        } else {
            law.intensity_scales.iter().fold(f64::INFINITY, |m, s| m.min(*s))
        };
        let mut minimum = f64::INFINITY;
        for branch in &endpoint.branches {
            let mut total = 0.0;
            for field in &params.rates {
                total += nonnegative_joint(field.at(&branch.state.coordinates)?)?;
            }
            minimum = minimum.min(total);
        }
        if !minimum.is_finite() || !(scale >= 0.0) {
            return Ok(1.0);
        }
        let exposure = minimum * scale * dt * (1.0 - 16.0 * f64::EPSILON);
        Ok((-exposure.max(0.0)).exp().min(1.0) * (1.0 + 16.0 * f64::EPSILON)).map(|v| v.min(1.0))
    }

    /// Upper bound on a received public trade's event density over states
    /// that share the represented Hawkes memory and covariates but may have
    /// any hidden hypothesis and execution phase:
    /// max_x lambda_c(x) * max_theta scale_theta * P(q), outward rounded.
    /// `observed_public_sweep` weighs every represented state by exactly
    /// scale_theta * lambda_c(x) * P(q).
    pub(super) fn observed_trade_density_upper(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        trade: &crate::facts::PublicTrade,
    ) -> Result<f64> {
        let params = law.fifo.as_ref().ok_or("observed trade bound without a FIFO law")?;
        if trade.quantity <= 0 || trade.quantity % law.lot_atoms != 0 {
            return Err("public trade quantity is not a whole lot".into());
        }
        let q = trade.quantity / law.lot_atoms;
        let channel = match trade.side {
            1 => 0usize,
            -1 => 1usize,
            _ => return Err("public trade side is not a sweep side".into()),
        };
        let field = params.rates.get(channel).ok_or("public FIFO channel absent")?;
        let mark = law.sweep_marks[channel].quantity_interval_mass(0, q, Some(q))?;
        let scale = law.intensity_scales.iter().fold(1.0_f64, |m, s| m.max(*s));
        let mut intensity = 0.0_f64;
        for branch in &prior.branches {
            intensity = intensity.max(nonnegative_joint(field.at(&branch.state.coordinates)?)?);
        }
        let upper = mark * scale * intensity * (1.0 + 16.0 * f64::EPSILON);
        if !upper.is_finite() || upper < 0.0 {
            return Err("invalid observed trade density bound".into());
        }
        Ok(upper)
    }

    fn joint_public_emission(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        label: &str,
        trade: &crate::facts::PublicTrade,
        mut emit: impl FnMut(JointBranch) -> Result<()>,
    ) -> Result<()> {
        for branch in &prior.branches {
            Self::public_destinations(
                law,
                branch,
                label,
                trade,
                |sweep| {
                    let p = sweep.likelihood(law, trade)?;
                    Ok((p > 0.0).then_some(p))
                },
                |arrived, phase, count, p| {
                    let weights = law
                        .delivery
                        .hypotheses
                        .iter()
                        .map(|h| {
                            positive_product(positive_product(h.public_rates[phase], count)?, p)
                        })
                        .collect::<Result<Vec<_>>>()?;
                    if let Some(next) = self.joint_reweight(&arrived, &weights)? {
                        emit(next)?;
                    }
                    Ok(())
                },
            )?;
        }
        Ok(())
    }
    /// Both point and interval filters use the same ownership and order updates.
    fn public_destinations<W>(
        law: &JointLaw,
        branch: &JointBranch,
        label: &str,
        trade: &crate::facts::PublicTrade,
        mark: impl FnMut(SweepQuantity) -> Result<Option<W>>,
        mut emit: impl FnMut(JointBranch, usize, f64, W) -> Result<()>,
    ) -> Result<()> {
        Self::public_sources(law, branch, label, trade, mark, |owner, weight| {
            let (next, phase, count) = owner.destination(branch)?;
            emit(next, phase, count, weight)
        })
    }

    fn public_sources<'a, W>(
        law: &JointLaw,
        branch: &'a JointBranch,
        label: &str,
        trade: &crate::facts::PublicTrade,
        mut mark: impl FnMut(SweepQuantity) -> Result<Option<W>>,
        mut emit: impl FnMut(PublicOwner<'a>, W) -> Result<()>,
    ) -> Result<()> {
        let range = trade.native_range()?;
        let required = {
            // A distinct fresh aggregate cannot reuse a known endpoint.
            if branch.print_owner(range.0).is_some() || branch.print_owner(range.1).is_some() {
                return Ok(());
            }
            let mut required = None;
            for (index, pending) in branch.pending.iter().enumerate() {
                let owns_print = law.delivery_mark(&pending.event)?.public_label.is_some()
                    && pending.fills.iter()
                        .flat_map(|f| f.deliveries.iter().chain(&f.reconciliations))
                        .any(|leg| is_print_endpoint(leg.trade_id, range));
                if owns_print && required.replace(index).is_some() {
                    // A released row emits one aggregate from one physical event.
                    return Ok(());
                }
            }
            required
        };
        // Receipt decrements the count and size-biases the joint atoms.
        for (index, group) in branch.public_receipt_groups() {
            let item = &group[0];
            if required.is_some() || item.label != label {
                continue;
            }
            let Some(weight) = mark(
                item.sweep
                    .ok_or("exact aggregate quantity lacks anonymous mark law")?,
            )?
            else {
                continue;
            };
            emit(PublicOwner::Anonymous(index, group), weight)?;
        }
        for (k, pending) in branch.pending.iter().enumerate() {
            let event = law.delivery_mark(&pending.event)?;
            if required.is_some_and(|owner| owner != k)
                || pending.public_received
                || pending.public_lost
                || event.public_label.as_deref() != Some(label)
            {
                continue;
            }
            // This physical binding emits one print. Its own execution legs
            // are a subset of that print, not independent market volume.
            let mut remaining = trade.quantity;
            let mut compatible = true;
            let taker = event
                .completion
                .as_ref()
                .is_some_and(|c| matches!(c.kind, CommandCompletionKind::Reduce));
            let mut unknown_price = false;
            for fill in &pending.fills {
                let price = pending_fill_price(fill)?;
                unknown_price |= price.is_none();
                if fill.order.side != (if taker { trade.side } else { -trade.side })
                    || fill.quantity_atoms > remaining
                    || price.is_some_and(|price| price != trade.price)
                    || fill
                        .deliveries
                        .iter()
                        .chain(&fill.reconciliations)
                        .any(|d| {
                            d.trade_id < range.0
                                || d.trade_id > range.1
                                || d.price_atoms != trade.price
                        })
                {
                    compatible = false;
                    break;
                }
                remaining -= fill.quantity_atoms;
            }
            if !compatible {
                continue;
            }
            if !law
                .delivery
                .hypotheses
                .iter()
                .zip(&branch.theta.masses)
                .any(|(p, mass)| *mass > 0.0 && p.public_rates[pending.phase] > 0.0)
            {
                continue;
            }
            let Some(weight) = mark(
                event.sweep
                    .ok_or("exact aggregate quantity lacks execution mark law")?,
            )?
            else {
                continue;
            };
            // A planned order has no canonical limit. Do not discard its mass or
            // silently score a real payload whose price cannot be conditioned.
            if unknown_price {
                return Err("public trade likelihood requires a bound execution price".into());
            }
            emit(PublicOwner::Pending(k, range), weight)?;
        }
        Ok(())
    }
    /// Visit precisely the physical fill owners compatible with the packet. Both
    /// the numerical posterior and its interval disintegration use this filter.
    fn visit_fill_owners(
        law: &JointLaw,
        branch: &JointBranch,
        leg: &DeliveredFillLeg,
        completion: Option<&DeliveredCommandCompletion>,
        mut visit: impl FnMut(usize, usize, &PendingNotification) -> Result<()>,
    ) -> Result<()> {
        let owner = branch.print_owner(leg.trade_id);
        let queried = branch.pending.iter().flat_map(|p| &p.fills).any(|f| {
            f.reconciliations
                .iter()
                .any(|r| r.order == leg.order && r.trade_id == leg.trade_id)
        });
        for (k, pending) in branch.pending.iter().enumerate() {
            if !branch.possible_fill_owner(law, k, leg.trade_id, owner)? || pending.fills.is_empty()
            {
                continue;
            }
            if pending.public_received
                && pending.public_range.is_none()
                && law.delivery_mark(&pending.event)?.public_label.is_some()
            {
                return Err("private correlation requires public trade range".into());
            }
            for (l, fill) in pending.fills.iter().enumerate() {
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
                if let Some(receipt) = completion && !completion_matches(pending, law, receipt)? {
                    continue;
                }
                visit(k, l, pending)?;
            }
        }
        Ok(())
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
            Self::visit_fill_owners(law, branch, leg, completion, |k, l, pending| {
                let remaining = remaining_fill_atoms(&pending.fills[l])?;
                if !private_sizes(&law.delivery, remaining)
                    .any(|(q, w)| q == leg.quantity_atoms && w > 0.0)
                {
                    return Ok(());
                }
                let size = notification_size_weight(&law.delivery, remaining, leg.quantity_atoms)?;
                let weights = private_fill_rates(
                    law,
                    pending,
                    l,
                    leg.quantity_atoms,
                    completion.is_some(),
                    size,
                )?;
                if let Some(mut next) = self.joint_reweight(branch, &weights)? {
                    apply_private_receipt(law, &mut next, k, Some((l, leg)), completion.is_some())?;
                    branches.push(next);
                }
                Ok(())
            })?;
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
                if !completion_matches(pending, law, received)? {
                    continue;
                }
                let Some(contract) = eligible_completion(law, pending, None)? else {
                    continue;
                };
                let rates: Vec<_> = contract
                    .rates_per_second
                    .iter()
                    .map(|row| row[pending.phase])
                    .collect();
                if let Some(mut next) = self.joint_reweight(branch, &rates)? {
                    apply_private_receipt(law, &mut next, index, None, true)?;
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
    /// Disintegrate an immediate observable mark on its *source* physical
    /// hypothesis. Rates and jump cash are predictable (i); the reset reads
    /// the pre-jump coordinates, then the diagnostic prefix is projected to j.
    fn immediate_mark_row(
        &self,
        law: &JointLaw,
        flow: &str,
        source: &JointBranch,
        rates_at: &[f64],
        i: usize,
        mark: &MarkedObservation,
        scale: f64,
        emit: impl FnMut(JointBranch, f64) -> Result<()>,
    ) -> Result<()> {
        self.immediate_mark_row_with(law, flow, source, rates_at, i, mark, None, scale, emit)
    }
    /// `recorded` is `Some` when the source's hazard already evaluated this
    /// mark: `Some(None)` where it was disabled, `Some(Some(rates))` its rates.
    #[allow(clippy::too_many_arguments)]
    fn immediate_mark_row_with(
        &self,
        law: &JointLaw,
        flow: &str,
        source: &JointBranch,
        rates_at: &[f64],
        i: usize,
        mark: &MarkedObservation,
        recorded: Option<Option<&[f64]>>,
        scale: f64,
        mut emit: impl FnMut(JointBranch, f64) -> Result<()>,
    ) -> Result<()> {
        let recorded = match recorded {
            Some(None) => return Ok(()),
            Some(Some(rates)) => {
                if rates.len() != mark.kernel[i].len() {
                    return Err("source row rates dimension".into());
                }
                Some(rates)
            }
            None => {
                if !self.joint_mark_enabled(law, source, flow, &mark.label)? {
                    return Ok(());
                }
                None
            }
        };
        for (j, field) in mark.kernel[i].iter().enumerate() {
            let rate = match recorded {
                Some(rates) => rates[j],
                None => nonnegative_joint(field.at(rates_at)?)?,
            };
            if rate == 0.0 {
                continue;
            }
            let mut next = source.clone();
            next.mass = positive_product(positive_product(source.mass, scale)?, rate)?;
            next.state = mark.reset.apply(&source.state)?;
            next.transform_covariance(&mark.reset)?;
            transport_other_orders(law, source.state.mode, flow, &mark.label, &mut next)?;
            let mut theta = vec![0.0; self.hidden_states];
            theta[j] = 1.0;
            next.set_theta(ThetaMeasure::new(theta)?)?;
            let wealth = &mark.wealth[i][j];
            let delta = wealth.at(&source.state.coordinates)?;
            next.add_accrued_wealth(delta)?;
            next.physical_path_reset(law, source, &mark.reset, wealth, delta, None)?;
            emit(next, delta)?;
        }
        Ok(())
    }

    fn immediate_emissions(
        &self,
        law: &JointLaw,
        branch: &JointBranch,
        flow: &str,
        received: Option<(&str, &[(usize, f64)])>,
        mut emit: impl FnMut(&str, JointBranch, f64) -> Result<()>,
    ) -> Result<()> {
        let f = self.joint_flow(&branch.state, flow)?;
        for (i, pi) in branch.theta.probabilities()?.into_iter().enumerate() {
            if pi == 0.0 {
                continue;
            }
            let source = self.joint_point(branch, i, positive_product(branch.mass, pi)?)?;
            for mark in &f.observations {
                let label = observed_joint_label(&mark.label);
                if received.is_some_and(|(l, _)| observed_joint_label(l) != label) {
                    continue;
                }
                if law.physical_event(branch.state.mode, flow, &mark.label).is_some() {
                    if received.is_some() {
                        return Err(
                            "physical event cannot be conditioned as an independent command".into(),
                        );
                    }
                    continue;
                }
                if received.is_some_and(|(_, payload)| !matches_reset_payload(mark, payload)) {
                    continue;
                }
                self.immediate_mark_row(law, flow, &source, &source.state.coordinates, i, mark, 1.0, |next, delta| {
                    emit(label, next, delta)
                })?;
            }
        }
        Ok(())
    }
    fn condition_joint_with_evolution<F, G>(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        reset_payload: &[(usize, f64)],
        _projection_mode: projection::ProjectionMode,
        evolve: F,
        finish: G,
    ) -> Result<JointTransition>
    where
        F: FnOnce(f64, u64, bool) -> Result<JointTransition>,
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
                    operator_error: JointOperatorError::from_projection(None),
                    support_projection: None,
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
                operator_error: JointOperatorError::from_projection(None),
                support_projection: None,
            });
        }
        let duration_ns = observation
            .receive_ns()
            .checked_sub(prior_ns)
            .ok_or("joint receipt precedes prior integer timestamp")?;
        // A reconciliation request is exogenous to delivery time. Its interval
        // carries no no-message evidence while source coverage is unknown.
        let mut transition = evolve(
            end,
            duration_ns,
            matches!(observation, JointObservation::Reconciliation { .. }),
        )?;
        // These forward distributions answer a question from the PRE-packet
        // state. Receipt conditioning and canonical endpoint projection can
        // invalidate a posterior certificate, but do not change that forecast.
        let error = &mut transition.operator_error;
        let route = error.propagation_route;
        let any_receipt_by_end = error.any_receipt_by_end.take();
        let clocks = (
            error.nonpositive_mark_before_receipt.take(),
            error.inventory_limit_before_receipt.take(),
            error.account_limit_before_receipt.take(),
        );
        let boundary_reasons: Vec<_> = error
            .unknown_reasons
            .iter()
            .filter(|s| {
                s.starts_with("mark positivity boundary:")
                    || s.starts_with("inventory mandate boundary:")
                    || s.starts_with("account mandate boundary:")
            })
            .cloned()
            .collect();
        let support = &mut transition.support_projection;
        let posterior = &mut transition.posterior;
        let marked = transition
            .operator_error
            .filtered_fsp
            .as_ref()
            .filter(|proof| matches!(proof.evidence, projection::FspEvidence::Mark { .. }));
        let mut reconciled = None;
        let apply_endpoint = |proof: &projection::FilteredFspEnclosure,
                            posterior: &mut JointPosterior,
                            support: &mut Option<JointSupportProjection>|
         -> Result<f64> {
            use qvi::cell_enclosure::Interval;
            // Reapplying a packet to nominal silence can lose eligible cells
            // or produce different PGF destinations from the FSP measure.
            let mut retained_lower = Interval::point(0.0);
            let mut outside_nominal = proof.omitted_weight;
            let mut branches = Vec::new();
            for cell in &proof.retained {
                if cell.mass.lower > 0.0 {
                    retained_lower = retained_lower.add(Interval::point(cell.mass.lower))?;
                    branches.push(cell.clone().into_branch(cell.mass.lower, prior.time));
                } else {
                    outside_nominal = outside_nominal.add(cell.mass)?;
                }
            }
            if retained_lower.lower <= 0.0 {
                return Err("marked FSP has no positive retained packet mass".into());
            }
            *support = if outside_nominal.upper > 0.0 {
                Some(JointSupportProjection {
                    upper_odds: Some(outside_nominal.div_positive(retained_lower)?.upper),
                    public_count_ceiling: None,
                    approximation_odds: 0.0,
                    hidden_public_escape: true,
                })
            } else {
                None
            };
            posterior.branches = branches.into();
            // The weights are relative to the leg input, not to survival.
            Ok(normalize_joint(posterior)?.ln())
        };
        match observation {
            // An unlabelled batch has no event likelihood: it reweights
            // neither the represented nor the omitted paths, so their odds
            // are unchanged. Its visible coordinates were conditioned (and
            // their bound carried, or made unknown) by the evolution step.
            JointObservation::Side { .. } => {}
            JointObservation::NoMessage {
                coverage_complete, ..
            } => {
                if !coverage_complete {
                    return Err("unknown source gap cannot condition no-message survival".into());
                }
            }
            JointObservation::Funding {
                settlement_id,
                cash_per_lot,
                ..
            } => {
                if settlement_id.trim().is_empty()
                    || !cash_per_lot.is_finite()
                {
                    return Err("invalid funding settlement identity or cash contract".into());
                }
                for branch in &mut posterior.branches {
                    let lots = branch.inventory_lots(law)?;
                    let delta = -(lots as f64) * *cash_per_lot;
                    branch.add_accrued_wealth(delta)?;
                    branch.physical_path_jump(law, delta)?;
                }
                posterior.funding_settlements.push(settlement_id.clone());
            }
            JointObservation::Public { .. } | JointObservation::Other { .. } => {
                if let Some(proof) = marked {
                    transition.log_likelihood = apply_endpoint(proof, posterior, support)?;
                } else {
                    // Receipt conditioning can fan out across physical
                    // execution states. Keep the same explicit finite
                    // projection in both strict and bounded modes so the
                    // branch budget never becomes an unsupported-state error.
                    let mut measure = JointBranchMeasure::new(law.maximum_branches)
                        .retain_bounded();
                    let mut emit = |branch| measure.insert(branch);
                    if let JointObservation::Public {
                        identity,
                        label,
                        trade,
                    } = observation
                    {
                        if identity.receive_ns != trade.receive_ns {
                            return Err("aggregate trade and receipt clock differ".into());
                        }
                        match law.fifo.as_ref() {
                            Some(params) => self.observed_public_sweep(law, params, posterior, label, trade, emit)?,
                            None => self.joint_public_emission(law, posterior, label, trade, emit)?,
                        }
                    } else if let JointObservation::Other { label, .. } = observation {
                        for branch in &posterior.branches {
                            self.immediate_emissions(
                                law,
                                branch,
                                flow,
                                Some((label, reset_payload)),
                                |_, next, _| emit(next),
                            )?;
                        }
                    }
                    let escaped = measure.escaped();
                    let branches = measure.into_belief();
                    if support.is_none() && escaped.upper > 0.0 {
                        *support = Some(JointSupportProjection::start(posterior)?);
                    }
                    if let Some(projection) = support {
                        if branches.is_empty() {
                            return Err("joint receipt lacks retained support and escaped likelihood is unresolved".into());
                        }
                        let upper = if projection.is_complete() {
                            None
                        } else {
                            projection.observation_upper(self, law, flow, observation, posterior)?
                        };
                        // A finite-grid atom sum is not a lower bound on the
                        // receipt evidence of an interval CME posterior. Its
                        // retained weights can differ even before FSP escape.
                        let retained = if transition
                            .operator_error
                            .transition
                            .is_some_and(|tv| tv > 0.0)
                        {
                            qvi::cell_enclosure::Interval::point(0.0)
                        } else {
                            evolution::represented_mass(&branches)?
                        };
                        projection.reweight(upper, escaped, retained, 0.0)?;
                    }
                    posterior.branches = branches;
                    if !reset_payload.is_empty() && posterior.branches.is_empty() {
                        return Err(format!("{}: belief_qvi:{}", qvi::OUTSIDE_SUPPORT, line!()).into());
                    }
                    transition.log_likelihood += normalize_joint(posterior)?.ln();
                }
                if let JointObservation::Other { label, .. } = observation {
                    update_known_other(self, law, posterior, flow, label, reset_payload)?;
                }
            }
            JointObservation::Private { legs, .. }
            | JointObservation::Reconciliation { legs, .. } => {
                if let Some(projection) = support {
                    projection.upper_odds = None;
                }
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
                let marked = marked.filter(|_| !reconciliation);
                if reconciliation && let Some(seed) = &transition.operator_error.filtered_fsp {
                    let mut command_support = cme_fsp::CommandSupport::seed(posterior, Some(seed))?;
                    for receipt in &fresh_completions {
                        if law.events.iter().any(|event| {
                                event.completion.as_ref().is_some_and(|contract| {
                                    contract.source_command.is_some() && contract.label == receipt.label
                                })
                        }) {
                            command_support = command_support
                                .map(|bound| bound.terminal(law, receipt)).transpose()?;
                        }
                    }
                    let mut single = posterior.with_branches(Vec::<JointBranch>::new());
                    let proof = seed.reconcile_endpoint(posterior.time, command_support, |mut branch| {
                        for (index, leg) in fresh_legs.iter().enumerate() {
                            let same = |other: &DeliveredFillLeg| {
                                other.order == leg.order && other.trade_id == leg.trade_id
                            };
                            if posterior.confirmed_fills.iter().any(same)
                                || fresh_legs[..index].iter().any(|other| same(other))
                            {
                                continue;
                            }
                            single.branches = vec![branch].into();
                            let Some(next) = self.joint_reconcile_fill(law, &single, leg)?.pop() else {
                                return Ok(None);
                            };
                            branch = next;
                        }
                        for receipt in &fresh_completions {
                            if !apply_terminal_query(law, &mut branch, receipt, true)? {
                                return Ok(None);
                            }
                        }
                        Ok(Some(branch))
                    })?;
                    transition.log_likelihood = apply_endpoint(&proof, posterior, support)?;
                    reconciled = Some(proof);
                } else if let Some(proof) = marked {
                    transition.log_likelihood = apply_endpoint(proof, posterior, support)?;
                } else if fresh_legs.is_empty() {
                    if let Some(receipt) = completion {
                        posterior.branches = self
                            .joint_completion_emission(law, posterior, receipt)?
                            .into();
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
                    if marked.is_none() && reconciled.is_none() {
                        posterior.branches = if reconciliation {
                            self.joint_reconcile_fill(law, posterior, leg)?.into()
                        } else {
                            self.joint_private_emission(law, posterior, leg, completion)?
                                .into()
                        };
                        transition.log_likelihood += normalize_joint(posterior)?.ln();
                    }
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
                    if reconciliation && reconciled.is_none() {
                        posterior.branches = self
                            .joint_reconcile_completion(law, posterior, receipt)?
                            .into();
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
        }
        if let Some(identity) = observation.identity() {
            record_consumed(&mut posterior.consumed, identity);
        }
        // The decoded event can be accompanied by exact coordinate evidence.
        // Validate every intermediate atom but apply the posterior's branch
        // bound only after conditioning on the complete receipt.
        self.validate_joint_support(law, posterior, None)?;
        if !matches!(observation, JointObservation::NoMessage { .. }) {
            let mut receipt_error =
                JointOperatorError::from_projection(transition.support_projection);
            // The retained measure was produced by this evolution's kernel.
            // Keep that identity when replacing survival with receipt evidence.
            receipt_error.kernel_version = transition.operator_error.kernel_version.clone();
            receipt_error.filtered_fsp = reconciled;
            if matches!(
                observation,
                JointObservation::Other { .. }
                    | JointObservation::Funding { .. }
                    | JointObservation::Private { .. }
                    | JointObservation::Public { .. }
            ) {
                receipt_error.filtered_fsp = transition.operator_error.filtered_fsp.take();
                receipt_error.marked_packet_density =
                    transition.operator_error.marked_packet_density.take();
                receipt_error.nonpositive_mark_at_receipt =
                    transition.operator_error.nonpositive_mark_at_receipt.take();
                receipt_error.account_limit_at_receipt =
                    transition.operator_error.account_limit_at_receipt.take();
                // A conditional endpoint enclosure does not certify the
                // preceding continuous path, payoff, or other missing bounds.
                // Preserve those qualifications across receipt conditioning.
                for reason in transition.operator_error.unknown_reasons {
                    receipt_error = receipt_error.with_unknown_reason(reason);
                }
                if receipt_error.filtered_fsp.is_none() {
                    receipt_error = receipt_error.with_unknown_reason(
                        "no continuable joint endpoint measure for this marked receipt",
                    );
                }
            }
            transition.operator_error = receipt_error;
        }
        let mut transition = finish(transition)?;
        transition.operator_error.propagation_route = route;
        transition.operator_error.any_receipt_by_end = any_receipt_by_end;
        (
            transition.operator_error.nonpositive_mark_before_receipt,
            transition.operator_error.inventory_limit_before_receipt,
            transition.operator_error.account_limit_before_receipt,
        ) = clocks;
        for reason in boundary_reasons {
            transition.operator_error = transition.operator_error.with_unknown_reason(reason);
        }
        self.validate_joint(law, &transition.posterior)?;
        transition.expected_wealth = joint_wealth(&transition.posterior);
        let error = &mut transition.operator_error;
        if error.filtered_fsp.is_some() || error.marked_packet_density.is_some() {
            // Compare with the mean actually returned after final projection.
            // Both numerators already include the receipt reset.
            let mean = if let Some(proof) = &error.filtered_fsp {
                proof.accrued_wealth_interval()?
            } else {
                error.packet_accrued_wealth(None)?
            };
            error.expected_wealth_error =
                JointOperatorError::accrued_mean_error(mean, transition.expected_wealth)?;
        }
        if let Some(proof) = &transition.operator_error.filtered_fsp {
            if matches!(proof.evidence, projection::FspEvidence::Mark { .. } | projection::FspEvidence::Reconciliation) {
                transition.operator_error.transition =
                    Some(proof.posterior_tv_upper(&transition.posterior)?);
                // The reported split-grid posterior and the interval FSP can
                // retain different reset destinations. Do not overwrite the
                // former's tail bound with a smaller bound for the latter.
                let omitted = proof
                    .omitted_weight
                    .div_positive(proof.normalizer)?
                    .upper
                    .min(1.0);
                transition.operator_error.escaped_tail = transition
                    .operator_error
                    .escaped_tail
                    .map(|p| p.max(omitted));
                transition.operator_error.wealth_tail = JointOperatorError::omitted_wealth_width(
                    proof.omitted_abs_wealth,
                    proof.normalizer,
                )?;
                if matches!(proof.evidence, projection::FspEvidence::Reconciliation) {
                    let delta = proof.normalizer.sub(enclosure::exp_endpoint(transition.log_likelihood)?)?;
                    transition.operator_error.observation_likelihood =
                        Some(delta.lower.abs().max(delta.upper.abs()).min(1.0));
                }
            }
        }
        // Compare the full packet density on this leg, not its intensity
        // conditional on having survived. No endpoint TV is implied.
        if let Some(density) = transition.operator_error.marked_density() {
            match enclosure::exp_endpoint(transition.log_likelihood)
                .and_then(|reported| density.sub(reported))
            {
                Ok(d) => {
                    transition.operator_error.marked_density_error_per_second =
                        Some(d.lower.abs().max(d.upper.abs()))
                }
                Err(reason) => {
                    transition.operator_error = transition
                        .operator_error
                        .with_unknown_reason(format!("marked density error: {reason}"))
                }
            }
        }
        transition.operator_error = transition
            .operator_error
            .qualify_posterior_paths(&transition.posterior);
        Ok(transition)
    }
}

fn notification_size_weight(law: &NotificationLaw, remaining: i64, quantity: i64) -> Result<f64> {
    let mut total = 0.0;
    let mut weight = 0.0;
    for (q, w) in private_sizes(law, remaining) {
        total += w;
        if q == quantity {
            weight += w;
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
        let known_binding = law.intervention_binding(prior.known_mode, id)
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
            known_source.load_execution(law)?;
            known_source.order_keys = prior.known_order_keys.clone();
            known_source.commands = prior.known_commands.clone();
            known_source.command_effects =
                vec![CommandEffect::NotEffective; prior.known_commands.len()];
            let mut known_execution = known_source.clone();
            known_execution.state = known;
            known_execution.load_execution(law)?;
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
            let binding = law.intervention_binding(branch.state.mode, id)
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
            branch.add_accrued_wealth(wealth_delta)?;
            branch.state = destination;
            branch.load_execution(law)?;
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
                None,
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
        known_execution.load_execution(law)?;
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
    /// Direct axes whose received value is an integer number of price
    /// ticks (best bid and ask): the venue reports the tick cell of the
    /// latent continuous coordinate, not a point of it. The official mark
    /// is computed finer than a tick and is an exact observation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tick_axes: Vec<usize>,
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
            tick_axes: vec![],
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

type QuantityCells =
    std::collections::BTreeMap<(String, i8), (usize, std::collections::BTreeSet<i64>)>;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ArrivalMark {
    Public(String, SweepQuantity),
    Other(String),
}
type MarkedArrivals = std::collections::BTreeMap<ArrivalMark, Vec<JointBranch>>;

/// Dynamic programming on the observable joint posterior. Hidden physical
/// paths with the same observation are summed BEFORE the next maximization.
pub struct JointKernel<'a> {
    pub model: &'a Model,
    pub law: &'a JointLaw,
    pub propagation: &'a Propagation,
    pub maximum_review_seconds: f64,
    /// Borrowed from the artifact for its own kernel: a kernel is built for
    /// every node a solve expands, and the map is the same for all of them.
    pub observation: std::borrow::Cow<'a, JointObservationMap>,
    pub mark_wealth: Option<&'a JointMarkWealth>,
    /// Where this kernel's version is kept once computed. The version is a
    /// hash of the whole model and law; an artifact's own kernel is rebuilt
    /// for every decision and many times within one, and all of those are
    /// the same kernel. None for a kernel that is not an artifact's own
    /// (a projected law, a test): its version is computed when asked.
    pub version_cache: Option<&'a std::sync::OnceLock<String>>,
}
/// One actual observable transition of a fully observed finite generator.
/// Reward is incremental wealth on this transition, in the model's money unit.
pub struct FiniteJointRate {
    pub rate: qvi::cell_enclosure::Interval,
    pub reward: f64,
    pub state: JointPosterior,
}
/// A row is only an extraction of K; global closure and future-value bounds
/// must still be established before it can certify a Bellman local error.
pub struct FiniteJointGeneratorRow {
    pub operating_rate: f64,
    pub rates: Vec<FiniteJointRate>,
}
impl FiniteJointGeneratorRow {
    /// Evaluate a potential on this already extracted row. The caller owns
    /// the row's kernel identity and state-domain checks.
    pub(crate) fn potential_rates(
        &self,
        source: &JointPotentialAtState,
        potential: &dyn Fn(&JointPosterior) -> Result<Option<JointPotentialAtState>>,
    ) -> Result<Option<(qvi::cell_enclosure::Interval, qvi::cell_enclosure::Interval)>> {
        use qvi::cell_enclosure::Interval;

        source.value.validate()?;
        source.time_derivative.validate()?;
        let mut reward = Interval::point(self.operating_rate);
        reward.validate()?;
        let mut potential_rate = source.time_derivative;
        for edge in &self.rates {
            let Some(next) = potential(&edge.state)? else {
                return Ok(None);
            };
            let rate = edge.rate;
            reward = reward.add(rate.mul(Interval::point(edge.reward))?)?;
            potential_rate = potential_rate.add(rate.mul(next.value.sub(source.value)?)?)?;
        }
        Ok(Some((reward, potential_rate)))
    }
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
        let Some((reward_rate, potential_rate)) = row.potential_rates(&source, potential)? else {
            return Ok(None);
        };
        Ok(Some(JointGeneratorEvaluation {
            kernel_version: qvi::SparseInformationModel::version(self)?,
            reward_rate,
            potential_rate,
            residual_rate: potential_rate.add(reward_rate)?,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffusionMode {
    Gaussian,
    Cubature,
}

impl JointKernel<'_> {
    /// Extract a genuine fixed-coordinate CTMC row, never rates inferred
    /// from Euler probabilities. An anonymous public receipt is supported
    /// when the count is known on this fully observed state. Explicit
    /// execution deliveries, scheduled laws and continuous motion are excluded.
    pub fn finite_generator_row(
        &self,
        state: &JointPosterior,
        flow: &str,
    ) -> Result<Option<FiniteJointGeneratorRow>> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, state)?;
        use qvi::cell_enclosure::Interval;
        if self.model.hidden_states != 1
            || self.law.fifo.as_ref().is_some_and(|params| params.flow == flow)
            || state.branches.len() != 1
            || !self.observation.clock_axes.is_empty()
            || self.law.path_risk.is_some()
            || !self.model.risk_budgets.is_empty()
        {
            return Ok(None);
        }
        let branch = &state.branches[0];
        if let Some(mark) = self.mark_wealth {
            mark.validate(self.model)?;
            if branch.state.coordinates[mark.mark_axis] <= 0.0 {
                return Ok(None);
            }
        }
        if branch.covariance.is_some()
            || branch.mass != 1.0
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
            || f.drift.iter().chain(&f.variance).any(|field| {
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
        // Between arrivals the physical coordinates are stationary. Rates and
        // cash may depend on the queue or price. A singleton enclosure at the
        // actual state must agree with K's evaluation on that same state.
        let point: Vec<_> = branch
            .state
            .coordinates
            .iter()
            .copied()
            .map(Interval::point)
            .collect();
        let exact_field = |field: &Affine| -> Result<Option<f64>> {
            let value = field.at(&branch.state.coordinates)?;
            Ok(
                matches!(field.enclose(&point)?, enclosure::FieldEnclosure::Known(i)
                if i == Interval::point(value))
                .then_some(value),
            )
        };
        let Some(operating_rate) = exact_field(&f.wealth_rate[0])? else {
            return Ok(None);
        };
        // hidden_states=1 eliminates all off-diagonal hidden transitions.
        // Only the separate anonymous public clocks can deliver here.
        let mut labels = std::collections::BTreeSet::new();
        let mut rates = Vec::new();
        let mut total_rate = 0.0;
        if self.law.activations_of(branch.state.mode).any(|a| {
            branch.command_effects[a.command] == CommandEffect::NotEffective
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
            let Some(rate) = exact_field(&mark.kernel[0][0])? else {
                return Ok(None);
            };
            let rate = nonnegative_joint(rate)?;
            let physical =
                self.law.physical_event(branch.state.mode, flow, &mark.label).is_some();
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
            // Verify the true affine image, including cross-axis terms. A
            // rounded point coinciding with a closure node is insufficient.
            let image = mark.reset.enclose(&point)?;
            // The finite extractor prices event cash as written. A physical
            // mark move requires the additional inventory PnL leg from K.
            if let Some(wealth) = self.mark_wealth
                && image.coordinates[wealth.mark_axis] != point[wealth.mark_axis]
            {
                return Ok(None);
            }
            let mut next = state.clone();
            let physical = &mut next.branches[0];
            physical.state = mark.reset.apply(&branch.state)?;
            if image
                .coordinates
                .iter()
                .zip(&physical.state.coordinates)
                .any(|(bounds, x)| *bounds != Interval::point(*x))
            {
                return Ok(None);
            }
            physical.transform_covariance(&mark.reset)?;
            transport_other_orders(self.law, branch.state.mode, flow, &mark.label, physical)?;
            // Derive the observable projection through the same receipt rule
            // used in prediction. Never copy hidden state to the controller.
            match update_known_other(
                self.model,
                self.law,
                &mut next,
                flow,
                observed_joint_label(&mark.label),
                &[],
            ) {
                Ok(()) => {}
                Err(reason) if reason == AMBIGUOUS_OTHER_PROJECTION => return Ok(None),
                Err(reason) => return Err(reason),
            }
            self.refresh_known_quote_edges(&mut next)?;
            let physical = &next.branches[0];
            if next.known_coordinates != physical.state.coordinates
                || next.known_mode != physical.state.mode
                || next.known_order_keys != physical.order_keys
                || next.known_commands != physical.commands
            {
                return Ok(None);
            }
            let Some(reward) = exact_field(&mark.wealth[0][0])? else {
                return Ok(None);
            };
            next.branches[0].add_accrued_wealth(reward)?;
            next.branches[0].physical_path_reset(
                self.law,
                branch,
                &mark.reset,
                &mark.wealth[0][0],
                reward,
                None,
            )?;
            self.model.validate_joint(self.law, &next)?;
            total_rate += rate;
            rates.push(FiniteJointRate {
                rate: Interval::point(rate),
                reward,
                state: next,
            });
        }
        // The discrete physical row excludes anonymous delivery clocks.
        // Check coverage before appending those receipt edges.
        if !total_rate.is_finite()
            || total_rate != self.model.joint_hazard(self.law, branch, flow, 0)?
        {
            return Ok(None);
        }
        if branch.unnotified.iter().any(|u| u.presence() != 1.0) {
            return Ok(None);
        }
        let public_rate = self.law.delivery.hypotheses[0].public_rates[0];
        if public_rate > 0.0 {
            for (index, receipt) in branch.unnotified.iter().enumerate() {
                // A receipt identifies the removed count only if competing
                // rows have disjoint observable support. Otherwise the post-
                // receipt state is a mixture, outside this point CTMC row.
                let Some(mark) = receipt.sweep else {
                    return Ok(None);
                };
                if branch.unnotified[..index].iter().any(|other| {
                    other.label == receipt.label
                        && other.sweep.is_none_or(|r| {
                            r.side == mark.side
                                && r.upper.is_none_or(|hi| hi >= mark.lower)
                                && mark.upper.is_none_or(|hi| hi >= r.lower)
                        })
                }) {
                    return Ok(None);
                }
                let mut next = state.clone();
                let count = next.branches[0].remove_public_receipt(index);
                let rate = Interval::point(public_rate).mul(Interval::point(count))?;
                self.refresh_known_quote_edges(&mut next)?;
                if next.known_coordinates != next.branches[0].state.coordinates {
                    return Ok(None);
                }
                // All coordinates are already known here. A source cannot
                // reveal a different latent state or create additional edges.
                self.observation.axes_for_source(
                    self.model,
                    &next,
                    &format!("public:{}", receipt.label),
                )?;
                self.model.validate_joint(self.law, &next)?;
                rates.push(FiniteJointRate {
                    rate,
                    reward: 0.0,
                    state: next,
                });
            }
        }
        Ok(Some(FiniteJointGeneratorRow {
            operating_rate,
            rates,
        }))
    }

    /// Replay deduplication records do not affect the value transition law.
    /// Retain the full representative pending records required by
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

    /// Refresh the known edge from observed market prices and the frozen
    /// submitted price carried by the known catalog transport. A hidden fill
    /// cannot change this anchor.
    pub(super) fn refresh_known_quote_edges(&self, after: &mut JointPosterior) -> Result<()> {
        for map in &self.observation.quote_edges {
            let live = after.known_order_keys.iter().enumerate().filter_map(|(slot, binding)| {
                binding.as_ref().filter(|order| order.side == map.side).map(|order| (slot, order))
            }).nth(map.rank);
            let price = if let Some((slot, order)) = live {
                if let Some(price) = order.price_atoms {
                    price as f64 / map.price_atoms_per_tick as f64
                } else {
                    self.law
                        .order_price_fields
                        .get(after.known_mode)
                        .and_then(|row| row.get(slot))
                        .ok_or("planned quote lacks a frozen destination price field")?
                        .at(&after.known_coordinates)?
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

    pub fn review_duration(
        &self,
        state: &JointPosterior,
        remaining: f64,
        flow: &str,
    ) -> Result<f64> {
        if !remaining.is_finite()
            || remaining <= 0.0
            || !self.maximum_review_seconds.is_finite()
            || self.maximum_review_seconds <= 0.0
            || !self.propagation.maximum_step.is_finite()
            || self.propagation.maximum_step <= 0.0
        {
            return Err("invalid joint review horizon".into());
        }
        // A market event reopens the decision immediately. In quiet periods,
        // schedule the timer at the modeled mean time to the next transition,
        // subject to the released maximum review horizon and authorization end.
        // This timer is state- and action-dependent, while propagation's
        // numerical step remains an independent concern.
        let hazard = self.hazard_envelope(state, flow)?;
        let event_review = if hazard > 0.0 {
            1.0 / hazard
        } else {
            self.maximum_review_seconds
        };
        let duration = remaining.min(self.maximum_review_seconds).min(event_review);
        if !state.time.is_finite() || state.time + duration <= state.time {
            return Err("joint control time underflow".into());
        }
        Ok(duration)
    }
    /// The observable partition must span all contributing hidden stages.
    /// Within each cell the common mark PMF cancels on conditioning.
    /// Public sweeps out of a unit-mass branch as observed first arrivals
    /// (observation-driven law): pooled per receipt bin, grouped by their
    /// mark, with mass = rate. Returns the escaped and the L1 approximation
    /// rates of the pooling, per unit mass.
    fn observed_sweep_arrivals(
        &self,
        unit: &JointBranch,
        flow: &str,
        time: f64,
        rows: &mut MarkedArrivals,
    ) -> Result<(f64, f64)> {
        let Some(params) = self.law.fifo.as_ref().filter(|params| params.flow == flow) else {
            return Ok((0.0, 0.0));
        };
        let mut escape = 0.0_f64;
        let mut approximation = 0.0_f64;
        for (i, pi) in unit.theta.probabilities()?.into_iter().enumerate() {
            if pi == 0.0 {
                continue;
            }
            let source = self.model.joint_point(unit, i, pi)?;
            let (escaped, approximated) = self.model.live_sweep_jumps(self.law, params, &source,
                &source.state.coordinates, i, 1.0, time, true, false, true, |next, mark, _, _| {
                    let (label, sweep) = mark.ok_or("observed sweep arrival lacks its mark")?;
                    let sweep = sweep.ok_or("observed sweep arrival lacks its quantity")?;
                    rows.entry(ArrivalMark::Public(label.to_owned(), sweep)).or_default().push(next);
                    Ok(())
                })?;
            escape = super::numeric::nonnegative_add_upper(escape, escaped.upper)?;
            approximation = super::numeric::nonnegative_add_upper(approximation, approximated)?;
        }
        Ok((escape, approximation))
    }

    fn partition_arrivals(
        &self,
        absorbed: MarkedArrivals,
    ) -> Result<std::collections::BTreeMap<String, Vec<JointBranch>>> {
        let mut cells = QuantityCells::default();
        for mark in absorbed.keys() {
            qvi::check_decision_deadline()?;
            let ArrivalMark::Public(label, sweep) = mark else { continue };
            let (channel, cuts) = cells
                .entry((label.to_owned(), sweep.side))
                .or_insert_with(|| (sweep.channel, std::collections::BTreeSet::new()));
            if *channel != sweep.channel {
                return Err("public quantity partition mixes mark laws".into());
            }
            cuts.insert(sweep.lower);
            if let Some(hi) = sweep.upper {
                cuts.insert(
                    hi.checked_add(1)
                        .ok_or("quantity partition endpoint overflow")?,
                );
            }
            if cuts.len().saturating_sub(1) > self.law.maximum_observations {
                return Err(qvi::COMPUTE_DEADLINE.into());
            }
        }
        let mut groups = std::collections::BTreeMap::<String, Vec<JointBranch>>::new();
        for (mark, rows) in absorbed {
            let (label, sweep) = match mark {
                ArrivalMark::Other(label) => {
                    groups.entry(label).or_default().extend(rows);
                    if groups.len() > self.law.maximum_observations {
                        return Err(qvi::COMPUTE_DEADLINE.into());
                    }
                    continue;
                }
                ArrivalMark::Public(label, sweep) => (label, sweep),
            };
            let (_, cuts) = &cells[&(label.clone(), sweep.side)];
            let mut bounds = cuts.range(sweep.lower..).copied().peekable();
            while let Some(lo) = bounds.next() {
                if sweep.upper.is_some_and(|hi| lo > hi) { break; }
                let hi = bounds.peek().map(|b| *b - 1).or(sweep.upper);
                let probability = sweep.conditional_mass(self.law, lo, hi)?;
                if probability == 0.0 { continue; }
                let key = serde_json::to_string(&("public-quantity", &label, sweep.side, lo, hi))
                    .map_err(|e| e.to_string())?;
                let group = groups.entry(key).or_default();
                if lo == sweep.lower && hi == sweep.upper {
                    group.extend(rows);
                    break;
                }
                for row in &rows {
                    qvi::check_decision_deadline()?;
                    let mut branch = row.clone();
                    branch.mass = positive_product(branch.mass, probability)?;
                    group.push(branch);
                }
            }
            if groups.len() > self.law.maximum_observations {
                return Err(qvi::COMPUTE_DEADLINE.into());
            }
        }
        Ok(groups)
    }
    /// Emission weights per second. The split step first races existing
    /// anonymous receipts, then propagates other channels conditional on no
    /// such receipt. Without a step, every channel uses its point intensity.
    fn predicted_emissions<'b>(
        &self,
        branches: impl IntoIterator<Item = &'b JointBranch>,
        flow: &str,
        step: Option<f64>,
        emitted: Emitted,
    ) -> Result<MarkedArrivals> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::Emissions);
        let mut groups = MarkedArrivals::new();
        // Mixture atoms often share the same trial count. Build each positive
        // integration rule once for this emission, keeping its lifetime bounded
        // to this call and applying each atom's own capacity check.
        let mut arrival_rules = std::collections::BTreeMap::new();
        let public = |groups: &mut MarkedArrivals, label: &str, sweep: Option<SweepQuantity>, next: JointBranch| -> Result<()> {
            let sweep = sweep.ok_or("predicted public quantity lacks a physical mark law")?;
            groups.entry(ArrivalMark::Public(label.to_owned(), sweep)).or_default().push(next);
            Ok(())
        };
        let emit_other = |branch: &JointBranch,
                          groups: &mut MarkedArrivals|
         -> Result<()> {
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
                        let event = self.law.delivery_mark(&pending.event)?;
                        public(
                            groups,
                            event
                                .public_label
                                .as_deref()
                                .ok_or("public channel absent")?,
                            event.sweep,
                            next,
                        )?;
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
                        let label = &self.law.delivery_mark(&pending.event)?
                            .completion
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
                            self.law.delivery_mark(&pending.event)?.completion.ok_or("terminal contract absent")?,
                            &pending
                                .completion
                                .as_ref()
                                .ok_or("completion absent")?
                                .order,
                        )?;
                    }
                    next.pending.retain(pending_notification_unresolved);
                    groups.entry(ArrivalMark::Other(key)).or_default().push(next);
                }
            }
            self.model
                .immediate_emissions(self.law, branch, flow, None, |label, next, _| {
                    groups
                        .entry(ArrivalMark::Other(format!("other:{label}")))
                        .or_default()
                        .push(next);
                    Ok(())
                })?;
            Ok(())
        };
        for branch in branches {
            if emitted == Emitted::Notifications {
                emit_other(branch, &mut groups)?;
                continue;
            }
            if let Some(dt) = step.filter(|_| branch.unnotified.iter().any(|u| u.presence() != 1.0))
            {
                let trials = branch.unnotified_total()? as usize;
                let theta = branch.theta.probabilities()?;
                let active = theta.iter().filter(|p| **p > 0.0).count();
                let cohorts = branch.public_receipt_groups().count();
                let budget = self.law.maximum_branches / active / cohorts;
                let needs_rule = theta
                    .iter()
                    .zip(&self.law.delivery.hypotheses)
                    .any(|(&pi, law)| pi > 0.0 && law.public_rates[0] > 0.0);
                let rule = if needs_rule {
                    // The quadrature order is determined by the PGF degree.
                    // `maximum_branches` limits retained posterior support and
                    // must not turn an otherwise supported emission into a
                    // mathematical refusal. Support projection is accounted
                    // for by the surrounding bounded measures.
                    let quadrature_budget = budget.max(trials.div_ceil(2));
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        arrival_rules.entry(trials)
                    {
                        entry.insert(unnotified::arrival_rule(trials, quadrature_budget)?);
                    }
                    arrival_rules[&trials].as_slice()
                } else {
                    &[]
                };
                for (i, pi) in theta.into_iter().enumerate().filter(|(_, pi)| *pi > 0.0) {
                    let point =
                        self.model
                            .joint_point(branch, i, positive_product(branch.mass, pi)?)?;
                    let rate = self.law.delivery.hypotheses[i].public_rates[0];
                    let width = -(-positive_product(rate, dt)?).exp_m1();
                    if rate > 0.0 {
                        let integration_rate = width / dt;
                        if !integration_rate.is_finite() || integration_rate <= 0.0 {
                            return Err(
                                "PGF first-arrival integration rate outside numeric support".into(),
                            );
                        }
                        for (index, group) in point.public_receipt_groups() {
                            let item = &group[0];
                            let mut residual = point.clone();
                            let derivative = residual.remove_public_receipt_group(index)?;
                            for &(node, weight) in rule {
                                let mut arrived = residual.clone();
                                // Change variable to x=1-width*node. Removing the
                                // arriving trial leaves only the other clocks to tilt.
                                let clock = -(-positive_product(width, node)?).ln_1p();
                                arrived.advance_public_counts(1.0, clock, true)?;
                                arrived.mass = positive_product(
                                    arrived.mass,
                                    positive_product(
                                        derivative,
                                        positive_product(weight, integration_rate)?,
                                    )?,
                                )?;
                                public(&mut groups, &item.label, item.sweep, arrived)?;
                            }
                        }
                    }
                }
                continue;
            }
            let in_flight = branch.unnotified_total()?;
            let clocks = match step {
                Some(dt) if in_flight > 0.0 => self
                    .law
                    .delivery
                    .hypotheses
                    .iter()
                    .map(|p| unnotified::PublicClock::new(p.public_rates[0], dt, in_flight))
                    .collect::<Result<Vec<_>>>()?,
                _ => Vec::new(),
            };
            for (index, group) in branch.public_receipt_groups() {
                let item = &group[0];
                let mut arrived = branch.clone();
                let count = arrived.remove_public_receipt_group(index)?;
                let label = &item.label;
                let weights: Vec<_> = if clocks.is_empty() {
                    self.law
                        .delivery
                        .hypotheses
                        .iter()
                        .map(|p| positive_product(p.public_rates[0], count))
                        .collect::<Result<_>>()?
                } else {
                    let dt = step.ok_or("public split clock missing step")?;
                    clocks
                        .iter()
                        .map(|clock| {
                            let rate = clock.some_receipt / dt;
                            if clock.some_receipt > 0.0 && rate == 0.0 {
                                return Err("public arrival rate loses positive support".into());
                            }
                            positive_product(count / in_flight, rate)
                        })
                        .collect::<Result<_>>()?
                };
                if let Some(next) = self.model.joint_reweight(&arrived, &weights)? {
                    public(&mut groups, label, item.sweep, next)?;
                }
            }
        }
        Ok(groups)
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
        if !self.supports_action(state, id)? {
            return Err(format!("{}: belief_qvi:{}", qvi::OUTSIDE_SUPPORT, line!()).into());
        }
        let known = &self.model.modes[state.known_mode];
        if known.flows.iter().any(|flow| flow.id == id) {
            return self.wait_action(state, id, self.review_duration(state, remaining, id)?);
        }
        let impulse = known
            .interventions
            .iter()
            .find(|impulse| impulse.id == id)
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        let mut next =
            self.model
                .joint_apply_intervention(self.law, state, id, impulse.reset.mode)?;
        self.refresh_known_quote_edges(&mut next)?;
        Ok(Self::intervention_action(state, id, next))
    }
    /// Package the one observable command-reset outcome. A live root may
    /// already have bound this successor to the exact prepared Core plan.
    pub(super) fn intervention_action(
        state: &JointPosterior,
        id: &str,
        next: JointPosterior,
    ) -> qvi::SparseAction<JointPosterior> {
        let reward = joint_wealth(&next) - joint_wealth(state);
        qvi::SparseAction {
            id: id.into(),
            outcomes: vec![qvi::SparseOutcome {
                probability: 1.0,
                duration: 0.0,
                state: next,
                reward,
            }],
            local_error: None,
            first_arrival_numerical_error: None,
        }
    }
    /// Observable candidates paired with their flow/impulse kind. A plan
    /// must also be supported by the posterior before it can enter a menu.
    pub(super) fn action_candidates(
        &self,
        state: &JointPosterior,
    ) -> Result<impl Iterator<Item = (&str, bool)>> {
        let mode = self.model.modes.get(state.known_mode).ok_or(qvi::OUTSIDE_SUPPORT)?;
        Ok(mode.flows.iter().map(|flow| (flow.id.as_str(), true))
            .chain(mode.interventions.iter().map(|action| (action.id.as_str(), false))))
    }

    /// Check availability in the current observable mode and its physical
    /// support before running an expensive transition. Command interventions
    /// transport one common bundle even across distinct hidden modes.
    pub(super) fn supports_action(&self, state: &JointPosterior, id: &str) -> Result<bool> {
        let known = self
            .model
            .modes
            .get(state.known_mode)
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        if known.flows.iter().any(|flow| flow.id == id) {
            return Ok(state.branches.iter().all(|branch| {
                self.model
                    .modes
                    .get(branch.state.mode)
                    .is_some_and(|mode| mode.flows.iter().any(|candidate| candidate.id == id))
            }));
        }
        Ok(known.interventions.iter().any(|action| action.id == id)
            && (self.law.command_intervention(state.known_mode, id)
                || state.branches.iter().all(|branch| {
                    self.model.modes.get(branch.state.mode).is_some_and(|mode| {
                        mode.interventions
                            .iter()
                            .any(|candidate| candidate.id == id)
                    })
                })))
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
        let dt = self.selected_review_duration(time, remaining, state, flow, review)?;
        self.wait_action(state, flow, dt)
    }

    pub(super) fn selected_review_duration(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
        flow: &str,
        review: f64,
    ) -> Result<f64> {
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
            return Err(format!("{}: belief_qvi:{}", qvi::OUTSIDE_SUPPORT, line!()).into());
        }
        let dt = remaining.min(review);
        if state.time + dt <= state.time {
            return Err("joint control time underflow".into());
        }
        Ok(dt)
    }
    pub(super) fn wait_action(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        let before = joint_wealth(state);
        let mut outcomes = Vec::new();
        let (raw, escaped, approximation) = self.wait_action_raw(state, flow, dt)?;
        for (_, mut posterior) in raw {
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
        let missing = 1.0 - total;
        if !total.is_finite() || total <= 0.0 || !escaped.is_finite() || escaped < 0.0
            || missing < -1e-9 || missing > escaped + 1e-9
        {
            return Err("joint observable transition does not conserve probability".into());
        }
        if escaped > 0.0 || approximation > 0.0 {
            // The retained rows are the projection of the first-arrival law
            // on the represented states. Twice the omitted-mass upper bound
            // encloses the L1 cost of renormalizing; pooled sweeps add the
            // L1 mass of their signed difference (two-sided, already L1).
            // No value range is proved for either, so the local error is
            // Unknown.
            for outcome in &mut outcomes {
                outcome.probability /= total;
            }
            return Ok(qvi::SparseAction {
                id: flow.into(),
                outcomes,
                local_error: None,
                first_arrival_numerical_error: Some((2.0 * escaped.min(1.0) + approximation).min(2.0)),
            });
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
            first_arrival_numerical_error: local_error.filter(|error| *error == 0.0),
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
    ) -> Result<(Vec<(String, JointPosterior)>, f64, f64)> {
        // The outcome grid is the released mesh; positivity is kept by the
        // adaptive substeps inside each of its steps.
        let mesh = self.propagation_mesh_with(
            state.time,
            state.time + dt,
            dt,
            self.propagation.maximum_step,
        )?;
        let mut escaped = 0.0;
        let mut approximation = 0.0;
        let outcomes = self.wait_action_raw_on_mesh(state, flow, dt, &mut escaped, &mut approximation, &mesh)?;
        Ok((outcomes, escaped, approximation))
    }
    /// Moment-preserving compression of the cubature atoms of each context.
    ///
    /// A context is the atoms that agree on everything except their
    /// diffusing coordinates and accrued wealth (execution, hidden mode,
    /// pending and unnotified events, theta); different contexts are never
    /// merged. Repeated cubature multiplies a context's atoms by 2k each
    /// step; a capacity projection would then keep an arbitrary subset and
    /// understate the predictive spread. A context with more atoms than its
    /// sigma set is replaced by points with the same mean and covariance of
    /// its diffusing coordinates and wealth: symmetric pairs along the
    /// Cholesky columns of the unbounded block, and for a bounded
    /// coordinate uncorrelated with the rest the two-point pair inside its
    /// support of `bounded_pair`. A context where neither applies keeps its
    /// atoms. Closing the law at two moments is an approximation without a
    /// certified error (the propagation already reports it Unknown).
    fn compress_context_atoms(&self, atoms: Vec<JointBranch>, flow: &str) -> Result<Vec<JointBranch>> {
        if atoms.iter().any(|b| b.covariance.is_some() || b.path_risk.is_some()) {
            return Ok(atoms);
        }
        let prefix = self.model.hidden_states.saturating_sub(1);
        let supports = self.bounded_supports(flow)?;
        let mut diffusing = std::collections::BTreeSet::new();
        for branch in &atoms {
            let f = self.model.joint_flow(&branch.state, flow)?;
            for (axis, field) in f.variance.iter().enumerate() {
                if !(field.coefficients.iter().all(|c| *c == 0.0) && field.nonlinear.is_empty() && field.intercept == 0.0) {
                    diffusing.insert(axis);
                }
            }
            for factor in &f.factors {
                for (axis, loading) in factor.loadings.iter().enumerate() {
                    if *loading != 0.0 {
                        diffusing.insert(axis);
                    }
                }
            }
        }
        if diffusing.iter().any(|&axis| axis < prefix) {
            return Ok(atoms);
        }
        let axes: Vec<usize> = diffusing.into_iter().collect();
        let k = axes.len() + 1;
        let mut contexts: std::collections::BTreeMap<Vec<u8>, Vec<JointBranch>> = std::collections::BTreeMap::new();
        for branch in atoms {
            if branch.mass == 0.0 {
                continue;
            }
            let mut key = branch.clone();
            key.mass = 0.0;
            for &axis in &axes {
                key.state.coordinates[axis] = 0.0;
            }
            key.accrued_wealth = 0.0;
            key.accrued_wealth_bounds = qvi::cell_enclosure::Interval::point(0.0);
            let key = serde_json::to_vec(&key).map_err(|e| e.to_string())?;
            contexts.entry(key).or_default().push(branch);
        }
        let mut out = Vec::new();
        for (_, group) in contexts {
            if group.len() <= 2 * k {
                out.extend(group);
                continue;
            }
            let mass: f64 = group.iter().map(|b| b.mass).sum();
            let point = |b: &JointBranch| -> Vec<f64> {
                axes.iter().map(|&a| b.state.coordinates[a]).chain(std::iter::once(b.accrued_wealth)).collect()
            };
            let mut mean = vec![0.0; k];
            for b in &group {
                for (m, x) in mean.iter_mut().zip(point(b)) {
                    *m += b.mass / mass * x;
                }
            }
            let mut cov = vec![0.0; k * k];
            for b in &group {
                let x = point(b);
                let w = b.mass / mass;
                for i in 0..k {
                    for j in 0..k {
                        cov[i * k + j] += w * (x[i] - mean[i]) * (x[j] - mean[j]);
                    }
                }
            }
            // A bounded coordinate is handled alone, if uncorrelated.
            let bounded: Vec<(usize, f64, f64)> = axes.iter().enumerate().filter_map(|(slot, &axis)| {
                supports.as_ref().and_then(|list| list.iter().find(|(a, _, _)| *a == axis)).map(|&(_, lo, hi)| (slot, lo, hi))
            }).collect();
            let scale = |i: usize| cov[i * k + i].abs().max(1e-300);
            let separable = bounded.iter().all(|&(b, _, _)| {
                (0..k).all(|j| j == b || cov[b * k + j].abs() <= 1e-9 * (scale(b) * scale(j)).sqrt())
            });
            if !separable {
                // A bounded coordinate correlated with the rest: the sigma
                // pairs of the whole covariance, each kept inside the
                // bounded supports by its own asymmetric pair.
                match correlated_sigma_points(&mean, &cov, k, &bounded) {
                    Some(points) => {
                        let template = group[0].clone();
                        let bounds = group.iter().skip(1).fold(template.accrued_wealth_bounds, |a, b| {
                            qvi::cell_enclosure::Interval {
                                lower: a.lower.min(b.accrued_wealth_bounds.lower),
                                upper: a.upper.max(b.accrued_wealth_bounds.upper),
                            }
                        });
                        for (x, weight) in points {
                            let mut b = template.clone();
                            b.mass = positive_product(mass, weight)?;
                            for (slot, &axis) in axes.iter().enumerate() {
                                b.state.coordinates[axis] = x[slot];
                            }
                            b.accrued_wealth = x[k - 1];
                            b.accrued_wealth_bounds = bounds;
                            if b.mass > 0.0 {
                                out.push(b);
                            }
                        }
                    }
                    None => out.extend(group),
                }
                continue;
            }
            let free: Vec<usize> = (0..k).filter(|i| !bounded.iter().any(|(b, _, _)| b == i)).collect();
            // Cholesky of the free block, skipping null pivots.
            let f = free.len();
            let mut l = vec![0.0; f * f];
            let mut columns = Vec::new();
            for c in 0..f {
                let mut d = cov[free[c] * k + free[c]];
                for t in 0..c {
                    d -= l[c * f + t] * l[c * f + t];
                }
                let tolerance = 1e-12 * scale(free[c]);
                if d <= tolerance {
                    continue;
                }
                let root = d.sqrt();
                l[c * f + c] = root;
                for r in c + 1..f {
                    let mut v = cov[free[r] * k + free[c]];
                    for t in 0..c {
                        v -= l[r * f + t] * l[c * f + t];
                    }
                    l[r * f + c] = v / root;
                }
                columns.push(c);
            }
            let directions = columns.len() + bounded.iter().filter(|(b, _, _)| cov[b * k + b] > 0.0).count();
            if directions == 0 {
                let mut base = group[0].clone();
                base.mass = mass;
                for (slot, &axis) in axes.iter().enumerate() {
                    base.state.coordinates[axis] = mean[slot];
                }
                base.accrued_wealth = mean[k - 1];
                out.push(base);
                continue;
            }
            let r = directions as f64;
            let template = group[0].clone();
            let bounds = group.iter().fold(None::<qvi::cell_enclosure::Interval>, |acc, b| {
                Some(match acc {
                    None => b.accrued_wealth_bounds,
                    Some(a) => qvi::cell_enclosure::Interval { lower: a.lower.min(b.accrued_wealth_bounds.lower), upper: a.upper.max(b.accrued_wealth_bounds.upper) },
                })
            }).unwrap_or(template.accrued_wealth_bounds);
            let make = |x: &[f64], weight: f64| -> Result<JointBranch> {
                let mut b = template.clone();
                b.mass = positive_product(mass, weight)?;
                for (slot, &axis) in axes.iter().enumerate() {
                    b.state.coordinates[axis] = x[slot];
                }
                b.accrued_wealth = x[k - 1];
                b.accrued_wealth_bounds = bounds;
                Ok(b)
            };
            let mut points = Vec::new();
            for &c in &columns {
                for sign in [-1.0, 1.0] {
                    let mut x = mean.clone();
                    for (row, &slot) in free.iter().enumerate() {
                        x[slot] += sign * r.sqrt() * l[row * f + c];
                    }
                    points.push((x, 1.0 / (2.0 * r)));
                }
            }
            let mut feasible = true;
            for &(b, lo, hi) in &bounded {
                let v = cov[b * k + b];
                if v <= 0.0 {
                    continue;
                }
                let step = (r * v).sqrt();
                let m = mean[b];
                let (low, high) = if m - step >= lo && m + step <= hi {
                    (step, step)
                } else {
                    let room_low = (m - lo) * (1.0 - 1e-12);
                    let room_high = (hi - m) * (1.0 - 1e-12);
                    if !(room_low > 0.0 && room_high > 0.0) || room_low * room_high < step * step {
                        feasible = false;
                        break;
                    }
                    let low = step.clamp(step * step / room_high, room_low);
                    (low, step * step / low)
                };
                let total = low + high;
                let mut a = mean.clone();
                a[b] = m - low;
                points.push((a, high / total / r));
                let mut c = mean.clone();
                c[b] = m + high;
                points.push((c, low / total / r));
            }
            if !feasible {
                out.extend(group);
                continue;
            }
            for (x, w) in points {
                out.push(make(&x, w)?);
            }
        }
        Ok(out)
    }

    /// Upper bound of the total jump hazard of `state` over a step without
    /// an event: on such a path Hawkes memory only decays, command and
    /// receipt rates are constant, and a coordinate with a bounded diffusion
    /// (the depth imbalance in [-1, 1]) stays inside the support of its own
    /// variance field, so the hazard is bounded by its value at the step's
    /// start with each bounded coordinate at the worse end of its support
    /// (the queue-reactive baseline is monotone in it).
    pub(super) fn hazard_envelope(&self, state: &JointPosterior, flow: &str) -> Result<f64> {
        let cached = self.bounded_supports(flow)?;
        let n = self.model.dimension;
        let prefix = self.model.hidden_states.saturating_sub(1);
        let mut top = 0.0_f64;
        for branch in state.branches.iter() {
            if branch.mass == 0.0 {
                continue;
            }
            let f = self.model.joint_flow(&branch.state, flow)?;
            let mut corners: Vec<Vec<f64>> = vec![branch.state.coordinates.clone()];
            for axis in prefix..n {
                let found = match &cached {
                    Some(list) => list.iter().find(|(a, _, _)| *a == axis).map(|&(_, l, h)| (l, h)),
                    None => support_ends(&f.variance[axis], &branch.state.coordinates, axis)?,
                };
                if let Some((low, high)) = found
                {
                    corners = corners
                        .into_iter()
                        .flat_map(|c| {
                            let mut a = c.clone();
                            a[axis] = low;
                            let mut b = c;
                            b[axis] = high;
                            [a, b]
                        })
                        .collect();
                }
            }
            for (i, probability) in branch.theta.probabilities()?.into_iter().enumerate() {
                if probability == 0.0 {
                    continue;
                }
                for corner in &corners {
                    let mut point = self.model.joint_point(branch, i, branch.mass)?;
                    point.state.coordinates.clone_from(corner);
                    top = top.max(self.model.joint_hazard(self.law, &point, flow, i)?);
                }
            }
        }
        Ok(top)
    }

    /// The bounded diffusing axes of `flow` with their supports, computed
    /// once per law: None when some mode's variance field on such an axis
    /// is not one common function of that axis alone (callers then search
    /// each state's own field).
    fn bounded_supports(&self, flow: &str) -> Result<Option<Vec<(usize, f64, f64)>>> {
        if let Some(found) = self.law.cache.bounded_supports.lock().map_err(|_| "support cache poisoned")?.get(flow) {
            return Ok(found.clone());
        }
        let n = self.model.dimension;
        let prefix = self.model.hidden_states.saturating_sub(1);
        let flows: Vec<&FlowSpec> = self.model.modes.iter().flat_map(|m| &m.flows).filter(|f| f.id == flow).collect();
        let mut supports = Some(Vec::new());
        if let Some(first) = flows.first() {
            for axis in prefix..n {
                let field = &first.variance[axis];
                if field.nonlinear.is_empty() {
                    continue;
                }
                let key = serde_json::to_vec(field).map_err(|e| e.to_string())?;
                let common = single_axis(field, axis)
                    && flows.iter().all(|f| serde_json::to_vec(&f.variance[axis]).is_ok_and(|other| other == key));
                if !common {
                    supports = None;
                    break;
                }
                let origin = vec![0.0; n];
                if let Some((low, high)) = support_ends(field, &origin, axis)? {
                    if let Some(list) = supports.as_mut() {
                        list.push((axis, low, high));
                    }
                }
            }
        }
        self.law.cache.bounded_supports.lock().map_err(|_| "support cache poisoned")?.insert(flow.to_owned(), supports.clone());
        Ok(supports)
    }

    /// The step bound of the propagation from `state`: the released maximum
    /// step, shortened so that the hazard envelope times the step is at
    /// most one half. The point rows are uniformized
    /// (`Model::accumulate_joint_point_row`), positive at any step; this
    /// bound keeps the Poisson series short and limits how far the rates
    /// move while the step freezes the continuous coordinates at its
    /// endpoint. Filter and control use this one rule.
    pub(super) fn adaptive_step(&self, state: &JointPosterior, flow: &str) -> Result<f64> {
        let hazard = self.hazard_envelope(state, flow)?;
        let mut step = self.propagation.maximum_step;
        if hazard > 0.0 {
            step = step.min(0.5 / hazard);
        }
        Ok(step.min(self.diffusion_step_bound(state, flow)?))
    }

    /// The largest step whose cubature points stay inside every bounded
    /// diffusing coordinate: with k cubature factors a point moves by
    /// √(k h v(x)) on an axis of variance v(x), and the two-point pair of
    /// `bounded_pair` exists while k h v(x) ≤ (x − low)(high − x)
    /// (Bhatia–Davis). For σ²(1 − x²) on [−1, 1] this is h ≤ 1 / (k σ²).
    fn diffusion_step_bound(&self, state: &JointPosterior, flow: &str) -> Result<f64> {
        let cached = self.bounded_supports(flow)?;
        let n = self.model.dimension;
        let prefix = self.model.hidden_states.saturating_sub(1);
        let mut bound = f64::INFINITY;
        for branch in state.branches.iter() {
            if branch.mass == 0.0 {
                continue;
            }
            let f = self.model.joint_flow(&branch.state, flow)?;
            let x = &branch.state.coordinates;
            let mut count = 0usize;
            for field in &f.variance {
                if field.at(x)? > 0.0 {
                    count += 1;
                }
            }
            for factor in &f.factors {
                if factor.variance.at(x)? > 0.0 && factor.loadings.iter().any(|v| *v != 0.0) {
                    count += 1;
                }
            }
            if count == 0 {
                continue;
            }
            for axis in prefix..n {
                let found = match &cached {
                    Some(list) => list.iter().find(|(a, _, _)| *a == axis).map(|&(_, l, h)| (l, h)),
                    None => support_ends(&f.variance[axis], x, axis)?,
                };
                let Some((low, high)) = found else {
                    continue;
                };
                let variance = f.variance[axis].at(x)?;
                if variance > 0.0 {
                    let room = (x[axis] - low) * (high - x[axis]);
                    bound = bound.min(room / (count as f64 * variance) * (1.0 - 1e-9));
                }
            }
        }
        Ok(bound)
    }

    /// One step of a mesh on [start, end] (`duration` long) after `elapsed`
    /// with step bound `step`: the step and the elapsed time after it.
    pub(super) fn mesh_step(
        &self,
        start: f64,
        end: f64,
        duration: f64,
        elapsed: f64,
        step: f64,
    ) -> Result<(f64, f64)> {
        if !step.is_finite() || step <= 0.0 {
            return Err("invalid propagation step bound".into());
        }
        let dt = step.min(duration - elapsed);
        // The last step lands on `duration` exactly: elapsed + (duration
        // - elapsed) can round one ulp short, and at model times of 1e5 s
        // start + that sum already rounds to `end`. A remainder the
        // timestamps cannot resolve is not a further step: it joins this
        // one, so `dt` may exceed `step` by less than one timestamp ulp.
        let next_elapsed = if dt >= duration - elapsed || start + (elapsed + dt) >= end {
            duration
        } else {
            elapsed + dt
        };
        let dt = next_elapsed - elapsed;
        let now = if elapsed == 0.0 { start } else { start + elapsed };
        let next = if next_elapsed == duration { end } else { start + next_elapsed };
        if !dt.is_finite()
            || dt <= 0.0
            || next_elapsed <= elapsed
            || next <= now
            || next > end
            || (next_elapsed < duration && next == end)
        {
            return Err("released propagation mesh exceeds timestamp precision".into());
        }
        Ok((dt, next_elapsed))
    }

    fn propagation_mesh_with(&self, start: f64, end: f64, duration: f64, step: f64) -> Result<Vec<f64>> {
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
            let (dt, next_elapsed) = self.mesh_step(start, end, duration, elapsed, step)?;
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
        escaped_mass: &mut f64,
        approximation_mass: &mut f64,
        mesh: &[f64],
    ) -> Result<Vec<(String, JointPosterior)>> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::FirstArrival);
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
        // Prepared commands are not physical. There is no release law for
        // the Core scheduler's decision-to-durable-attempt delay. The online
        // filter transports attempts at their recorded times; an autonomous
        // prediction must not manufacture one from the propagation mesh.
        let mut survivor = state.clone();
        let mut survival_mass = 1.0;
        let mut elapsed = 0.0;
        let mut outcomes = Vec::new();
        let mut substeps = 0usize;
        // A receipt is timed at its adaptive substep endpoint. Only the
        // silent posterior advances into the following substep.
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
            if next_time <= survivor.time {
                return Err("frozen first-arrival mesh violates clock".into());
            }
            let grid_start = survivor.time;
            let grid = next_time - grid_start;
            let mut inner = 0.0;
            while inner < grid {
                qvi::check_decision_deadline()?;
                substeps += 1;
                if substeps > self.propagation.maximum_steps {
                    return Err(format!(
                        "{}: first-arrival substeps exceed the released step count",
                        qvi::COMPUTE_DEADLINE
                    )
                    .into());
                }
                let mut sub_escaped = 0.0;
                let bound = self.adaptive_step(&survivor, flow)?;
                let (sub, inner_next) = self.mesh_step(grid_start, next_time, grid, inner, bound)?;
                let sub_end = if inner_next == grid { next_time } else { grid_start + inner_next };
                // The continuous step is projected onto at most
                // `maximum_branches` atoms; its omitted mass joins the
                // row's projection error, and the endpoint is renormalized.
                let mut diffused = qvi::cell_enclosure::Interval::point(0.0);
                let (mut endpoint, _) =
                    self.latent_endpoint(&survivor, flow, sub_end, sub, Some(&mut diffused))?;
                if diffused.upper > 0.0 {
                    if !diffused.upper.is_finite() || endpoint.branches.is_empty() {
                        return Err(format!("{}: first-arrival diffusion lost its support", qvi::COMPUTE_DEADLINE).into());
                    }
                    let retained = normalize_joint(&mut endpoint)?;
                    if retained > 1.0 + 1e-9 || 1.0 - retained > diffused.upper + 1e-9 {
                        return Err("first-arrival diffusion mass outside projection enclosure".into());
                    }
                    sub_escaped += diffused.upper * survival_mass;
                    survival_mass = positive_product(survival_mass, retained)?;
                }
                // One marked absorbing propagation of the substep: the
                // uniformized silent row on at most `maximum_branches`
                // states (FSP: omitted mass is escaped, not renormalized),
                // and, at every Poisson term n, each observable transition
                // it kills absorbed at its successor with weight
                // P(N > n) rate / Lambda — the marked first-arrival measure
                // sum_n P(N > n) P_silent^n K_j / Lambda, label by label.
                // Anonymous public counts are transformed over the whole
                // substep at its start (the PGF law); their arrivals are the
                // mass that transform removes, placed by the same PGF.
                let before = survival_mass;
                let mut absorbed = MarkedArrivals::new();
                // Pooled unfilled sweeps: their L1 approximation joins the
                // first-arrival numerical error (two-sided), not the escape.
                // Observation-driven public market (final design §3): a public
                // sweep is an observed arrival, killed in the silent row and
                // absorbed with its pooled mark below. Pooled unfilled sweeps'
                // L1 approximation joins the first-arrival numerical error
                // (two-sided), not the escape.
                let mut measure = JointBranchMeasure::new(self.law.maximum_branches)
                    .retain_bounded()
                    .with_pooled_sweeps()
                    .with_observed_public();
                let sweep_escape = std::cell::Cell::new(0.0_f64);
                let sweep_approximation = std::cell::Cell::new(0.0_f64);
                {
                    let mut notification_rows = std::collections::HashMap::new();
                    let mut sink = |current: &JointPosterior, weight: f64| -> Result<()> {
                        if weight == 0.0 { return Ok(()); }
                        for branch in &current.branches {
                            qvi::check_decision_deadline()?;
                            let mut unit = branch.clone();
                            unit.mass = 1.0;
                            let key = super::key_bytes::to_key(&unit).map_err(|e| e.to_string())?;
                            let cache_room = notification_rows.len() < self.law.maximum_branches;
                            let generated;
                            let (marks, escape_rate, approximation_rate) = match notification_rows.entry(key) {
                                std::collections::hash_map::Entry::Occupied(entry) => &*entry.into_mut(),
                                std::collections::hash_map::Entry::Vacant(entry) => {
                                    let mut rows = self.predicted_emissions(std::iter::once(&unit), flow, None, Emitted::Notifications)?;
                                    let (escape, approximation) = self.observed_sweep_arrivals(&unit, flow, current.time, &mut rows)?;
                                    generated = (rows, escape, approximation);
                                    if cache_room { &*entry.insert(generated) } else { &generated }
                                }
                            };
                            let scale = positive_product(branch.mass, weight)?;
                            sweep_escape.set(super::numeric::nonnegative_add_upper(sweep_escape.get(),
                                super::numeric::nonnegative_product_upper(*escape_rate, scale)?)?);
                            sweep_approximation.set(super::numeric::nonnegative_add_upper(sweep_approximation.get(),
                                super::numeric::nonnegative_product_upper(*approximation_rate, scale)?)?);
                            for (label, rows) in marks {
                                let entry = absorbed.entry(label.clone()).or_default();
                                for row in rows {
                                    let mut row = row.clone();
                                    row.mass = positive_product(positive_product(row.mass, branch.mass)?, weight)?;
                                    if row.mass > 0.0 { entry.push(row); }
                                }
                            }
                        }
                        Ok(())
                    };
                    self.model.accumulate_absorbing(
                        self.law,
                        &endpoint,
                        flow,
                        sub,
                        endpoint.time,
                        true,
                        self.propagation.tolerance,
                        &mut measure,
                        Some(&mut sink),
                    )?;
                }
                let escaped = measure.escaped().add(qvi::cell_enclosure::Interval { lower: 0.0, upper: sweep_escape.get() })?;
                let approximated = super::numeric::nonnegative_add_upper(measure.approximated(), sweep_approximation.get())?;
                let mut silent = endpoint.with_branches(measure.into_belief());
                silent.time = endpoint.time;
                if !escaped.upper.is_finite() || escaped.lower < 0.0 {
                    return Err("first-arrival projection mass is invalid".into());
                }
                *approximation_mass = super::numeric::nonnegative_add_upper(*approximation_mass,
                    super::numeric::nonnegative_product_upper(approximated, before)?)?;
                // Count rows carry the label-specific, time-averaged first
                // receipt density of the PGF split over this interval.
                if endpoint.branches.iter().any(|branch| !branch.unnotified.is_empty()) {
                    for (label, branches) in self.predicted_emissions(&endpoint.branches, flow, Some(sub), Emitted::Counts)? {
                        let entry = absorbed.entry(label).or_default();
                        for mut row in branches {
                            row.mass = positive_product(row.mass, sub)?;
                            if row.mass > 0.0 {
                                entry.push(row);
                            }
                        }
                    }
                }
                let silent_mass = normalize_joint(&mut silent)?;
                let mut absorbed = self.partition_arrivals(absorbed)?;
                let absorbed_mass: f64 = absorbed.values().flatten().map(|b| b.mass).sum();
                // Conservation is the check that every killed transition was
                // absorbed: what is neither silent nor absorbed must be within
                // the escaped (cut tail, omitted) mass.
                let residual = 1.0 - silent_mass - absorbed_mass;
                if !residual.is_finite() || residual < -1e-9 || residual > escaped.upper + 1e-9 {
                    return Err(format!(
                        "marked first arrival does not conserve mass: silent {silent_mass:e} absorbed {absorbed_mass:e} escaped <= {:e}",
                        escaped.upper
                    ));
                }
                self.model.validate_joint(self.law, &silent)?;
                sub_escaped += escaped.upper * before;
                survival_mass = positive_product(survival_mass, silent_mass)?;
                for branches in absorbed.values_mut() {
                    for branch in branches {
                        branch.mass = positive_product(branch.mass, before)?;
                    }
                }
                outcomes.extend(self.project_first_arrival(&silent, flow, absorbed.into_iter().collect(), escaped_mass)?);
                *escaped_mass += sub_escaped;
                survivor = silent;
                inner = inner_next;
                // Once the silent mass is below the release's numerical
                // tolerance, the rest of the interval carries no more than
                // that mass: it is omitted (a true submeasure cut, one-sided,
                // charged to the escaped mass) instead of being propagated
                // to the review time. Under the observation-driven public
                // law silence decays at the public trade rate, so this ends
                // the integration within milliseconds, not at the review.
                if survival_mass <= self.propagation.tolerance {
                    *escaped_mass = super::numeric::nonnegative_add_upper(*escaped_mass, survival_mass)?;
                    return Ok(outcomes);
                }
            }
            // The count of outcomes is the Bellman solver's resource
            // (`SparseOptions::maximum_outcomes`, a budget leaf when it is
            // exceeded), not the filter's observation-history capacity.
            elapsed = next_elapsed;
        }
        if elapsed != dt || survivor.time != end {
            return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
        }
        for branch in &mut survivor.branches {
            branch.mass = positive_product(branch.mass, survival_mass)?;
        }
        let silent = vec![("silent".to_string(), std::mem::take(&mut survivor.branches))];
        outcomes.extend(self.project_first_arrival(&survivor, flow, silent, escaped_mass)?);
        Ok(outcomes)
    }
    /// Each observable stratum keeps at most the law's branch capacity; mass
    /// beyond it is omitted (a true submeasure cut, in absolute probability)
    /// and added to `escaped_mass`.
    fn project_first_arrival<B: Into<JointBelief>>(
        &self,
        endpoint: &JointPosterior,
        flow: &str,
        raw: Vec<(String, B)>,
        escaped_mass: &mut f64,
    ) -> Result<Vec<(String, JointPosterior)>> {
        let mut outcomes = Vec::new();
        for (observation, cells) in raw {
            let branches = cells.into();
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
            }
            let mut alternatives = Vec::new();
            if let Some(label) = observation.strip_prefix("other:") {
                if let Err(original) =
                    update_known_other(self.model, self.law, &mut destination, flow, label, &[])
                {
                    if original != AMBIGUOUS_OTHER_PROJECTION {
                        return Err(original);
                    }
                    // A label alone can be ambiguous. Split only on the actual
                    // source's direct atomic payload, not on latent mark IDs.
                    let source = self
                        .observation
                        .source_axes
                        .iter()
                        .find(|s| s.label == observation)
                        .ok_or(qvi::OUTSIDE_SUPPORT)?;
                    let mut payload: Vec<_> = source.axes.iter().map(|&axis| (axis, 0.0)).collect();
                    if self
                        .validate_atomic_mark_rows(flow, label, &payload)
                        .is_err()
                    {
                        return Err(original);
                    }
                    let mut groups =
                        std::collections::BTreeMap::<Vec<u64>, Vec<JointBranch>>::new();
                    for branch in std::mem::take(&mut destination.branches) {
                        let key = source
                            .axes
                            .iter()
                            .map(|&axis| {
                                let x = branch.state.coordinates[axis];
                                if x == 0.0 { 0 } else { x.to_bits() }
                            })
                            .collect();
                        groups.entry(key).or_default().push(branch);
                        if groups.len() > self.law.maximum_observations {
                            return Err(qvi::COMPUTE_DEADLINE.into());
                        }
                    }
                    for (key, branches) in groups {
                        for (entry, bits) in payload.iter_mut().zip(key) {
                            entry.1 = f64::from_bits(bits);
                        }
                        let mut group = destination.with_branches(branches);
                        update_known_other(
                            self.model, self.law, &mut group, flow, label, &payload,
                        )?;
                        alternatives.push(group);
                    }
                    destination = alternatives.pop().ok_or(qvi::OUTSIDE_SUPPORT)?;
                }
            }
            let source = if observation.starts_with("[\"public-quantity\"") {
                let (_, label, _, _, _): (String, String, i8, i64, Option<i64>) =
                    serde_json::from_str(&observation).map_err(|e| e.to_string())?;
                format!("public:{label}")
            } else {
                observation.clone()
            };
            for mut destination in std::iter::once(destination).chain(alternatives) {
                self.refresh_known_quote_edges(&mut destination)?;
                // Apply the posterior cap after disintegration. A collection of
                // different possible observations is not one conditional posterior.
                let axes = self
                    .observation
                    .axes_for_source(self.model, &destination, &source)?;
                let mut omitted = qvi::cell_enclosure::Interval::point(0.0);
                let (strata, _) = self.diffusion_raw_with_capacity(
                    &destination, flow, 0.0, &axes, &[], Some(&mut omitted),
                )?;
                if !omitted.upper.is_finite() || omitted.upper < 0.0 {
                    return Err("first-arrival stratum omission is invalid".into());
                }
                *escaped_mass = super::numeric::nonnegative_add_upper(*escaped_mass, omitted.upper)?;
                for (coordinates, mut posterior) in strata {
                    // A stratum whose every branch was omitted carries no
                    // represented mass; its mass is already in `escaped_mass`.
                    if posterior.branches.is_empty() {
                        continue;
                    }
                    // Receipt time belongs to the observable sigma-field. Keep
                    // different first-arrival times distinct in the observable successor law.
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
            tick_axes: vec![],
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
        // (None identifies a point law, including an atom in a mixed law).
        let density = density_scale.map(|(_, scale)| scale);
        if density.is_none() && mass > 1.0 + 1e-10 {
            return Err("finite joint observation probability exceeds one".into());
        }
        for (axis, value) in observed {
            next.known_coordinates[*axis] = *value;
        }
        self.refresh_known_quote_edges(&mut next)?;
        self.model.validate_joint(self.law, &next)?;
        Ok(JointTransition {
            expected_wealth: joint_wealth(&next),
            posterior: next,
            log_likelihood: match density {
                Some(scale) => mass.ln() + scale,
                None => mass.min(1.0).ln(),
            },
            operator_error: JointOperatorError::from_projection(None),
            support_projection: None,
        })
    }

    fn diffusion_raw_for_axes(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
        axes: &[usize],
        receipt: &[(usize, f64)],
    ) -> Result<(Vec<(Vec<u64>, JointPosterior)>, Option<(Vec<usize>, f64)>)> {
        self.diffusion_raw_with_capacity(state, flow, dt, axes, receipt, None)
    }

    fn diffusion_raw_with_capacity(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
        axes: &[usize],
        receipt: &[(usize, f64)],
        escaped: Option<&mut qvi::cell_enclosure::Interval>,
    ) -> Result<(Vec<(Vec<u64>, JointPosterior)>, Option<(Vec<usize>, f64)>)> {
        self.diffusion_raw_with_mode(
            state,
            flow,
            dt,
            axes,
            receipt,
            escaped,
            DiffusionMode::Gaussian,
        )
    }

    fn diffusion_raw_with_mode(
        &self,
        state: &JointPosterior,
        flow: &str,
        dt: f64,
        axes: &[usize],
        receipt: &[(usize, f64)],
        mut escaped: Option<&mut qvi::cell_enclosure::Interval>,
        mode: DiffusionMode,
    ) -> Result<(Vec<(Vec<u64>, JointPosterior)>, Option<(Vec<usize>, f64)>)> {
        let bounded = escaped.is_some();
        // A bounded measure may stratify by observable axes only at zero
        // duration and without a receipt: its escaped mass then belongs to
        // no stratum and is charged once against all of them.
        if bounded && (!receipt.is_empty() || (!axes.is_empty() && dt != 0.0)) {
            return Err("bounded latent diffusion cannot select an observation stratum".into());
        }
        if !dt.is_finite() || dt < 0.0 {
            return Err("invalid finite joint diffusion interval".into());
        }
        if let Some(mark) = self.mark_wealth {
            mark.validate(self.model)?;
        }
        let prefix = self.model.hidden_states - 1;
        let n = self.model.dimension;
        let mut groups = std::collections::BTreeMap::<Vec<u64>, JointBranchMeasure>::new();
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
                    let measure = JointBranchMeasure::new(self.law.maximum_branches).at_stage(
                        if receipt.is_empty() {
                            "diffusion"
                        } else {
                            "receipt"
                        },
                        state.time,
                    );
                    if bounded {
                        measure.retain_bounded()
                    } else {
                        measure
                    }
                })
                .insert(branch)?;
            if groups.len() > self.law.maximum_observations {
                return Err(format!("{}: belief_qvi:{}", qvi::COMPUTE_DEADLINE, line!()).into());
            }
            Ok(())
        };
        // Branches conditioned on a real receipt, with the predictive
        // log-density of their Gaussian coordinates (0 for a point match).
        let mixed_prediction = receipt.is_empty()
            && !axes.is_empty()
            && (dt > 0.0
                || state.branches.iter().any(|b| {
                    b.covariance
                        .as_ref()
                        .is_some_and(|c| axes.iter().any(|&axis| c.variance(axis) > 0.0))
                }));
        let mut predictive = Vec::new();
        // Pure propagation atoms, compressed per context before placement.
        let mut latent: Vec<JointBranch> = Vec::new();
        let mut scored: Vec<(JointBranch, Vec<usize>, f64)> = Vec::new();
        let mut accept = |mut branch: JointBranch,
                          scored: &mut Vec<(JointBranch, Vec<usize>, f64)>|
         -> Result<()> {
            if branch.mass == 0.0 {
                return Ok(());
            }
            let mark = match self.mark_wealth {
                Some(mark) => Some((
                    mark.mark_axis,
                    branch.inventory_lots(self.law)? as f64
                        * mark.tick_lot_value,
                )),
                None => None,
            };
            if !receipt.is_empty() {
                if let Some((axes, log_density)) = branch.condition_received(receipt, mark)? {
                    scored.push((branch, axes, log_density));
                }
                return Ok(());
            }
            if mixed_prediction {
                predictive.push(branch);
                return Ok(());
            }
            if axes.is_empty() && receipt.is_empty() && dt > 0.0 {
                latent.push(branch);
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
                // The axis of a factor that moves one coordinate by its own
                // variance field; common factors have none.
                let mut own_axis: Vec<Option<usize>> = Vec::new();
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
                    own_axis.push(Some(axis));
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
                    own_axis.push(None);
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
                                inventory_lots: source.inventory_lots(self.law)?,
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
                mean.add_accrued_wealth(drift_wealth)?;
                // Linear-Gaussian coordinates advance by their exact moment
                // equations and stay one branch (`gaussian`); a path-risk
                // contract needs the per-atom enclosure of the cubature.
                if matches!(mode, DiffusionMode::Gaussian)
                    && let Some((moved, covariance)) = gaussian::step(f, &source, prefix, n, dt)?
                {
                    for (axis, value) in moved {
                        mean.state.coordinates[axis] = value;
                    }
                    mean.covariance = covariance;
                    factors.clear();
                    own_axis.clear();
                }
                let count = factors.len() as f64;
                // Each factor's two points: displacement multiples of the
                // factor and their masses. Symmetric (±√(dt·count), equal
                // mass) unless a point of a one-axis factor leaves the
                // support of that axis' own variance field; then the pair
                // keeps the same mean and variance inside it.
                let pairs = factors
                    .iter()
                    .zip(&own_axis)
                    .map(|(factor, axis)| {
                        let symmetric = (dt * count).sqrt();
                        let half = 1.0 / (2.0 * count);
                        match axis {
                            Some(axis) => bounded_pair(
                                &f.variance[*axis],
                                &mean.state.coordinates,
                                *axis,
                                symmetric * factor[*axis],
                                1.0 / count,
                            )
                            .map(|pair| {
                                pair.map(|((low, low_mass), (high, high_mass))| {
                                    let unit = factor[*axis];
                                    [(-low / unit, low_mass), (high / unit, high_mass)]
                                })
                                .unwrap_or([(-symmetric, half), (symmetric, half)])
                            }),
                            None => Ok([(-symmetric, half), (symmetric, half)]),
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                let directions = factors.iter().zip(&pairs).flat_map(|(factor, pair)| {
                    pair.iter().map(move |&(displacement, weight)| Some((factor, displacement, weight)))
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
                    if let Some((factor, displacement, weight)) = step {
                        candidate.mass = positive_product(candidate.mass, weight)?;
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
                        let inventory = source.inventory_lots(self.law)?;
                        let before_mark = source.state.coordinates[mark.mark_axis];
                        let after_mark = candidate.state.coordinates[mark.mark_axis];
                        if !before_mark.is_finite()
                            || !after_mark.is_finite()
                            || before_mark <= 0.0
                            || after_mark <= 0.0
                        {
                            return Err(format!("{}: belief_qvi:{}", qvi::OUTSIDE_SUPPORT, line!()).into());
                        }
                        let change = after_mark - before_mark;
                        let marked_delta = inventory as f64 * change * mark.tick_lot_value;
                        candidate.add_accrued_wealth(marked_delta)?;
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
        if !latent.is_empty() {
            for branch in self.compress_context_atoms(std::mem::take(&mut latent), flow)? {
                place(branch)?;
            }
        }
        if !predictive.is_empty() {
            if predictive.iter().all(|branch| branch.covariance.is_none()) {
                for branch in predictive {
                    place(branch)?;
                }
            } else {
                // Quadrature integrates the marginal receipt law. At each
                // node Bayes must see *all* compatible hidden branches.
                let mut nodes = std::collections::BTreeMap::<Vec<u64>, (Vec<usize>, f64)>::new();
                for branch in &predictive {
                    let stratum: Vec<_> = axes
                        .iter()
                        .copied()
                        .filter(|&a| {
                            branch
                                .covariance
                                .as_ref()
                                .is_some_and(|p| p.variance(a) > 0.0)
                        })
                        .collect();
                    for (point, weight) in branch.observation_nodes(axes)? {
                        let key = point
                            .iter()
                            .map(|x| if *x == 0.0 { 0 } else { x.to_bits() })
                            .collect();
                        let entry = nodes.entry(key).or_insert_with(|| (stratum.clone(), 0.0));
                        if entry.0 != stratum {
                            return Err(
                                "cubature node collides with a different receipt stratum".into()
                            );
                        }
                        entry.1 += weight;
                        if nodes.len() > self.law.maximum_observations {
                            return Err(qvi::COMPUTE_DEADLINE.into());
                        }
                    }
                }
                let mixture = state.with_branches(predictive);
                let mut outcomes = Vec::with_capacity(nodes.len());
                for (key, (stratum, weight)) in nodes {
                    let received: Vec<_> = axes
                        .iter()
                        .zip(&key)
                        .map(|(&axis, &bits)| (axis, f64::from_bits(bits)))
                        .collect();
                    let (mut groups, density) =
                        self.diffusion_raw_for_axes(&mixture, flow, 0.0, axes, &received)?;
                    if density
                        .as_ref()
                        .map_or(&[][..], |(axes, _)| axes.as_slice())
                        != stratum
                    {
                        return Err(
                            "cubature node lies on a lower-dimensional receipt stratum".into()
                        );
                    }
                    let (observed_key, mut posterior) = groups.pop().ok_or(qvi::OUTSIDE_SUPPORT)?;
                    if observed_key != key || !groups.is_empty() {
                        return Err(
                            "predictive node has inconsistent observable coordinates".into()
                        );
                    }
                    normalize_joint(&mut posterior)?;
                    for branch in &mut posterior.branches {
                        branch.mass = positive_product(weight, branch.mass)?;
                    }
                    outcomes.push((key, posterior));
                }
                return Ok((outcomes, None));
            }
        }
        // Receipt weights are mass × predictive density; the common factor
        // exp(scale) is returned so the masses stay representable.
        let mut density_scale = None;
        if let Some((_, axes, _)) = scored.iter().min_by_key(|(_, axes, _)| axes.len()) {
            // A matching point or lower-dimensional plane carries all the
            // conditional mass there. Densities on a containing plane have
            // different units. Refuse crossings with no common smallest plane.
            let selected = axes.clone();
            if scored
                .iter()
                .any(|(_, axes, _)| !selected.iter().all(|a| axes.contains(a)))
            {
                return Err("exact receipt lies on incomparable observation strata".into());
            }
            scored.retain(|(_, axes, _)| *axes == selected);
            if selected.is_empty() {
                for (branch, _, _) in scored {
                    place(branch)?;
                }
            } else {
                let mut scale = f64::NEG_INFINITY;
                for (branch, _, log_weight) in &mut scored {
                    *log_weight += branch.mass.ln();
                    if !log_weight.is_finite() {
                        return Err("nonfinite Gaussian receipt log weight".into());
                    }
                    scale = scale.max(*log_weight);
                }
                for (mut branch, _, log_weight) in scored {
                    branch.mass = (log_weight - scale).exp();
                    if branch.mass == 0.0 {
                        return Err(
                            "Gaussian receipt weight cannot preserve positive support".into()
                        );
                    }
                    place(branch)?;
                }
                density_scale = Some((selected, scale));
            }
        }
        let mut result = Vec::with_capacity(groups.len());
        for (key, measure) in groups {
            if let Some(total) = escaped.as_deref_mut() {
                *total = total.add(measure.escaped())?;
            }
            let mut posterior = state.with_branches(measure.into_belief());
            for (axis, bits) in axes.iter().zip(&key) {
                posterior.known_coordinates[*axis] = f64::from_bits(*bits);
            }
            self.refresh_known_quote_edges(&mut posterior)?;
            result.push((key, posterior));
        }
        Ok((result, density_scale))
    }
}
impl JointKernel<'_> {
    /// The kernel's identity: its operators' versions and all of its data.
    fn version_of_data(&self) -> Result<String> {
        super::controller::fingerprint(&(
            posterior::KEY_VERSION,
            "joint-normalization-neumaier-v1",
            "joint-complete-execution-support-v1",
            projection::VERSION,
            "joint-source-theta-receipt-law-v56-fifo-mark-support",
            "coupled-one-way-clock-envelope-v1",
            "physical-risk-sweep-decay-tube-v2",
            first_arrival::WAIT_PROOF_VERSION,
            self.model,
            self.law,
            self.propagation,
            self.maximum_review_seconds,
            &self.observation,
            &self.mark_wealth,
        ))
    }
}
impl qvi::SparseInformationModel for JointKernel<'_> {
    type State = JointPosterior;
    fn state_key(&self, time: f64, state: &JointPosterior) -> Result<(u64, Vec<u8>)> {
        Ok((time.to_bits(), self.value_state_key(state)?.into_bytes()))
    }
    fn version(&self) -> Result<String> {
        let Some(cache) = self.version_cache else {
            return self.version_of_data();
        };
        if let Some(version) = cache.get() {
            return Ok(version.clone());
        }
        let version = self.version_of_data()?;
        Ok(cache.get_or_init(|| version).clone())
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
                return Err(format!("{}: belief_qvi:{}", qvi::OUTSIDE_SUPPORT, line!()).into());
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
        let ids = self.action_ids(time, remaining, state)?
            .ok_or("joint kernel omitted its action menu")?;
        ids.iter()
            .map(|id| self.selected_action(time, remaining, state, id)).collect()
    }

    fn action_ids(
        &self,
        _time: f64,
        _remaining: f64,
        state: &JointPosterior,
    ) -> Result<Option<Vec<String>>> {
        let mut actions = Vec::new();
        for (id, _) in self.action_candidates(state)? {
            if self.supports_action(state, id)? {
                actions.push(id.to_owned());
            }
        }
        Ok(Some(actions))
    }

    fn expand_action(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
        id: &str,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        self.selected_action(time, remaining, state, id)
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

pub(crate) fn observed_joint_label(label: &str) -> &str {
    label.split_once("=>").map_or(label, |(base, _)| base)
}
fn transport_other_orders(
    law: &JointLaw,
    source: usize,
    flow: &str,
    label: &str,
    branch: &mut JointBranch,
) -> Result<()> {
    let binding = law.receipts_of(source).find(|e| e.flow == flow && e.label == label)
        .ok_or("command event lacks physical order transport")?;
    let before = branch.clone();
    let transport;
    let (slots, commands) = if let Some(receipt) = binding.command_receipt {
        transport = {
            let mut transport = match &before.execution {
                Some(state) => super::parametric::CatalogTransport::from_state(state.as_ref().clone()),
                None => super::parametric::CatalogTransport::from_mode(&law.catalog[source]),
            };
            receipt.apply(&mut transport)?;
            transport
        };
        branch.execution = Some(std::sync::Arc::new(transport.state));
        (&transport.destination_slots, &transport.destination_commands)
    } else {
        branch.load_execution(law)?;
        (&binding.destination_slots, &binding.destination_commands)
    };
    branch.transport_commands(&before, commands)?;
    branch.transport_priority(&before, slots)?;
    branch.order_keys = slots.iter()
        .map(|slot| slot.and_then(|i| before.order_keys.get(i).cloned().flatten()))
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

// Nonempty payloads are supplied only after structural validation that every
// matching mark resets each observed row to its own constant. Select the
// joint mark/payload before normalization, never a cubature endpoint.
fn matches_reset_payload(mark: &MarkedObservation, payload: &[(usize, f64)]) -> bool {
    payload
        .iter()
        .all(|&(axis, value)| mark.reset.shift.get(axis) == Some(&value))
}

const AMBIGUOUS_OTHER_PROJECTION: &str =
    "observed command does not determine a unique canonical projection";

fn update_known_other(
    model: &Model,
    law: &JointLaw,
    posterior: &mut JointPosterior,
    flow: &str,
    label: &str,
    reset_payload: &[(usize, f64)],
) -> Result<()> {
    let source = State {
        mode: posterior.known_mode,
        coordinates: posterior.known_coordinates.clone(),
    };
    // A frontier stub has no compiled observation law: its row is compiled
    // on demand (`Artifact::extend_frontier`), not read as an absent label.
    if law.is_frontier(source.mode) {
        law.record_frontier_demand(&[source.mode]);
        return Err(format!("{}: {FRONTIER_SUPPORT} at {}", qvi::COMPUTE_DEADLINE, source.mode).into());
    }
    let f = model.joint_flow(&source, flow)?;
    let mut mapped: Option<(
        State,
        Vec<Option<JointOrderBinding>>,
        Vec<JointCommandBinding>,
    )> = None;
    for mark in f.observations.iter().filter(|m| {
        observed_joint_label(&m.label) == label && matches_reset_payload(m, reset_payload)
    }) {
        let binding = law.receipts_of(source.mode).find(|e| e.flow == flow && e.label == mark.label)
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
                return Err(AMBIGUOUS_OTHER_PROJECTION.into());
            }
        } else {
            mapped = Some((state, keys, commands));
        }
    }
    let Some((state, keys, commands)) = mapped else {
        // The known state can lack a receipt its physical branches emit:
        // a Cancel or Amend whose target filled before the fill was
        // notified is rejected by the venue, while the known target is
        // still resting. Apply the same command receipt to the known
        // execution state (the transport the physical row applies).
        let receipt = label
            .strip_prefix("rejected-")
            .and_then(|i| i.parse().ok())
            .map(CommandReceipt::Rejected)
            .or_else(|| {
                label
                    .strip_prefix("receipt-")
                    .and_then(|i| i.parse().ok())
                    .map(CommandReceipt::Confirmed)
            })
            .ok_or("observed command absent from known catalog")?;
        let mut transport = super::parametric::CatalogTransport::from_mode(&law.catalog[source.mode]);
        receipt.apply(&mut transport)?;
        return apply_known_catalog_transport(law, posterior, &transport);
    };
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
        .position(|m| {
            m.inventory_lots == inventory && m.sides == sides && m.commands == current.commands
        })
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
        .position(|mode| {
            mode.inventory_lots == current.inventory_lots
                && mode.sides == sides
                && mode.commands == current.commands
        })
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

impl Model {
    pub(super) fn joint_unobserved_step_with(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        flow: &str,
        dt: f64,
        end: f64,
        tail: f64,
    ) -> Result<(JointPosterior, qvi::cell_enclosure::Interval, f64)> {
        let mut measure = JointBranchMeasure::new(law.maximum_branches)
            .retain_bounded()
            .with_pooled_sweeps()
            .with_observed_public()
            .at_stage("gap", end);
        self.accumulate_joint_point_row(law, prior, flow, dt, end, false, tail, &mut measure)?;
        let escaped = measure.escaped();
        let approximation = measure.approximated();
        let mut next = prior.with_branches(measure.into_belief());
        next.time = end;
        Ok((next, escaped, approximation))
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
            let mut next = branch.clone();
            if apply_terminal_query(law, &mut next, receipt, false)? {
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
        law: &JointLaw,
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
            let owner = branch.print_owner(leg.trade_id);
            let mut candidates = Vec::new();
            for (k, pending) in branch.pending.iter().enumerate() {
                if !branch.possible_fill_owner(law, k, leg.trade_id, owner)? {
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

/// Points with the mean `mean` and covariance `cov` (k × k) of a context,
/// inside the supports `bounded` ((slot, lower, upper)) of its bounded
/// coordinates, for a bounded coordinate correlated with the others.
///
/// With C = L Lᵀ (null pivots skipped, r columns), column c contributes the
/// pair mean − a·l_c and mean + b·l_c with weights b/((a+b) r) and
/// a/((a+b) r). Its mean along l_c is 0 and its second moment ab/r; with
/// ab = r every column adds exactly l_c l_cᵀ, so the points have mean `mean`
/// and covariance Σ l_c l_cᵀ = C. Symmetric a = b = √r unless a point leaves
/// a support; then a, b are chosen inside the room the supports leave
/// along ±l_c (the separable `bounded_pair` is the one-axis case). None when
/// no such pair fits (ab = r exceeds the room product): the caller keeps the
/// atoms. Closing the law at two moments is the same uncertified
/// approximation as the separable compression.
fn correlated_sigma_points(
    mean: &[f64],
    cov: &[f64],
    k: usize,
    bounded: &[(usize, f64, f64)],
) -> Option<Vec<(Vec<f64>, f64)>> {
    if mean.len() != k || cov.len() != k * k {
        return None;
    }
    if bounded.iter().any(|&(b, lo, hi)| !(lo <= mean[b] && mean[b] <= hi)) {
        return None;
    }
    let scale = |i: usize| cov[i * k + i].abs().max(1e-300);
    let mut l = vec![0.0; k * k];
    let mut columns = Vec::new();
    for c in 0..k {
        let mut d = cov[c * k + c];
        for t in 0..c {
            d -= l[c * k + t] * l[c * k + t];
        }
        if d <= 1e-12 * scale(c) {
            continue;
        }
        let root = d.sqrt();
        l[c * k + c] = root;
        for r in c + 1..k {
            let mut v = cov[r * k + c];
            for t in 0..c {
                v -= l[r * k + t] * l[c * k + t];
            }
            l[r * k + c] = v / root;
        }
        columns.push(c);
    }
    if columns.is_empty() {
        return Some(vec![(mean.to_vec(), 1.0)]);
    }
    let r = columns.len() as f64;
    let symmetric = r.sqrt();
    let mut points = Vec::with_capacity(2 * columns.len());
    for &c in &columns {
        let v: Vec<f64> = (0..k).map(|row| l[row * k + c]).collect();
        // Largest multiples of v and of −v that stay inside every support.
        let (mut room_up, mut room_down) = (f64::INFINITY, f64::INFINITY);
        for &(b, lo, hi) in bounded {
            let x = v[b];
            if x > 0.0 {
                room_up = room_up.min((hi - mean[b]) / x);
                room_down = room_down.min((mean[b] - lo) / x);
            } else if x < 0.0 {
                room_up = room_up.min((mean[b] - lo) / -x);
                room_down = room_down.min((hi - mean[b]) / -x);
            }
        }
        room_up *= 1.0 - 1e-12;
        room_down *= 1.0 - 1e-12;
        let (down, up) = if symmetric <= room_down && symmetric <= room_up {
            (symmetric, symmetric)
        } else {
            if !(room_down > 0.0 && room_up > 0.0) || room_down * room_up < r {
                return None;
            }
            let down = symmetric.clamp(r / room_up, room_down);
            (down, r / down)
        };
        if !(down.is_finite() && up.is_finite() && down > 0.0 && up > 0.0) {
            return None;
        }
        let total = down + up;
        let low: Vec<f64> = mean.iter().zip(&v).map(|(m, x)| m - down * x).collect();
        let high: Vec<f64> = mean.iter().zip(&v).map(|(m, x)| m + up * x).collect();
        points.push((low, up / total / r));
        points.push((high, down / total / r));
    }
    Some(points)
}
