//! Local queue/execution posterior of a release's own orders (design 5.4,
//! 6.1, 6.2): the hidden states of each execution catalog mode
//! ([`parametric::Catalog`]) and their joint kernels, so that a
//! `compile::Program` carries random latency, ACK separated from
//! effectiveness, fills while a cancel is in flight, fills not yet notified
//! and the own queue position, and the no-message survival filter of
//! `belief_qvi` moves the posterior between them.
//!
//! # Latent states of one side
//!
//! The catalog mode is what the kernel knows (the FSM of the side's order
//! and commands). Under it the exchange may be in one of:
//!
//! | catalog side state            | latent states                                           |
//! |-------------------------------|---------------------------------------------------------|
//! | `Place(Attempted)` (sent)     | `Sending{phase}`, `Queued{bin}`, `Filled`               |
//! | `Resting`, `Cancel(Prepared)` | `Queued{bin}`, `Filled`                                 |
//! | `Cancel(Attempted)` (sent)    | `Cancelling{bin, phase}`, `Filled`, `Cancelled`         |
//! | every other state             | `Idle`                                                  |
//!
//! - `Sending{k}`: sent, not yet effective; `k` is the phase of the
//!   placement delay ([`PhaseDelay`]).
//! - `Queued{b}`: effective on the book with ahead-quantity class `b`
//!   ([`QueueLaw`]); `b = 0` is the front. In `Place(Attempted)` this is
//!   "effective, ACK not yet received".
//! - `Cancelling{b, k}`: cancel sent, the order still live and fillable at
//!   class `b`, cancel delay in phase `k`.
//! - `Filled`: completely filled, the fill not yet notified. Its lots are
//!   physically held but not in the mode inventory ([`ModeLift::unbooked_lots`]).
//! - `Cancelled`: the cancel is effective, its acknowledgement not yet
//!   received.
//!
//! # Transitions (rates per second)
//!
//! Hidden (no message; `FlowSpec::hidden_rates`):
//! - `Sending{k} → Sending{k+1}`: `μ_k p_k`; `Sending{k} → Queued{b}`:
//!   `μ_k (1 - p_k) (1 - ρ) π_b` with the placement delay's Coxian phases
//!   `(μ, p)`, the post-only reject probability `ρ` and the queue prior `π`;
//! - `Queued{b} → Queued{b-1}` (and the same for `Cancelling{b, k}`):
//!   `(v + c s_b) / (a_b - a_{b-1})`, the traded lots `v` and cancelled
//!   lots `c` per second at the level, `s_b` the share of cancellations
//!   ahead of the order ([`CancelAllocation`]), `a_b` the ahead lots of the
//!   class;
//! - `Queued{0} → Filled`, `Cancelling{0, k} → Filled`: the front fill
//!   intensity (an [`Affine`] field of the coordinates, e.g. of the quote
//!   edge). A cancel in flight does not stop fills;
//! - `Cancelling{b, k} → Cancelling{b, k+1}`, `→ Cancelled`: the cancel
//!   delay's phases.
//!
//! Observed (a private batch moving the mode; label
//! `execution_label(private_base, destination)`):
//! - `Place(Attempted)`: `Queued{b}` and `Filled` emit the ACK at the
//!   notification rate `ν` and keep their latent state in `Resting`;
//!   `Sending{k}` emits the reject at `μ_k (1 - p_k) ρ` (to `Empty`);
//! - `Resting` / `Cancel(Prepared)` / `Cancel(Attempted)`: `Filled` emits
//!   the fill at `ν` (to `Empty`, `done+cancel-prepared`,
//!   `done+cancel-attempted`). Fill labels are [`EdgeWealthAttachment`]s:
//!   the fill is booked at the edge of the moment of notification, which is
//!   the fill price plus the mark-to-market of the unnotified inventory;
//! - `Cancel(Attempted)`: `Cancelled` emits the cancel ACK at `ν`;
//! - kernel-local steps (send of a prepared post or cancel, a held post's
//!   release or abandonment, a completed order's cancel) at the declared
//!   `administrative_rate`, as the template had them.
//!
//! The joint hidden index of a two-sided mode is `i_first * n_second +
//! i_second` (catalog side order); `hidden_states` is the largest product.
//! Interventions keep the posterior coordinates: `Empty → Place(Prepared)`
//! (both `Idle`) and `Resting → Cancel(Prepared)` have the same layout.
//!
//! # Approximations, stated
//!
//! - Placement and cancel delays are fitted piecewise hazards
//!   ([`super::latency::Hazard`]) reduced to a two-moment Coxian phase type
//!   ([`PhaseDelay::two_moment`]; a squared coefficient of variation below
//!   1/2 is raised to 1/2, the more dispersed side). The notification delay
//!   keeps its mean only (one exponential phase). The difference is a
//!   structural error term, not computed here.
//! - The ahead quantity is a fluid through classes; a single trade cannot
//!   jump several classes and fill in one step.
//! - A fill takes the order's whole remaining quantity (exact for one-lot
//!   orders; partial fills are not in the latent chain).
use super::{
    belief_qvi::{Affine, MarkedObservation, Reset},
    compile::{EdgeFill, EdgePath, EdgeWealthAttachment},
    latency::Hazard,
    parametric::{CatalogMode, CommandKind, OrderPending, SideState, execution_label},
    wealth::Liquidity,
};
use crate::{Result, engine::CommandStatus};
use serde::{Deserialize, Serialize};

