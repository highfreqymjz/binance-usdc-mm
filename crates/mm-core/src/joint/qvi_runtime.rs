//! Versioned continuous-value artifact and authoritative-state binding.
use super::{
    belief_qvi::Model,
    control::{Delivered, Plan},
    controller::{self, Identity},
    qvi::{self, InformationModel},
};
use crate::{
    Result,
    engine::{CommandStatus, State as EngineState},
};
use serde::{Deserialize, Serialize};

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
                .map(|(_, o)| o.price);
                let price = match live {
                    Some(price) => price,
                    None => best_price(state, *side == 1)?,
                };
                Some(f64::from(*side) * (mark - price as f64 / tick))
            }
            Feature::DepthImbalance { levels } => depth_imbalance(state, *levels)?,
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
    let own = |side: i64, price: i64| -> i64 {
        state
            .orders
            .values()
            .filter(|o| !o.order.terminal && o.order.side == side && o.price == price)
            .map(|o| (o.order.total - o.order.filled).max(0))
            .sum()
    };
    let b: i64 = bids.iter().map(|(p, q)| (**q - own(1, **p)).max(0)).sum();
    let a: i64 = asks.iter().map(|(p, q)| (**q - own(-1, **p)).max(0)).sum();
    if b + a <= 0 {
        return Ok(None);
    }
    Ok(Some((b - a) as f64 / (b + a) as f64))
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
    /// Real-own-order evidence qualification for exact released actions.
    /// Visible L2 queue estimates and public Shadow candidates cannot fill
    /// these fields and therefore cannot authorize new risk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_qualifications: Vec<ActionQualification>,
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
    /// The artifact's identity hash and its model's version, computed once
    /// (an installed artifact is never mutated): every decision used to
    /// serialize and hash the whole artifact and model again, which for a
    /// multi-megabyte value function costs more than a review interval.
    /// Ephemeral; never part of release identity or WAL semantics.
    #[serde(skip)]
    pub identity_cache: std::sync::OnceLock<(String, String)>,
    /// The model the kernel propagates the information state with between
    /// evidence ([`Artifact::propagation_model`]); derived, ephemeral.
    #[serde(skip)]
    pub propagation_cache: std::sync::OnceLock<Model>,
    /// [`Artifact::risk_actions_qualified`], computed once; ephemeral.
    #[serde(skip)]
    pub qualified_cache: std::sync::OnceLock<bool>,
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
    /// A side's own orders form a ladder `ladder_ticks` apart behind its
    /// first (the release prices all of them from one axis per side):
    /// online, live orders off the ladder are outside the domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ladder_ticks: Option<i64>,
    /// A1–D2 review, B1: the allowed spacings of a side's later orders
    /// behind the previous one; with it every consecutive spacing must be
    /// one of them (instead of exactly `ladder_ticks`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ladder_spacings: Option<Vec<i64>>,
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
pub struct ActionQualification {
    pub mode: usize,
    pub action_id: String,
    pub template_sha256: String,
    /// Artifact whose frozen pre-action predictions generated the own-order
    /// evidence. A newly compiled release has another identity because the
    /// qualification itself is part of it; the source identity is therefore
    /// explicit rather than circular.
    #[serde(default)]
    pub source_artifact_sha256: String,
    /// Canonical scored report from which every component hash and statistic
    /// below was derived. Components from different samples cannot be mixed.
    #[serde(default)]
    pub evidence_report_sha256: String,
    pub survival_censoring_sha256: String,
    pub partial_fill_sha256: String,
    pub cancel_pending_sha256: String,
    pub notification_latency_sha256: String,
    pub mature_price_sha256: String,
    pub net_wealth_sha256: String,
    #[serde(default)]
    pub train_samples: u64,
    #[serde(default)]
    pub holdout_samples: u64,
    #[serde(default)]
    pub holdout_fills: u64,
    #[serde(default)]
    pub holdout_censored: u64,
    /// Held-out Bernoulli log likelihood minus an explicit 50/50 baseline,
    /// in millionths of a natural-log unit. Non-negative is required.
    #[serde(default)]
    pub holdout_improvement_microlog: i64,
    /// Worst held-out mark-relative loss and its conservative qualification
    /// limit, in settlement-currency atoms.
    #[serde(default)]
    pub worst_holdout_loss_atoms: i128,
    #[serde(default)]
    pub tail_loss_bound_atoms: i128,
    pub valid_from_ns: u64,
    pub valid_until_ns: u64,
}
impl ActionQualification {
    fn statistically_verified(&self) -> bool {
        !self.source_artifact_sha256.is_empty()
            && !self.evidence_report_sha256.is_empty()
            && self.train_samples > 0
            && self.holdout_samples > 0
    }
    fn validate(&self) -> Result<()> {
        let component_hashes = [
            &self.template_sha256,
            &self.survival_censoring_sha256,
            &self.partial_fill_sha256,
            &self.cancel_pending_sha256,
            &self.notification_latency_sha256,
            &self.mature_price_sha256,
            &self.net_wealth_sha256,
        ];
        if self.action_id.is_empty()
            || self.valid_from_ns >= self.valid_until_ns
            || component_hashes
                .iter()
                .any(|hash| hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err("invalid real-execution action qualification".into());
        }
        // Legacy hash-only qualifications remain readable so an existing WAL
        // can be reconstructed, but action_qualification() never returns them
        // and a new risk-capable compile therefore cannot rely on them.
        if !self.statistically_verified() {
            let has_partial_proof = !self.source_artifact_sha256.is_empty()
                || !self.evidence_report_sha256.is_empty()
                || self.train_samples != 0
                || self.holdout_samples != 0
                || self.holdout_fills != 0
                || self.holdout_censored != 0
                || self.holdout_improvement_microlog != 0
                || self.worst_holdout_loss_atoms != 0
                || self.tail_loss_bound_atoms != 0;
            if has_partial_proof {
                return Err("incomplete scored real-execution qualification".into());
            }
            return Ok(());
        }
        let proof_hashes = [&self.source_artifact_sha256, &self.evidence_report_sha256];
        if self.holdout_fills > self.holdout_samples
            || self.holdout_censored > self.holdout_samples
            || self.holdout_improvement_microlog < 0
            || self.worst_holdout_loss_atoms < 0
            || self.tail_loss_bound_atoms < self.worst_holdout_loss_atoms
            || proof_hashes
                .iter()
                .any(|hash| hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err("invalid scored real-execution action qualification".into());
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
    controller::fingerprint(&(state.ledger.position, orders, commands))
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
}
impl Artifact {
    pub fn action_qualification(
        &self,
        mode: usize,
        action_id: &str,
        at_ns: u64,
    ) -> Option<&ActionQualification> {
        self.action_qualifications.iter().find(|qualification| {
            qualification.statistically_verified()
                && qualification.mode == mode
                && qualification.action_id == action_id
                && qualification.valid_from_ns <= at_ns
                && at_ns < qualification.valid_until_ns
        })
    }
    /// Whether every action of the model that can add risk carries a real
    /// own-order qualification over the whole value window, from its first
    /// slice through T. The continuation value counts on every action the
    /// model can take later, so a release with an unqualified risk action
    /// overstates the value of the qualified ones too (V over all model
    /// actions is not V over the qualified actions): such a release is
    /// diagnostic only and admits no new risk at all (final design §6.4,
    /// §7.4, §9.4). Computed once per artifact.
    pub fn risk_actions_qualified(&self) -> Result<bool> {
        if let Some(cached) = self.qualified_cache.get() {
            return Ok(*cached);
        }
        let start_ns = self
            .value
            .slices
            .last()
            .map(|slice| slice.time * 1_000_000_000.0)
            .ok_or("missing value slices")?;
        let first_ns = if start_ns.is_finite() && start_ns >= 0.0 {
            start_ns.ceil() as u64
        } else {
            return Err("invalid value window start".into());
        };
        let last_ns = self.expires_ns.saturating_sub(1);
        let mut qualified = true;
        'modes: for (mode_index, mode) in self.model.modes.iter().enumerate() {
            for action_id in mode
                .flows
                .iter()
                .map(|flow| flow.id.as_str())
                .chain(mode.interventions.iter().map(|action| action.id.as_str()))
            {
                if self.adds_risk_offline(mode_index, action_id)?
                    && (self
                        .action_qualification(mode_index, action_id, first_ns)
                        .is_none()
                        || self
                            .action_qualification(mode_index, action_id, last_ns)
                            .is_none())
                {
                    qualified = false;
                    break 'modes;
                }
            }
        }
        Ok(*self.qualified_cache.get_or_init(|| qualified))
    }
    /// The artifact's identity hash (without the ephemeral caches) and its
    /// model's version, computed once.
    pub fn identity(&self) -> Result<(String, String)> {
        if let Some(cached) = self.identity_cache.get() {
            return Ok(cached.clone());
        }
        let identity = Self {
            identity_cache: std::sync::OnceLock::new(),
            propagation_cache: std::sync::OnceLock::new(),
            qualified_cache: std::sync::OnceLock::new(),
            ..self.clone()
        };
        let computed = (
            controller::fingerprint(&identity)?,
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
    /// Explicit observation rules for every bound feature; never infer a
    /// legacy zero-tolerance prediction when the release omits a rule.
    pub fn observation_rules(&self) -> &[FeatureObservation] {
        &self.binding.observation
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
        &mut self,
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
        &mut self,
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
        &mut self,
        state: &EngineState,
        delivered: &Delivered,
        now_ns: u64,
    ) -> Result<Proposal> {
        self.propose_inner(state, delivered, now_ns, true, false)
    }
    fn propose_inner(
        &mut self,
        state: &EngineState,
        delivered: &Delivered,
        now_ns: u64,
        observation_only: bool,
        enforce_readiness: bool,
    ) -> Result<Proposal> {
        state.check_model_available()?;
        if now_ns >= self.expires_ns || (now_ns as f64 / 1e9 - delivered.time).abs() > 1e-9 {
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
        // Before a fixed-T window: decide at its start with the certified
        // long-run rate penalty on every gate margin (`FarHorizon`).
        let window_start = self.value.slices.last().ok_or("empty QVI value")?.time;
        let (value_time, far_penalty, ranking_margin) = match (&self.clock, &self.far_horizon) {
            (Some(clock), _) => (clock.decision_time, 0.0, [0.0; 3]),
            // Before the window: no new risk (an infinite gate penalty),
            // and rankings only where identified (see `FarHorizon`).
            (None, far) if delivered.time < window_start => {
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
        let mut decision = self.value.decide(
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
        if self.clock.is_some() || value_time != delivered.time {
            // Back onto the kernel clock: the review is the same span after
            // the decision.
            decision.next_review = delivered.time + (decision.next_review - value_time);
            decision.time = delivered.time;
            if decision.next_review <= delivered.time {
                return Err("receding-horizon review does not advance the kernel clock".into());
            }
        }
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
        let readiness = self.readiness(
            state,
            &information,
            &decision.choice,
            &plan,
            &artifact_hash,
            now_ns,
            observation_only,
        )?;
        if enforce_readiness && !observation_only && !readiness.admits_send() {
            return Err(format!(
                "action readiness refused the candidate: {}",
                readiness.refusal()
            ));
        }
        Ok(Proposal {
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
        let paired = self.value.error.total()? + w;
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
            &self.value,
            restricted,
            bound,
            self.maximum_review_seconds,
            &self.baseline_action,
            &risk,
        )?;
        Ok(Some(GatedValue {
            admission_bound: bound,
            value: qvi::solve(&model, &self.value.domain, options, None)?,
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
    fn readiness(
        &self,
        state: &EngineState,
        information: &qvi::State,
        choice: &qvi::Choice,
        plan: &Plan,
        artifact_hash: &str,
        now_ns: u64,
        observation_only: bool,
    ) -> Result<ReadinessCertificate> {
        let risk_increasing = Self::adds_risk(plan);
        let selected = match choice {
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
        } else {
            ReadinessConclusion::Ready
        };
        let terminal_time = self
            .value
            .slices
            .first()
            .ok_or("missing terminal value slice")?
            .time;
        let terminal_matches_expiry = terminal_time == self.expires_ns as f64 / 1_000_000_000.0;
        let complete_errors = self.value.error.total().is_some()
            && self
                .restricted_value
                .as_ref()
                .and_then(|value| value.error.total())
                .is_some()
            && self
                .gated_value
                .as_ref()
                .and_then(|value| value.value.error.total())
                .is_some();
        let excluded = self.value.off_mesh_exclusions.saturating_add(
            self.gated_value
                .as_ref()
                .map_or(0, |gated| gated.value.off_mesh_exclusions),
        );
        let before_window = self.clock.is_none()
            && self
                .value
                .slices
                .last()
                .is_some_and(|slice| (now_ns as f64 / 1e9) < slice.time);
        let value = if risk_increasing && before_window {
            ReadinessConclusion::Blocked {
                reason: "new risk before the value window is unsupported: no per-action Q \
                         certificate for t < start (#130)"
                    .into(),
            }
        } else if risk_increasing && self.clock.is_some() {
            ReadinessConclusion::Blocked {
                reason: "rolling/receding clock is not a fixed absolute T".into(),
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
        } else if risk_increasing && !complete_errors {
            ReadinessConclusion::Unknown {
                reason: "candidate, shared wealth, numerical or outside-action error is unknown"
                    .into(),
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
        let qualified = self
            .action_qualification(information.mode, selected, now_ns)
            .is_some();
        let diagnostic = risk_increasing && !self.risk_actions_qualified()?;
        let action = if diagnostic {
            ReadinessConclusion::Blocked {
                reason: "diagnostic release: its continuation value counts risk actions without real own-order qualification, so it admits no new risk".into(),
            }
        } else if risk_increasing && !structured {
            ReadinessConclusion::Unknown {
                reason: "candidate lacks calibrated multi-slot execution/FSM support".into(),
            }
        } else if risk_increasing && !qualified {
            ReadinessConclusion::Unknown {
                reason: "candidate lacks real own-order survival/fill/cancel/latency/mature-price/net-wealth qualification".into(),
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
            value_hash: controller::fingerprint(&self.value)?,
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
            candidate_hash: controller::fingerprint(&(choice, plan))?,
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
        self.value.error.unknown_terms()
    }
    pub fn has_unknown_value_error(&self) -> bool {
        !self.unknown_value_errors().is_empty()
    }
    pub fn validate(&self) -> Result<()> {
        self.model.validate()?;
        let mut qualified = std::collections::BTreeSet::new();
        for qualification in &self.action_qualifications {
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
                        || (!s.policy.is_empty() && s.value.len() != s.policy.len())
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
                    || (!s.policy.is_empty() && s.policy.len() != nodes)
                    || s.value.iter().any(|v| !v.is_finite())
            })
        {
            return Err("invalid continuous value artifact support".into());
        }
        if self.binding.observation.len() != self.binding.features.len() {
            return Err("feature observation contract dimension mismatch".into());
        }
        if let Some(far) = &self.far_horizon
            && *far
                != FarHorizon::from_values(
                    &self.value,
                    self.restricted_value.as_ref(),
                    self.gated_value.as_ref().map(|u| &u.value),
                )?
        {
            return Err("far-horizon rate bounds are not those of the released values".into());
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
