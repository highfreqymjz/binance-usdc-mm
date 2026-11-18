//! Versioned continuous-value artifact and authoritative-state binding.
use super::{
    belief_qvi::{
        JointKernel, JointMarkWealth, JointObservation, JointObservationMap, JointPosterior,
        JointQuoteEdgeMap, Model,
    },
    control::{Delivered, Plan},
    controller::{self, Identity},
    qvi::{self, InformationModel, SparseInformationModel},
};
use crate::{
    Result,
    engine::{CommandStatus, State as EngineState},
};
use serde::{Deserialize, Serialize};
mod alpha;
mod continuation_bound;
pub mod residual;
mod window;
pub use window::{FlatOnlineBounds, OnlineBoundsUnavailable};
use super::belief_qvi::JointAlphaChart;

fn is_first_rank(rank: &usize) -> bool {
    *rank == 0
}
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
    /// Price of the pending command at its canonical command-ID rank, in ticks.
    CommandPrice {
        index: usize,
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
    /// `side * (official mark - price)`, where the price is that of the
    /// side's live order of rank `rank` (orders of a side ranked by order
    /// identity, as in the execution catalog), or the side's best price in
    /// the canonical book while the side has no live order of that rank.
    /// Positive: the quote is on the favourable side of the mark (a bid
    /// below it, an ask above it). The coordinate a template posts from and
    /// the price an own fill of that rank is booked at
    /// (`compile::EdgeWealthAttachment`). One axis per rank carries every
    /// live order's own price: no ladder or common-offset assumption.
    QuoteEdge {
        side: i8,
        #[serde(default, skip_serializing_if = "is_first_rank")]
        rank: usize,
    },
    /// Depth imbalance of the canonical book over its best `levels` price
    /// levels per side: (bid lots − ask lots)/(bid lots + ask lots), in
    /// [−1, 1]. The multilevel L2 state a queue-reactive Hawkes baseline
    /// conditions on (review of #132, item 1). Unobserved while the book is
    /// unusable or a counted level lies outside its coverage.
    DepthImbalance {
        levels: usize,
    },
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
                | Feature::CommandPrice { .. }
                | Feature::ObservedMemory { .. }
                // mark − price moves with the mark: price-like (review of
                // #132, item 2: no artificial taper stops it at the ends).
                | Feature::QuoteEdge { .. }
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
    /// Required per-feature observation contract, parallel to `features`.
    /// An empty vector is valid only when there are no bound features.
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
            Feature::SlotPrice { side, index } => super::parametric::Slot {
                side: *side,
                index: *index,
            }
            .order(state)
            .ok()
            .map(|(id, _)| {
                super::parametric::known_order_price(state, id)
                    .map(|price| price as f64 / state.config.contract.units().tick as f64)
            })
            .transpose()?,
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
                delivered
                    .received_ns
                    .checked_sub(
                        state
                            .official_mark
                            .as_ref()
                            .ok_or("official mark evidence missing")?
                            .receive_ns,
                    )
                    .ok_or("mark receipt age predates evidence")? as f64
                    / 1e9,
            ),
            Feature::BestBid | Feature::BestAsk => Some(
                best_price(state, matches!(feature, Feature::BestBid))? as f64
                    / state.config.contract.units().tick as f64,
            ),
            Feature::OrderPrice { order_id } => state
                .orders
                .get(order_id)
                .map(|_| {
                    super::parametric::known_order_price(state, *order_id)
                        .map(|price| price as f64 / state.config.contract.units().tick as f64)
                })
                .transpose()?,
            Feature::OrderUnfilledLots { order_id } => {
                Some(state.orders.get(order_id).map_or(0.0, |o| {
                    if o.order.terminal
                        || state
                            .terminal_reports
                            .get(order_id)
                            .is_some_and(|r| r.order.generation == o.generation)
                    {
                        0.0
                    } else {
                        (o.order.total - o.order.filled) as f64
                            / state.config.contract.units().lot as f64
                    }
                }))
            }
            Feature::CommandPrice { index } => {
                super::parametric::Execution::pending_command_price(state, *index)?
            }
            Feature::IntentAge { command_id } => {
                Some(if let Some(intent) = state.commands.get(command_id) {
                    delivered
                        .received_ns
                        .checked_sub(intent.created_ns)
                        .ok_or("intent age predates durable creation")? as f64
                        / 1e9
                } else {
                    0.0
                })
            }
            Feature::QuoteEdge { side, rank } => {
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
                    index: *rank,
                }
                .order(state)
                .ok()
                .map(|(id, _)| super::parametric::known_order_price(state, id))
                .transpose()?;
                let price = match live {
                    Some(price) => price,
                    None => best_price(state, *side == 1)?,
                };
                Some(f64::from(*side) * (mark - price as f64 / tick))
            }
            Feature::DepthImbalance { levels } => depth_imbalance(state, *levels)?,
            Feature::Inventory => Some(delivered.inventory as f64),
            Feature::Cash => Some(delivered.cash),
            Feature::MarketAge => Some(
                delivered
                    .received_ns
                    .checked_sub(state.book.receive_ns)
                    .ok_or("market age predates book evidence")? as f64
                    / 1e9,
            ),
            Feature::Time => Some(delivered.time),
            _ => None,
        };
        values.push(observed);
    }
    Ok(values)
}
/// `Feature::DepthImbalance` of the canonical book without the kernel's own
/// orders: None while the book is unusable, one side is empty or a counted
/// level lies outside coverage.
fn depth_imbalance(state: &EngineState, levels: usize) -> Result<Option<f64>> {
    if levels == 0 {
        return Err("depth imbalance needs at least one level".into());
    }
    let usable = match &state.system_health {
        Some(h) => h.book.is_usable(state.clock_ns),
        None => state.book.invalid.is_none(),
    };
    let Some(coverage) = state.book.coverage.as_ref() else {
        return Ok(None);
    };
    if !usable {
        return Ok(None);
    }
    let bids: Vec<(&i64, &i64)> = state.book.bids.iter().rev().take(levels).collect();
    let asks: Vec<(&i64, &i64)> = state.book.asks.iter().take(levels).collect();
    if bids.len() < levels
        || asks.len() < levels
        || bids.iter().any(|(p, _)| **p < coverage.bid_floor)
        || asks.iter().any(|(p, _)| **p > coverage.ask_ceiling)
    {
        return Ok(None);
    }
    // The outside flow only (final design §5.3): the kernel's own live
    // orders' remaining quantity at those levels is not market depth that
    // the queue-reactive baseline may condition on.
    let own = |side: i64, price: i64| -> Result<i128> {
        state
            .orders
            .iter()
            .filter(|(id, o)| {
                !o.order.terminal
                    && !state
                        .terminal_reports
                        .get(id)
                        .is_some_and(|r| r.order.generation == o.generation)
                    && o.order.side == side
                    && o.price == price
            })
            .try_fold(0_i128, |total, (_, managed)| {
                let order = &managed.order;
                let possible_total = match order.pending {
                    crate::orders::Pending::Amend { new_total }
                    | crate::orders::Pending::UnknownAmend { new_total } => {
                        if new_total <= 0 {
                            return Err("nonpositive amended quantity in depth evidence".into());
                        }
                        order.total.max(new_total)
                    }
                    _ => order.total,
                };
                if order.total <= 0 || order.filled < 0 || order.filled > possible_total {
                    return Err("invalid own quantity in depth evidence".into());
                }
                // A fill can precede its increasing amendment receipt. It
                // must stay within the FSM's reachable total, but it cannot
                // make the old confirmed total contribute negative depth.
                let remaining = (i128::from(order.total) - i128::from(order.filled)).max(0);
                total
                    .checked_add(remaining)
                    .ok_or_else(|| "own depth quantity overflow".into())
            })
    };
    let outside = |side: i64, levels: &[(&i64, &i64)]| -> Result<i128> {
        levels.iter().try_fold(0_i128, |total, (price, quantity)| {
            if **quantity < 0 {
                return Err("negative public quantity in depth evidence".into());
            }
            let remaining = i128::from(**quantity)
                .checked_sub(own(side, **price)?)
                .ok_or("outside depth quantity overflow")?
                .max(0);
            total
                .checked_add(remaining)
                .ok_or_else(|| "aggregate depth quantity overflow".into())
        })
    };
    let b = outside(1, &bids)?;
    let a = outside(-1, &asks)?;
    let total = b.checked_add(a).ok_or("total depth quantity overflow")?;
    if total == 0 {
        return Ok(None);
    }
    let difference = b.checked_sub(a).ok_or("depth difference overflow")?;
    let imbalance = difference as f64 / total as f64;
    if !imbalance.is_finite() || !(-1.0..=1.0).contains(&imbalance) {
        return Err("invalid depth imbalance".into());
    }
    Ok(Some(imbalance))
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
/// (the offline observed-training scorer) both condition a propagated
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
    let offset = model
        .hidden_states
        .checked_sub(1)
        .ok_or("observation contract needs a nonempty hidden support")?;
    let features = model
        .dimension
        .checked_sub(offset)
        .ok_or("posterior dimension exceeds information state")?;
    if rules.len() != features
        || observed.len() != features
        || information.coordinates.len() != model.dimension
    {
        return Err("feature observation rule dimension mismatch".into());
    }
    if information.mode >= model.modes.len()
        || information
            .coordinates
            .iter()
            .any(|value| !value.is_finite())
        || observed.iter().flatten().any(|value| !value.is_finite())
    {
        return Err("nonfinite or unsupported observation information state".into());
    }
    model.probabilities(information)?;
    for rule in rules {
        if let FeatureObservation::Predicted { tolerance } = rule
            && (!tolerance.is_finite() || *tolerance < 0.0)
        {
            return Err("invalid feature prediction tolerance".into());
        }
    }
    let mut next = information.clone();
    for (i, (observed, rule)) in observed.iter().zip(rules).enumerate() {
        let Some(observed) = observed else { continue };
        let coordinate = &mut next.coordinates[offset + i];
        if let FeatureObservation::Predicted { tolerance } = rule
            && (*coordinate - observed).abs() > *tolerance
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
#[serde(deny_unknown_fields)]
pub struct JointRuntime {
    /// Source-specific payload coordinates, required in the same immutable M.
    /// Timer/private packets never reveal an unrelated market snapshot.
    pub source_axes: Vec<super::belief_qvi::JointSourceAxes>,
    /// Exact price-atom unit bound to the actual exchange money contract.
    /// Required on the wire; never inferred from a hash or defaulted to one.
    pub price_atoms_per_tick: i64,
    pub law: super::belief_qvi::JointLaw,
    pub propagation: super::belief_qvi::Propagation,
    pub options: qvi::SparseOptions,
    /// Physical inventory mark-to-market increments for every continuous atom.
    /// Explicit null is unsupported whenever official mark or position exists.
    #[serde(deserialize_with = "required_mark_wealth")]
    pub mark_wealth: Option<JointMarkWealth>,
    /// Fixed disposal policy after the business authorization T. Absence is
    /// explicit unsupported terminal economics, never a tick-cost fallback.
    #[serde(deserialize_with = "required_exit")]
    pub exit: Option<JointExitContract>,
    /// Exact observable-state support of the same immutable M and absolute T/g.
    /// Missing support is OutOfDomain; online observations never trigger a
    /// full-horizon rebuild or silently interpolate across a legal-set boundary.
    #[serde(deserialize_with = "required_continuation")]
    pub continuation: Option<JointContinuation>,
    /// Online fixed-T Bellman window rooted at the live posterior
    /// (`window`): with it every decision is solved from the actual b(Z,Θ),
    /// X and r over [t, min(t + seconds, T)] and no exact seed-graph lookup
    /// is used. Without it the exact alpha `continuation` is required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooted_window: Option<RootedWindowContract>,
}
/// The rooted-window contract (#107 item 1; final design §4.2, §7).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootedWindowContract {
    /// Business window length H of each online solve (seconds).
    pub seconds: f64,
    /// Capacities of each online solve; `end` is set per decision.
    pub options: qvi::SparseOptions,
    /// The actual causal posterior the release was built from; activation
    /// refilters recorded history from it, it is never a fresh prior.
    pub seed: JointPosterior,
    /// Legacy release metadata in money per second. Retained for wire
    /// compatibility; a rate cannot certify early disposal or replace a
    /// continuation bound through the fixed T and g.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_rate_upper: Option<f64>,
    /// Shortest review plan δ the controller may choose (seconds, at least
    /// the deployed receive-to-decision loop): wait flows are offered with
    /// δ = D / 2^k >= this, D the release's maximum review.
    pub minimum_review_seconds: f64,
}
/// Fixed observable disposal policy g under the same physical kernel K.
/// This describes a model contract, not permission to send real commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointExitContract {
    pub dispose_until: f64,
    pub rules: Vec<JointExitRule>,
    pub options: qvi::SparseOptions,
    /// Continue the same fixed g after dispose_until on a proved closed
    /// absorbing finite chain. Null requires fully resolved disposal there.
    #[serde(deserialize_with = "required_exit_tail")]
    pub tail: Option<JointExitTailContract>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointExitRule {
    pub mode: usize,
    pub action_id: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointExitTailContract {
    pub maximum_states: usize,
    pub maximum_outcomes: usize,
    pub maximum_iterations: usize,
    pub absolute_tolerance: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointExitTailSolution {
    pub model_version: String,
    /// Exact states after removing only absolute clock and additive wealth.
    /// All coordinates, identities and resource states remain in this domain.
    pub states: Vec<JointPosterior>,
    pub values: Vec<f64>,
    /// Recomputed finite-chain residual bound; never a continuous-law bound.
    pub finite_error: f64,
    pub absorption_steps: usize,
    pub survival_upper: f64,
}
fn required_exit_tail<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<JointExitTailContract>, D::Error> {
    Option::<JointExitTailContract>::deserialize(deserializer)
}
fn required_mark_wealth<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<JointMarkWealth>, D::Error> {
    Option::<JointMarkWealth>::deserialize(deserializer)
}
fn required_exit<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<JointExitContract>, D::Error> {
    Option::<JointExitContract>::deserialize(deserializer)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointContinuation {
    /// This is the finite observable Bellman verifier's algorithm identity,
    /// not a declaration that a continuous/statistical error is proven.
    pub algorithm: String,
    pub contract_sha256: String,
    pub initial: JointPosterior,
    pub full: qvi::AlphaFamily<JointAlphaChart>,
    pub restricted: qvi::AlphaFamily<JointAlphaChart>,
    pub gated: qvi::AlphaFamily<JointAlphaChart>,
    pub exit_tail_solutions: Vec<JointExitTailSolution>,
}
#[derive(Debug, Clone)]
struct JointContinuationIndex {
    full: qvi::SparseIndex,
    restricted: qvi::SparseIndex,
    gated: qvi::SparseIndex,
    observable: std::collections::BTreeMap<ExitKey, Vec<usize>>,
    tail_values: std::collections::BTreeMap<ExitKey, qvi::SparseTerminal>,
    /// Completeness only for the supplied finite transition/terminal operator.
    /// This never establishes continuous-domain, statistical or executable-exit bounds.
    finite_operator_errors_complete: bool,
    terminal_errors_complete: bool,
    hash: String,
}
const JOINT_CONTINUATION_ALGORITHM: &str = "joint-complete-theta-command-dag-path-v8";
/// Numerical completeness of a finite graph cannot manufacture production
/// qualification for the continuous observed process or the executable exit.
fn joint_value_qualification_gaps(
    continuation: Option<&JointContinuation>,
    index: Option<&JointContinuationIndex>,
) -> Vec<&'static str> {
    // An exact finite graph has no evaluator/proof for arbitrary live
    // t/X/b/r, no full-law statistical/scope certificate, and no verified
    // first-passage/liquidation state. The terminal g graph is separately
    // recomputed; its numerical Unknown cannot be replaced by tick bounds.
    let mut missing = vec![
        "joint_continuous_domain",
        "joint_statistical_scope",
        "joint_path_risk",
    ];
    match continuation {
        None => {
            missing.push("joint_continuation_support");
            missing.push("joint_terminal_execution");
        }
        Some(_) => {
            if index.is_none() {
                missing.push("joint_continuation_unvalidated");
            }
            if index.is_none_or(|index| !index.terminal_errors_complete) {
                missing.push("joint_terminal_error");
            }
            if index.is_none_or(|index| !index.finite_operator_errors_complete) {
                missing.push("joint_finite_operator_error");
            }
        }
    }
    missing
}
fn required_continuation<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<JointContinuation>, D::Error> {
    Option::<JointContinuation>::deserialize(deserializer)
}
fn required_joint<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<JointRuntime>, D::Error> {
    Option::<JointRuntime>::deserialize(deserializer)
}
/// A release has exactly one value representation. Joint continuations live
/// in JointRuntime and never require an unrelated dense diagnostic table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ValueRepresentation {
    /// Mathematical diagnostics only; this representation does not contain
    /// the causal joint posterior and can never authorize ordinary new risk.
    Dense(qvi::ValueFunction),
    Joint,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactData {
    /// Immutable absolute origin of every numerical time coordinate in this
    /// release. Authorization deadlines remain integer absolute nanoseconds.
    pub time_origin_ns: u64,
    /// Required nullable wire field. A joint release filters and evaluates
    /// its full observable posterior; absence cannot select an old schema.
    #[serde(deserialize_with = "required_joint")]
    pub joint: Option<JointRuntime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<super::parametric::Execution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_hash: Option<String>,
    pub model: Model,
    /// Diagnostic references to real own-order evidence. These summaries
    /// cannot authorize risk or replace a verified future economic contract.
    pub action_evidence_summaries: Vec<ActionEvidenceSummary>,
    pub value: ValueRepresentation,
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
    /// Immutable identity of the post-fill predictive model used by this
    /// release. Its economic effects belong to the joint value kernel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adverse_selection_sha256: Option<String>,
    pub expires_ns: u64,
    pub maximum_review_seconds: f64,
    /// Certified long-run rate bounds of the released V̂ and Ŵ, for
    /// decisions before the value window starts under the same fixed T
    /// (`FarHorizon`). Derived from the released slices (`qvi::rate_bounds`)
    /// and checked by `validate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub far_horizon: Option<FarHorizon>,
    /// The action domain the release's evidence supports (final design
    /// §5.3): absent, no new-risk action is in the certified domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_support: Option<ActionSupportManifest>,
}
/// Serialized model data with derived caches owned by the same parent.
/// Any mutable borrow invalidates all derived identities and validation data.
/// Installed engine states share this object through Arc without cloning it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Artifact {
    data: ArtifactData,
    #[serde(skip)]
    identity_cache: std::sync::OnceLock<(String, String)>,
    #[serde(skip)]
    propagation_cache: std::sync::OnceLock<Model>,
    #[serde(skip)]
    qualified_cache: std::sync::OnceLock<bool>,
    #[serde(skip)]
    joint_index_cache: std::sync::OnceLock<JointContinuationIndex>,
    /// The certified continuation bound or the reason it is unavailable,
    /// derived once per artifact: deriving walks every mode and event and
    /// must never run on each event or status snapshot.
    /// Version of the artifact's own fixed exit policy g on its default kernel.
    #[serde(skip)]
    exit_version_cache: std::sync::OnceLock<String>,
    /// Version of the default joint kernel (`joint_kernel(self.joint)`): a
    /// fingerprint of the whole model and law, computed once.
    #[serde(skip)]
    kernel_version_cache: std::sync::OnceLock<String>,
    #[serde(skip)]
    continuation_bound_cache:
        std::sync::OnceLock<std::result::Result<continuation_bound::ContinuationBound, String>>,
}
impl Artifact {
    pub fn new(data: ArtifactData) -> Self {
        Self {
            data,
            identity_cache: std::sync::OnceLock::new(),
            propagation_cache: std::sync::OnceLock::new(),
            qualified_cache: std::sync::OnceLock::new(),
            joint_index_cache: std::sync::OnceLock::new(),
            kernel_version_cache: std::sync::OnceLock::new(),
            exit_version_cache: std::sync::OnceLock::new(),
            continuation_bound_cache: std::sync::OnceLock::new(),
        }
    }
    fn invalidate(&mut self) {
        self.identity_cache.take();
        self.propagation_cache.take();
        self.qualified_cache.take();
        self.joint_index_cache.take();
        self.continuation_bound_cache.take();
        self.kernel_version_cache.take();
        self.exit_version_cache.take();
    }
    /// Version of `joint_kernel(runtime)`, cached when `runtime` is this
    /// artifact's own joint runtime (the only kernel the hot path uses).
    pub(crate) fn joint_kernel_version(&self, runtime: &JointRuntime) -> Result<String> {
        if self
            .joint
            .as_ref()
            .is_some_and(|own| std::ptr::eq(own, runtime))
        {
            if let Some(version) = self.kernel_version_cache.get() {
                return Ok(version.clone());
            }
            let version = qvi::SparseInformationModel::version(&self.joint_kernel(runtime))?;
            return Ok(self.kernel_version_cache.get_or_init(|| version).clone());
        }
        qvi::SparseInformationModel::version(&self.joint_kernel(runtime))
    }
    /// The certified window-end continuation bound (MATHEMATICAL_ACCEPTANCE
    /// §14), derived once and cached with the artifact.
    fn continuation_bound(
        &self,
    ) -> std::result::Result<&continuation_bound::ContinuationBound, &str> {
        self.continuation_bound_cache
            .get_or_init(|| match self.joint.as_ref() {
                Some(joint) => continuation_bound::ContinuationBound::derive(self, joint),
                None => Err("no joint runtime".into()),
            })
            .as_ref()
            .map_err(String::as_str)
    }
}
impl std::ops::Deref for Artifact {
    type Target = ArtifactData;
    fn deref(&self) -> &ArtifactData {
        &self.data
    }
}
impl std::ops::DerefMut for Artifact {
    fn deref_mut(&mut self) -> &mut ArtifactData {
        self.invalidate();
        &mut self.data
    }
}
/// Decisions before a fixed-T release's value window (final design §4.2,
/// §7; #110; reviews of #130). The window [start, T] is solved backward
/// from the terminal G_g. Before it no new risk is admitted: a global rate
/// bound on V̂/Ŵ does not order candidates' Q at t < start (exit-now 1
/// against 0.1/s to T: exit wins 1 s before T, staying wins 100 s before),
/// and no per-action Q certificate for t < start is proven yet. Between
/// no-new-risk candidates a decision read at the window start is taken only
/// where its lead is identified: for a time-homogeneous model with no
/// calendar (every operator ignores time, `InformationModel::
/// time_homogeneous`), every candidate's value is r + V(t, y) and V(t, y) ∈
/// [v(y) + m·min(l, 0), v(y) + m·max(u, 0)] (m = start − t, [l, u] the rate
/// bounds of the ranking table, `qvi::rate_bounds`), so the chosen lower
/// bound exceeds every other upper bound when its lead exceeds
/// m·(max(u, 0) − min(l, 0)). Otherwise, or for any other model, the
/// decision is `DecisionUnidentified` and takes the safe exit
/// (`qvi::Decision::unidentified`).
/// Final design §5.3: the domain in which the release's external market
/// kernel is reused for an own action. Public data alone does not identify
/// the outside order flow's response to an own quote that improves the best
/// price or holds a large share of a thin level: those are outside the
/// domain (`OutOfDomain`), not assumed to have no effect.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionSupportManifest {
    /// Largest order (lots) a post or amend may carry.
    pub maximum_order_lots: i64,
    /// Command kinds supported ("post", "amend", "cancel").
    pub kinds: Vec<String>,
    /// Whether a quote may improve its side's best price (needs response
    /// evidence; false for public-only data).
    pub improve_best: bool,
    /// Largest share (0..1) of the order in the book level it joins:
    /// own lots / (level depth + own lots).
    pub maximum_level_share: f64,
    /// Evidence the domain was drawn from (dataset / report sha256).
    pub evidence_sha256: String,
    /// The terminal close-out distance (ticks from the mark) the release's
    /// G_g books (A1–D2 review, D2). It is a declared exit law, not a
    /// proven bound, so online new risk is admitted only while the live
    /// book (own orders excluded) can close the worst reachable inventory
    /// within it; otherwise the state is outside the domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_ticks: Option<f64>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FarHorizon {
    pub start: f64,
    pub value: Option<(f64, f64)>,
    pub restricted: Option<(f64, f64)>,
    /// Rate bounds of the gated value Û (the table candidates are ranked
    /// with when it is used).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gated: Option<(f64, f64)>,
}
impl FarHorizon {
    pub fn from_values(
        value: &qvi::ValueFunction,
        restricted: Option<&qvi::ValueFunction>,
        gated: Option<&qvi::ValueFunction>,
    ) -> Result<Self> {
        Ok(Self {
            start: value.slices.last().ok_or("empty QVI value")?.time,
            value: qvi::rate_bounds(value)?,
            restricted: restricted.map(qvi::rate_bounds).transpose()?.flatten(),
            gated: gated.map(qvi::rate_bounds).transpose()?.flatten(),
        })
    }
    /// Money per second by which the ranking of two candidates read from a
    /// table with rate bounds `bounds` can change before the window
    /// (review of #130): every candidate's value is r + V(t, y) for some y
    /// and V(t, y) ∈ [v(y) + m·min(l, 0), v(y) + m·max(u, 0)], so two
    /// candidates' true difference is within m·(max(u, 0) − min(l, 0)) of
    /// the difference read at the window start. A lead not above that is
    /// not identified. Infinite when the bound is unknown.
    pub fn ranking_rate(bounds: Option<(f64, f64)>) -> f64 {
        bounds.map_or(f64::INFINITY, |(l, u)| u.max(0.0) - l.min(0.0))
    }
}
/// The session's charged Bellman residuals (final design §7.4; review of
/// 2026-11-15): Σ ρ_k^+ over every applied review under the authorization
/// ending at `expires_ns`. Kept in the kernel state (WAL and checkpoint),
/// so a restart, more reviews within one numerical step or a model switch
/// under the same T cannot reset it; only a new authorization (another
/// expiry) starts a new one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResidualLedger {
    pub expires_ns: u64,
    pub consumed: f64,
    pub reviews: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionEvidenceSummary {
    pub mode: usize,
    pub action_id: String,
    pub template_sha256: String,
    pub report_sha256: String,
    pub valid_from_ns: u64,
    pub valid_until_ns: u64,
}
impl ActionEvidenceSummary {
    fn validate(&self) -> Result<()> {
        if self.action_id.is_empty()
            || self.valid_from_ns >= self.valid_until_ns
            || [&self.template_sha256, &self.report_sha256]
                .iter()
                .any(|hash| hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err("invalid action evidence summary".into());
        }
        Ok(())
    }
}
/// Û with the gate bound it was solved for (see `Artifact::gated_value`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatedValue {
    pub admission_bound: f64,
    pub value: qvi::ValueFunction,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessConclusion {
    Ready,
    Unknown { reason: String },
    Blocked { reason: String },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessDisposition {
    Ready,
    EconomicWait,
    ModelUnavailable,
    ModelUpgradeUnavailable,
    OutOfDomain,
    AuthorizationDenied,
    ProtectiveActionRequired,
}
impl Default for ReadinessConclusion {
    fn default() -> Self {
        Self::Unknown {
            reason: "not evaluated".into(),
        }
    }
}
impl ReadinessConclusion {
    pub fn ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
    fn reason(&self) -> Option<&str> {
        match self {
            Self::Ready => None,
            Self::Unknown { reason } | Self::Blocked { reason } => Some(reason),
        }
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadinessCertificate {
    pub artifact_hash: String,
    pub value_hash: String,
    pub posterior_hash: String,
    pub fact_watermark_hash: String,
    pub execution_hash: String,
    pub resource_hash: String,
    pub candidate_hash: String,
    pub terminal_hash: String,
    pub authorization_hash: String,
    pub checked_ns: u64,
    pub expires_ns: u64,
    pub risk_increasing: bool,
    pub observation: ReadinessConclusion,
    pub belief: ReadinessConclusion,
    pub value: ReadinessConclusion,
    pub action: ReadinessConclusion,
    pub authorized: ReadinessConclusion,
}
impl ReadinessCertificate {
    /// Whether the candidate may go to the send path (review of 2026-11-15
    /// §9; final design §7.5, §13.3). Not adding risk is not the same as
    /// safe to send in any account state, so there are three lanes:
    /// - new Maker risk (a post or an amend in the plan): every one of the
    ///   five conclusions, the economic value certificate included;
    /// - no command (Wait): keeping the current live, pending and unknown
    ///   orders must itself satisfy the hard risk contract (reachable
    ///   exposure, margin, health: `authorized`), otherwise protection is
    ///   required, not waiting;
    /// - protective commands (cancel, reduce): the legal execution prefix of
    ///   the whole plan, a reconciled position for a reduce (`authorized`),
    ///   without the economic model's support.
    /// Hard-risk protection (`exit_plan`) runs outside this ranking and is
    /// never blocked by it.
    pub fn admits_send(&self) -> bool {
        if self.risk_increasing {
            [
                &self.observation,
                &self.belief,
                &self.value,
                &self.action,
                &self.authorized,
            ]
            .into_iter()
            .all(ReadinessConclusion::ready)
        } else {
            self.authorized.ready()
        }
    }
    pub fn refusal(&self) -> String {
        [
            ("ObservationReady", &self.observation),
            ("BeliefReady", &self.belief),
            ("ValueReady", &self.value),
            ("ActionSupported", &self.action),
            ("Authorized", &self.authorized),
        ]
        .into_iter()
        .filter_map(|(name, conclusion)| conclusion.reason().map(|r| format!("{name}: {r}")))
        .collect::<Vec<_>>()
        .join("; ")
    }
}
/// Version of the durable proposal semantics used when replaying decisions.
pub const PROPOSAL_REPLAY_VERSION: u32 = 2;

fn deserialize_proposal_replay_version<'de, D>(deserializer: D) -> std::result::Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let version = u32::deserialize(deserializer)?;
    if version != PROPOSAL_REPLAY_VERSION {
        return Err(serde::de::Error::custom(format!(
            "unsupported proposal replay version {version}, expected {PROPOSAL_REPLAY_VERSION}"
        )));
    }
    Ok(version)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    #[serde(deserialize_with = "deserialize_proposal_replay_version")]
    pub replay_version: u32,
    pub identity: Identity,
    pub artifact_hash: String,
    pub engine_sequence: u64,
    pub information_sequence: u64,
    pub account_version: u64,
    pub now_ns: u64,
    pub expires_ns: u64,
    pub decision: qvi::Decision,
    pub plan: Plan,
    #[serde(default)]
    pub readiness: ReadinessCertificate,
}
impl Proposal {
    pub fn readiness_disposition(&self) -> ReadinessDisposition {
        if !self.readiness.observation.ready()
            || !self.readiness.belief.ready()
            || !self.readiness.value.ready()
        {
            ReadinessDisposition::ModelUnavailable
        } else if !self.readiness.action.ready() {
            ReadinessDisposition::OutOfDomain
        } else if !self.readiness.authorized.ready() {
            if self.readiness.risk_increasing || !self.plan.commands.is_empty() {
                ReadinessDisposition::AuthorizationDenied
            } else {
                // Waiting is not safe: the current orders need protection.
                ReadinessDisposition::ProtectiveActionRequired
            }
        } else if !self.plan.commands.is_empty()
            && self.plan.commands.iter().all(|command| {
                matches!(
                    command.action,
                    super::control::Action::Cancel { .. } | super::control::Action::Reduce { .. }
                )
            })
        {
            ReadinessDisposition::ProtectiveActionRequired
        } else if self.plan.commands.is_empty() {
            ReadinessDisposition::EconomicWait
        } else {
            ReadinessDisposition::Ready
        }
    }
}
/// Physical path resources of the actual reconciled account (design §6.5).
/// A snapshot supplies a position and an enclosure of trading wealth. Its
/// one-sided isolated equity is not a two-sided margin observation. Holding
/// age and exposure before this state are unknown, never zero.
pub fn account_path_risk(
    contract: &crate::risk::PathRiskContract,
    state: &EngineState,
    at_seconds: f64,
) -> Result<crate::risk::PathRiskState> {
    let health = state
        .health
        .as_ref()
        .ok_or("path risk requires reconciled account health")?;
    if health.reconciled_position != state.ledger.position {
        return Err("path risk: account position not reconciled with the ledger".into());
    }
    if contract.isolated_margin.is_some() && health.position_equity.is_none() {
        return Err("isolated margin law on a cross-margined account".into());
    }
    if contract.money_decimals != state.config.contract.money_decimals {
        return Err("path risk: account and model money units differ".into());
    }
    // The ledger floors at most once after exact residual cash accounting.
    // Unlike AccountHealth::position_equity, its upper rounding allowance is
    // part of the source contract: one money atom encloses the exact wealth.
    let wealth_floor = state
        .ledger
        .trading_wealth(health.mark_price, contract.money_decimals)?;
    let wealth = crate::risk::PathInterval {
        lower: contract.money_interval(wealth_floor)?.lower,
        upper: contract
            .money_interval(wealth_floor.checked_add(1).ok_or("wealth upper overflow")?)?
            .upper,
    };
    crate::risk::PathRiskState::new(
        contract,
        crate::risk::PathRiskInitial {
            at_seconds,
            quantity_atoms: state.ledger.position,
            wealth,
            // Flat: the current holding age is exactly zero. Otherwise it
            // started before this state and is unknown. Cumulative exposure
            // before this state is never known from one snapshot.
            holding_age_seconds: (state.ledger.position == 0)
                .then_some(crate::risk::PathInterval::point(0.0)),
            exposure_atom_seconds: None,
            margin_buffer: None,
        },
    )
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
    controller::fingerprint(&(
        state.ledger.position,
        orders,
        commands,
        &state.terminal_reports,
    ))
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
    fn stopping_value(&self, time: f64, state: &qvi::State) -> Result<Option<f64>> {
        self.model.stopping_value(time, state)
    }
    fn time_homogeneous(&self) -> bool {
        self.model.time_homogeneous()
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
    fn drops_off_mesh_interventions(&self, state: &qvi::State, action: &str) -> Result<bool> {
        self.model.drops_off_mesh_interventions(state, action)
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
}
type ExitKey = (u64, Vec<u8>);
#[cfg(feature = "offline-model-tools")]
type ExitTailSolutions = std::collections::BTreeMap<ExitKey, JointExitTailSolution>;
enum JointTailValues<'a> {
    #[cfg(feature = "offline-model-tools")]
    Build(&'a std::cell::RefCell<ExitTailSolutions>),
    Verified(&'a std::collections::BTreeMap<ExitKey, qvi::SparseTerminal>),
}
struct JointExitPolicy<'a> {
    kernel: JointKernel<'a>,
    artifact: &'a Artifact,
    contract: &'a JointExitContract,
    tails: Option<&'a JointTailValues<'a>>,
}
impl JointExitPolicy<'_> {
    fn resolved(&self, posterior: &JointPosterior) -> Result<bool> {
        use super::parametric::SideState;
        let flat = |mode: usize| -> Result<bool> {
            let mode = self
                .kernel
                .law
                .catalog
                .get(mode)
                .ok_or(qvi::OUTSIDE_SUPPORT)?;
            Ok(mode.inventory_lots == 0
                && mode.commands.is_empty()
                && mode
                    .sides
                    .iter()
                    .all(|(_, s)| matches!(s, SideState::Empty)))
        };
        if !flat(posterior.known_mode)?
            || posterior.known_order_keys.iter().any(Option::is_some)
            || !posterior.known_commands.is_empty()
            || !posterior.terminal_claims.is_empty()
        {
            return Ok(false);
        }
        for branch in &posterior.branches {
            if !flat(branch.state.mode)?
                || branch.order_keys.iter().any(Option::is_some)
                || !branch.commands.is_empty()
                || branch.pending.iter().any(|pending| {
                    pending
                        .completion
                        .as_ref()
                        .is_some_and(|completion| !completion.received || completion.lost)
                        || pending.fills.iter().any(|fill| {
                            fill.delivered_atoms != fill.quantity_atoms || fill.lost_atoms != 0
                        })
                })
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn check_action(&self, state: &JointPosterior, action: &str) -> Result<()> {
        use super::parametric::{SideState, TemplateAction};
        let known = self
            .kernel
            .model
            .modes
            .get(state.known_mode)
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        if let Some(flow) = known.flows.iter().find(|f| f.id == action) {
            if !flow.plan.commands.is_empty() {
                return Err("exit waiting flow carries commands".into());
            }
            return Ok(());
        }
        let template = self
            .artifact
            .execution
            .as_ref()
            .and_then(|e| {
                e.templates
                    .iter()
                    .find(|t| t.mode == state.known_mode && t.action_id == action)
            })
            .ok_or("exit action has no executable template")?;
        if template.commands.is_empty() {
            return Err("empty exit intervention".into());
        }
        for branch in &state.branches {
            let mode = self
                .kernel
                .law
                .catalog
                .get(branch.state.mode)
                .ok_or(qvi::OUTSIDE_SUPPORT)?;
            let mut reduction = 0_i128;
            for command in &template.commands {
                match &command.action {
                    TemplateAction::Cancel { slot } => {
                        if ![-1, 1].contains(&slot.side) {
                            return Err("invalid exit cancellation side".into());
                        }
                        // Slot-rank cancellation is executable only with one
                        // stable received identity across the physical branches.
                        let key = state
                            .known_order_keys
                            .iter()
                            .flatten()
                            .filter(|k| k.side == slot.side)
                            .nth(slot.index)
                            .ok_or("exit cancellation has no known order identity")?;
                        if let Some(physical) = branch
                            .order_keys
                            .iter()
                            .flatten()
                            .filter(|k| k.side == slot.side)
                            .nth(slot.index)
                        {
                            if physical.key != key.key {
                                return Err(qvi::OUTSIDE_SUPPORT.into());
                            }
                        }
                    }
                    TemplateAction::Reduce { side, lots, .. } => {
                        // Resolve every prior order before a new reduction;
                        // pending fills must not make the command reverse risk.
                        if ![-1, 1].contains(side)
                            || *lots <= 0
                            || mode.inventory_lots == 0
                            || i128::from(mode.inventory_lots) * i128::from(*side) >= 0
                            || mode
                                .sides
                                .iter()
                                .any(|(_, s)| !matches!(s, SideState::Empty))
                        {
                            return Err("exit reduction is not branchwise risk reducing".into());
                        }
                        reduction = reduction
                            .checked_add(i128::from(*lots))
                            .ok_or("exit reduction overflow")?;
                    }
                    TemplateAction::Post { .. } | TemplateAction::Amend { .. } => {
                        return Err("terminal disposal policy cannot introduce maker risk".into());
                    }
                }
            }
            if reduction > i128::from(mode.inventory_lots).abs() {
                return Err("exit reduction exceeds a physical branch position".into());
            }
        }
        Ok(())
    }
}
const EXIT_TAIL_SCOPE: &str = "joint exit tail stationary-single-branch scope unsupported";
#[derive(Clone)]
struct TailEdge {
    #[cfg(any(test, feature = "offline-model-tools"))]
    probability: f64,
    lower: f64,
    upper: f64,
    destination: usize,
    reward: f64,
}
struct TailGraph {
    states: Vec<JointPosterior>,
    edges: Vec<Vec<TailEdge>>,
}
fn upper_add(a: f64, b: f64) -> f64 {
    (a + b).next_up()
}
fn upper_mul(a: f64, b: f64) -> f64 {
    (a * b).next_up()
}
impl JointExitPolicy<'_> {
    fn tail_contract(&self) -> Result<&JointExitTailContract> {
        self.contract.tail.as_ref().ok_or(EXIT_TAIL_SCOPE.into())
    }
    /// Source-level stationary scope: all supported Affine fields depend only
    /// on retained coordinates. Nonlinear/Hawkes/age-hazard extensions and
    /// scheduled calendar laws are refused until their stationarity is checked.
    /// Model::viable reads retained risk coordinates, never accrued_wealth;
    /// selected_action reads mode, retained coordinates/keys and resource rank.
    /// No generic Model::terminal is used by this fixed-policy continuation.
    fn validate_tail_scope(&self) -> Result<()> {
        let options = self.tail_contract()?;
        if options.maximum_states == 0
            || options.maximum_outcomes == 0
            || options.maximum_iterations == 0
            || !options.absolute_tolerance.is_finite()
            || options.absolute_tolerance <= 0.0
        {
            return Err("invalid finite exit tail capacities/tolerance".into());
        }
        let affine = |a: &super::belief_qvi::Affine| a.nonlinear.is_empty();
        if self.kernel.law.path_risk.is_some()
            || self.kernel.model.hidden_states != 1
            || self
                .artifact
                .binding
                .features
                .iter()
                .any(|f| matches!(f, Feature::Time))
            || self.kernel.model.modes.iter().any(|m| {
                m.interventions.iter().any(|a| !affine(&a.wealth))
                    || m.flows.iter().any(|f| {
                        f.scheduled.is_some()
                            || f.hidden_rates
                                .iter()
                                .flatten()
                                .chain(f.hidden_wealth.iter().flatten())
                                .chain(&f.drift)
                                .chain(&f.variance)
                                .chain(&f.wealth_rate)
                                .any(|a| !affine(a))
                            || f.factors.iter().any(|a| !affine(&a.variance))
                            || f.observations.iter().any(|o| {
                                o.kernel
                                    .iter()
                                    .flatten()
                                    .chain(o.wealth.iter().flatten())
                                    .any(|a| !affine(a))
                            })
                    })
            })
        {
            return Err(EXIT_TAIL_SCOPE.into());
        }
        Ok(())
    }
    fn tail_state(&self, state: &JointPosterior) -> Result<JointPosterior> {
        self.kernel.validate_state(state.time, state)?;
        if state.branches.len() != 1
            || state.branches[0].mass != 1.0
            || !state.branches[0].pending.is_empty()
            || !state.confirmed_fills.is_empty()
            || !state.received_fills.is_empty()
            || !state.terminal_claims.is_empty()
            || state.known_mode != state.branches[0].state.mode
            || state.known_coordinates != state.branches[0].state.coordinates
            || state.known_order_keys != state.branches[0].order_keys
        {
            return Err(EXIT_TAIL_SCOPE.into());
        }
        let mut state = state.clone();
        // One physical branch: removing this deterministic additive constant
        // cannot change a posterior likelihood, action, risk or future increment.
        state.time = 0.0;
        state.branches[0].accrued_wealth = 0.0;
        state.consumed.clear();
        state.completed_commands.clear();
        state.confirmed_completions.clear();
        Ok(state)
    }
    fn tail_graph(&self, state: &JointPosterior) -> Result<TailGraph> {
        self.validate_tail_scope()?;
        let options = self.tail_contract()?;
        let root = self.tail_state(state)?;
        let mut index = std::collections::BTreeMap::new();
        index.insert(self.kernel.state_key(0.0, &root)?, 0);
        let mut states = vec![root];
        let mut edges = Vec::new();
        let mut position = 0;
        let mut outcome_count = 0_usize;
        while position < states.len() {
            let source = states[position].clone();
            if self.resolved(&source)? {
                edges.push(Vec::new());
                position += 1;
                continue;
            }
            let rule = self
                .contract
                .rules
                .iter()
                .find(|r| r.mode == source.known_mode)
                .ok_or("fixed exit tail lacks the observed execution mode")?;
            self.check_action(&source, &rule.action_id)?;
            let action = self.kernel.selected_action(
                0.0,
                self.kernel.maximum_review_seconds,
                &source,
                &rule.action_id,
            )?;
            outcome_count = outcome_count
                .checked_add(action.outcomes.len())
                .ok_or(qvi::COMPUTE_DEADLINE)?;
            if outcome_count > options.maximum_outcomes || action.outcomes.is_empty() {
                return Err(format!("{}: qvi_runtime:{}", qvi::COMPUTE_DEADLINE, line!()).into());
            }
            let (mut sum, mut lower_sum, mut upper_sum) = (0.0_f64, 0.0_f64, 0.0_f64);
            for outcome in &action.outcomes {
                if !outcome.probability.is_finite()
                    || outcome.probability < 0.0
                    || !outcome.reward.is_finite()
                    || !outcome.duration.is_finite()
                    || outcome.duration < 0.0
                    || outcome.state.time != outcome.duration
                {
                    return Err("invalid same-K exit tail transition".into());
                }
                sum += outcome.probability;
                lower_sum = (lower_sum + outcome.probability).next_down();
                upper_sum = upper_add(upper_sum, outcome.probability);
            }
            if !sum.is_finite() || (sum - 1.0).abs() > 1e-12 || lower_sum <= 0.0 {
                return Err("exit tail does not conserve probability".into());
            }
            let mut row = Vec::new();
            for outcome in action.outcomes {
                if outcome.probability == 0.0 {
                    continue;
                }
                let destination = self.tail_state(&outcome.state)?;
                if outcome.duration == 0.0
                    && self.kernel.intervention_rank(&destination)?
                        >= self.kernel.intervention_rank(&source)?
                {
                    return Err(
                        "zero-time exit tail impulse does not decrease resource rank".into(),
                    );
                }
                let key = self.kernel.state_key(0.0, &destination)?;
                let target = if let Some(target) = index.get(&key) {
                    *target
                } else {
                    if states.len() >= options.maximum_states {
                        return Err(
                            format!("{}: qvi_runtime:{}", qvi::COMPUTE_DEADLINE, line!()).into(),
                        );
                    }
                    let target = states.len();
                    index.insert(key, target);
                    states.push(destination);
                    target
                };
                row.push(TailEdge {
                    #[cfg(any(test, feature = "offline-model-tools"))]
                    probability: outcome.probability / sum,
                    lower: (outcome.probability / upper_sum).next_down().max(0.0),
                    upper: (outcome.probability / lower_sum).next_up(),
                    destination: target,
                    reward: outcome.reward,
                });
            }
            edges.push(row);
            position += 1;
        }
        Ok(TailGraph { states, edges })
    }
    /// For the normalized exact finite K weights, P^N 1 <= q < 1 proves
    /// eventual absorption. Sum_{k<N} ||P^k||/(1-q) bounds ||(I-P)^-1||.
    /// Directed rounding encloses arithmetic; no real-process approximation
    /// or statistical uncertainty is included in this finite-chain bound.
    fn tail_resolvent(&self, graph: &TailGraph) -> Result<(usize, f64, f64)> {
        // A finite chain absorbs almost surely iff every transient node can
        // reach an absorbing node along positive-probability edges. This
        // rejects a genuine closed non-disposal class separately from a
        // numerically slow contraction exhausting the configured capacity.
        let mut predecessors = vec![Vec::new(); graph.states.len()];
        let mut reaches = vec![false; graph.states.len()];
        let mut queue = std::collections::VecDeque::new();
        for (source, edges) in graph.edges.iter().enumerate() {
            if edges.is_empty() {
                reaches[source] = true;
                queue.push_back(source);
            }
            for edge in edges {
                predecessors[edge.destination].push(source);
            }
        }
        while let Some(destination) = queue.pop_front() {
            for &source in &predecessors[destination] {
                if !reaches[source] {
                    reaches[source] = true;
                    queue.push_back(source);
                }
            }
        }
        if reaches.iter().any(|reaches| !reaches) {
            return Err("joint exit tail absorption impossible: closed unresolved class".into());
        }
        let mut survival: Vec<f64> = graph
            .edges
            .iter()
            .map(|e| if e.is_empty() { 0.0 } else { 1.0 })
            .collect();
        let mut accumulated = 0.0;
        for iteration in 1..=self.tail_contract()?.maximum_iterations {
            accumulated = upper_add(accumulated, survival.iter().copied().fold(0.0, f64::max));
            survival = graph
                .edges
                .iter()
                .map(|row| {
                    row.iter().fold(0.0, |s, e| {
                        upper_add(s, upper_mul(e.upper, survival[e.destination]))
                    })
                })
                .collect();
            let upper = survival.iter().copied().fold(0.0, f64::max);
            if !upper.is_finite() || !accumulated.is_finite() {
                return Err("nonfinite exit tail survival bound".into());
            }
            if upper < 1.0 {
                let denominator = (1.0 - upper).next_down();
                if denominator > 0.0 {
                    let bound = (accumulated / denominator).next_up();
                    if bound.is_finite() {
                        return Ok((iteration, upper, bound));
                    }
                }
            }
        }
        Err(format!("{}: qvi_runtime:{}", qvi::COMPUTE_DEADLINE, line!()).into())
    }
    fn tail_residual(&self, graph: &TailGraph, values: &[f64], resolvent: f64) -> Result<f64> {
        if values.len() != graph.states.len() || values.iter().any(|v| !v.is_finite()) {
            return Err("invalid exit tail value vector".into());
        }
        let mut residual = 0.0_f64;
        for (i, row) in graph.edges.iter().enumerate() {
            if row.is_empty() {
                if values[i] != 0.0 {
                    return Err("resolved exit tail must have zero future wealth".into());
                }
                continue;
            }
            let (mut lower, mut upper) = (0.0_f64, 0.0_f64);
            for edge in row {
                let lo = (edge.reward + values[edge.destination]).next_down();
                let hi = (edge.reward + values[edge.destination]).next_up();
                let products = [
                    edge.lower * lo,
                    edge.lower * hi,
                    edge.upper * lo,
                    edge.upper * hi,
                ];
                if !lo.is_finite() || !hi.is_finite() || products.iter().any(|v| !v.is_finite()) {
                    return Err("nonfinite exit tail interval product".into());
                }
                lower = (lower
                    + products
                        .iter()
                        .copied()
                        .fold(f64::INFINITY, f64::min)
                        .next_down())
                .next_down();
                upper = upper_add(
                    upper,
                    products
                        .iter()
                        .copied()
                        .fold(f64::NEG_INFINITY, f64::max)
                        .next_up(),
                );
            }
            let lo = (values[i] - upper).next_down();
            let hi = (values[i] - lower).next_up();
            if !lower.is_finite() || !upper.is_finite() || !lo.is_finite() || !hi.is_finite() {
                return Err("nonfinite exit tail interval residual".into());
            }
            residual = residual.max(lo.abs().max(hi.abs()));
        }
        let bound = upper_mul(residual, resolvent);
        if !bound.is_finite() {
            return Err("nonfinite exit tail Bellman residual bound".into());
        }
        Ok(bound)
    }
    #[cfg(any(test, feature = "offline-model-tools"))]
    fn build_tail(&self, state: &JointPosterior) -> Result<JointExitTailSolution> {
        let graph = self.tail_graph(state)?;
        let (steps, survival, resolvent) = self.tail_resolvent(&graph)?;
        let mut values = vec![0.0; graph.states.len()];
        for _ in 0..self.tail_contract()?.maximum_iterations {
            values = graph
                .edges
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|e| e.probability * (e.reward + values[e.destination]))
                        .sum()
                })
                .collect();
            let error = self.tail_residual(&graph, &values, resolvent)?;
            if error <= self.tail_contract()?.absolute_tolerance {
                return Ok(JointExitTailSolution {
                    model_version: self.version()?,
                    states: graph.states,
                    values,
                    finite_error: error,
                    absorption_steps: steps,
                    survival_upper: survival,
                });
            }
        }
        Err(format!("{}: qvi_runtime:{}", qvi::COMPUTE_DEADLINE, line!()).into())
    }
    fn certified_tail_error(&self, solution: &JointExitTailSolution) -> Result<Option<f64>> {
        let state = solution
            .states
            .first()
            .ok_or("empty exit tail proof domain")?;
        match FiniteJointProof::build(self, state)? {
            Some(proof) => proof.tail_error(self, solution),
            None => Ok(None),
        }
    }
    fn validate_tail(
        &self,
        solution: &JointExitTailSolution,
    ) -> Result<(ExitKey, qvi::SparseTerminal)> {
        let state = solution
            .states
            .first()
            .ok_or("empty exit tail proof domain")?;
        let graph = self.tail_graph(state)?;
        if solution.model_version != self.version()?
            || controller::fingerprint(&graph.states)? != controller::fingerprint(&solution.states)?
        {
            return Err("exit tail domain or same-K version mismatch".into());
        }
        let (steps, survival, resolvent) = self.tail_resolvent(&graph)?;
        let error = self.tail_residual(&graph, &solution.values, resolvent)?;
        if steps != solution.absorption_steps
            || survival != solution.survival_upper
            || error != solution.finite_error
            || error > self.tail_contract()?.absolute_tolerance
        {
            return Err("exit tail Bellman or absorption certificate mismatch".into());
        }
        let error = self.certified_tail_error(solution)?;
        Ok((
            self.kernel.state_key(0.0, state)?,
            qvi::SparseTerminal {
                value: solution.values[0],
                // Finite-generator Poisson residual if its full supported
                // subdomain was rebuilt; no statistical qualification follows.
                error,
            },
        ))
    }
}

impl qvi::SparseInformationModel for JointExitPolicy<'_> {
    type State = JointPosterior;
    fn version(&self) -> Result<String> {
        let compute = || {
            controller::fingerprint(&(
                "joint-fixed-exit-v1",
                self.artifact.time_origin_ns,
                self.kernel.version()?,
                self.contract,
                &self.artifact.execution,
            ))
        };
        // The artifact's own exit policy on its own default kernel is fixed:
        // fingerprint the whole model, law and templates once, not per solve.
        let default = self.artifact.joint.as_ref().is_some_and(|joint| {
            std::ptr::eq(self.kernel.law, &joint.law)
                && std::ptr::eq(self.kernel.propagation, &joint.propagation)
                && std::ptr::eq(self.kernel.model, &self.artifact.model)
                && self.kernel.maximum_review_seconds == self.artifact.maximum_review_seconds
                && joint
                    .exit
                    .as_ref()
                    .is_some_and(|exit| std::ptr::eq(exit, self.contract))
        });
        if !default {
            return compute();
        }
        if let Some(version) = self.artifact.exit_version_cache.get() {
            return Ok(version.clone());
        }
        let version = compute()?;
        Ok(self
            .artifact
            .exit_version_cache
            .get_or_init(|| version)
            .clone())
    }
    fn state_key(&self, time: f64, state: &JointPosterior) -> Result<ExitKey> {
        self.kernel.state_key(time, state)
    }
    fn validate_state(&self, time: f64, state: &JointPosterior) -> Result<()> {
        self.kernel.validate_state(time, state)
    }
    /// Certified enclosure of an unexpanded disposal state: g is one
    /// admissible policy, so its value lies in [−Ū_abs, Ū] to dispose_until.
    fn budget_leaf(
        &self,
        time: f64,
        state: &JointPosterior,
    ) -> Result<Option<qvi::SparseTerminal>> {
        let Ok(bound) = self.artifact.continuation_bound() else {
            return Ok(None);
        };
        let horizon = self.contract.dispose_until - time;
        match (
            bound.upper(state, horizon)?,
            bound.absolute(state, horizon)?,
        ) {
            (Some(upper), Some(absolute)) => {
                let lower = -absolute;
                let value = 0.5 * (lower + upper);
                let error = (0.5 * (upper - lower)).next_up();
                Ok(
                    (value.is_finite() && error.is_finite()).then_some(qvi::SparseTerminal {
                        value,
                        error: Some(error),
                    }),
                )
            }
            _ => Ok(None),
        }
    }
    fn intervention_rank(&self, state: &JointPosterior) -> Result<u64> {
        self.kernel.intervention_rank(state)
    }
    fn terminal(&self, _time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        if !self.resolved(state)? {
            self.validate_tail_scope()?;
            let canonical = self.tail_state(state)?;
            let key = self.kernel.state_key(0.0, &canonical)?;
            return match self.tails.as_ref().ok_or(EXIT_TAIL_SCOPE)? {
                JointTailValues::Verified(values) => values
                    .get(&key)
                    .cloned()
                    .ok_or_else(|| qvi::OUTSIDE_SUPPORT.into()),
                #[cfg(feature = "offline-model-tools")]
                JointTailValues::Build(cache) => {
                    if let Some(solution) = cache.borrow().get(&key) {
                        return Ok(qvi::SparseTerminal {
                            value: solution.values[0],
                            error: self.certified_tail_error(solution)?,
                        });
                    }
                    let solution = self.build_tail(&canonical)?;
                    let total = cache
                        .borrow()
                        .values()
                        .try_fold(solution.states.len(), |n, s| n.checked_add(s.states.len()))
                        .ok_or(qvi::COMPUTE_DEADLINE)?;
                    if total > self.tail_contract()?.maximum_states {
                        return Err(
                            format!("{}: qvi_runtime:{}", qvi::COMPUTE_DEADLINE, line!()).into(),
                        );
                    }
                    let terminal = qvi::SparseTerminal {
                        value: solution.values[0],
                        error: self.certified_tail_error(&solution)?,
                    };
                    cache.borrow_mut().insert(key, solution);
                    Ok(terminal)
                }
            };
        }
        // Wealth through liquidation is already in the same-K edge rewards.
        // With no remaining physical claim, future incremental wealth is zero.
        Ok(qvi::SparseTerminal {
            value: 0.0,
            error: Some(0.0),
        })
    }
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
    ) -> Result<Vec<qvi::SparseAction<JointPosterior>>> {
        if self.resolved(state)? {
            let mut resolved = state.clone();
            resolved.time = self.contract.dispose_until;
            return Ok(vec![qvi::SparseAction {
                id: "resolved-disposal".into(),
                local_error: Some(0.0),
                outcomes: vec![qvi::SparseOutcome {
                    probability: 1.0,
                    duration: remaining,
                    state: resolved,
                    reward: 0.0,
                }],
            }]);
        }
        let rule = self
            .contract
            .rules
            .iter()
            .find(|r| r.mode == state.known_mode)
            .ok_or("fixed exit policy lacks the observed execution mode")?;
        self.check_action(state, &rule.action_id)?;
        let mut action = self
            .kernel
            .selected_action(time, remaining, state, &rule.action_id)?;
        if let Some(proof) = FiniteJointProof::build(self, state)? {
            action.local_error = Some(proof.local_error(self, state, &action, remaining)?);
        }
        Ok(vec![action])
    }
}
/// Closed, fully observed, constant finite-generator subdomain. This proof is
/// rebuilt from K, never accepted from a declared scalar/hash. It bounds a held
/// flow's numerical operator; arbitrary continuous observations and early event
/// decisions remain a separate domain/scope qualification.
struct FiniteJointProof {
    states: Vec<JointPosterior>,
    index: std::collections::BTreeMap<ExitKey, usize>,
    rows: Vec<std::collections::BTreeMap<String, super::belief_qvi::FiniteJointGeneratorRow>>,
    maximum_rate: f64,
    maximum_cash: f64,
    maximum_jump_rate: f64,
    absorption_time: f64,
    exit_magnitude: f64,
}
#[derive(Clone, Copy)]
struct Enclosure {
    lo: f64,
    hi: f64,
}
impl Enclosure {
    fn point(x: f64) -> Self {
        Self { lo: x, hi: x }
    }
    fn add(self, other: Self) -> Result<Self> {
        let result = Self {
            lo: (self.lo + other.lo).next_down(),
            hi: (self.hi + other.hi).next_up(),
        };
        result.checked()
    }
    fn sub(self, other: Self) -> Result<Self> {
        self.add(Self {
            lo: -other.hi,
            hi: -other.lo,
        })
    }
    fn mul(self, other: Self) -> Result<Self> {
        let p = [
            self.lo * other.lo,
            self.lo * other.hi,
            self.hi * other.lo,
            self.hi * other.hi,
        ];
        if p.iter().any(|x| !x.is_finite()) {
            return Err("nonfinite finite-generator interval product".into());
        }
        Self {
            lo: p.into_iter().fold(f64::INFINITY, f64::min).next_down(),
            hi: p.into_iter().fold(f64::NEG_INFINITY, f64::max).next_up(),
        }
        .checked()
    }
    fn checked(self) -> Result<Self> {
        if !self.lo.is_finite() || !self.hi.is_finite() || self.lo > self.hi {
            return Err("nonfinite finite-generator enclosure".into());
        }
        Ok(self)
    }
    fn abs_upper(self) -> f64 {
        self.lo.abs().max(self.hi.abs())
    }
}
impl FiniteJointProof {
    fn canonical(
        kernel: &JointKernel<'_>,
        state: &JointPosterior,
    ) -> Result<Option<JointPosterior>> {
        if kernel.law.path_risk.is_some()
            || kernel.model.hidden_states != 1
            || state.branches.len() != 1
            || state.branches[0].mass != 1.0
            || !state.branches[0].pending.is_empty()
            || !state.confirmed_fills.is_empty()
            || !state.received_fills.is_empty()
            || !state.terminal_claims.is_empty()
            || state.known_mode != state.branches[0].state.mode
            || state.known_coordinates != state.branches[0].state.coordinates
            || state.known_order_keys != state.branches[0].order_keys
        {
            return Ok(None);
        }
        let mut normalized = state.clone();
        normalized.time = 0.0;
        normalized.branches[0].accrued_wealth = 0.0;
        normalized.consumed.clear();
        normalized.completed_commands.clear();
        normalized.confirmed_completions.clear();
        kernel.validate_state(0.0, &normalized)?;
        Ok(Some(normalized))
    }
    fn build(policy: &JointExitPolicy<'_>, seed: &JointPosterior) -> Result<Option<Self>> {
        Self::build_scoped(policy, seed, false)
    }