/// Coxian phase-type delay: phase `k` ends at rate `rates[k]` and then
/// continues to phase `k + 1` with probability `continuation[k]`, else the
/// delay ends (`continuation` of the last phase is 0).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseDelay {
    pub rates: Vec<f64>,
    pub continuation: Vec<f64>,
}
impl PhaseDelay {
    pub fn validate(&self) -> Result<()> {
        if self.rates.is_empty()
            || self.rates.len() != self.continuation.len()
            || self.rates.iter().any(|r| !r.is_finite() || *r <= 0.0)
            || self
                .continuation
                .iter()
                .any(|p| !p.is_finite() || !(0.0..=1.0).contains(p))
            || self.continuation.last() != Some(&0.0)
        {
            return Err("invalid phase-type delay".into());
        }
        Ok(())
    }
    pub fn exponential(mean: f64) -> Result<Self> {
        let delay = Self {
            rates: vec![1.0 / mean],
            continuation: vec![0.0],
        };
        delay.validate()?;
        Ok(delay)
    }
    /// The Coxian-2 of mean `m` and squared coefficient of variation `c²`
    /// (Marie): `μ1 = 2/m`, `p = 1/(2c²)`, `μ2 = 1/(m c²)`, which needs
    /// `c² ≥ 1/2`; a smaller `c²` is raised to 1/2 (Erlang-2). `c² = 1` is
    /// the exponential. Returns the delay and the `c²` it has.
    pub fn two_moment(mean: f64, scv: f64) -> Result<(Self, f64)> {
        if !mean.is_finite() || mean <= 0.0 || !scv.is_finite() || scv <= 0.0 {
            return Err("invalid delay moments".into());
        }
        if (scv - 1.0).abs() < 1e-12 {
            return Ok((Self::exponential(mean)?, 1.0));
        }
        let c2 = scv.max(0.5);
        let delay = Self {
            rates: vec![2.0 / mean, 1.0 / (mean * c2)],
            continuation: vec![1.0 / (2.0 * c2), 0.0],
        };
        delay.validate()?;
        Ok((delay, c2))
    }
    /// Mean and second moment: from the last phase back,
    /// `M1_k = 1/μ_k + p_k M1_{k+1}`,
    /// `M2_k = 2/μ_k² + 2 p_k M1_{k+1}/μ_k + p_k M2_{k+1}`.
    pub fn moments(&self) -> Result<(f64, f64)> {
        self.validate()?;
        let (mut m1, mut m2) = (0.0, 0.0);
        for (mu, p) in self.rates.iter().zip(&self.continuation).rev() {
            let next1 = m1;
            m1 = 1.0 / mu + p * next1;
            m2 = 2.0 / (mu * mu) + 2.0 * p * next1 / mu + p * m2;
        }
        Ok((m1, m2))
    }
    /// Laplace–Stieltjes transform `E e^{-sT}`; `1 - E e^{-λT}` is the
    /// probability that an independent exponential clock of rate `λ`
    /// rings first.
    pub fn transform(&self, s: f64) -> Result<f64> {
        self.validate()?;
        let mut value = 1.0;
        for (mu, p) in self.rates.iter().zip(&self.continuation).rev() {
            value = mu / (mu + s) * ((1.0 - p) + p * value);
        }
        Ok(value)
    }
}

/// Where a delay law comes from. A prior is not evidence: the release must
/// keep the error terms it touches unknown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum LawSource {
    /// Fitted on own-order latencies (sample count and data hash).
    Fitted { description: String },
    /// No own-order data: a conservative (heavier-tailed) prior; its error
    /// is unknown.
    ConservativePrior { description: String },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelayLaw {
    pub hazard: Hazard,
    /// Covariates of the hazard (congestion state), fixed for the release.
    #[serde(default)]
    pub features: Vec<f64>,
    pub source: LawSource,
}
impl DelayLaw {
    /// Mean and squared coefficient of variation of the hazard.
    pub fn moments(&self) -> Result<(f64, f64)> {
        let (m1, m2) = self.hazard.moments(&self.features)?;
        Ok((m1, m2 / (m1 * m1) - 1.0))
    }
}
/// Send → effective of a post, send → effective of a cancel, and
/// effective → received of an own-order notification (ACK, fill, cancel
/// ACK).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelayLaws {
    pub place_effective: DelayLaw,
    pub cancel_effective: DelayLaw,
    pub notification: DelayLaw,
}

/// Which resting quantity a cancellation at the level removes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CancelAllocation {
    /// From the front: every cancellation is ahead of the order (the
    /// favourable bound).
    Front,
    /// From the back: no cancellation is ahead (the unfavourable bound).
    Back,
    /// Uniformly over the queue: the share ahead of class `b` is
    /// `a_b / (a_b + behind_lots)`.
    Uniform { behind_lots: f64 },
}
/// Own queue position at one side's level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueLaw {
    /// Ahead quantity of each class, in lots, strictly increasing from 0
    /// (the front).
    pub ahead_lots: Vec<f64>,
    /// Probability that the order enters each class when it becomes
    /// effective.
    pub prior: Vec<f64>,
    /// Lots traded at the level per second (consumption from the front).
    pub traded_lots_per_second: f64,
    /// Lots cancelled at the level per second.
    pub cancelled_lots_per_second: f64,
    pub allocation: CancelAllocation,
}
impl QueueLaw {
    /// All mass at the front: the Front bound of the position.
    pub fn front() -> Self {
        Self {
            ahead_lots: vec![0.0],
            prior: vec![1.0],
            traded_lots_per_second: 0.0,
            cancelled_lots_per_second: 0.0,
            allocation: CancelAllocation::Front,
        }
    }
    pub fn validate(&self) -> Result<()> {
        let total: f64 = self.prior.iter().sum();
        if self.ahead_lots.is_empty()
            || self.ahead_lots[0] != 0.0
            || self.ahead_lots.windows(2).any(|w| w[1] <= w[0])
            || self.ahead_lots.iter().any(|a| !a.is_finite())
            || self.prior.len() != self.ahead_lots.len()
            || self.prior.iter().any(|p| !p.is_finite() || *p < 0.0)
            || (total - 1.0).abs() > 1e-9
            || [self.traded_lots_per_second, self.cancelled_lots_per_second]
                .iter()
                .any(|v| !v.is_finite() || *v < 0.0)
            || matches!(self.allocation, CancelAllocation::Uniform { behind_lots } if !behind_lots.is_finite() || behind_lots < 0.0)
        {
            return Err("invalid queue law".into());
        }
        if self.ahead_lots.len() > 1
            && self.traded_lots_per_second == 0.0
            && (self.cancelled_lots_per_second == 0.0 || self.allocation == CancelAllocation::Back)
        {
            return Err("queue law with classes behind the front never advances".into());
        }
        Ok(())
    }
    /// Rate of `class → class - 1`.
    fn advance(&self, class: usize) -> f64 {
        let a = self.ahead_lots[class];
        let share = match self.allocation {
            CancelAllocation::Front => 1.0,
            CancelAllocation::Back => 0.0,
            CancelAllocation::Uniform { behind_lots } => a / (a + behind_lots),
        };
        (self.traded_lots_per_second + self.cancelled_lots_per_second * share)
            / (a - self.ahead_lots[class - 1])
    }
}

/// Latent state of one side (see the module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Latent {
    Idle,
    Sending { phase: usize },
    Queued { class: usize },
    Cancelling { class: usize, phase: usize },
    Filled,
    Cancelled,
}

