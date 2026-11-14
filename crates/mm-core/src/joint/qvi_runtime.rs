//! Versioned continuous-value artifact and authoritative-state binding.
use super::{
    belief_qvi::Model,
    control::{Delivered, Plan},
    identity::{self, Identity},
    qvi::{self, InformationModel},
};
use crate::{
    Result,
    engine::{CommandStatus, State as EngineState},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Feature {
    SlotPrice {
        side: i8,
        index: usize,
    },
    SlotUnfilledLots {
        side: i8,
        index: usize,
    },
    Reference,
    MarkPrice,
    MarkReceiptAge,
    BestBid,
    BestAsk,
    /// Exact FSM request fields; these do not assert that an order is effective.
    OrderPrice {
        order_id: u64,
    },
    OrderUnfilledLots {
        order_id: u64,
    },
    IntentAge {
        command_id: u64,
    },
    Inventory,
    Cash,
    MarketAge,
    Time,
    ObservedMemory {
        channel: usize,
        basis: usize,
    },
    RemainingRequests,
    RiskBudget {
        index: usize,
    },
    /// Mark-relative edge of one side's quote, in ticks:
    /// `side * (official mark - price)`, where the price is that of the live
    /// order in the side's first slot, or the side's best price in the
    /// canonical book while the side has no live order. Positive: the quote
    /// is on the favourable side of the mark (a bid below it, an ask above
    /// it). The coordinate a template posts from and the price an own fill is
    /// booked at (`compile::EdgeWealthAttachment`).
    QuoteEdge {
        side: i8,
    },
    /// Bin of the top-of-book imbalance (bid − ask) / (bid + ask) of the
    /// canonical book, `observation::content`'s `imbalance` (the `imb`
    /// token): the number of `edges_permille` (thousandths) at or below it,
    /// `0..=edges.len()`. Without a usable book it is the middle bin
    /// `edges.len() / 2` (no evidence for either side's thickness).
    BookImbalanceBin {
        edges_permille: Vec<i64>,
    },
    /// Bin of the reference instrument's mid minus this venue's mid, in
    /// ticks, `observation::content`'s `external_deviation_ticks` (the
    /// `xdev` token), against `edges_milliticks` (thousandths of a tick);
    /// the middle bin when it is unknown (no book, no reference quote, the
    /// stream lost, or the quote older than `maximum_age_ms`).
    ReferenceDeviationBin {
        edges_milliticks: Vec<i64>,
        maximum_age_ms: u64,
    },
}
/// Receding-horizon clock of a time-homogeneous release (audit A8 time
/// axis). The value function is solved on `[start, end]` of model time;
/// every online decision, whatever the kernel's clock, is taken at
/// `decision_time` (the start, the longest time to go), and the decision's
/// review time is translated back onto the kernel clock. This is exact for
/// a model whose generator does not depend on time (every
/// `belief_qvi::Model` is such a model: its operators ignore the time
/// argument), and it is a receding-horizon approximation of the
/// infinite-horizon problem, whose error is the release's `event_tail`
/// term (horizon doubling, `compile::Estimate::Computed`). A release with a
/// clock therefore runs for as long as `expires_ns` allows, not only over
/// the solved horizon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clock {
    pub decision_time: f64,
}
impl Feature {
    /// Whether the mesh ends of this feature's axis are an artificial
    /// truncation (fourth solver round, item 4), by the type of the axis:
    /// - price-like axes (reference, mark, best bid/ask, the price of a
    ///   slot or of an order: also the relative spread they define) and
    ///   Hawkes memory: the coordinate can leave any finite range by itself;
    ///   a move beyond an end is an exit valued with the close-out, and its
    ///   probability before the horizon enters the truncation error
    ///   (`qvi::exit_bound`);
    /// - inventory, unfilled lots, remaining requests and path-risk
    ///   resources: hard limits (a move beyond is an action the model
    ///   forbids there, so the end is the feasible set's boundary);
    /// - the others (ages, time, cash): kept as hard ends, the direction that
    ///   adds no risk (a move beyond drops the action instead of valuing an
    ///   exit), until their class is settled.
    ///
    /// The posterior simplex is a natural closed domain and is not a
    /// feature.
    pub fn truncated(&self) -> bool {
        matches!(
            self,
            Feature::SlotPrice { .. }
                | Feature::Reference
                | Feature::MarkPrice
                | Feature::BestBid
                | Feature::BestAsk
                | Feature::OrderPrice { .. }
                | Feature::ObservedMemory { .. }
        )
    }
}
/// The information-state axes of `binding` whose ends are an artificial
/// truncation ([`Feature::truncated`]), after the `hidden_states − 1`
/// posterior coordinates.
pub fn truncated_axes(binding: &Binding, hidden_states: usize) -> Vec<usize> {
    let offset = hidden_states.saturating_sub(1);
    binding
        .features
        .iter()
        .enumerate()
        .filter(|(_, f)| f.truncated())
        .map(|(i, _)| offset + i)
        .collect()
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Binding {
    /// First n-1 dimensions are the joint posterior probabilities. Every other
    /// coordinate has an explicit, causal source rather than arbitrary input.
    pub features: Vec<Feature>,
    /// Hash of each discrete authoritative ledger/order/FSM/resource signature.
    pub mode_signatures: Vec<String>,
    /// Per-feature observation contract, parallel to `features`. Empty means
    /// every observed feature is `Predicted { tolerance: 0 }` (exact).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observation: Vec<FeatureObservation>,
}
/// How a bound coordinate relates to the value received for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FeatureObservation {
    /// The model propagates the coordinate. The received value must agree
    /// within `tolerance` and then replaces it.
    Predicted { tolerance: f64 },
    /// Exogenous known condition (index, book, clock): the received value is
    /// the coordinate. Between receipts the model holds its own propagation,
    /// which is never compared against the receipt.
    Conditioned,
}
/// Received value of every feature in `features` (None for unobserved
/// resources): what the live kernel conditions on, and what the training
/// exporter records with each batch.
pub fn observed_values(
    features: &[Feature],
    state: &EngineState,
    delivered: &Delivered,
) -> Result<Vec<Option<f64>>> {
    let mut values = Vec::with_capacity(features.len());
    for feature in features {
        let observed = match feature {
            Feature::SlotPrice { side, index } => Some(
                super::parametric::Slot {
                    side: *side,
                    index: *index,
                }
                .order(state)
                .map_or(0., |(_, o)| {
                    o.price as f64 / state.config.contract.units().tick as f64
                }),
            ),
            Feature::SlotUnfilledLots { side, index } => Some(
                super::parametric::Slot {
                    side: *side,
                    index: *index,
                }
                .order(state)
                .map_or(0., |(_, o)| {
                    (o.order.total - o.order.filled) as f64
                        / state.config.contract.units().lot as f64
                }),
            ),
            Feature::Reference => Some(delivered.reference),
            Feature::MarkPrice => Some(
                state
                    .official_mark
                    .as_ref()
                    .ok_or("official mark evidence missing")?
                    .price_atoms as f64
                    / state.config.contract.units().tick as f64,
            ),
            Feature::MarkReceiptAge => Some(
                delivered.time
                    - state
                        .official_mark
                        .as_ref()
                        .ok_or("official mark evidence missing")?
                        .receive_ns as f64
                        / 1e9,
            ),
            Feature::BestBid | Feature::BestAsk => Some(
                best_price(state, matches!(feature, Feature::BestBid))? as f64
                    / state.config.contract.units().tick as f64,
            ),
            Feature::OrderPrice { order_id } => Some(state.orders.get(order_id).map_or(0.0, |o| {
                o.price as f64 / state.config.contract.units().tick as f64
            })),
            Feature::OrderUnfilledLots { order_id } => {
                Some(state.orders.get(order_id).map_or(0.0, |o| {
                    if o.order.terminal {
                        0.0
                    } else {
                        (o.order.total - o.order.filled) as f64
                            / state.config.contract.units().lot as f64
                    }
                }))
            }
            Feature::IntentAge { command_id } => {
                Some(if let Some(intent) = state.commands.get(command_id) {
                    let age = delivered.time - intent.created_ns as f64 / 1e9;
                    if !age.is_finite() || age < 0.0 {
                        return Err("intent age predates durable creation".into());
                    }
                    age
                } else {
                    0.0
                })
            }
            Feature::QuoteEdge { side } => {
                if ![-1, 1].contains(side) {
                    return Err("invalid quote edge side".into());
                }
                let tick = state.config.contract.units().tick as f64;
                let mark = state
                    .official_mark
                    .as_ref()
                    .ok_or("official mark evidence missing")?
                    .price_atoms as f64
                    / tick;
                let live = super::parametric::Slot {
                    side: *side,
                    index: 0,
                }
                .order(state)
                .ok()
                .map(|(_, o)| o.price);
                let price = match live {
                    Some(price) => price,
                    None => best_price(state, *side == 1)?,
                };
                Some(f64::from(*side) * (mark - price as f64 / tick))
            }
            Feature::BookImbalanceBin { edges_permille } => {
                let content = crate::observation::content(state, &[])?;
                Some(match content.imbalance {
                    Some(x) => edges_permille
                        .iter()
                        .take_while(|e| (**e as f64) / 1000.0 <= x)
                        .count(),
                    None => edges_permille.len() / 2,
                } as f64)
            }
            Feature::ReferenceDeviationBin {
                edges_milliticks,
                maximum_age_ms,
            } => {
                let content = crate::observation::content(state, &[])?;
                let bound = maximum_age_ms.saturating_mul(1_000_000);
                Some(
                    match (content.external_deviation_ticks, content.external_age_ns) {
                        (Some(x), Some(age)) if age <= bound => edges_milliticks
                            .iter()
                            .take_while(|e| (**e as f64) / 1000.0 <= x)
                            .count(),
                        _ => edges_milliticks.len() / 2,
                    } as f64,
                )
            }
            Feature::Inventory => Some(delivered.inventory as f64),
            Feature::Cash => Some(delivered.cash),
            Feature::MarketAge => Some(delivered.time - delivered.market_source_time),
            Feature::Time => Some(delivered.time),
            _ => None,
        };
        values.push(observed);
    }
    Ok(values)
}
/// Best bid (`bid`) or ask of the canonical book in price atoms, only while
/// the book is usable and the price inside its coverage.
fn best_price(state: &EngineState, bid: bool) -> Result<i64> {
    if let Some(h) = &state.system_health {
        if !h.book.is_usable(state.clock_ns) {
            return Err("canonical book invalid for observed feature".into());
        }
    } else if state.book.invalid.is_some() {
        return Err("canonical book invalid for observed feature".into());
    }
    let value = if bid {
        state.book.bids.last_key_value()
    } else {
        state.book.asks.first_key_value()
    };
    let (price, _) = value.ok_or("canonical best price missing")?;
    let coverage = state
        .book
        .coverage
        .as_ref()
        .ok_or("canonical coverage missing")?;
    if *price < coverage.bid_floor || *price > coverage.ask_ceiling {
        return Err("best price outside canonical coverage".into());
    }
    Ok(*price)
}
/// The observation contract on its own (audit B3): online
/// [`Artifact::condition`] and offline scoring and fitting
/// ([`super::observed_training::score`]) both condition a propagated
/// posterior through this function, so training and inference read the same
/// information. `observed[i]` is the received value of bound feature `i`
/// (None: not observed); conditioned coordinates take it, predicted ones
/// must agree within their tolerance.
pub fn condition_values(
    model: &Model,
    rules: &[FeatureObservation],
    information: &qvi::State,
    observed: &[Option<f64>],
) -> Result<qvi::State> {
    if rules.len() != observed.len() {
        return Err("feature observation rule dimension mismatch".into());
    }
    let mut next = information.clone();
    let offset = model.hidden_states - 1;
    for (i, (observed, rule)) in observed.iter().zip(rules).enumerate() {
        let Some(observed) = observed else { continue };
        let coordinate = next
            .coordinates
            .get_mut(offset + i)
            .ok_or("continuous information state dimension mismatch")?;
        // A NaN distance is never within tolerance.
        let agrees = |tolerance: f64| (*coordinate - observed).abs() <= tolerance;
        if let FeatureObservation::Predicted { tolerance } = rule
            && !agrees(*tolerance)
        {
            return Err(
                "received feature outside joint reset/continuous observation support".into(),
            );
        }
        *coordinate = *observed;
    }
    Ok(next)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<super::parametric::Execution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_hash: Option<String>,
    pub model: Model,
    pub value: qvi::ValueFunction,
    /// The no-new-risk value Ŵ: the same problem solved with only the
    /// actions that add no risk (`Artifact::adds_risk_offline`), with its
    /// own error budget. The decision gate admits a risk-increasing action
    /// only when its value beats Ŵ by more than both budgets. `None` when
    /// no action of the model can add risk (Ŵ would equal the value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restricted_value: Option<qvi::ValueFunction>,
    /// The gated value Û (`qvi::Gated`): the problem with every no-new-risk
    /// action and, at each (t, s), only the risk-increasing actions the
    /// gate admits there, solved with the gate bound `admission_bound`
    /// (B_V + B_W of the released budgets). The online decision ranks every
    /// candidate with Û, so it never counts on an action the gate refuses
    /// later. Its own error budget B_U is estimated like the other two
    /// (`compile::estimate_release_errors`). `None`, a bound other than the
    /// release's, or an unknown B_U admits no new risk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gated_value: Option<GatedValue>,
    pub binding: Binding,
    /// Released baseline action every candidate is paired against: a flow
    /// present in every mode, with no commands (it leaves orders as they
    /// are). Risk-increasing candidates must beat it by more than the error
    /// bound.
    pub baseline_action: String,
    /// sha256 of the adverse selection estimate the model books its own
    /// fills with (`compile::AdverseSelection`); the kernel installs the
    /// model only while its fee gate table names the same estimate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adverse_selection_sha256: Option<String>,
    pub expires_ns: u64,
    pub maximum_review_seconds: f64,
    /// Receding-horizon clock (see [`Clock`]); None: the value function's
    /// time axis is the kernel clock in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<Clock>,
    /// D, the session's budget for the greedy residuals of its reviews, in
    /// money (ruling B): the engine adds every applied decision's residual
    /// ρ_k = T(t_k, x_k) − Q̂_T(t_k, x_k, a_k) (`qvi::Decision::residual`,
    /// positive part) and once Σ ρ_k exceeds D the session takes no new risk
    /// and leaves by the safe exit (`qvi::ValueFunction::decide_exit`), so
    /// J ≥ W − (B_W + B_U) − D − exit shortfall. Set by the release build as
    /// the largest residual it measured times the declared review count;
    /// `None` (unknown) admits no new risk. Part of the release identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residual_budget: Option<f64>,
    /// Mesh nodes whose decision is not identified (see
    /// `compile::Identification`), increasing. A decision whose
    /// interpolation stencil touches one adds no new risk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unidentified: Vec<usize>,
    /// The artifact's identity hash and its model's version, computed once
    /// (an installed artifact is never mutated): every decision used to
    /// serialize and hash the whole artifact and model again, which for a
    /// multi-megabyte value function costs more than a review interval.
    /// Ephemeral; never part of release identity or WAL semantics.
    #[serde(skip)]
    pub identity_cache: std::sync::OnceLock<(String, String)>,
    /// `identity::fingerprint(&self.model)`, computed once: a model of
    /// megabytes was serialized and hashed again on every prior and rewarm
    /// attempt. Ephemeral; never part of release identity or WAL semantics.
    #[serde(skip)]
    pub model_hash_cache: std::sync::OnceLock<String>,
    /// The model the kernel propagates the information state with between
    /// evidence ([`Artifact::propagation_model`]); derived, ephemeral.
    #[serde(skip)]
    pub propagation_cache: std::sync::OnceLock<Model>,
}
/// Û with the gate bound it was solved for (see `Artifact::gated_value`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatedValue {
    pub admission_bound: f64,
    pub value: qvi::ValueFunction,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub identity: Identity,
    pub artifact_hash: String,
    pub engine_sequence: u64,
    pub information_sequence: u64,
    pub account_version: u64,
    pub now_ns: u64,
    pub expires_ns: u64,
    pub decision: qvi::Decision,
    pub plan: Plan,
}
pub fn mode_signature(state: &EngineState) -> Result<String> {
    let orders: Vec<_> = state
        .orders
        .iter()
        .map(|(id, o)| {
            (
                *id,
                o.generation,
                o.price,
                o.order.total,
                o.order.filled,
                o.order.terminal,
                o.order.pending,
                o.reduce_only,
            )
        })
        .collect();
    let commands: Vec<_> = state
        .commands
        .iter()
        .filter(|(_, c)| {
            !matches!(
                c.status,
                CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
            )
        })
        .map(|(id, c)| (*id, c.status))
        .collect();
    identity::fingerprint(&(state.ledger.position, orders, commands))
}
/// A model whose version is known: every operator is the model's, the
/// version is the one computed once at the first decision.
pub struct Versioned<'a> {
    pub model: &'a Model,
    pub version: &'a str,
}
impl qvi::InformationModel for Versioned<'_> {
    fn version(&self) -> Result<String> {
        Ok(self.version.to_owned())
    }
    fn viable(&self, time: f64, state: &qvi::State, terminal: bool) -> Result<bool> {
        self.model.viable(time, state, terminal)
    }
    fn terminal(&self, time: f64, state: &qvi::State) -> Result<f64> {
        self.model.terminal(time, state)
    }
    fn boundary(&self, time: f64, state: &qvi::State) -> Result<Option<f64>> {
        self.model.boundary(time, state)
    }
    fn flows(&self, time: f64, state: &qvi::State) -> Result<Vec<qvi::Flow>> {
        self.model.flows(time, state)
    }
    fn batches(&self, time: f64, state: &qvi::State) -> Result<Vec<qvi::BatchAction>> {
        self.model.batches(time, state)
    }
    fn interventions(&self, time: f64, state: &qvi::State) -> Result<Vec<qvi::Intervention>> {
        self.model.interventions(time, state)
    }
    fn intervention_rank(&self, state: &qvi::State) -> Result<u64> {
        self.model.intervention_rank(state)
    }
    fn required_times(&self) -> Result<Vec<f64>> {
        self.model.required_times()
    }
    fn truncated_axes(&self) -> Result<Vec<bool>> {
        self.model.truncated_axes()
    }
    fn exit_value(&self, time: f64, state: &qvi::State) -> Result<Option<f64>> {
        self.model.exit_value(time, state)
    }
}
impl Artifact {
    /// The artifact's identity hash (without the ephemeral caches) and its
    /// model's version, computed once.
    /// The fingerprint of the model (`identity::fingerprint`), cached.
    pub fn model_hash(&self) -> Result<String> {
        if let Some(cached) = self.model_hash_cache.get() {
            return Ok(cached.clone());
        }
        let computed = identity::fingerprint(&self.model)?;
        Ok(self.model_hash_cache.get_or_init(|| computed).clone())
    }
    pub fn identity(&self) -> Result<(String, String)> {
        if let Some(cached) = self.identity_cache.get() {
            return Ok(cached.clone());
        }
        let identity = Self {
            identity_cache: std::sync::OnceLock::new(),
            model_hash_cache: std::sync::OnceLock::new(),
            propagation_cache: std::sync::OnceLock::new(),
            ..self.clone()
        };
        let computed = (
            identity::fingerprint(&identity)?,
            qvi::InformationModel::version(&self.model)?,
        );
        Ok(self.identity_cache.get_or_init(|| computed).clone())
    }
    /// The model the kernel propagates the information state with between
    /// two evidence batches: the released model with the diffusion of every
    /// `Conditioned` feature's axis set to zero. Between receipts a
    /// conditioned coordinate follows the model's own (drift) propagation,
    /// which is never compared with the receipt and is replaced by it, so
    /// its variance shapes the value function but not the filter, and the
    /// propagation refuses a diffusion without an observed path. Variance
    /// on any other axis is kept (and refused there, as before). The
    /// likelihood does not read the variance.
    pub fn propagation_model(&self) -> &Model {
        self.propagation_cache.get_or_init(|| {
            let mut model = self.model.clone();
            let offset = model.hidden_states - 1;
            let rules = self.observation_rules();
            for mode in &mut model.modes {
                for flow in &mut mode.flows {
                    for (i, rule) in rules.iter().enumerate() {
                        if *rule == FeatureObservation::Conditioned
                            && let Some(v) = flow.variance.get_mut(offset + i)
                        {
                            *v = super::belief_qvi::Affine {
                                intercept: 0.0,
                                coefficients: vec![0.0; v.coefficients.len()],
                                nonlinear: vec![],
                            };
                        }
                    }
                }
            }
            model
        })
    }
    pub fn information_state(
        &self,
        state: &EngineState,
        delivered: &Delivered,
    ) -> Result<qvi::State> {
        if !self
            .model
            .identity
            .same_market_rules(&state.config.contract.identity)
        {
            return Err("continuous policy belongs to another account/product".into());
        }
        if let Some(continuous) = &state.continuous_state {
            if state.continuous_time != Some(delivered.time) {
                return Err("continuous posterior has not consumed current evidence".into());
            }
            self.check_received(state, continuous, delivered)?;
            return Ok(continuous.clone());
        }
        Err("observed local belief must be initialized from causal evidence".into())
    }
    /// Discrete authoritative execution signature the binding's modes refer to.
    pub fn execution_signature(&self, state: &EngineState) -> Result<String> {
        if let Some(execution) = &self.execution {
            execution.signature(state, &self.binding.features)
        } else {
            mode_signature(state)
        }
    }
    /// Flow the next received evidence is conditioned on: that of the last
    /// wait decision; after an intervention the released baseline (the
    /// submitted commands are the whole action, nothing more is done until
    /// the next decision); with no decision since the prior, the release's
    /// `initial_flow`.
    pub fn evidence_flow(&self, state: &EngineState, initial_flow: &str) -> String {
        match state.last_continuous.as_ref().map(|p| &p.decision.choice) {
            Some(qvi::Choice::Wait(id)) => id.clone(),
            Some(qvi::Choice::Intervene(_)) => self.baseline_action.clone(),
            _ => initial_flow.to_owned(),
        }
    }
    /// Label of a received batch with released base label `base` (None:
    /// deterministic side evidence or a clock tick). Without an execution
    /// catalog, or while the authoritative execution state is still the
    /// posterior's mode, it is `base`. When the batch moved the execution
    /// state, it is `base=>destination` (an empty base for a change without
    /// a received batch, such as an unsent command expiring), so that the
    /// model's law, not the session, says which execution changes it
    /// supports.
    pub fn observation_label(
        &self,
        state: &EngineState,
        base: Option<&str>,
    ) -> Result<Option<String>> {
        let (Some(execution), Some(posterior)) = (&self.execution, &state.continuous_state) else {
            return Ok(base.map(str::to_owned));
        };
        let Some((mode, name)) = execution.catalog_mode(state, &self.binding.features)? else {
            return Ok(base.map(str::to_owned));
        };
        if mode == posterior.mode {
            return Ok(base.map(str::to_owned));
        }
        Ok(Some(super::parametric::execution_label(
            base.unwrap_or(""),
            &name,
        )))
    }
    /// The observation rule of every bound feature, the legacy default
    /// (exact prediction) filled in where the binding states none.
    pub fn observation_rules(&self) -> Vec<FeatureObservation> {
        (0..self.binding.features.len())
            .map(|i| {
                self.binding
                    .observation
                    .get(i)
                    .cloned()
                    .unwrap_or(FeatureObservation::Predicted { tolerance: 0.0 })
            })
            .collect()
    }
    /// Received value of every bound feature; None for unobserved resources.
    /// The offline exporter records exactly these values with each batch.
    pub fn observed_features(
        &self,
        state: &EngineState,
        delivered: &Delivered,
    ) -> Result<Vec<Option<f64>>> {
        self.observed(state, delivered)
    }
    fn observed(&self, state: &EngineState, delivered: &Delivered) -> Result<Vec<Option<f64>>> {
        observed_values(&self.binding.features, state, delivered)
    }
    /// Applies the released observation contract to a propagated posterior.
    /// Conditioned coordinates take the received value; predicted ones must
    /// agree within their tolerance. Support is checked by the caller.
    pub fn condition(
        &self,
        state: &EngineState,
        information: &qvi::State,
        delivered: &Delivered,
    ) -> Result<qvi::State> {
        condition_values(
            &self.model,
            &self.observation_rules(),
            information,
            &self.observed(state, delivered)?,
        )
    }
    /// Deterministic causal prior after start, outage or restart: hidden law and
    /// unobserved coordinates from the release, spent path-risk resources from
    /// the durable ledger, the released mode matching the authoritative
    /// execution state (fewest resources first), then the observation contract.
    pub fn rewarm(
        &self,
        state: &EngineState,
        prior: &qvi::State,
        delivered: &Delivered,
    ) -> Result<qvi::State> {
        let signature = self.execution_signature(state)?;
        let mode = self
            .binding
            .mode_signatures
            .iter()
            .enumerate()
            .filter(|(_, s)| **s == signature)
            .map(|(i, _)| i)
            .min_by_key(|i| (self.model.modes.get(*i).map(|m| m.resource_rank), *i))
            .ok_or("authoritative execution state outside released modes")?;
        let mut next = qvi::State {
            mode,
            coordinates: prior.coordinates.clone(),
        };
        if self.model.risk_budgets.len() != state.continuous_resources.len() {
            return Err("path-risk resource dimension mismatch".into());
        }
        for (budget, resource) in self
            .model
            .risk_budgets
            .iter()
            .zip(&state.continuous_resources)
        {
            *next
                .coordinates
                .get_mut(budget.axis)
                .ok_or("path-risk axis outside information state")? = *resource;
        }
        self.condition(state, &next, delivered)
    }
    pub fn check_received(
        &self,
        state: &EngineState,
        information: &qvi::State,
        delivered: &Delivered,
    ) -> Result<()> {
        self.model.probabilities(information)?;
        if self.binding.mode_signatures.get(information.mode)
            != Some(&self.execution_signature(state)?)
        {
            return Err("continuous mode differs from authoritative execution state".into());
        }
        let offset = self.model.hidden_states - 1;
        for (i, observed) in self.observed(state, delivered)?.into_iter().enumerate() {
            if let Some(observed) = observed
                && information.coordinates[offset + i] != observed
            {
                return Err(
                    "received feature outside joint reset/continuous observation support".into(),
                );
            }
        }
        Ok(())
    }
    pub fn propose(
        &self,
        state: &EngineState,
        delivered: &Delivered,
        now_ns: u64,
    ) -> Result<Proposal> {
        if now_ns >= self.expires_ns || (now_ns as f64 / 1e9 - delivered.time).abs() > 1e-9 {
            return Err("expired continuous policy or clock mismatch".into());
        }
        let information = self.information_state(state, delivered)?;
        // D2 修复：制品语义身份不得随缓存命中/未命中计数而变化。对缓存置空
        // 后的不可变快照做指纹，使 lookup/insert 无副作用，冷/热缓存与
        // 禁用缓存产生完全一致的制品身份和安全结论。
        let (artifact_hash, version) = self.identity()?;
        let model = Versioned {
            model: &self.model,
            version: &version,
        };
        // Every proposal goes through the decision gate. The value cache is
        // not consulted: its entries cannot carry the paired advantage the
        // gate needs, and its exact-time key never hit (audit A6).
        let increases_risk = |id: &str| -> Result<bool> {
            Ok(Self::adds_risk(&self.plan_for(
                information.mode,
                id,
                &information,
                state,
            )?))
        };
        let value_time = self
            .clock
            .as_ref()
            .map_or(delivered.time, |c| c.decision_time);
        // The session residual ledger (ruling B): beyond D, no new risk and
        // the safe exit; with D unknown, no new risk.
        let gate = self.decision_gate(&increases_risk, &information)?;
        let mut decision = match self.residual_budget {
            Some(budget) if state.continuous_residual > budget => self.value.decide_exit(
                &model,
                value_time,
                &information,
                self.maximum_review_seconds,
                &gate,
            )?,
            Some(_) => self.value.decide(
                &model,
                value_time,
                &information,
                self.maximum_review_seconds,
                &gate,
            )?,
            None => self.value.decide(
                &model,
                value_time,
                &information,
                self.maximum_review_seconds,
                &qvi::Gate {
                    value_bound: None,
                    restricted: None,
                    gated: None,
                    ..gate
                },
            )?,
        };
        if self.clock.is_some() {
            // Back onto the kernel clock: the review is the same span after
            // the decision.
            decision.next_review = delivered.time + (decision.next_review - value_time);
            decision.time = delivered.time;
            if decision.next_review <= delivered.time {
                return Err("receding-horizon review does not advance the kernel clock".into());
            }
        }
        // D1 修复：缓存命中/未命中必须走同一最终风控门，命中不得提前绕过
        // increases_risk、mark/health 同步与 contract_hash 检查。
        let plan = match &decision.choice {
            qvi::Choice::Wait(id) | qvi::Choice::Intervene(id) => {
                self.plan_for(information.mode, id, &information, state)?
            }
            qvi::Choice::Boundary | qvi::Choice::Terminal => {
                return Err("resolved boundary requires session exit lifecycle".into());
            }
        };
        // Admission is identical whatever the decision path.
        let increases_risk = Self::adds_risk(&plan);
        if increases_risk
            && (self.model.risk_budgets.is_empty()
                || self.has_unknown_value_error()
                || self.contract_hash.as_ref()
                    != Some(&identity::fingerprint(&state.config.contract)?))
        {
            return Err(
                "new risk requires identified value errors and delegated path-risk state".into(),
            );
        }
        if increases_risk
            && state
                .official_mark
                .as_ref()
                .zip(state.health.as_ref())
                .is_none_or(|(m, h)| m.price_atoms != h.mark_price)
        {
            return Err("model mark and account risk valuation are not synchronized".into());
        }
        let health = state
            .health
            .as_ref()
            .ok_or("account reconciliation missing")?;
        Ok(Proposal {
            identity: self.model.identity.clone(),
            artifact_hash,
            engine_sequence: state.sequence,
            information_sequence: state.sequence,
            account_version: health.facts_version,
            now_ns,
            expires_ns: self.expires_ns,
            decision,
            plan,
        })
    }
    /// The plan the named action would send now.
    fn plan_for(
        &self,
        mode: usize,
        id: &str,
        information: &qvi::State,
        state: &EngineState,
    ) -> Result<Plan> {
        match &self.execution {
            Some(execution) => match execution.instantiate(
                mode,
                id,
                information,
                state,
                &self.binding.features,
                self.model.hidden_states - 1,
            )? {
                Some(plan) => Ok(plan),
                None => self.model.plan(mode, id),
            },
            None => self.model.plan(mode, id),
        }
    }
    /// The largest greedy residual ρ = T − Q̂_T(chosen) the release's gate
    /// leaves at its decision times (the clock's decision time, or up to
    /// eight slice times), over every mesh node and every rectangular cell
    /// centre (where interpolation over-states T most), with the offline
    /// risk rule. `None` where no sample has a known gate bound. What the
    /// release build multiplies by the review count into D.
    pub fn largest_residual(&self) -> Result<Option<f64>> {
        // The model's own version (not `identity`, which would cache the
        // artifact identity before the build sets D).
        let version = qvi::InformationModel::version(&self.model)?;
        let model = Versioned {
            model: &self.model,
            version: &version,
        };
        let domain = &self.value.domain;
        let times: Vec<f64> = match &self.clock {
            Some(clock) => vec![clock.decision_time],
            None => {
                let times: Vec<f64> = self.value.slices[1..].iter().map(|s| s.time).collect();
                let samples = 8.min(times.len());
                (0..samples)
                    .map(|j| {
                        if samples == 1 {
                            times[times.len() - 1]
                        } else {
                            times[j * (times.len() - 1) / (samples - 1)]
                        }
                    })
                    .collect()
            }
        };
        let mut points = domain.nodes()?;
        if domain.simplex_prefix == 0 {
            // Cell centres: every node not on an axis' upper end, moved half
            // a cell up along every axis.
            for node in domain.nodes()? {
                let mut centre = node.clone();
                let mut inside = true;
                for (d, axis) in domain.axes.iter().enumerate() {
                    let x = node.coordinates[d];
                    match axis.iter().position(|v| *v == x) {
                        Some(k) if k + 1 < axis.len() => {
                            centre.coordinates[d] = x + (axis[k + 1] - x) / 2.0
                        }
                        _ => inside = false,
                    }
                }
                if inside {
                    points.push(centre);
                }
            }
        }
        let pairs = times.len() * points.len();
        let parts = qvi::split_range(pairs, 128, &|range| {
            let mut largest: Option<f64> = None;
            for k in range {
                let (time, state) = (times[k / points.len()], &points[k % points.len()]);
                let risk = |id: &str| self.adds_risk_offline(state.mode, id);
                let gate = self.decision_gate(&risk, state)?;
                let decision =
                    match self
                        .value
                        .decide(&model, time, state, self.maximum_review_seconds, &gate)
                    {
                        Ok(decision) => decision,
                        Err(error)
                            if error.contains("value support")
                                || error.contains("terminal state")
                                || error.contains("no admissible") =>
                        {
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                if let Some(rho) = decision.residual {
                    largest = Some(largest.map_or(rho, |l: f64| l.max(rho)));
                }
            }
            Ok(largest)
        })?;
        Ok(parts
            .into_iter()
            .flatten()
            .reduce(f64::max)
            .map(|r| r.max(0.0)))
    }
    /// The release's decision gate (what `propose` decides with): the
    /// baseline action, the value budget total and the restricted value
    /// with its budget total.
    /// [`Artifact::gate`] at `information`: where an interpolation stencil
    /// node of the state is unidentified (design 6.4: the queue-position
    /// bounds disagree on the best action), the value bound is unknown, so
    /// no new risk is admitted and the baseline is kept.
    pub fn decision_gate<'a>(
        &'a self,
        increases_risk: &'a dyn Fn(&str) -> Result<bool>,
        information: &qvi::State,
    ) -> Result<qvi::Gate<'a>> {
        let mut gate = self.gate(increases_risk);
        if !self.unidentified.is_empty()
            && self
                .value
                .domain
                .weights(information)?
                .iter()
                .any(|(node, _)| self.unidentified.binary_search(node).is_ok())
        {
            gate.value_bound = None;
        }
        Ok(gate)
    }
    pub fn gate<'a>(&'a self, increases_risk: &'a dyn Fn(&str) -> Result<bool>) -> qvi::Gate<'a> {
        let value_bound = self.value.error.total();
        let restricted = self
            .restricted_value
            .as_ref()
            .and_then(|w| w.error.total().map(|b| (w, b)));
        qvi::Gate {
            baseline: &self.baseline_action,
            value_bound,
            restricted,
            // Û only when solved for this bound and with its own budget B_U
            // known: B_U bounds the gated policy against the no-new-risk
            // value (`qvi::Gated`); unknown, no new risk is admitted.
            gated: self.gated_bound().and_then(|bound| {
                self.gated_value
                    .as_ref()
                    .filter(|u| u.admission_bound == bound && u.value.error.total().is_some())
                    .map(|u| &u.value)
            }),
            increases_risk,
        }
    }
    /// B_V + B_W, the gate bound, when both budgets are known.
    fn gated_bound(&self) -> Option<f64> {
        let w = self.restricted_value.as_ref()?.error.total()?;
        Some(self.value.error.total()? + w)
    }
    /// The gated value Û (`qvi::Gated`) for the current budgets, solved on
    /// the released mesh with `options` (its own error budget B_U unknown
    /// until estimated, and the gate admits no new risk until it is). `None`
    /// when either budget is unknown or there is no restricted value: the
    /// gate then admits no new risk.
    pub fn solve_gated(&self, options: &qvi::Options) -> Result<Option<GatedValue>> {
        let (Some(bound), Some(restricted)) = (self.gated_bound(), &self.restricted_value) else {
            return Ok(None);
        };
        let risk = |state: &qvi::State, id: &str| self.adds_risk_offline(state.mode, id);
        let model = qvi::Gated::new(
            &self.model,
            &self.value,
            restricted,
            bound,
            self.maximum_review_seconds,
            &self.baseline_action,
            &risk,
        )?;
        // On the released value's slice times, like the restricted value
        // (the whole horizon is solved; the released window is kept).
        let fixed_times: Vec<f64> = self.value.slices.iter().map(|s| s.time).collect();
        Ok(Some(GatedValue {
            admission_bound: bound,
            value: qvi::solve(&model, &self.value.domain, options, Some(&fixed_times))?,
        }))
    }
    /// Whether action `id` of `mode` adds risk, decided from the release
    /// alone (no engine state): the commands of its execution template when
    /// one exists (what `plan_for` instantiates: a template Post or Amend
    /// instantiates to a Post or Amend, Cancel and Reduce to themselves),
    /// otherwise of the model's plan. Same rule as `adds_risk` on the
    /// instantiated plan, so the restricted problem drops exactly the
    /// actions the online gate treats as risk-increasing.
    pub fn adds_risk_offline(&self, mode: usize, id: &str) -> Result<bool> {
        if let Some(template) = self.execution.as_ref().and_then(|e| {
            e.templates
                .iter()
                .find(|t| t.mode == mode && t.action_id == id)
        }) {
            return Ok(template.commands.iter().any(|c| {
                matches!(
                    c.action,
                    super::parametric::TemplateAction::Post { .. }
                        | super::parametric::TemplateAction::Amend { .. }
                )
            }));
        }
        Ok(Self::adds_risk(&self.model.plan(mode, id)?))
    }
    /// Whether any action of any mode adds risk.
    pub fn can_add_risk(&self) -> Result<bool> {
        for (m, mode) in self.model.modes.iter().enumerate() {
            for id in mode
                .flows
                .iter()
                .map(|f| &f.id)
                .chain(mode.interventions.iter().map(|i| &i.id))
            {
                if self.adds_risk_offline(m, id)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
    /// The released value's problem restricted to the actions that add no
    /// risk, solved on the released mesh with `options`: the gate's
    /// no-new-risk value Ŵ (its error budget unknown until estimated).
    /// Shares the released model's exact time grid via `fixed_times`, so
    /// `restricted_value` passes the "same mesh" validation.
    pub fn solve_restricted(&self, options: &qvi::Options) -> Result<qvi::ValueFunction> {
        let admits = |state: &qvi::State, id: &str| Ok(!self.adds_risk_offline(state.mode, id)?);
        // Use the released model's exact slice times, as-is. The clock may
        // have drained earlier slices, so value.slices[0].time may be below
        // options.end; don't force it back up or the two meshes diverge.
        let fixed_times: Vec<f64> = self.value.slices.iter().map(|s| s.time).collect();
        qvi::solve(
            &qvi::Restricted {
                model: &self.model,
                admits: &admits,
            },
            &self.value.domain,
            options,
            Some(&fixed_times),
        )
    }
    fn adds_risk(plan: &Plan) -> bool {
        plan.commands.iter().any(|c| {
            matches!(
                c.action,
                super::control::Action::Post { .. } | super::control::Action::Amend { .. }
            )
        })
    }
    pub fn unknown_value_errors(&self) -> Vec<&'static str> {
        self.value.error.unknown_terms()
    }
    pub fn has_unknown_value_error(&self) -> bool {
        !self.unknown_value_errors().is_empty()
    }
    pub fn validate(&self) -> Result<()> {
        self.model.validate()?;
        if self
            .residual_budget
            .is_some_and(|d| !d.is_finite() || d < 0.0)
        {
            return Err("invalid session residual budget".into());
        }
        if self.model.execution_hash
            != self
                .execution
                .as_ref()
                .map(identity::fingerprint)
                .transpose()?
        {
            return Err("execution template and continuation kernel identities differ".into());
        }
        if self
            .contract_hash
            .as_ref()
            .is_some_and(|h| h.len() != 64 || !h.bytes().all(|v| v.is_ascii_hexdigit()))
        {
            return Err("invalid artifact money-contract identity".into());
        }
        if self.unidentified.windows(2).any(|w| w[1] <= w[0])
            || self
                .unidentified
                .last()
                .is_some_and(|n| *n >= self.value.domain.size().unwrap_or(0))
        {
            return Err("unidentified nodes not increasing or outside the mesh".into());
        }
        // D7：离线 artifact 可标记未知（None），但已给出的项必须有效且带来源。
        self.value.error.validate()?;
        if let Some(restricted) = &self.restricted_value {
            restricted.error.validate()?;
            if restricted.model_version != self.value.model_version
                || restricted.domain.axes != self.value.domain.axes
                || restricted.domain.modes != self.value.domain.modes
                || restricted.domain.simplex_prefix != self.value.domain.simplex_prefix
                || restricted.slices.is_empty()
                || restricted.slices.windows(2).any(|s| s[0].time <= s[1].time)
                || restricted.slices[0].time != self.value.slices[0].time
                || restricted.slices.iter().any(|s| {
                    !s.time.is_finite()
                        || s.value.len() != s.supported.len()
                        || s.value.len() != s.policy.len()
                        || s.value.iter().any(|v| !v.is_finite())
                })
            {
                return Err("restricted value is not of the released model and mesh".into());
            }
        }
        if let Some(gated) = &self.gated_value {
            let u = &gated.value;
            u.error.validate()?;
            if self.restricted_value.is_none()
                || !gated.admission_bound.is_finite()
                || gated.admission_bound < 0.0
                || u.model_version != self.value.model_version
                || u.domain.axes != self.value.domain.axes
                || u.domain.modes != self.value.domain.modes
                || u.domain.simplex_prefix != self.value.domain.simplex_prefix
                || u.slices.is_empty()
                || u.slices.windows(2).any(|s| s[0].time <= s[1].time)
                || u.slices[0].time != self.value.slices[0].time
                || u.slices.iter().any(|s| {
                    !s.time.is_finite()
                        || s.value.len() != s.supported.len()
                        || s.value.len() != s.policy.len()
                        || s.value.iter().any(|v| !v.is_finite())
                })
            {
                return Err("gated value is not of the released model and mesh".into());
            }
        }
        for mode in &self.model.modes {
            if !mode
                .flows
                .iter()
                .any(|f| f.id == self.baseline_action && f.plan.commands.is_empty())
            {
                return Err(
                    "released baseline action is not a command-free flow in every mode".into(),
                );
            }
        }
        if self.model.truncated_axes != truncated_axes(&self.binding, self.model.hidden_states) {
            return Err("truncated axes differ from the binding's feature types".into());
        }
        if self.value.model_version != self.model.version()?
            || self.binding.mode_signatures.len() != self.model.modes.len()
            || self.binding.features.len() + self.model.hidden_states - 1 != self.model.dimension
        {
            return Err("stale continuous model/value/binding".into());
        }
        let nodes = self.value.domain.size()?;
        if self.value.domain.modes != self.model.modes.len()
            || self.value.domain.axes.len() != self.model.dimension
            || self.value.domain.simplex_prefix != self.model.hidden_states - 1
            || self.value.slices.is_empty()
            || self.value.slices.windows(2).any(|s| s[0].time <= s[1].time)
            || self.value.slices.iter().any(|s| {
                !s.time.is_finite()
                    || s.value.len() != nodes
                    || s.supported.len() != nodes
                    || s.policy.len() != nodes
                    || s.value.iter().any(|v| !v.is_finite())
            })
        {
            return Err("invalid continuous value artifact support".into());
        }
        if !self.binding.observation.is_empty()
            && self.binding.observation.len() != self.binding.features.len()
        {
            return Err("feature observation contract dimension mismatch".into());
        }
        if let Some(clock) = &self.clock {
            let earliest = self.value.slices.last().map(|s| s.time);
            let latest = self.value.slices.first().map(|s| s.time);
            if earliest != Some(clock.decision_time)
                || !latest.is_some_and(|l| l - clock.decision_time >= self.maximum_review_seconds)
            {
                return Err(
                    "receding-horizon clock: the decision time must be the earliest released slice, \
                     with the review bound released after it"
                        .into(),
                );
            }
        }
        for (feature, rule) in self.binding.features.iter().zip(&self.binding.observation) {
            let unobserved = matches!(
                feature,
                Feature::ObservedMemory { .. }
                    | Feature::RemainingRequests
                    | Feature::RiskBudget { .. }
            );
            let invalid = match rule {
                FeatureObservation::Predicted { tolerance } => {
                    !tolerance.is_finite() || *tolerance < 0.0
                }
                FeatureObservation::Conditioned => unobserved,
            };
            if invalid {
                return Err("invalid feature observation contract".into());
            }
        }
        for (i, budget) in self.model.risk_budgets.iter().enumerate() {
            match self
                .binding
                .features
                .get(budget.axis - (self.model.hidden_states - 1))
            {
                Some(Feature::RiskBudget { index }) if *index == i => {}
                _ => return Err("path-risk axis is not bound to its persistent resource".into()),
            }
        }
        Ok(())
    }
}

/// Release artifacts loaded in this process, by artifact hash
/// (`Artifact::identity`). The core WAL and its checkpoints record only an
/// installed artifact's hash (`engine::Event::InstallRelease`); the body is
/// loaded from its read-only release file (checked against its sha256) and
/// registered here before the WAL is opened or resumed, so a restart
/// replays against the same artifact or refuses to resume.
static RELEASE_ARTIFACTS: std::sync::Mutex<
    std::collections::BTreeMap<String, std::sync::Arc<Artifact>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Registers `artifact` under its hash and returns the hash. Registering
/// the same artifact again returns the registered copy's hash.
pub fn register_release_artifact(artifact: std::sync::Arc<Artifact>) -> Result<String> {
    let (hash, _) = artifact.identity()?;
    RELEASE_ARTIFACTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(hash.clone())
        .or_insert(artifact);
    Ok(hash)
}

/// The registered artifact of `hash`.
pub fn registered_release_artifact(hash: &str) -> Result<std::sync::Arc<Artifact>> {
    RELEASE_ARTIFACTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(hash)
        .cloned()
        .ok_or_else(|| {
            format!(
                "release artifact {hash} is not loaded: load the release file it was installed from"
            )
        })
}

/// Serde form of an installed artifact in kernel state: its hash only
/// (`{"artifact_sha256": ...}`), read back from the registry.
pub mod by_hash {
    use super::Artifact;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::Arc;
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reference {
        artifact_sha256: String,
    }
    pub fn serialize<S: Serializer>(
        value: &Option<Arc<Artifact>>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        value
            .as_ref()
            .map(|a| {
                a.identity()
                    .map(|(hash, _)| Reference {
                        artifact_sha256: hash,
                    })
                    .map_err(serde::ser::Error::custom)
            })
            .transpose()?
            .serialize(serializer)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Option<Arc<Artifact>>, D::Error> {
        Option::<Reference>::deserialize(deserializer)?
            .map(|r| super::registered_release_artifact(&r.artifact_sha256))
            .transpose()
            .map_err(serde::de::Error::custom)
    }
}