    /// The residual comparison switches rows on observation, and stops g at
    /// the first resolved state. Do not lend this larger scope to the legacy
    /// held-flow local-error proof, which assumes common flows and absorption
    /// in the uncontrolled rows as well.
    fn build_for_residual(
        policy: &JointExitPolicy<'_>,
        seed: &JointPosterior,
    ) -> Result<Option<Self>> {
        Self::build_scoped(policy, seed, true)
    }

    fn build_scoped(
        policy: &JointExitPolicy<'_>,
        seed: &JointPosterior,
        stopped_residual: bool,
    ) -> Result<Option<Self>> {
        let kernel = &policy.kernel;
        if policy
            .artifact
            .binding
            .features
            .iter()
            .any(|f| matches!(f, Feature::Time))
            || kernel
                .model
                .modes
                .iter()
                .any(|m| !m.interventions.is_empty())
        {
            return Ok(None);
        }
        let Some(seed) = Self::canonical(kernel, seed)? else {
            return Ok(None);
        };
        let runtime = policy
            .artifact
            .joint
            .as_ref()
            .ok_or("joint runtime missing")?;
        let mut states = vec![seed];
        let mut index = std::collections::BTreeMap::new();
        index.insert(kernel.state_key(0.0, &states[0])?, 0);
        let mut rows = Vec::new();
        let mut position = 0;
        let mut count = 0_usize;
        let mut maximum_rate = 0.0_f64;
        let mut maximum_cash = 0.0_f64;
        let mut maximum_jump_rate = 0.0_f64;
        let mut flow_set: Option<Vec<String>> = None;
        while position < states.len() {
            let source = states[position].clone();
            let mut flows: Vec<_> = kernel.model.modes[source.known_mode]
                .flows
                .iter()
                .map(|f| f.id.clone())
                .collect();
            flows.sort();
            if stopped_residual {
                if flows.is_empty() {
                    return Ok(None);
                }
                if flows.len() > runtime.options.maximum_actions {
                    return Err(format!("{}: finite residual rows", qvi::COMPUTE_DEADLINE).into());
                }
            } else {
                if flow_set.as_ref().is_some_and(|set| *set != flows) {
                    return Ok(None);
                }
                flow_set.get_or_insert(flows.clone());
            }
            let mut source_rows = std::collections::BTreeMap::new();
            for flow in flows {
                let Some(row) = kernel.finite_generator_row(&source, &flow)? else {
                    return Ok(None);
                };
                let mut rate_sum = 0.0;
                let mut jump_sum = 0.0;
                maximum_cash = maximum_cash.max(row.operating_rate.abs());
                for edge in &row.rates {
                    let Some(next) = Self::canonical(kernel, &edge.state)? else {
                        return Ok(None);
                    };
                    let key = kernel.state_key(0.0, &next)?;
                    if !index.contains_key(&key) {
                        if states.len() >= runtime.options.maximum_states {
                            return Err(format!(
                                "{}: qvi_runtime:{}",
                                qvi::COMPUTE_DEADLINE,
                                line!()
                            )
                            .into());
                        }
                        index.insert(key, states.len());
                        states.push(next);
                    }
                    rate_sum = upper_add(rate_sum, edge.rate);
                    jump_sum = upper_add(jump_sum, upper_mul(edge.rate, edge.reward.abs()));
                    count = count.checked_add(1).ok_or(qvi::COMPUTE_DEADLINE)?;
                    if count > runtime.options.maximum_outcomes {
                        return Err(
                            format!("{}: qvi_runtime:{}", qvi::COMPUTE_DEADLINE, line!()).into(),
                        );
                    }
                }
                maximum_rate = maximum_rate.max(rate_sum);
                maximum_jump_rate = maximum_jump_rate.max(jump_sum);
                source_rows.insert(flow, row);
            }
            rows.push(source_rows);
            position += 1;
        }
        if !maximum_rate.is_finite() || !maximum_jump_rate.is_finite() {
            return Err("nonfinite finite-generator rate bound".into());
        }
        let mut resolved = Vec::new();
        let mut exit_flows = Vec::new();
        let mut selected = None;
        for (state, row) in states.iter().zip(&rows) {
            let flat = policy.resolved(state)?;
            resolved.push(flat);
            if flat {
                // The operating process may continue in a resolved mode. In
                // the residual scope only g stops there, and earns zero from
                // that stopping time onward. Keep the old local-error domain.
                if !stopped_residual
                    && row
                        .values()
                        .any(|r| r.operating_rate != 0.0 || !r.rates.is_empty())
                {
                    return Ok(None);
                }
                exit_flows.push(None);
                continue;
            }
            let Some(rule) = policy
                .contract
                .rules
                .iter()
                .find(|r| r.mode == state.known_mode)
            else {
                if stopped_residual {
                    return Ok(None);
                }
                return Err("finite generator lacks fixed disposal rule".into());
            };
            let id = rule.action_id.as_str();
            if stopped_residual {
                if policy.contract.tail.is_none() || !row.contains_key(id) {
                    return Ok(None);
                }
            } else {
                if selected.is_some_and(|old| old != id) {
                    return Ok(None);
                }
                selected.get_or_insert(id);
            }
            exit_flows.push(Some(id));
        }
        let absorption_time = if resolved.iter().all(|x| *x) {
            0.0
        } else {
            if maximum_rate == 0.0 || (stopped_residual && !resolved.iter().any(|x| *x)) {
                return Ok(None);
            }
            let mut transitions: Vec<Vec<(usize, f64)>> = Vec::new();
            for (i, flow) in exit_flows.into_iter().enumerate() {
                let Some(id) = flow else {
                    transitions.push(vec![]);
                    continue;
                };
                let row = rows[i].get(id).ok_or("finite disposal flow absent")?;
                let mut probabilities = std::collections::BTreeMap::<usize, Enclosure>::new();
                let mut sum = Enclosure::point(0.0);
                for edge in &row.rates {
                    let next =
                        Self::canonical(kernel, &edge.state)?.ok_or("finite closure lost")?;
                    let destination = index[&kernel.state_key(0.0, &next)?];
                    let ratio = edge.rate / maximum_rate;
                    let p = Enclosure {
                        lo: ratio.next_down().max(0.0),
                        hi: ratio.next_up(),
                    };
                    sum = sum.add(p)?;
                    let current = probabilities
                        .entry(destination)
                        .or_insert(Enclosure::point(0.0));
                    *current = current.add(p)?;
                }
                let silence = Enclosure::point(1.0).sub(sum)?;
                // The denominator is an outward upper rate sum, so the exact
                // silent probability is nonnegative despite interval slack.
                let current = probabilities.entry(i).or_insert(Enclosure::point(0.0));
                *current = current.add(Enclosure {
                    lo: silence.lo.max(0.0),
                    hi: silence.hi.max(0.0),
                })?;
                transitions.push(probabilities.into_iter().map(|(j, p)| (j, p.hi)).collect());
            }
            let iterations = policy
                .contract
                .tail
                .as_ref()
                .map_or(runtime.propagation.maximum_steps, |t| t.maximum_iterations);
            let mut survival: Vec<f64> = resolved
                .iter()
                .map(|flat| if *flat { 0.0 } else { 1.0 })
                .collect();
            let mut accumulated = 0.0;
            let mut result = None;
            for _ in 0..iterations {
                accumulated = upper_add(accumulated, survival.iter().copied().fold(0.0, f64::max));
                survival = transitions
                    .iter()
                    .map(|row| {
                        row.iter().fold(0.0, |sum, (j, p)| {
                            upper_add(sum, upper_mul(*p, survival[*j]))
                        })
                    })
                    .collect();
                let q = survival.iter().copied().fold(0.0, f64::max);
                if !q.is_finite() || !accumulated.is_finite() {
                    return Err("nonfinite finite-generator absorption bound".into());
                }
                if q < 1.0 {
                    let denominator = (1.0 - q).next_down();
                    if denominator > 0.0 {
                        let steps = (accumulated / denominator).next_up();
                        let seconds = (steps / maximum_rate).next_up();
                        if seconds.is_finite() {
                            result = Some(seconds);
                            break;
                        }
                    }
                }
            }
            let Some(bound) = result else {
                return Err(format!("{}: qvi_runtime:{}", qvi::COMPUTE_DEADLINE, line!()).into());
            };
            bound
        };
        let exit_magnitude = upper_mul(upper_add(maximum_cash, maximum_jump_rate), absorption_time);
        if !exit_magnitude.is_finite() {
            return Err("nonfinite finite-generator exit envelope".into());
        }
        Ok(Some(Self {
            states,
            index,
            rows,
            maximum_rate,
            maximum_cash,
            maximum_jump_rate,
            absorption_time,
            exit_magnitude,
        }))
    }
    fn lookup_state(
        &self,
        kernel: &JointKernel<'_>,
        state: &JointPosterior,
    ) -> Result<Option<usize>> {
        let Some(normalized) = Self::canonical(kernel, state)? else {
            return Ok(None);
        };
        Ok(self
            .index
            .get(&kernel.state_key(0.0, &normalized)?)
            .copied())
    }
    fn state_index(&self, kernel: &JointKernel<'_>, state: &JointPosterior) -> Result<usize> {
        self.lookup_state(kernel, state)?
            .ok_or(qvi::OUTSIDE_SUPPORT.into())
    }
    /// exp(x)-1-x, upper bounded by a positive Taylor sum and geometric tail.
    /// x <= 2 since Euler positivity requires Lambda*h <= 1.
    fn exponential_defect(x: f64) -> Result<f64> {
        if x == 0.0 {
            return Ok(0.0);
        }
        if !x.is_finite() || x < 0.0 || x > 2.0 {
            return Err("finite-generator Euler step exceeds positive scope".into());
        }
        let mut term = (upper_mul(x, x) / 2.0).next_up();
        let mut sum = term;
        for k in 3..=32 {
            term = (upper_mul(term, x) / (k as f64)).next_up();
            sum = upper_add(sum, term);
        }
        let next = (upper_mul(term, x) / 33.0).next_up();
        let ratio = (x / 34.0).next_up();
        let denominator = (1.0 - ratio).next_down();
        let result = upper_add(sum, (next / denominator).next_up());
        if !result.is_finite() {
            return Err("nonfinite exponential remainder".into());
        }
        Ok(result)
    }
    fn local_error(
        &self,
        policy: &JointExitPolicy<'_>,
        state: &JointPosterior,
        action: &qvi::SparseAction<JointPosterior>,
        horizon: f64,
    ) -> Result<f64> {
        let kernel = &policy.kernel;
        let source = self.state_index(kernel, state)?;
        let row = self.rows[source]
            .get(&action.id)
            .ok_or("finite generator action absent")?;
        let dt = action
            .outcomes
            .first()
            .ok_or("empty finite generator action")?
            .duration;
        if dt <= 0.0 || action.outcomes.iter().any(|o| o.duration != dt) {
            return Err("finite generator requires one positive held-flow duration".into());
        }
        let rate_h = upper_mul(self.maximum_rate, dt);
        if rate_h > 1.0 {
            return Err("finite-generator Euler positivity violated".into());
        }
        let magnitude = upper_add(
            self.exit_magnitude,
            upper_mul(
                upper_add(self.maximum_cash, self.maximum_jump_rate),
                horizon.max(0.0),
            ),
        );
        let transition = upper_mul(magnitude, Self::exponential_defect(upper_mul(2.0, rate_h))?);
        let integration = upper_mul(
            upper_mul(self.maximum_rate, upper_mul(dt, dt)),
            upper_add(upper_mul(3.0, self.maximum_cash), self.maximum_jump_rate),
        );
        let mut ideal = vec![Enclosure::point(0.0); self.states.len()];
        ideal[source] = Enclosure::point(1.0);
        let mut jump = Enclosure::point(0.0);
        for edge in &row.rates {
            let destination = self.state_index(kernel, &edge.state)?;
            let p = Enclosure::point(edge.rate).mul(Enclosure::point(dt))?;
            ideal[source] = ideal[source].sub(p)?;
            ideal[destination] = ideal[destination].add(p)?;
            jump = jump.add(p.mul(Enclosure::point(edge.reward))?)?;
        }
        // The continuous leg precedes the endpoint point event. Charge the
        // source operating rate on every outcome of this finite split.
        let reward = jump.add(Enclosure::point(dt).mul(Enclosure::point(row.operating_rate))?)?;
        let total: f64 = action.outcomes.iter().map(|o| o.probability).sum();
        if !total.is_finite() || total <= 0.0 {
            return Err("invalid finite operator mass".into());
        }
        let mut actual = vec![Enclosure::point(0.0); self.states.len()];
        let mut actual_reward = Enclosure::point(0.0);
        for outcome in &action.outcomes {
            let destination = self.state_index(kernel, &outcome.state)?;
            // Same rounded normalization as solve_sparse/validate_sparse.
            let mass = Enclosure::point(outcome.probability / total);
            actual[destination] = actual[destination].add(mass)?;
            actual_reward = actual_reward.add(mass.mul(Enclosure::point(outcome.reward))?)?;
        }
        let mut probability_error = 0.0;
        for (a, b) in actual.iter().zip(ideal) {
            probability_error = upper_add(probability_error, a.sub(b)?.abs_upper());
        }
        let rounding = upper_add(
            upper_mul(magnitude, probability_error),
            actual_reward.sub(reward)?.abs_upper(),
        );
        let result = upper_add(upper_add(transition, integration), rounding);
        if !result.is_finite() {
            return Err("nonfinite finite-generator operator bound".into());
        }
        Ok(result)
    }
    fn tail_error(
        &self,
        policy: &JointExitPolicy<'_>,
        solution: &JointExitTailSolution,
    ) -> Result<Option<f64>> {
        let mut values = vec![None; self.states.len()];
        for (state, value) in solution.states.iter().zip(&solution.values) {
            values[self.state_index(&policy.kernel, state)?] = Some(*value);
        }
        if values.iter().any(Option::is_none) {
            return Ok(None);
        }
        let values: Vec<f64> = values.into_iter().map(Option::unwrap).collect();
        let mut maximum = 0.0_f64;
        for (i, state) in self.states.iter().enumerate() {
            if policy.resolved(state)? {
                if values[i] != 0.0 {
                    return Err("resolved finite-generator value is not zero".into());
                }
                continue;
            }
            let id = &policy
                .contract
                .rules
                .iter()
                .find(|r| r.mode == state.known_mode)
                .ok_or("finite disposal missing")?
                .action_id;
            let row = &self.rows[i][id];
            let mut residual = Enclosure::point(row.operating_rate);
            for edge in &row.rates {
                let j = self.state_index(&policy.kernel, &edge.state)?;
                let reward = Enclosure::point(edge.reward)
                    .add(Enclosure::point(values[j]))?
                    .sub(Enclosure::point(values[i]))?;
                residual = residual.add(Enclosure::point(edge.rate).mul(reward)?)?;
            }
            maximum = maximum.max(residual.abs_upper());
        }
        let bound = upper_mul(maximum, self.absorption_time);
        if !bound.is_finite() {
            return Err("nonfinite continuous finite-generator terminal bound".into());
        }
        Ok(Some(bound))
    }
}
impl Artifact {
    /// Project an absolute causal instant onto this release's fixed clock.
    /// The origin never moves when new evidence arrives or a review occurs.
    pub fn model_time(&self, at_ns: u64) -> Result<f64> {
        super::belief_qvi::model_time(self.time_origin_ns, at_ns)
    }
    /// First integer absolute instant at or after a numerical deadline.
    /// Compute ceil(time * 1e9) from the exact binary float, avoiding a rounded
    /// product that could schedule before the represented deadline. Known
    /// authorization deadlines use their original integer value directly.
    pub fn model_deadline_ns(&self, time: f64) -> Result<u64> {
        if !time.is_finite() || time < 0.0 {
            return Err("invalid model deadline".into());
        }
        let bits = time.to_bits();
        let exponent = ((bits >> 52) & 0x7ff) as i32;
        let fraction = bits & ((1_u64 << 52) - 1);
        let (mantissa, shift) = if exponent == 0 {
            (fraction, -1074)
        } else {
            (fraction | (1_u64 << 52), exponent - 1023 - 52)
        };
        let numerator = u128::from(mantissa) * 1_000_000_000;
        let offset = if shift >= 0 {
            numerator
                .checked_shl(shift as u32)
                .filter(|value| (*value >> shift) == numerator)
                .ok_or("model deadline exceeds exact nanosecond domain")?
        } else {
            let right = (-shift) as u32;
            if right >= 128 {
                u128::from(numerator != 0)
            } else {
                (numerator >> right) + u128::from(numerator & ((1_u128 << right) - 1) != 0)
            }
        };
        if offset > u128::from(super::belief_qvi::MAX_MODEL_OFFSET_NS) {
            return Err("model deadline exceeds exact nanosecond domain".into());
        }
        self.time_origin_ns
            .checked_add(offset as u64)
            .ok_or_else(|| "absolute model deadline overflow".into())
    }
    pub fn dense_value(&self) -> Result<&qvi::ValueFunction> {
        match &self.value {
            ValueRepresentation::Dense(value) => Ok(value),
            ValueRepresentation::Joint => {
                Err("joint release has no dense value representation".into())
            }
        }
    }
    pub fn dense_value_mut(&mut self) -> Result<&mut qvi::ValueFunction> {
        match &mut self.value {
            ValueRepresentation::Dense(value) => Ok(value),
            ValueRepresentation::Joint => {
                Err("joint release has no dense value representation".into())
            }
        }
    }
    /// The immutable dynamics identity, independent of dense/sparse policy scope.
    pub fn value_model_version(&self) -> Result<String> {
        match &self.value {
            ValueRepresentation::Dense(value) => Ok(value.model_version.clone()),
            // The model version is part of the cached artifact identity.
            ValueRepresentation::Joint => Ok(self.identity()?.1),
        }
    }
    pub fn value_hash(&self) -> Result<String> {
        match &self.value {
            ValueRepresentation::Dense(value) => controller::fingerprint(value),
            ValueRepresentation::Joint => {
                if let Some(runtime) = self.joint.as_ref().filter(|j| j.rooted_window.is_some()) {
                    // The sender checks this static value identity on a risk
                    // intent. Invalidate any legacy identity that did not bind
                    // the online policy semantics; a per-root diagnostic hash
                    // is also deliberately not a send-compatible value hash.
                    return controller::fingerprint(&(
                        window::ONLINE_POLICY_VERSION,
                        "value-contract",
                        self.joint_contract_hash(runtime)?,
                    ));
                }
                let continuation = self
                    .joint
                    .as_ref()
                    .and_then(|joint| joint.continuation.as_ref())
                    .ok_or(qvi::OUTSIDE_SUPPORT)?;
                match self.joint_index_cache.get() {
                    Some(index) => Ok(index.hash.clone()),
                    None => controller::fingerprint(continuation),
                }
            }
        }
    }
    pub fn value_terminal_time(&self) -> Result<f64> {
        match &self.value {
            ValueRepresentation::Dense(value) => value
                .slices
                .first()
                .map(|slice| slice.time)
                .ok_or_else(|| "missing terminal value slice".into()),
            ValueRepresentation::Joint => self
                .joint
                .as_ref()
                .map(|joint| joint.options.end)
                .ok_or_else(|| "joint runtime missing".into()),
        }
    }
    pub fn value_start(&self) -> Result<f64> {
        match &self.value {
            ValueRepresentation::Dense(value) => value
                .slices
                .last()
                .map(|slice| slice.time)
                .ok_or_else(|| "missing value slices".into()),
            ValueRepresentation::Joint => {
                let joint = self.joint.as_ref().ok_or("joint runtime missing")?;
                match (&joint.rooted_window, &joint.continuation) {
                    (Some(window), _) => Ok(window.seed.time),
                    (None, Some(continuation)) => Ok(continuation.full.start()),
                    (None, None) => Err(qvi::OUTSIDE_SUPPORT.into()),
                }
            }
        }
    }
    fn joint_observation_map(&self, runtime: &JointRuntime) -> JointObservationMap {
        let offset = self.model.hidden_states.saturating_sub(1);
        let mut direct_axes = Vec::new();
        let mut order_relative_axes = Vec::new();
        let mut quote_edges = Vec::new();
        let common_mark = self
            .binding
            .features
            .iter()
            .position(|f| matches!(f, Feature::MarkPrice));
        for (index, feature) in self.binding.features.iter().enumerate() {
            let axis = offset + index;
            match feature {
                Feature::SlotPrice { side, index } => {
                    order_relative_axes.push((axis, *side, *index));
                }
                Feature::QuoteEdge { side, rank } => {
                    let best = self.binding.features.iter().position(|feature| {
                        matches!(
                            (side, feature),
                            (1, Feature::BestBid) | (-1, Feature::BestAsk)
                        )
                    });
                    if let Some((mark, best)) = common_mark.zip(best) {
                        quote_edges.push(JointQuoteEdgeMap {
                            edge_axis: axis,
                            mark_axis: offset + mark,
                            best_price_axis: offset + best,
                            side: *side,
                            rank: *rank,
                            price_atoms_per_tick: runtime.price_atoms_per_tick,
                        });
                    } else {
                        // Legacy diagnostic feature shapes still use their
                        // explicit common-identity check. Production Mark
                        // bindings require BBO below in Artifact::validate.
                        order_relative_axes.push((axis, *side, *rank));
                    }
                }
                Feature::Reference
                | Feature::MarkPrice
                | Feature::MarkReceiptAge
                | Feature::BestBid
                | Feature::BestAsk
                | Feature::DepthImbalance { .. }
                | Feature::Time
                | Feature::MarketAge
                | Feature::CommandPrice { .. } => {
                    direct_axes.push(axis);
                }
                Feature::SlotUnfilledLots { .. }
                | Feature::OrderPrice { .. }
                | Feature::OrderUnfilledLots { .. } => {
                    // An order-id feature has no branch-independent rank map.
                    // It remains outside the finite observation partition until
                    // a causal binding proves its identity across branches.
                }
                Feature::IntentAge { .. }
                | Feature::Inventory
                | Feature::Cash
                | Feature::ObservedMemory { .. }
                | Feature::RemainingRequests
                | Feature::RiskBudget { .. } => {}
            }
        }
        JointObservationMap {
            source_axes: runtime.source_axes.clone(),
            clock_axes: self
                .binding
                .features
                .iter()
                .enumerate()
                .filter_map(|(i, feature)| {
                    matches!(
                        feature,
                        Feature::Time | Feature::MarketAge | Feature::MarkReceiptAge
                    )
                    .then_some(offset + i)
                })
                .collect(),
            direct_axes,
            order_relative_axes,
            quote_edges,
        }
    }