/// Everything [`lift`] builds the hidden chain from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiftInput {
    pub delays: DelayLaws,
    /// Queue law of each catalog side, `(side, law)`.
    pub queues: Vec<(i8, QueueLaw)>,
    /// Probability that an effective post is rejected (post-only would
    /// cross). Declared; public data do not identify it.
    pub post_reject_probability: f64,
    /// Rate of the kernel-local steps (send of a prepared command, a held
    /// post's release or abandonment). Declared.
    pub administrative_rate: f64,
    /// Base label of private batches.
    pub private_base: String,
    /// Base labels of steps into or out of a post the kernel holds
    /// (`SideState::Held`): every label, as the kernel's own checks
    /// can follow any batch or none.
    pub held_post_bases: Vec<String>,
    /// Flow id of the edge wealth attachments.
    pub flow: String,
    /// Quote-edge axis of each side's fills, `(side, axis)`.
    pub edge_axes: Vec<(i8, usize)>,
    /// Lots of the post a held post releases (the template's order size).
    pub order_lots: i64,
    /// Sides whose latent chain is collapsed to `Idle` (a cheaper release:
    /// the posterior simplex grows with the product of the sides' latent
    /// counts). Such a side moves between its catalog states directly, by
    /// observed steps: ACK of a post at `(1 - ρ) / (m_place + m_notify)`,
    /// reject at `ρ / (m_place + m_notify)`, cancel ACK at
    /// `1 / (m_cancel + m_notify)` (the delays' means in series), and fills
    /// of a resting or cancelling order at the front fill intensity,
    /// notified at once. No fill while the post is in flight, none
    /// unnotified: the error of this collapse is a `belief_compression`
    /// item, not computed here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untracked_sides: Vec<i8>,
}
/// The hidden chain of one catalog mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModeLift {
    /// `hidden_states × hidden_states`; for `FlowSpec::hidden_rates`.
    pub hidden_rates: Vec<Vec<Affine>>,
    /// Zero (no wealth on a hidden step: fills are booked when notified).
    pub hidden_wealth: Vec<Vec<Affine>>,
    /// Observations of the mode's flow that change the mode. A fill label's
    /// kernel is zero: its rate and reward are in `edge_wealth`.
    pub observations: Vec<MarkedObservation>,
    pub edge_wealth: Vec<EdgeWealthAttachment>,
    /// Latent state of each side at each joint hidden index (empty past the
    /// mode's own product: padding, never reached).
    pub latent: Vec<Vec<(i8, Latent)>>,
    /// Signed lots filled but not notified at each joint hidden index: the
    /// physical inventory is the mode's plus this. For the terminal law.
    pub unbooked_lots: Vec<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lifted {
    pub hidden_states: usize,
    pub modes: Vec<ModeLift>,
    pub place_delay: PhaseDelay,
    pub cancel_delay: PhaseDelay,
    pub notification_rate: f64,
    /// What is approximated or unknown, for the release's caveats and its
    /// error terms (a prior source keeps `structural` unknown).
    pub caveats: Vec<String>,
}

/// Posterior prefix (the first `hidden_states - 1` coordinates) with all
/// mass on joint hidden index 0: the prior of a mode whose sides are all
/// `Idle` (every mode the release starts in).
pub fn point_prior(hidden_states: usize) -> Vec<f64> {
    let mut prefix = vec![0.0; hidden_states.saturating_sub(1)];
    if let Some(p) = prefix.first_mut() {
        *p = 1.0;
    }
    prefix
}

/// The program's `hidden_states` for `input` on `modes` (the largest
/// product of the sides' latent counts), before [`lift`] builds anything:
/// the program dimension is `hidden_states - 1` plus the bound features.
pub fn hidden_states(input: &LiftInput, modes: &[CatalogMode]) -> Result<usize> {
    let phases = |law: &DelayLaw| -> Result<usize> {
        let (mean, scv) = law.moments()?;
        Ok(PhaseDelay::two_moment(mean, scv)?.0.rates.len())
    };
    let (kp, kc) = (
        phases(&input.delays.place_effective)?,
        phases(&input.delays.cancel_effective)?,
    );
    let mut largest = 1;
    for mode in modes {
        let mut n = 1usize;
        for (side, state) in &mode.sides {
            let classes = input
                .queues
                .iter()
                .find(|(s, _)| s == side)
                .map(|(_, q)| q.ahead_lots.len())
                .ok_or("queue law missing for a catalog side")?;
            let count = if input.untracked_sides.contains(side) {
                1
            } else {
                side_latents(*state, classes, kp, kc).len()
            };
            n = n.checked_mul(count).ok_or("hidden state count overflow")?;
        }
        largest = largest.max(n);
    }
    Ok(largest)
}

/// Latent states of a side in catalog state `state`.
pub fn side_latents(state: SideState, classes: usize, place: usize, cancel: usize) -> Vec<Latent> {
    use CommandStatus::{Attempted, Prepared};
    match state {
        SideState::Order { pending, .. } => match pending {
            OrderPending::Place(Attempted) => (0..place)
                .map(|phase| Latent::Sending { phase })
                .chain((0..classes).map(|class| Latent::Queued { class }))
                .chain([Latent::Filled])
                .collect(),
            OrderPending::Resting | OrderPending::Cancel(Prepared) => (0..classes)
                .map(|class| Latent::Queued { class })
                .chain([Latent::Filled])
                .collect(),
            OrderPending::Cancel(Attempted) => (0..classes)
                .flat_map(|class| (0..cancel).map(move |phase| Latent::Cancelling { class, phase }))
                .chain([Latent::Filled, Latent::Cancelled])
                .collect(),
            _ => vec![Latent::Idle],
        },
        _ => vec![Latent::Idle],
    }
}

/// One step of a side's latent chain: `next` is the catalog state after an
/// observed step, `None` for a hidden one.
struct Step {
    from: Latent,
    to: Latent,
    next: Option<SideState>,
    rate: Affine,
    filled: i64,
    held: bool,
}

