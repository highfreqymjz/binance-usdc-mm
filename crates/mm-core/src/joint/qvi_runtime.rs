//! Versioned continuous-value artifact and authoritative-state binding.
use super::{
    belief_qvi::{
        JointKernel, JointMarkWealth, JointObservation, JointObservationMap, JointPosterior,
        JointQuoteEdgeMap, Model,
    },
    control::{Action, Delivered, Plan},
    controller::{self, Identity},
    qvi::{self, SparseInformationModel},
};
use crate::{
    Result,
    engine::{CommandStatus, State as EngineState},
};
use qvi::cell_enclosure::Interval;
use serde::{Deserialize, Serialize};
pub mod action_outcome;
mod continuation_bound;
mod disposal_bound;
mod window;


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
    /// A received depth covariate, held until the next source packet.
    ExternalDepth,
}
/// Received value of every feature in `features` (None for unobserved
/// resources): what the live kernel conditions on, and what the training
/// exporter records with each batch.
pub fn observed_values(
    features: &[Feature],
    state: &EngineState,
    delivered: &Delivered,
) -> Result<Vec<Option<f64>>> {
    let active = super::parametric::ActiveOrders::from_state(state)?;
    let command_prices = if features.iter().any(|feature| matches!(feature, Feature::CommandPrice { .. })) {
        super::parametric::Execution::pending_command_prices(state)?
    } else {
        Vec::new()
    };
    let mut values = Vec::with_capacity(features.len());
    for feature in features {
        let observed = match feature {
            Feature::SlotPrice { side, index } => active.order(*side, *index)
                .map(|(id, _)| super::parametric::known_order_price(state, id)
                    .map(|price| price as f64 / state.config.contract.units().tick as f64))
                .transpose()?,
            Feature::SlotUnfilledLots { side, index } => Some(
                active.order(*side, *index).map_or(0.0, |(_, order)| {
                    (order.order.total - order.order.filled) as f64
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
                command_prices.get(*index).copied().flatten()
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
                let live = active.order(*side, *rank)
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
    if state.book.bids.len() < levels || state.book.asks.len() < levels {
        return Ok(None);
    }
    // Best-first rows: (price, displayed quantity, sum of own remaining).
    let row = |(&p, &q): (&i64, &i64)| (p, q, 0_i128);
    let mut bids: Vec<_> = state.book.bids.iter().rev().take(levels).map(row).collect();
    let mut asks: Vec<_> = state.book.asks.iter().take(levels).map(row).collect();
    if bids[levels - 1].0 < coverage.bid_floor || asks[levels - 1].0 > coverage.ask_ceiling {
        return Ok(None);
    }
    // Match each order once. Only orders at counted levels are evidence for
    // this feature; invalid or uncertain quantities elsewhere are irrelevant.
    for (id, managed) in &state.orders {
        if managed.order.terminal {
            continue;
        }
        let price = managed.price;
        let matched = match managed.order.side {
            1 => bids
                .binary_search_by(|r| price.cmp(&r.0))
                .ok()
                .map(|i| &mut bids[i]),
            -1 => asks
                .binary_search_by_key(&price, |r| r.0)
                .ok()
                .map(|i| &mut asks[i]),
            _ => None,
        };
        let Some(row) = matched else { continue };
        if state
            .terminal_reports
            .get(id)
            .is_some_and(|r| r.order.generation == managed.generation)
        {
            continue;
        }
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
        row.2 = row
            .2
            .checked_add(remaining)
            .ok_or("own depth quantity overflow")?;
    }
    let outside = |rows: &[(i64, i64, i128)]| -> Result<i128> {
        rows.iter().try_fold(0_i128, |total, &(_, quantity, own)| {
            if quantity < 0 {
                return Err("negative public quantity in depth evidence".into());
            }
            total
                .checked_add((i128::from(quantity) - own).max(0))
                .ok_or_else(|| "aggregate depth quantity overflow".into())
        })
    };
    let b = outside(&bids)?;
    let a = outside(&asks)?;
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
    /// explicit unsupported terminal economics, with no tick-cost substitution.
    #[serde(deserialize_with = "required_exit")]
    pub exit: Option<JointExitContract>,
    /// The one online joint control path: a fixed-T Bellman window rooted at
    /// the live posterior (`window`). Every decision is solved from the
    /// actual b(Z,Θ), X and r over [t, min(t + seconds, T)].
    pub rooted_window: RootedWindowContract,
    /// The generation rules of a generated release: the same validated
    /// generator and fitted market law that compiled every row, so a
    /// frontier state reached online is compiled by the same kernel
    /// (`Artifact::extend_frontier`), not by a new model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<super::generated::GenerationRecipe>,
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
#[derive(Debug, Serialize)]
struct RuntimeActionBinding {
    plan: Plan,
    /// Exact same-K reset with concrete prices and canonical identities bound
    /// to the side-effect-free Core preview. The root expansion reuses it.
    #[serde(skip)]
    successor: Option<JointPosterior>,
    /// Measurements from the same detached preview used to bind the reset.
    #[serde(skip)]
    refusal: Option<String>,
    #[serde(skip)]
    public_post_exposure: Option<Result<()>>,
}

/// Released transition laws with concrete Core FSM prefixes. Maker prefixes
/// are hypothetical and not admitted by this binding. It is not a complete
/// cover of the lawful action domain.
#[derive(Debug)]
struct ActionScope {
    source_mode: usize,
    bindings: std::collections::BTreeMap<String, RuntimeActionBinding>,
    order: Vec<String>,
    omissions: Vec<String>,
}
impl ActionScope {
    fn binding(&self, mode: usize, action_id: &str) -> Result<&RuntimeActionBinding> {
        if mode != self.source_mode {
            return Err("runtime action binding belongs to another control mode".into());
        }
        self.bindings.get(action_id).ok_or_else(|| {
            format!("runtime action binding is unavailable for {mode}/{action_id}").into()
        })
    }

    fn plan(&self, mode: usize, action_id: &str) -> Result<&Plan> {
        Ok(&self.binding(mode, action_id)?.plan)
    }

    fn paired_scope_summary(&self) -> String {
        format!(
            "{} released root actions have Core FSM bindings for valuation; venue lot domains and binding omissions follow",
            self.bindings.len(),
        )
    }

    fn evidence(&self) -> String {
        format!(
            "{} released root actions have Core FSM bindings for valuation, not send authorization; uncalibrated legal actions and their value gap are unknown; omitted release actions: {}",
            self.bindings.len(),
            self.omissions.join(" | ")
        )
    }
}

/// Released coefficients for the invariant, command-free flat continuation.
/// Rates are in incremental wealth per second on the joint model clock.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlatContinuationV1 {
    modes: std::collections::BTreeSet<usize>,
    rates: Option<Interval>,
    growth_axes: Option<std::collections::BTreeSet<usize>>,
    covers_live_wait: bool,
    zero_jump_wealth: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flat_continuation_v1: Option<FlatContinuationV1>,
    /// Incremental wealth of the fixed disposal policy at each exact canonical
    /// posterior in the certified finite closure of the release seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposal_continuation_v1: Option<std::collections::BTreeMap<String, Interval>>,
    /// Immutable absolute origin of every numerical time coordinate in this
    /// release. Authorization deadlines remain integer absolute nanoseconds.
    pub time_origin_ns: u64,
    /// The joint kernel with its rooted window: the only value problem.
    pub joint: JointRuntime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<super::parametric::Execution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_hash: Option<String>,
    pub model: Model,
    /// Scoped economic evidence, with optional calibrated wealth corrections.
    /// A summary never replaces independent risk or execution authorization.
    pub action_evidence_summaries: Vec<ActionEvidenceSummary>,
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
    /// The action domain the release's evidence supports (final design
    /// §5.3): absent, no new-risk action is in the certified domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_support: Option<ActionSupportManifest>,
    /// Present only on an artifact grown online from a generated release
    /// (`Artifact::extend_frontier`). The release's recipe defines every
    /// row of the kernel; compiling a frontier row materializes the same
    /// law, so the artifact keeps the release's identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<ArtifactLineage>,
}
/// The release an online-extended artifact was grown from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactLineage {
    pub release_sha256: String,
    pub release_model_version: String,
    /// The release's joint kernel version. Compiled rows are rows of the
    /// same kernel K (the recipe's) and existing rows never change, so a
    /// filter proof, learning record or proposal bound to K stays bound.
    pub release_kernel_version: String,
    /// Frontier addresses compiled online, in the order they were compiled.
    pub compiled: Vec<usize>,
}
/// Serialized model data with derived caches owned by the same parent.
/// Any mutable borrow invalidates all derived identities and validation data.
/// Installed engine states share this object through Arc without cloning it.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Artifact {
    data: ArtifactData,
    #[serde(skip)]
    identity_cache: std::sync::OnceLock<(String, String)>,
    #[serde(skip)]
    propagation_cache: std::sync::OnceLock<Model>,
    #[serde(skip)]
    action_provenance_cache: std::sync::OnceLock<bool>,
    /// Version of the default joint kernel (`joint_kernel(self.joint)`): a
    /// fingerprint of the whole model and law, computed once.
    #[serde(skip)]
    kernel_version_cache: std::sync::OnceLock<String>,
    #[serde(skip)]
    paired_policy_cache: std::sync::OnceLock<String>,
    /// The static value identity: a fingerprint of the kernel, the exit, the
    /// execution binding and the action evidence, the same for every event.
    #[serde(skip)]
    value_hash_cache: std::sync::OnceLock<std::result::Result<String, String>>,
    /// How this artifact is written where a journal record, a checkpoint or
    /// an archived learning record embeds it ([`wire`]), computed once.
    #[serde(skip)]
    wire_cache: std::sync::OnceLock<WireForm>,
    /// The verdict of [`Artifact::validate`], a function of the immutable
    /// data alone: checked once per artifact, so a release validated where
    /// it was built is not validated again on the single writer.
    #[serde(skip)]
    validation_cache: std::sync::OnceLock<std::result::Result<(), String>>,
    /// [`Artifact::approved_exit_policy_identity`]: a scan of every exit
    /// rule's physical and observation events and a hash of them, the same
    /// for every market record under one installed model.
    #[serde(skip)]
    exit_identity_cache: std::sync::OnceLock<std::result::Result<String, String>>,
    /// [`Artifact::terminal_contract_identity`], asked for every predictor
    /// snapshot (once per market record).
    #[serde(skip)]
    terminal_contract_cache: std::sync::OnceLock<std::result::Result<String, String>>,
    /// The observation map of this artifact's own joint runtime
    /// (`joint_observation_map`), which every own kernel borrows.
    #[serde(skip)]
    observation_map_cache: std::sync::OnceLock<JointObservationMap>,
}
/// The embedded encoding of an artifact. Its own JSON repeats the same
/// kernel rows and Hawkes parameters for every mode and observation, so a
/// record that carries it whole is tens of megabytes; the packed text is
/// the same JSON, deflated. The identity hash is of the plain JSON in both
/// cases and does not depend on this choice.
#[derive(Debug, Clone)]
enum WireForm {
    /// The JSON object itself: an artifact read from a record written
    /// before packing keeps this form, so the record and any checkpoint of
    /// it re-encode to the bytes they were read from.
    Plain,
    /// [`PACKED_PREFIX`] and the base64 of the raw-deflated plain JSON. An
    /// artifact read from packed text keeps that very text, so re-encoding
    /// is byte-identical whatever compressor wrote it.
    Packed(std::sync::Arc<str>),
}
const PACKED_PREFIX: &str = "deflate+base64:";
/// Bound of the inflated plain JSON of one artifact.
const MAXIMUM_PACKED_ARTIFACT_BYTES: u64 = 1 << 30;
impl<'de> Deserialize<'de> for Artifact {
    /// The data's own form (as the transparent serialization writes it),
    /// with repeated kernels and parameter sets held once (`Artifact::new`).
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        ArtifactData::deserialize(deserializer).map(Self::new)
    }
}
impl Artifact {
    pub fn new(mut data: ArtifactData) -> Self {
        // A model as compiled or as parsed repeats a few kernels over
        // thousands of observations: hold each once. A failure here could
        // only be one of serialization and leaves the model as it was,
        // complete and merely unshared.
        let _ = data.model.share_repeated();
        Self::with_data(data)
    }
    /// The artifact of `data` as it is, without re-sharing its kernels: an
    /// online extension's rows are already shared with the artifact it was
    /// grown from, and re-sharing would copy every one of them.
    fn with_data(data: ArtifactData) -> Self {
        let artifact = Self::bare(data);
        artifact.pin_lineage_kernel();
        artifact
    }
    fn pin_lineage_kernel(&self) {
        if let Some(lineage) = &self.data.lineage {
            let _ = self.kernel_version_cache.set(lineage.release_kernel_version.clone());
        }
    }
    fn bare(data: ArtifactData) -> Self {
        Self {
            data,
            identity_cache: std::sync::OnceLock::new(),
            propagation_cache: std::sync::OnceLock::new(),
            action_provenance_cache: std::sync::OnceLock::new(),
            kernel_version_cache: std::sync::OnceLock::new(),
            paired_policy_cache: std::sync::OnceLock::new(),
            value_hash_cache: std::sync::OnceLock::new(),
            wire_cache: std::sync::OnceLock::new(),
            validation_cache: std::sync::OnceLock::new(),
            exit_identity_cache: std::sync::OnceLock::new(),
            terminal_contract_cache: std::sync::OnceLock::new(),
            observation_map_cache: std::sync::OnceLock::new(),
        }
    }
    fn wire_form(&self) -> Result<WireForm> {
        use base64::Engine as _;
        if let Some(form) = self.wire_cache.get() {
            return Ok(form.clone());
        }
        let mut encoder = std::io::BufWriter::with_capacity(
            1 << 16,
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast()),
        );
        serde_json::to_writer(&mut encoder, self).map_err(|e| e.to_string())?;
        let deflated = encoder
            .into_inner()
            .map_err(|e| e.to_string())?
            .finish()
            .map_err(|e| e.to_string())?;
        let mut text = String::with_capacity(PACKED_PREFIX.len() + deflated.len() / 3 * 4 + 4);
        text.push_str(PACKED_PREFIX);
        base64::engine::general_purpose::STANDARD.encode_string(&deflated, &mut text);
        Ok(self
            .wire_cache
            .get_or_init(|| WireForm::Packed(text.into()))
            .clone())
    }
    /// Computes the embedded encoding now, off the single writer: a clone
    /// of this artifact (the installation event, the installed state)
    /// carries it, and journaling the installation then copies a string
    /// instead of encoding the whole model.
    pub fn prepare_wire(&self) -> Result<()> {
        self.wire_form().map(|_| ())
    }
    /// The artifact as a journal record, checkpoint or archived learning
    /// record embeds it.
    pub fn to_wire_value(&self) -> Result<serde_json::Value> {
        match self.wire_form()? {
            WireForm::Plain => serde_json::to_value(self).map_err(|e| e.to_string()),
            WireForm::Packed(text) => Ok(serde_json::Value::String(text.as_ref().to_owned())),
        }
    }
    /// Inverse of [`Self::to_wire_value`]; also reads the plain object of
    /// records written before packing.
    pub fn from_wire_value(value: serde_json::Value) -> Result<Self> {
        use base64::Engine as _;
        use std::io::Read as _;
        let serde_json::Value::String(text) = value else {
            let artifact: Self = serde_json::from_value(value).map_err(|e| e.to_string())?;
            let _ = artifact.wire_cache.set(WireForm::Plain);
            return Ok(artifact);
        };
        let body = text
            .strip_prefix(PACKED_PREFIX)
            .ok_or("embedded artifact text has no known encoding")?;
        let deflated = base64::engine::general_purpose::STANDARD
            .decode(body)
            .map_err(|e| format!("embedded artifact: {e}"))?;
        let mut plain = Vec::new();
        flate2::read::DeflateDecoder::new(deflated.as_slice())
            .take(MAXIMUM_PACKED_ARTIFACT_BYTES + 1)
            .read_to_end(&mut plain)
            .map_err(|e| format!("embedded artifact: {e}"))?;
        if plain.len() as u64 > MAXIMUM_PACKED_ARTIFACT_BYTES {
            return Err("embedded artifact exceeds its inflated size bound".into());
        }
        let artifact: Self =
            serde_json::from_slice(&plain).map_err(|e| format!("embedded artifact: {e}"))?;
        let _ = artifact.wire_cache.set(WireForm::Packed(text.into()));
        Ok(artifact)
    }
    fn invalidate(&mut self) {
        self.wire_cache.take();
        self.validation_cache.take();
        self.exit_identity_cache.take();
        self.terminal_contract_cache.take();
        self.observation_map_cache.take();
        self.identity_cache.take();
        self.propagation_cache.take();
        self.action_provenance_cache.take();
        self.kernel_version_cache.take();
        self.paired_policy_cache.take();
        self.value_hash_cache.take();
        self.pin_lineage_kernel();
    }
    /// Scope of the paired Bellman comparison. Excluding the calibration
    /// report label lets an offline report bind the fitted policy it qualifies.
    pub fn paired_policy_identity(&self) -> Result<String> {
        if let Some(identity) = self.paired_policy_cache.get() {
            return Ok(identity.clone());
        }
        let mut model = self.model.clone();
        model.calibration_version.clear();
        let mut kernel = self.joint_kernel(&self.joint);
        kernel.model = &model;
        let identity = controller::fingerprint(&(
            window::PAIRED_POLICY_VERSION,
            qvi::SparseInformationModel::version(&kernel)?,
            self.validate_joint_exit_contract(&self.joint)?,
            self.time_origin_ns,
            self.expires_ns,
            &self.joint.rooted_window,
            &self.baseline_action,
            &self.contract_hash,
            &self.execution,
        ))?;
        Ok(self.paired_policy_cache.get_or_init(|| identity).clone())
    }
    /// Version of `joint_kernel(runtime)`, cached when `runtime` is this
    /// artifact's own joint runtime (the only kernel the hot path uses).
    pub(crate) fn current_joint_kernel_version(&self) -> Result<String> {
        self.joint_kernel_version(&self.joint)
    }

    pub(crate) fn joint_kernel_version(&self, runtime: &JointRuntime) -> Result<String> {
        // The kernel keeps its own version when it is this artifact's own
        // (`JointKernel::version_cache`).
        qvi::SparseInformationModel::version(&self.joint_kernel(runtime))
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
/// Serde adapters for the fields that embed an artifact in a journal record
/// or a checkpoint (`#[serde(with = ...)]`): [`Artifact::to_wire_value`] and
/// [`Artifact::from_wire_value`].
pub mod wire {
    use super::{Artifact, WireForm};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    fn write<S: Serializer>(artifact: &Artifact, serializer: S) -> Result<S::Ok, S::Error> {
        match artifact.wire_form().map_err(serde::ser::Error::custom)? {
            WireForm::Plain => artifact.serialize(serializer),
            WireForm::Packed(text) => serializer.serialize_str(&text),
        }
    }
    fn read<E: serde::de::Error>(value: serde_json::Value) -> Result<Artifact, E> {
        Artifact::from_wire_value(value).map_err(E::custom)
    }
    pub mod boxed {
        use super::*;
        pub fn serialize<S: Serializer>(
            artifact: &Box<Artifact>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            write(artifact, serializer)
        }
        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Box<Artifact>, D::Error> {
            read(serde_json::Value::deserialize(deserializer)?).map(Box::new)
        }
    }
    /// A required, nullable field: absent is an error, as for every other
    /// optional member of the committed state.
    pub mod shared_option {
        use super::*;
        use std::sync::Arc;
        pub fn serialize<S: Serializer>(
            artifact: &Option<Arc<Artifact>>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            match artifact {
                None => serializer.serialize_none(),
                Some(artifact) => write(artifact, serializer),
            }
        }
        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<Arc<Artifact>>, D::Error> {
            match serde_json::Value::deserialize(deserializer)? {
                serde_json::Value::Null => Ok(None),
                value => read(value).map(|artifact| Some(Arc::new(artifact))),
            }
        }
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
impl ActionSupportManifest {
    fn validate(&self) -> Result<()> {
        if self.maximum_order_lots <= 0
            || !self.maximum_level_share.is_finite()
            || self.maximum_level_share <= 0.0
            || self.maximum_level_share > 1.0
            || self.evidence_sha256.len() != 64
            || !self
                .evidence_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || self
                .exit_ticks
                .is_some_and(|ticks| !ticks.is_finite() || ticks <= 0.0)
        {
            return Err("invalid action support manifest".into());
        }
        let allowed = ["post", "amend", "cancel", "reduce"];
        let mut kinds = std::collections::BTreeSet::new();
        if self.kinds.is_empty()
            || self
                .kinds
                .iter()
                .any(|kind| !allowed.contains(&kind.as_str()) || !kinds.insert(kind.as_str()))
        {
            return Err("action support kinds must be unique supported command kinds".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionEvidenceSummary {
    pub mode: usize,
    pub action_id: String,
    pub template_sha256: String,
    pub report_sha256: String,
    pub valid_from_ns: u64,
    pub valid_until_ns: u64,
    /// Frozen, held-out paired wealth evidence. Coverage alone cannot supply
    /// a bound on dispatch timing, selection bias or exit losses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comparisons: Vec<PairedWealthEvidence>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedWealthEvidence {
    pub policy_sha256: String,
    pub baseline: String,
    pub candidate: String,
    pub coordinates: Vec<Interval>,
    /// Complete per-state range for the difference, including escaped states.
    pub payoff_range: Interval,
    /// Signed interval for actual paired liquidation wealth minus the
    /// frozen numerical forecast. Includes the mesh, dispatch, population
    /// and selection effects, live feedback, fees, funding and disposal.
    /// A complete numerical support range can be published before calibration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_error: Option<Interval>,
    /// Reference to an external report for audit. It does not supply the
    /// verified suffix required by the live path-risk gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_risk: Option<PairedPathRiskEvidence>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedPathRiskEvidence {
    /// Claimed scope of the external report.
    pub scope_sha256: String,
    /// Digest for locating the report. The digest cannot certify its contents.
    pub proof_sha256: String,
    pub breach_probability: Interval,
}

impl qvi::RootComparison {
    fn qualified_improvement(&self, candidate: &qvi::RootActionComparison) -> Option<f64> {
        if self.protection_due || candidate.prefix_risk_refusal.is_some() {
            return None;
        }
        let delta = candidate.qualified_delta
            .filter(|delta| candidate.statistical_report.is_some() && delta.lower > 0.0)?;
        // Statistical coverage says nothing about the actual executability
        // of either arm. The claimed improvement still needs a live baseline.
        self.candidates.iter().any(|reference| {
            reference.action == self.baseline && reference.prefix_risk_refusal.is_none()
        }).then_some(delta.lower)
    }

    fn eligible_improvement(&self, candidate: &qvi::RootActionComparison) -> Option<f64> {
        if Artifact::adds_risk(&candidate.plan)
            && !candidate.same_policy_path_risk.is_some_and(|risk| risk.upper == 0.0)
        {
            return None;
        }
        self.qualified_improvement(candidate)
    }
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
        for pair in &self.comparisons {
            pair.payoff_range.validate()?;
            if let Some(calibration) = pair.calibration_error {
                calibration.validate()?;
            }
            if let Some(proof) = &pair.path_risk {
                proof.breach_probability.validate()?;
                if proof.breach_probability.lower < 0.0 || proof.breach_probability.upper > 1.0
                    || [&proof.scope_sha256, &proof.proof_sha256].iter().any(|hash| {
                        hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                {
                    return Err("invalid paired path risk evidence".into());
                }
            }
            for coordinate in &pair.coordinates {
                coordinate.validate()?;
            }
            if pair.policy_sha256.len() != 64
                || !pair.policy_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                || pair.baseline.is_empty()
                || pair.candidate != self.action_id
            {
                return Err("invalid paired wealth evidence scope".into());
            }
        }
        Ok(())
    }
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
    #[serde(default)]
    pub path_risk: ReadinessConclusion,
    pub authorized: ReadinessConclusion,
    /// An authorized identification order (`RiskMandate::identification`):
    /// new risk whose only refusals are the economic and own-execution
    /// qualifications it exists to obtain, funded by the experiment budget.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub identification: bool,
}
impl ReadinessCertificate {
    /// Whether the candidate may go to the send path (review of 2026-11-15
    /// §9; final design §7.5, §13.3). Not adding risk is not the same as
    /// safe to send in any account state, so there are three lanes:
    /// - new Maker risk (a post or an amend in the plan): every one of the
    ///   six conclusions, including value and full-horizon physical risk;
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
            let safe = [&self.observation, &self.belief, &self.path_risk, &self.authorized]
                .into_iter()
                .all(ReadinessConclusion::ready);
            // An identification order needs every safety conclusion; the
            // value and action qualifications are what it is for.
            safe && (self.identification || (self.value.ready() && self.action.ready()))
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
            ("FullHorizonPathRisk", &self.path_risk),
            ("Authorized", &self.authorized),
        ]
        .into_iter()
        .filter_map(|(name, conclusion)| conclusion.reason().map(|r| format!("{name}: {r}")))
        .collect::<Vec<_>>()
        .join("; ")
    }
}
/// Only the proof committed at the exact canonical endpoint is transportable
/// to the value root. In particular, an unproved headroom rebind is not that
/// endpoint, even if the nominal state remains inside the released domain.
fn conditioned_control_measure<'a>(
    core: &'a EngineState,
    posterior: &JointPosterior,
    kernel: &JointKernel<'_>,
) -> Result<
    Option<(
        &'a crate::engine::LikelihoodRecord,
        &'a super::belief_qvi::projection::FilteredFspEnclosure,
    )>,
> {
    let Some(record) = &core.continuous_likelihood else {
        return Ok(None);
    };
    if record.time != posterior.time || record.operator_error.filtered_fsp.is_none() {
        return Ok(None);
    }
    Ok(record
        .operator_error
        .conditioned_measure(&kernel.version()?, &controller::fingerprint(posterior)?)?
        .map(|proof| (record, proof)))
}

/// Binds durable decisions to the readiness and joint valuation semantics.
pub const PROPOSAL_REPLAY_VERSION: u32 = 74;

fn deserialize_proposal_replay_version<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<u32, D::Error> {
    let version = u32::deserialize(deserializer)?;
    if version != PROPOSAL_REPLAY_VERSION {
        return Err(serde::de::Error::custom(format!(
            "unsupported proposal replay version {version}; expected {PROPOSAL_REPLAY_VERSION}"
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
    /// Replay identity of the evaluated posterior, exact plans and root
    /// decision; distinct from the immutable send-gate value contract.
    pub joint_solution_hash: String,
    pub feedback_cancel_ttl_ns: u64,
    pub decision: qvi::Decision,
    pub plan: Plan,
    #[serde(default)]
    pub readiness: ReadinessCertificate,
}
/// Identity of the selected root action and the actual review policy. The
/// solution digest also commits to the held flow and the Core-bound root.
fn feedback_candidate_hash(
    decision: &qvi::Decision,
    plan: &Plan,
    solution: &str,
    cancel_ttl_ns: u64,
) -> Result<String> {
    controller::fingerprint(&(
        "joint-feedback-candidate-v1", window::ONLINE_POLICY_VERSION, solution,
        decision.time.to_bits(), decision.next_review.to_bits(), &decision.choice, plan,
        cancel_ttl_ns,
    ))
}
impl Proposal {
    pub(crate) fn feedback_candidate_hash(&self) -> Result<String> {
        feedback_candidate_hash(
            &self.decision, &self.plan, &self.joint_solution_hash, self.feedback_cancel_ttl_ns,
        )
    }

    pub fn readiness_disposition(&self) -> ReadinessDisposition {
        if !self.readiness.observation.ready()
            || !self.readiness.belief.ready()
            || !self.readiness.value.ready()
        {
            ReadinessDisposition::ModelUnavailable
        } else if self.readiness.risk_increasing && !self.readiness.path_risk.ready() {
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
/// Root path resources. The quantity is the modeled branch coordinate, not
/// an inferred account position. Public-only input supplies no other account
/// resources. If a snapshot is present it must reconcile, not fall back.
pub fn root_path_risk(
    contract: &crate::risk::PathRiskContract,
    state: &EngineState,
    at_seconds: f64,
    quantity_atoms: i64,
) -> Result<crate::risk::PathRiskState> {
    if contract.money_decimals != state.config.contract.money_decimals {
        return Err("path risk: account and model money units differ".into());
    }
    let Some(health) = state.health.as_ref() else {
        return crate::risk::PathRiskState::without_account(contract, at_seconds, quantity_atoms);
    };
    if quantity_atoms != health.reconciled_position || quantity_atoms != state.ledger.position {
        return Err("path risk: branch, account and ledger positions do not reconcile".into());
    }
    account_path_risk(contract, state, health, at_seconds)
}

/// Physical path resources of the actual reconciled account (design §6.5).
/// A snapshot supplies a position and an enclosure of trading wealth. Its
/// one-sided isolated equity is not a two-sided margin observation. Holding
/// age and exposure before this state are unknown, never zero.
fn account_path_risk(
    contract: &crate::risk::PathRiskContract,
    state: &EngineState,
    health: &crate::engine::AccountHealth,
    at_seconds: f64,
) -> Result<crate::risk::PathRiskState> {
    if contract.isolated_margin.is_some() && health.position_equity.is_none() {
        return Err("isolated margin law on a cross-margined account".into());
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

/// Review prefix: execution facts and committed source progress. A timer
/// that only filters covered silence does not advance a source watermark.
pub fn feedback_execution_signature(state: &EngineState) -> Result<String> {
    controller::fingerprint(&(
        mode_signature(state)?,
        state.continuous_state.as_ref().map(|information| information.mode),
        &state.source_sequences,
        &state.public_sources,
    ))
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
type ExitKey = (u64, Vec<u8>);
struct JointExitPolicy<'a> {
    kernel: JointKernel<'a>,
    artifact: &'a Artifact,
    contract: &'a JointExitContract,
}
impl JointExitPolicy<'_> {
    fn flat_mode(&self, mode: usize) -> Result<bool> {
        use super::parametric::SideState;
        let mode = self.kernel.law.catalog.get(mode).ok_or(qvi::OUTSIDE_SUPPORT)?;
        Ok(mode.inventory_lots == 0
            && mode.commands.is_empty()
            && mode.sides.iter().all(|(_, side)| matches!(side, SideState::Empty)))
    }

    fn resolved(&self, posterior: &JointPosterior) -> Result<bool> {
        if !self.flat_mode(posterior.known_mode)?
            || posterior.known_order_keys.iter().any(Option::is_some)
            || !posterior.known_commands.is_empty()
            || !posterior.terminal_claims.is_empty()
        {
            return Ok(false);
        }
        for branch in &posterior.branches {
            if !self.flat_mode(branch.state.mode)?
                || branch.physical_quantity(self.kernel.law)? != 0
                || branch.execution.as_ref().is_some_and(|state| {
                    state.inventory_lots != 0 || !state.commands.is_empty()
                        || state.sides.iter().any(|(_, side)| !matches!(side, super::parametric::SideState::Empty))
                })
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
    /// The approved flow held after committing a disposal action, before
    /// and during its attempt, until the next observable decision.
    fn held_flow(&self, prepared: &JointPosterior) -> Result<&str> {
        let rule = self.contract.rules.iter()
            .find(|rule| rule.mode == prepared.known_mode)
            .ok_or("disposal has no continuation for its prepared mode")?;
        if !self.kernel.model.modes[prepared.known_mode].flows.iter()
            .any(|flow| flow.id == rule.action_id)
            || !self.kernel.supports_action(prepared, &rule.action_id)?
        {
            return Err("disposal prepared state has no executable held g flow".into());
        }
        Ok(&rule.action_id)
    }

    fn check_action(&self, state: &JointPosterior, action: &str) -> Result<()> {
        use super::parametric::{SideState, TemplateAction};
        let known = self
            .kernel
            .model
            .modes
            .get(state.known_mode)
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        if known.flows.iter().any(|flow| flow.id == action) {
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
                                return Err(format!("{}: qvi_runtime:{}", qvi::OUTSIDE_SUPPORT, line!()).into());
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
impl JointExitPolicy<'_> {
    fn validate_state(&self, time: f64, state: &JointPosterior) -> Result<()> {
        self.kernel.validate_state(time, state)
    }
    fn terminal(&self, time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        if !self.resolved(state)? {
            if time == self.contract.dispose_until
                && self.contract.tail.is_some()
                && let Some(interval) = self.finite_disposal_value(state)?
            {
                return window::enclosed_leaf(interval.lower, interval.upper)
                    .ok_or_else(|| EXIT_TAIL_SCOPE.into());
            }
            return Err(EXIT_TAIL_SCOPE.into());
        }
        // Wealth through liquidation is already in the same-K edge rewards.
        // With no remaining physical claim, future incremental wealth is zero.
        Ok(qvi::SparseTerminal {
            value: 0.0,
            error: Some(0.0),
        })
    }

    fn finite_disposal_value(&self, state: &JointPosterior) -> Result<Option<Interval>> {
        let own_policy = self.artifact.joint.exit.as_ref().is_some_and(|g| std::ptr::eq(g, self.contract))
            && std::ptr::eq(&self.artifact.joint.law, self.kernel.law)
            && std::ptr::eq(&self.artifact.model, self.kernel.model)
            && matches!(self.artifact.validation_cache.get(), Some(Ok(())));
        let table = own_policy.then_some(self.artifact.disposal_continuation_v1.as_ref()).flatten();
        self.with_stationary_state(state, |policy, state| policy.stationary_disposal_value(state, table))
    }

    fn with_stationary_state<R>(&self, state: &JointPosterior,
        calculate: impl FnOnce(&JointExitPolicy<'_>, &JointPosterior) -> Result<Option<R>>,
    ) -> Result<Option<R>> {
        if self.kernel.law.path_risk.is_none() {
            return calculate(self, state);
        }
        // The finite calculation prices the fixed g. Its action depends on
        // the observed mode and its rates/resets/wealth do not read the path
        // monitor. Strip just that passive label for the incremental value
        // calculation. Requests, model risk budgets and execution constraints
        // are still checked by the stationary extractor.
        if state.branches.len() != 1
            || self.kernel.law.request_headroom_axis.is_some()
            || !self.kernel.model.risk_budgets.is_empty()
        {
            return Ok(None);
        }
        self.validate_state(state.time, state)?;
        let mut projected_law = self.kernel.law.clone();
        projected_law.path_risk = None;
        let projected_kernel = JointKernel {
            law: &projected_law,
            observation: self.kernel.observation.clone(),
            // Another law: not the artifact's own kernel.
            version_cache: None,
            ..self.kernel
        };
        let projected_policy = JointExitPolicy {
            kernel: projected_kernel,
            artifact: self.artifact,
            contract: self.contract,
        };
        let mut projected = state.clone();
        projected.branches[0].path_risk = None;
        calculate(&projected_policy, &projected)
    }

    fn stationary_disposal_value(&self, state: &JointPosterior, table: Option<&std::collections::BTreeMap<String, Interval>>) -> Result<Option<Interval>> {
        if let Some(values) = table
            && let Some(canonical) = FiniteJointProof::canonical(&self.kernel, state)?
            && let Some(value) = values.get(&controller::fingerprint(&canonical)?)
        {
            return Ok(Some(*value));
        }
        let Some((_, proof)) = FiniteJointProof::disposal(self, state)? else {
            return Ok(None);
        };
        Ok(proof.first().copied())
    }

}

struct FiniteImpulse {
    destination: usize,
    reward: Interval,
}

/// Verify a closed, fully observed finite domain for the fixed disposal law.
struct FiniteJointProof;
impl FiniteJointProof {
    fn canonical(
        kernel: &JointKernel<'_>,
        state: &JointPosterior,
    ) -> Result<Option<JointPosterior>> {
        if kernel.law.path_risk.is_some()
            || kernel.law.request_headroom_axis.is_some()
            || !state.known_commands.is_empty()
            || kernel.model.hidden_states != 1
            || state.branches.len() != 1
            || state.branches[0].mass != 1.0
            || state.branches[0].covariance.is_some()
            || state.known_commands != state.branches[0].commands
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
        normalized.branches[0].reset_accrued_wealth();
        normalized.consumed.clear();
        normalized.completed_commands.clear();
        normalized.confirmed_completions.clear();
        kernel.validate_state(0.0, &normalized)?;
        Ok(Some(normalized))
    }
    fn impulse(
        kernel: &JointKernel<'_>,
        source: &JointPosterior,
        spec: &super::belief_qvi::InterventionSpec,
    ) -> Result<Option<(JointPosterior, Interval)>> {
        use super::belief_qvi::enclosure::FieldEnclosure;
        if kernel.mark_wealth.is_some() {
            return Ok(None);
        }
        let point: Vec<_> = source
            .known_coordinates
            .iter()
            .copied()
            .map(Interval::point)
            .collect();
        let FieldEnclosure::Known(reward) = spec.wealth.enclose(&point)? else {
            return Ok(None);
        };
        let image = spec.reset.enclose(&point)?;
        let step = kernel.selected_action(source.time, 0.0, source, &spec.id)?;
        let mut steps = step.outcomes.into_iter();
        let Some(outcome) = steps.next() else {
            return Ok(None);
        };
        if steps.next().is_some()
            || outcome.duration != 0.0
            || outcome.probability != 1.0
            || outcome.state.time != source.time
            || !outcome.reward.is_finite()
            || outcome.reward < reward.lower
            || outcome.reward > reward.upper
            || outcome.state.known_mode != image.mode
            || image.coordinates.len() != outcome.state.known_coordinates.len()
            || image.coordinates
                .iter()
                .zip(&outcome.state.known_coordinates)
                .any(|(interval, &coordinate)| *interval != Interval::point(coordinate))
            || kernel.intervention_rank(&outcome.state)? >= kernel.intervention_rank(source)?
        {
            return Ok(None);
        }
        Ok(Some((outcome.state, reward)))
    }

    fn disposal(
        policy: &JointExitPolicy<'_>,
        seed: &JointPosterior,
    ) -> Result<Option<(Vec<JointPosterior>, Vec<Interval>)>> {
        let kernel = &policy.kernel;
        if policy.artifact.binding.features.iter().any(|feature| {
            matches!(
                feature,
                Feature::Time
                    | Feature::MarketAge
                    | Feature::MarkReceiptAge
                    | Feature::IntentAge { .. }
            )
        })
        {
            return Ok(None);
        }
        let Some(seed) = Self::canonical(kernel, seed)? else {
            return Ok(None);
        };
        let mut states = vec![seed];
        let mut index = std::collections::BTreeMap::new();
        index.insert(kernel.state_key(0.0, &states[0])?, 0);
        let mut rows = Vec::new();
        let mut impulses = Vec::new();
        let limits = &policy.contract.options;
        let mut position = 0;
        let mut count = 0_usize;
        while position < states.len() {
            let source = states[position].clone();
            let mode = &kernel.model.modes[source.known_mode];
            if policy.resolved(&source)? {
                rows.push(std::collections::BTreeMap::new());
                impulses.push(std::collections::BTreeMap::new());
                position += 1;
                continue;
            }
            let Some(rule) = policy.contract.rules.iter().find(|r| r.mode == source.known_mode) else {
                return Ok(None);
            };
            let mut add_successor = |next: &JointPosterior| -> Result<Option<usize>> {
                let Some(next) = Self::canonical(kernel, next)? else {
                    return Ok(None);
                };
                count = count.checked_add(1).ok_or(qvi::COMPUTE_DEADLINE)?;
                if count > limits.maximum_outcomes {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                let key = kernel.state_key(0.0, &next)?;
                if let Some(&at) = index.get(&key) {
                    return Ok(Some(at));
                }
                let at = states.len();
                if at >= limits.maximum_states {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                index.insert(key, at);
                states.push(next);
                Ok(Some(at))
            };
            let mut source_rows = std::collections::BTreeMap::new();
            let mut source_impulses = std::collections::BTreeMap::new();
            for flow in mode.flows.iter().filter(|f| f.id == rule.action_id) {
                if source_rows.len() == limits.maximum_actions {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                let Some(row) = kernel.finite_generator_row(&source, &flow.id)? else {
                    return Ok(None);
                };
                for edge in &row.rates {
                    if add_successor(&edge.state)?.is_none() {
                        return Ok(None);
                    }
                }
                source_rows.insert(flow.id.clone(), row);
            }
            for spec in mode.interventions.iter().filter(|a| a.id == rule.action_id) {
                if source_rows.len() + source_impulses.len() == limits.maximum_actions {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                let Some((next, reward)) = Self::impulse(kernel, &source, spec)? else {
                    return Ok(None);
                };
                let Some(destination) = add_successor(&next)? else {
                    return Ok(None);
                };
                source_impulses.insert(spec.id.clone(), FiniteImpulse { destination, reward });
            }
            if source_rows.is_empty() && source_impulses.is_empty() {
                return Ok(None);
            }
            rows.push(source_rows);
            impulses.push(source_impulses);
            position += 1;
        }
        // Embedded jump chain of the actual fixed g. Resolved states have
        // zero continuation even if the operating process has outgoing rows.
        let zero = Interval::point(0.0);
        let mut transition = Vec::with_capacity(states.len());
        let mut reward = Vec::with_capacity(states.len());
        let mut live = Vec::with_capacity(states.len());
        let mut tail_edges = 0usize;
        for ((state, rows), impulses) in states.iter().zip(&rows).zip(&impulses) {
            if policy.resolved(state)? {
                transition.push(Vec::new());
                reward.push(zero);
                live.push(zero);
                continue;
            }
            let Some(tail) = &policy.contract.tail else {
                return Ok(None);
            };
            if states.len() > tail.maximum_states {
                return Err(qvi::COMPUTE_DEADLINE.into());
            }
            let Some(rule) = policy
                .contract
                .rules
                .iter()
                .find(|rule| rule.mode == state.known_mode)
            else {
                return Ok(None);
            };
            policy.check_action(state, &rule.action_id)?;
            if let Some(impulse) = impulses.get(&rule.action_id) {
                tail_edges = tail_edges.checked_add(1).ok_or(qvi::COMPUTE_DEADLINE)?;
                if tail_edges > tail.maximum_outcomes {
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                transition.push(vec![(impulse.destination, Interval::point(1.0))]);
                reward.push(impulse.reward);
                live.push(Interval::point(1.0));
                continue;
            }
            let Some(row) = rows.get(&rule.action_id) else {
                return Ok(None);
            };
            tail_edges = tail_edges
                .checked_add(row.rates.len())
                .ok_or(qvi::COMPUTE_DEADLINE)?;
            if tail_edges > tail.maximum_outcomes {
                return Err(qvi::COMPUTE_DEADLINE.into());
            }
            let hazard = row
                .rates
                .iter()
                .try_fold(zero, |sum, edge| sum.add(edge.rate))?;
            if hazard.lower <= 0.0 {
                return Ok(None);
            }
            let mut cash = Interval::point(row.operating_rate).div_positive(hazard)?;
            let mut successors = Vec::with_capacity(row.rates.len());
            for edge in &row.rates {
                let Some(next) = Self::canonical(kernel, &edge.state)? else {
                    return Ok(None);
                };
                let at = *index
                    .get(&kernel.state_key(0.0, &next)?)
                    .ok_or("fixed disposal escaped closure")?;
                let mut probability = edge.rate.div_positive(hazard)?;
                probability.lower = probability.lower.max(0.0);
                probability.upper = probability.upper.min(1.0);
                cash = cash.add(probability.mul(Interval::point(edge.reward))?)?;
                successors.push((at, probability));
            }
            transition.push(successors);
            reward.push(cash);
            live.push(Interval::point(1.0));
        }
        let values = disposal_bound::solve(transition, reward, live, policy.contract.tail.as_ref())?;
        Ok(Some((states, values)))
    }
}
impl Artifact {
    /// Compile the frontier states `frontier` with the release's own
    /// generator and fitted market law (`JointRuntime::recipe`): each
    /// becomes a full row (transitions, actions, activations, exit rule),
    /// and every state those rows reach for the first time is appended as
    /// a new frontier row. Existing addresses keep their meaning, so the
    /// live posterior stays valid. Deterministic in (artifact, frontier),
    /// so a journal replays it exactly. The catalog capacity is the
    /// generator's state budget; beyond it the extension is refused as a
    /// compute deadline.
    /// The laws this artifact values with that real evidence has not
    /// identified (`belief_qvi::LawProvenance::NotIdentified`): they value
    /// in Shadow, and they block every risk-increasing action.
    pub fn unidentified_laws(&self) -> Vec<String> {
        match &self.joint.recipe {
            Some(recipe) => recipe.generator.unidentified_laws(),
            None => match &self.joint.law.delivery.provenance {
                super::belief_qvi::LawProvenance::NotIdentified { reason } => {
                    vec![format!("notification delivery: {reason}")]
                }
                super::belief_qvi::LawProvenance::Fitted { .. } => vec![],
            },
        }
    }
    /// The compiled rows an online artifact holds beyond the frontier.
    pub fn compiled_rows(&self) -> usize {
        self.model.modes.len() - self.joint.law.frontier.len()
    }
    /// The compute budget of compiled rows: the release's own materialized
    /// state budget (`JointGeneration::materialized_states`), the number of
    /// rows the build itself was sized to hold.
    pub fn compiled_row_budget(&self) -> Option<usize> {
        self.joint
            .recipe
            .as_ref()
            .and_then(|recipe| recipe.generator.joint.as_ref())
            .map(|joint| joint.materialized_states)
    }
    /// Return the compiled rows of `states` to frontier stubs: a cache
    /// eviction. Their addresses and identities stay; no posterior mass may
    /// be on them (the caller keeps every state the live posterior
    /// occupies); `extend_frontier` recompiles the same rows from the recipe
    /// when they are reached again. Deterministic in (artifact, states).
    pub fn evict_rows(&self, states: &[usize]) -> Result<Self> {
        let _timer = super::qvi::profile::stage(super::qvi::profile::Stage::RowEviction);
        use super::generated;
        self.validate()?;
        let recipe = self
            .joint
            .recipe
            .as_ref()
            .ok_or("artifact carries no generation recipe; its rows cannot be evicted")?;
        let mut evicted = states.to_vec();
        evicted.sort_unstable();
        evicted.dedup();
        let law = &self.joint.law;
        if evicted.is_empty()
            || evicted.iter().any(|&m| m >= law.catalog.len() || law.is_frontier(m))
        {
            return Err("eviction names a state that is not a compiled row".into());
        }
        let catalog = self
            .execution
            .as_ref()
            .and_then(|execution| execution.catalog.as_ref())
            .ok_or("generated artifact lacks its execution catalog")?;
        let stubs = generated::frontier_stubs(recipe, catalog, &evicted)?;
        let (release_sha256, release_model_version) = self.identity()?;
        let release_kernel_version = self.current_joint_kernel_version()?;
        let gone = |mode: usize| evicted.binary_search(&mode).is_ok();
        let mut data = self.data.clone();
        let ArtifactData { joint, execution, model, lineage, .. } = &mut data;
        let execution = execution.as_mut().ok_or("generated artifact lacks its execution")?;
        let exit = joint.exit.as_mut().ok_or("generated artifact lacks its exit contract")?;
        let law = &mut joint.law;
        // Physical rows and their sweep masses stay aligned.
        let (events, masses): (Vec<_>, Vec<_>) = law
            .events
            .iter()
            .cloned()
            .zip(law.sweep_masses.iter().copied())
            .filter(|(event, _)| !gone(event.mode))
            .unzip();
        law.events = events.into();
        law.sweep_masses = masses;
        law.other_events.retain(|row| !gone(row.mode));
        law.interventions.retain(|row| !gone(row.mode));
        law.command_activations.retain(|row| !gone(row.mode));
        law.local_execution.retain(|row| !gone(row.mode));
        execution.templates.retain(|template| !gone(template.mode));
        exit.rules.retain(|rule| !gone(rule.mode));
        for (mode, stub) in stubs {
            model.modes[mode] = stub.kernel.into();
            law.order_price_fields[mode] = stub.bindings.order_price_fields;
            law.command_price_fields[mode] = stub.bindings.command_price_fields;
            execution.templates.extend(stub.bindings.templates);
        }
        law.frontier.extend(evicted.iter().copied());
        law.frontier.sort_unstable();
        law.frontier.dedup();
        model.execution_hash = Some(controller::fingerprint(&*execution)?);
        lineage.get_or_insert_with(|| ArtifactLineage {
            release_sha256,
            release_model_version,
            release_kernel_version,
            compiled: vec![],
        });
        let changed: std::collections::BTreeSet<usize> = evicted.iter().copied().collect();
        let artifact = Self::with_data(data);
        artifact.validate_extension(&changed)?;
        Ok(artifact)
    }
    pub fn extend_frontier(&self, frontier: &[usize]) -> Result<Self> {
        let _timer = super::qvi::profile::stage(super::qvi::profile::Stage::FrontierExtension);
        use super::generated;
        let recipe = self
            .joint
            .recipe
            .as_ref()
            .ok_or("artifact carries no generation recipe; its frontier cannot be compiled")?;
        let capacity = recipe
            .generator
            .joint
            .as_ref()
            .ok_or("generation recipe lacks its joint contract")?
            .options
            .maximum_states;
        // The extension validates only what it changes: the base must be
        // valid as a whole (cached after the first check).
        self.validate()?;
        let law = &self.joint.law;
        let mut requested = frontier.to_vec();
        requested.sort_unstable();
        requested.dedup();
        if requested.is_empty() || requested.iter().any(|&m| !law.is_frontier(m)) {
            return Err("frontier extension names a state that is not on the frontier".into());
        }
        let catalog = self
            .execution
            .as_ref()
            .and_then(|execution| execution.catalog.as_ref())
            .ok_or("generated artifact lacks its execution catalog")?;
        if catalog.structured_modes.len() != law.catalog.len()
            || law.catalog.len() != self.model.modes.len()
            || self.binding.mode_signatures.len() != self.model.modes.len()
        {
            return Err("execution catalog, joint law and model disagree on the states".into());
        }
        let extension = generated::extend_frontier(recipe, catalog, &requested, capacity, law.fifo.is_none())?;
        let (release_sha256, release_model_version) = self.identity()?;
        let release_kernel_version = self.current_joint_kernel_version()?;
        let mut data = self.data.clone();
        let zero_loss = generated::terminal_loss(&recipe.generator);
        let ArtifactData { joint, execution, model, binding, lineage, .. } = &mut data;
        let execution = execution.as_mut().ok_or("generated artifact lacks its execution")?;
        let exit = joint.exit.as_mut().ok_or("generated artifact lacks its exit contract")?;
        let law = &mut joint.law;
        for (mode, row, masses) in extension.compiled {
            if binding.mode_signatures[mode] != row.descriptor.signature {
                return Err("frontier state compiled to another execution state".into());
            }
            let rows = row.bindings;
            if masses.len() != rows.physical.len() {
                return Err("sweep masses do not match the compiled physical rows".into());
            }
            model.modes[mode] = row.kernel.into();
            law.catalog[mode] = row.descriptor;
            law.events.extend(rows.physical);
            law.sweep_masses.extend(masses);
            law.other_events.extend(rows.others);
            law.interventions.extend(rows.interventions);
            if law.fifo.as_ref().is_none_or(|p| p.activation_rates.is_empty()) {
                let generator = &recipe.generator;
                let normal: Vec<_> = generator.hypotheses.iter()
                    .map(|theta| 1.0 / (generator.activation_seconds * theta.delay_multiplier)).collect();
                let amend = generator.joint.as_ref().and_then(|joint| joint.amend_cancellation.as_ref())
                    .map_or(&[][..], |amend| amend.activation_rates_per_theta.as_slice());
                let state = &law.catalog[mode];
                law.command_activations.extend(super::belief_qvi::command_activations(
                    mode, &state.sides, &state.commands, &normal, amend,
                    [generator.best_price_axis(-1), generator.best_price_axis(1)],
                ));
            }
            law.order_price_fields[mode] = rows.order_price_fields;
            law.command_price_fields[mode] = rows.command_price_fields;
            execution.templates.retain(|template| template.mode != mode);
            execution.templates.extend(rows.templates);
            exit.rules.push(rows.exit_rule);
        }
        law.frontier.retain(|mode| requested.binary_search(mode).is_err());
        let first = law.catalog.len();
        for (offset, row) in extension.appended.into_iter().enumerate() {
            let rows = row.bindings;
            if !(rows.physical.is_empty()
                && rows.others.is_empty()
                && rows.interventions.is_empty()
                )
            {
                return Err("a new frontier row carries compiled transitions".into());
            }
            binding.mode_signatures.push(row.descriptor.signature.clone());
            law.catalog.push(row.descriptor);
            law.order_price_fields.push(rows.order_price_fields);
            law.command_price_fields.push(rows.command_price_fields);
            execution.templates.extend(rows.templates);
            model.modes.push(row.kernel.into());
            for budget in &mut model.risk_budgets {
                budget.terminal_loss.push(zero_loss.clone());
            }
            law.frontier.push(first + offset);
        }
        execution.catalog = Some(extension.catalog);
        model.execution_hash = Some(controller::fingerprint(&*execution)?);
        let lineage = lineage.get_or_insert_with(|| ArtifactLineage {
            release_sha256,
            release_model_version,
            release_kernel_version,
            compiled: vec![],
        });
        lineage.compiled.extend(&requested);
        let first_appended = self.model.modes.len();
        let changed: std::collections::BTreeSet<usize> = requested
            .iter()
            .copied()
            .chain(first_appended..data.model.modes.len())
            .collect();
        let artifact = Self::with_data(data);
        artifact.validate_extension(&changed)?;
        Ok(artifact)
    }
    pub(crate) fn compile_disposal_continuation(&self) -> Result<Option<std::collections::BTreeMap<String, Interval>>> {
        let seed = &self.joint.rooted_window.seed;
        let Some(contract) = self.joint.exit.as_ref().filter(|contract| contract.tail.is_some()) else {
            return Ok(None);
        };
        let policy = JointExitPolicy { kernel: self.joint_kernel(&self.joint), artifact: self, contract };
        if policy.resolved(seed)? { return Ok(None); }
        let (states, bounds) = match policy.with_stationary_state(seed, FiniteJointProof::disposal) {
            Ok(Some(table)) => table,
            Ok(None) => return Ok(None),
            Err(reason) if qvi::compute_deadline(&reason) || qvi::outside_value_support(&reason)
                || reason == EXIT_TAIL_SCOPE => return Ok(None),
            Err(reason) => return Err(reason),
        };
        let mut table = std::collections::BTreeMap::new();
        for (state, bound) in states.iter().zip(bounds) {
            table.insert(controller::fingerprint(state)?, bound);
        }
        Ok(Some(table))
    }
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
    /// The immutable dynamics identity (part of the cached artifact identity).
    pub fn value_model_version(&self) -> Result<String> {
        Ok(self.identity()?.1)
    }
    /// The sender checks this static value identity on a risk intent. It
    /// binds the online policy semantics; a per-root diagnostic hash is
    /// deliberately not a send-compatible value hash.
    pub fn value_hash(&self) -> Result<String> {
        // The refusal is cached like the hash: an artifact without a value
        // identity is asked for it on every event, and deriving the answer
        // fingerprints the kernel.
        self.value_hash_cache
            .get_or_init(|| {
                let runtime = &self.joint;
                controller::fingerprint(&(
                    window::ONLINE_POLICY_VERSION,
                    "value-contract",
                    self.joint_contract_hash(runtime)?,
                ))
            })
            .clone()
    }
    pub fn value_terminal_time(&self) -> Result<f64> {
        Ok(self.joint.options.end)
    }
    /// End of the rooted decision window at the given model time.
    pub fn decision_window_end(&self, time: f64) -> Result<f64> {
        let seconds = self.joint.rooted_window.seconds;
        let end = (time + seconds).min(self.joint.options.end);
        if !time.is_finite() || !seconds.is_finite() || end <= time {
            return Err("invalid rooted decision window".into());
        }
        Ok(end)
    }
    pub fn value_start(&self) -> Result<f64> {
        let joint = &self.joint;
        Ok(joint.rooted_window.seed.time)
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
                        // Diagnostic feature shapes without a common mark still use their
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
        let tick_axes = self
            .binding
            .features
            .iter()
            .enumerate()
            .filter_map(|(i, feature)| {
                // The official mark is computed by the venue to finer than a
                // tick; only the book's best prices lie on the tick grid.
                matches!(feature, Feature::BestBid | Feature::BestAsk)
                    .then_some(offset + i)
            })
            .collect();
        JointObservationMap {
            tick_axes,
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
            observation: if std::ptr::eq(&self.joint, runtime) {
                std::borrow::Cow::Borrowed(
                    self.observation_map_cache
                        .get_or_init(|| self.joint_observation_map(runtime)),
                )
            } else {
                std::borrow::Cow::Owned(self.joint_observation_map(runtime))
            },
            mark_wealth: runtime.mark_wealth.as_ref(),
            version_cache: std::ptr::eq(&self.joint, runtime).then_some(&self.kernel_version_cache),
        }
    }
    /// Identity of the actual approved disposal g, distinct from a numerical
    /// graph/capacity/tolerance. Includes fixed T and selected execution and
    /// physical laws: changing only solver resources never changes consent.
    /// Identity of the fixed terminal contract a prediction is made under:
    /// the time origin, T, the value horizon, the exit contract and the
    /// venue contract. The same for every state of this artifact.
    pub fn terminal_contract_identity(&self) -> Result<String> {
        self.terminal_contract_cache
            .get_or_init(|| {
                controller::fingerprint(&(
                    self.time_origin_ns,
                    self.expires_ns,
                    self.joint.options.end,
                    &self.joint.exit,
                    &self.contract_hash,
                ))
            })
            .clone()
    }
    pub fn approved_exit_policy_identity(&self) -> Result<String> {
        self.exit_identity_cache
            .get_or_init(|| self.exit_policy_identity_of_data())
            .clone()
    }
    fn exit_policy_identity_of_data(&self) -> Result<String> {
        let runtime = &self.joint;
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
        #[derive(serde::Serialize)]
        #[serde(untagged)]
        enum PhysicalLawIdentity<'a> {
            Rows(&'a imbl::Vector<super::belief_qvi::CommandActivationBinding>),
            Conditional(&'a imbl::Vector<super::belief_qvi::CommandActivationBinding>, &'a super::market::FifoParameters),
        }
        let physical_law = match &runtime.law.fifo {
            Some(params) => PhysicalLawIdentity::Conditional(&runtime.law.command_activations, params),
            None => PhysicalLawIdentity::Rows(&runtime.law.command_activations),
        };
        let policy = controller::fingerprint(&(
            "approved-joint-exit-policy-v5-held-flow",
            self.time_origin_ns,
            self.expires_ns,
            contract.dispose_until,
            // Tail enabled means g continues beyond Tg; solver settings do not.
            contract.tail.is_some(),
            selected,
            &runtime.law.catalog,
            (
                &runtime.law.delivery,
                physical_law,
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
        ))?;
        let policy = match &runtime.law.fifo {
            Some(fifo) => controller::fingerprint(&(policy, fifo))?,
            None => policy,
        };
        Ok(policy)
    }
    fn joint_contract_hash(&self, runtime: &JointRuntime) -> Result<String> {
        controller::fingerprint(&(
            "joint-rooted-window-contract-v2",
            self.time_origin_ns,
            self.expires_ns,
            self.joint_kernel_version(runtime)?,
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
    /// Compile the approved g at the live Core prefix. A scheduler clock
    /// reading is not a receipt or a covered interval of silence.
    pub(crate) fn disposal_plan(
        &self,
        state: &EngineState,
        now_ns: u64,
    ) -> Result<(crate::engine::DisposalBinding, Plan)> {
        let contract = self.validate_joint_exit_contract(&self.joint)?;
        let deadline_ns = self.model_deadline_ns(contract.dispose_until)?;
        let policy_hash = self.approved_exit_policy_identity()?;
        if now_ns < self.expires_ns
            || now_ns >= deadline_ns
            || state.config.mandate.exit_policy.as_deref() != Some(policy_hash.as_str())
        {
            return Err("outside approved disposal authority".into());
        }
        let prior = state
            .continuous_joint
            .as_ref()
            .ok_or("disposal posterior unavailable")?;
        let information = state
            .continuous_state
            .as_ref()
            .ok_or("disposal projection unavailable")?;
        if state.clock_ns != now_ns
            || state.continuous_time != Some(prior.time)
            || super::belief_qvi::model_instant_ns(self.time_origin_ns, prior.time)? != now_ns
            || information.mode != prior.known_mode
            || self.binding.mode_signatures.get(information.mode)
                != Some(&self.execution_signature(state)?)
            || !state.continuous_sources.as_ref().is_some_and(|sources| {
                sources.source_sequences == state.source_sequences
                    && sources.public_sources == state.public_sources
            })
        {
            return Err("disposal projection differs from the authoritative timed execution prefix".into());
        }
        let policy = JointExitPolicy {
            kernel: self.joint_kernel(&self.joint),
            artifact: self,
            contract,
        };
        let action = contract
            .rules
            .iter()
            .find(|rule| rule.mode == information.mode)
            .ok_or("fixed disposal lacks the observed mode")?;
        policy.check_action(prior, &action.action_id)?;
        let plan = self.compile_action_plan(information.mode, &action.action_id, information, state)?;
        if Self::adds_risk(&plan) {
            return Err("disposal requires a protective action".into());
        }
        let choice = if plan.commands.is_empty() {
            // Flow changes have no transport request. They still belong to
            // the fixed g and must be committed at the covered source time.
            if state.continuous_flow.as_deref() == Some(action.action_id.as_str()) {
                return Err("disposal flow is already held".into());
            }
            qvi::Choice::Wait(action.action_id.clone())
        } else {
            qvi::Choice::Intervene(action.action_id.clone())
        };
        let uses_limit = plan.commands.iter().any(|command| {
            matches!(command.action, Action::Reduce { limit: Some(_), .. })
        });
        if uses_limit && !state.system_health.as_ref().is_some_and(|health| health.book.is_healthy(now_ns)) {
            return Err("model disposal limit requires a fresh authoritative book".into());
        }
        let prepared = if plan.commands.is_empty() {
            // An empty prepare would also activate unrelated waiting intents.
            // Selecting a held flow must leave canonical execution untouched.
            state.clone()
        } else {
            state.preview_plan(&plan, now_ns, deadline_ns)?
        };
        let posterior = self.apply_prepared_choice(&prepared, prior, &choice)?;
        self.model.known_projection(&posterior)?;
        // The prepared command may be in flight for positive time. Use the
        // released g flow for that exact prepared mode throughout the wait.
        let continuation_flow = policy.held_flow(&posterior)?.to_owned();
        Ok((
            crate::engine::DisposalBinding {
                kernel_version: self.current_joint_kernel_version()?,
                policy_hash,
                action_id: action.action_id.clone(),
                continuation_flow,
                deadline_ns,
            },
            plan,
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
    /// Checks released templates and provenance of the referenced summaries.
    /// Statistical support for a specific action requires separate evidence.
    fn action_provenance_valid(&self) -> bool {
        *self
            .action_provenance_cache
            .get_or_init(|| self.validate_action_provenance().is_ok())
    }
    /// The artifact's identity hash (without the ephemeral caches) and its
    /// model's version, computed once.
    pub fn identity(&self) -> Result<(String, String)> {
        if let Some(cached) = self.identity_cache.get() {
            return Ok(cached.clone());
        }
        // An online extension materializes rows of the release's own
        // kernel: it is the release.
        if let Some(lineage) = &self.lineage {
            let identity = (lineage.release_sha256.clone(), lineage.release_model_version.clone());
            return Ok(self.identity_cache.get_or_init(|| identity).clone());
        }
        // All caches are serde-skipped, so hashing the immutable artifact
        // directly preserves its wire identity without cloning its values.
        let computed = (controller::fingerprint(self)?, self.model.version()?);
        Ok(self.identity_cache.get_or_init(|| computed).clone())
    }
    /// Initialize only from a causally reconstructed state; this is not a
    /// migration of unresolved fills or an old posterior into a new law.
    pub fn joint_initialize(
        &self,
        state: &EngineState,
        information: &qvi::State,
        time: f64,
    ) -> Result<JointPosterior> {
        let runtime = &self.joint;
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
        self.joint_initialize_rooted(
            runtime,
            &runtime.rooted_window,
            state,
            information,
            &order_keys,
            time,
        )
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
        let mut posterior = if exact {
            seed.clone()
        } else {
            let hidden_execution = seed.known_order_keys.iter().any(Option::is_some)
                || !seed.known_commands.is_empty()
                || !seed.terminal_claims.is_empty()
                || order_keys.iter().any(Option::is_some)
                || seed.branches.iter().any(|b| {
                    !b.pending.is_empty()
                        || !b.unnotified.is_empty()
                        || !b.commands.is_empty()
                        || !b.command_effects.is_empty()
                        || b.order_keys.iter().any(Option::is_some)
                        || b.state.mode != seed.known_mode
                });
            // The delegated resource r is not taken from the seed: the
            // known projection carries the Engine's continuous_resources,
            // which ObservedPrior checks against the installation (§4.3).
            if hidden_execution || time < seed.time {
                return Err(format!("{}: qvi_runtime:{}", qvi::OUTSIDE_SUPPORT, line!()).into());
            }
            let mut p = seed.clone();
            p.time = time;
            self.model.set_known_projection(&mut p, information)?;
            let prefix = self.model.hidden_states - 1;
            for branch in &mut p.branches {
                branch.state.mode = information.mode;
                branch.load_execution(&runtime.law)?;
                branch.inventory_atoms = Some(state.ledger.position);
                let mut coordinates = information.coordinates.clone();
                coordinates[..prefix].copy_from_slice(&branch.state.coordinates[..prefix]);
                branch.state.coordinates = coordinates;
                let theta = branch.theta.clone();
                branch.set_theta(theta)?;
            }
            let known = self.model.known_projection(&p)?;
            self.model.set_known_projection(&mut p, &known)?;
            p
        };
        if let Some(contract) = &runtime.law.path_risk
            && (!exact || state.health.is_none())
        {
            // A shifted seed cannot supply current account resources. Public
            // only consumers cannot inherit a release seed's private wealth
            // either, even if the public projection and clock happen to match.
            for branch in &mut posterior.branches {
                let quantity =
                    branch.physical_quantity(&runtime.law)?;
                branch.path_risk = Some(root_path_risk(contract, state, time, quantity)?);
            }
        }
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
        let runtime = &self.joint;
        // Every live posterior the kernel accepts is a window root.
        self.model.validate_live_joint(&runtime.law, posterior)?;
        qvi::SparseInformationModel::validate_state(
            &self.joint_kernel(runtime),
            posterior.time,
            posterior,
        )
    }
    /// Transport only local command changes actually committed by the Core.
    /// These changes carry no exchange-arrival likelihood and cannot assert
    /// that an attempted request has become physically effective.
    pub(crate) fn apply_local_execution(
        &self,
        state: &EngineState,
        posterior: &mut JointPosterior,
    ) -> Result<()> {
        self.local_execution_steps(state, posterior).map(|_| ())
    }

    fn local_execution_steps(
        &self,
        state: &EngineState,
        posterior: &mut JointPosterior,
    ) -> Result<Vec<(super::belief_qvi::JointCommandIdentity, crate::engine::CommandStatus)>> {
        use super::belief_qvi::JointCommandIdentity;
        let runtime = &self.joint;
        let initial_count = posterior.known_commands.len();
        let mut steps = Vec::new();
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
                return Ok(steps);
            };
            *posterior =
                self.model
                    .joint_local_execution(&runtime.law, posterior, &identity, status)?;
            steps.push((identity, status));
        }
        Err("local command transport failed to converge".into())
    }
    /// Apply the durable action to the retained measure using the same reset
    /// and canonical execution binding as the nominal posterior.
    pub(crate) fn prepared_choice_likelihood(
        &self,
        state: &EngineState,
        prior: &JointPosterior,
        posterior: &JointPosterior,
        choice: &qvi::Choice,
    ) -> Result<Option<crate::engine::LikelihoodRecord>> {
        let projection = qvi::State {
            mode: posterior.known_mode,
            coordinates: posterior.known_coordinates.clone(),
        };
        let support = state.continuous_likelihood.as_ref()
            .and_then(|record| record.operator_error.filtered_fsp.as_ref())
            .and_then(|proof| proof.command_support.as_ref());
        let mapped_support = support.map(|support| {
            support.prepared(&self.model, &self.joint.law, prior, posterior, choice)
        }).transpose()?.flatten();
        self.transport_execution_likelihood(state, prior, posterior, mapped_support, |single| {
            let mut next = self.apply_prepared_choice(state, single, choice)?;
            if next.known_mode != projection.mode {
                return Err("prepared action FSP destination mode differs".into());
            }
            // The observed common projection belongs to the entire posterior.
            // A single physical cell must not replace it with its own theta.
            self.model.set_known_projection(&mut next, &projection)?;
            Ok(next)
        })
    }

    /// Push the complete retained endpoint measure through the same local
    /// lifecycle map as the nominal posterior. No arrival is conditioned here.
    pub(crate) fn local_execution_likelihood(
        &self,
        state: &EngineState,
        prior: &JointPosterior,
        posterior: &JointPosterior,
    ) -> Result<Option<crate::engine::LikelihoodRecord>> {
        let execution = self.execution.as_ref().ok_or("joint lifecycle catalog missing")?;
        let Some(record) = &state.continuous_likelihood else {
            return Ok(None);
        };
        self.validate_execution_likelihood(record, prior)?;
        let mut record = record.clone();
        record.operator_error = self.local_execution_operator_error(
            state, prior, posterior, &record.operator_error,
            |next| execution.bind_joint_execution(state, &self.binding.features, next),
        )?;
        Ok(Some(record))
    }

    /// A receipt and an independent durable lifecycle event use the same
    /// deterministic map of the conditioned law and its omitted support.
    fn local_execution_operator_error(
        &self,
        state: &EngineState,
        prior: &JointPosterior,
        posterior: &JointPosterior,
        operator_error: &super::belief_qvi::JointOperatorError,
        mut project: impl FnMut(&mut JointPosterior) -> Result<()>,
    ) -> Result<super::belief_qvi::JointOperatorError> {
        let support = operator_error.filtered_fsp.as_ref()
            .and_then(|proof| proof.command_support.as_ref());
        let mapped_support = if let Some(support) = support {
            let mut nominal = prior.clone();
            let steps = self.local_execution_steps(state, &mut nominal)?;
            let mut support = support.clone();
            for (identity, status) in steps {
                support = support.local_step(&self.joint.law, &identity, status)?;
            }
            Some(support)
        } else {
            None
        };
        self.transport_execution_operator_error(
            prior, posterior, operator_error, mapped_support, |single| {
                let mut next = single.clone();
                self.apply_local_execution(state, &mut next)?;
                project(&mut next)?;
                let before = &single.branches[0];
                let after = &next.branches[0];
                if after.path_risk != before.path_risk
                    || after.accrued_wealth != before.accrued_wealth
                    || after.accrued_wealth_bounds != before.accrued_wealth_bounds
                    || after.wealth_is_mean != before.wealth_is_mean
                {
                    return Err("local lifecycle changed FSP wealth or path history".into());
                }
                Ok(next)
            },
        )
    }

    fn validate_execution_likelihood(
        &self,
        record: &crate::engine::LikelihoodRecord,
        prior: &JointPosterior,
    ) -> Result<()> {
        if record.time != prior.time {
            return Err("execution likelihood time differs from prior".into());
        }
        if let Some(proof) = &record.operator_error.filtered_fsp
            && proof.continuation_anchor.as_deref()
                != Some(&controller::fingerprint(prior)?)
        {
            return Err("execution FSP anchor differs from prior".into());
        }
        Ok(())
    }

    fn transport_execution_likelihood(
        &self,
        state: &EngineState,
        prior: &JointPosterior,
        posterior: &JointPosterior,
        mapped_support: Option<super::belief_qvi::cme_fsp::CommandSupport>,
        transport: impl FnMut(&JointPosterior) -> Result<JointPosterior>,
    ) -> Result<Option<crate::engine::LikelihoodRecord>> {
        let Some(record) = &state.continuous_likelihood else {
            return Ok(None);
        };
        self.validate_execution_likelihood(record, prior)?;
        let mut record = record.clone();
        record.operator_error = self.transport_execution_operator_error(
            prior, posterior, &record.operator_error, mapped_support, transport,
        )?;
        Ok(Some(record))
    }

    fn transport_execution_operator_error(
        &self,
        prior: &JointPosterior,
        posterior: &JointPosterior,
        operator_error: &super::belief_qvi::JointOperatorError,
        mapped_support: Option<super::belief_qvi::cme_fsp::CommandSupport>,
        mut transport: impl FnMut(&JointPosterior) -> Result<JointPosterior>,
    ) -> Result<super::belief_qvi::JointOperatorError> {
        use super::belief_qvi::cme_fsp::ConditionalCmeState;
        let mut error = operator_error.clone();
        if posterior.time != prior.time
            || error.kernel_version.as_deref()
                != Some(&self.current_joint_kernel_version()?)
        {
            return Err("execution likelihood endpoint identity differs".into());
        }
        let Some(proof) = &mut error.filtered_fsp else {
            // Local preparation and attempt are deterministic maps of facts.
            // An exact point support remains exact if the map preserves its
            // weights and the tracked economic and physical history.
            if error.exact_for_unbudgeted_control(&self.current_joint_kernel_version()?)
                && self.exact_execution_transport(prior, posterior, &mut transport)?
            {
                return Ok(error.qualify_posterior_paths(posterior));
            }
            // A nominal fixed point with omitted support has no such property.
            error.expected_wealth_error = None;
            error.wealth_tail = None;
            error.transition = None;
            error.path_risk = None;
            error.certified = false;
            error = error.with_unknown_reason(
                "execution lacks a transportable endpoint measure",
            );
            error.validate()?;
            return Ok(error);
        };
        if proof.omitted_weight.upper > 0.0 && mapped_support.is_none() {
            return Err("execution omitted command identity/phase support is unproved".into());
        }
        let mut single_template = prior.clone();
        single_template.branches = Vec::new().into();
        for cell in &mut proof.retained {
            if cell.mass.upper == 0.0 {
                continue;
            }
            let mut single = single_template.clone();
            single.branches = vec![cell.clone().into_branch(1.0, prior.time)].into();
            let next = transport(&single)?;
            self.model.validate_live_joint(&self.joint.law, &next)?;
            if next.time != prior.time || next.branches.len() != 1 {
                return Err("execution FSP map changed time or branch count".into());
            }
            if next.known_mode != posterior.known_mode
                || next.known_coordinates != posterior.known_coordinates
                || next.known_commands != posterior.known_commands
                || next.known_order_keys != posterior.known_order_keys
            {
                return Err("execution FSP common facts differ".into());
            }
            let next = ConditionalCmeState::from_branch(next.branches[0].clone(), cell.mass);
            if next.pending != cell.pending
                || next.unnotified != cell.unnotified
            {
                return Err("execution changed FSP delivery law".into());
            }
            *cell = next;
        }
        proof.command_support = match mapped_support {
            Some(support) => {
                support.validate(&self.joint.law)?;
                support.covers(&proof.retained)?;
                Some(support)
            }
            None => Some(super::belief_qvi::cme_fsp::CommandSupport::from_cells(
                posterior, &proof.retained,
            )?),
        };
        // Interventions can pay an immediate reward and change its enclosure.
        // Recompute the accrued-wealth error against the mapped nominal mean.
        let reported = super::belief_qvi::joint_wealth(posterior);
        error.expected_wealth_error = super::belief_qvi::JointOperatorError::accrued_mean_error(
            proof.accrued_wealth_interval()?, reported,
        )?;
        error.transition = Some(proof.posterior_tv_upper(posterior)?);
        proof.continuation_anchor = Some(controller::fingerprint(posterior)?);
        error = error.qualify_posterior_paths(posterior);
        error.validate()?;
        Ok(error)
    }

    fn exact_execution_transport(
        &self,
        prior: &JointPosterior,
        posterior: &JointPosterior,
        transport: &mut impl FnMut(&JointPosterior) -> Result<JointPosterior>,
    ) -> Result<bool> {
        if prior.branches.len() != posterior.branches.len() {
            return Ok(false);
        }
        let mut single = prior.clone();
        for (before, after) in prior.branches.iter().zip(&posterior.branches) {
            if before.mass != after.mass
                || before.accrued_wealth != after.accrued_wealth
                || before.accrued_wealth_bounds != after.accrued_wealth_bounds
                || before.path_risk != after.path_risk
                || before.pending != after.pending
                || before.unnotified != after.unnotified
            {
                return Ok(false);
            }
            let mut point = before.clone();
            point.mass = 1.0;
            single.branches = vec![point].into();
            let next = transport(&single)?;
            if next.time != posterior.time
                || next.known_mode != posterior.known_mode
                || next.known_coordinates != posterior.known_coordinates
                || next.known_commands != posterior.known_commands
                || next.known_order_keys != posterior.known_order_keys
                || next.branches.len() != 1
                || next.branches[0].mass != 1.0
            {
                return Ok(false);
            }
            let mut mapped = next.branches[0].clone();
            mapped.mass = before.mass;
            if controller::fingerprint(&mapped)? != controller::fingerprint(after)? {
                return Ok(false);
            }
        }
        Ok(true)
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
        let _timer = super::qvi::profile::stage(super::qvi::profile::Stage::FilterStep);
        let runtime = &self.joint;
        let record = state.continuous_likelihood.as_ref();
        // A support-odds ledger is not a posterior: it cannot reconstruct
        // hidden destinations, wealth, or the continuous state after a receipt.
        // Only reuse the enclosure paired with this actual canonical prior.
        let continuation = match record {
            None => Ok(None), // first update from the initialized model prior
            Some(record) => match record.operator_error.filtered_fsp.as_ref() {
                // A represented (hybrid) endpoint carries no FSP enclosure,
                // only its omitted-odds ledger, which is relative to exactly
                // the posterior it produced. That ledger continues when this
                // prior is that endpoint: same time and kernel identity.
                None if record.time == prior.time
                    && record.support_projection.is_some()
                    && record.operator_error.kernel_version.as_deref()
                        == Some(&self.current_joint_kernel_version()?) => Ok(None),
                None => Err("previous posterior has no continuable joint measure"),
                Some(_) if record.time != prior.time => Err("prior time differs from FSP endpoint"),
                Some(_) if record.operator_error.kernel_version.as_deref()
                    != Some(&self.current_joint_kernel_version()?) => Err("prior FSP kernel version differs"),
                Some(proof) if proof.continuation_anchor.as_deref()
                    != Some(&super::controller::fingerprint(prior)?) => Err("prior state differs from FSP endpoint"),
                Some(proof) => Ok(Some(proof)),
            },
        };
        let prefix = self.model.hidden_states.checked_sub(1).ok_or("empty theta support")?;
        let (external_depth, modeled): (Vec<_>, Vec<_>) = observed.iter().copied().partition(
            |&(axis, _)| axis.checked_sub(prefix)
                .and_then(|index| self.binding.observation.get(index))
                .is_some_and(|rule| matches!(rule, FeatureObservation::ExternalDepth)),
        );
        if !external_depth.is_empty() && !observation.identity().is_some_and(|identity|
            identity.source.ends_with("/public/depth"))
        {
            return Err("external depth requires a depth receipt".into());
        }
        let mut transition = self.joint_kernel(runtime)
            .condition_canonical_received_with_projection(
                prior,
                flow,
                observation,
                self.time_origin_ns,
                known_mode,
                &modeled,
                super::belief_qvi::projection::ProjectionMode::Bounded(
                    record.and_then(|record| record.support_projection),
                ),
                continuation.ok().flatten(),
                |transition| {
                    let before = transition.posterior.clone();
                    let posterior = &mut transition.posterior;
                    self.apply_local_execution(state, posterior)?;
                    let execution = self
                        .execution
                        .as_ref()
                        .ok_or("joint observation lacks execution catalog")?;
                    let project = |next: &mut JointPosterior| {
                        for &(axis, value) in &external_depth {
                            let valid = match self.binding.features.get(axis - prefix) {
                                Some(Feature::DepthImbalance { .. }) => (-1.0..=1.0).contains(&value),
                                Some(Feature::BestBid | Feature::BestAsk) => value.is_finite() && value > 0.0 && value.fract() == 0.0,
                                _ => false,
                            };
                            if !valid { return Err("invalid external book observation".into()); }
                            next.receive_book_coordinate(axis, value)?;
                        }
                        execution.bind_joint_execution(state, &self.binding.features, next)?;
                        self.invalidate_unbounded_account_margin(runtime, state, next)
                    };
                    project(posterior)?;
                    let source = match observation {
                        JointObservation::Public { label, .. } => Some(format!("public:{label}")),
                        JointObservation::Other { label, .. } => Some(format!("other:{}", label.split_once("=>").map_or(label.as_str(), |(base, _)| base))),
                        // These source packets carry their own explicit market payload.
                        // Their arrival/measurement law needs separate qualification.
                        JointObservation::Side { .. } => None,
                        JointObservation::Private { .. } | JointObservation::Reconciliation { .. }
                        | JointObservation::NoMessage { .. } => Some("silent".into()),
                        JointObservation::Funding { .. } => Some("funding".into()),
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
                    let mapped_error = self.local_execution_operator_error(
                        state, &before, posterior, &transition.operator_error, project,
                    );
                    transition.operator_error = mapped_error.unwrap_or_else(|reason| {
                        let mut error = super::belief_qvi::JointOperatorError::from_projection(
                            transition.support_projection,
                        );
                        error.propagation_route = transition.operator_error.propagation_route;
                        for detail in &transition.operator_error.unknown_reasons {
                            error = error.with_unknown_reason(detail.clone());
                        }
                        error.with_unknown_reason(format!("conditioned endpoint map: {reason}"))
                    });
                    Ok(())
                },
            )?;
        if let Err(reason) = continuation {
            // Keep the diagnostic posterior and its score, not a freshly
            // normalized full-prefix certificate for an approximate prior.
            let unknown_support = super::belief_qvi::JointSupportProjection {
                upper_odds: None,
                public_count_ceiling: None,
                approximation_odds: 0.0,
                hidden_public_escape: false,
            };
            transition.support_projection = Some(unknown_support);
            let mut error = super::belief_qvi::JointOperatorError::from_projection(Some(unknown_support));
            error.propagation_route = transition.operator_error.propagation_route;
            for detail in transition.operator_error.unknown_reasons {
                error = error.with_unknown_reason(detail);
            }
            transition.operator_error = error.with_unknown_reason(format!("canonical prefix discontinuity: {reason}"));
        }
        Ok(transition)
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
        let runtime = &self.joint;
        self.model.validate_joint(&runtime.law, posterior)?;
        if posterior.time != delivered.time {
            return Err("joint posterior has not consumed current evidence".into());
        }
        let mut projection = self.model.known_projection(posterior)?;
        projection.mode = self.known_execution_mode(state, posterior.known_mode)?;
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
        let posterior = state
            .continuous_joint
            .as_ref()
            .ok_or("joint posterior is not initialized from causal evidence")?;
        self.joint_projection(state, posterior, delivered)
    }
    /// Discrete authoritative execution signature the binding's modes refer to.
    pub(crate) fn known_execution_mode(&self, state: &EngineState, previous: usize) -> Result<usize> {
        let signature = self.execution_signature(state)?;
        if self.binding.mode_signatures.get(previous) == Some(&signature) {
            return Ok(previous);
        }
        let mode = self.joint.law.mode_for_signature(&signature)
            .filter(|&mode| self.binding.mode_signatures.get(mode) == Some(&signature))
            .or_else(|| self.binding.mode_signatures.iter().position(|value| value == &signature))
            .ok_or("known execution state outside joint catalog")?;
        Ok(mode)
    }

    pub fn execution_signature(&self, state: &EngineState) -> Result<String> {
        if let Some(execution) = &self.execution {
            execution.signature(state, &self.binding.features)
        } else {
            mode_signature(state)
        }
    }
    /// Use the flow persisted with the active posterior. Before a causal
    /// prior has been installed, only the configured initial flow exists.
    pub fn evidence_flow(&self, state: &EngineState, initial_flow: &str) -> String {
        state
            .continuous_flow
            .as_deref()
            .unwrap_or(initial_flow)
            .to_owned()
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
    /// Bind the observed request resource from the same Core ledger for
    /// both valuation and durable decision replay. No refill is credited
    /// inside a QVI trajectory; each dimension uses the maximum unit cost.
    fn rooted_execution_posterior(
        &self,
        state: &EngineState,
        posterior: &JointPosterior,
        time: Option<crate::request_budget::TimeRange>,
    ) -> Result<JointPosterior> {
        let mut rooted = posterior.clone();
        let Some(axis) = self.joint.law.request_headroom_axis else {
            return Ok(rooted);
        };
        let kinds = ["place", "amend", "cancel", "reduce"];
        let mut cost = crate::request_budget::Costs::new();
        for kind in kinds {
            if let Some(costs) = state.requests.command_costs.get(kind) {
                for (dimension, amount) in costs {
                    let unit = cost.entry(dimension.clone()).or_insert(0);
                    *unit = (*unit).max(*amount);
                }
            }
        }
        let headroom = if let Some(time) = time
            && ["place", "amend", "cancel"]
                .iter()
                .all(|kind| state.requests.command_costs.contains_key(*kind))
        {
            state
                .requests
                .budget
                .admissible_count(&cost, time)
                .unwrap_or(0)
                .min(9_007_199_254_740_991)
        } else {
            0
        };
        *rooted
            .known_coordinates
            .get_mut(axis)
            .ok_or("missing observed request headroom")? = headroom as f64;
        for branch in &mut rooted.branches {
            *branch
                .state
                .coordinates
                .get_mut(axis)
                .ok_or("missing physical request headroom")? = headroom as f64;
        }
        Ok(rooted)
    }

    pub(crate) fn apply_prepared_choice(
        &self,
        state: &EngineState,
        posterior: &JointPosterior,
        choice: &qvi::Choice,
    ) -> Result<JointPosterior> {
        let time = window::server_accounting_time_range(state, state.clock_ns);
        let rooted = self.rooted_execution_posterior(state, posterior, time)?;
        match choice {
            qvi::Choice::Intervene(id) => self.bind_prepared_intervention(state, &rooted, id),
            qvi::Choice::Wait(_) => Ok(rooted),
            _ => Err("resolved action cannot leave a live joint posterior".into()),
        }
    }

    fn build_action_scope(
        &self,
        state: &EngineState,
        information: &qvi::State,
        prior: &JointPosterior,
        now_ns: u64,
    ) -> Result<ActionScope> {
        use super::control::Action;
        use std::collections::{BTreeMap, BTreeSet, VecDeque};

        let source_mode = information.mode;
        if source_mode != prior.known_mode {
            return Err("root action binding mode differs from joint posterior".into());
        }
        let mode = self.model.modes.get(source_mode).ok_or(qvi::OUTSIDE_SUPPORT)?;
        let mut scope = ActionScope {
            source_mode,
            bindings: BTreeMap::new(),
            order: Vec::new(),
            omissions: Vec::new(),
        };
        let available_evidence: BTreeSet<_> = self.action_evidence_summaries.iter()
            .filter(|summary| summary.mode == source_mode && summary.valid_from_ns <= now_ns
                && summary.valid_until_ns >= self.expires_ns && !summary.comparisons.is_empty())
            .map(|summary| summary.action_id.as_str()).collect();
        let mut menu: Vec<_> = mode.flows.iter().map(|flow| (false, false, flow.id.as_str())).collect();
        for action in &mode.interventions {
            let adds_risk = self.adds_risk_offline(source_mode, &action.id)?;
            menu.push((adds_risk, true, action.id.as_str()));
        }
        menu.sort_unstable_by_key(|&(risk, command, id)| (
            risk, command, !available_evidence.contains(id), id != self.baseline_action, id,
        ));
        let mut collect = |id: &str, binding: Result<RuntimeActionBinding>| {
            match binding {
                Ok(binding) => {
                    scope.order.push(id.to_owned());
                    scope.bindings.insert(id.to_owned(), binding);
                }
                Err(reason) => scope.omissions.push(format!("{source_mode}/{id}: {reason}")),
            }
        };
        // Group by concrete price and the command DAG with only the single
        // Maker quantity masked. Cancel-before-Post and Post-before-Cancel
        // remain separate search domains. Multi-Maker plans have no 1-D domain.
        let mut maker = [BTreeMap::<_, Vec<_>>::new(), BTreeMap::new()];
        let mut venue_domains = BTreeMap::new();
        let lot = state.config.contract.units().lot;
        let tick = state.config.contract.units().tick;
        // Direct Posts have no prerequisite that can release existing exposure.
        // Bound their lot domain by the current worst-case position and gross
        // headroom. Replacement DAGs may release resources later; leave their
        // prefix feasibility to the Core preview instead of pruning them here.
        let position = i128::from(state.ledger.position);
        let mandate = &state.config.mandate;
        let active = state.orders.values().filter(|order| !order.order.terminal);
        let exposure = crate::orders::exposure_of(state.ledger.position, active.map(|o| &o.order));
        let unsent_maker = state.commands.values().any(|intent| {
            matches!(intent.status, CommandStatus::Waiting | CommandStatus::Prepared)
                && matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
        });
        let direct_post_cap = |side: i8| -> i64 {
            // A new review can withdraw previous unsent orders. Do not prove
            // a prune using exposure that can disappear at this review.
            let Ok((low, high)) = exposure else { return i64::MAX };
            if unsent_maker { return i64::MAX; }
            let (low, high) = (i128::from(low), i128::from(high));
            let net = i128::from(mandate.max_absolute_quantity_atoms.unwrap_or(i64::MAX));
            if low < -net || high > net {
                return 0;
            }
            let room = if side > 0 { net - high } else { net + low };
            let gross_room = mandate.max_gross_quantity_atoms.fixed()
                .map_or(room, |cap| i128::from(cap) - (high - low + position.abs()));
            i64::try_from(room.min(gross_room).max(0) / i128::from(lot)).unwrap_or(i64::MAX)
        };
        // A direct Post can only add to one end of the current filled-order
        // exposure. When a previous Maker intent may be withdrawn, let the
        // exact prepared state determine that end instead.
        let direct_margin = if unsent_maker {
            Ok(None)
        } else {
            state.direct_post_margin(now_ns)
        };
        let check_direct_margin = |side: i8, price: i64, lots: i64| -> Result<()> {
            let Some((margin, worst_price)) = direct_margin.as_ref().map_err(Clone::clone)? else {
                return Ok(());
            };
            let &(lo, hi) = exposure.as_ref().map_err(Clone::clone)?;
            let quantity = lots.checked_mul(lot).ok_or("Maker quantity atoms overflow")?;
            let price = price.checked_mul(tick).ok_or("Maker price atoms overflow")?;
            let (lo, hi) = match side {
                1 => (Some(lo), hi.checked_add(quantity)),
                -1 => (lo.checked_sub(quantity), Some(hi)),
                _ => return Err("invalid Maker side".into()),
            };
            let reachable = mandate.max_gross_quantity_atoms.funding_quantity(
                state.ledger.position,
                lo.ok_or("direct-Post exposure overflow")?,
                hi.ok_or("direct-Post exposure overflow")?,
            )?;
            let contract = &state.config.contract;
            let mut margin = *margin;
            margin.reserve_fee(contract.execution_fee_reserve(price, quantity, false, now_ns)?)?;
            margin.check(contract, price.max(*worst_price), reachable)
        };
        // Amend specifies total size. The smallest valid lot-aligned total
        // must strictly exceed actual cumulative fills at this decision.
        let minimum_total = |target: u64| {
            let filled = state.orders.get(&target).map_or(0, |order| order.order.filled);
            filled.checked_div(lot).and_then(|lots| lots.checked_add(1))
                .ok_or("cumulative fill leaves no representable amend total")
        };
        let mut budget = self.joint.rooted_window.options.maximum_actions;
        for (adds_risk, _, id) in menu {
            let plan = match self.compile_action_plan(source_mode, id, information, state) {
                Ok(plan) => plan,
                Err(reason) => {
                    collect(id, Err(reason));
                    continue;
                }
            };
            if !adds_risk {
                collect(id, self.bind_valuation_plan(state, prior, id, plan, now_ns));
                continue;
            }
            let quantity_check = plan.commands.iter().try_for_each(|command| {
                let (price, lots, minimum_total, direct_side) = match &command.action {
                    Action::Post { price, lots, side, .. } => {
                        let direct = plan.commands.len() == 1 && command.after_ack.is_empty();
                        (*price, *lots, 1, direct.then_some(*side))
                    }
                    Action::Amend { key, price, total_lots, .. } => {
                        (*price, *total_lots, minimum_total(key.id)?, None)
                    }
                    _ => return Ok(()),
                };
                let domain = venue_domains.entry(price).or_insert_with(|| {
                    price.checked_mul(tick).ok_or_else(|| "Maker price atoms overflow".into())
                        .and_then(|atoms| state.config.contract.limits.quantity_domain(atoms, false))
                });
                match domain {
                    Ok(Some((minimum, maximum))) => {
                        let minimum = (*minimum).max(minimum_total);
                        if let Some(side) = direct_side {
                            let cap = direct_post_cap(side);
                            if lots > cap {
                                return Err(format!("{lots} lots exceed direct-Post reachable exposure cap {cap} at price {price}"));
                            }
                        }
                        if !(minimum..=*maximum).contains(&lots) {
                            return Err(if minimum > *maximum {
                                format!("no legal total lots at price {price} after cumulative fills")
                            } else {
                                format!("{lots} lots outside current quantity range [{minimum}, {maximum}] at price {price}")
                            });
                        }
                        if let Some(side) = direct_side {
                            check_direct_margin(side, price, lots)?;
                        }
                        Ok(())
                    }
                    Ok(None) => Err(format!("no legal venue lots at price {price}")),
                    Err(reason) => Err(reason.to_string()),
                }
            });
            if let Err(reason) = quantity_check {
                collect(id, Err(reason.into()));
                continue;
            }
            let mut legs = plan.commands.iter().enumerate().filter_map(|(index, command)| {
                match &command.action {
                    Action::Post { side, price, lots, .. } => Some((index, *side, 0, *price, *lots)),
                    Action::Amend { key, price, total_lots, .. } => {
                        Some((index, 0, key.id, *price, *total_lots))
                    }
                    _ => None,
                }
            });
            let (key, lots) = match (legs.next(), legs.next()) {
                (Some((index, side, target, price, lots)), None) => {
                    let topology = if plan.commands.len() == 1 {
                        String::new()
                    } else {
                        let mut shape = plan.clone();
                        match &mut shape.commands[index].action {
                            Action::Post { lots, .. } => *lots = 1,
                            Action::Amend { total_lots, .. } => *total_lots = 1,
                            _ => unreachable!("selected Maker leg"),
                        }
                        shape.binding_key().unwrap_or_else(|_| id.to_owned())
                    };
                    ((side, target, price, topology), lots)
                }
                _ => ((0, 0, 0, id.to_owned()), 0),
            };
            maker[usize::from(!available_evidence.contains(id))]
                .entry(key).or_default().push((lots, id, Some(plan)));
        }
        for tier in &mut maker {
            let mut groups: Vec<_> = tier.iter_mut().collect();
            let mut intervals = VecDeque::new();
            for (index, (_, group)) in groups.iter_mut().enumerate() {
                group.sort_unstable_by_key(|&(lots, id, _)| (lots, id));
                if let (Some(first), Some(last)) = (group.first(), group.last()) {
                    intervals.push_back((index, 0, group.len(), first.0, last.0));
                }
            }
            while budget > 0 {
                let Some((index, lo, hi, lower, upper)) = intervals.pop_front() else { break };
                let group = &mut groups[index].1;
                let target = lower + (upper - lower) / 2;
                let right = lo + group[lo..hi].partition_point(|&(lots, _, _)| lots < target);
                let mid = if right == hi || (right > lo
                    && group[right - 1].0.abs_diff(target) <= group[right].0.abs_diff(target))
                {
                    right - 1
                } else {
                    right
                };
                let (lots, id, plan) = &mut group[mid];
                budget -= 1;
                let plan = plan.take().ok_or("Maker binding plan already evaluated")?;
                collect(id, self.bind_valuation_plan(state, prior, id, plan, now_ns));
                if lo < mid {
                    intervals.push_back((index, lo, mid, lower, *lots));
                }
                if mid + 1 < hi {
                    intervals.push_back((index, mid + 1, hi, *lots, upper));
                }
            }
        }
        // Report the complement of the concrete bound quantities without
        // enumerating the venue lattice. A bound prefix is only a search
        // candidate: the window still reports which candidates it valued.
        drop(collect);
        let unsearched = maker.iter().flat_map(BTreeMap::values).flatten()
            .filter(|(_, _, plan)| plan.is_some()).count();
        if unsearched > 0 {
            scope.omissions.push(format!("{unsearched} released Maker prefixes outside the binding budget"));
        }
        let mut coverage = BTreeMap::<_, (BTreeSet<_>, BTreeSet<_>)>::new();
        for tier in &maker {
            for (key, group) in tier {
                if key.2 == 0 {
                    continue;
                }
                let (released, bound) = coverage.entry(key).or_default();
                for &(lots, id, _) in group {
                    released.insert(lots);
                    if scope.bindings.contains_key(id) {
                        bound.insert(lots);
                    }
                }
            }
        }
        for ((side, target, price, topology), (released_lots, bound_lots)) in coverage {
            let Some(Ok(Some((minimum, maximum)))) = venue_domains.get(price) else {
                continue;
            };
            let minimum = if *side == 0 { (*minimum).max(minimum_total(*target)?) } else { *minimum };
            let cap = if *side != 0 && topology.is_empty() {
                (*maximum).min(direct_post_cap(*side))
            } else {
                *maximum
            };
            let pruned = (cap < *maximum).then(|| format!(
                "; [{}, {maximum}] pruned by current direct-Post exposure", minimum.max(cap + 1),
            )).unwrap_or_default();
            let maximum = cap;
            let mut missing = Vec::new();
            let mut next = (minimum <= maximum).then_some(minimum);
            for lots in bound_lots.iter().copied() {
                let Some(start) = next else { break };
                if lots > start {
                    missing.push(format!("[{start}, {}]", lots - 1));
                }
                next = lots.checked_add(1).filter(|value| *value <= maximum);
            }
            if let Some(start) = next {
                missing.push(format!("[{start}, {maximum}]"));
            }
            let bound_list = bound_lots.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
            let prefix = if topology.is_empty() { "single" } else { topology };
            scope.omissions.push(format!(
                "Maker side {side}, target {target}, prefix {prefix}, price {price} ticks: searched lot domain [{minimum}, {maximum}], released {} distinct lots, bound lots [{bound_list}], unbound lot ranges {}{pruned}",
                released_lots.len(),
                if missing.is_empty() { "none".to_owned() } else { missing.join(", ") },
            ));
        }
        Ok(scope)
    }

    fn bind_valuation_plan(
        &self,
        state: &EngineState,
        prior: &JointPosterior,
        id: &str,
        plan: Plan,
        now_ns: u64,
    ) -> Result<RuntimeActionBinding> {
        if !self.joint_kernel(&self.joint).supports_action(prior, id)? {
            return Err(format!("{}: qvi_runtime:{}", qvi::OUTSIDE_SUPPORT, line!()).into());
        }
        let is_flow = self.model.modes[prior.known_mode].flows.iter().any(|flow| flow.id == id);
        if is_flow {
            if !plan.commands.is_empty() {
                return Err("flow action carries concrete commands".into());
            }
            // Empty prepare can activate previous waiting intents. Keep has
            // no intervention and binds directly to the current posterior.
            return Ok(RuntimeActionBinding {
                plan, successor: None, refusal: None, public_post_exposure: None,
            });
        }
        if plan.commands.is_empty() {
            return Err("command intervention has no concrete commands".into());
        }
        let prepared = state.preview_valuation_plan(&plan, now_ns, self.expires_ns)?;
        let successor = self.bind_prepared_intervention(&prepared, prior, id)?;
        let (refusal, public_post_exposure) = if Self::adds_risk(&plan) {
            use super::control::Action;
            let public_post_exposure = if state.health.is_none() && plan.commands.iter().all(|command| {
                command.after_ack.is_empty() && matches!(command.action, Action::Post { .. })
            }) {
                state.official_mark.as_ref().map(|mark| prepared.check_prefix_exposure(mark.price_atoms).map(|_| ()))
            } else {
                None
            };
            (prepared.check_risk(now_ns).err(), public_post_exposure)
        } else {
            let executable = plan.commands.iter().any(|command| prepared.safety_sendable(command.id, now_ns));
            ((!executable).then(|| "protective prefix has no executable first command".into()), None)
        };
        Ok(RuntimeActionBinding { plan, successor: Some(successor), refusal, public_post_exposure })
    }

    /// Replay exactly the common intervention and bind its new command/order
    /// identities to the prepared FSM. Used both before valuation and after
    /// durable decision replay. The catalog signature includes quantities,
    /// command statuses and dependency topology; the binding checks prices.
    fn bind_prepared_intervention(
        &self,
        prepared: &EngineState,
        prior: &JointPosterior,
        id: &str,
    ) -> Result<JointPosterior> {
        let target_mode = self
            .model
            .modes
            .get(prior.known_mode)
            .and_then(|mode| mode.interventions.iter().find(|action| action.id == id))
            .ok_or("prepared intervention absent from joint mode")?
            .reset
            .mode;
        if self.binding.mode_signatures.get(target_mode)
            != Some(&self.execution_signature(prepared)?)
        {
            return Err(
                "joint intervention destination differs from prepared Core execution".into(),
            );
        }
        let mut posterior =
            self.model
                .joint_apply_intervention(&self.joint.law, prior, id, target_mode)?;
        let execution = self
            .execution
            .as_ref()
            .ok_or("joint action lacks execution catalog")?;
        let law = &self.joint.law;
        let units = prepared.config.contract.units();
        execution.bind_joint_execution(prepared, &self.binding.features, &mut posterior)?;
        // Validate the actual fields consumed by the transition and wealth
        // laws, not just their separately declared Feature::CommandPrice refs.
        let check_price = |field: &super::belief_qvi::Affine, atoms: i64| -> Result<()> {
            const MAX_EXACT: i64 = 9_007_199_254_740_991;
            if atoms <= 0
                || atoms % units.tick != 0
                || atoms / units.tick > MAX_EXACT
                || field.at(&posterior.known_coordinates)? != (atoms / units.tick) as f64
            {
                return Err("joint price law differs from the exact prepared order price".into());
            }
            Ok(())
        };
        for (field, binding) in law.order_price_fields[target_mode]
            .iter()
            .zip(&posterior.known_order_keys)
        {
            if let Some(binding) = binding {
                check_price(
                    field,
                    binding.price_atoms.ok_or("prepared order price absent")?,
                )?;
            }
        }
        for (field, command) in law.command_price_fields[target_mode]
            .iter()
            .zip(&posterior.known_commands)
        {
            let atoms = command
                .result
                .as_ref()
                .and_then(|result| result.price_atoms);
            match (field, atoms) {
                (Some(field), Some(atoms)) => check_price(field, atoms)?,
                (None, None) => {}
                _ => return Err("joint price law does not cover the prepared command type".into()),
            }
        }
        self.joint_kernel(&self.joint)
            .refresh_known_quote_edges(&mut posterior)?;
        self.model
            .validate_live_joint(&self.joint.law, &posterior)?;
        Ok(posterior)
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
    /// without applying it. Core binds the result to the assessed ledger
    /// snapshot before admitting it through the journal.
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
    /// apply its plan. Missing numerical qualification is reported, not
    /// used to abort the diagnostic. No missing account fact is invented.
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
        let posterior = state
            .continuous_joint
            .as_ref()
            .ok_or("joint posterior is not initialized from causal evidence")?;
        // The artifact and root-local Core binding are committed separately
        // in the proposal identity; the released model remains immutable.
        let (artifact_hash, _) = self.identity()?;
        let (decision, plan, joint_solution_hash) =
            window::decision(
                self, state, &information, posterior, delivered.time, now_ns, observation_only,
            )?;
        let account_version = state
            .health
            .as_ref()
            .map_or(0, |health| health.facts_version);
        let mut readiness = self.readiness(
            state,
            &information,
            &decision,
            &plan,
            &joint_solution_hash,
            &artifact_hash,
            now_ns,
            observation_only,
        )?;
        {
            readiness.posterior_hash = controller::fingerprint(posterior)?;
            if decision.unidentified && readiness.value.ready() {
                readiness.value = ReadinessConclusion::Unknown {
                    reason: "the model comparison does not bind the continuation executed after this decision".into(),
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
            joint_solution_hash,
            feedback_cancel_ttl_ns: state.feedback_cancel_ttl_ns,
            decision,
            plan,
            readiness,
        })
    }
    /// The plan the named action would send now.
    pub(crate) fn compile_action_plan(
        &self,
        mode: usize,
        id: &str,
        information: &qvi::State,
        state: &EngineState,
    ) -> Result<Plan> {
        let mode_spec = self.model.modes.get(mode).ok_or("unknown control mode")?;
        if mode_spec.flows.iter().any(|flow| flow.id == id) {
            return Ok(Plan::default());
        }
        self.execution
            .as_ref()
            .ok_or("intervention requires an authoritative execution model")?
            .instantiate_commands(
                mode,
                id,
                information,
                state,
                &self.binding.features,
                self.model.hidden_states - 1,
            )?
            .ok_or_else(|| {
                format!("action {mode}/{id} has no authoritative execution template").into()
            })
    }
    /// Whether action `id` of `mode` adds risk, decided from the release
    /// alone (no engine state) using only the authoritative execution
    /// template. Flow actions are pure waiting operators and therefore have
    /// no command risk. Interventions without an execution template are
    /// rejected instead of falling back to the model's embedded plan.
    pub fn adds_risk_offline(&self, mode: usize, id: &str) -> Result<bool> {

        let mode_spec = self.model.modes.get(mode).ok_or("unknown control mode")?;
        if mode_spec.flows.iter().any(|flow| flow.id == id) {
            return Ok(false);
        }
        let template = self
            .execution
            .as_ref()
            .ok_or("intervention requires an authoritative execution model")?
            .templates
            .iter()
            .find(|template| template.mode == mode && template.action_id == id)
            .ok_or_else(|| format!("action {mode}/{id} has no authoritative execution template"))?;
        Ok(template.commands.iter().any(|command| matches!(
            command.action,
            super::parametric::TemplateAction::Post { .. } | super::parametric::TemplateAction::Amend { .. },
        )))
    }
    fn validate_action_provenance(&self) -> Result<()> {
        let mut risk_actions = Vec::new();
        for (mode, actions) in self.model.modes.iter().enumerate() {
            for id in actions
                .flows
                .iter()
                .map(|flow| &flow.id)
                .chain(actions.interventions.iter().map(|action| &action.id))
            {
                if self.adds_risk_offline(mode, id)? {
                    risk_actions.push((mode, id.clone()));
                }
            }
        }
        if risk_actions.is_empty() {
            return Ok(());
        }
        let support = self
            .action_support
            .as_ref()
            .ok_or("risk actions require an action support manifest")?;
        support.validate()?;
        let execution = self
            .execution
            .as_ref()
            .ok_or("risk actions require execution templates")?;
        let catalog = execution
            .catalog
            .as_ref()
            .ok_or("risk actions require a structured execution catalog")?;
        if !catalog.structured() {
            return Err("risk actions require a non-empty structured execution catalog".into());
        }
        let value_start_ns = self.model_deadline_ns(self.value_start()?)?;
        let mut summaries = std::collections::BTreeMap::new();
        for summary in &self.action_evidence_summaries {
            summary.validate()?;
            if summary.valid_from_ns > value_start_ns || summary.valid_until_ns < self.expires_ns {
                return Err("action evidence summary does not cover the fixed value window".into());
            }
            if summaries
                .insert((summary.mode, summary.action_id.as_str()), summary)
                .is_some()
            {
                return Err("duplicate action evidence summary".into());
            }
        }
        for (mode, id) in risk_actions {
            let template = execution
                .templates
                .iter()
                .find(|template| template.mode == mode && template.action_id == id)
                .ok_or("risk action lacks an execution template")?;
            template.validate_dependencies()?;
            let mut has_risk_command = false;
            for command in &template.commands {
                let (kind, lots) = match &command.action {
                    super::parametric::TemplateAction::Post { side, lots, .. } => {
                        if ![-1, 1].contains(side) || *lots <= 0 {
                            return Err("invalid post action support template".into());
                        }
                        has_risk_command = true;
                        ("post", *lots)
                    }
                    super::parametric::TemplateAction::Amend { total_lots, .. } => {
                        if *total_lots <= 0 {
                            return Err("invalid amend action support template".into());
                        }
                        has_risk_command = true;
                        ("amend", *total_lots)
                    }
                    super::parametric::TemplateAction::Cancel { .. } => ("cancel", 0),
                    super::parametric::TemplateAction::Reduce { lots, .. } => {
                        if *lots <= 0 {
                            return Err("invalid reduce action support template".into());
                        }
                        ("reduce", *lots)
                    }
                };
                if !support.kinds.iter().any(|supported| supported == kind) {
                    return Err("execution template uses an unsupported action kind".into());
                }
                if lots > support.maximum_order_lots {
                    return Err("execution template exceeds maximum order lots".into());
                }
            }
            if !has_risk_command {
                return Err("risk action template has no post or amend command".into());
            }
            if let Some(summary) = summaries.get(&(mode, id.as_str()))
                && controller::fingerprint(template)? != summary.template_sha256
            {
                return Err("action evidence summary names another execution template".into());
            }
        }
        Ok(())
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
        joint_solution_hash: &str,
        artifact_hash: &str,
        now_ns: u64,
        observation_only: bool,
    ) -> Result<ReadinessCertificate> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::Readiness);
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
        // Every paired action consumes the same provenance-bound posterior
        // budget. Economic transport and full-policy risk remain independent.
        let operator_refusal = state.check_joint_support_for_control().err();
        let belief = if state.model_fault.is_some() || state.model_unavailable.is_some() {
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
        } else if let Some(reason) = &operator_refusal {
            ReadinessConclusion::Unknown {
                reason: reason.clone(),
            }
        } else {
            ReadinessConclusion::Ready
        };
        let paired_row = decision.error_report.root_comparison.as_ref().and_then(|pair| {
            decision.error_report.chosen_candidate.as_ref().and_then(|chosen| {
                pair.candidates.iter().find(|candidate| {
                    &candidate.action == chosen && &candidate.plan == plan
                        && candidate.action == selected
                        && Artifact::adds_risk(&candidate.plan)
                }).map(|row| (pair, row))
            })
        });
        let paired_economics = paired_row.is_some_and(|(pair, row)| {
            pair.qualified_improvement(row).is_some()
        });
        let terminal_time = self.value_terminal_time()?;
        let terminal_matches_expiry = terminal_time == self.model_time(self.expires_ns)?;
        let report = &decision.error_report;
        let unknown_value_errors = if paired_economics || report.safe_policy_advantage.is_some()
            || (report.filtered_bellman.is_some() && report.full_horizon_path_risk.is_some())
        {
            self.release_value_errors()
        } else {
            self.unknown_value_errors()
        };
        let value = if risk_increasing && !terminal_matches_expiry {
            ReadinessConclusion::Unknown {
                reason: "released terminal T and authorization expiry are not identical".into(),
            }
        } else if risk_increasing && !paired_economics {
            ReadinessConclusion::Unknown {
                reason:
                    "actual policy lacks a qualified wealth advantage over an executable baseline"
                        .into(),
            }
        } else if !unknown_value_errors.is_empty() {
            ReadinessConclusion::Unknown {
                reason: format!(
                    "value qualification is unknown: {}",
                    unknown_value_errors.join(", ")
                ),
            }
        } else if risk_increasing && self.joint.law.path_risk.is_none() {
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
        let unidentified = if risk_increasing { self.unidentified_laws() } else { vec![] };
        let action = if !unidentified.is_empty() {
            ReadinessConclusion::Blocked {
                reason: format!(
                    "the release values with laws real evidence has not identified: {}",
                    unidentified.join("; ")
                ),
            }
        } else if risk_increasing && !self.action_provenance_valid() {
            ReadinessConclusion::Blocked {
                reason:
                    "risk action lacks a validated execution domain and real own-order evidence"
                        .into(),
            }
        } else if risk_increasing && !structured {
            ReadinessConclusion::Unknown {
                reason: "candidate lacks calibrated multi-slot execution/FSM support".into(),
            }
        } else if risk_increasing && !paired_economics {
            ReadinessConclusion::Unknown {
                reason: "action-conditional own-fill, markout and exit-loss confidence bounds unavailable".into(),
            }
        } else {
            ReadinessConclusion::Ready
        };
        let path_risk_interval = if risk_increasing {
            paired_row.and_then(|(_, row)| row.same_policy_path_risk)
                .filter(|risk| Some(*risk) == decision.error_report.full_horizon_path_risk)
        } else {
            decision.error_report.full_horizon_path_risk
        };
        let path_risk = match path_risk_interval {
            Some(probability) => {
                probability.validate()?;
                if probability.lower < 0.0 || probability.upper > 1.0 {
                    return Err("full-horizon path risk outside probability domain".into());
                }
                if probability.upper == 0.0 {
                    ReadinessConclusion::Ready
                } else if probability.lower > 0.0 {
                    ReadinessConclusion::Blocked {
                        reason: format!("physical mandate breach through fixed T/g has positive lower probability {}", probability.lower),
                    }
                } else {
                    ReadinessConclusion::Unknown {
                        reason: format!("physical mandate breach through fixed T/g has upper probability {}", probability.upper),
                    }
                }
            }
            None => ReadinessConclusion::Unknown {
                reason: "same-policy physical mandate risk through fixed T/g is unidentified".into(),
            },
        };
        let authorized = if observation_only {
            ReadinessConclusion::Unknown {
                reason: "observation-only evaluation has no send authorization".into(),
            }
        } else if (risk_increasing || plan.commands.is_empty()) && operator_refusal.is_some() {
            // An unidentified posterior neither qualifies new risk nor
            // replaces the existing fail-closed protective handling with a
            // production Wait. Cancel/Reduce keep their independent gates.
            ReadinessConclusion::Blocked {
                reason: operator_refusal.unwrap_or_default(),
            }
        } else if risk_increasing
            && !state
                .official_mark
                .as_ref()
                .zip(state.health.as_ref())
                .is_some_and(|(mark, health)| mark.price_atoms == health.mark_price)
        {
            ReadinessConclusion::Blocked {
                reason: "model mark and account risk valuation are not synchronized".into(),
            }
        } else if risk_increasing
            && state
                .config
                .contract
                .fee_schedule
                .as_ref()
                .is_none_or(|fee| !fee.usable_at(now_ns / 1_000_000))
        {
            ReadinessConclusion::Blocked {
                reason: "account fee schedule is missing, ineligible or outside its effective interval".into(),
            }
        } else if risk_increasing && !state.requests.budget.ready {
            ReadinessConclusion::Blocked {
                reason: "persistent request budget is not ready".into(),
            }
        } else if let Err(reason) = state.preview_plan(plan, now_ns, self.expires_ns) {
            ReadinessConclusion::Blocked { reason }
        } else if plan.commands.is_empty()
            && decision.error_report.root_comparison.as_ref().is_some_and(|pair| pair.protection_due)
        {
            ReadinessConclusion::Blocked {
                reason: "unresolved Core protection prevents discretionary Keep".into(),
            }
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
        // The execution domain is still required: the released catalog must
        // carry this action's template (`structured`).
        let identification = risk_increasing
            && !observation_only
            && structured
            && self.identification_order(state, plan, now_ns)?.is_some();
        Ok(ReadinessCertificate {
            identification,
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
            candidate_hash: feedback_candidate_hash(
                decision, plan, joint_solution_hash, state.feedback_cancel_ttl_ns,
            )?,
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
            path_risk,
            authorized,
        })
    }
    /// The experiment reservation of `plan` when it is an authorized
    /// identification order (`RiskMandate::identification`), or None: one
    /// post of the venue's smallest legal size at its price, at or behind
    /// the side's touch (passive; the venue's post-only semantics apply to
    /// every Post), before the scope's end, whose worst-case exit cost (the
    /// contract's maintenance and exit reserve of the filled lot) fits the
    /// experiment budget left after what is consumed and reserved.
    pub(crate) fn identification_order(
        &self,
        state: &EngineState,
        plan: &Plan,
        now_ns: u64,
    ) -> Result<Option<i128>> {
        use super::control::Action;
        let mandate = &state.config.mandate;
        let Some(scope) = &mandate.identification else { return Ok(None) };
        if now_ns >= scope.expires_ns {
            return Ok(None);
        }
        let [command] = plan.commands.as_slice() else { return Ok(None) };
        let Action::Post { side, price, lots, .. } = &command.action else { return Ok(None) };
        let contract = &state.config.contract;
        let units = contract.units();
        let price_atoms = price.checked_mul(units.tick).ok_or("identification price overflow")?;
        let Some((minimum, _)) = contract.limits.quantity_domain(price_atoms, false)? else {
            return Ok(None);
        };
        if *lots != minimum {
            return Ok(None);
        }
        let touch = if *side > 0 {
            state.book.bids.last_key_value().map(|(p, _)| *p)
        } else {
            state.book.asks.first_key_value().map(|(p, _)| *p)
        };
        let Some(touch) = touch else { return Ok(None) };
        if (*side > 0 && price_atoms > touch) || (*side < 0 && price_atoms < touch) {
            return Ok(None);
        }
        let quantity = lots.checked_mul(units.lot).ok_or("identification quantity overflow")?;
        let reserve = contract.maintenance_and_exit(contract.notional(price_atoms, quantity)?)?;
        let reserved: i128 = state.safety.reservations.values().map(|r| r.experiment).sum();
        let used = state
            .safety
            .consumed_experiment
            .checked_add(reserved)
            .and_then(|v| v.checked_add(reserve))
            .ok_or("experiment budget overflow")?;
        Ok((used <= mandate.experiment_loss_product_atoms).then_some(reserve))
    }
    /// Inputs that must be supplied by the release itself. The numerical
    /// error of a rooted decision is evaluated at its causal posterior.
    pub(crate) fn release_value_errors(&self) -> Vec<&'static str> {
        let joint = &self.joint;
        let mut missing = Vec::new();
        let posterior_prefix = self.model.hidden_states.checked_sub(1);
        let observation_contract_valid = posterior_prefix.is_some_and(|_| {
            self.binding.features.len() == self.model.dimension.saturating_sub(1)
                && self.binding.observation.len() == self.binding.features.len()
                && self.binding.mode_signatures.len() == self.model.modes.len()
        });
        let hypothesis_memory_valid = posterior_prefix.is_some_and(|prefix| {
            self.model.hypotheses.iter().all(|hypothesis| {
                hypothesis.memory_axes.iter().all(|axis| {
                    axis.checked_sub(prefix)
                        .and_then(|feature| self.binding.features.get(feature))
                        .is_some_and(|feature| matches!(feature, Feature::ObservedMemory { .. }))
                })
            })
        });
        let rooted_window_valid = self
            .validate_rooted_window(joint, &joint.rooted_window)
            .is_ok();
        if !self.model.joint_parameter_belief_ready()
            || !observation_contract_valid
            || !hypothesis_memory_valid
            || !rooted_window_valid
        {
            missing.push("joint_statistical_scope");
        }
        if joint
            .law
            .path_risk
            .as_ref()
            .is_none_or(|risk| risk.validate().is_err())
        {
            missing.push("joint_path_risk");
        }
        let requires_mark_wealth = self
            .binding
            .features
            .iter()
            .any(|feature| matches!(feature, Feature::MarkPrice))
            || joint
                .law
                .catalog
                .iter()
                .any(|mode| mode.inventory_lots != 0);
        if requires_mark_wealth
            && joint
                .mark_wealth
                .as_ref()
                .is_none_or(|mark| mark.validate(&self.model).is_err())
        {
            missing.push("joint_mark_wealth");
        }
        // A release may use finite disposal only. The rooted solve must then
        // refuse unpriced inventory at the end instead of assuming it flat.
        if self.validate_joint_exit_contract(joint).is_err() {
            missing.push("joint_fixed_disposal_contract");
        }
        if self.can_add_risk().unwrap_or(false) && !self.action_provenance_valid() {
            missing.push("joint_action_support");
        }
        missing
    }
    pub fn unknown_value_errors(&self) -> Vec<&'static str> {
        let mut missing = self.release_value_errors();
        // The release cannot certify a future decision's live operator.
        missing.push("joint_finite_operator_error");
        missing
    }
    pub fn validate(&self) -> Result<()> {
        self.validation_cache
            .get_or_init(|| self.validate_data())
            .clone()
    }
    /// The local invariants of an online extension of an artifact that
    /// validated whole (`extend_frontier`): the rows of the `changed` modes
    /// (model and law), their exit rules and baseline flow, the exit
    /// contract and the execution identity. Every other part is unchanged
    /// and was validated with the base; the verdict is cached as this
    /// artifact's own.
    fn validate_extension(&self, changed: &std::collections::BTreeSet<usize>) -> Result<()> {
        let verdict = (|| -> Result<()> {
            self.model.validate_modes(changed.iter().copied())?;
            if self.binding.mode_signatures.len() != self.model.modes.len()
                || self.joint.law.catalog.len() != self.model.modes.len()
            {
                return Err("extension: catalog, signatures and model disagree".into());
            }
            for &mode in changed {
                if !self.model.modes[mode].flows.iter().any(|f| f.id == self.baseline_action) {
                    return Err("extension: a compiled row lacks the released baseline flow".into());
                }
            }
            self.joint.law.validate_extension(&self.model, changed)?;
            self.validate_joint_exit_contract(&self.joint)?;
            if self.model.execution_hash
                != self.execution.as_ref().map(controller::fingerprint).transpose()?
            {
                return Err("extension: execution identity differs".into());
            }
            Ok(())
        })();
        let _ = self.validation_cache.set(verdict.clone());
        verdict
    }
    fn validate_data(&self) -> Result<()> {
        self.model_time(self.expires_ns)?;
        self.model.validate()?;
        if !self.maximum_review_seconds.is_finite() || self.maximum_review_seconds <= 0.0 {
            return Err("invalid continuous review contract".into());
        }
        if self.binding.observation.iter().any(|rule| matches!(rule,
            FeatureObservation::Predicted { tolerance } if !tolerance.is_finite() || *tolerance < 0.0
        )) {
            return Err("invalid feature prediction tolerance".into());
        }
        {
            let joint = &self.joint;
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
            let mut request_axes = self
                .binding
                .features
                .iter()
                .enumerate()
                .filter(|(_, feature)| matches!(feature, Feature::RemainingRequests));
            let request_axis = request_axes
                .next()
                .map(|(index, _)| index + self.model.hidden_states - 1);
            if request_axes.next().is_some() || request_axis != joint.law.request_headroom_axis {
                return Err(
                    "joint request headroom axis differs from the unique Core feature binding"
                        .into(),
                );
            }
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
        self.validate_rooted_window(&self.joint, &self.joint.rooted_window)?;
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
        self.validate_action_provenance()?;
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
        for mode in &self.model.modes {
            if !mode.flows.iter().any(|f| f.id == self.baseline_action) {
                return Err(
                    "released baseline action is not a command-free flow in every mode".into(),
                );
            }
        }
        if self.model.truncated_axes != truncated_axes(&self.binding, self.model.hidden_states) {
            return Err("truncated axes differ from the binding's feature types".into());
        }
        if (self.lineage.is_none() && self.value_model_version()? != self.model.version()?)
            || self.binding.mode_signatures.len() != self.model.modes.len()
            || self.binding.features.len() + self.model.hidden_states - 1 != self.model.dimension
        {
            return Err("stale continuous model/value/binding".into());
        }
        if self.binding.observation.len() != self.binding.features.len() {
            return Err("feature observation contract dimension mismatch".into());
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
                FeatureObservation::ExternalDepth => !matches!(feature, Feature::DepthImbalance { .. } | Feature::BestBid | Feature::BestAsk),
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
        if self.disposal_continuation_v1.is_some()
            && self.compile_disposal_continuation()? != self.disposal_continuation_v1
        {
            return Err("released disposal continuation differs from its fixed policy".into());
        }
        if self.flat_continuation_v1.is_some()
            && self.compile_flat_continuation()? != self.flat_continuation_v1
        {
            return Err("released flat continuation differs from its joint model".into());
        }
        Ok(())
    }
}