    pub(crate) fn joint_kernel<'a>(&'a self, runtime: &'a JointRuntime) -> JointKernel<'a> {
        JointKernel {
            model: &self.model,
            law: &runtime.law,
            propagation: &runtime.propagation,
            maximum_review_seconds: self.maximum_review_seconds,
            observation: self.joint_observation_map(runtime),
            mark_wealth: runtime.mark_wealth.as_ref(),
        }
    }
    /// Identity of the actual approved disposal g, distinct from a numerical
    /// graph/capacity/tolerance. Includes fixed T and selected execution and
    /// physical laws: changing only solver resources never changes consent.
    pub fn approved_exit_policy_identity(&self) -> Result<String> {
        let runtime = self.joint.as_ref().ok_or("joint runtime missing")?;
        let contract = self.validate_joint_exit_contract(runtime)?;
        let mut selected = Vec::with_capacity(contract.rules.len());
        for rule in &contract.rules {
            let mode = self
                .model
                .modes
                .get(rule.mode)
                .ok_or("exit policy mode missing")?;
            let catalog = runtime
                .law
                .catalog
                .get(rule.mode)
                .ok_or("exit policy catalog missing")?;
            let flow = mode.flows.iter().find(|flow| flow.id == rule.action_id);
            let impulse = mode
                .interventions
                .iter()
                .find(|action| action.id == rule.action_id);
            if flow.is_some() == impulse.is_some() {
                return Err("exit policy action absent or ambiguous".into());
            }
            let template = self.execution.as_ref().and_then(|execution| {
                execution.templates.iter().find(|template| {
                    template.mode == rule.mode && template.action_id == rule.action_id
                })
            });
            let physical: Vec<_> = runtime
                .law
                .events
                .iter()
                .filter(|event| event.mode == rule.mode && event.flow == rule.action_id)
                .collect();
            let observed: Vec<_> = runtime
                .law
                .other_events
                .iter()
                .filter(|event| event.mode == rule.mode && event.flow == rule.action_id)
                .collect();
            let intervention = runtime
                .law
                .interventions
                .iter()
                .find(|action| action.mode == rule.mode && action.action == rule.action_id);
            selected.push((
                rule,
                catalog,
                mode.resource_rank,
                flow,
                impulse,
                template,
                physical,
                observed,
                intervention,
            ));
        }
        // The mandate's g is a reference to this identity, not an input to
        // its own hash. All risk amounts, clock, units and limits remain bound.
        let mut risk_semantics = runtime.law.path_risk.clone();
        if let Some(risk) = &mut risk_semantics {
            risk.mandate.exit_policy = None;
        }
        controller::fingerprint(&(
            "approved-joint-exit-policy-v3",
            self.time_origin_ns,
            self.expires_ns,
            contract.dispose_until,
            // Tail enabled means g continues beyond Tg; solver settings do not.
            contract.tail.is_some(),
            selected,
            &runtime.law.catalog,
            (
                &runtime.law.delivery,
                &runtime.law.command_activations,
                &runtime.law.local_execution,
                &runtime.law.order_price_fields,
                &runtime.law.command_price_fields,
                &risk_semantics,
                &runtime.source_axes,
            ),
            runtime.law.lot_atoms,
            &runtime.mark_wealth,
            runtime.price_atoms_per_tick,
            &self.binding.features,
            &self.model.risk_budgets,
            &self.contract_hash,
        ))
    }
    fn joint_contract_hash(&self, runtime: &JointRuntime) -> Result<String> {
        controller::fingerprint(&(
            JOINT_CONTINUATION_ALGORITHM,
            self.time_origin_ns,
            self.expires_ns,
            self.joint_kernel(runtime).version()?,
            runtime.options.end,
            &runtime.exit,
            &self.execution,
            &self.binding,
            &self.baseline_action,
            &self.contract_hash,
            &self.action_evidence_summaries,
            &self.action_support,
        ))
    }
    fn validate_joint_exit_contract<'a>(
        &self,
        runtime: &'a JointRuntime,
    ) -> Result<&'a JointExitContract> {
        let contract = runtime
            .exit
            .as_ref()
            .ok_or("joint terminal exit contract missing")?;
        if !contract.dispose_until.is_finite()
            || contract.dispose_until < runtime.options.end
            || contract.options.end != contract.dispose_until
            || contract.options.maximum_states == 0
            || contract.options.maximum_actions == 0
            || contract.options.maximum_outcomes == 0
            || contract.options.maximum_depth == 0
        {
            return Err("invalid fixed terminal disposal horizon/capacity".into());
        }
        self.model_deadline_ns(contract.dispose_until)?;
        if contract.tail.as_ref().is_some_and(|tail| {
            tail.maximum_states == 0
                || tail.maximum_outcomes == 0
                || tail.maximum_iterations == 0
                || !tail.absolute_tolerance.is_finite()
                || tail.absolute_tolerance <= 0.0
        }) {
            return Err("invalid finite exit tail capacities/tolerance".into());
        }
        let mut modes = std::collections::BTreeSet::new();
        for rule in &contract.rules {
            if rule.mode >= self.model.modes.len()
                || rule.action_id.is_empty()
                || !modes.insert(rule.mode)
            {
                return Err("invalid or duplicate fixed exit policy mode".into());
            }
        }
        Ok(contract)
    }
    fn validate_joint_continuation(&self) -> Result<&JointContinuationIndex> {
        alpha::validate(self)
    }
    /// Build the same-K guarded policy family outside the hot path. Its
    /// observation operators cover arbitrary masses in each physical chart.
    #[cfg(feature = "offline-model-tools")]
    pub fn compile_joint_continuation(
        &self,
        time: f64,
        posterior: &JointPosterior,
    ) -> Result<JointContinuation> {
        alpha::compile(self, time, posterior)
    }

    /// Diagnostic report lookup only; never a future economic certificate.
    pub fn action_evidence_summary(
        &self,
        mode: usize,
        action_id: &str,
        at_ns: u64,
    ) -> Option<&ActionEvidenceSummary> {
        self.action_evidence_summaries.iter().find(|summary| {
            summary.mode == mode
                && summary.action_id == action_id
                && summary.valid_from_ns <= at_ns
                && at_ns < summary.valid_until_ns
        })
    }
    /// Bind the flat economic invariant to authoritative Core facts. A
    /// zero reported position alone is not enough (conditional orders,
    /// unnotified fills, terminal claims and unresolved intents can trade).
    /// Does not assert permission, future feed health or a completed stop.
    fn flat_safe_authority(&self, state: &EngineState, now_ns: u64) -> Result<Option<String>> {
        let (Some(health), Some(recovery), Some(algo_ns), Some(adapter)) = (
            state.health.as_ref(),
            state.recovery.as_ref(),
            state.venue_sweep.algo_checked_ns,
            state.adapter_binding.as_ref(),
        ) else {
            return Ok(None);
        };
        let mandate = &state.config.mandate;
        // A zero from before the last full reconciliation has no retained
        // linkage to this grant. Require a contemporaneous observation or
        // the causal watermark of the later account refresh that bound it.
        let algo_with_grant = (recovery.completed_ns..=health.observed_ns).contains(&algo_ns)
            && (health.observed_ns == recovery.completed_ns
                || state.source_receive_ns.get("recovery/account_refresh")
                    == Some(&health.observed_ns));
        let units = state.config.contract.units();
        if health.observed_ns > now_ns
            || now_ns >= health.valid_until_ns
            || now_ns >= health.private_valid_until_ns
            || now_ns >= health.transport_valid_until_ns
            || state.config.contract.identity.venue != "binance"
            || state.config.contract.identity.settlement_currency != "USDC"
            || recovery.completed_ns > health.observed_ns
            || !algo_with_grant
            || !state.source_sequences.contains_key("private/transport")
            || state.venue_sweep.open_algo_orders != Some(0)
            || !recovery.issues.is_empty()
            || !state.position_confirmed
            || health.reconciled_position != 0
            || state.ledger.position != 0
            || state.ledger.missing_fees() != 0
            || !state.authority_faults.is_empty()
            || !state.halted.is_empty()
            || !state.terminal_reports.is_empty()
            || state.orders.values().any(|o| {
                !o.order.terminal || o.order.pending != crate::orders::Pending::None
            })
            || state.commands.values().any(|intent| {
                !matches!(intent.status, CommandStatus::Confirmed | CommandStatus::Rejected
                    | CommandStatus::Abandoned)
            })
            || state.requests.budget.reservations.values().any(|reservation| {
                use crate::request_budget::{AttemptState, Purpose};
                reservation.purpose == Purpose::IncreaseRisk
                    && !matches!(reservation.state, AttemptState::Resolved | AttemptState::Abandoned)
            })
            || !self.model.identity.same_market_rules(&state.config.contract.identity)
            || self.joint.as_ref().is_none_or(|runtime| {
                runtime.law.lot_atoms != units.lot || runtime.price_atoms_per_tick != units.tick
            })
            || mandate.complete().is_err()
            || mandate.expires_ns != Some(self.expires_ns)
            || self.contract_hash.as_deref()
                != Some(controller::fingerprint(&state.config.contract)?.as_str())
        {
            return Ok(None);
        }
        let exit = self.approved_exit_policy_identity()?;
        if mandate.exit_policy.as_deref() != Some(exit.as_str()) {
            return Ok(None);
        }
        // Account/recovery evidence, approved T/g and real request identity
        // travel with the root record. No model headroom or refill assumption:
        // permitting every protection read/sweep cannot grow flat exposure.
        Ok(Some(controller::fingerprint(&(
            "reconciled-flat-no-new-risk-v1",
            state.sequence,
            now_ns,
            self.expires_ns,
            &exit,
            &state.config.contract.identity,
            mandate,
            adapter,
            health,
            recovery,
            &state.venue_sweep,
            state.ledger.cash_product_atoms,
            state.ledger.fee_residual(),
            &state.source_sequences,
            &state.authority_sources,
            &state.requests,
        ))?))
    }

    /// Read-only same-K/T/g certification from the current reconciled
    /// account and installed rooted-window state. Rooted decisions may use
    /// the result for a matching command-free held flow. Neither an
    /// unavailable result nor a verifier error authorizes risk.
    pub fn certify_rooted_online_bounds(
        &self,
        state: &EngineState,
        now_ns: u64,
    ) -> Result<std::result::Result<FlatOnlineBounds, OnlineBoundsUnavailable>> {
        window::certify_online_bounds(self, state, now_ns)
    }

    /// The old hash/50-50/past-loss qualification has been removed. Until a
    /// substantive common-domain future-economics verifier exists, a release
    /// containing any ordinary new-risk action cannot be execution-qualified.
    pub fn risk_actions_qualified(&self) -> Result<bool> {
        if let Some(qualified) = self.qualified_cache.get() {
            return Ok(*qualified);
        }
        let qualified = !self.can_add_risk()?;
        Ok(*self.qualified_cache.get_or_init(|| qualified))
    }
    /// The artifact's identity hash (without the ephemeral caches) and its
    /// model's version, computed once.
    pub fn identity(&self) -> Result<(String, String)> {
        if let Some(cached) = self.identity_cache.get() {
            return Ok(cached.clone());
        }
        // All caches are serde-skipped, so hashing the immutable artifact
        // directly preserves its wire identity without cloning its values.
        let computed = (
            controller::fingerprint(self)?,
            qvi::InformationModel::version(&self.model)?,
        );
        Ok(self.identity_cache.get_or_init(|| computed).clone())
    }
    /// Dense mathematics diagnostics use their feature observation rules.
    /// Production joint evidence goes through condition_joint_observation,
    /// where continuous and point dynamics advance within the same step.
    pub fn propagation_model(&self) -> &Model {
        self.propagation_cache.get_or_init(|| {
            let mut model = self.model.clone();
            let offset = model.hidden_states - 1;
            let rules = self.observation_rules();
            for mode in &mut model.modes {
                for flow in &mut mode.flows {
                    for (i, rule) in rules.iter().enumerate() {
                        if *rule == FeatureObservation::Conditioned {
                            // A factor no longer moves a conditioned axis
                            // (its value is read, not propagated).
                            for common in &mut flow.factors {
                                if let Some(u) = common.loadings.get_mut(offset + i) {
                                    *u = 0.0;
                                }
                            }
                        }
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
    /// Initialize only from a causally reconstructed state; this is not a
    /// migration of unresolved fills or an old posterior into a new law.
    pub fn joint_initialize(
        &self,
        state: &EngineState,
        information: &qvi::State,
        time: f64,
    ) -> Result<JointPosterior> {
        let runtime = self
            .joint
            .as_ref()
            .ok_or("joint runtime contract missing")?;
        if self.binding.mode_signatures.get(information.mode)
            != Some(&self.execution_signature(state)?)
        {
            return Err("joint initial mode differs from authoritative execution".into());
        }
        let order_keys = self
            .execution
            .as_ref()
            .ok_or("joint order posterior requires execution")?
            .joint_order_bindings(state, &self.binding.features)?;
        if let Some(window) = &runtime.rooted_window {
            return self.joint_initialize_rooted(
                runtime,
                window,
                state,
                information,
                &order_keys,
                time,
            );
        }
        let continuation = runtime.continuation.as_ref().ok_or(qvi::OUTSIDE_SUPPORT)?;
        if self.joint_index_cache.get().is_none() {
            return Err("joint continuation was not validated at installation".into());
        }
        // Initial posterior is part of the compiled release's causal input.
        // Replacing it by an independent prior could erase pending physical
        // fills and would immediately leave its certified support.
        let posterior = &continuation.initial;
        if posterior.time != time
            || controller::fingerprint(&self.model.known_projection(posterior)?)?
                != controller::fingerprint(information)?
            || posterior.known_order_keys != order_keys
        {
            return Err(qvi::OUTSIDE_SUPPORT.into());
        }
        self.model.validate_live_joint(&runtime.law, posterior)?;
        self.check_joint_value_support(posterior)?;
        Ok(posterior.clone())
    }
    /// Rooted-window initialization from the release's actual causal seed.
    /// At the seed's own clock and known state the seed itself is used. Later,
    /// a seed is carried to the current known projection only where it holds
    /// no hidden execution state: with no own order, unresolved command,
    /// pending notification or terminal claim in the seed or in the
    /// authoritative account, every branch is a pure Θ hypothesis whose
    /// physical coordinates are the known ones, so nothing hidden is erased
    /// and the Θ masses are the seed's prior (public data does not identify
    /// own-execution parameters). Any hidden execution state requires the
    /// seed's exact clock or the kernel's historical refilter
    /// (`Engine::replace_model_refiltered`), never a fresh prior.
    fn joint_initialize_rooted(
        &self,
        runtime: &JointRuntime,
        window: &RootedWindowContract,
        state: &EngineState,
        information: &qvi::State,
        order_keys: &[Option<super::belief_qvi::JointOrderBinding>],
        time: f64,
    ) -> Result<JointPosterior> {
        let seed = &window.seed;
        let exact = seed.time == time
            && controller::fingerprint(&self.model.known_projection(seed)?)?
                == controller::fingerprint(information)?
            && seed.known_order_keys == order_keys;
        let posterior = if exact {
            seed.clone()
        } else {
            let hidden_execution = seed.known_order_keys.iter().any(Option::is_some)
                || !seed.known_commands.is_empty()
                || !seed.terminal_claims.is_empty()
                || order_keys.iter().any(Option::is_some)
                || seed.branches.iter().any(|b| {
                    !b.pending.is_empty()
                        || !b.commands.is_empty()
                        || !b.command_effects.is_empty()
                        || b.order_keys.iter().any(Option::is_some)
                        || b.state.mode != seed.known_mode
                });
            // The delegated resource r is not taken from the seed: the
            // known projection carries the Engine's continuous_resources,
            // which ObservedPrior checks against the installation (§4.3).
            if hidden_execution || time < seed.time {
                return Err(qvi::OUTSIDE_SUPPORT.into());
            }
            let mut p = seed.clone();
            p.time = time;
            self.model.set_known_projection(&mut p, information)?;
            let prefix = self.model.hidden_states - 1;
            for branch in &mut p.branches {
                branch.state.mode = information.mode;
                let mut coordinates = information.coordinates.clone();
                coordinates[..prefix].copy_from_slice(&branch.state.coordinates[..prefix]);
                branch.state.coordinates = coordinates;
                let theta = branch.theta.clone();
                branch.set_theta(theta)?;
                // Physical resources come from the account now, never the
                // seed's: wealth, position and margin may all have moved.
                branch.path_risk = runtime
                    .law
                    .path_risk
                    .as_ref()
                    .map(|contract| account_path_risk(contract, state, time))
                    .transpose()?;
            }
            let known = self.model.known_projection(&p)?;
            self.model.set_known_projection(&mut p, &known)?;
            p
        };
        self.model.validate_live_joint(&runtime.law, &posterior)?;
        self.check_joint_value_support(&posterior)?;
        Ok(posterior)
    }
    /// The rooted-window contract against the immutable runtime: a positive
    /// window and capacities, a valid disposal g, and a live causal seed.
    fn validate_rooted_window(
        &self,
        runtime: &JointRuntime,
        window: &RootedWindowContract,
    ) -> Result<()> {
        if !window.seconds.is_finite()
            || window.seconds <= 0.0
            || window.options.maximum_states == 0
            || window.options.maximum_actions == 0
            || window.options.maximum_outcomes == 0
            || window.options.maximum_depth == 0
            || window
                .value_rate_upper
                .is_some_and(|u| !u.is_finite() || u < 0.0)
            || !window.minimum_review_seconds.is_finite()
            || window.minimum_review_seconds <= 0.0
            || window.minimum_review_seconds > self.maximum_review_seconds
            || !window.seed.time.is_finite()
            || window.seed.time >= runtime.options.end
        {
            return Err("invalid rooted window contract".into());
        }
        self.validate_joint_exit_contract(runtime)?;
        self.model.validate_live_joint(&runtime.law, &window.seed)?;
        qvi::SparseInformationModel::validate_state(
            &self.joint_kernel(runtime),
            window.seed.time,
            &window.seed,
        )
    }
    /// Exact reusable-domain validation at install, migration and recovery.
    /// This never consults an unrelated dense mesh or rebuilds a continuation.
    pub fn check_joint_value_support(&self, posterior: &JointPosterior) -> Result<()> {
        let runtime = self.joint.as_ref().ok_or("joint runtime missing")?;
        if runtime.rooted_window.is_some() {
            // Every live posterior the kernel accepts is a window root.
            self.model.validate_live_joint(&runtime.law, posterior)?;
            return qvi::SparseInformationModel::validate_state(
                &self.joint_kernel(runtime),
                posterior.time,
                posterior,
            );
        }
        let continuation = runtime.continuation.as_ref().ok_or(qvi::OUTSIDE_SUPPORT)?;
        let index = self
            .joint_index_cache
            .get()
            .ok_or("joint continuation was not validated at installation")?;
        self.model.validate_live_joint(&runtime.law, posterior)?;
        alpha::locate(self, runtime, continuation, index, posterior)?;
        Ok(())
    }
    /// Transport only local command changes actually committed by the Core.
    /// These changes carry no exchange-arrival likelihood and cannot assert
    /// that an attempted request has become physically effective.
    pub(crate) fn apply_local_execution(
        &self,
        state: &EngineState,
        posterior: &mut JointPosterior,
    ) -> Result<()> {
        use super::belief_qvi::JointCommandIdentity;
        let runtime = self
            .joint
            .as_ref()
            .ok_or("joint local execution contract missing")?;
        let initial_count = posterior.known_commands.len();
        for _ in 0..=initial_count {
            let catalog = runtime
                .law
                .catalog
                .get(posterior.known_mode)
                .ok_or("joint local execution mode absent")?;
            if catalog.commands.len() != posterior.known_commands.len() {
                return Err("joint local command dimensions disagree".into());
            }
            let mut change = None;
            for (command, known) in catalog.commands.iter().zip(&posterior.known_commands) {
                let JointCommandIdentity::Canonical(id) = known.identity else {
                    return Err("local command transition requires bound Core identity".into());
                };
                let actual = state
                    .commands
                    .get(&id)
                    .ok_or("local Core command disappeared")?;
                if command.status != actual.status {
                    change = Some((known.identity.clone(), actual.status.clone()));
                    break;
                }
            }
            let Some((identity, status)) = change else {
                if self.binding.mode_signatures.get(posterior.known_mode)
                    != Some(&self.execution_signature(state)?)
                {
                    return Err("local joint mode differs from canonical Core execution".into());
                }
                return Ok(());
            };
            *posterior =
                self.model
                    .joint_local_execution(&runtime.law, posterior, &identity, status)?;
        }
        Err("local command transport failed to converge".into())
    }
    /// A fresh reconciled snapshot can change the account anchor, but
    /// AccountHealth supplies only a conservative equity lower bound.
    /// Subtracting upward-rounded maintenance does not make it an upper
    /// bound: a nonpositive result cannot latch a definite margin hit.
    /// Invalidate the endpoint on the branches this snapshot would re-anchor;
    /// keep prior hits, history latches and previously observed path extrema.
    fn invalidate_unbounded_account_margin(
        &self,
        runtime: &JointRuntime,
        state: &EngineState,
        posterior: &mut JointPosterior,
    ) -> Result<()> {
        if runtime
            .law
            .path_risk
            .as_ref()
            .and_then(|c| c.isolated_margin.as_ref())
            .is_none()
        {
            return Ok(());
        }
        let Some(health) = state.health.as_ref() else {
            return Ok(());
        };
        if health.observed_ns != state.clock_ns
            || state.clock_ns > health.valid_until_ns
            || health.reconciled_position != state.ledger.position
        {
            return Ok(());
        }
        if health.position_equity.is_none() {
            return Err("isolated margin law on a cross-margined account".into());
        }
        for branch in &mut posterior.branches {
            if !branch.pending.is_empty() || !branch.commands.is_empty() {
                continue;
            }
            let lots = runtime
                .law
                .catalog
                .get(branch.state.mode)
                .ok_or("joint branch mode outside the catalog")?
                .inventory_lots;
            let quantity = lots
                .checked_mul(runtime.law.lot_atoms)
                .ok_or("joint quantity overflow")?;
            if quantity == health.reconciled_position
                && let Some(risk) = branch.path_risk.as_mut()
                && risk.quantity_atoms == quantity
            {
                risk.margin_buffer = None;
                risk.boundary_unknown = true;
            }
        }
        Ok(())
    }
    /// One joint evidence update: continuous evolution, point survival or
    /// receipt, and the source-specific endpoint projection.
    pub(crate) fn condition_joint_observation(
        &self,
        state: &EngineState,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        known_mode: usize,
        observed: &[(usize, f64)],
    ) -> Result<super::belief_qvi::JointTransition> {
        let runtime = self
            .joint
            .as_ref()
            .ok_or("joint runtime contract missing")?;
        self.joint_kernel(runtime)
            .condition_canonical_received_with_projection(
                prior,
                flow,
                observation,
                self.time_origin_ns,
                known_mode,
                observed,
                |posterior| {
                    self.apply_local_execution(state, posterior)?;
                    self.execution
                        .as_ref()
                        .ok_or("joint observation lacks execution catalog")?
                        .bind_joint_execution(state, &self.binding.features, posterior)?;
                    self.invalidate_unbounded_account_margin(runtime, state, posterior)?;
                    let source = match observation {
                        JointObservation::Public { label, .. } => Some(format!("public:{label}")),
                        JointObservation::Other { label, .. } => Some(format!("other:{}", label.split_once("=>").map_or(label.as_str(), |(base, _)| base))),
                        // These source packets carry their own explicit market payload.
                        // Their arrival/measurement law needs separate qualification.
                        JointObservation::Side { .. } => None,
                        JointObservation::Private { .. } | JointObservation::Reconciliation { .. }
                        | JointObservation::NoMessage { .. } => Some("silent".into()),
                    };
                    if let Some(source) = source {
                        let expected = self.joint_observation_map(runtime)
                            .axes_for_source(&self.model, posterior, &source)?;
                        let actual: std::collections::BTreeSet<_> = observed.iter().map(|(axis, _)| *axis).collect();
                        if actual.len() != observed.len()
                            || actual != expected.into_iter().collect()
                        {
                            return Err("received source payload differs from the joint observation contract".into());
                        }
                    }
                    Ok(())
                },
            )
    }
    /// Extract only coordinates made available by this source receipt. This
    /// function reads canonical facts without modifying the joint posterior;
    /// private/silent batches do not observe stale public snapshots.
    pub(crate) fn received_joint_coordinates(
        &self,
        state: &EngineState,
        delivered: &Delivered,
        observation: &JointObservation,
    ) -> Result<Vec<(usize, f64)>> {
        if delivered.time != self.model_time(delivered.received_ns)?
            || observation.receive_ns() != delivered.received_ns
            || self.binding.observation.len() != self.binding.features.len()
        {
            return Err("joint feature observation contract or clock mismatch".into());
        }
        let receipt = observation.receive_ns();
        let source = observation
            .identity()
            .map(|identity| identity.source.as_str());
        let public_receipt = matches!(
            observation,
            JointObservation::Side { .. } | JointObservation::Public { .. }
        );
        let mark_received = public_receipt
            && source.is_some_and(|source| source.ends_with("/public/markPrice"))
            && state
                .official_mark
                .as_ref()
                .is_some_and(|mark| mark.receive_ns == receipt);
        let reference_received = mark_received
            && state
                .reference_price
                .as_ref()
                .is_some_and(|price| price.receive_ns == receipt);
        let depth_received = public_receipt
            && source.is_some_and(|source| source.ends_with("/public/depth"))
            && state.book.receive_ns == receipt;
        let offset = self
            .model
            .hidden_states
            .checked_sub(1)
            .ok_or("empty joint posterior support")?;
        let mut observed = Vec::new();
        let common_mark = self
            .binding
            .features
            .iter()
            .any(|f| matches!(f, Feature::MarkPrice));
        // Read only selected source facts. A private receipt does not require
        // an otherwise absent mark/book just to integrate the latent process.
        for (i, feature) in self.binding.features.iter().enumerate() {
            let received = match feature {
                Feature::Reference => reference_received,
                Feature::MarkPrice | Feature::MarkReceiptAge => mark_received,
                Feature::QuoteEdge { .. } => mark_received && !common_mark,
                Feature::BestBid
                | Feature::BestAsk
                | Feature::DepthImbalance { .. }
                | Feature::MarketAge => depth_received,
                _ => false,
            };
            if received {
                if let Some(value) =
                    observed_values(std::slice::from_ref(feature), state, delivered)?[0]
                {
                    observed.push((offset + i, value));
                }
            }
        }
        Ok(observed)
    }
    /// A known-state carrier for canonical execution matching. Physical
    /// inventory, wealth and resources remain in the joint branches and are
    /// never averaged into this projection for Bellman or risk evaluation.
    pub fn joint_projection(
        &self,
        state: &EngineState,
        posterior: &JointPosterior,
        delivered: &Delivered,
    ) -> Result<qvi::State> {
        let runtime = self
            .joint
            .as_ref()
            .ok_or("joint runtime contract missing")?;
        self.model.validate_joint(&runtime.law, posterior)?;
        if posterior.time != delivered.time {
            return Err("joint posterior has not consumed current evidence".into());
        }
        let mut projection = self.model.known_projection(posterior)?;
        let signature = self.execution_signature(state)?;
        projection.mode = self
            .binding
            .mode_signatures
            .iter()
            .position(|s| s == &signature)
            .ok_or("known execution state outside joint catalog")?;
        let offset = self
            .model
            .hidden_states
            .checked_sub(1)
            .ok_or("empty joint posterior support")?;
        if projection.coordinates.len() != self.model.dimension
            || self.binding.features.len()
                != self
                    .model
                    .dimension
                    .checked_sub(offset)
                    .ok_or("invalid joint model dimension")?
        {
            return Err("joint known projection dimension mismatch".into());
        }
        for (i, observed) in self.observed(state, delivered)?.into_iter().enumerate() {
            if let Some(value) = observed {
                if !value.is_finite() {
                    return Err("nonfinite canonical joint projection".into());
                }
                projection.coordinates[offset + i] = value;
            }
        }
        Ok(projection)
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
        if self.joint.is_some() {
            let posterior = state
                .continuous_joint
                .as_ref()
                .ok_or("joint posterior is not initialized from causal evidence")?;
            return self.joint_projection(state, posterior, delivered);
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
    /// Required explicit observation rules for every bound feature.
    pub fn observation_rules(&self) -> &[FeatureObservation] {
        &self.binding.observation
    }
    /// Current canonical value of every bound feature; None for latent resources.
    /// The exporter retains this context separately and masks each packet's
    /// actual measurements so cached source values are not scored again.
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
            self.observation_rules(),
            information,
            &self.observed(state, delivered)?,
        )
    }
    pub fn check_received(
        &self,
        state: &EngineState,
        information: &qvi::State,
        delivered: &Delivered,
    ) -> Result<()> {
        if information.mode >= self.model.modes.len()
            || information.coordinates.len() != self.model.dimension
            || information.coordinates.iter().any(|x| !x.is_finite())
        {
            return Err("invalid received information projection".into());
        }
        if self.joint.is_none() {
            self.model.probabilities(information)?;
        }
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
        self.propose_inner(state, delivered, now_ns, false, true)
    }
    /// Compute the exact live-account candidate and its action certificate
    /// without authorizing or applying it. Callers may journal a refused
    /// assessment for status/runlog, but must use [`Artifact::propose`]
    /// before committing any command.
    pub fn assess(
        &self,
        state: &EngineState,
        delivered: &Delivered,
        now_ns: u64,
    ) -> Result<Proposal> {
        self.propose_inner(state, delivered, now_ns, false, false)
    }
    /// Evaluate the same released QVI policy for public-data observation.
    /// This yields a diagnostic proposal only; callers must not prepare or
    /// apply its plan. Account synchronization is absent by design in this
    /// mode, while model error and risk-budget admission remain in force.
    pub fn propose_observation(
        &self,
        state: &EngineState,
        delivered: &Delivered,
        now_ns: u64,
    ) -> Result<Proposal> {
        self.propose_inner(state, delivered, now_ns, true, false)
    }
    fn propose_inner(
        &self,
        state: &EngineState,
        delivered: &Delivered,
        now_ns: u64,
        observation_only: bool,
        enforce_readiness: bool,
    ) -> Result<Proposal> {
        state.check_model_available()?;
        if now_ns >= self.expires_ns
            || delivered.received_ns != now_ns
            || self.model_time(now_ns)? != delivered.time
        {
            return Err("expired continuous policy or clock mismatch".into());
        }
        let information = self.information_state(state, delivered)?;
        // Artifact identity excludes ephemeral identity and propagation
        // memoization; model semantics remain immutable.
        let (artifact_hash, version) = self.identity()?;
        let model = Versioned {
            model: &self.model,
            version: &version,
        };
        let increases_risk = |id: &str| -> Result<bool> {
            Ok(Self::adds_risk(&self.plan_for(
                information.mode,
                id,
                &information,
                state,
            )?))
        };
        let (decision, joint_solution_hash) = if let Some(joint) = &self.joint {
            let posterior = state
                .continuous_joint
                .as_ref()
                .ok_or("joint posterior is not initialized from causal evidence")?;
            let (decision, hash) = self.joint_decision(
                state,
                &information,
                posterior,
                joint,
                delivered.time,
                now_ns,
            )?;
            (decision, Some(hash))
        } else {
            // Before a fixed-T window: decide at its start with the certified
            // long-run rate penalty on every gate margin (`FarHorizon`).
            let window_start = self
                .dense_value()?
                .slices
                .last()
                .ok_or("empty QVI value")?
                .time;
            let (value_time, far_penalty, ranking_margin) = match &self.far_horizon {
                // Before the window: no new risk (an infinite gate penalty),
                // and rankings only where identified (see `FarHorizon`).
                far if delivered.time < window_start => {
                    let m = window_start - delivered.time;
                    let homogeneous = self.model.time_homogeneous();
                    (
                        window_start,
                        f64::INFINITY,
                        match far {
                            Some(far) if homogeneous => [far.value, far.restricted, far.gated]
                                .map(|bounds| m * FarHorizon::ranking_rate(bounds)),
                            _ => [f64::INFINITY; 3],
                        },
                    )
                }
                _ => (delivered.time, 0.0, [0.0; 3]),
            };
            let mut decision = self.dense_value()?.decide(
                &model,
                value_time,
                &information,
                self.maximum_review_seconds,
                &self.gate(
                    &increases_risk,
                    self.residual_remaining(state.residual_ledger.as_ref()),
                    far_penalty,
                    ranking_margin,
                ),
            )?;
            if value_time != delivered.time {
                // Back onto the kernel clock: the review is the same span after
                // the decision.
                decision.next_review = delivered.time + (decision.next_review - value_time);
                decision.time = delivered.time;
                if decision.next_review <= delivered.time {
                    return Err(
                        "fixed-T pre-window review does not advance the kernel clock".into(),
                    );
                }
            }
            (decision, None)
        };
        // Rebuild the selected plan and apply the same final admission checks
        // for every decision.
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
            && !observation_only
            && !state
                .official_mark
                .as_ref()
                .zip(state.health.as_ref())
                .is_some_and(|(m, h)| m.price_atoms == h.mark_price)
        {
            return Err("model mark and account risk valuation are not synchronized".into());
        }
        let account_version = if observation_only {
            state
                .health
                .as_ref()
                .map_or(0, |health| health.facts_version)
        } else {
            state
                .health
                .as_ref()
                .ok_or("account reconciliation missing")?
                .facts_version
        };
        let mut readiness = self.readiness(
            state,
            &information,
            &decision,
            &plan,
            &artifact_hash,
            now_ns,
            observation_only,
        )?;
        if let Some(hash) = joint_solution_hash {
            readiness.value_hash = hash;
            readiness.posterior_hash = controller::fingerprint(
                state
                    .continuous_joint
                    .as_ref()
                    .ok_or("joint posterior disappeared")?,
            )?;
            if decision.unidentified {
                readiness.value = ReadinessConclusion::Unknown {
                    reason: format!(
                        "joint value qualification is unknown: {}",
                        self.decision_value_errors(&decision.error_report)
                            .join(", ")
                    ),
                };
            }
        }
        if enforce_readiness && !observation_only && !readiness.admits_send() {
            return Err(format!(
                "action readiness refused the candidate: {}",
                readiness.refusal()
            ));
        }
        Ok(Proposal {
            replay_version: PROPOSAL_REPLAY_VERSION,
            identity: self.model.identity.clone(),
            artifact_hash,
            engine_sequence: state.sequence,
            information_sequence: state.sequence,
            account_version,
            now_ns,
            expires_ns: self.expires_ns,
            decision,
            plan,
            readiness,
        })
    }
    /// Both evaluations maximize once per observable joint posterior. The
    /// restricted continuation obeys the same no-new-risk constraint at every
    /// future node, not merely at the root or independently in hidden modes.
    fn joint_decision(
        &self,
        state: &EngineState,
        information: &qvi::State,
        posterior: &JointPosterior,
        runtime: &JointRuntime,
        time: f64,
        now_ns: u64,
    ) -> Result<(qvi::Decision, String)> {
        if runtime.options.end != self.model_time(self.expires_ns)?
            || time >= runtime.options.end
            || posterior.time != time
        {
            return Err("joint Bellman state violates fixed absolute T".into());
        }
        if let Some(window) = &runtime.rooted_window {
            return window::decision(
                self,
                state,
                information,
                posterior,
                runtime,
                window,
                time,
                now_ns,
            );
        }
        let continuation = runtime.continuation.as_ref().ok_or(qvi::OUTSIDE_SUPPORT)?;
        let index = self
            .joint_index_cache
            .get()
            .ok_or("joint continuation was not validated at installation")?;
        let (unconstrained, safe, root) =
            alpha::evaluate(self, runtime, continuation, index, posterior)?;
        // These are conditional joint operator/exit errors, never dense
        // mesh errors. The current JointKernel deliberately returns None:
        // finite-graph Bellman validation does not establish its continuous
        // transport, statistical, omitted-action or executable-exit bounds.
        // A finite numerical error is not a total production admission error.
        // Readiness separately refuses the unimplemented continuous-domain,
        // statistical/scope and executable-exit guarantees.
        let unidentified = self.has_unknown_value_error()
            || unconstrained.error.is_none()
            || safe.error.is_none()
            || root.error.is_none();
        let mut eligible = Vec::new();
        for action in &root.actions {
            if !self.adds_risk_offline(posterior.known_mode, &action.id)?
                || action
                    .lower
                    .zip(safe.upper)
                    .is_some_and(|(lower, upper)| lower > upper)
            {
                eligible.push(action);
            }
        }
        let selectable_keys: std::collections::BTreeSet<_> =
            eligible.iter().map(|action| action.key.as_str()).collect();
        let chosen = eligible
            .into_iter()
            .max_by(|a, b| {
                a.value
                    .total_cmp(&b.value)
                    .then_with(|| {
                        (a.id == self.baseline_action).cmp(&(b.id == self.baseline_action))
                    })
                    .then_with(|| b.id.cmp(&a.id))
            })
            .ok_or("no legal joint action with an implementable continuation")?;
        let mode = self
            .model
            .modes
            .get(information.mode)
            .ok_or("known joint mode missing")?;
        let choice = if mode.flows.iter().any(|flow| flow.id == chosen.id) {
            qvi::Choice::Wait(chosen.id.clone())
        } else if mode
            .interventions
            .iter()
            .any(|action| action.id == chosen.id)
        {
            qvi::Choice::Intervene(chosen.id.clone())
        } else {
            return Err("joint chosen action absent from known execution mode".into());
        };
        let plan = self.plan_for(information.mode, &chosen.id, information, state)?;
        if Self::adds_risk(&plan) != self.adds_risk_offline(posterior.known_mode, &chosen.id)? {
            return Err("joint action risk differs from its executable command".into());
        }
        let continuation_value = root
            .actions
            .iter()
            .filter(|action| mode.flows.iter().any(|flow| flow.id == action.id))
            .map(|action| action.value)
            .max_by(f64::total_cmp)
            .unwrap_or(chosen.value);
        let rounded_advantage = chosen.value - safe.value;
        let advantage = (chosen.id != self.baseline_action).then_some(rounded_advantage);
        let epsilon_a = match (chosen.lower, chosen.upper, safe.lower, safe.upper) {
            (Some(chosen_lower), Some(chosen_upper), Some(safe_lower), Some(safe_upper)) => {
                use qvi::cell_enclosure::Interval;
                let exact_difference = Interval {
                    lower: chosen_lower,
                    upper: chosen_upper,
                }
                .sub(Interval {
                    lower: safe_lower,
                    upper: safe_upper,
                })?;
                let distance = Interval::point(rounded_advantage).sub(exact_difference)?;
                Some(distance.lower.abs().max(distance.upper.abs()))
            }
            _ => None,
        };
        if advantage.is_some_and(|v| !v.is_finite()) || epsilon_a.is_some_and(|v| !v.is_finite()) {
            return Err("joint paired action bound overflow".into());
        }
        let next_review = time
            + self
                .joint_kernel(runtime)
                .review_duration(posterior, runtime.options.end - time)?;
        if !next_review.is_finite() || next_review <= time {
            return Err("joint review does not advance physical time".into());
        }
        let hash = index.hash.clone();
        let error_report = qvi::DecisionErrorReport::from_bounds(
            qvi::DecisionContinuation::JointGated,
            root.actions.iter().map(|action| qvi::DecisionCandidateBound {
                key: action.key.clone(),
                estimate: Some(action.value),
                upper: action.upper,
                selectable: selectable_keys.contains(action.key.as_str()),
            }).collect(),
            Some(chosen.key.clone()),
            chosen.lower,
            vec![
                "current exact joint chart and its admissible gated action evaluations only; finite coefficient bounds do not certify continuous t/X/b/r".into(),
                "supplied price offsets, quantities, levels and management combinations have no verified full lawful-action cover or omitted-action Q upper bound".into(),
                "review durations come from the numerical schedule; other lawful review times remain outside the evaluated scope".into(),
                "unsupported chart states or successors fail evaluation; excluded legal actions and future policy restrictions have no scope-loss bound".into(),
            ],
        )?;
        Ok((
            qvi::Decision {
                time,
                state: information.clone(),
                choice,
                value: chosen.value,
                continuation_value,
                next_review,
                advantage,
                epsilon_a,
                error_report,
                residual: None,
                unidentified,
            },
            hash,
        ))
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
    /// The release's decision gate (what `propose` decides with): the
    /// baseline action, the value budget total and the restricted value
    /// with its budget total.
    pub fn gate<'a>(
        &'a self,
        increases_risk: &'a dyn Fn(&str) -> Result<bool>,
        residual_remaining: Option<f64>,
        far_penalty: f64,
        ranking_margin: [f64; 3],
    ) -> qvi::Gate<'a> {
        let value_bound = self
            .dense_value()
            .ok()
            .and_then(|value| value.error.total());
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
            residual_remaining,
            far_penalty,
            ranking_margin,
        }
    }
    /// What is left of the session residual budget D = B_V + B_W for this
    /// artifact's authorization, after the residuals the kernel's ledger
    /// has charged (`State::residual_ledger`). A ledger of another
    /// authorization (another expiry T) does not apply; a model switch
    /// under the same T keeps the charges. None when D is unknown.
    pub fn residual_remaining(&self, ledger: Option<&ResidualLedger>) -> Option<f64> {
        let budget = self.gated_bound()?;
        let consumed = ledger
            .filter(|ledger| ledger.expires_ns == self.expires_ns)
            .map_or(0.0, |ledger| ledger.consumed);
        Some(budget - consumed)
    }
    /// B_V + B_W, the gate bound, when both budgets are known.
    fn gated_bound(&self) -> Option<f64> {
        let w = self.restricted_value.as_ref()?.error.total()?;
        let paired = self.dense_value().ok()?.error.total()? + w;
        paired.is_finite().then_some(paired)
    }
    /// The gated value Û (`qvi::Gated`) for the current budgets, solved on
    /// the released mesh with `options` (its own error budget B_U unknown
    /// until estimated, and the gate admits no new risk until it is). `None`
    /// when either budget is unknown or there is no restricted value: the
    /// gate then admits no new risk.
    #[cfg(feature = "offline-model-tools")]
    pub fn solve_gated(&self, options: &qvi::Options) -> Result<Option<GatedValue>> {
        let (Some(bound), Some(restricted)) = (self.gated_bound(), &self.restricted_value) else {
            return Ok(None);
        };
        let risk = |state: &qvi::State, id: &str| self.adds_risk_offline(state.mode, id);
        let model = qvi::Gated::new(
            &self.model,
            self.dense_value()?,
            restricted,
            bound,
            self.maximum_review_seconds,
            &self.baseline_action,
            &risk,
        )?;
        Ok(Some(GatedValue {
            admission_bound: bound,
            value: qvi::solve(&model, &self.dense_value()?.domain, options, None)?,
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
    #[cfg(feature = "offline-model-tools")]
    pub fn solve_restricted(&self, options: &qvi::Options) -> Result<qvi::ValueFunction> {
        let admits = |state: &qvi::State, id: &str| Ok(!self.adds_risk_offline(state.mode, id)?);
        // Use the released model's exact absolute slice times, as-is.
        let fixed_times: Vec<f64> = self.dense_value()?.slices.iter().map(|s| s.time).collect();
        qvi::solve(
            &qvi::Restricted {
                model: &self.model,
                admits: &admits,
            },
            &self.dense_value()?.domain,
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
    fn readiness(
        &self,
        state: &EngineState,
        information: &qvi::State,
        decision: &qvi::Decision,
        plan: &Plan,
        artifact_hash: &str,
        now_ns: u64,
        observation_only: bool,
    ) -> Result<ReadinessCertificate> {
        let risk_increasing = Self::adds_risk(plan);
        let selected = match &decision.choice {
            qvi::Choice::Wait(id) | qvi::Choice::Intervene(id) => id.as_str(),
            qvi::Choice::Boundary | qvi::Choice::Terminal => "terminal",
        };
        let observation = if state.public_sources.values().any(|s| s.identified_gap()) {
            ReadinessConclusion::Blocked {
                reason: "identified public history gap".into(),
            }
        } else if !state.authority_faults.is_empty() {
            ReadinessConclusion::Blocked {
                reason: "rule or server-clock authority conflict".into(),
            }
        } else if risk_increasing
            && ["/fapi/v1/exchangeInfo", "/fapi/v1/time"]
                .iter()
                .any(|source| !state.authority_sources.contains_key(*source))
        {
            ReadinessConclusion::Unknown {
                reason: "rules or server-clock evidence missing".into(),
            }
        } else {
            ReadinessConclusion::Ready
        };
        let posterior_prefix = self.model.hidden_states - 1;
        let hypothesis_memory_valid = self.model.hypotheses.iter().all(|hypothesis| {
            hypothesis.memory_axes.iter().all(|axis| {
                axis.checked_sub(posterior_prefix)
                    .and_then(|feature| self.binding.features.get(feature))
                    .is_some_and(|feature| matches!(feature, Feature::ObservedMemory { .. }))
            })
        });
        let filtered_current = state.continuous_sources.as_ref().is_some_and(|filtered| {
            filtered.source_sequences == state.source_sequences
                && filtered.public_sources == state.public_sources
        });
        let belief = if matches!(&self.value, ValueRepresentation::Dense(_)) {
            ReadinessConclusion::Unknown {
                reason: "dense value is a mathematical diagnostic without the complete joint observable posterior".into(),
            }
        } else if state.model_fault.is_some() || state.model_unavailable.is_some() {
            ReadinessConclusion::Blocked {
                reason: "model is faulted or unavailable".into(),
            }
        } else if !self.model.joint_parameter_belief_ready() || !hypothesis_memory_valid {
            ReadinessConclusion::Unknown {
                reason: "joint b(Z,Theta) support or per-hypothesis memory is not identified"
                    .into(),
            }
        } else if !filtered_current || state.continuous_flow.is_none() {
            ReadinessConclusion::Unknown {
                reason: "posterior has not consumed the current causal watermarks".into(),
            }
        } else {
            ReadinessConclusion::Ready
        };
        let terminal_time = if let Some(joint) = &self.joint {
            joint.options.end
        } else {
            self.dense_value()?
                .slices
                .first()
                .ok_or("missing terminal value slice")?
                .time
        };
        let terminal_matches_expiry = terminal_time == self.model_time(self.expires_ns)?;
        let unknown_value_errors = self.decision_value_errors(&decision.error_report);
        let excluded = if self.joint.is_some() {
            0
        } else {
            self.dense_value()?.off_mesh_exclusions.saturating_add(
                self.gated_value
                    .as_ref()
                    .map_or(0, |gated| gated.value.off_mesh_exclusions),
            )
        };
        let now = self.model_time(now_ns)?;
        let before_window = self.joint.is_none()
            && self
                .dense_value()?
                .slices
                .last()
                .is_some_and(|slice| now < slice.time);
        let value = if risk_increasing && matches!(&self.value, ValueRepresentation::Dense(_)) {
            ReadinessConclusion::Blocked {
                reason: "ordinary new risk requires the joint production value representation; dense values are mathematical diagnostics only".into(),
            }
        } else if risk_increasing && before_window {
            ReadinessConclusion::Blocked {
                reason: "new risk before the value window is unsupported: no per-action Q \
                         certificate for t < start (#130)"
                    .into(),
            }
        } else if risk_increasing && !terminal_matches_expiry {
            ReadinessConclusion::Unknown {
                reason: "released terminal T and authorization expiry are not identical".into(),
            }
        } else if risk_increasing && excluded > 0 {
            ReadinessConclusion::Unknown {
                reason: format!(
                    "action-domain gap: {excluded} interventions were left out of the value off the mesh, with no value bound"
                ),
            }
        } else if (self.joint.is_some() || risk_increasing) && !unknown_value_errors.is_empty() {
            ReadinessConclusion::Unknown {
                reason: format!(
                    "value qualification is unknown: {}",
                    unknown_value_errors.join(", ")
                ),
            }
        } else if risk_increasing && self.model.risk_budgets.is_empty() {
            ReadinessConclusion::Unknown {
                reason: "path-risk resources are absent from the same value problem".into(),
            }
        } else {
            ReadinessConclusion::Ready
        };
        let structured = self.execution.as_ref().is_some_and(|execution| {
            execution
                .catalog
                .as_ref()
                .is_some_and(|catalog| catalog.structured())
                && execution.templates.iter().any(|template| {
                    template.mode == information.mode && template.action_id == selected
                })
        });
        let action = if risk_increasing
            && self
                .joint
                .as_ref()
                .is_some_and(|joint| joint.rooted_window.is_some())
        {
            // Independent of the window's candidate ranking and the release's
            // statistical qualification: the plan reconstructed for commit
            // cannot add risk under an unbound online continuation.
            ReadinessConclusion::Blocked {
                reason: window::UNBOUND_ONLINE_CONTINUATION.into(),
            }
        } else if risk_increasing && !self.risk_actions_qualified()? {
            ReadinessConclusion::Blocked {
                reason: "diagnostic release: its continuation value counts risk actions without real own-order qualification, so it admits no new risk".into(),
            }
        } else if risk_increasing && !structured {
            ReadinessConclusion::Unknown {
                reason: "candidate lacks calibrated multi-slot execution/FSM support".into(),
            }
        } else {
            ReadinessConclusion::Ready
        };
        let authorized = if observation_only {
            ReadinessConclusion::Unknown {
                reason: "observation-only evaluation has no send authorization".into(),
            }
        } else if risk_increasing
            && state
                .config
                .contract
                .fee_schedule
                .as_ref()
                .is_none_or(|fee| !fee.eligible || fee.maker_fee_millibp != 0)
        {
            ReadinessConclusion::Blocked {
                reason: "actual account Maker fee is not an eligible exact zero".into(),
            }
        } else if risk_increasing && !state.requests.budget.ready {
            ReadinessConclusion::Blocked {
                reason: "persistent request budget is not ready".into(),
            }
        } else if let Err(reason) = state.preview_plan(plan, now_ns, self.expires_ns) {
            ReadinessConclusion::Blocked { reason }
        } else if plan.commands.is_empty()
            && let Err(reason) = state.check_risk(now_ns)
        {
            // Waiting keeps every live, pending and unknown order: their
            // common reachable exposure must stay inside the contract.
            ReadinessConclusion::Blocked {
                reason: format!(
                    "keeping the current orders is outside the hard risk contract ({reason}); protective action required"
                ),
            }
        } else {
            ReadinessConclusion::Ready
        };
        Ok(ReadinessCertificate {
            artifact_hash: artifact_hash.to_owned(),
            value_hash: self.value_hash()?,
            posterior_hash: controller::fingerprint(information)?,
            fact_watermark_hash: controller::fingerprint(&(
                &state.source_sequences,
                &state.public_sources,
                &state.continuous_sources,
            ))?,
            execution_hash: mode_signature(state)?,
            resource_hash: controller::fingerprint(&(
                &state.continuous_resources,
                state.safety.consumed_loss,
                state.safety.consumed_experiment,
                state.ledger.position,
                state.ledger.cash_product_atoms,
            ))?,
            candidate_hash: controller::fingerprint(&(&decision.choice, plan))?,
            terminal_hash: controller::fingerprint(&(artifact_hash, terminal_time))?,
            authorization_hash: controller::fingerprint(&(
                &state.config.contract,
                &state.config.mandate,
                state.health.as_ref().map(|h| h.facts_version),
                state.requests.budget.version,
            ))?,
            checked_ns: now_ns,
            expires_ns: self.expires_ns,
            risk_increasing,
            observation,
            belief,
            value,
            action,
            authorized,
        })
    }
    pub fn unknown_value_errors(&self) -> Vec<&'static str> {
        if let Some(joint) = &self.joint {
            if let Some(window) = &joint.rooted_window {
                // The window is solved from the live state, so arbitrary
                // t/X/b/r is in scope; what remains open is listed here.
                // This concerns the candidate and its continuation's
                // statistical support. Global action optimality is reported
                // independently and is not an admission requirement.
                let mut missing = vec!["joint_statistical_scope"];
                // With a path contract every branch carries its physical
                // resources and the window gate checks them; liquidation
                // after a margin crossing, ADL and the delayed, failed and
                // unnotified exit branches after T are not yet closed.
                if joint.law.path_risk.is_none() {
                    missing.push("joint_path_risk");
                }
                missing.push("joint_adl_and_exit_branches");
                if window.value_rate_upper.is_none() && self.continuation_bound().is_err() {
                    missing.push("joint_window_continuation_rate");
                }
                // The coarsest certified cover (§15) bounds every root action
                // whenever the continuation bound is certified.
                if self.continuation_bound().is_err() {
                    missing.push("joint_finite_operator_error");
                }
                return missing;
            }
            joint_value_qualification_gaps(
                joint.continuation.as_ref(),
                self.joint_index_cache.get(),
            )
        } else {
            match self.dense_value() {
                Ok(value) => value.error.unknown_terms(),
                Err(_) => vec!["value_representation"],
            }
        }
    }
    fn decision_value_errors(&self, report: &qvi::DecisionErrorReport) -> Vec<&'static str> {
        self.value_errors_for_policy(report.safe_policy_advantage.is_some())
    }

    fn value_errors_for_policy(&self, certified_policy: bool) -> Vec<&'static str> {
        let mut missing = self.unknown_value_errors();
        if certified_policy
            && self
                .joint
                .as_ref()
                .is_some_and(|runtime| runtime.rooted_window.is_some())
        {
            // The rooted candidate already has its own bound and a resolved
            // path. Missing all-template errors cannot veto that proof.
            missing.retain(|error| {
                !matches!(
                    *error,
                    "joint_window_continuation_rate" | "joint_finite_operator_error"
                )
            });
        }
        missing
    }

    pub fn has_unknown_value_error(&self) -> bool {
        !self.unknown_value_errors().is_empty()
    }
    pub fn validate(&self) -> Result<()> {
        self.model_time(self.expires_ns)?;
        match (&self.value, &self.joint) {
            (ValueRepresentation::Dense(_), None) => {}
            (ValueRepresentation::Joint, Some(_))
                if self.restricted_value.is_none()
                    && self.gated_value.is_none()
                    && self.far_horizon.is_none() => {}
            _ => {
                return Err(
                    "value representation and joint/dense continuation contract mismatch".into(),
                );
            }
        }
        self.model.validate()?;
        if !self.maximum_review_seconds.is_finite() || self.maximum_review_seconds <= 0.0 {
            return Err("invalid continuous review contract".into());
        }
        if self.binding.observation.iter().any(|rule| matches!(rule,
            FeatureObservation::Predicted { tolerance } if !tolerance.is_finite() || *tolerance < 0.0
        )) {
            return Err("invalid feature prediction tolerance".into());
        }
        if let Some(joint) = &self.joint {
            if !(1..=9_007_199_254_740_991).contains(&joint.price_atoms_per_tick) {
                return Err("joint tick unit is not an exact positive price-atom integer".into());
            }
            let has_mark = self
                .binding
                .features
                .iter()
                .any(|f| matches!(f, Feature::MarkPrice));
            if has_mark
                && self.binding.features.iter().any(|feature| {
                    let Feature::QuoteEdge { side, .. } = feature else {
                        return false;
                    };
                    !self.binding.features.iter().any(|best| {
                        matches!((side, best), (1, Feature::BestBid) | (-1, Feature::BestAsk))
                    })
                })
            {
                return Err(
                    "joint mark-relative quote edge requires its independent best-price axis"
                        .into(),
                );
            }
            joint.law.validate(&self.model)?;
            if let Some(risk) = &joint.law.path_risk {
                risk.validate()?;
                if risk.time_origin_ns != self.time_origin_ns
                    || risk.mandate.expires_ns != Some(self.expires_ns)
                    || risk.mandate.exit_policy.as_deref()
                        != Some(self.approved_exit_policy_identity()?.as_str())
                {
                    return Err(
                        "joint path risk and value use different absolute T/g contracts".into(),
                    );
                }
            }
            let mark_axes: Vec<_> = self
                .binding
                .features
                .iter()
                .enumerate()
                .filter_map(|(axis, feature)| {
                    matches!(feature, Feature::MarkPrice)
                        .then_some(axis + self.model.hidden_states - 1)
                })
                .collect();
            match &joint.mark_wealth {
                Some(mark) => {
                    mark.validate(&self.model)?;
                    if mark_axes != [mark.mark_axis] {
                        return Err(
                            "continuous wealth must bind the unique official MarkPrice axis".into(),
                        );
                    }
                }
                None if !mark_axes.is_empty()
                    || joint
                        .law
                        .catalog
                        .iter()
                        .any(|mode| mode.inventory_lots != 0) =>
                {
                    return Err(
                        "joint mark/position support requires continuous mark wealth".into(),
                    );
                }
                None => {}
            }
            if joint.options.end != self.model_time(self.expires_ns)?
                || !joint.options.end.is_finite()
                || joint.options.maximum_states == 0
                || joint.options.maximum_actions == 0
                || joint.options.maximum_outcomes == 0
                || joint.options.maximum_depth == 0
                || !joint.propagation.maximum_step.is_finite()
                || joint.propagation.maximum_step <= 0.0
                || joint.propagation.maximum_steps == 0
                || !joint.propagation.tolerance.is_finite()
                || joint.propagation.tolerance <= 0.0
            {
                return Err(
                    "invalid fixed-T joint runtime capacities or propagation contract".into(),
                );
            }
        }
        if let Some(joint) = &self.joint {
            match &joint.rooted_window {
                Some(window) => self.validate_rooted_window(joint, window)?,
                None => {
                    self.validate_joint_continuation()?;
                }
            }
        }
        if self.value_terminal_time()? != self.model_time(self.expires_ns)? {
            return Err(
                "released terminal value must equal the fixed absolute authorization T".into(),
            );
        }
        self.model_deadline_ns(self.value_start()?)?;
        let mut qualified = std::collections::BTreeSet::new();
        for qualification in &self.action_evidence_summaries {
            qualification.validate()?;
            if !qualified.insert((qualification.mode, &qualification.action_id)) {
                return Err("duplicate real-execution action qualification".into());
            }
            let template = self
                .execution
                .as_ref()
                .and_then(|execution| {
                    execution.templates.iter().find(|template| {
                        template.mode == qualification.mode
                            && template.action_id == qualification.action_id
                    })
                })
                .ok_or("action qualification lacks its execution template")?;
            if controller::fingerprint(template)? != qualification.template_sha256 {
                return Err("action qualification names another execution template".into());
            }
        }
        if self.model.execution_hash
            != self
                .execution
                .as_ref()
                .map(controller::fingerprint)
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
        if matches!(&self.value, ValueRepresentation::Dense(_)) {
            // D7：离线 artifact 可标记未知（None），但已给出的项必须有效且带来源。
            self.dense_value()?.error.validate()?;
            let nodes = self.dense_value()?.domain.size()?;
            if self.dense_value()?.slices.is_empty() {
                return Err("continuous value artifact has no time slices".into());
            }
            if let Some(restricted) = &self.restricted_value {
                restricted.error.validate()?;
                if restricted.model_version != self.dense_value()?.model_version
                    || restricted.domain.axes != self.dense_value()?.domain.axes
                    || restricted.domain.modes != self.dense_value()?.domain.modes
                    || restricted.domain.simplex_prefix != self.dense_value()?.domain.simplex_prefix
                    || restricted.slices.is_empty()
                    || restricted.slices.windows(2).any(|s| s[0].time <= s[1].time)
                    || restricted.slices[0].time != self.dense_value()?.slices[0].time
                    || restricted.slices.iter().any(|s| {
                        !s.time.is_finite()
                            || s.value.len() != nodes
                            || s.supported.len() != nodes
                            || (!s.policy.is_empty() && s.value.len() != s.policy.len())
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
                    || u.model_version != self.dense_value()?.model_version
                    || u.domain.axes != self.dense_value()?.domain.axes
                    || u.domain.modes != self.dense_value()?.domain.modes
                    || u.domain.simplex_prefix != self.dense_value()?.domain.simplex_prefix
                    || u.slices.is_empty()
                    || u.slices.windows(2).any(|s| s[0].time <= s[1].time)
                    || u.slices[0].time != self.dense_value()?.slices[0].time
                    || u.slices.iter().any(|s| {
                        !s.time.is_finite()
                            || s.value.len() != nodes
                            || s.supported.len() != nodes
                            || (!s.policy.is_empty() && s.value.len() != s.policy.len())
                            || s.value.iter().any(|v| !v.is_finite())
                    })
                {
                    return Err("gated value is not of the released model and mesh".into());
                }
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
        if self.value_model_version()? != self.model.version()?
            || self.binding.mode_signatures.len() != self.model.modes.len()
            || self.binding.features.len() + self.model.hidden_states - 1 != self.model.dimension
        {
            return Err("stale continuous model/value/binding".into());
        }
        if matches!(&self.value, ValueRepresentation::Dense(_)) {
            let nodes = self.dense_value()?.domain.size()?;
            if self.dense_value()?.domain.modes != self.model.modes.len()
                || self.dense_value()?.domain.axes.len() != self.model.dimension
                || self.dense_value()?.domain.simplex_prefix != self.model.hidden_states - 1
                || self.dense_value()?.slices.is_empty()
                || self
                    .dense_value()?
                    .slices
                    .windows(2)
                    .any(|s| s[0].time <= s[1].time)
                || self.dense_value()?.slices.iter().any(|s| {
                    !s.time.is_finite()
                        || s.value.len() != nodes
                        || s.supported.len() != nodes
                        || (!s.policy.is_empty() && s.policy.len() != nodes)
                        || s.value.iter().any(|v| !v.is_finite())
                })
            {
                return Err("invalid continuous value artifact support".into());
            }
        }
        if self.binding.observation.len() != self.binding.features.len() {
            return Err("feature observation contract dimension mismatch".into());
        }
        if let Some(far) = &self.far_horizon
            && *far
                != FarHorizon::from_values(
                    self.dense_value()?,
                    self.restricted_value.as_ref(),
                    self.gated_value.as_ref().map(|u| &u.value),
                )?
        {
            return Err("far-horizon rate bounds are not those of the released values".into());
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

#[cfg(test)]
pub(crate) mod runtime_invariants {
    use super::*;
    #[test]
    fn joint_value_wire_has_no_dense_placeholder() {
        let bytes = serde_json::to_vec(&ValueRepresentation::Joint).unwrap();
        assert_eq!(bytes, br#""Joint""#);
        assert!(matches!(
            serde_json::from_slice::<ValueRepresentation>(&bytes).unwrap(),
            ValueRepresentation::Joint
        ));
        assert!(serde_json::from_str::<ValueRepresentation>("null").is_err());
        assert!(serde_json::from_str::<ValueRepresentation>("{}").is_err());
        assert!(
            serde_json::from_str::<ValueRepresentation>(r#"{"Joint":null,"value":0}"#).is_err()
        );
    }
    use crate::{
        engine::ManagedOrder,
        facts::Coverage,
        joint::belief_qvi::{Affine, Mode},
        orders::{Order, Pending},
    };

    #[test]
    fn joint_wire_field_is_required_even_when_explicitly_null() {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(deserialize_with = "required_joint")]
            joint: Option<JointRuntime>,
        }
        assert!(serde_json::from_value::<Wire>(serde_json::json!({})).is_err());
        let wire = serde_json::from_value::<Wire>(serde_json::json!({"joint": null})).unwrap();
        assert!(wire.joint.is_none());
    }

    #[test]
    fn fixed_origin_preserves_epoch_nanoseconds_and_outward_deadlines() {
        let (mut artifact, _) = terminal_fixture();
        let origin = 1_800_000_000_000_000_000;
        artifact.time_origin_ns = origin;
        artifact.expires_ns = origin + 1_000_000_000;
        assert_eq!(artifact.model_time(artifact.expires_ns).unwrap(), 1.0);
        for offset in [0, 1, 100, 128, 129, 200, 256, 1000, 1_000_000_000] {
            let current = artifact.model_time(origin + offset).unwrap();
            let next = artifact.model_time(origin + offset + 1).unwrap();
            assert!(next > current);
            let deadline = artifact.model_deadline_ns(current).unwrap();
            assert!((origin + offset..=origin + offset + 1).contains(&deadline));
        }
        // The binary f64 0.1 is strictly greater than exactly 100ms. A
        // rounded floating product incorrectly turns its ceiling into 100ms.
        assert_eq!(
            artifact.model_deadline_ns(0.1).unwrap(),
            origin + 100_000_001
        );
        assert_eq!(artifact.model_deadline_ns(0.0).unwrap(), origin);
        assert_eq!(
            artifact.model_deadline_ns(f64::from_bits(1)).unwrap(),
            origin + 1
        );
        assert!(artifact.model_time(origin - 1).is_err());
        assert!(
            artifact
                .model_time(origin + super::super::belief_qvi::MAX_MODEL_OFFSET_NS + 1)
                .is_err()
        );
        assert!(artifact.model_deadline_ns(-1.0).is_err());
        assert!(artifact.model_deadline_ns(f64::MAX).is_err());
        assert!(artifact.model_deadline_ns(f64::NAN).is_err());
        let mut wire = serde_json::to_value(&artifact).unwrap();
        wire.as_object_mut().unwrap().remove("time_origin_ns");
        assert!(serde_json::from_value::<Artifact>(wire).is_err());
    }

    #[test]
    fn continuation_cache_is_ephemeral_and_null_contract_is_explicit() {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(deserialize_with = "required_continuation")]
            continuation: Option<JointContinuation>,
        }
        assert!(serde_json::from_value::<Wire>(serde_json::json!({})).is_err());
        assert!(
            serde_json::from_value::<Wire>(serde_json::json!({"continuation":null}))
                .unwrap()
                .continuation
                .is_none()
        );
        let solution: qvi::AlphaFamily<JointAlphaChart> =
            serde_json::from_value(serde_json::json!({
                "model_version": "invariant", "start": 0.0, "end": 1.0,
                "root": 0, "seeds": [0], "nodes": []
            }))
            .unwrap();
        let continuation = JointContinuation {
            algorithm: JOINT_CONTINUATION_ALGORITHM.into(),
            contract_sha256: "f".repeat(64),
            full: solution.clone(),
            restricted: solution.clone(),
            gated: solution,
            initial: terminal_fixture().1,
            exit_tail_solutions: vec![],
        };
        let (mut artifact, _) = terminal_fixture();
        artifact.joint.as_mut().unwrap().continuation = Some(continuation);
        let before = controller::fingerprint(&artifact).unwrap();
        artifact
            .joint_index_cache
            .set(JointContinuationIndex {
                full: qvi::SparseIndex::new(),
                restricted: qvi::SparseIndex::new(),
                gated: qvi::SparseIndex::new(),
                observable: std::collections::BTreeMap::new(),
                tail_values: std::collections::BTreeMap::new(),
                finite_operator_errors_complete: true,
                terminal_errors_complete: true,
                hash: "invariant".into(),
            })
            .unwrap();
        assert_eq!(before, controller::fingerprint(&artifact).unwrap());
        assert_eq!(
            artifact.unknown_value_errors(),
            vec![
                "joint_continuous_domain",
                "joint_statistical_scope",
                "joint_path_risk"
            ]
        );
        let restored: Artifact =
            serde_json::from_slice(&serde_json::to_vec(&artifact).unwrap()).unwrap();
        assert!(restored.joint_index_cache.get().is_none());
        assert_eq!(before, controller::fingerprint(&restored).unwrap());
    }

    #[cfg(feature = "offline-model-tools")]
    #[test]
    fn artifact_mutation_invalidates_parent_owned_caches() {
        use crate::joint::control::{Action, Command};
        use crate::joint::market::OrderKey;
        use std::sync::Arc;
        let (mut artifact, state) = terminal_fixture();
        let continuation = artifact
            .compile_joint_continuation(state.time, &state)
            .unwrap();
        artifact.joint.as_mut().unwrap().continuation = Some(continuation);
        artifact.validate_joint_continuation().unwrap();
        let wire = serde_json::to_vec(&artifact).unwrap();
        let identity = artifact.identity().unwrap();
        assert!(artifact.risk_actions_qualified().unwrap());
        artifact.propagation_model();
        assert_eq!(wire, serde_json::to_vec(&artifact).unwrap());
        assert!(artifact.joint_index_cache.get().is_some());

        let original = Arc::new(artifact);
        let mut copy = original.clone();
        Arc::make_mut(&mut copy).model.calibration_version = "changed-law".into();
        assert!(copy.identity_cache.get().is_none());
        assert!(copy.propagation_cache.get().is_none());
        assert!(copy.qualified_cache.get().is_none());
        assert!(copy.joint_index_cache.get().is_none());
        assert_eq!(original.identity().unwrap(), identity);
        assert_eq!(serde_json::to_vec(original.as_ref()).unwrap(), wire);
        assert_ne!(copy.identity().unwrap(), identity);
        assert_eq!(
            copy.identity().unwrap().0,
            controller::fingerprint(copy.as_ref()).unwrap()
        );
        assert!(copy.check_joint_value_support(&state).is_err());
        assert!(copy.validate_joint_continuation().is_err());

        // Inserting a continuation previously validated in another parent
        // cannot transfer its index or bypass the new parent's model contract.
        Arc::make_mut(&mut copy)
            .joint
            .as_mut()
            .unwrap()
            .continuation = original.joint.as_ref().unwrap().continuation.clone();
        assert!(copy.joint_index_cache.get().is_none());
        assert!(copy.validate_joint_continuation().is_err());
        assert!(copy.risk_actions_qualified().unwrap());
        Arc::make_mut(&mut copy).model.modes[0].flows[0]
            .plan
            .commands
            .push(Command {
                id: 1,
                after_ack: vec![],
                action: Action::Post {
                    key: OrderKey {
                        id: 1,
                        generation: 1,
                    },
                    side: 1,
                    price: 100,
                    lots: 1,
                },
            });
        assert!(!copy.risk_actions_qualified().unwrap());
        assert!(original.risk_actions_qualified().unwrap());

        // A single-owner Arc also goes through the mutable-borrow invalidator.
        copy.propagation_model();
        Arc::make_mut(&mut copy).model.modes[0].flows[0].drift[0].intercept = 3.0;
        assert!(copy.propagation_cache.get().is_none());
        assert_eq!(
            copy.propagation_model().modes[0].flows[0].drift[0].intercept,
            3.0
        );
        let restored: Artifact = serde_json::from_slice(&wire).unwrap();
        assert!(restored.identity_cache.get().is_none());
        assert!(restored.propagation_cache.get().is_none());
        assert!(restored.qualified_cache.get().is_none());
        assert!(restored.joint_index_cache.get().is_none());
        assert_eq!(restored.identity().unwrap(), identity);
        assert!(restored.check_joint_value_support(&state).is_err());
    }

    #[test]
    fn exit_contract_and_action_summary_reject_legacy_wire() {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(deserialize_with = "required_exit")]
            exit: Option<JointExitContract>,
            #[serde(deserialize_with = "required_mark_wealth")]
            mark_wealth: Option<JointMarkWealth>,
        }
        assert!(serde_json::from_value::<Wire>(serde_json::json!({})).is_err());
        assert!(
            serde_json::from_value::<Wire>(serde_json::json!({"exit":null,"mark_wealth":null}))
                .unwrap()
                .exit
                .is_none()
        );
        assert!(serde_json::from_value::<Wire>(serde_json::json!({"exit":null})).is_err());
        assert!(
            serde_json::from_value::<Wire>(serde_json::json!({"exit":null,"mark_wealth":null}))
                .unwrap()
                .mark_wealth
                .is_none()
        );
        let (artifact, _) = terminal_fixture();
        let mut runtime = serde_json::to_value(artifact.joint.as_ref().unwrap()).unwrap();
        assert!(serde_json::from_value::<JointRuntime>(runtime.clone()).is_ok());
        runtime
            .as_object_mut()
            .unwrap()
            .remove("price_atoms_per_tick");
        assert!(serde_json::from_value::<JointRuntime>(runtime).is_err());
        let mut exit =
            serde_json::to_value(artifact.joint.as_ref().unwrap().exit.as_ref().unwrap()).unwrap();
        assert!(serde_json::from_value::<JointExitContract>(exit.clone()).is_ok());
        exit.as_object_mut().unwrap().remove("tail");
        assert!(serde_json::from_value::<JointExitContract>(exit).is_err());
        let report = serde_json::json!({"mode":0,"action_id":"cancel","template_sha256":"a".repeat(64),
            "report_sha256":"b".repeat(64),"valid_from_ns":1,"valid_until_ns":2});
        assert!(serde_json::from_value::<ActionEvidenceSummary>(report.clone()).is_ok());
        let mut legacy = report;
        legacy["tail_loss_bound_atoms"] = serde_json::json!(0);
        assert!(serde_json::from_value::<ActionEvidenceSummary>(legacy).is_err());
    }
    #[test]
    fn joint_quote_edges_bind_independent_market_prices_and_exact_tick_units() {
        let (mut artifact, _) = terminal_fixture();
        artifact.binding.features = vec![
            Feature::MarkPrice,
            Feature::BestBid,
            Feature::BestAsk,
            Feature::QuoteEdge { side: 1, rank: 0 },
            Feature::QuoteEdge { side: -1, rank: 1 },
        ];
        let runtime = artifact.joint.as_mut().unwrap();
        runtime.price_atoms_per_tick = 5;
        let map = artifact.joint_observation_map(artifact.joint.as_ref().unwrap());
        assert_eq!(map.direct_axes, vec![0, 1, 2]);
        assert!(map.order_relative_axes.is_empty());
        assert_eq!(map.quote_edges.len(), 2);
        let bid = &map.quote_edges[0];
        assert_eq!(
            (
                bid.edge_axis,
                bid.mark_axis,
                bid.best_price_axis,
                bid.side,
                bid.rank,
                bid.price_atoms_per_tick
            ),
            (3, 0, 1, 1, 0, 5)
        );
        let ask = &map.quote_edges[1];
        assert_eq!(
            (
                ask.edge_axis,
                ask.mark_axis,
                ask.best_price_axis,
                ask.side,
                ask.rank,
                ask.price_atoms_per_tick
            ),
            (4, 0, 2, -1, 1, 5)
        );
        // An invalid serialized unit is rejected before continuation indexing.
        for tick in [0, -1, 9_007_199_254_740_992] {
            artifact.joint.as_mut().unwrap().price_atoms_per_tick = tick;
            assert!(
                artifact
                    .validate()
                    .unwrap_err()
                    .contains("exact positive price-atom")
            );
        }
    }

    pub(crate) fn terminal_fixture() -> (Artifact, JointPosterior) {
        use super::super::belief_qvi::{
            FlowSpec, JointLaw, MarkedObservation, NotificationLaw, NotificationPhases,
            NotificationSize, PhysicalEventBinding, Propagation, Reset,
        };
        let scalar = |x| Affine {
            intercept: x,
            coefficients: vec![0.0],
            nonlinear: vec![],
        };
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
            observations: vec![MarkedObservation {
                label: "zero-intensity".into(),
                kernel: vec![vec![scalar(0.0)]],
                wealth: vec![vec![scalar(0.0)]],
                reset: Reset {
                    mode: 0,
                    scale: vec![1.0],
                    shift: vec![0.0],
                    couplings: vec![],
                },
            }],
        };
        let model = Model {
            execution_hash: None,
            identity: Identity {
                venue: "invariant".into(),
                account: "invariant".into(),
                instrument: "unit".into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            feature_version: "fixed-input".into(),
            observation_version: "fixed-input".into(),
            calibration_version: "fixed-input".into(),
            hidden_states: 1,
            hypotheses: vec![],
            dimension: 1,
            modes: vec![Mode {
                resource_rank: 0,
                flows: vec![flow],
                interventions: vec![],
                terminal: vec![scalar(12345.0)],
                resolved_boundary: None,
            }],
            risk_budgets: vec![],
            truncated_axes: vec![],
        };
        let law = JointLaw {
            local_execution: vec![],
            command_activations: vec![],
            order_price_fields: vec![vec![]],
            command_price_fields: vec![vec![]],
            path_risk: None,
            lot_atoms: 1,
            catalog: vec![super::super::parametric::CatalogMode {
                commands: vec![],
                name: "flat".into(),
                signature: "flat".into(),
                inventory_lots: 0,
                sides: vec![],
            }],
            other_events: vec![],
            interventions: vec![],
            schema: 4,
            maximum_branches: 16,
            maximum_pending: 8,
            maximum_observations: 16,
            delivery: NotificationLaw {
                private_echo_policy: super::super::belief_qvi::PrivateEchoPolicy::Reject,
                evidence_sha256: "a".repeat(64),
                physical_calibration_sha256: "b".repeat(64),
                private_sizes: vec![NotificationSize {
                    quantity_atoms: None,
                    weight: 1.0,
                }],
                hypotheses: vec![NotificationPhases {
                    initial: vec![1.0],
                    transitions: vec![vec![0.0]],
                    public_rates: vec![0.0],
                    private_rates: vec![0.0],
                }],
            },
            events: vec![PhysicalEventBinding {
                price_guard: vec![],
                mode: 0,
                flow: "wait".into(),
                label: "zero-intensity".into(),
                destination_commands: vec![],
                effect_guard: vec![],
                priority_guard: vec![],
                public_label: Some("inert".into()),
                completion: None,
                fill_legs: vec![],
                destination_slots: vec![],
            }],
        };
        let posterior = model
            .joint_prior(
                &law,
                qvi::State {
                    mode: 0,
                    coordinates: vec![0.0],
                },
                super::super::belief_qvi::ThetaMeasure::new(vec![1.0]).unwrap(),
                None,
                1.0,
                super::super::belief_qvi::JointExecutionInitial {
                    order_keys: vec![],
                    commands: vec![],
                    command_effects: vec![],
                    order_priority: vec![],
                    next_priority: 0,
                },
            )
            .unwrap();
        let options = qvi::SparseOptions {
            end: 1.0,
            maximum_states: 32,
            maximum_actions: 4,
            maximum_outcomes: 8,
            maximum_depth: 8,
        };
        let exit = JointExitContract {
            dispose_until: 2.0,
            tail: None,
            rules: vec![JointExitRule {
                mode: 0,
                action_id: "wait".into(),
            }],
            options: qvi::SparseOptions {
                end: 2.0,
                ..options.clone()
            },
        };
        (
            Artifact::new(ArtifactData {
                time_origin_ns: 0,
                joint: Some(JointRuntime {
                    source_axes: vec![super::super::belief_qvi::JointSourceAxes {
                        label: "public:inert".into(),
                        axes: vec![],
                    }],
                    price_atoms_per_tick: 1,
                    law,
                    propagation: Propagation {
                        maximum_step: 0.1,
                        maximum_steps: 100,
                        tolerance: 1e-8,
                    },
                    options,
                    mark_wealth: None,
                    exit: Some(exit),
                    continuation: None,
                    rooted_window: None,
                }),
                execution: None,
                contract_hash: None,
                model,
                action_evidence_summaries: vec![],
                value: ValueRepresentation::Joint,
                restricted_value: None,
                gated_value: None,
                binding: Binding {
                    features: vec![Feature::Cash],
                    mode_signatures: vec!["flat".into()],
                    observation: vec![FeatureObservation::Conditioned],
                },
                baseline_action: "wait".into(),
                adverse_selection_sha256: None,
                expires_ns: 1_000_000_000,
                maximum_review_seconds: 0.5,
                far_horizon: None,
                action_support: None,
            }),
            posterior,
        )
    }
    pub(super) fn recurrent_cancel_fixture() -> (Artifact, JointPosterior) {
        use super::super::belief_qvi::{
            CommandActivationBinding, CommandEffect, JointCommandBinding, JointCommandIdentity,
            JointOrderBinding, JointOrderIdentity, JointOtherBinding,
        };
        use super::super::parametric::{
            CatalogCommand, CatalogCommandAction, CatalogOrderRef, OrderPending, SideState,
        };
        let (mut artifact, _) = terminal_fixture();
        let mut pending = artifact.model.modes[0].clone();
        pending.flows[0].observations[0].label = "cancelled".into();
        pending.flows[0].observations[0].kernel[0][0].intercept = 1.0;
        pending.flows[0].observations[0].reset.mode = 0;
        // Fixed operator invariant only: carrying this unresolved request
        // incurs a declared cash cost. This is not a fabricated live fill.
        pending.flows[0].wealth_rate[0].intercept = -2.0;
        artifact.model.modes.push(pending);
        artifact
            .binding
            .mode_signatures
            .push("cancel-pending".into());
        let runtime = artifact.joint.as_mut().unwrap();
        let mut mode = runtime.law.catalog[0].clone();
        mode.name = "cancel-pending".into();
        mode.signature = mode.name.clone();
        mode.sides = vec![(
            1,
            SideState::Order {
                total_lots: 1,
                filled_lots: 0,
                pending: OrderPending::Cancel(CommandStatus::Attempted),
                reduce_only: false,
            },
        )];
        mode.commands = vec![CatalogCommand {
            action: CatalogCommandAction::Cancel {
                order: CatalogOrderRef::Active { side: 1, index: 0 },
                side: 1,
                generation_offset: 0,
            },
            status: CommandStatus::Attempted,
            after_ack: vec![],
        }];
        runtime.law.catalog.push(mode);
        runtime.law.order_price_fields.push(vec![Affine {
            intercept: 100.0,
            coefficients: vec![0.0],
            nonlinear: vec![],
        }]);
        runtime.law.command_price_fields.push(vec![None]);
        runtime
            .law
            .command_activations
            .push(CommandActivationBinding {
                price_guard: vec![],
                mode: 1,
                command: 0,
                rates_per_theta: vec![0.0],
            });
        runtime
            .source_axes
            .push(super::super::belief_qvi::JointSourceAxes {
                label: "other:cancelled".into(),
                axes: vec![],
            });
        runtime.law.other_events.push(JointOtherBinding {
            mode: 1,
            flow: "wait".into(),
            label: "cancelled".into(),
            destination_slots: vec![],
            destination_commands: vec![],
            effect_guard: vec![(0, CommandEffect::Effective)],
        });
        runtime.exit.as_mut().unwrap().rules.push(JointExitRule {
            mode: 1,
            action_id: "wait".into(),
        });
        runtime.exit.as_mut().unwrap().tail = Some(JointExitTailContract {
            maximum_states: 64,
            maximum_outcomes: 128,
            maximum_iterations: 2048,
            absolute_tolerance: 1e-9,
        });
        runtime.exit.as_mut().unwrap().dispose_until = 1.0;
        runtime.exit.as_mut().unwrap().options.end = 1.0;
        let runtime = artifact.joint.as_ref().unwrap();
        let state = artifact
            .model
            .joint_prior(
                &runtime.law,
                qvi::State {
                    mode: 1,
                    coordinates: vec![0.0],
                },
                super::super::belief_qvi::ThetaMeasure::new(vec![1.0]).unwrap(),
                None,
                1.0,
                super::super::belief_qvi::JointExecutionInitial {
                    order_keys: vec![Some(JointOrderBinding {
                        key: JointOrderIdentity::Canonical(super::super::market::OrderKey {
                            id: 7,
                            generation: 1,
                        }),
                        side: 1,
                        price_atoms: Some(100),
                    })],
                    commands: vec![JointCommandBinding {
                        identity: JointCommandIdentity::Canonical(8),
                        target: Some(JointOrderBinding {
                            key: JointOrderIdentity::Canonical(super::super::market::OrderKey {
                                id: 7,
                                generation: 1,
                            }),
                            side: 1,
                            price_atoms: Some(100),
                        }),
                        result: None,
                    }],
                    command_effects: vec![CommandEffect::Effective],
                    order_priority: vec![None],
                    next_priority: 1,
                },
            )
            .unwrap();
        (artifact, state)
    }
    #[test]
    fn approved_exit_identity_binds_economics_without_solver_settings() {
        let (artifact, _) = recurrent_cancel_fixture();
        let identity = artifact.approved_exit_policy_identity().unwrap();
        let mut changed = artifact.clone();
        let exit = changed.joint.as_mut().unwrap().exit.as_mut().unwrap();
        exit.options.maximum_states += 1;
        exit.tail.as_mut().unwrap().absolute_tolerance *= 2.0;
        assert_eq!(identity, changed.approved_exit_policy_identity().unwrap());
        changed.model.modes[1].flows[0].wealth_rate[0].intercept -= 1.0;
        assert_ne!(identity, changed.approved_exit_policy_identity().unwrap());
        let mut changed = artifact.clone();
        changed.contract_hash = Some("f".repeat(64));
        assert_ne!(identity, changed.approved_exit_policy_identity().unwrap());
        // g binds risk limits without hashing the mandate's reference to g
        // back into itself. Updating that reference must reach a fixed identity.
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let config: crate::engine::Config =
            serde_json::from_value(fixture["core"].clone()).unwrap();
        let mut risk_bound = artifact.clone();
        risk_bound.joint.as_mut().unwrap().law.path_risk = Some(crate::risk::PathRiskContract {
            mandate: config.mandate,
            time_origin_ns: 0,
            initial_cash_product_atoms: 100,
            money_decimals: 2,
            isolated_margin: None,
        });
        let g = risk_bound.approved_exit_policy_identity().unwrap();
        risk_bound
            .joint
            .as_mut()
            .unwrap()
            .law
            .path_risk
            .as_mut()
            .unwrap()
            .mandate
            .exit_policy = Some(g.clone());
        assert_eq!(risk_bound.approved_exit_policy_identity().unwrap(), g);
        risk_bound
            .joint
            .as_mut()
            .unwrap()
            .law
            .path_risk
            .as_mut()
            .unwrap()
            .mandate
            .maximum_loss_product_atoms += 1;
        assert_ne!(risk_bound.approved_exit_policy_identity().unwrap(), g);
        let mut changed = artifact;
        changed.joint.as_mut().unwrap().exit.as_mut().unwrap().tail = None;
        assert_ne!(identity, changed.approved_exit_policy_identity().unwrap());
    }
    #[test]
    fn recurrent_tail_keeps_positive_survival_mass_and_rechecks_absorption() {
        let (artifact, state) = recurrent_cancel_fixture();
        let runtime = artifact.joint.as_ref().unwrap();
        let policy = JointExitPolicy {
            kernel: artifact.joint_kernel(runtime),
            artifact: &artifact,
            contract: runtime.exit.as_ref().unwrap(),
            tails: None,
        };
        let graph = policy.tail_graph(&state).unwrap();
        assert_eq!(graph.states.len(), 2);
        assert!(
            graph.edges[0]
                .iter()
                .any(|e| e.destination == 0 && e.probability > 0.0)
        );
        let solution = policy.build_tail(&state).unwrap();
        // K books the source operating flow before its endpoint point
        // outcome. Solve r + p*v from those actual K edges.
        let reward: f64 = graph.edges[0]
            .iter()
            .map(|e| e.probability * e.reward)
            .sum();
        let survival: f64 = graph.edges[0]
            .iter()
            .filter(|e| e.destination == 0)
            .map(|e| e.probability)
            .sum();
        let expected = reward / (1.0 - survival);
        assert!((solution.values[0] - expected).abs() <= solution.finite_error);
        assert!(solution.survival_upper > 0.0 && solution.survival_upper < 1.0);
        let continuous = policy.validate_tail(&solution).unwrap().1.error.unwrap();
        // Exact constant CTMC: E[disposal time]=1 and cash rate=-2.
        // Source-flow integration gives -2 for this constant-rate case.
        // The independently recomputed residual bound must cover its error.
        assert!((solution.values[0] + 2.0).abs() <= continuous);
        assert!(continuous < 1e-8);
        let mut forged = solution.clone();
        forged.values[0] += 1.0;
        assert!(policy.validate_tail(&forged).is_err());
        let mut forged = solution.clone();
        forged.survival_upper = 0.0;
        assert!(policy.validate_tail(&forged).is_err());
        let mut shifted = state.clone();
        shifted.time = 9000.0;
        shifted.branches[0].accrued_wealth = 123.0;
        assert_eq!(
            controller::fingerprint(&policy.tail_state(&shifted).unwrap()).unwrap(),
            controller::fingerprint(&policy.tail_state(&state).unwrap()).unwrap()
        );
        let mut multiple = state.clone();
        multiple.branches[0].mass = 0.5;
        multiple.branches.push(multiple.branches[0].clone());
        assert!(policy.tail_state(&multiple).is_err());
        let mut broken = artifact.clone();
        broken.model.modes[1].flows[0].observations[0].kernel[0][0].intercept = 0.0;
        let runtime = broken.joint.as_ref().unwrap();
        let policy = JointExitPolicy {
            kernel: broken.joint_kernel(runtime),
            artifact: &broken,
            contract: runtime.exit.as_ref().unwrap(),
            tails: None,
        };
        assert!(
            policy
                .build_tail(&state)
                .unwrap_err()
                .contains("absorption")
        );
    }
    #[test]
    fn finite_generator_money_bound_covers_actual_split_and_rejects_motion() {
        let (artifact, state) = recurrent_cancel_fixture();
        let runtime = artifact.joint.as_ref().unwrap();
        let policy = JointExitPolicy {
            kernel: artifact.joint_kernel(runtime),
            artifact: &artifact,
            contract: runtime.exit.as_ref().unwrap(),
            tails: None,
        };
        let proof = FiniteJointProof::build(&policy, &state).unwrap().unwrap();
        assert_eq!(proof.states.len(), 2);
        assert!(proof.exit_magnitude >= 2.0);
        let action = policy
            .kernel
            .selected_action(state.time, 0.1, &state, "wait")
            .unwrap();
        let error = proof.local_error(&policy, &state, &action, 0.1).unwrap();
        let actual: f64 = action
            .outcomes
            .iter()
            .map(|o| o.probability * (o.reward + if o.state.known_mode == 1 { -2.0 } else { 0.0 }))
            .sum();
        assert!(
            action
                .outcomes
                .iter()
                .all(|o| (o.reward + 0.2).abs() < 1e-12)
        );
        assert!((actual + 2.0).abs() < 1e-12);
        assert!((actual + 2.0).abs() <= error);
        assert!(error < 0.2);
        let mut moved = artifact.clone();
        moved.model.modes[1].flows[0].drift[0].intercept = 0.1;
        let runtime = moved.joint.as_ref().unwrap();
        let unsupported = JointExitPolicy {
            kernel: moved.joint_kernel(runtime),
            artifact: &moved,
            contract: runtime.exit.as_ref().unwrap(),
            tails: None,
        };
        assert!(
            FiniteJointProof::build(&unsupported, &state)
                .unwrap()
                .is_none()
        );
        let mut limited = artifact;
        limited.joint.as_mut().unwrap().options.maximum_states = 1;
        let runtime = limited.joint.as_ref().unwrap();
        let limited_policy = JointExitPolicy {
            kernel: limited.joint_kernel(runtime),
            artifact: &limited,
            contract: runtime.exit.as_ref().unwrap(),
            tails: None,
        };
        assert!(matches!(FiniteJointProof::build(&limited_policy, &state),
            Err(reason) if qvi::compute_deadline(&reason)));
    }
    #[cfg(feature = "offline-model-tools")]
    #[test]
    fn finite_alpha_bounds_reach_runtime_without_qualifying_the_release() {
        let (mut artifact, mut state) = terminal_fixture();
        state.time = 0.5;
        let continuation = artifact
            .compile_joint_continuation(state.time, &state)
            .unwrap();
        artifact.joint.as_mut().unwrap().continuation = Some(continuation);
        let runtime = artifact.joint.as_ref().unwrap();
        let continuation = runtime.continuation.as_ref().unwrap();
        let index = artifact.validate_joint_continuation().unwrap();
        let (full, restricted, gated) =
            alpha::evaluate(&artifact, runtime, continuation, index, &state).unwrap();
        for evaluation in [full, restricted, gated] {
            let finite = evaluation.finite_bounds.unwrap();
            assert_eq!(
                finite.target,
                qvi::AlphaFiniteTarget::RepresentedFiniteFamily
            );
            assert!(finite.normalized_value.lower <= evaluation.value);
            assert!(finite.normalized_value.upper >= evaluation.value);
            assert!(evaluation.error.is_none());
            assert!(evaluation.lower.is_none() && evaluation.upper.is_none());
        }
        assert!(!index.finite_operator_errors_complete);
        let gaps = artifact.unknown_value_errors();
        for required in [
            "joint_finite_operator_error",
            "joint_continuous_domain",
            "joint_statistical_scope",
            "joint_path_risk",
        ] {
            assert!(gaps.contains(&required));
        }
    }

    #[cfg(feature = "offline-model-tools")]
    #[test]
    fn alpha_family_preserves_fixed_disposal_without_manufacturing_error_bounds() {
        let (mut artifact, mut state) = recurrent_cancel_fixture();
        state.time = 0.8;
        let continuation = artifact
            .compile_joint_continuation(state.time, &state)
            .unwrap();
        artifact.joint.as_mut().unwrap().continuation = Some(continuation);
        let runtime = artifact.joint.as_ref().unwrap();
        let continuation = runtime.continuation.as_ref().unwrap();
        let index = artifact.validate_joint_continuation().unwrap();
        let (full, _, _) =
            alpha::evaluate(&artifact, runtime, continuation, index, &state).unwrap();
        assert!(full.value < 0.0);
        assert!(full.error.is_none());
        assert!(!index.finite_operator_errors_complete && index.terminal_errors_complete);
        assert!(
            joint_value_qualification_gaps(Some(continuation), artifact.joint_index_cache.get())
                .contains(&"joint_finite_operator_error")
        );
    }

    #[cfg(feature = "offline-model-tools")]
    #[test]
    fn recurrent_tail_is_bound_to_unresolved_fixed_disposal_boundary() {
        let (mut artifact, state) = recurrent_cancel_fixture();
        let continuation = artifact.compile_joint_continuation(1.0, &state).unwrap();
        assert_eq!(continuation.exit_tail_solutions.len(), 1);
        assert!(continuation.full.nodes().iter().any(|node| {
            node.terminal
                .as_ref()
                .is_some_and(|t| t.coefficients.iter().any(|v| *v < 0.0))
        }));
        artifact.joint.as_mut().unwrap().continuation = Some(continuation);
        artifact.validate_joint_continuation().unwrap();
        artifact
            .joint
            .as_mut()
            .unwrap()
            .continuation
            .as_mut()
            .unwrap()
            .exit_tail_solutions
            .clear();
        assert!(artifact.validate_joint_continuation().is_err());
    }

    #[test]
    fn fixed_exit_rejects_position_residual_and_ignores_affine_terminal() {
        let (artifact, state) = terminal_fixture();
        let runtime = artifact.joint.as_ref().unwrap();
        let policy = JointExitPolicy {
            kernel: artifact.joint_kernel(runtime),
            artifact: &artifact,
            contract: runtime.exit.as_ref().unwrap(),
            tails: None,
        };
        let solved = qvi::solve_sparse(&policy, 1.0, &state, &policy.contract.options).unwrap();
        assert_eq!(solved.nodes[solved.root].value, 0.0);
        qvi::validate_sparse(&policy, &solved, &policy.contract.options).unwrap();
        let mut forged = solved.clone();
        forged.nodes[forged.root].value = 12345.0;
        assert!(qvi::validate_sparse(&policy, &forged, &policy.contract.options).is_err());
        let mut artifact = artifact;
        artifact.joint.as_mut().unwrap().law.catalog[0].inventory_lots = 1;
        let runtime = artifact.joint.as_ref().unwrap();
        let policy = JointExitPolicy {
            kernel: artifact.joint_kernel(runtime),
            artifact: &artifact,
            contract: runtime.exit.as_ref().unwrap(),
            tails: None,
        };
        assert!(policy.terminal(2.0, &state).is_err());
        assert!(qvi::solve_sparse(&policy, 1.0, &state, &policy.contract.options).is_err());
    }
    #[cfg(feature = "offline-model-tools")]
    #[test]
    fn fixed_exit_graph_is_required_and_rechecked_by_joint_continuation() {
        let (mut artifact, state) = terminal_fixture();
        let continuation = artifact.compile_joint_continuation(1.0, &state).unwrap();
        assert!(
            continuation
                .full
                .nodes()
                .iter()
                .any(|n| n.time == 2.0 && n.terminal.is_some())
        );
        artifact.joint.as_mut().unwrap().continuation = Some(continuation);
        artifact.validate_joint_continuation().unwrap();
        let mut wire = serde_json::to_value(
            artifact
                .joint
                .as_ref()
                .unwrap()
                .continuation
                .as_ref()
                .unwrap(),
        )
        .unwrap();
        let terminal = wire["full"]["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| !node["terminal"].is_null())
            .unwrap();
        terminal["terminal"]["coefficients"][0] = serde_json::json!(1.0);
        artifact.joint.as_mut().unwrap().continuation = Some(serde_json::from_value(wire).unwrap());
        assert!(artifact.validate_joint_continuation().is_err());
    }

    #[cfg(feature = "offline-model-tools")]
    #[test]
    fn released_family_reuses_arbitrary_live_masses_and_zero_support_faces() {
        let (mut artifact, mut state) = terminal_fixture();
        state.time = 0.9;
        state.branches[0].mass = 0.3;
        let mut other = state.branches[0].clone();
        other.mass = 0.7;
        other.accrued_wealth = 1.0;
        state.branches.push(other);
        let continuation = artifact
            .compile_joint_continuation(state.time, &state)
            .unwrap();
        artifact.joint.as_mut().unwrap().continuation = Some(continuation);
        let runtime = artifact.joint.as_ref().unwrap();
        let continuation = runtime.continuation.as_ref().unwrap();
        let index = artifact.validate_joint_continuation().unwrap();
        let identity = controller::fingerprint(continuation).unwrap();
        let nodes = continuation.full.nodes().len();
        for weight in [0.12345, 0.5, 0.98765, 0.0] {
            let mut observed = state.clone();
            observed.branches[0].mass = weight;
            observed.branches[1].mass = 1.0 - weight;
            if weight == 0.0 {
                observed.branches.remove(0);
            }
            artifact.check_joint_value_support(&observed).unwrap();
            let (value, safe, gated) =
                alpha::evaluate(&artifact, runtime, continuation, index, &observed).unwrap();
            assert_eq!(value.value, 0.0);
            assert_eq!(safe.value, 0.0);
            assert_eq!(gated.value, 0.0);
            assert!(value.error.is_none());
        }
        assert_eq!(identity, controller::fingerprint(continuation).unwrap());
        assert_eq!(nodes, continuation.full.nodes().len());
    }

    #[test]
    fn observation_contract_is_required_complete_and_finite_before_conditioning() {
        assert!(
            serde_json::from_value::<Binding>(serde_json::json!({
                "features": [], "mode_signatures": []
            }))
            .is_err()
        );
        let constant = Affine {
            intercept: 0.0,
            coefficients: vec![0.0; 2],
            nonlinear: vec![],
        };
        let mut model = Model {
            execution_hash: None,
            identity: Identity {
                venue: "invariant".into(),
                account: "invariant".into(),
                instrument: "invariant".into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            feature_version: "invariant".into(),
            observation_version: "invariant".into(),
            calibration_version: "invariant".into(),
            hidden_states: 1,
            hypotheses: vec![],
            dimension: 2,
            modes: vec![Mode {
                resource_rank: 0,
                flows: vec![],
                interventions: vec![],
                terminal: vec![constant],
                resolved_boundary: None,
            }],
            risk_budgets: vec![],
            truncated_axes: vec![],
        };
        let information = qvi::State {
            mode: 0,
            coordinates: vec![1.0, 2.0],
        };
        let rules = [
            FeatureObservation::Conditioned,
            FeatureObservation::Predicted { tolerance: 0.5 },
        ];
        let observed = [Some(4.0), Some(2.25)];
        assert_eq!(
            condition_values(&model, &rules, &information, &observed)
                .unwrap()
                .coordinates,
            vec![4.0, 2.25]
        );
        assert!(condition_values(&model, &rules[..1], &information, &observed[..1]).is_err());
        assert!(condition_values(&model, &rules, &information, &[Some(f64::NAN), None]).is_err());
        let invalid_rules = [
            FeatureObservation::Conditioned,
            FeatureObservation::Predicted {
                tolerance: f64::INFINITY,
            },
        ];
        assert!(condition_values(&model, &invalid_rules, &information, &[None, None]).is_err());
        let bad = qvi::State {
            mode: 0,
            coordinates: vec![1.0, f64::NAN],
        };
        assert!(condition_values(&model, &rules, &bad, &[None, None]).is_err());
        model.hidden_states = 0;
        assert!(condition_values(&model, &rules, &information, &observed).is_err());
        assert_eq!(information.coordinates, vec![1.0, 2.0]);
    }

    fn book_state() -> EngineState {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let mut state =
            EngineState::new(serde_json::from_value(fixture["core"].clone()).unwrap()).unwrap();
        state.book.invalid = None;
        state.book.coverage = Some(Coverage {
            bid_floor: 98,
            ask_ceiling: 102,
        });
        state.book.bids.insert(98, i64::MAX);
        state.book.bids.insert(99, i64::MAX);
        state.book.asks.insert(101, i64::MAX);
        state.book.asks.insert(102, i64::MAX);
        state
    }

    fn own_order(total: i64) -> ManagedOrder {
        ManagedOrder {
            order: Order::new(1, total).unwrap(),
            generation: 1,
            price: 99,
            reduce_only: false,
        }
    }

    #[test]
    fn depth_imbalance_handles_wide_book_and_own_quantity_totals() {
        let mut state = book_state();
        assert_eq!(depth_imbalance(&state, 2).unwrap(), Some(0.0));
        state.orders.insert(1, own_order(i64::MAX));
        state.orders.insert(2, own_order(i64::MAX));
        let imbalance = depth_imbalance(&state, 2).unwrap().unwrap();
        assert!((imbalance + 1.0 / 3.0).abs() < f64::EPSILON);
        assert_eq!(depth_imbalance(&state, 1).unwrap(), Some(-1.0));
    }

    #[test]
    fn depth_imbalance_rejects_invalid_quantities_but_allows_amendment_race() {
        let mut state = book_state();
        let mut own = own_order(1);
        own.order.filled = i64::MIN;
        state.orders.insert(1, own.clone());
        assert!(depth_imbalance(&state, 1).is_err());
        own.order.filled = 2;
        state.orders.insert(1, own.clone());
        assert!(depth_imbalance(&state, 1).is_err());
        // The FSM allows a received fill before the increasing amendment's
        // acknowledgement. It is valid, and never becomes negative depth.
        own.order.pending = Pending::UnknownAmend { new_total: 3 };
        state.orders.insert(1, own);
        assert_eq!(depth_imbalance(&state, 1).unwrap(), Some(0.0));
        state.book.bids.insert(99, -1);
        assert!(depth_imbalance(&state, 1).is_err());
    }

    #[test]
    fn versioned_preserves_stopping_and_truncation_contracts() {
        let constant = |value| Affine {
            intercept: value,
            coefficients: vec![0.0],
            nonlinear: vec![],
        };
        let mut model = Model {
            execution_hash: None,
            identity: Identity {
                venue: "kernel-invariant".into(),
                account: "kernel-invariant".into(),
                instrument: "kernel-invariant".into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            feature_version: "invariant".into(),
            observation_version: "invariant".into(),
            calibration_version: "invariant".into(),
            hidden_states: 1,
            hypotheses: vec![],
            dimension: 1,
            modes: vec![Mode {
                resource_rank: 0,
                flows: vec![],
                interventions: vec![],
                terminal: vec![constant(10.0)],
                resolved_boundary: Some(vec![constant(4.0)]),
            }],
            risk_budgets: vec![],
            truncated_axes: vec![0],
        };
        let state = qvi::State {
            mode: 0,
            coordinates: vec![0.0],
        };
        let versioned = Versioned {
            model: &model,
            version: "computed-once",
        };
        assert_eq!(versioned.version().unwrap(), "computed-once");
        assert_eq!(versioned.terminal(1.0, &state).unwrap(), 10.0);
        assert_eq!(versioned.stopping_value(0.0, &state).unwrap(), Some(4.0));
        assert_eq!(versioned.exit_value(0.0, &state).unwrap(), Some(4.0));
        assert_eq!(versioned.truncated_axes().unwrap(), vec![true]);
        assert!(versioned.time_homogeneous());
        model.modes[0].resolved_boundary = None;
        let versioned = Versioned {
            model: &model,
            version: "computed-once",
        };
        assert_eq!(versioned.stopping_value(0.0, &state).unwrap(), None);
        assert_eq!(versioned.exit_value(0.0, &state).unwrap(), None);
    }
}