/// Builds the hidden chains of every catalog mode.
///
/// - `modes`: `Catalog::modes` of the release, in its order;
/// - `dimension`: the program's dimension (posterior prefix included);
/// - `front_fill(side)`: fill intensity of an order of `side` at the front
///   of its queue, a field of the coordinates;
/// - `reset(source, destination, side)`: the coordinate reset of an
///   observed step of `side` from mode `source` to `destination` (mode
///   field = `destination`; e.g. the edge of a side whose order is gone
///   returns to its empty-side mean). The posterior prefix is overwritten
///   by the filter.
pub fn lift(
    input: &LiftInput,
    modes: &[CatalogMode],
    dimension: usize,
    front_fill: &dyn Fn(i8) -> Result<Affine>,
    reset: &dyn Fn(usize, usize, i8) -> Result<Reset>,
) -> Result<Lifted> {
    let (place_mean, place_scv) = input.delays.place_effective.moments()?;
    let (cancel_mean, cancel_scv) = input.delays.cancel_effective.moments()?;
    let (notify_mean, _) = input.delays.notification.moments()?;
    let (place_delay, place_c2) = PhaseDelay::two_moment(place_mean, place_scv)?;
    let (cancel_delay, cancel_c2) = PhaseDelay::two_moment(cancel_mean, cancel_scv)?;
    let nu = 1.0 / notify_mean;
    let rho = input.post_reject_probability;
    let admin = input.administrative_rate;
    if !(0.0..1.0).contains(&rho)
        || !admin.is_finite()
        || admin <= 0.0
        || !nu.is_finite()
        || input.private_base.is_empty()
        || input.held_post_bases.is_empty()
    {
        return Err("invalid execution lift input".into());
    }
    let mut caveats = vec![
        format!(
            "placement delay: piecewise hazard of mean {place_mean:.6} s, scv {place_scv:.4}, as a Coxian-{} of scv {place_c2:.4}",
            place_delay.rates.len()
        ),
        format!(
            "cancel delay: piecewise hazard of mean {cancel_mean:.6} s, scv {cancel_scv:.4}, as a Coxian-{} of scv {cancel_c2:.4}",
            cancel_delay.rates.len()
        ),
        format!("notification delay: mean {notify_mean:.6} s only (one exponential phase)"),
        "queue: fluid ahead classes; a fill takes the whole remaining order".into(),
    ];
    for (name, law) in [
        ("placement", &input.delays.place_effective),
        ("cancel", &input.delays.cancel_effective),
        ("notification", &input.delays.notification),
    ] {
        if let LawSource::ConservativePrior { description } = &law.source {
            caveats.push(format!(
                "{name} delay is a prior, not fitted on own orders (error unknown): {description}"
            ));
        }
    }
    let queue = |side: i8| -> Result<&QueueLaw> {
        input
            .queues
            .iter()
            .find(|(s, _)| *s == side)
            .map(|(_, q)| q)
            .ok_or_else(|| "queue law missing for a catalog side".into())
    };
    for (_, q) in &input.queues {
        q.validate()?;
    }
    let classes = |side: i8| queue(side).map(|q| q.ahead_lots.len());
    let constant = |v: f64| Affine {
        intercept: v,
        coefficients: vec![0.0; dimension],
        nonlinear: vec![],
    };
    let (kp, kc) = (place_delay.rates.len(), cancel_delay.rates.len());
    let latents_of = |mode: &CatalogMode| -> Result<Vec<Vec<Latent>>> {
        mode.sides
            .iter()
            .map(|(side, state)| {
                Ok(if input.untracked_sides.contains(side) {
                    vec![Latent::Idle]
                } else {
                    side_latents(*state, classes(*side)?, kp, kc)
                })
            })
            .collect()
    };
    let product = |sets: &[Vec<Latent>]| sets.iter().map(Vec::len).product::<usize>();
    let hidden_states = hidden_states(input, modes)?;
    if hidden_states - 1 > dimension {
        return Err("posterior prefix exceeds the program dimension".into());
    }
    // Joint index of per-side latent indices.
    let joint = |sets: &[Vec<Latent>], indices: &[usize]| {
        indices
            .iter()
            .zip(sets)
            .fold(0, |acc, (i, set)| acc * set.len() + i)
    };
    let find = |inventory: i64, sides: &[(i8, SideState)]| {
        modes
            .iter()
            .position(|m| m.inventory_lots == inventory && m.sides == sides)
    };
    let mut lifted = Vec::with_capacity(modes.len());
    for (m, mode) in modes.iter().enumerate() {
        let sets = latents_of(mode)?;
        let n = product(&sets);
        let mut hidden_rates = vec![vec![constant(0.0); hidden_states]; hidden_states];
        let mut observations: Vec<MarkedObservation> = Vec::new();
        let mut edge_wealth: Vec<EdgeWealthAttachment> = Vec::new();
        // Per-side index tuples of every joint index.
        let tuples: Vec<Vec<usize>> = (0..n)
            .map(|mut j| {
                let mut t = vec![0; sets.len()];
                for k in (0..sets.len()).rev() {
                    t[k] = j % sets[k].len();
                    j /= sets[k].len();
                }
                t
            })
            .collect();
        let mut latent = vec![Vec::new(); hidden_states];
        let mut unbooked_lots = vec![0i64; hidden_states];
        for (j, t) in tuples.iter().enumerate() {
            for (k, (side, state)) in mode.sides.iter().enumerate() {
                let l = sets[k][t[k]];
                latent[j].push((*side, l));
                if let (
                    Latent::Filled,
                    SideState::Order {
                        total_lots,
                        filled_lots,
                        ..
                    },
                ) = (l, state)
                {
                    unbooked_lots[j] += i64::from(*side) * (total_lots - filled_lots);
                }
            }
        }
        for (k, (side, state)) in mode.sides.iter().enumerate() {
            let law = queue(*side)?;
            let steps = if input.untracked_sides.contains(side) {
                collapsed_steps(
                    *state,
                    law,
                    (place_mean + notify_mean, cancel_mean + notify_mean),
                    nu,
                    rho,
                    admin,
                    &front_fill(*side)?,
                    &constant,
                )
            } else {
                side_steps(
                    *state,
                    law,
                    &place_delay,
                    &cancel_delay,
                    nu,
                    rho,
                    admin,
                    &front_fill(*side)?,
                    &constant,
                )
            };
            let edge_axis = input
                .edge_axes
                .iter()
                .find(|(s, _)| s == side)
                .map(|(_, a)| *a)
                .ok_or("edge axis missing for a catalog side")?;
            for step in steps {
                let from = sets[k]
                    .iter()
                    .position(|l| *l == step.from)
                    .ok_or("lift step from a latent outside its state")?;
                // Destination mode, its latent sets and the side's index.
                let (destination, dest_sets) = match step.next {
                    None => (m, sets.clone()),
                    Some(next) => {
                        let sides: Vec<_> = mode
                            .sides
                            .iter()
                            .map(|(s, x)| (*s, if s == side { next } else { *x }))
                            .collect();
                        let inventory = mode.inventory_lots + i64::from(*side) * step.filled;
                        // Outside the catalog inventory (a mode no
                        // template reaches): the step is not supported.
                        let Some(d) = find(inventory, &sides) else {
                            continue;
                        };
                        (d, latents_of(&modes[d])?)
                    }
                };
                let to = dest_sets[k]
                    .iter()
                    .position(|l| *l == step.to)
                    .ok_or("lift step into a latent outside its state")?;
                for t in tuples.iter().filter(|t| t[k] == from) {
                    let source = joint(&sets, t);
                    let mut u = t.clone();
                    u[k] = to;
                    let target = joint(&dest_sets, &u);
                    if step.next.is_none() {
                        if source == target {
                            return Err("hidden self transition".into());
                        }
                        add(&mut hidden_rates[source][target], &step.rate)?;
                        continue;
                    }
                    let bases: Vec<&str> = if step.held {
                        input.held_post_bases.iter().map(String::as_str).collect()
                    } else {
                        vec![input.private_base.as_str()]
                    };
                    for base in bases {
                        let label = execution_label(base, &modes[destination].name);
                        let at = match observations.iter().position(|o| o.label == label) {
                            Some(at) => at,
                            None => {
                                observations.push(MarkedObservation {
                                    label: label.clone(),
                                    kernel: vec![vec![constant(0.0); hidden_states]; hidden_states],
                                    wealth: vec![vec![constant(0.0); hidden_states]; hidden_states],
                                    reset: reset(m, destination, *side)?,
                                });
                                observations.len() - 1
                            }
                        };
                        if observations[at].reset.mode != destination {
                            return Err("observation reset names another mode".into());
                        }
                        if step.filled > 0 {
                            let fill = EdgePath {
                                source,
                                destination: target,
                                weight: step.rate.clone(),
                                fills: vec![EdgeFill {
                                    liquidity: Liquidity::Maker,
                                    side: *side,
                                    lots: step.filled,
                                    edge_axis,
                                }],
                            };
                            match edge_wealth.iter_mut().find(|a| a.label == label) {
                                Some(a) => a.paths.push(fill),
                                None => edge_wealth.push(EdgeWealthAttachment {
                                    mode: m,
                                    flow: input.flow.clone(),
                                    label,
                                    paths: vec![fill],
                                }),
                            }
                        } else {
                            if edge_wealth.iter().any(|a| a.label == label) {
                                return Err("a fill label also carries a non-fill step".into());
                            }
                            add(&mut observations[at].kernel[source][target], &step.rate)?;
                        }
                    }
                }
            }
        }
        lifted.push(ModeLift {
            hidden_wealth: vec![vec![constant(0.0); hidden_states]; hidden_states],
            hidden_rates,
            observations,
            edge_wealth,
            latent,
            unbooked_lots,
        });
    }
    Ok(Lifted {
        hidden_states,
        modes: lifted,
        place_delay,
        cancel_delay,
        notification_rate: nu,
        caveats,
    })
}

/// Adds a rate to a kernel entry (reward-free entries only).
fn add(entry: &mut Affine, rate: &Affine) -> Result<()> {
    if entry.coefficients.len() != rate.coefficients.len() {
        return Err("lift rate dimension mismatch".into());
    }
    entry.intercept += rate.intercept;
    for (a, b) in entry.coefficients.iter_mut().zip(&rate.coefficients) {
        *a += b;
    }
    entry.nonlinear.extend(rate.nonlinear.iter().cloned());
    Ok(())
}

/// Steps of an untracked side (see [`LiftInput::untracked_sides`]): every
/// latent is `Idle`; `confirm` is the mean time from send to the received
/// ACK of a post and of a cancel.
#[allow(clippy::too_many_arguments)]
fn collapsed_steps(
    state: SideState,
    queue: &QueueLaw,
    confirm: (f64, f64),
    nu: f64,
    rho: f64,
    admin: f64,
    front_fill: &Affine,
    constant: &dyn Fn(f64) -> Affine,
) -> Vec<Step> {
    use CommandKind::Cancel;
    use CommandStatus::{Attempted, Prepared};
    let SideState::Order {
        total_lots,
        filled_lots,
        pending,
    } = state
    else {
        // Empty, held and orphan states have only `Idle` latents.
        let place = PhaseDelay::exponential(1.0).expect("unit delay");
        return side_steps(
            state, queue, &place, &place, nu, rho, admin, front_fill, constant,
        );
    };
    let order = |p| SideState::Order {
        total_lots,
        filled_lots,
        pending: p,
    };
    let left = total_lots - filled_lots;
    let step = |next, rate: Affine, filled| Step {
        from: Latent::Idle,
        to: Latent::Idle,
        next: Some(next),
        rate,
        filled,
        held: false,
    };
    let mut out = Vec::new();
    match pending {
        OrderPending::Place(Prepared) => {
            out.push(step(order(OrderPending::Place(Attempted)), constant(admin), 0));
            out.push(Step {
                held: true,
                ..step(SideState::Held { total_lots }, constant(admin), 0)
            });
            out.push(step(SideState::Empty, constant(admin), 0));
        }
        OrderPending::Place(Attempted) => {
            out.push(step(
                order(OrderPending::Resting),
                constant((1.0 - rho) / confirm.0),
                0,
            ));
            if rho > 0.0 {
                out.push(step(SideState::Empty, constant(rho / confirm.0), 0));
            }
        }
        OrderPending::Resting => out.push(step(SideState::Empty, front_fill.clone(), left)),
        OrderPending::Cancel(Prepared) => {
            out.push(step(
                SideState::Orphan(Cancel, Prepared),
                front_fill.clone(),
                left,
            ));
            out.push(step(order(OrderPending::Cancel(Attempted)), constant(admin), 0));
        }
        OrderPending::Cancel(Attempted) => {
            out.push(step(
                SideState::Orphan(Cancel, Attempted),
                front_fill.clone(),
                left,
            ));
            out.push(step(SideState::Empty, constant(1.0 / confirm.1), 0));
        }
        OrderPending::Place(_) | OrderPending::Cancel(_) => {}
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn side_steps(
    state: SideState,
    queue: &QueueLaw,
    place: &PhaseDelay,
    cancel: &PhaseDelay,
    nu: f64,
    rho: f64,
    admin: f64,
    front_fill: &Affine,
    constant: &dyn Fn(f64) -> Affine,
) -> Vec<Step> {
    use CommandKind::Cancel;
    use CommandStatus::{Attempted, Prepared};
    let mut out = Vec::new();
    let mut push = |from, to, next, rate: Affine, filled, held| {
        out.push(Step {
            from,
            to,
            next,
            rate,
            filled,
            held,
        })
    };
    let classes = queue.ahead_lots.len();
    match state {
        SideState::Empty => {}
        SideState::Held { total_lots } => {
            // Released by the kernel, or abandoned when it expires.
            push(
                Latent::Idle,
                Latent::Idle,
                Some(SideState::Order {
                    total_lots,
                    filled_lots: 0,
                    pending: OrderPending::Place(Prepared),
                }),
                constant(admin),
                0,
                true,
            );
            push(
                Latent::Idle,
                Latent::Idle,
                Some(SideState::Empty),
                constant(admin),
                0,
                true,
            );
        }
        SideState::Orphan(Cancel, Prepared) => {
            push(
                Latent::Idle,
                Latent::Idle,
                Some(SideState::Orphan(Cancel, Attempted)),
                constant(admin),
                0,
                false,
            );
            push(
                Latent::Idle,
                Latent::Idle,
                Some(SideState::Empty),
                constant(admin),
                0,
                false,
            );
        }
        SideState::Orphan(_, _) => push(
            Latent::Idle,
            Latent::Idle,
            Some(SideState::Empty),
            constant(nu),
            0,
            false,
        ),
        SideState::Order {
            total_lots,
            filled_lots,
            pending,
        } => {
            let order = |p| SideState::Order {
                total_lots,
                filled_lots,
                pending: p,
            };
            let left = total_lots - filled_lots;
            // Queue advance and front fill of a live order, inside the
            // latent family `make(class)`.
            let live = |make: &dyn Fn(usize) -> Latent, out: &mut Vec<Step>| {
                for class in 1..classes {
                    out.push(Step {
                        from: make(class),
                        to: make(class - 1),
                        next: None,
                        rate: constant(queue.advance(class)),
                        filled: 0,
                        held: false,
                    });
                }
                out.push(Step {
                    from: make(0),
                    to: Latent::Filled,
                    next: None,
                    rate: front_fill.clone(),
                    filled: 0,
                    held: false,
                });
            };
            match pending {
                OrderPending::Place(Prepared) => {
                    push(
                        Latent::Idle,
                        Latent::Sending { phase: 0 },
                        Some(order(OrderPending::Place(Attempted))),
                        constant(admin),
                        0,
                        false,
                    );
                    push(
                        Latent::Idle,
                        Latent::Idle,
                        Some(SideState::Held { total_lots }),
                        constant(admin),
                        0,
                        true,
                    );
                    push(
                        Latent::Idle,
                        Latent::Idle,
                        Some(SideState::Empty),
                        constant(admin),
                        0,
                        false,
                    );
                }
                OrderPending::Place(Attempted) => {
                    for (k, (mu, p)) in place.rates.iter().zip(&place.continuation).enumerate() {
                        let from = Latent::Sending { phase: k };
                        if *p > 0.0 {
                            push(
                                from,
                                Latent::Sending { phase: k + 1 },
                                None,
                                constant(mu * p),
                                0,
                                false,
                            );
                        }
                        let effective = mu * (1.0 - p);
                        for (class, pi) in queue.prior.iter().enumerate() {
                            if *pi > 0.0 {
                                push(
                                    from,
                                    Latent::Queued { class },
                                    None,
                                    constant(effective * (1.0 - rho) * pi),
                                    0,
                                    false,
                                );
                            }
                        }
                        if rho > 0.0 {
                            push(
                                from,
                                Latent::Idle,
                                Some(SideState::Empty),
                                constant(effective * rho),
                                0,
                                false,
                            );
                        }
                    }
                    live(&|class| Latent::Queued { class }, &mut out);
                    for class in 0..classes {
                        let l = Latent::Queued { class };
                        out.push(Step {
                            from: l,
                            to: l,
                            next: Some(order(OrderPending::Resting)),
                            rate: constant(nu),
                            filled: 0,
                            held: false,
                        });
                    }
                    out.push(Step {
                        from: Latent::Filled,
                        to: Latent::Filled,
                        next: Some(order(OrderPending::Resting)),
                        rate: constant(nu),
                        filled: 0,
                        held: false,
                    });
                }
                OrderPending::Resting | OrderPending::Cancel(Prepared) => {
                    live(&|class| Latent::Queued { class }, &mut out);
                    let after = if pending == OrderPending::Resting {
                        SideState::Empty
                    } else {
                        SideState::Orphan(Cancel, Prepared)
                    };
                    out.push(Step {
                        from: Latent::Filled,
                        to: Latent::Idle,
                        next: Some(after),
                        rate: constant(nu),
                        filled: left,
                        held: false,
                    });
                    if pending == OrderPending::Cancel(Prepared) {
                        for class in 0..classes {
                            out.push(Step {
                                from: Latent::Queued { class },
                                to: Latent::Cancelling { class, phase: 0 },
                                next: Some(order(OrderPending::Cancel(Attempted))),
                                rate: constant(admin),
                                filled: 0,
                                held: false,
                            });
                        }
                        out.push(Step {
                            from: Latent::Filled,
                            to: Latent::Filled,
                            next: Some(order(OrderPending::Cancel(Attempted))),
                            rate: constant(admin),
                            filled: 0,
                            held: false,
                        });
                    }
                }
                OrderPending::Cancel(Attempted) => {
                    for (k, (mu, p)) in cancel.rates.iter().zip(&cancel.continuation).enumerate() {
                        live(&|class| Latent::Cancelling { class, phase: k }, &mut out);
                        for class in 0..classes {
                            let from = Latent::Cancelling { class, phase: k };
                            if *p > 0.0 {
                                out.push(Step {
                                    from,
                                    to: Latent::Cancelling {
                                        class,
                                        phase: k + 1,
                                    },
                                    next: None,
                                    rate: constant(mu * p),
                                    filled: 0,
                                    held: false,
                                });
                            }
                            out.push(Step {
                                from,
                                to: Latent::Cancelled,
                                next: None,
                                rate: constant(mu * (1.0 - p)),
                                filled: 0,
                                held: false,
                            });
                        }
                    }
                    out.push(Step {
                        from: Latent::Filled,
                        to: Latent::Idle,
                        next: Some(SideState::Orphan(Cancel, Attempted)),
                        rate: constant(nu),
                        filled: left,
                        held: false,
                    });
                    out.push(Step {
                        from: Latent::Cancelled,
                        to: Latent::Idle,
                        next: Some(SideState::Empty),
                        rate: constant(nu),
                        filled: 0,
                        held: false,
                    });
                }
                OrderPending::Place(_) | OrderPending::Cancel(_) => {}
            }
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::needless_range_loop)]
mod tests {
    use super::*;
    use crate::joint::{
        belief_qvi::{FlowSpec, Mode, Model, Propagation},
        control::Plan,
        identity::Identity,
        parametric::Catalog,
        qvi::{InformationModel, State},
    };

    const FRONT_FILL: f64 = 2.0;

    fn law(knots: Vec<f64>, rates: Vec<f64>) -> DelayLaw {
        DelayLaw {
            hazard: Hazard {
                knots,
                log_rates: rates.iter().map(|r: &f64| r.ln()).collect(),
                coefficients: vec![],
            },
            features: vec![],
            source: LawSource::ConservativePrior {
                description: "test".into(),
            },
        }
    }
    /// Heavy-tailed cancel delay: most cancels in tens of ms, a slow tail.
    fn heavy() -> DelayLaw {
        law(vec![0.0, 0.05], vec![30.0, 2.0])
    }
    fn exponential(mean: f64) -> DelayLaw {
        law(vec![0.0], vec![1.0 / mean])
    }
    fn input(cancel: DelayLaw) -> LiftInput {
        LiftInput {
            delays: DelayLaws {
                place_effective: heavy(),
                cancel_effective: cancel,
                notification: exponential(0.02),
            },
            queues: vec![(
                1,
                QueueLaw {
                    ahead_lots: vec![0.0, 2.0, 5.0],
                    prior: vec![0.2, 0.5, 0.3],
                    traded_lots_per_second: 1.0,
                    cancelled_lots_per_second: 0.5,
                    allocation: CancelAllocation::Back,
                },
            )],
            post_reject_probability: 0.01,
            administrative_rate: 50.0,
            private_base: "private".into(),
            held_post_bases: vec!["private".into(), "market".into(), "".into()],
            flow: "keep".into(),
            edge_axes: vec![(1, 0)],
            order_lots: 1,
            untracked_sides: vec![],
        }
    }
    fn catalog_modes() -> Vec<CatalogMode> {
        Catalog {
            sides: vec![1],
            order_lots: vec![1],
            minimum_inventory_lots: 0,
            maximum_inventory_lots: 1,
            whole_orders: false,
        }
        .modes(1)
        .unwrap()
    }
    /// Dimension: the posterior prefix plus one (edge) axis.
    fn build(input: &LiftInput) -> (Vec<CatalogMode>, Lifted, usize) {
        let modes = catalog_modes();
        let h = hidden_states(input, &modes).unwrap();
        let d = h - 1 + 1;
        let constant = |v: f64| Affine {
            intercept: v,
            coefficients: vec![0.0; d],
            nonlinear: vec![],
        };
        let lifted = lift(
            input,
            &modes,
            d,
            &|_| Ok(constant(FRONT_FILL)),
            &|_, destination, _| {
                Ok(Reset {
                    couplings: vec![],
                    mode: destination,
                    scale: vec![1.0; d],
                    shift: vec![0.0; d],
                })
            },
        )
        .unwrap();
        assert_eq!(lifted.hidden_states, h);
        (modes, lifted, d)
    }
    fn mode_named(modes: &[CatalogMode], name: &str) -> usize {
        modes.iter().position(|m| m.name == name).unwrap()
    }
    fn index(lifted: &Lifted, mode: usize, latent: Latent) -> usize {
        lifted.modes[mode]
            .latent
            .iter()
            .position(|l| l == &vec![(1, latent)])
            .unwrap()
    }
    /// Expected wealth under keep until the chain is absorbed, each fill
    /// worth -1 (an adverse fill): value iteration on the finite joint
    /// (mode, hidden) chain the lift defines, evaluated at x = 0.
    fn values(lifted: &Lifted, d: usize) -> Vec<Vec<f64>> {
        let x = vec![0.0; d];
        let h = lifted.hidden_states;
        let mut v = vec![vec![0.0; h]; lifted.modes.len()];
        for _ in 0..20_000 {
            let mut next = v.clone();
            for (m, mode) in lifted.modes.iter().enumerate() {
                for i in 0..h {
                    let (mut total, mut sum) = (0.0, 0.0);
                    for j in 0..h {
                        if i != j {
                            let r = mode.hidden_rates[i][j].at(&x).unwrap();
                            total += r;
                            sum += r * v[m][j];
                        }
                    }
                    for o in &mode.observations {
                        for j in 0..h {
                            let r = o.kernel[i][j].at(&x).unwrap();
                            total += r;
                            sum += r * v[o.reset.mode][j];
                        }
                    }
                    for a in &mode.edge_wealth {
                        let to = mode
                            .observations
                            .iter()
                            .find(|o| o.label == a.label)
                            .unwrap()
                            .reset
                            .mode;
                        for p in a.paths.iter().filter(|p| p.source == i) {
                            let r = p.weight.at(&x).unwrap();
                            total += r;
                            sum += r * (-1.0 + v[to][p.destination]);
                        }
                    }
                    next[m][i] = if total > 0.0 { sum / total } else { 0.0 };
                }
            }
            v = next;
        }
        v
    }

    /// A cancel in flight does not stop fills: the value of an adverse
    /// resting order right after the cancel is sent is the probability that
    /// the front fill (rate λ) comes before the cancel is effective,
    /// `-(1 - E e^{-λT})`, and strictly above it when fills during the cancel
    /// are switched off (then nothing is lost).
    #[test]
    fn a_fill_while_cancelling_lowers_the_value() {
        let input = input(heavy());
        let (modes, lifted, d) = build(&input);
        let m = mode_named(&modes, "inv0|bid:0/1-cancel-attempted");
        let start = index(&lifted, m, Latent::Cancelling { class: 0, phase: 0 });
        let fillable = values(&lifted, d)[m][start];
        let lst = lifted.cancel_delay.transform(FRONT_FILL).unwrap();
        assert!((fillable + (1.0 - lst)).abs() < 1e-9, "{fillable} {lst}");
        let mut frozen = lifted.clone();
        let filled = index(&lifted, m, Latent::Filled);
        for (i, l) in lifted.modes[m].latent.iter().enumerate() {
            if matches!(l.first(), Some((_, Latent::Cancelling { .. }))) {
                frozen.modes[m].hidden_rates[i][filled].intercept = 0.0;
            }
        }
        let unfillable = values(&frozen, d)[m][start];
        assert!(fillable < unfillable - 0.05, "{fillable} {unfillable}");
        assert!(unfillable.abs() < 1e-12);
    }

    /// Two cancel delays of the same mean, one exponential, one heavy
    /// tailed (scv > 1): the value of cancelling an adverse order differs,
    /// each equal to its own `-(1 - E e^{-λT})`.
    #[test]
    fn same_mean_heavy_tail_and_exponential_delays_value_a_cancel_differently() {
        let (mean, scv) = heavy().moments().unwrap();
        assert!(scv > 1.5, "{scv}");
        let mut value = Vec::new();
        for cancel in [heavy(), exponential(mean)] {
            let (modes, lifted, d) = build(&input(cancel));
            let (m1, _) = lifted.cancel_delay.moments().unwrap();
            assert!((m1 - mean).abs() < 1e-12);
            let m = mode_named(&modes, "inv0|bid:0/1-cancel-attempted");
            let start = index(&lifted, m, Latent::Cancelling { class: 0, phase: 0 });
            let v = values(&lifted, d)[m][start];
            let lst = lifted.cancel_delay.transform(FRONT_FILL).unwrap();
            assert!((v + (1.0 - lst)).abs() < 1e-9);
            value.push(v);
        }
        // Exponential: λ/(λ + 1/m); heavy tail: most cancels are fast.
        assert!((value[1] + FRONT_FILL / (FRONT_FILL + 1.0 / mean)).abs() < 1e-9);
        assert!((value[0] - value[1]).abs() > 0.03, "{value:?}");
    }

    /// The release's belief model on the lifted chains (fill labels carry
    /// their notification rate in the kernel, as `compile` attaches it).
    fn model(lifted: &Lifted, d: usize) -> Model {
        let h = lifted.hidden_states;
        let zero = Affine {
            intercept: 0.0,
            coefficients: vec![0.0; d],
            nonlinear: vec![],
        };
        Model {
            execution_hash: None,
            identity: Identity {
                venue: "synthetic".into(),
                account: "lift".into(),
                instrument: "queue".into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            feature_version: "f".into(),
            observation_version: "o".into(),
            calibration_version: "c".into(),
            hidden_states: h,
            dimension: d,
            modes: lifted
                .modes
                .iter()
                .map(|mode| {
                    let mut observations = mode.observations.clone();
                    for a in &mode.edge_wealth {
                        let o = observations
                            .iter_mut()
                            .find(|o| o.label == a.label)
                            .unwrap();
                        for p in &a.paths {
                            o.kernel[p.source][p.destination] = p.weight.clone();
                        }
                    }
                    Mode {
                        resource_rank: 1,
                        flows: vec![FlowSpec {
                            scheduled: None,
                            id: "keep".into(),
                            plan: Plan::default(),
                            hidden_rates: mode.hidden_rates.clone(),
                            hidden_wealth: mode.hidden_wealth.clone(),
                            drift: vec![zero.clone(); d],
                            variance: vec![zero.clone(); d],
                            wealth_rate: vec![zero.clone(); h],
                            observations,
                        }],
                        interventions: vec![],
                        terminal: vec![zero.clone(); h],
                        resolved_boundary: None,
                    }
                })
                .collect(),
            risk_budgets: vec![],
            truncated_axes: vec![],
        }
    }

    /// Exact no-message filter of a resting order, independent of the
    /// model's integrator: unnormalized masses `w' = w (A - diag λ)`, with
    /// `A` the hidden generator and `λ` the total observation hazard, by
    /// small Euler steps.
    fn reference(lifted: &Lifted, m: usize, prior: &[f64], time: f64, condition: bool) -> Vec<f64> {
        let mode = &lifted.modes[m];
        let n = prior.len();
        let mut w = prior.to_vec();
        let dt = 1e-5;
        let steps = (time / dt).round() as usize;
        let d = mode.hidden_rates[0][0].coefficients.len();
        let x = vec![0.0; d];
        for _ in 0..steps {
            let mut dw = vec![0.0; n];
            for i in 0..n {
                let mut leave = 0.0;
                for j in 0..n {
                    if i != j {
                        let r = mode.hidden_rates[i][j].at(&x).unwrap();
                        dw[j] += w[i] * r;
                        leave += r;
                    }
                }
                if !condition {
                    dw[i] -= w[i] * leave;
                    continue;
                }
                for o in &mode.observations {
                    leave += o.kernel[i].iter().map(|f| f.at(&x).unwrap()).sum::<f64>();
                }
                for a in &mode.edge_wealth {
                    leave += a
                        .paths
                        .iter()
                        .filter(|p| p.source == i)
                        .map(|p| p.weight.at(&x).unwrap())
                        .sum::<f64>();
                }
                dw[i] -= w[i] * leave;
            }
            for i in 0..n {
                w[i] += dt * dw[i];
            }
        }
        w
    }

    /// A long wait without a fill notification moves the posterior of a
    /// resting order back in the queue: against the prediction of the same
    /// chain without the observation (the order advances, fills and the
    /// fill is not yet told), the posterior has less mass at the front or
    /// filled and more on every class behind the front, by the survival
    /// likelihood, not by an arbitrary decay. The posterior is the exact
    /// filter, nonnegative and normalized, and the log likelihood is the
    /// log of the surviving mass.
    #[test]
    fn silence_moves_the_queue_posterior_back_by_the_survival_likelihood() {
        let (modes, lifted, d) = build(&input(heavy()));
        let model = model(&lifted, d);
        model.validate().unwrap();
        let m = mode_named(&modes, "inv0|bid:0/1-resting");
        let h = lifted.hidden_states;
        let classes: Vec<usize> = (0..3)
            .map(|class| index(&lifted, m, Latent::Queued { class }))
            .collect();
        let filled = index(&lifted, m, Latent::Filled);
        let mut prior = vec![0.0; h];
        for (c, p) in classes.iter().zip([0.2, 0.5, 0.3]) {
            prior[*c] = p;
        }
        let mut coordinates = prior[..h - 1].to_vec();
        coordinates.push(0.0);
        let state = State {
            mode: m,
            coordinates,
        };
        let options = Propagation {
            maximum_step: 0.01,
            maximum_steps: 100_000,
            tolerance: 1e-10,
        };
        for time in [0.5, 2.0, 6.0] {
            let (next, log_likelihood) = model
                .survive_with_log_likelihood(&state, "keep", 0.0, time, &options)
                .unwrap();
            let p = model.probabilities(&next).unwrap();
            assert!(p.iter().all(|v| *v >= 0.0), "{p:?}");
            assert!((p.iter().sum::<f64>() - 1.0).abs() < 1e-12);
            assert!(model.viable(0.0, &next, false).unwrap());
            let w = reference(&lifted, m, &prior, time, true);
            let total: f64 = w.iter().sum();
            for i in 0..h {
                assert!((p[i] - w[i] / total).abs() < 1e-4, "{time} {i} {p:?} {w:?}");
            }
            assert!((log_likelihood - total.ln()).abs() < 1e-4);
            let predicted = reference(&lifted, m, &prior, time, false);
            assert!((predicted.iter().sum::<f64>() - 1.0).abs() < 1e-9);
            assert!(
                p[classes[0]] + p[filled] < predicted[classes[0]] + predicted[filled] - 0.01,
                "{time} {p:?} {predicted:?}"
            );
            for back in &classes[1..] {
                assert!(p[*back] > predicted[*back], "{time} {p:?} {predicted:?}");
            }
        }
    }

    /// An ACK of a sent post rules out "not yet effective": the posterior
    /// after it has no mass on the sending phases, is normalized, and keeps
    /// the queue classes and an unnotified fill.
    #[test]
    fn an_ack_separates_effective_from_sent() {
        let (modes, lifted, d) = build(&input(heavy()));
        let model = model(&lifted, d);
        let m = mode_named(&modes, "inv0|bid:0/1-place-attempted");
        let h = lifted.hidden_states;
        let mut coordinates = point_prior(h);
        coordinates.push(0.0);
        let sent = State {
            mode: m,
            coordinates,
        };
        assert_eq!(
            lifted.modes[m].latent[0],
            vec![(1, Latent::Sending { phase: 0 })]
        );
        let options = Propagation {
            maximum_step: 0.01,
            maximum_steps: 100_000,
            tolerance: 1e-10,
        };
        let waited = model.survive(&sent, "keep", 0.0, 0.2, &options).unwrap();
        let resting = mode_named(&modes, "inv0|bid:0/1-resting");
        let label = execution_label("private", &modes[resting].name);
        let acked = model.observe(&waited, "keep", &label).unwrap();
        assert_eq!(acked.mode, resting);
        let p = model.probabilities(&acked).unwrap();
        assert!(p.iter().all(|v| *v >= 0.0));
        assert!((p.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        for (i, l) in lifted.modes[resting].latent.iter().enumerate() {
            if !matches!(l.first(), Some((_, Latent::Queued { .. } | Latent::Filled))) {
                assert_eq!(p[i], 0.0, "{i} {l:?}");
            }
        }
        assert!(p[index(&lifted, resting, Latent::Filled)] > 0.0);
        // Probabilities of every lifted rate are nonnegative.
        let x = vec![0.0; d];
        for mode in &lifted.modes {
            for f in mode.hidden_rates.iter().flatten().chain(
                mode.observations
                    .iter()
                    .flat_map(|o| o.kernel.iter().flatten()),
            ) {
                assert!(f.at(&x).unwrap() >= 0.0);
            }
        }
    }

    #[test]
    fn hazard_moments_and_two_moment_coxian_agree() {
        let (m1, m2) = heavy().hazard.moments(&[]).unwrap();
        let scv = m2 / (m1 * m1) - 1.0;
        let (coxian, c2) = PhaseDelay::two_moment(m1, scv).unwrap();
        let (n1, n2) = coxian.moments().unwrap();
        assert!((n1 - m1).abs() < 1e-12 && (n2 - m2).abs() < 1e-12 && c2 == scv);
        // Exact mean of the two segments.
        let expected = (1.0 - (-1.5f64).exp()) / 30.0 + (-1.5f64).exp() / 2.0;
        assert!((m1 - expected).abs() < 1e-12);
    }
}
