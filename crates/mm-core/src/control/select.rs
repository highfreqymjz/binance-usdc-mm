//! Legal reference actions, inventory-policy rows and published-action
//! execution. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::fill::PostRejectionBound;
use super::fill::{FillMoments, Life};
use super::interval::Interval;
use super::inventory::{
    SolverWork, reserve_solver_buffers, reserve_solver_items, solver_resource_exhausted,
};
use super::kernel::{self, KernelInput};
use super::market::Touch;
use super::model::{CommandOperation, Model};
use super::snapshot::LocalContinuation;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
use std::borrow::Cow;
use serde::{de, Deserialize, Deserializer, Serialize};
use std::fmt;

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
#[derive(Clone)]
pub struct ControlInputs<'a> {
    pub now_ns: u64,
    pub(crate) official_mark: &'a crate::facts::OfficialMark,
    /// The authorization boundary, distinct from the end of published coverage.
    pub(crate) operating_end_ns: u64,
    pub(crate) official_mark_risk: Option<&'a super::mark_risk::OfficialMarkRiskEvidence>,
    pub(crate) funding_horizon: Option<&'a super::snapshot::HorizonFundingEvidence>,
    /// Official Mark ticks the valuation prices (`State::valuation_mark_ticks`).
    pub mark_domain_ticks: Interval,
    pub inventory_lots: i64,
    pub touch: Touch,
    pub(crate) venue_passive_touch_atoms: Option<(i64, i64)>,
    pub(crate) venue_quote_bounds_atoms: Option<[i128; 2]>,
    pub book: &'a crate::facts::Book,
    pub contract: &'a crate::contracts::Contract,
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub memory_h: Vec<Vec<f64>>,
    pub features: Vec<f64>,
    pub orders: Vec<OrderBelief>,
    /// Every unresolved command that still owns an order, including waiting
    /// commands: its order keeps its obligation and is valued in flight.
    pub(crate) pending: Vec<PendingCommand>,
    pub(crate) reachable_inventory_lots: [i64; 2],
    pub(crate) own_price_bounds: Vec<(i8, i64)>,
    /// The support [lower, upper] of the lots by which the inventory at the
    /// cut differs from the booked position: unbooked executions of
    /// unsettled terminal reports and the possible fills of protective
    /// reduce-only orders and Reduce commands
    /// (`State::unallocated_inventory_lots`). Unknown when an unsettled
    /// report names no order of the Core.
    pub(crate) unallocated: std::result::Result<[i64; 2], String>,
    /// Additional Post capacity before checking price-specific rules.
    /// None excludes the direction by mandate. Some(0) still permits Amend.
    pub bid_lots: Option<i64>,
    pub ask_lots: Option<i64>,
    pub amend_allowed: bool,
    pub cancel_allowed: bool,
    pub money_per_lot_tick: f64,
    /// Venue requests still admissible for economic commands at the cut.
    pub request_headroom: u32,
    /// Each fixed request window at the cut and what one economic Post,
    /// Cancel and Amend costs in it (final design §4). Unknown (Err) without
    /// the window's server-counter baseline.
    pub(crate) request_windows: std::result::Result<Vec<RequestWindow>, String>,
    /// Next official Funding settlement on the decision clock.
    pub funding_review_limit_ns: u64,
    pub funding_time_support_ns: [u64; 2],
    pub seconds_to_expiry: f64,
    pub next_order_id: u64,
    pub next_command_id: u64,
}

/// One fixed request window at the cut with the cost of one economic Post,
/// Cancel and Amend in it (0: not charged there).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestWindow {
    pub state: crate::request_budget::WindowState,
    pub costs: [u64; 3],
}

impl RequestWindow {
    /// Commands of `operation` the window still admits: n of W(n, τ).
    pub fn admits(&self, operation: CommandOperation) -> Option<u64> {
        let cost = self.costs[match operation {
            CommandOperation::Post => 0,
            CommandOperation::Cancel => 1,
            CommandOperation::Amend => 2,
        }];
        (cost > 0).then(|| self.state.remaining / cost)
    }
}

/// One unresolved Post, Cancel or Amend at the cut (final design §6: the
/// old order can still fill until the command takes effect).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct PendingCommand {
    pub command_id: u64,
    pub order_id: u64,
    pub operation: CommandOperation,
    pub side: i8,
    pub booked_filled_lots: i64,
    pub fully_filled_generation: Option<u64>,
    /// Generation named by the request and, for Amend, its proposed successor.
    pub order_generation: u64,
    pub new_generation: Option<u64>,
    /// The same decision cut used by the command calibration producer.
    pub decision_ns: u64,
    pub attempted_ns: Option<u64>,
    pub sent_ns: Option<u64>,
    /// Waiting commands have not acquired a venue obligation.
    pub waiting_after_ack: Option<[u64; kernel::joint_fill::MAX_COMMAND_DEPENDENCIES]>,
    pub post: Option<(i8, i64, i64)>,
    /// The requested price (ticks) and total lots of an Amend.
    pub amend: Option<(i64, i64)>,
}

impl PendingCommand {
    fn age_ns(self, now_ns: u64) -> Result<u64> {
        now_ns.checked_sub(self.decision_ns)
            .ok_or_else(|| format!("command {} decision follows the cut", self.command_id))
    }
}

impl ControlInputs<'_> {
    /// Commands of `operation` the cut's request windows still admit
    /// before the first of them resets: the fewest over the windows that
    /// charge it, with the pending-command capacity. Hard legal domain
    /// (final design §2.2); None when a window lacks its server-counter
    /// baseline, which leaves admission to the Core's own check of the
    /// command.
    pub(crate) fn admitted(&self, operation: CommandOperation) -> Option<u64> {
        let windows = self.request_windows.as_ref().ok()?;
        Some(
            windows
                .iter()
                .filter_map(|window| window.admits(operation))
                .fold(u64::from(self.request_headroom), u64::min),
        )
    }

    /// Prove from the current order and venue constraints that Keep is the
    /// only ordinary action. Pending or ambiguous obligations need reconciliation.
    pub(crate) fn only_wait_is_admissible(&self) -> Result<bool> {
        if self.unallocated != Ok([0, 0]) || !self.pending.is_empty() {
            return Ok(false);
        }
        let mut occupied = [false; 2];
        for order in self.orders.iter().filter(|order| order.remaining_lots > 0) {
            if !order.resting
                || order.command_pending
                || order.reduce_only
                || !matches!(order.side, -1 | 1)
            {
                return Ok(false);
            }
            if std::mem::replace(&mut occupied[usize::from(order.side < 0)], true) {
                return Ok(false);
            }
        }
        if occupied == [false; 2] && !self.own_price_bounds.is_empty() {
            return Ok(false);
        }
        if self.request_headroom == 0 {
            return Ok(true);
        }
        let can_amend = self.amend_allowed
            && occupied
                .into_iter()
                .zip([self.bid_lots, self.ask_lots])
                .any(|(present, capacity)| present && capacity.is_some());
        if (occupied.contains(&true) && self.cancel_allowed) || can_amend {
            return Ok(false);
        }
        if occupied == [true; 2] || !self.contract.capabilities.post_only {
            return Ok(true);
        }
        let limits = &self.contract.limits;
        let minimum = if limits.max_price > 0 {
            self.contract.minimum_post_lots(limits.max_price)?
        } else {
            1 + (limits.min_quantity.max(1) - 1) / self.lot_atoms
        };
        Ok(occupied
            .into_iter()
            .zip([self.bid_lots, self.ask_lots])
            .all(|(present, room)| present || room.is_none_or(|capacity| capacity < minimum)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Keep,
    Cancel {
        order_id: u64,
    },
    Post {
        side: i8,
        price_ticks: i64,
        lots: i64,
    },
    PostPair {
        first_side: i8,
        first_price_ticks: i64,
        first_lots: i64,
        second_side: i8,
        second_price_ticks: i64,
        second_lots: i64,
    },
    Amend {
        order_id: u64,
        price_ticks: i64,
        total_lots: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub label_style: CandidateLabelStyle,
    pub kind: CandidateKind,
    pub plan: Plan,
    pub risk_increasing: bool,
    pub requests: u32,
}

/// How a candidate's display label is chosen. The label itself is formatted
/// only when a decision is reported, rather than for every reference quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateLabelStyle {
    Action,
    Keep,
    Wait,
    ProtectiveCancel,
}

impl Candidate {
    pub fn label(&self) -> String {
        match self.label_style {
            CandidateLabelStyle::Action => candidate_label(&self.kind),
            CandidateLabelStyle::Keep => "keep".into(),
            CandidateLabelStyle::Wait => "wait".into(),
            CandidateLabelStyle::ProtectiveCancel => match &self.kind {
                CandidateKind::Cancel { order_id } => format!("protect-cancel-{order_id}"),
                _ => candidate_label(&self.kind),
            },
        }
    }
}

/// The type of evidence recorded when a candidate or search region is left
/// out. Formatting is deferred to the reporting path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OmissionCode {
    RequestQuota,
    UnvaluedModel,
    UnvaluedCoverage,
    UnvaluedNumerical,
    UnvaluedBudget,
    QueueContinuation,
    QueueLawMissing,
    QueueSupportCapped,
    SearchBudgetEnded,
    CandidateRejected,
    CrossClass,
    NumericalUnresolved,
    ForecastLabel,
    UnreachableCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum OmissionSubject {
    Candidate(CandidateKind),
    PostPrice { side: i8, price_ticks: i64 },
    PostSide { side: i8 },
    AmendPrice { order_id: u64, price_ticks: i64 },
    AmendOrder { order_id: u64 },
    QueueContinuation,
    QueueLaw,
    CrossClass,
    NumericalUnresolved,
    ForecastLabel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum OmissionDetail {
    Text(Cow<'static, str>),
    PrefixedText {
        prefix: OmissionPrefix,
        detail: Cow<'static, str>,
    },
    QueueRange {
        operation: QueueRangeOperation,
        minimum: i64,
        maximum: i64,
        held: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QueueRangeOperation {
    Post,
    Amend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OmissionPrefix {
    RequestQuota,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Omission {
    pub subject: OmissionSubject,
    pub code: OmissionCode,
    detail: OmissionDetail,
}

impl Omission {
    fn text(
        subject: OmissionSubject,
        code: OmissionCode,
        detail: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            subject,
            code,
            detail: OmissionDetail::Text(detail.into()),
        }
    }

    fn request_quota(subject: OmissionSubject, detail: impl Into<Cow<'static, str>>) -> Self {
        Self {
            subject,
            code: OmissionCode::RequestQuota,
            detail: OmissionDetail::PrefixedText {
                prefix: OmissionPrefix::RequestQuota,
                detail: detail.into(),
            },
        }
    }

    fn queue_range(
        subject: OmissionSubject,
        operation: QueueRangeOperation,
        minimum: i64,
        maximum: i64,
        held: i64,
    ) -> Self {
        Self {
            subject,
            code: OmissionCode::QueueSupportCapped,
            detail: OmissionDetail::QueueRange {
                operation,
                minimum,
                maximum,
                held,
            },
        }
    }

    pub fn label(&self) -> String {
        match &self.subject {
            OmissionSubject::Candidate(kind) => candidate_label(kind),
            OmissionSubject::PostPrice { side, price_ticks } => {
                format!("post-{side}-{price_ticks}")
            }
            OmissionSubject::PostSide { side } => format!("post-{side}"),
            OmissionSubject::AmendPrice {
                order_id,
                price_ticks,
            } => format!("amend-{order_id}-{price_ticks}"),
            OmissionSubject::AmendOrder { order_id } => format!("amend-{order_id}"),
            OmissionSubject::QueueContinuation => "queue-continuation".into(),
            OmissionSubject::QueueLaw => "queue-law".into(),
            OmissionSubject::CrossClass => "cross-class".into(),
            OmissionSubject::NumericalUnresolved => "numerical_unresolved".into(),
            OmissionSubject::ForecastLabel => "forecast-label".into(),
        }
    }

    pub fn reason(&self) -> String {
        match &self.detail {
            OmissionDetail::Text(detail) => detail.to_string(),
            OmissionDetail::PrefixedText { prefix, detail } => match prefix {
                OmissionPrefix::RequestQuota => format!("request quota: {detail}"),
            },
            OmissionDetail::QueueRange {
                operation,
                minimum,
                maximum,
                held,
            } => match (operation, held < minimum) {
                (QueueRangeOperation::Post, true) => format!(
                    "every quantity of {minimum}..={maximum} ends past the held queue continuation (requested): unvalued at this cut"
                ),
                (QueueRangeOperation::Post, false) => format!(
                    "quantities above {held} of {minimum}..={maximum} end past the held queue continuation (requested): unvalued at this cut"
                ),
                (QueueRangeOperation::Amend, true) => format!(
                    "every total of {minimum}..={maximum} ends past the held queue continuation (requested): unvalued at this cut"
                ),
                (QueueRangeOperation::Amend, false) => format!(
                    "totals above {held} of {minimum}..={maximum} end past the held queue continuation (requested): unvalued at this cut"
                ),
            },
        }
    }

    pub fn is_post_side(&self, side: i8) -> bool {
        matches!(
            &self.subject,
            OmissionSubject::PostPrice { side: omitted, .. }
                | OmissionSubject::PostSide { side: omitted }
                if *omitted == side
        )
    }
}

/// The frozen side of one decision's fill forecast (final design §12): the
/// order the forecast is about, the same forecast under the base law (the
/// public laws without the private calibration: removal odds 1 and no
/// fill-conditional price residual; the command laws have no other base
/// law and are the same in both), the expected price change carried by the
/// filled lots under each, and the scalars the label is measured against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForecastLabel {
    /// The resting order the forecast is about; None for a new Post, whose
    /// identity is in the decision's plan.
    #[serde(deserialize_with = "Option::deserialize")]
    pub order_id: Option<u64>,
    pub side: i8,
    pub price_ticks: i64,
    /// Q: the lots the forecast's order can fill.
    pub lots: i64,
    pub base: FillMoments,
    /// E[Σ_k ΔM̃ · 1{lot k filled}] over the step, ticks × lots: under the
    /// released law (with the private residual) and under the base law.
    pub lot_change_ticks: f64,
    pub base_lot_change_ticks: f64,
    /// M̃ at the cut (`InventoryReview::point_reference_ticks`), ticks: the
    /// coordinate of the price changes above.
    pub reference_ticks: f64,
    /// Frozen schedule for checking a private trade at its own size.
    pub maker_fee: super::reward::MakerFee,
    /// The other side's order resting through the same step, when there is
    /// one (final design §12: both sides' fills share one probability mass).
    #[serde(deserialize_with = "Option::deserialize")]
    pub other_side: Option<OtherSideForecast>,
}

/// The opposite side of a two-sided step: its point fill probability and
/// fill lots, and the joint P(F_b > 0, F_a > 0) and E[F_bF_a]. A live row
/// is one aggregate trade with one aggressor, which reaches at most one
/// side, so both are zero on every row and in the step: the joint the
/// valuation uses, frozen so its Fréchet bounds can be checked against the
/// marginals and the realized fills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtherSideForecast {
    pub order_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_lots: Option<i64>,
    pub probability: f64,
    pub lots: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_lots: Option<f64>,
    /// E[Σ ΔM̃ 1{lot fills}] under the other side's current and base laws.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lot_change_ticks: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_lot_change_ticks: Option<f64>,
    pub joint_probability: f64,
    pub joint_lots: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evaluated {
    pub candidate: Candidate,
    /// J(a) − J(Keep/Wait): the candidate's total advantage over the
    /// baseline on the common finite-horizon objective, money. Never a rate.
    /// A point when every command outcome has a point law; otherwise its
    /// envelope over the support of the unknown outcome masses, each end
    /// paired with the baseline under the same masses
    /// (`Decision::outcome_support`).
    pub score: Interval,
    pub elapsed_seconds: Interval,
    pub rows: usize,
    /// Fill forecast from the same command branches used to compute value.
    #[serde(deserialize_with = "Option::deserialize")]
    pub command_fill_forecast: Option<FillMoments>,
    /// What the decision froze beside that forecast for its matured label
    /// (final design §12, #409 M4).
    #[serde(deserialize_with = "Option::deserialize")]
    pub forecast_label: Option<ForecastLabel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// The no-request baseline (Keep) when no candidate has a positive estimate.
    Baseline,
    /// The index into `Decision::evaluated`.
    Candidate(usize),
    /// The ranking against the baseline is not resolved by the enclosures.
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DesiredQuote {
    key: OrderKey,
    side: i8,
    price_ticks: i64,
    remaining_lots: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesiredState {
    orders: Vec<DesiredQuote>,
    reachable_inventory_lots: [i64; 2],
}

impl DesiredState {
    fn at_cut(inputs: &ControlInputs<'_>) -> Self {
        let mut orders: Vec<_> = inputs
            .orders
            .iter()
            .filter(|order| order.remaining_lots > 0)
            .map(|order| DesiredQuote {
                key: OrderKey {
                    id: order.order_id,
                    generation: order.generation,
                },
                side: order.side,
                price_ticks: order.price_ticks,
                remaining_lots: order.remaining_lots,
            })
            .collect();
        orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
        Self {
            orders,
            reachable_inventory_lots: inputs.reachable_inventory_lots,
        }
    }

    fn propose(&self, inputs: &ControlInputs<'_>, candidate: &Candidate) -> Result<Self> {
        let mut target = self.clone();
        let (quote, extra) = match candidate.kind {
            CandidateKind::Keep => return Ok(target),
            CandidateKind::Cancel { order_id } => {
                let index = self.working_order_index(inputs, order_id)?;
                target.orders.remove(index);
                // The old order remains executable until cancellation is confirmed.
                return Ok(target);
            }
            CandidateKind::Post {
                side,
                price_ticks,
                lots,
            } => {
                let [
                    Command {
                        action: Action::Post { key, .. },
                        ..
                    },
                ] = candidate.plan.commands.as_slice()
                else {
                    return Err("post target lacks a reserved order identity".into());
                };
                if self.orders.iter().any(|order| order.key.id == key.id) {
                    return Err("post target reuses a working order identity".into());
                }
                (
                    DesiredQuote {
                        key: key.clone(),
                        side,
                        price_ticks,
                        remaining_lots: lots,
                    },
                    lots,
                )
            }
            CandidateKind::PostPair {
                first_side,
                first_price_ticks,
                first_lots,
                second_side,
                second_price_ticks,
                second_lots,
            } => {
                let [first, second] = candidate.plan.commands.as_slice() else {
                    return Err("two-sided target lacks two reserved order identities".into());
                };
                let expected = [
                    (first_side, first_price_ticks, first_lots),
                    (second_side, second_price_ticks, second_lots),
                ];
                let mut seen_sides = [false; 2];
                for (command, (side, price_ticks, lots)) in
                    [first, second].into_iter().zip(expected)
                {
                    let Action::Post {
                        key,
                        side: command_side,
                        price,
                        lots: command_lots,
                    } = &command.action else {
                        return Err("two-sided target contains a non-Post command".into());
                    };
                    if (*command_side, *price, *command_lots) != (side, price_ticks, lots)
                        || !matches!(side, -1 | 1)
                        || price_ticks <= 0
                        || lots <= 0
                    {
                        return Err("two-sided target differs from its evaluated quote pair".into());
                    }
                    let side_index = usize::from(side > 0);
                    if std::mem::replace(&mut seen_sides[side_index], true)
                        || target.orders.iter().any(|order| order.key.id == key.id)
                        || target.orders.iter().any(|order| order.side == side)
                    {
                        return Err("two-sided target conflicts with a working order".into());
                    }
                    target.reachable_inventory_lots[side_index] = target
                        .reachable_inventory_lots[side_index]
                        .checked_add(i64::from(side) * lots)
                        .ok_or("desired exposure overflow")?;
                    target.orders.push(DesiredQuote {
                        key: key.clone(),
                        side,
                        price_ticks,
                        remaining_lots: lots,
                    });
                }
                if seen_sides != [true, true] || candidate.requests != 2 {
                    return Err("two-sided target must contain one Post on each side".into());
                }
                target.orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
                return Ok(target);
            }
            CandidateKind::Amend {
                order_id,
                price_ticks,
                total_lots,
            } => {
                let index = self.working_order_index(inputs, order_id)?;
                let previous = target.orders.remove(index);
                let filled = inputs
                    .orders
                    .iter()
                    .find(|order| {
                        order.order_id == order_id && order.generation == previous.key.generation
                    })
                    .ok_or("missing amendment working order")?
                    .filled_lots;
                let remaining_lots = total_lots
                    .checked_sub(filled)
                    .ok_or("amendment quantity overflow")?;
                let extra = remaining_lots
                    .saturating_sub(previous.remaining_lots)
                    .max(0);
                let generation = previous
                    .key
                    .generation
                    .checked_add(1)
                    .ok_or("order generation overflow")?;
                (
                    DesiredQuote {
                        key: OrderKey {
                            id: order_id,
                            generation,
                        },
                        side: previous.side,
                        price_ticks,
                        remaining_lots,
                    },
                    extra,
                )
            }
        };
        if !matches!(quote.side, -1 | 1) || quote.price_ticks <= 0 || quote.remaining_lots <= 0 {
            return Err("invalid desired quote".into());
        }
        let side = usize::from(quote.side > 0);
        target.reachable_inventory_lots[side] = target.reachable_inventory_lots[side]
            .checked_add(i64::from(quote.side) * extra)
            .ok_or("desired exposure overflow")?;
        if target.orders.iter().any(|other| other.side == quote.side) || target.orders.len() >= 2 {
            return Err("ordinary target exceeds one quote per side".into());
        }
        target.orders.push(quote);
        target
            .orders
            .sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
        Ok(target)
    }

    fn working_order_index(&self, inputs: &ControlInputs<'_>, order_id: u64) -> Result<usize> {
        if inputs
            .pending
            .iter()
            .any(|command| command.order_id == order_id)
        {
            return Err("target order has an unresolved command".into());
        }
        let old = inputs
            .orders
            .iter()
            .find(|order| {
                order.order_id == order_id
                    && order.resting
                    && !order.command_pending
                    && order.remaining_lots > 0
            })
            .ok_or("target has no confirmed working order")?;
        self.orders
            .iter()
            .position(|quote| quote.key.id == order_id && quote.key.generation == old.generation)
            .ok_or_else(|| "target has no matching working order generation".into())
    }

    fn plan_from(
        &self,
        working: &Self,
        inputs: &ControlInputs<'_>,
        expected: &Plan,
    ) -> Result<Plan> {
        let removed: Vec<_> = working
            .orders
            .iter()
            .filter(|quote| !self.orders.contains(quote))
            .collect();
        let added: Vec<_> = self
            .orders
            .iter()
            .filter(|quote| !working.orders.contains(quote))
            .collect();
        let mut actions = Vec::with_capacity(expected.commands.len());
        match (removed.as_slice(), added.as_slice()) {
            ([], []) => {}
            ([], [first]) => actions.push(Action::Post {
                key: first.key.clone(),
                side: first.side,
                price: first.price_ticks,
                lots: first.remaining_lots,
            }),
            ([], [first, second]) if first.side != second.side => {
                actions.extend([first, second].into_iter().map(|quote| Action::Post {
                    key: quote.key.clone(),
                    side: quote.side,
                    price: quote.price_ticks,
                    lots: quote.remaining_lots,
                }));
            }
            ([quote], []) => actions.push(Action::Cancel {
                key: quote.key.clone(),
            }),
            ([old], [new]) if old.key.id == new.key.id && old.side == new.side => {
                let working_order = inputs
                    .orders
                    .iter()
                    .find(|order| {
                        order.order_id == old.key.id && order.generation == old.key.generation
                    })
                    .ok_or("desired amendment has no working order generation")?;
                actions.push(Action::Amend {
                    key: old.key.clone(),
                    new_generation: new.key.generation,
                    price: new.price_ticks,
                    total_lots: new
                        .remaining_lots
                        .checked_add(working_order.filled_lots)
                        .ok_or("desired amendment total overflow")?,
                });
            }
            _ => return Err("desired order set has no evaluated command transition".into()),
        }
        if expected.commands.len() != actions.len()
            || expected.commands.iter().any(|command| !actions.contains(&command.action))
        {
            return Err("desired order transition differs from its evaluated command plan".into());
        }
        let plan = expected.clone();
        plan.validate()?;
        Ok(plan)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EconomicQualification {
    NotApplicable,
    PositiveEstimatedAdvantage,
    /// A Cancel of a resting order whose queue has no law at this cut (no
    /// queue belief, or a position beyond the continuation the cut could
    /// solve): its Keep cannot be valued, so no advantage is claimed for or
    /// against it. The order's obligation stays real until the venue
    /// confirms the cancel; the legal protection is to cancel it, and the
    /// side is valued again from an identifiable entry afterwards (final
    /// design §7: model missing is not no advantage). Risk-reducing only.
    QueueLawMissing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub now_ns: u64,
    pub model_sha256: String,
    /// Economic snapshot identity.
    pub basis_sha256: String,
    pub evaluated: Vec<Evaluated>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub evaluated_count: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub omission_count: Option<usize>,
    pub baseline: usize,
    pub choice: Choice,
    /// The economically selected resting inventory obligations, before venue execution.
    #[serde(deserialize_with = "Option::deserialize")]
    pub desired_state: Option<DesiredState>,
    /// When the step is reviewed at the latest (ns).
    pub review_ns: u64,
    /// Candidates generated but not evaluated, with the reason.
    pub omissions: Vec<Omission>,
    pub horizon_seconds: f64,
    pub economic_qualification: EconomicQualification,
    /// Scheduling signal from inventory sensitivity or a possible ranking change.
    pub continuation_affects_choice: bool,
    /// Coverage of the live price × quantity scan (#407 K7).
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_scan: Option<LiveScanCoverage>,
    /// Theo, inventory marginals, curvature and the quote geometry of the
    /// chosen action, from the same scan (#407 K7).
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_surface: Option<LiveSurface>,
    /// Present when a command outcome had no point law at this cut: every
    /// candidate was then judged over the support of that outcome's mass
    /// and `Evaluated::score` is the envelope of its advantage (#407 K7).
    #[serde(deserialize_with = "Option::deserialize")]
    pub outcome_support: Option<OutcomeSupport>,
    /// The winner's full action-advantage interval under the shared model.
    #[serde(deserialize_with = "Option::deserialize")]
    pub advantage: Option<AdvantageBound>,
    /// The live selection's state labels (R3 §11, `LiveStatus`); None
    /// where no live scan ran.
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_status: Option<LiveStatus>,
    /// Set only by a revaluation of a frozen decision
    /// (`State::revalue_decision`, #409 M4): the action advantage at
    /// its cut, money. Never recorded.
    #[serde(skip)]
    pub revaluation: Option<f64>,
}

/// A live winner's action-difference interval under the shared declared
/// model, including local successor support and its numerical enclosure.
/// The action is admissible only when the lower endpoint is positive.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AdvantageBound {
    pub lower_bound: f64,
    pub upper_bound: f64,
}

// Historical checkpoints/WAL serialized AdvantageBound as {advantage, error}.
// deny_unknown_fields would reject them on restore, so keep both names and
// map advantage→lower_bound, error→upper_bound. New checkpoints use
// lower_bound/upper_bound.
impl<'de> Deserialize<'de> for AdvantageBound {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AdvantageBoundVisitor;
        impl<'de> de::Visitor<'de> for AdvantageBoundVisitor {
            type Value = AdvantageBound;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "struct AdvantageBound { lower_bound: f64, upper_bound: f64 } \
                     (legacy: { advantage: f64, error: f64 })",
                )
            }
            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut lower_bound: Option<f64> = None;
                let mut upper_bound: Option<f64> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "lower_bound" | "advantage" => {
                            if lower_bound.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "lower_bound / advantage",
                                ));
                            }
                            lower_bound = Some(map.next_value()?);
                        }
                        "upper_bound" | "error" => {
                            if upper_bound.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "upper_bound / error",
                                ));
                            }
                            upper_bound = Some(map.next_value()?);
                        }
                        _ => {
                            return Err(de::Error::unknown_field(
                                &key,
                                &["lower_bound", "upper_bound", "advantage", "error"],
                            ))
                        }
                    }
                }
                let lower_bound = lower_bound
                    .ok_or_else(|| de::Error::missing_field("lower_bound"))?;
                let upper_bound = upper_bound
                    .ok_or_else(|| de::Error::missing_field("upper_bound"))?;
                Ok(AdvantageBound {
                    lower_bound,
                    upper_bound,
                })
            }
        }
        deserializer.deserialize_map(AdvantageBoundVisitor)
    }
}

/// The state labels of one live selection (R3 §11). A positive advantage
/// can stand with an unproven global ranking and with an incomplete
/// search; uncovered candidates or an advantage whose sign the error
/// cannot fix are never reported as no positive edge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveStatus {
    /// A command was chosen with Â − ε > 0 against a certified ε.
    pub positive_economic_advantage: bool,
    /// A winner whose global ordering is not proven: the search is
    /// incomplete, or another valued candidate's greatest advantage
    /// reaches the winner's certified lower bound.
    pub ranking_unproven: bool,
    /// Prices or pair quantities were not valued: the budget ended, the
    /// support capped a range, a published table (the held queue
    /// continuation, the value window, the covered book) ends before a
    /// candidate's reads, or a two-sided domain was left open.
    pub search_incomplete: bool,
    /// Some candidate's value is Unknown: a law without a point or support,
    /// or a difference across closed classes far from every boundary.
    pub model_unidentified: bool,
    /// Some candidate's sign is not known: a possible positive advantage
    /// within its error, a sign on either side of an error that is an
    /// empirical estimate and no certificate, or a valuation whose
    /// arithmetic failed.
    pub numerical_unresolved: bool,
    /// The whole legal domain was valued and identified, and no candidate
    /// has a possible positive advantage.
    pub no_positive_edge: bool,
}

impl Decision {
    pub fn candidate_count(&self) -> usize {
        self.evaluated_count.unwrap_or(self.evaluated.len())
    }

    pub fn omitted_count(&self) -> usize {
        self.omission_count.unwrap_or(self.omissions.len())
    }

    fn push_omission_record(&mut self, build: impl FnOnce() -> Omission) {
        if self.omissions.len() < 4 {
            self.omissions.push(build());
        }
    }

    pub(crate) fn push_omission(&mut self, build: impl FnOnce() -> Omission) {
        let count = self.omitted_count().saturating_add(1);
        self.omission_count = Some(count);
        self.push_omission_record(build);
    }

    fn count_omissions(&mut self, count: usize) {
        if count > 0 {
            self.omission_count = Some(self.omitted_count().saturating_add(count));
        }
    }

    pub(crate) fn retain_execution_evidence(&mut self) {
        // The selected candidate owns the risk authorization and command
        // forecast. Counts feed telemetry.
        if self.evaluated.len() > 2 && self.baseline == 0 {
            self.evaluated_count = Some(self.evaluated.len());
            if let Choice::Candidate(index) = self.choice
                && index > 0
            {
                self.evaluated.swap(1, index);
                self.choice = Choice::Candidate(1);
                self.evaluated.truncate(2);
            } else {
                self.evaluated.truncate(1);
            }
        }
        if self.omissions.len() > 4 {
            if self.omission_count.is_none() {
                self.omission_count = Some(self.omissions.len());
            }
            self.omissions.truncate(4);
        }
    }

    pub fn requests_learner_refresh(&self) -> bool {
        self.continuation_affects_choice
    }

    pub fn chosen(&self) -> Option<&Evaluated> {
        match self.choice {
            Choice::Candidate(index) => self.evaluated.get(index),
            _ => None,
        }
    }

    /// An economic command is admitted only with the positive point
    /// advantage over Keep/Wait that the live decision computed at its own
    /// cut (#407 K7): `Q(a) − Q(Keep/Wait) > 0` with the published values.
    /// A protective Cancel of an order without a queue law
    /// (`EconomicQualification::QueueLawMissing`).
    pub(crate) fn protective_cancel_matches(&self, chosen: &Evaluated) -> bool {
        self.economic_qualification == EconomicQualification::QueueLawMissing
            && matches!(chosen.candidate.kind, CandidateKind::Cancel { .. })
            && !chosen.candidate.risk_increasing
            && chosen.score == Interval::point(0.0)
    }

    pub(crate) fn economic_admission_matches(&self, chosen: &Evaluated) -> bool {
        let score = chosen.score;
        // The signed lower endpoint of the full action-difference interval.
        score.validate().is_ok()
            && self.advantage.is_some_and(|bound| {
                bound.lower_bound > 0.0
                    && bound.lower_bound <= bound.upper_bound
                    && score.lower == bound.lower_bound
                    && bound.upper_bound == score.upper
            })
            && self.live_status.is_some_and(|status| status.positive_economic_advantage)
            && self.economic_qualification == EconomicQualification::PositiveEstimatedAdvantage
    }

    pub(crate) fn selected_plan(&self, inputs: &ControlInputs<'_>) -> Result<Plan> {
        let chosen = self
            .chosen()
            .ok_or("execution plan requires a chosen candidate")?;
        let desired = self
            .desired_state
            .as_ref()
            .ok_or("economic decision lacks its desired state")?;
        let working = DesiredState::at_cut(inputs);
        if working.propose(inputs, &chosen.candidate)? != *desired {
            return Err("desired order set or exposure changed after valuation".into());
        }
        let plan = desired.plan_from(&working, inputs, &chosen.candidate.plan)?;
        if plan != chosen.candidate.plan {
            return Err("desired state differs from the economically evaluated transition".into());
        }
        Ok(plan)
    }
}

/// Passive tick range before intersecting it with observed depth.
fn passive_price_ticks(inputs: &ControlInputs<'_>, side: i8) -> std::ops::RangeInclusive<i64> {
    let (Some((venue_bid, venue_ask)), Some([minimum_ask, maximum_bid])) = (
        inputs.venue_passive_touch_atoms,
        inputs.venue_quote_bounds_atoms,
    ) else {
        return std::ops::RangeInclusive::new(1, 0);
    };
    let tick = i128::from(inputs.tick_atoms);
    let limits = &inputs.contract.limits;
    let ceiling_tick = |atoms: i128| atoms / tick + i128::from(atoms % tick != 0);
    let (mut low, mut high) = if side > 0 {
        let opposite = inputs
            .own_price_bounds
            .iter()
            .filter_map(|&(side, price)| (side < 0).then_some(price))
            .fold(inputs.touch.ask_ticks, i64::min);
        let upper = (i128::from(opposite) - 1)
            .min((i128::from(venue_ask) - 1) / tick)
            .min(maximum_bid / tick);
        (1, upper)
    } else {
        let opposite = inputs
            .own_price_bounds
            .iter()
            .filter_map(|&(side, price)| (side > 0).then_some(price))
            .fold(inputs.touch.bid_ticks, i64::max);
        let lower = (i128::from(opposite) + 1)
            .max(i128::from(venue_bid) / tick + 1)
            .max(ceiling_tick(minimum_ask));
        (lower, i128::from(i64::MAX) / tick)
    };
    low = low.max(1).max(ceiling_tick(i128::from(limits.min_price)));
    if limits.max_price > 0 {
        high = high.min(i128::from(limits.max_price) / tick);
    }
    high = high.min(i128::from(i64::MAX) / tick);
    if low > high {
        return std::ops::RangeInclusive::new(1, 0);
    }
    low as i64..=high as i64
}

fn covered_price_ticks(
    inputs: &ControlInputs<'_>,
    side: i8,
    prices: &std::ops::RangeInclusive<i64>,
) -> Option<std::ops::RangeInclusive<i64>> {
    let coverage = inputs
        .book
        .coverage
        .as_ref()
        .filter(|_| inputs.book.invalid.is_none())?;
    let tick = inputs.tick_atoms;
    let floor =
        coverage.bid_floor.div_euclid(tick) + i64::from(coverage.bid_floor.rem_euclid(tick) != 0);
    Some(if side > 0 {
        (*prices.start()).max(floor)..=*prices.end()
    } else {
        *prices.start()..=(*prices.end()).min(coverage.ask_ceiling / tick)
    })
}

/// Build the bounded quote batch used by the Learner’s reference continuation.
/// Live Trader decisions use `optimize_live_quotes` and retain only an incumbent.
pub(crate) fn quote_candidates_with_work(
    inputs: &ControlInputs<'_>,
    model: &Model,
    work: &mut dyn SolverWork,
) -> Result<(Vec<Candidate>, [bool; 2])> {
    let mut candidates = Vec::new();
    reserve_candidate_batch(work, &mut candidates, 1)?;
    candidates.push(Candidate {
        label_style: CandidateLabelStyle::Keep,
        kind: CandidateKind::Keep,
        plan: Plan::default(),
        risk_increasing: false,
        requests: 0,
    });
    let complete = visit_posts(inputs, model, [false; 2], work, |candidate, work| {
        reserve_candidate_batch(work, &mut candidates, 1)?;
        candidates.push(candidate);
        Ok(())
    })?;
    Ok((candidates, complete))
}

/// One executable Post price with its legal quantity range.
#[derive(Debug, Clone, Copy)]
struct PostRow {
    side: i8,
    price: i64,
    price_atoms: i64,
    minimum: i64,
    max_lots: i64,
    certified: bool,
}

impl PostRow {
    fn legal(&self, inputs: &ControlInputs<'_>, lots: i64) -> Result<bool> {
        let atoms = lots
            .checked_mul(inputs.lot_atoms)
            .ok_or("quote quantity overflow")?;
        Ok(inputs
            .contract
            .limits
            .check(self.price_atoms, atoms, false)
            .is_ok())
    }

    fn visit_lots(
        &self,
        inputs: &ControlInputs<'_>,
        lots: i64,
        work: &mut dyn SolverWork,
        visit: &mut dyn FnMut(Candidate, &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        if lots < self.minimum || lots > self.max_lots {
            return Ok(());
        }
        work.charge(1)?;
        if self.certified || self.legal(inputs, lots)? {
            reserve_live_candidate_storage(work, 1)?;
            visit(
                post_candidate(
                    self.side,
                    self.price,
                    lots,
                    inputs.next_order_id,
                    inputs.next_command_id,
                ),
                work,
            )?;
        }
        Ok(())
    }
}

/// The largest Post before candidate-specific checks: account capacity
/// and the venue's quantity cap. None without post
/// only, without a request left in every window, or without capacity on
/// the side.
fn post_side_max_lots(inputs: &ControlInputs<'_>, side: i8) -> Option<i64> {
    if !inputs.contract.capabilities.post_only
        || inputs.request_headroom == 0
        || inputs.admitted(CommandOperation::Post) == Some(0)
    {
        return None;
    }
    let capacity = if side > 0 {
        inputs.bid_lots
    } else {
        inputs.ask_lots
    }?;
    Some(capacity.min(inputs.contract.limits.max_quantity / inputs.lot_atoms))
}

/// The terms of a Post at one price at this cut, pure in the inputs:
/// (the venue minimum at the price, the side's largest Post
/// `post_side_max_lots`, whether the price is generated: passive, inside
/// the covered book, with displayed depth there, and the minimum within the
/// largest). None without a Post on the side. The one test of every Post
/// generator (`visit_post_rows`, `post_generated`).
fn post_price_terms(
    inputs: &ControlInputs<'_>,
    side: i8,
    price: i64,
) -> Result<Option<(i64, i64, bool)>> {
    let Some(max_lots) = post_side_max_lots(inputs, side) else {
        return Ok(None);
    };
    let price_atoms = price
        .checked_mul(inputs.tick_atoms)
        .ok_or("quote price overflow")?;
    let minimum = inputs.contract.minimum_post_lots(price_atoms)?;
    let passive = passive_price_ticks(inputs, side);
    let generated = minimum <= max_lots
        && passive.contains(&price)
        && covered_price_ticks(inputs, side, &passive)
            .is_some_and(|covered| covered.contains(&price))
        && super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms)
            .is_some();
    Ok(Some((minimum, max_lots, generated)))
}

/// What one side's Post price domain gave (#407 K7).
#[derive(Debug, Clone, Copy)]
struct PostSide {
    /// Every legal price of the side was visited: none lacked depth coverage.
    complete: bool,
    /// Covered prices whose venue minimum exceeds the side's capacity.
    without_quantity: u32,
    /// Covered ticks left unvisited when the scan ran out of resources.
    uncovered: u32,
    budget_ended: bool,
}


/// Pull the working/previously leading ticks forward, then cover each remaining tick once.
fn price_order(
    range: std::ops::RangeInclusive<i64>,
    descending: bool,
    hints: [Option<i64>; 2],
) -> impl Iterator<Item = i64> {
    let first = hints[0].filter(|p| range.contains(p));
    let second = hints[1].filter(|p| Some(*p) != first && range.contains(p));
    let mut rest = range;
    first
        .into_iter()
        .chain(second)
        .chain(std::iter::from_fn(move || {
            loop {
                let p = if descending {
                    rest.next_back()?
                } else {
                    rest.next()?
                };
                if Some(p) != first && Some(p) != second {
                    return Some(p);
                }
            }
        }))
}

/// The venue minimum is nonincreasing in price. Count the prefix without
/// an admissible quantity without evaluating or visiting its price rows.
fn visit_post_rows(
    inputs: &ControlInputs<'_>,
    side: i8,
    nearest_first: bool,
    retain_partial: bool,
    preferred: Option<i64>,
    work: &mut dyn SolverWork,
    visit: &mut dyn FnMut(PostRow, &mut dyn SolverWork) -> Result<bool>,
) -> Result<PostSide> {
    let mut result = PostSide {
        complete: true,
        without_quantity: 0,
        uncovered: 0,
        budget_ended: false,
    };
    let Some(max_lots) = post_side_max_lots(inputs, side) else {
        return Ok(result);
    };
    let passive = passive_price_ticks(inputs, side);
    if passive.is_empty() {
        return Ok(result);
    }
    let highest_passive_atoms = passive
        .end()
        .checked_mul(inputs.tick_atoms)
        .ok_or("quote price overflow")?;
    if max_lots < inputs.contract.minimum_post_lots(highest_passive_atoms)? {
        return Ok(result);
    }
    let Some(covered) = covered_price_ticks(inputs, side, &passive) else {
        result.complete = false;
        return Ok(result);
    };
    // The venue minimum is nonincreasing in price. An uncovered lower
    // bid range can be excluded if even its highest tick is too small.
    if covered.is_empty() || *covered.end() < *passive.end() {
        result.complete = false;
    } else if *covered.start() > *passive.start() {
        let highest_uncovered_tick = covered
            .start()
            .checked_sub(1)
            .ok_or("uncovered quote tick underflow")?;
        let highest_uncovered = highest_uncovered_tick
            .checked_mul(inputs.tick_atoms)
            .ok_or("quote price overflow")?;
        result.complete &= max_lots < inputs.contract.minimum_post_lots(highest_uncovered)?;
    }
    // A bid is nearest the opposite side at its highest tick.
    let descending = nearest_first && side > 0;
    let range = covered;
    let mut remaining = i128::from(*range.end()) - i128::from(*range.start()) + 1;
    for price in price_order(range, descending, [preferred, None]) {
        if let Err(reason) = work.charge(1) {
            if !retain_partial || !solver_resource_exhausted(&reason) {
                return Err(reason);
            }
            result.complete = false;
            result.budget_ended = true;
            result.uncovered = u32::try_from(remaining).unwrap_or(u32::MAX);
            break;
        }
        remaining -= 1;
        let Some((minimum, max_lots, generated)) = post_price_terms(inputs, side, price)?
        else {
            break;
        };
        if max_lots < minimum {
            result.without_quantity = result.without_quantity.saturating_add(1);
            continue;
        }
        let price_atoms = price
            .checked_mul(inputs.tick_atoms)
            .ok_or("quote price overflow")?;
        let mut row = PostRow {
            side,
            price,
            price_atoms,
            minimum,
            max_lots,
            certified: false,
        };
        if !generated {
            // In the covered range, minimum within the largest: only the
            // displayed depth is missing.
            result.complete &= !row.legal(inputs, max_lots)?;
            continue;
        }
        // The public same-price FIFO law values every legal quantity. At
        // fixed price, quantity and minimum notional are interval
        // constraints on exchange lots: both endpoints certify the range.
        row.certified = row.legal(inputs, minimum)?
            && row.legal(inputs, max_lots)?
            && inputs.lot_atoms == inputs.contract.limits.units.lot;
        if !visit(row, work)? {
            result.complete = false;
            result.uncovered = u32::try_from(remaining).unwrap_or(u32::MAX);
            break;
        }
    }
    Ok(result)
}

/// Whether `quote_candidates_with_work` would generate the Post (`side`,
/// `price` in ticks, `lots`) at this cut, without visiting the surface:
/// the same per-price test as `visit_post_rows` and `PostRow::visit_lots` (post
/// only and a request left, the side's capacity, the passive and covered
/// price range, displayed depth coverage at the price, the venue minimum
/// and the side's largest order, the contract's price and quantity limits).
pub(crate) fn post_generated(
    inputs: &ControlInputs<'_>,
    model: &Model,
    side: i8,
    price: i64,
    lots: i64,
) -> Result<bool> {
    let Some((minimum, max_lots, generated)) = post_price_terms(inputs, side, price)? else {
        return Ok(false);
    };
    if !generated || lots < minimum || lots > max_lots.min(model.support.maximum_order_lots) {
        return Ok(false);
    }
    let atoms = lots
        .checked_mul(inputs.lot_atoms)
        .ok_or("quote quantity overflow")?;
    let price_atoms = price
        .checked_mul(inputs.tick_atoms)
        .ok_or("quote price overflow")?;
    Ok(inputs
        .contract
        .limits
        .check(price_atoms, atoms, false)
        .is_ok())
}

/// The size of the quote surface, counted without visiting it, for the
/// time plan of a reference solve (`SolvePlan`): (the Post geometries
/// `quote_candidates_with_work` can visit, the covered passive prices times
/// the quantities up to each side's largest order; the reference posts kept
/// of them, per price the smallest and largest size and the powers of two
/// between, at most ⌊log₂ max⌋ + 3).
pub(crate) fn quote_surface_size(inputs: &ControlInputs<'_>, model: &Model) -> (f64, f64) {
    [1i8, -1i8]
        .into_iter()
        .map(|side| {
            let Some(max_lots) = post_side_max_lots(inputs, side) else {
                return (0.0, 0.0);
            };
            let max_lots = max_lots.min(model.support.maximum_order_lots).max(0);
            let passive = passive_price_ticks(inputs, side);
            let prices = covered_price_ticks(inputs, side, &passive).map_or(0, |covered| {
                covered
                    .end()
                    .saturating_sub(*covered.start())
                    .saturating_add(1)
                    .max(0)
            }) as f64;
            let kept = if max_lots > 0 {
                f64::from(max_lots.ilog2()) + 3.0
            } else {
                0.0
            };
            (prices * max_lots as f64, prices * kept.min(max_lots as f64))
        })
        .fold(
            (0.0, 0.0),
            |(surface, posts), (side_surface, side_posts)| {
                (surface + side_surface, posts + side_posts)
            },
        )
}

/// Stream executable Post geometries into the caller’s work budget.
/// Coverage is indexed by side > 0 and is returned only after a complete scan.
fn visit_posts(
    inputs: &ControlInputs<'_>,
    model: &Model,
    occupied: [bool; 2],
    work: &mut dyn SolverWork,
    mut visit: impl FnMut(Candidate, &mut dyn SolverWork) -> Result<()>,
) -> Result<[bool; 2]> {
    // Index by side > 0, matching the working-order side table.
    let mut complete = [true; 2];
    for side in [1_i8, -1] {
        let index = usize::from(side > 0);
        if occupied[index] {
            continue;
        }
        complete[index] = visit_post_rows(
            inputs,
            side,
            false,
            false,
            None,
            work,
            &mut |row, work| {
                for lots in row.minimum..=row.max_lots.min(model.support.maximum_order_lots) {
                    row.visit_lots(inputs, lots, work, &mut visit)?;
                }
                Ok(true)
            },
        )?
        .complete;
    }
    Ok(complete)
}

/// Admit the quantity search before allocating its plans. The bound includes
/// vector growth while the existing allocation is still live, one command per
/// plan, and formatting storage for three signed 64-bit decimal integers.
fn admit_candidate_batch(
    work: &mut dyn SolverWork,
    retained: usize,
    additional: usize,
) -> Result<()> {
    work.charge(additional)?;
    let capacity = retained.saturating_add(additional);
    const LABEL_BYTES: usize = "amend-".len() + 3 * "-9223372036854775808".len() + 2;
    reserve_solver_buffers(
        work,
        &[
            (capacity, std::mem::size_of::<[Candidate; 2]>()),
            (additional, std::mem::size_of::<Command>()),
            (additional, std::mem::size_of::<[u8; 2 * LABEL_BYTES]>()),
        ],
    )
}

fn reserve_candidate_batch(
    work: &mut dyn SolverWork,
    candidates: &mut Vec<Candidate>,
    additional: usize,
) -> Result<()> {
    admit_candidate_batch(work, candidates.len(), additional)?;
    candidates
        .try_reserve(additional)
        .map_err(|_| "candidate vector allocation failed".into())
}

/// The others' displayed lots at a price: the covered level without the own
/// confirmed quantity resting there. None where the depth is not covered.
pub(crate) fn others_depth_lots(inputs: &ControlInputs<'_>, side: i8, price: i64) -> Option<i64> {
    let price_atoms = price.checked_mul(inputs.tick_atoms)?;
    let level =
        super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms)?;
    let own: i64 = inputs
        .orders
        .iter()
        .filter(|order| order.resting && order.side == side && order.price_ticks == price)
        .map(|order| order.remaining_lots)
        .sum();
    Some((level - own).max(0))
}

/// The public review of one reference publication cut (#407 K5): the first
/// arrival law at the cut with no own order, shared by every inventory's
/// Wait law and every quote's cycle.
pub(crate) fn reference_review(
    inputs: &ControlInputs<'_>,
    model: &Model,
    continuation: &LocalContinuation,
    review_end_ns: u64,
    public_kernel: &mut Option<kernel::PublicConditionKernel>,
    work: &mut dyn SolverWork,
) -> Result<kernel::InventoryReview> {
    let horizon_seconds = review_end_ns
        .checked_sub(inputs.now_ns)
        .filter(|&duration| duration > 0)
        .ok_or("reference review deadline precedes its source")? as f64
        / 1e9;
    // Project recurrent inventory and queue reviews onto the local affine
    // representative. Live's first marked review still starts at observed h.
    let response = continuation
        .price_response()
        .filter(|response| response.market_parameters_sha256 == model.market.parameters_sha256)
        .ok_or("Unknown: reference review lacks marked memory for this market law")?;
    let price_response_version_sha256 = continuation
        .price_response_version_sha256()
        .ok_or("Unknown: reference review lacks its price-response evidence version")?;
    let representative =
        response.representative_memory(&model.market.parameters, &inputs.features)?;
    let representative_potential_ticks =
        response.potential_ticks(&model.market.parameters, &representative)?;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        law: &model.market,
        execution: &model.execution,
        memory_h: &representative,
        features: &inputs.features,
        touch: inputs.touch.clone(),
        // The reference state has no working order and no pending command.
        horizon_seconds,
        money_per_lot_tick: inputs.money_per_lot_tick,
        mark_variation: continuation.mark_variation()?,
        price_response: continuation.price_response(),
        price_response_version_sha256: Some(price_response_version_sha256),
        representative_potential_ticks: Some(representative_potential_ticks),
    };
    kernel::InventoryReview::live(
        &probe, continuation.operating_end_ns, review_end_ns, Some(public_kernel), work,
    )
}

/// The reference quotes of `candidates` from `lots` of inventory (#407 K5):
/// each new Post with its regenerative cycle under the published
/// continuation policy (`kernel::ReferenceCycle`). A quote without a cycle
/// (a missing point law, a price behind its touch) is no reference action
/// and is left out.
pub(crate) fn reference_quotes(
    inputs: &ControlInputs<'_>,
    model: &Model,
    review: &mut kernel::InventoryReview,
    lots: i64,
    candidates: &[&Candidate],
    cache: &mut kernel::ReferenceCycleCache,
    work: &mut dyn SolverWork,
) -> Result<Vec<super::inventory::ReferenceQuote>> {
    reserve_solver_items::<super::inventory::ReferenceQuote>(work, candidates.len())?;
    let mut quotes = Vec::with_capacity(candidates.len());
    let fee = super::reward::MakerFee::new(inputs.contract, inputs.now_ns)
        .and_then(|fee| fee.with_fee_residual_law(&model.execution.fee_residual))
        .map_err(|reason| format!("Unknown: reference quotes lack a maker fee law: {reason}"))?;
    let mut first_refusal: Option<String> = None;
    for &candidate in candidates {
        let CandidateKind::Post {
            side,
            price_ticks,
            lots: quote_lots,
        } = candidate.kind
        else {
            return Err("a reference action is a new quote".into());
        };
        work.charge(1)?;
        // The reference has no own order: the lots ahead of a new Post are
        // the others' displayed lots at its price.
        // A refused quote stays in the batch without a cycle: the scan counts
        // it refused (the first reason is logged below).
        let refused = |quotes: &mut Vec<super::inventory::ReferenceQuote>| {
            quotes.push(super::inventory::ReferenceQuote {
                inventory_lots: lots,
                side,
                price_ticks,
                lots: quote_lots,
                advantage: 0.0,
                cycle: None,
            })
        };
        let Some(ahead) = others_depth_lots(inputs, side, price_ticks) else {
            first_refusal.get_or_insert_with(|| {
                "Unknown: the reference quote's price has no queue coverage".into()
            });
            refused(&mut quotes);
            continue;
        };
        match review.reference_cycle(
            &model.execution,
            inputs.contract,
            side,
            price_ticks,
            quote_lots,
            ahead,
            lots,
            &fee,
            cache,
            work,
        ) {
            Ok(cycle) => quotes.push(super::inventory::ReferenceQuote {
                inventory_lots: lots,
                side,
                price_ticks,
                lots: quote_lots,
                advantage: 0.0,
                cycle: Some(cycle),
            }),
            Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
            Err(reason) => {
                first_refusal.get_or_insert(reason);
                refused(&mut quotes);
            }
        }
    }
    // Quotes refused in a batch are reported (the first reason, once a
    // minute): a batch of several returns only the quotes with a cycle.
    let with_cycle = quotes.iter().filter(|quote| quote.cycle.is_some()).count();
    if let Some(reason) = first_refusal
        .as_ref()
        .filter(|_| with_cycle < candidates.len())
    {
        static LAST_LOG_SECONDS: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        if now.saturating_sub(LAST_LOG_SECONDS.load(std::sync::atomic::Ordering::Relaxed)) >= 60 {
            LAST_LOG_SECONDS.store(now, std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "inventory reference: {} of {} quotes refused at {lots} lots; first: {reason}",
                candidates.len() - with_cycle,
                candidates.len()
            );
        }
    }
    // A single quote without a cycle says why.
    match (candidates, first_refusal) {
        ([_], Some(reason)) if with_cycle == 0 => Err(reason),
        _ => Ok(quotes),
    }
}

pub(crate) fn post_candidate(
    side: i8,
    price: i64,
    lots: i64,
    order_id: u64,
    command_id: u64,
) -> Candidate {
    post_candidate_unlabelled(side, price, lots, order_id, command_id)
}

fn post_candidate_unlabelled(
    side: i8,
    price: i64,
    lots: i64,
    order_id: u64,
    command_id: u64,
) -> Candidate {
    Candidate {
        label_style: CandidateLabelStyle::Action,
        kind: CandidateKind::Post {
            side,
            price_ticks: price,
            lots,
        },
        plan: Plan {
            commands: vec![Command {
                id: command_id,
                after_ack: Vec::new(),
                action: Action::Post {
                    key: OrderKey {
                        id: order_id,
                        generation: 0,
                    },
                    side,
                    price,
                    lots,
                },
            }],
        },
        risk_increasing: true,
        requests: 1,
    }
}

fn post_pair_candidate(
    first: Leg,
    second: Leg,
    first_order_id: u64,
    first_command_id: u64,
) -> Option<Candidate> {
    if first.side == second.side
        || !matches!(first.side, -1 | 1)
        || !matches!(second.side, -1 | 1)
        || first.price <= 0
        || second.price <= 0
        || first.lots <= 0
        || second.lots <= 0
    {
        return None;
    }
    let second_order_id = first_order_id.checked_add(1)?;
    let second_command_id = first_command_id.checked_add(1)?;
    Some(Candidate {
        label_style: CandidateLabelStyle::Action,
        kind: CandidateKind::PostPair {
            first_side: first.side,
            first_price_ticks: first.price,
            first_lots: first.lots,
            second_side: second.side,
            second_price_ticks: second.price,
            second_lots: second.lots,
        },
        plan: Plan {
            commands: vec![
                Command {
                    id: first_command_id,
                    after_ack: Vec::new(),
                    action: Action::Post {
                        key: OrderKey {
                            id: first_order_id,
                            generation: 0,
                        },
                        side: first.side,
                        price: first.price,
                        lots: first.lots,
                    },
                },
                Command {
                    id: second_command_id,
                    after_ack: Vec::new(),
                    action: Action::Post {
                        key: OrderKey {
                            id: second_order_id,
                            generation: 0,
                        },
                        side: second.side,
                        price: second.price,
                        lots: second.lots,
                    },
                },
            ],
        },
        risk_increasing: true,
        requests: 2,
    })
}

fn candidate_label(kind: &CandidateKind) -> String {
    match *kind {
        CandidateKind::Keep => "keep".into(),
        CandidateKind::Cancel { order_id } => format!("cancel-{order_id}"),
        CandidateKind::Post {
            side,
            price_ticks,
            lots,
        } => format!("post-{side}-{price_ticks}-{lots}"),
        CandidateKind::PostPair {
            first_side,
            first_price_ticks,
            first_lots,
            second_side,
            second_price_ticks,
            second_lots,
        } => format!(
            "post-pair-{first_side}-{first_price_ticks}-{first_lots}-{second_side}-{second_price_ticks}-{second_lots}"
        ),
        CandidateKind::Amend {
            order_id,
            price_ticks,
            total_lots,
        } => format!("amend-{order_id}-{price_ticks}-{total_lots}"),
    }
}

thread_local! {
    /// Compute time a live decision may spend on the calling thread. The host
    /// sets it on its event thread; a decision worker thread leaves it unset
    /// and is bounded only by the review deadline.
    pub static EVENT_THREAD_COMPUTE_BUDGET_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// Optimize one executable command against Wait or Keep using one live review.
pub(crate) fn optimize_live_quotes(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    latest_review_ns: u64,
    started: std::time::Instant,
    check_solver_resources: fn(usize) -> Result<()>,
    quote_legal: impl Fn(&Plan, u64) -> Result<()>,
    revalue: Option<&Candidate>,
    history: Option<&std::sync::Mutex<SurfaceHistory>>,
) -> Result<Decision> {
    let room_ns = latest_review_ns
        .checked_sub(inputs.now_ns)
        .filter(|elapsed| *elapsed > 0)
        .ok_or("published reference review deadline has elapsed")?;
    // The decision runs on the event thread, which must also renew its writer
    // lease; its compute time is bounded by that host budget as well.
    let budget_ns = EVENT_THREAD_COMPUTE_BUDGET_NS.with(std::cell::Cell::get);
    let mut work = super::inventory::ResourceLimitedWork::new(
        control
            .active_continuation()
            .inventory_boundary
            .maximum_solver_work,
        check_solver_resources,
        started,
        std::time::Duration::from_nanos(room_ns.min(budget_ns)),
    )?;
    let only_wait = inputs.only_wait_is_admissible()?;
    let duration_ns = room_ns;
    let review_ns = inputs.now_ns + duration_ns;
    work.limit_duration(started, std::time::Duration::from_nanos(duration_ns))?;
    let horizon = duration_ns as f64 / 1e9;
    let working = DesiredState::at_cut(inputs);
    let elapsed_seconds = Interval::new(0.0, horizon)?;
    let mut evaluated = Vec::with_capacity(2);
    evaluated.push(Evaluated {
        candidate: Candidate {
            label_style: CandidateLabelStyle::Keep,
            kind: CandidateKind::Keep,
            plan: Plan::default(),
            risk_increasing: false,
            requests: 0,
        },
        score: Interval::point(0.0),
        elapsed_seconds,
        rows: 0,
        command_fill_forecast: None,
        forecast_label: None,
    });
    let mut decision = Decision {
        now_ns: inputs.now_ns,
        model_sha256: model.sha256()?,
        basis_sha256: control.sha256()?,
        evaluated_count: None,
        omission_count: None,
        evaluated,
        baseline: 0,
        choice: Choice::Baseline,
        desired_state: Some(working.clone()),
        review_ns,
        omissions: Vec::with_capacity(4),
        horizon_seconds: horizon,
        economic_qualification: EconomicQualification::NotApplicable,
        continuation_affects_choice: false,
        live_scan: None,
        live_surface: None,
        outcome_support: None,
        advantage: None,
        live_status: None,
        revaluation: None,
    };
    let execute = (|| -> Result<()> {
        // Quantity the ledger has not booked yet and protective
        // reduce-only fills leave the inventory of the cut within a known
        // support: the live scan values every inventory in it. Only an
        // execution with no side or booked part known is Unknown.
        if let Err(reason) = &inputs.unallocated {
            return Err(reason.clone());
        }
        if review_ns >= inputs.funding_review_limit_ns {
            return Err("reference review reaches the Funding or clock validity limit".into());
        }
        let values = &control.inventory_values;
        let check_reachable = |state: &DesiredState| -> Result<()> {
            if state
                .reachable_inventory_lots
                .iter()
                .any(|lots| values.lots().binary_search(lots).is_err())
            {
                return Err(
                    "reachable inventory is outside the published reference lattice".into(),
                );
            }
            Ok(())
        };
        check_reachable(&working)?;
        if only_wait {
            return Ok(());
        }
        // Live scoring at the current cut (#407 K7, #485): one point row
        // law of this cut, a price × quantity scan, the published values V
        // and the published queue service law for remainders.
        if let super::snapshot::ContinuationApproximation::LocalReview {
            queue_law,
            quota_values,
            ..
        } = &control.continuation.approximation
        {
            return score_live_candidates(
                inputs,
                model,
                control,
                queue_law.as_deref(),
                quota_values,
                review_ns,
                horizon,
                &working,
                &mut decision,
                &mut work,
                &check_reachable,
                &quote_legal,
                revalue,
                history,
            );
        }
        // Only a published SMDP policy values actions (#485). An exact settled
        // flat continuation has none at this cut: wait, and
        // leave a resting order to the independent risk check and protective
        // cancels rather than value it here.
        if inputs.orders.iter().any(|order| order.remaining_lots > 0) {
            return Err("Unknown: no published SMDP policy for a resting order at this cut".into());
        }
        Ok(())
    })();
    if let Err(reason) = execute {
        decision.choice = Choice::Unknown(reason);
        decision.desired_state = None;
    }
    Ok(decision)
}

fn reserve_live_candidate_storage(work: &mut dyn SolverWork, count: usize) -> Result<()> {
    const LABEL_BYTES: usize = 6 + 3 * 20 + 2;
    reserve_solver_buffers(
        work,
        &[
            (count, std::mem::size_of::<Candidate>()),
            (count, std::mem::size_of::<Command>()),
            (count, LABEL_BYTES),
        ],
    )
}

/// An own order in the live step: side, price, the queue ahead of it at the
/// cut (final design §6), and the seconds since the cut of the decision that
/// sent its command (zero for a resting order and for a command of this
/// cut).
#[derive(Debug, Clone, Copy)]
struct ScanOrder {
    side: i8,
    price: i64,
    queue: QueueRef,
    age: f64,
}

/// The queue ahead of an order at the cut: a new generation at the back of
/// a level of this many others' lots, or the Core's belief of a resting
/// order (`LiveScan::beliefs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum QueueRef {
    Entry(kernel::EntryPosition),
    Back(i64),
    Held(usize),
}

/// One order generation of a side through the live step. `slot` keys its
/// cached queue laws and values: a generation in one life has one slot for
/// the whole decision.
#[derive(Debug, Clone, Copy)]
struct Generation {
    slot: u32,
    order: ScanOrder,
    lots: i64,
    life: Life,
}

/// One side of the book through the live step: nothing, one generation in
/// its life, or the two generations of an amendment (the new one lives where
/// the venue has applied it, the old one while it is in flight).
#[derive(Debug, Clone, Copy)]
enum SideLaw {
    Empty,
    One(Generation),
    Amend {
        new: Generation,
        old: Generation,
    },
}

impl SideLaw {
    fn generations(&self) -> impl Iterator<Item = Generation> {
        let (first, second) = match *self {
            Self::Empty => (None, None),
            Self::One(generation) => (Some(generation), None),
            Self::Amend { new, old } => (Some(new), Some(old)),
        };
        first.into_iter().chain(second)
    }

    /// The generation whose quantity a price row scans.
    fn variable(&self) -> Option<Generation> {
        match *self {
            Self::Empty => None,
            Self::One(generation) => Some(generation),
            Self::Amend { new, .. } => Some(new),
        }
    }

    /// Whether the side's states at a row read a command law.
    fn commanded(&self) -> bool {
        match *self {
            Self::Empty => false,
            Self::One(generation) => generation.life != Life::Resting,
            Self::Amend { .. } => true,
        }
    }
}

/// The mutually exclusive states of one side at a live row: probability,
/// and the generation present with whether it was in the book when the
/// row's event arrived.
type SideStates = [(f64, Option<(Generation, bool)>); 3];

/// One side's marginal at a row, or the evaluated points of its support
/// (`LiveScan::side_states`), without a heap allocation.
#[derive(Clone, Copy)]
struct Marginals {
    states: [SideStates; 4],
    count: usize,
}

impl Marginals {
    fn one(states: SideStates) -> Self {
        Self {
            states: [states; 4],
            count: 1,
        }
    }

    fn as_slice(&self) -> &[SideStates] {
        &self.states[..self.count]
    }

    fn post(generation: Generation, acceptance: Interval, confirmed: f64) -> Self {
        let at = |accepted: f64, live: f64| {
            [
                (live, Some((generation, true))),
                (accepted - live, Some((generation, false))),
                (1.0 - accepted, None),
            ]
        };
        let low = acceptance.lower;
        let high = acceptance.upper;
        let mut states = [at(low, 0.0); 4];
        let mut count = 0;
        for accepted in [low, high] {
            for live in [confirmed, accepted] {
                let candidate = at(accepted, live);
                if !states[..count]
                    .iter()
                    .any(|state| state[0].0 == live && state[1].0 == accepted - live)
                {
                    states[count] = candidate;
                    count += 1;
                }
            }
        }
        Self { states, count }
    }
}

/// One order present in a branch of a live row: `lots` remaining of a
/// generation whose cached queue values cover `width` lots (the largest
/// quantity the scan gives the slot), how it lives after the step, and
/// whether it was in the book when the row's event arrived (an accepted
/// Post not yet applied is not: the row's trade cannot reach it).
#[derive(Debug, Clone, Copy)]
struct Present {
    order: ScanOrder,
    lots: i64,
    life: Life,
    in_row: bool,
}

/// One live action as the scan values it: the side whose quantity ranges
/// over the scan (`lots` of its variable generation).
struct ScanAction {
    target: SideLaw,
    lots: std::ops::RangeInclusive<i64>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, Default)]
struct RemainderLot {
    fill: f64,
}

/// A hasher for the decision's own float-bit keys (FxHash's multiply-rotate
/// mix): no key comes from outside the process, so no flooding defence is
/// needed, and SipHash's cost is not.
#[derive(Default)]
struct MixHasher(u64);

impl std::hash::Hasher for MixHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

type MixMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<MixHasher>>;

/// The two-sided terms of one other order's later fills against every
/// target lot, as prefix sums a target law reads in O(log ℓ_o) per lot
/// (`LiveScan::two_sided_row`, #407 C, #409): the other order's lots with a
/// positive later fill b_j = P(K_o ≥ j) in decreasing order of b, and per
/// target lot i the sums over the first m of them of
///   [κ⁺, κ⁻, b κ⁺, b κ⁻, w, b w],
/// κ = κ(q + s_t i + s_o j) split by sign and w the error bound of that κ
/// read (its two adjacent value differences, `LiveScan::pair_error`).
///
/// For a target lot with a = P(K_t ≥ i) the joint tail P(K_t ≥ i, K_o ≥ j)
/// of any joint law lies in its Fréchet interval [L_j, U_j] =
/// [max(0, a + b_j − 1), min(a, b_j)]: U_j = a on the m_U lots with b_j > a
/// and b_j on the rest, L_j = a + b_j − 1 on the m_L lots with b_j > 1 − a
/// and 0 on the rest, so every sum over j is two prefix reads:
///   Σ_j U_j x_j = a X(m_U) + [bX(ℓ_o) − bX(m_U)],
///   Σ_j L_j x_j = (a − 1) X(m_L) + bX(m_L).
/// least = Σ_j (L_j κ⁺_j + U_j κ⁻_j) and greatest = Σ_j (U_j κ⁺_j + L_j κ⁻_j):
/// the same terms as taking each lot's own end, in another order of sum.
///
/// The comonotone coupling of K_t and K_o attains every U at once and the
/// antitone coupling every L at once when the b_j and the a_i are tails of
/// the two counts (nonincreasing in the lot); κ_ij is the mixed second
/// difference of the joint cost h(x, y) = Σ_{i≤x, j≤y} κ_ij, so when κ
/// keeps one sign over the orders' rectangle h is Monge and the sums, added
/// over i, are the exact extremes over the couplings. When κ changes sign,
/// or a law's lots are not nested (a row's aggregate fills the first lots
/// now and leaves the later ones), they are a rectangular relaxation: each
/// term takes its own end, and the range encloses every joint law.
#[cfg(test)]
struct JointTable {
    /// The other order's law, held so its address (the cache key) is not
    /// reused while the table stands.
    _law: std::rc::Rc<Vec<RemainderLot>>,
    /// b of the lots with b > 0, decreasing.
    fills: Vec<f64>,
    /// Per target lot i − 1, `fills.len() + 1` prefix rows.
    sums: Vec<[f64; 6]>,
    lots: usize,
}

#[cfg(test)]
impl JointTable {
    /// `kappa(i, j)` = (κ, w) after target lot i and the other's lot j, both
    /// from 1.
    fn build(
        law: &std::rc::Rc<Vec<RemainderLot>>,
        other_lots: usize,
        lots: usize,
        mut kappa: impl FnMut(usize, usize) -> Outcome<(f64, f64)>,
        work: &mut dyn SolverWork,
    ) -> Outcome<Self> {
        let tails = law
            .get(..other_lots)
            .ok_or("two-sided row outside its queue laws")
            .numerical()?;
        if tails.iter().any(|lot| !(0.0..=1.0).contains(&lot.fill)) {
            return Err(Unvalued::numerical(
                "Unknown: later fill probability outside [0, 1]",
            ));
        }
        let mut order: Vec<(f64, usize)> = tails
            .iter()
            .enumerate()
            .filter(|(_, lot)| lot.fill > 0.0)
            .map(|(j, lot)| (lot.fill, j + 1))
            .collect();
        order.sort_unstable_by(|left, right| right.0.total_cmp(&left.0).then(left.1.cmp(&right.1)));
        let width = order.len() + 1;
        work.charge(lots.saturating_mul(width).saturating_add(width))
            .spent()?;
        reserve_solver_items::<[f64; 6]>(work, lots.saturating_mul(width)).spent()?;
        reserve_solver_items::<(f64, usize)>(work, 2 * width).spent()?;
        let mut sums = Vec::with_capacity(lots * width);
        for i in 1..=lots {
            let mut prefix = [0.0; 6];
            sums.push(prefix);
            for &(b, j) in &order {
                let (kappa, error) = kappa(i, j)?;
                let (plus, minus) = (kappa.max(0.0), kappa.min(0.0));
                for (sum, term) in
                    prefix
                        .iter_mut()
                        .zip([plus, minus, b * plus, b * minus, error, b * error])
                {
                    *sum += term;
                }
                sums.push(prefix);
            }
        }
        Ok(Self {
            _law: std::rc::Rc::clone(law),
            fills: order.into_iter().map(|(b, _)| b).collect(),
            sums,
            lots,
        })
    }

    /// [least, greatest, error] of target lot `i`'s two-sided row with
    /// a = P(K_t ≥ i): the range over every joint law of the two marginals,
    /// and the error bound of its reads of V at the largest joint mass.
    fn bounds(&self, i: usize, a: f64) -> Outcome<[f64; 3]> {
        if !(0.0..=1.0).contains(&a) {
            return Err(Unvalued::numerical(
                "Unknown: later fill probability outside [0, 1]",
            ));
        }
        if i < 1 || i > self.lots {
            return Err(Unvalued::numerical("two-sided row outside its table"));
        }
        let count = self.fills.len();
        if a == 0.0 || count == 0 {
            return Ok([0.0; 3]);
        }
        let row = &self.sums[(i - 1) * (count + 1)..i * (count + 1)];
        let upper = self.fills.partition_point(|&b| b > a);
        let lower = self.fills.partition_point(|&b| b > 1.0 - a);
        let (all, high, low) = (&row[count], &row[upper], &row[lower]);
        let most = |sum: usize, weighted: usize| a * high[sum] + (all[weighted] - high[weighted]);
        let error = if all[4].is_finite() {
            most(4, 5)
        } else {
            f64::INFINITY
        };
        let fewest = |kind: usize| (a - 1.0) * low[kind] + low[kind + 2];
        Ok([fewest(0) + most(1, 3), most(0, 2) + fewest(1), error])
    }
}

/// The published values folded over one order's fills at a live row (#409,
/// `LiveScan::folded_remainder`): the row's aggregate fills k lots of that
/// order with mass m_k and the other side's later fills then start from
/// q + s k, so every read of theirs is Σ_k m_k V(n + s k, t). V is read on
/// one segment of the value strip for every inventory at a time t
/// (`PointValueStrip::segment`), so that mixture is the same read of the
/// folded node rows X̃(n) = Σ_k m_k X(n + s k), which do not depend on the
/// price row being scanned: each is folded once per live row and order and
/// read by every price row of the other side. The error bounds D of the
/// reads and the margin of the gross position fold the same way.
#[cfg(test)]
struct Fold {
    /// (s k, m_k) of the fills with positive mass, and Σ m_k.
    masses: Vec<(i64, f64)>,
    total: f64,
    /// X̃ by (node, left limit) and inventory offset from the value window
    /// (NaN: not folded yet).
    rows: std::cell::RefCell<MixMap<(usize, bool), Vec<f64>>>,
    /// D̃ by pair offset (NaN: not folded yet).
    errors: std::cell::RefCell<Vec<f64>>,
    /// Σ_k m_k |X(n + 1 + s k) − X(n + s k)| by (node, left limit) and pair
    /// offset (NaN: not folded yet).
    steps: std::cell::RefCell<MixMap<(usize, bool), Vec<f64>>>,
}

#[cfg(test)]
impl Fold {
    /// The fold of F = min(`lots`, K) fills of an order on side `side`,
    /// `tails`[k] = P(K ≥ k) from k = 0: P(F = k) = T_k − T_{k+1} below
    /// `lots` and T_lots at it, each fill moving the inventory by `side`.
    fn of(
        tails: impl Fn(usize) -> f64,
        side: i64,
        lots: i64,
        work: &mut dyn SolverWork,
    ) -> Outcome<Self> {
        let count = usize::try_from(lots)
            .map_err(|_| "negative fold quantity")
            .numerical()?;
        reserve_solver_items::<(i64, f64)>(work, count + 1).spent()?;
        let mut masses = Vec::with_capacity(count + 1);
        for k in 0..=count {
            let mass = if k < count {
                tails(k) - tails(k + 1)
            } else {
                tails(k)
            }
            .max(0.0);
            if mass > 0.0 {
                masses.push((side * k as i64, mass));
            }
        }
        Ok(Self {
            total: masses.iter().map(|&(_, mass)| mass).sum(),
            masses,
            rows: Default::default(),
            errors: Default::default(),
            steps: Default::default(),
        })
    }

    /// Σ_k m_k `read`(`lots` + s k).
    fn mix<E>(
        &self,
        lots: i64,
        mut read: impl FnMut(i64) -> std::result::Result<f64, E>,
    ) -> std::result::Result<f64, E> {
        let mut value = 0.0;
        for &(shift, mass) in &self.masses {
            value += mass * read(lots + shift)?;
        }
        Ok(value)
    }
}

/// The error bound of an order's later reads of V while the other side's
/// immediate fills F move the inventory they start from (#407 B,
/// `LiveScan::branch`): `reads` = Σ_k P(F = k) e(q + s k), accumulated by
/// the same telescoping as the value, T_k [e(q + s k) − e(q + s (k − 1))]
/// per fill k; and `moved`, what is left of it against the same order's
/// reads without those fills, e(q) with weight one: the mass P(F = 0)
/// reads the same differences from the same inventory with the same weight
/// in both and cancels, every other mass reads different inventories and
/// counts both,
///   Σ_{k≥1} P(F = k) [e(q + s k) + e(q)] = reads − e(q) (1 − 2 T_1).
#[cfg(test)]
#[derive(Clone, Copy)]
struct Shifted {
    at_cut: f64,
    last: f64,
    first_tail: f64,
    tail: f64,
    completed: f64,
}

#[cfg(test)]
impl Shifted {
    fn new(at_cut: f64, first_tail: f64) -> Self {
        Self {
            at_cut,
            last: at_cut,
            first_tail,
            tail: first_tail,
            completed: 0.0,
        }
    }

    /// Close the previous positive-fill outcome and retain the new tail.
    fn fill(&mut self, tail: f64, error: f64) {
        if self.tail > tail {
            self.completed += (self.tail - tail) * self.last;
        }
        self.tail = tail;
        self.last = error;
    }

    fn positive_fills(&self) -> f64 {
        self.completed
            + if self.tail > 0.0 {
                self.tail * self.last
            } else {
                0.0
            }
    }

    fn reads(&self) -> f64 {
        self.positive_fills()
            + if self.first_tail < 1.0 {
                (1.0 - self.first_tail) * self.at_cut
            } else {
                0.0
            }
    }

    fn moved(&self) -> f64 {
        self.positive_fills()
            + if self.first_tail > 0.0 {
                self.first_tail * self.at_cut
            } else {
                0.0
            }
    }
}

/// Why a candidate has no value at a cut (R3 §11). Each cause has its own
/// state label: a candidate left out for one is never reported under
/// another, and none of them is a candidate without an advantage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// A law the candidate reads has no point or support at this cut
    /// (`LiveStatus::model_unidentified`).
    Model,
    /// A published table ends before a read of the candidate: the value
    /// window, the held queue continuation, the in-flight windows, the
    /// covered book (`LiveStatus::search_incomplete`).
    Coverage,
    /// The arithmetic of the valuation left its domain: a value that is
    /// not finite, an index or a quantity out of range
    /// (`LiveStatus::numerical_unresolved`).
    Numerical,
    /// The decision's time or memory ended (`LiveScanCoverage::budget_ended`).
    Budget,
}

impl From<Cause> for OmissionCode {
    fn from(cause: Cause) -> Self {
        match cause {
            Cause::Model => Self::UnvaluedModel,
            Cause::Coverage => Self::UnvaluedCoverage,
            Cause::Numerical => Self::UnvaluedNumerical,
            Cause::Budget => Self::UnvaluedBudget,
        }
    }
}

/// A candidate left without a value: the cause and its words.
#[derive(Debug, Clone)]
struct Unvalued {
    cause: Cause,
    reason: Cow<'static, str>,
}

impl Unvalued {
    fn model(reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            cause: Cause::Model,
            reason: reason.into(),
        }
    }

    fn coverage(reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            cause: Cause::Coverage,
            reason: reason.into(),
        }
    }

    fn numerical(reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            cause: Cause::Numerical,
            reason: reason.into(),
        }
    }
}

impl From<Unvalued> for String {
    fn from(unvalued: Unvalued) -> Self {
        unvalued.reason.into_owned()
    }
}

/// A step of a live valuation. No conversion from a bare reason exists:
/// every failure states its cause where it arises (`Caused`).
type Outcome<T> = std::result::Result<T, Unvalued>;

/// The cause of a failure, stated at the call that can fail.
trait Caused<T> {
    fn model(self) -> Outcome<T>;
    fn coverage(self) -> Outcome<T>;
    fn numerical(self) -> Outcome<T>;
    /// A charge or reservation against the decision's budget: the budget
    /// ended (`solver_resource_exhausted`), otherwise its arithmetic.
    fn spent(self) -> Outcome<T>;
    /// A law computed on the decision's budget: the budget ended,
    /// otherwise the law has no value at this cut.
    fn lawful(self) -> Outcome<T>;
}

impl<T, E: Into<Cow<'static, str>>> Caused<T> for std::result::Result<T, E> {
    fn model(self) -> Outcome<T> {
        self.map_err(Unvalued::model)
    }

    fn coverage(self) -> Outcome<T> {
        self.map_err(Unvalued::coverage)
    }

    fn numerical(self) -> Outcome<T> {
        self.map_err(Unvalued::numerical)
    }

    fn spent(self) -> Outcome<T> {
        self.map_err(|reason| {
            let reason = reason.into();
            let cause = if solver_resource_exhausted(&reason) {
                Cause::Budget
            } else {
                Cause::Numerical
            };
            Unvalued { cause, reason }
        })
    }

    fn lawful(self) -> Outcome<T> {
        self.map_err(|reason| {
            let reason = reason.into();
            let cause = if solver_resource_exhausted(&reason) {
                Cause::Budget
            } else {
                Cause::Model
            };
            Unvalued { cause, reason }
        })
    }
}

struct LiveScan<'a> {
    /// Keep's branch origins at the same starting inventory and public row, by physical side.
    origins: std::cell::RefCell<MixMap<i64, KeepOrigin>>,
    /// Contiguous valuation buffers reused across price rows and inventory corners.
    value_scratch: std::cell::RefCell<ValueScratch>,
    review: &'a kernel::InventoryReview,
    rows: Vec<kernel::LivePointRow>,
    /// The published queue continuation: the continuation policy of every
    /// order remainder to the no-order state.
    continuation: std::sync::Arc<kernel::QueueContinuationLaw>,
    values: super::inventory::PointValueStrip<'a>,
    /// The point command laws, and the node of every command sent at this
    /// cut at every row (`kernel::InventoryReview::command_nodes`). New
    /// Posts construct their support without a point command node.
    clock: super::fill::CommandClock<'a>,
    nodes: kernel::CommandNodes,
    /// The nodes of each command in flight at the cut, by its age's bits
    /// (`kernel::InventoryReview::command_nodes_at_age`).
    aged: Vec<(u64, kernel::CommandNodes)>,
    /// The rejection share of a Post sent at this cut at each end of its
    /// support (`fill::post_rejection_support`): equal ends for a point.
    rejection_ends: [f64; 2],
    /// The bound on the expected time a refused new Post's receipt comes
    /// after the review (`kernel::InventoryReview::post_refusal_tail_seconds`),
    /// once per decision.
    refusal_tail: std::cell::OnceCell<Outcome<f64>>,
    contract: &'a crate::contracts::Contract,
    touch: Touch,
    /// The inventory at the cut under valuation: one point of the support
    /// of the unbooked and protective fills (`ControlInputs::unallocated`).
    inventory: std::cell::Cell<i64>,
    money_per_lot_tick: f64,
    fee: super::reward::MakerFee,
    constraints: &'a super::reward::OperatingConstraints,
    capital_weight: f64,
    remaining: f64,
    /// Σ_r π_r τ_r: the step's expected duration, the same for every action.
    expected_seconds: f64,
    /// Strict enclosure radius of that duration from the conditional kernel.
    expected_seconds_error: f64,
    /// The released law of the queue ahead leaving without a trade.
    removal: Option<&'a super::model::QueueRemovalLaw>,
    /// The Core's queue beliefs of the resting orders (`QueueRef::Held`),
    /// with the others' displayed lots of each one's level at the cut (None
    /// where neither the book nor its track covers it).
    beliefs: Vec<(super::execution::QueueBelief, Option<i64>)>,
    /// Complete, exact-context accepted-entry bridge laws, materialized only
    /// for candidate rows that consume them during this cut.
    entry_beliefs: std::cell::RefCell<MixMap<kernel::EntryPosition, (std::rc::Rc<super::execution::QueueBelief>, i64)>>,
    /// The exact queue law of an order at a time after the cut, by (queue,
    /// side, seconds, under the base law: `queue_under`).
    queues: std::cell::RefCell<MixMap<(QueueRef, i8, u64, bool), std::rc::Rc<kernel::QueueLaw>>>,
    /// [T_k, I_k] by (channel, queue, side, seconds, under the base law).
    tails: std::cell::RefCell<MixMap<(usize, QueueRef, i8, u64, bool), std::rc::Rc<[[f64; 2]]>>>,
    /// Fixed blocks of unconditional service and marked tails. A point
    /// queue reads the same block at a position shifted by its depth.
    service_tails: std::cell::RefCell<MixMap<(usize, i64), [[f64; 2]; SERVICE_TAIL_BLOCK]>>,
    /// Prefixes of signed inventory steps and their errors, keyed by review
    /// row, starting inventory and direction. A price is irrelevant after
    /// the only working order has fully settled.
    stopped_prefixes: std::cell::RefCell<MixMap<(usize, i64, i8), Vec<[f64; 3]>>>,
    /// The released private residual of the fill-conditional price change.
    fill_residual: &'a super::model::FillPriceResidualLaw,
    /// M̃ at the cut (`InventoryReview::point_reference_ticks`).
    reference_ticks: f64,
    /// The first inventory of the value window: values by inventory are
    /// indexed from it.
    value_base: i64,
    stopped_segments: Vec<Option<(usize, f64)>>,
}
const SERVICE_TAIL_BLOCK: usize = 32;

impl LiveScan<'_> {
    /// The queue ahead of `order` `seconds` after the cut, exact on whole
    /// lots: with a ahead among the L others of its level, every lot ahead
    /// at the cut has left without a trade by then with probability
    /// 1 − e^{−r(a)t}, r the released rate of a lot ahead
    /// (`QueueRemovalLaw::ahead_rate`), each atom a becoming
    /// Binomial(a, e^{−r(a)t}) (final design §6: removals first, then the
    /// service of the event). A new order joins the back: its level is
    /// what is ahead of it.
    fn queue_at(
        &self,
        order: &ScanOrder,
        seconds: f64,
        work: &mut dyn SolverWork,
    ) -> Outcome<std::rc::Rc<kernel::QueueLaw>> {
        self.queue_under(order, seconds, false, work)
    }

    /// `queue_at` under the released law, or under its base law (`base`):
    /// the public removal rate at the uniform allocation, odds 1.
    fn queue_under(
        &self,
        order: &ScanOrder,
        seconds: f64,
        base: bool,
        work: &mut dyn SolverWork,
    ) -> Outcome<std::rc::Rc<kernel::QueueLaw>> {
        let key = (order.queue, order.side, seconds.to_bits(), base);
        if let Some(law) = self.queues.borrow().get(&key) {
            return Ok(std::rc::Rc::clone(law));
        }
        let removal = self
            .removal
            .ok_or("Unknown: no released law of the queue ahead leaving without a trade")
            .model()?;
        if !(seconds.is_finite() && seconds >= 0.0) {
            return Err(Unvalued::numerical(
                "Unknown: queue removal over the row is not finite",
            ));
        }
        let (belief, level) = match order.queue {
            QueueRef::Back(lots) => (std::rc::Rc::new(super::execution::QueueBelief::point(lots)), lots),
            QueueRef::Entry(entry) => {
                let mut beliefs = self.entry_beliefs.borrow_mut();
                if let Some((belief, level)) = beliefs.get(&entry) {
                    (std::rc::Rc::clone(belief), *level)
                } else if let Some((belief, level)) = self.review.entry_queue_belief(entry) {
                    let belief = std::rc::Rc::new(belief);
                    beliefs.insert(entry, (std::rc::Rc::clone(&belief), level));
                    (belief, level)
                } else {
                    return Err(Unvalued::model(self.review.entry_support_reason(
                        entry,
                        order.side,
                        order.price,
                    )));
                }
            }
            QueueRef::Held(index) => {
                let (belief, level) = self
                    .beliefs
                    .get(index)
                    .ok_or("queue belief outside the scan")
                    .numerical()?;
                (
                    std::rc::Rc::new(belief.clone()),
                    level
                        .ok_or("Unknown: the level of a resting order is not covered")
                        .coverage()?,
                )
            }
        };
        let rate = |ahead: i64| {
            if base {
                removal.per_lot_second[usize::from(order.side < 0)]
            } else {
                removal.ahead_rate(order.side, ahead, level)
            }
        };
        let thinned = belief.thinned(|ahead| (-rate(ahead) * seconds).exp());
        work.charge(
            thinned
                .atoms()
                .len()
                .saturating_mul(2)
                .saturating_add(belief.atoms().len()),
        )
        .spent()?;
        reserve_solver_items::<f64>(work, thinned.atoms().len().saturating_mul(4)).spent()?;
        let law = std::rc::Rc::new(kernel::QueueLaw::new(&thinned));
        self.queues
            .borrow_mut()
            .insert(key, std::rc::Rc::clone(&law));
        Ok(law)
    }

    /// [T_k, I_k] for k = 0..=lots (at least) on the live measure `measure`,
    /// with A_t the order's exact queue ahead `seconds` after the cut:
    /// T_k = P(S ≥ A_t + k) (T_0 = 1) and I_k = E[d(S) + ḡ(S)e; S ≥ A_t + k]
    /// (I_0 over every S), both from the one joint law of the trade's
    /// service quantity, its marks and its touch outcome, over the same
    /// atoms of A_t (`kernel::ServicePmf::expected_tails`, #407 K1/K2).
    /// Shared by every action and quantity of the decision.
    fn tails(
        &self,
        measure: usize,
        order: &ScanOrder,
        seconds: f64,
        lots: i64,
        work: &mut dyn SolverWork,
    ) -> Outcome<std::rc::Rc<[[f64; 2]]>> {
        self.tails_under(measure, order, seconds, lots, false, work)
    }

    /// `tails` under the released law, or under its base law (`base`).
    fn tails_under(
        &self,
        measure: usize,
        order: &ScanOrder,
        seconds: f64,
        lots: i64,
        base: bool,
        work: &mut dyn SolverWork,
    ) -> Outcome<std::rc::Rc<[[f64; 2]]>> {
        let lots = usize::try_from(lots)
            .map_err(|_| "negative point service quantity")
            .numerical()?;
        let key = (measure, order.queue, order.side, seconds.to_bits(), base);
        if let Some(tails) = self
            .tails
            .borrow()
            .get(&key)
            .filter(|tails| tails.len() > lots)
        {
            return Ok(std::rc::Rc::clone(tails));
        }
        let queue = self.queue_under(order, seconds, base, work)?;
        let (service, marks) = (
            self.review.service_pmf(measure).model()?,
            self.review.impact_pmf(measure).model()?,
        );
        reserve_solver_items::<[f64; 2]>(work, lots.saturating_add(1)).spent()?;
        let mut tails = Vec::with_capacity(lots + 1);
        tails.push([1.0, marks.tail(0)]);
        if let Some(ahead) = queue.point_ahead() {
            let width = SERVICE_TAIL_BLOCK as i64;
            let last = ahead
                .checked_add(lots as i64)
                .ok_or("service tail position overflow")
                .numerical()?;
            if lots > 0 {
                let first = ahead + 1;
                let mut blocks = self.service_tails.borrow_mut();
                work.charge(lots).spent()?;
                for block in first.div_euclid(width)..=last.div_euclid(width) {
                    let begin = block * width;
                    let key = (measure, block);
                    if !blocks.contains_key(&key) {
                        work.charge(
                            SERVICE_TAIL_BLOCK
                                .saturating_mul(service.work().saturating_add(marks.work())),
                        )
                        .spent()?;
                        reserve_solver_items::<((usize, i64), [[f64; 2]; SERVICE_TAIL_BLOCK])>(
                            work, 1,
                        )
                        .spent()?;
                        let values = std::array::from_fn(|i| {
                            let position = begin + i as i64;
                            [service.tail(position).clamp(0.0, 1.0), marks.tail(position)]
                        });
                        blocks.insert(key, values);
                    }
                    let from = (first - begin).max(0) as usize;
                    let to = (last - begin).min(width - 1) as usize;
                    tails.extend_from_slice(&blocks[&key][from..=to]);
                }
            }
        } else {
            work.charge(
                lots.saturating_add(1)
                    .saturating_mul(service.work().saturating_add(marks.work()))
                    .saturating_add(queue.len().saturating_mul(2)),
            )
            .spent()?;
            let (reached, changes) = (
                service.expected_tails(&queue, lots),
                marks.expected_tails(&queue, lots),
            );
            for k in 1..=lots {
                tails.push([reached[k].clamp(0.0, 1.0), changes[k]]);
            }
        }
        let tails: std::rc::Rc<[[f64; 2]]> = tails.into();
        self.tails
            .borrow_mut()
            .insert(key, std::rc::Rc::clone(&tails));
        Ok(tails)
    }

    /// C_k = E[ΔM̃ · 1{S ≥ A_t + k}] of a trade row (#407 K4): I_k + k_row·T_k,
    /// ticks, from the row's `carried_ticks` and the channel's [T_k, I_k].
    fn reached_change(carried_ticks: f64, tail: [f64; 2]) -> f64 {
        tail[1] + carried_ticks * tail[0]
    }

    /// Opening margin at this generation's limit price while it is working.
    fn working_margin(&self, generation: Generation, lots: i64) -> Outcome<i128> {
        if self.capital_weight == 0.0 {
            return Ok(0);
        }
        let units = self.contract.units();
        let position = self
            .inventory
            .get()
            .checked_mul(units.lot)
            .ok_or("economic position overflow")
            .numerical()?;
        let quantity = lots
            .checked_mul(units.lot)
            .ok_or("economic order quantity overflow")
            .numerical()?;
        let price = generation
            .order
            .price
            .checked_mul(units.tick)
            .ok_or("economic order price overflow")
            .numerical()?;
        self.contract
            .opening_order_margin(position, generation.order.side, quantity, price)
            .numerical()
    }

    fn margin_money(&self, atoms: i128) -> f64 {
        atoms as f64 / 10_f64.powi(i32::from(self.contract.money_decimals))
    }

    /// e = s u (M̃ + ε_s − p) − fee(p): the value of one lot filled at the
    /// order's price against the cut's prediction price with the private
    /// residual ε_s of the price change given a fill on its side
    /// (`model::FillPriceResidualLaw`, zero without matured labels), less the
    /// signed per-lot Maker fee (`reward::MakerFee`, the reference rows' own
    /// fee).
    fn edge(&self, order: &ScanOrder) -> Outcome<(f64, f64, f64)> {
        let fee = self
            .fee
            .split_lot(order.price)
            .ok_or_else(|| Unvalued::numerical("Unknown: Maker fee outside its numeric domain"))?;
        let residual = self.fill_residual.of_side(order.side);
        let reference = self.reference_ticks + residual;
        let price = order.price as f64;
        let relative = reference - price;
        let scale = f64::from(order.side) * self.money_per_lot_tick;
        let gross = scale * relative;
        let value = gross - fee.upper;
        let price_interval = Interval::from_integer(i128::from(order.price));
        let price_conversion = (price - price_interval.lower)
            .abs()
            .max((price_interval.upper - price).abs());
        let relative_error = sum_roundoff(self.reference_ticks, residual)
            + sum_roundoff(reference, -price)
            + price_conversion;
        let error = (scale.abs() * relative_error
            + multiplication_roundoff(gross)
            + sum_roundoff(gross, -fee.upper))
            .next_up();
        Ok((value, fee.width(), error))
    }

    /// The point fill moments of the side law `target` with `lots` on its
    /// variable generation through the live step, at the end of the outcome
    /// support under valuation, under the released law or under its base
    /// law (`base`: removal odds 1 and no private fill-conditional price
    /// residual), with E[Σ_k ΔM̃·1{lot k filled}]: Σ_k C_k (`reached_change`)
    /// plus the residual per filled lot. Each generation in the book at a
    /// row weighs by its mass there (`side_states`).
    fn forecast_under(
        &self,
        target: &SideLaw,
        lots: i64,
        base: bool,
        work: &mut dyn SolverWork,
    ) -> Outcome<(FillMoments, f64)> {
        let variable = target.variable().map(|generation| generation.slot);
        let (mut fill, mut expected, mut squared, mut change) = (0.0, 0.0, 0.0, 0.0);
        for (index, row) in self.rows.iter().enumerate() {
            if row.aggressor.zip(row.measure).is_none() {
                continue;
            }
            let states = self.side_states(target, index)?;
            let [states] = states.as_slice() else {
                return Err(Unvalued::model(
                    "fill support does not identify a point prediction",
                ));
            };
            for &(mass, state) in states {
                let Some((generation, in_row)) = state.filter(|_| mass > 0.0) else {
                    continue;
                };
                let quantity = if Some(generation.slot) == variable {
                    lots
                } else {
                    generation.lots
                };
                let present = Self::present(&generation, quantity, in_row);
                let Some(measure) = self.serves(row, &present) else {
                    continue;
                };
                if mass != 1.0 {
                    return Err(Unvalued::model(
                        "Unknown: no joint point law of command status and trade size",
                    ));
                }
                let tails = self.tails_under(
                    measure,
                    &generation.order,
                    row.elapsed_seconds,
                    quantity,
                    base,
                    work,
                )?;
                let residual = if base {
                    0.0
                } else {
                    self.fill_residual.of_side(generation.order.side)
                };
                let weight = row.probability * mass;
                fill += weight * tails[1][0];
                for k in 1..=quantity as usize {
                    expected += weight * tails[k][0];
                    squared += weight * (2 * k - 1) as f64 * tails[k][0];
                    change += weight
                        * (Self::reached_change(row.carried_ticks, tails[k])
                            + residual * tails[k][0]);
                }
            }
        }
        Ok((
            FillMoments {
                probability: Interval::point(fill.clamp(0.0, 1.0)),
                lots: Interval::point(expected),
                lots_squared: Interval::point(squared),
            },
            change,
        ))
    }

    /// What a decision's fill forecast is measured against (final design
    /// §12, #409 M4): the same moments under the base law, the price change
    /// the filled lots carry under each, M̃ at the cut, the fee per lot the
    /// valuation charged, and the resting order on the other side. At the
    /// booked inventory and the first end of the outcome support.
    fn forecast_label(
        &self,
        order_id: Option<u64>,
        target: &SideLaw,
        lots: i64,
        other: Option<(u64, Generation)>,
        work: &mut dyn SolverWork,
    ) -> Outcome<Option<ForecastLabel>> {
        let Some(generation) = target.variable() else {
            return Ok(None);
        };
        let (_, lot_change_ticks) = self.forecast_under(target, lots, false, work)?;
        let (base, base_lot_change_ticks) = self.forecast_under(target, lots, true, work)?;
        let other_side = match other.filter(|(_, other)| other.order.side == -generation.order.side)
        {
            Some((other_id, other)) => {
                let (moments, lot_change_ticks) =
                    self.forecast_under(&SideLaw::One(other), other.lots, false, work)?;
                let (base_moments, base_lot_change_ticks) =
                    self.forecast_under(&SideLaw::One(other), other.lots, true, work)?;
                // One aggressor per row reaches one side only: the step's
                // joint is zero.
                Some(OtherSideForecast {
                    order_id: other_id,
                    max_lots: Some(other.lots),
                    probability: moments.probability.lower,
                    lots: moments.lots.lower,
                    base_lots: Some(base_moments.lots.lower),
                    lot_change_ticks: Some(lot_change_ticks),
                    base_lot_change_ticks: Some(base_lot_change_ticks),
                    joint_probability: 0.0,
                    joint_lots: 0.0,
                })
            }
            None => None,
        };
        Ok(Some(ForecastLabel {
            order_id,
            side: generation.order.side,
            price_ticks: generation.order.price,
            lots,
            base,
            lot_change_ticks,
            base_lot_change_ticks,
            reference_ticks: self.reference_ticks,
            maker_fee: self.fee,
            other_side,
        }))
    }

    /// The command node of a generation of this life at live row `index`,
    /// its command sent `age` seconds before the cut.
    fn node(&self, life: Life, age: f64, index: usize) -> Outcome<super::fill::Standing> {
        if age > 0.0 {
            let nodes = self
                .aged
                .iter()
                .find(|(bits, _)| *bits == age.to_bits())
                .ok_or("command age without its nodes")
                .numerical()?;
            return nodes.1.standing(life, index).model();
        }
        self.nodes.standing(life, index).model()
    }

    fn new_post_acceptance(&self, index: usize) -> Outcome<Interval> {
        let point = self.rows[index].probability;
        let probability = self.rows[index]
            .probability_bounds
            .hull(Interval::point(point))
            .probability()
            .numerical()?;
        if probability.upper == 0.0 {
            return Err(Unvalued::model(
                "Unknown: a zero-mass row cannot condition a Post acceptance",
            ));
        }
        if probability.lower == 0.0 {
            return Ok(Interval::new(0.0, 1.0).numerical()?);
        }
        // Fréchet bounds on acceptance intersected with this row.
        let rejection = Interval::new(self.rejection_ends[0], self.rejection_ends[1])
            .numerical()?
            .probability()
            .numerical()?;
        let accepted = Interval::point(1.0)
            .sub(rejection)
            .numerical()?
            .probability()
            .numerical()?;
        let lower = Interval::point(1.0)
            .sub(Interval::point(rejection.upper).div_positive(Interval::point(probability.lower)).numerical()?)
            .numerical()?
            .max(Interval::point(0.0));
        let upper = accepted
            .div_positive(Interval::point(probability.lower))
            .numerical()?
            .min(Interval::point(1.0));
        Interval::new(lower.lower, upper.upper)
            .numerical()?
            .probability()
            .numerical()
    }

    /// The states of one side at live row `index`, as one marginal, or as
    /// the ends of its support when a command outcome is not determined.
    fn side_states(&self, side: &SideLaw, index: usize) -> Outcome<Marginals> {
        let none = (0.0, None);
        Ok(match *side {
            SideLaw::Empty => Marginals::one([(1.0, None), none, none]),
            SideLaw::One(generation)
                if generation.life == Life::Posted && generation.order.age == 0.0 =>
            {
                Marginals::post(generation, self.new_post_acceptance(index)?, 0.0)
            }
            SideLaw::One(generation) => {
                let node = self.node(generation.life, generation.order.age, index)?;
                if generation.life == Life::Posted {
                    if node.rejection_pending > 0.0 {
                        return Err(Unvalued::model(
                            "Unknown: pending rejection receipt has no conditional stopped value",
                        ));
                    }
                    Marginals::post(
                        generation,
                        Interval::point(node.live + node.pending),
                        node.live,
                    )
                } else {
                    Marginals::one([
                        (node.live, Some((generation, true))),
                        (node.pending, Some((generation, false))),
                        (node.gone, None),
                    ])
                }
            }
            SideLaw::Amend { new, old } => {
                // Applied (the new generation), in flight or refused (the
                // old one), or terminated by the venue.
                let node = self.node(Life::Amended, new.order.age, index)?;
                Marginals::one([
                    (node.live, Some((new, true))),
                    (node.pending, Some((old, true))),
                    (node.gone, None),
                ])
            }
        })
    }


    fn at_or_inside(side: i8, price: i64, bid: i64, ask: i64) -> bool {
        if side > 0 { price >= bid } else { price <= ask }
    }

    /// The channel of the row's aggregate trade when it reaches `order`: an
    /// order in the book on side −aggressor at or inside the cut touch.
    fn serves(&self, row: &kernel::LivePointRow, order: &Present) -> Option<usize> {
        let (aggressor, measure) = row.aggressor.zip(row.measure)?;
        (order.in_row
            && order.lots > 0
            && order.order.side == -aggressor
            && Self::at_or_inside(
                order.order.side,
                order.order.price,
                self.touch.bid_ticks,
                self.touch.ask_ticks,
            ))
        .then_some(measure)
    }


    fn present(generation: &Generation, lots: i64, in_row: bool) -> Present {
        Present {
            order: generation.order,
            lots,
            life: generation.life,
            in_row,
        }
    }




}

#[derive(Default)]
struct KeepOrigin {
    margin: i128,
    rows: Vec<KeepRow>,
}

#[derive(Clone, Copy, Default)]
struct KeepRow {
    sides: [f64; 2],
    range: [f64; 2],
    error: f64,
    certified: bool,
}

fn multiplication_roundoff(rounded: f64) -> f64 {
    (f64::EPSILON * rounded.abs() + f64::from_bits(1)).next_up()
}


fn sum_roundoff(left: f64, right: f64) -> f64 {
    (f64::EPSILON * (left.abs() + right.abs())).next_up()
}

/// Center each side before combining them, including when Keep valued the opposite side first.
fn centered_branch(target: f64, other: f64, origin: [f64; 2], side: usize) -> f64 {
    (target - origin[side]) + (other - origin[1 - side])
}

/// A contiguous set of equally sized quantity rows reused across actions.
#[derive(Default)]
struct QuantityRows {
    values: Vec<f64>,
    width: usize,
}

impl QuantityRows {
    fn reset(&mut self, rows: usize, width: usize, work: &mut dyn SolverWork) -> Outcome<()> {
        let items = rows
            .checked_mul(width)
            .ok_or("live quantity buffer size overflow")
            .numerical()?;
        ensure_value_capacity(&mut self.values, items, work)?;
        self.values.resize(items, 0.0);
        self.values.fill(0.0);
        self.width = width;
        Ok(())
    }

    fn row(&self, index: usize) -> &[f64] {
        let start = index * self.width;
        &self.values[start..start + self.width]
    }

    fn row_mut(&mut self, index: usize) -> &mut [f64] {
        let start = index * self.width;
        &mut self.values[start..start + self.width]
    }

    fn three_rows_mut(&mut self, first: usize) -> (&mut [f64], &mut [f64], &mut [f64]) {
        let start = first * self.width;
        let (_, rows) = self.values.split_at_mut(start);
        let (first_row, rows) = rows.split_at_mut(self.width);
        let (second_row, third_row) = rows.split_at_mut(self.width);
        (first_row, second_row, third_row)
    }
}

#[derive(Default)]
struct ValueScratch {
    branches: QuantityRows,
    branch_upper: QuantityRows,
    branch_reads: QuantityRows,
    branch_delta: QuantityRows,
    row_extremes: QuantityRows,
    state_bounds: QuantityRows,
    side_bounds: QuantityRows,
    vertices: Vec<[f64; 9]>,
    post_increments: Vec<(f64, f64, f64)>,
    post_errors: Vec<(f64, f64, f64)>,
}

impl ValueScratch {
    fn prepare(
        &mut self,
        quantities: usize,
        rows: usize,
        single_post: bool,
        work: &mut dyn SolverWork,
    ) -> Outcome<()> {
        self.branches.reset(9, quantities, work)?;
        self.branch_upper.reset(9, quantities, work)?;
        self.branch_reads.reset(9, quantities, work)?;
        self.branch_delta.reset(9, quantities, work)?;
        self.row_extremes.reset(3, quantities, work)?;
        self.state_bounds.reset(9, quantities, work)?;
        self.side_bounds.reset(3, quantities, work)?;
        self.vertices.clear();

        if single_post {
            let items = quantities
                .checked_mul(rows)
                .ok_or("single Post allocation size overflow")
                .numerical()?;
            ensure_value_capacity(&mut self.post_increments, items, work)?;
            ensure_value_capacity(&mut self.post_errors, items, work)?;
            self.post_increments.resize(items, (0.0, 0.0, 0.0));
            self.post_increments.fill((0.0, 0.0, 0.0));
            self.post_errors.resize(items, (0.0, 0.0, 0.0));
            self.post_errors.fill((0.0, 0.0, 0.0));
        } else {
            self.post_increments.clear();
            self.post_errors.clear();
        }
        Ok(())
    }
}

fn ensure_value_capacity<T>(
    values: &mut Vec<T>,
    items: usize,
    work: &mut dyn SolverWork,
) -> Outcome<()> {
    if items > values.capacity() {
        let additional = items.saturating_sub(values.len());
        reserve_solver_items::<T>(work, additional).spent()?;
        values
            .try_reserve_exact(additional)
            .map_err(|_| "live decision buffer allocation failed")
            .numerical()?;
    }
    Ok(())
}

impl std::ops::Index<usize> for QuantityRows {
    type Output = [f64];

    fn index(&self, index: usize) -> &Self::Output {
        self.row(index)
    }
}

impl std::ops::IndexMut<usize> for QuantityRows {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        self.row_mut(index)
    }
}

/// [least, greatest, error] by quantity, into `extremes`, of Σ_ij J_ij C_ij
/// over the joint masses J of one live row, for the cells C given as
/// [least C, greatest C, error] by cell 3i + j and quantity: the values of
/// an action, or their differences from the plan without its target
/// (`LiveScan::value_action`). When one side's state is determined, or each
/// side has one marginal, the range is over the vertices of the
/// transportation polytope of each pair of alternatives (`couplings`); when
/// both sides are uncertain and a marginal has a support, it is the bound
/// linear in each marginal (`relaxed_row_bounds`).
#[allow(clippy::too_many_arguments)]
fn row_ranges(
    cells: [&QuantityRows; 3],
    count: usize,
    target_present: [bool; 3],
    other_present: [bool; 3],
    target: &Marginals,
    other: &Marginals,
    vertices: &mut Vec<[f64; 9]>,
    extremes: &mut QuantityRows,
    state_bounds: &mut QuantityRows,
    side_bounds: &mut QuantityRows,
    work: &mut dyn SolverWork,
) -> Result<()> {
    let target_count = target_present.iter().filter(|&&present| present).count();
    let other_count = other_present.iter().filter(|&&present| present).count();
    if target_count > 1 && other_count > 1 && (target.count > 1 || other.count > 1) {
        return relaxed_row_bounds(
            cells,
            count,
            target_present,
            other_present,
            target,
            other,
            extremes,
            state_bounds,
            side_bounds,
            work,
        );
    }
    let [low, high, error] = cells;
    extremes.row_mut(0).fill(f64::INFINITY);
    extremes.row_mut(1).fill(f64::NEG_INFINITY);
    extremes.row_mut(2).fill(0.0);
    for target_states in target.as_slice() {
        let p: [f64; 3] = [0, 1, 2].map(|i| target_states[i].0.max(0.0));
        for other_states in other.as_slice() {
            let q: [f64; 3] = [0, 1, 2].map(|j| other_states[j].0.max(0.0));
            couplings(p, q, vertices, work)?;
            work.charge(count.saturating_mul(vertices.len()))?;
            for coupling in vertices.iter() {
                for offset in 0..count {
                    let (mut least, mut greatest, mut read) = (0.0, 0.0, 0.0);
                    for (cell, &mass) in coupling.iter().enumerate() {
                        if mass > 0.0 {
                            least += mass * low.row(cell)[offset];
                            greatest += mass * high.row(cell)[offset];
                            read += mass * error.row(cell)[offset];
                        }
                    }
                    extremes[0][offset] = extremes[0][offset].min(least);
                    extremes[1][offset] = extremes[1][offset].max(greatest);
                    extremes[2][offset] = extremes[2][offset].max(read);
                }
            }
        }
    }
    Ok(())
}

/// The range of Σ_ij J_ij B_ij over every coupling J of every pair of
/// marginals p ∈ `target`, q ∈ `other` (each the convex hull of its
/// alternatives), with the largest error, by quantity into `extremes`:
/// [lower, upper, error] (#407 K7). `cells` are [least B, greatest B,
/// error] by cell 3i + j and quantity. Each side is bounded with the
/// opposite marginal relaxed, Σ_ij J_ij B_ij ≥ Σ_i p_i min_j B_ij, and the
/// two bounds are intersected. Each bound is linear in its own marginal, so
/// its extremum over the hull is at an alternative, and it holds at every
/// marginal inside the hull, not only at the alternatives: the exact
/// minimum over the couplings is convex in the marginals and can lie inside
/// (final design §17, "冷启动拒单与相关性"), and it is never below this bound.
/// Every step runs over the quantities of one cell or state at a time.
fn relaxed_row_bounds(
    cells: [&QuantityRows; 3],
    count: usize,
    target_present: [bool; 3],
    other_present: [bool; 3],
    target: &Marginals,
    other: &Marginals,
    extremes: &mut QuantityRows,
    state_bounds: &mut QuantityRows,
    side_bounds: &mut QuantityRows,
    work: &mut dyn SolverWork,
) -> Result<()> {
    let [low, high, error] = cells;
    // Per own state: min_j least, max_j greatest, max_j error; then the
    // side's bounds over its alternatives.
    for (transpose, marginals) in [(false, target), (true, other)] {
        work.charge(count.saturating_mul(9 + 3 * marginals.as_slice().len()))?;
        let (own, opposite) = if transpose {
            (other_present, target_present)
        } else {
            (target_present, other_present)
        };
        for i in 0..3 {
            let (lower, upper, reads) = state_bounds.three_rows_mut(3 * i);
            if !own[i] {
                lower.fill(0.0);
                upper.fill(0.0);
                reads.fill(0.0);
                continue;
            }
            lower.fill(f64::INFINITY);
            upper.fill(f64::NEG_INFINITY);
            reads.fill(0.0);
            for j in (0..3).filter(|&j| opposite[j]) {
                let cell = if transpose { 3 * j + i } else { 3 * i + j };
                for offset in 0..count {
                    lower[offset] = lower[offset].min(low[cell][offset]);
                    upper[offset] = upper[offset].max(high[cell][offset]);
                    reads[offset] = reads[offset].max(error[cell][offset]);
                }
            }
        }
        side_bounds.row_mut(0).fill(f64::INFINITY);
        side_bounds.row_mut(1).fill(f64::NEG_INFINITY);
        side_bounds.row_mut(2).fill(0.0);
        for states in marginals.as_slice() {
            let mass = [states[0].0, states[1].0, states[2].0];
            for kind in 0..3 {
                let [first, second, third] = [
                    state_bounds.row(kind),
                    state_bounds.row(3 + kind),
                    state_bounds.row(6 + kind),
                ];
                let bound = side_bounds.row_mut(kind);
                for offset in 0..count {
                    let weighted = mass
                        .into_iter()
                        .zip([first[offset], second[offset], third[offset]])
                        .filter(|(mass, _)| *mass > 0.0)
                        .map(|(mass, value)| mass * value)
                        .sum::<f64>();
                    bound[offset] = if kind == 0 {
                        bound[offset].min(weighted)
                    } else {
                        bound[offset].max(weighted)
                    };
                }
            }
        }
        for offset in 0..count {
            if transpose {
                extremes[0][offset] = extremes[0][offset].max(side_bounds.row(0)[offset]);
                extremes[1][offset] = extremes[1][offset].min(side_bounds.row(1)[offset]);
                extremes[2][offset] = extremes[2][offset].min(side_bounds.row(2)[offset]);
            } else {
                extremes[0][offset] = side_bounds.row(0)[offset];
                extremes[1][offset] = side_bounds.row(1)[offset];
                extremes[2][offset] = side_bounds.row(2)[offset];
            }
        }
    }
    Ok(())
}

/// Optimize a linear objective over per-row mass capacities and one common
/// interval on their sum. Negative costs are taken up to the upper total;
/// nonnegative costs are taken only to satisfy the lower total.
fn allocate_acceptance(
    rows: &mut [(f64, f64, f64)],
    acceptance: [f64; 2],
    maximize: bool,
    work: &mut dyn SolverWork,
) -> Result<f64> {
    let cost = |row: &(f64, f64, f64)| if maximize { -row.1 } else { row.0 };
    let direction = if maximize { -1.0 } else { 1.0 };
    if !(acceptance[0].is_finite()
        && acceptance[1].is_finite()
        && 0.0 <= acceptance[0]
        && acceptance[0] <= acceptance[1]
        && acceptance[1] <= 1.0
        && rows.iter().all(|row| {
            row.0.is_finite() && row.1.is_finite() && row.0 <= row.1
                && row.2.is_finite() && row.2 >= 0.0
        }))
    {
        return Err("invalid accepted-mass objective".into());
    }
    if acceptance[1] == 0.0 {
        return Ok(0.0);
    }
    fn add_roundoff(bound: &mut f64, amount: f64) -> Result<()> {
        *bound = Interval::point(*bound).add(Interval::point(amount))?.upper;
        Ok(())
    }
    fn tracked_add(left: f64, right: f64, bound: &mut f64) -> Result<f64> {
        let rounded = left + right;
        let exact = Interval::point(left).add(Interval::point(right))?;
        let error = exact.sub(Interval::point(rounded))?;
        add_roundoff(bound, error.lower.abs().max(error.upper.abs()))?;
        Ok(rounded)
    }
    fn tracked_subtract(left: f64, right: f64, bound: &mut f64) -> Result<f64> {
        let rounded = left - right;
        let exact = Interval::point(left).sub(Interval::point(right))?;
        let error = exact.sub(Interval::point(rounded))?;
        add_roundoff(bound, error.lower.abs().max(error.upper.abs()))?;
        Ok(rounded)
    }
    fn tracked_product(left: f64, right: f64, bound: &mut f64) -> Result<f64> {
        let rounded = left * right;
        let exact = Interval::point(left).mul(Interval::point(right))?;
        let error = exact.sub(Interval::point(rounded))?;
        add_roundoff(bound, error.lower.abs().max(error.upper.abs()))?;
        Ok(rounded)
    }
    work.charge(rows.len())?;
    let largest_cost = rows
        .iter()
        .map(|row| cost(row).abs())
        .fold(0.0_f64, f64::max);
    let mut mass_roundoff = 0.0;
    let mut value_roundoff = 0.0;
    let mut negative_mass = 0.0;
    for row in rows.iter().filter(|row| cost(row) < 0.0) {
        negative_mass = tracked_add(negative_mass, row.2, &mut mass_roundoff)?;
    }
    let mut remaining = negative_mass.clamp(acceptance[0], acceptance[1]);
    let mut total = 0.0;
    let mut active = rows;
    while remaining > 0.0 && !active.is_empty() {
        work.charge(active.len().saturating_mul(2))?;
        // The count median keeps either strict partition at most half the
        // size of the input, even when almost all the mass is on one atom.
        let middle = active.len() / 2;
        let (_, median, _) =
            active.select_nth_unstable_by(middle, |a, b| cost(a).total_cmp(&cost(b)));
        let pivot = cost(median);
        let (mut lower, mut index, mut upper) = (0, 0, active.len());
        let (mut lower_mass, mut equal_mass, mut lower_cost) = (0.0, 0.0, 0.0);
        while index < upper {
            let (value, mass) = (cost(&active[index]), active[index].2);
            if value < pivot {
                lower_mass = tracked_add(lower_mass, mass, &mut mass_roundoff)?;
                let contribution = tracked_product(value, mass, &mut value_roundoff)?;
                lower_cost = tracked_add(lower_cost, contribution, &mut value_roundoff)?;
                active.swap(lower, index);
                lower += 1;
            } else if value > pivot {
                upper -= 1;
                active.swap(index, upper);
                continue;
            } else {
                equal_mass = tracked_add(equal_mass, mass, &mut mass_roundoff)?;
            }
            index += 1;
        }
        if remaining < lower_mass {
            active = &mut active[..lower];
        } else {
            remaining = tracked_subtract(remaining, lower_mass, &mut mass_roundoff)?;
            let taken = remaining.min(equal_mass);
            let equal_cost = tracked_product(taken, pivot, &mut value_roundoff)?;
            let selected_cost = tracked_add(lower_cost, equal_cost, &mut value_roundoff)?;
            total = tracked_add(total, selected_cost, &mut value_roundoff)?;
            remaining = tracked_subtract(remaining, taken, &mut mass_roundoff)?;
            active = &mut active[upper..];
        }
    }
    if remaining > 0.0 {
        return Err("accepted-mass lower bound exceeds enclosed row capacities".into());
    }
    let mass_effect = Interval::point(largest_cost)
        .mul(Interval::point(mass_roundoff))?;
    let error = Interval::point(value_roundoff)
        .add(Interval::point(mass_effect.upper))?
        .upper;
    let center = direction * total;
    let enclosure = Interval::point(center).add(Interval::new(-error, error)?)?;
    Ok(if maximize { enclosure.upper } else { enclosure.lower })
}



/// The vertices of the transportation polytope of the 3 × 3 couplings of
/// marginals `p` and `q` (equal totals), as joint masses by cell 3i + j: a
/// linear function of the coupling takes its extremes there. A marginal
/// with one positive state has the one coupling p_i q_j = the other
/// marginal. Otherwise every basic solution is enumerated: each spanning
/// tree of the bipartite graph of the positive states carries a unique
/// flow, solved from its leaves, which is a vertex when nonnegative.
fn couplings(
    p: [f64; 3],
    q: [f64; 3],
    vertices: &mut Vec<[f64; 9]>,
    work: &mut dyn SolverWork,
) -> Result<()> {
    vertices.clear();
    let positive = |masses: [f64; 3]| {
        let (mut states, mut count) = ([0_usize; 3], 0);
        for (state, &mass) in masses.iter().enumerate() {
            if mass > 0.0 {
                states[count] = state;
                count += 1;
            }
        }
        (states, count)
    };
    let ((row_states, row_count), (column_states, column_count)) = (positive(p), positive(q));
    let (rows, columns) = (&row_states[..row_count], &column_states[..column_count]);
    if rows.len() <= 1 || columns.len() <= 1 {
        let mut joint = [0.0; 9];
        for &i in rows {
            for &j in columns {
                joint[3 * i + j] = if rows.len() == 1 { q[j] } else { p[i] };
            }
        }
        push_coupling(vertices, joint, work)?;
        return Ok(());
    }
    let mut edges = [(0_usize, 0_usize); 9];
    let mut edge_count = 0;
    for &i in rows {
        for &j in columns {
            edges[edge_count] = (i, j);
            edge_count += 1;
        }
    }
    let tree_size = rows.len() + columns.len() - 1;
    let tolerance = 64.0 * f64::EPSILON;
    let subsets = 1_u32 << edge_count;
    work.charge(usize::try_from(subsets).unwrap_or(usize::MAX))?;
    for mask in 0..subsets {
        if mask.count_ones() as usize != tree_size {
            continue;
        }
        let mut tree = [(0_usize, 0_usize); 5];
        let mut tree_count = 0;
        for (index, &edge) in edges[..edge_count].iter().enumerate() {
            if mask & (1 << index) != 0 {
                tree[tree_count] = edge;
                tree_count += 1;
            }
        }
        // Leaf elimination: a node of degree one carries its remaining
        // mass on its one edge. A tree empties every node; a set with a
        // cycle (hence not spanning) leaves nodes behind.
        let mut supply = p;
        let mut demand = q;
        let mut open = tree;
        let mut open_count = tree_count;
        let mut joint = [0.0; 9];
        let mut negative = false;
        while open_count > 0 {
            let degree = |node: (bool, usize), open: &[(usize, usize)]| {
                open.iter()
                    .filter(|&&(i, j)| if node.0 { i == node.1 } else { j == node.1 })
                    .count()
            };
            let leaf = rows
                .iter()
                .map(|&i| (true, i))
                .chain(columns.iter().map(|&j| (false, j)))
                .find(|&node| degree(node, &open[..open_count]) == 1);
            let Some(leaf) = leaf else { break };
            let position = open[..open_count]
                .iter()
                .position(|&(i, j)| if leaf.0 { i == leaf.1 } else { j == leaf.1 })
                .ok_or("coupling leaf lost its edge")?;
            let (i, j) = open[position];
            open_count -= 1;
            open[position] = open[open_count];
            let flow = if leaf.0 { supply[i] } else { demand[j] };
            negative |= flow < -tolerance;
            joint[3 * i + j] = flow.max(0.0);
            supply[i] -= flow;
            demand[j] -= flow;
        }
        if open_count > 0
            || negative
            || rows.iter().any(|&i| supply[i].abs() > tolerance)
            || columns.iter().any(|&j| demand[j].abs() > tolerance)
        {
            continue;
        }
        if !vertices.iter().any(|known| {
            known
                .iter()
                .zip(&joint)
                .all(|(a, b)| (a - b).abs() <= tolerance)
        }) {
            push_coupling(vertices, joint, work)?;
        }
    }
    if vertices.is_empty() {
        return Err("Unknown: the two sides' command marginals admit no coupling".into());
    }
    Ok(())
}

fn push_coupling(
    vertices: &mut Vec<[f64; 9]>,
    coupling: [f64; 9],
    work: &mut dyn SolverWork,
) -> Result<()> {
    if vertices.len() == vertices.capacity() {
        reserve_solver_items::<[f64; 9]>(work, 1)?;
        vertices
            .try_reserve_exact(1)
            .map_err(|_| "coupling allocation failed")?;
    }
    vertices.push(coupling);
    Ok(())
}

/// Coverage of one live price × quantity scan (#407 K7). A price row is
/// counted once: every legal quantity of it valued (`prices_valued`),
/// excluded by a proven upper bound (`prices_bounded`: out of every live
/// row's reach), without a legal quantity at the cut
/// (`prices_without_quantity`), without a value for want of a law or by a
/// failed computation (`prices_unknown`: no law values it, the support of
/// a joint law without a point bounds its least advantage at or below zero,
/// or its arithmetic left its domain; `Cause` tells them apart for the
/// state labels) or left unvalued when the decision
/// budget ended or because its queue lies past the held queue continuation
/// (`prices_uncovered`).
/// Unvalued rows are not rows without an advantage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveScanCoverage {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub depth_incomplete: bool,
    pub prices_valued: u32,
    pub prices_bounded: u32,
    #[serde(default, skip_serializing_if = "zero_u64")]
    pub quantities_pruned: u64,
    #[serde(default, skip_serializing_if = "zero_u64")]
    pub pair_quantities_pruned: u64,
    #[serde(default, skip_serializing_if = "zero_u64")]
    pub pair_quantities_inadmissible: u64,
    pub prices_uncovered: u32,
    pub quantities_valued: u64,
    /// Candidate quantities left out because their reads cross closed
    /// classes far from every boundary (`inventory::FarValues`), among the
    /// `quantities_valued`: their share is this over that.
    pub cross_class_skipped: u64,
    pub elapsed_ns: u64,
    pub prices_without_quantity: u32,
    pub prices_unknown: u32,
    /// Price rows whose legal capacity exceeds the quantities the published
    /// value lattice, the model support and the held queue continuation let
    /// the scan value.
    pub prices_support_capped: u32,
    /// The decision budget ended the scan or the selection.
    pub budget_ended: bool,
    /// The post prices of each side without an order (0 the ask, 1 the
    /// bid). Counts only: nothing reads them to value or choose.
    pub posts: [PostSideCoverage; 2],
    /// Orders whose command is in flight at the cut: valued in flight,
    /// not a target of this decision's command.
    pub orders_in_flight: u32,
    /// Two-sided plans with both Post commands sent at this cut, valued
    /// over the first-leg × second-leg quantities of the two empty sides.
    /// Pair combinations left unvalued or rejected are tracked separately.
    pub pair_quantities_valued: u64,
    pub pair_quantities_domain: u64,
}

/// What became of one side's post prices in a live scan. `prices` is every
/// covered price generated; each is in exactly one of the other counts, or
/// was left out with its reason in `Decision::omissions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostSideCoverage {
    pub prices: u32,
    /// All legal quantities valued.
    pub valued: u32,
    /// Excluded by the proven upper bound (out of every row's reach).
    pub out_of_reach: u32,
    #[serde(default, skip_serializing_if = "zero_u32")]
    pub dominated: u32,
    /// No legal quantity: the side's capacity or inventory room is below
    /// the venue minimum at the price.
    pub no_legal_quantity: u32,
    /// Left unvalued by the deadline or the work budget.
    pub uncovered: u32,
}

/// One quote of the surface: its price and size, s·(Theo − p) (the edge of
/// a fill against Theo, ticks) and its distance behind its own side's
/// touch (ticks, negative inside the spread).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceQuote {
    pub side: i8,
    pub price_ticks: i64,
    pub lots: i64,
    pub edge_to_theo_ticks: f64,
    pub behind_touch_ticks: i64,
}

/// Coverage of the local inventory-value reads returned with a live surface.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryValueDomain {
    /// The inclusive inventory range held by the scan's value strip.
    pub lots: [i64; 2],
    /// The inclusive remaining-time range held by the scan's value strip.
    pub remaining_seconds: [f64; 2],
}

/// What the live price × quantity surface gave at the cut (#407 K7, final
/// design §11): outputs of the same scan that chose the action, derived
/// from it and recorded with the decision. None of them is a controller
/// and none enters the selection.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveSurface {
    /// The BBO mid at the cut, ticks.
    pub mid_ticks: f64,
    /// Theo: the prediction price at the cut on the step's clock, the mid
    /// plus the conditional price response Ψ(W; h) (`PointPrice`), ticks.
    pub theo_ticks: f64,
    /// E[change of the prediction price over the step], ticks.
    pub expected_change_ticks: f64,
    /// ℓ− = V(q − 1) − V(q) and ℓ+ = V(q + 1) − V(q) at the cut's remaining
    /// time, money; None at the edge of the value window.
    pub inventory_marginal: [Option<f64>; 2],
    /// Local error bounds for the two inventory marginals. None where the
    /// marginal is outside the strip or crosses closed inventory classes.
    pub inventory_marginal_error: [Option<f64>; 2],
    /// Whether each marginal's error is a strict bound over the published
    /// time window. False means the accompanying error is empirical or absent.
    pub inventory_marginal_certified: [bool; 2],
    /// κ = 2V(q) − V(q − 1) − V(q + 1), money.
    pub curvature: Option<f64>,
    /// The sum of the two adjacent marginal error bounds.
    pub curvature_error: Option<f64>,
    /// Whether `curvature_error` is a strict bound over the published time
    /// window and both adjacent inventory pairs belong to comparable classes.
    pub curvature_certified: bool,
    /// Inventory and remaining-time coverage of the local value strip used
    /// for the marginals and curvature above.
    pub inventory_value_domain: InventoryValueDomain,
    /// The desired quotes after the chosen action: bid, ask.
    pub quotes: [Option<SurfaceQuote>; 2],
    /// Ask − bid of the desired quotes, and their mid less Theo, ticks.
    pub spread_ticks: Option<i64>,
    pub skew_ticks: Option<f64>,
    /// The other side's Post that the chosen first command was valued
    /// with: sent only if the next decision chooses it.
    pub follower: Option<SurfaceQuote>,
    /// J(a; follower) − J(∅; follower): what the chosen command adds under
    /// that continuation, money. Equal to its advantage without a follower.
    pub own_increment: Option<f64>,
}

/// The support of the command outcome masses that had no point law at the
/// cut (#407 K7, final design §6/§7): no point is made up for them. Every
/// candidate is valued at each end, paired with Keep/Wait at the same end,
/// and can win only with a positive advantage at every one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutcomeSupport {
    /// The rejection share of a Post decided at this cut, [lower, upper],
    /// and how its upper end was obtained (`fill::post_rejection_support`);
    /// None when the matured own Posts give its point.
    #[serde(deserialize_with = "Option::deserialize")]
    pub post_rejection: Option<[f64; 2]>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub post_rejection_bound: Option<PostRejectionBound>,
    /// The support of the inventory at the cut when unbooked executions or
    /// protective reduce-only fills leave it undetermined, lots: every
    /// inventory in it is valued.
    #[serde(deserialize_with = "Option::deserialize")]
    pub inventory: Option<[i64; 2]>,
    /// Valuations per candidate: the ends of the two sides' supports.
    pub valuations: u32,
    /// The chosen action's value was a range over joint command states.
    pub joint_states_open: bool,
}

/// The command of one valued price row, before its plan is formed.
#[derive(Debug, Clone, Copy)]
enum RowCommand {
    Cancel {
        order_id: u64,
    },
    Post {
        row: PostRow,
    },
    Amend {
        order_id: u64,
        price: i64,
        price_atoms: i64,
        filled: i64,
        unchanged: Option<i64>,
    },
}

impl From<RowCommand> for OmissionSubject {
    fn from(command: RowCommand) -> Self {
        match command {
            RowCommand::Cancel { order_id } => OmissionSubject::Candidate(
                CandidateKind::Cancel { order_id },
            ),
            RowCommand::Post { row } => OmissionSubject::PostPrice {
                side: row.side,
                price_ticks: row.price,
            },
            RowCommand::Amend {
                order_id, price, ..
            } => OmissionSubject::AmendPrice {
                order_id,
                price_ticks: price,
            },
        }
    }
}

type CandidateValidation =
    std::result::Result<(Candidate, DesiredState), (CandidateKind, String)>;

struct RejectedCandidate {
    order: u64,
    advantage: f64,
    kind: CandidateKind,
    reason: String,
}

struct RejectedCandidates {
    best: [Option<RejectedCandidate>; 4],
    count: usize,
}

impl Default for RejectedCandidates {
    fn default() -> Self {
        Self {
            best: std::array::from_fn(|_| None),
            count: 0,
        }
    }
}

impl RejectedCandidates {
    fn precedes(left: &RejectedCandidate, right: &RejectedCandidate) -> bool {
        left.advantage.total_cmp(&right.advantage).is_gt()
            || (left.advantage == right.advantage && left.order < right.order)
    }

    fn consider(&mut self, candidate: RejectedCandidate) {
        self.count = self.count.saturating_add(1);
        let Some(index) = self.best.iter().position(|known| {
            known
                .as_ref()
                .is_none_or(|known| Self::precedes(&candidate, known))
        }) else {
            return;
        };
        for destination in (index + 1..self.best.len()).rev() {
            self.best[destination] = self.best[destination - 1].take();
        }
        self.best[index] = Some(candidate);
    }

    fn into_sorted(self) -> impl Iterator<Item = RejectedCandidate> {
        self.best.into_iter().flatten()
    }

    fn count(&self) -> usize {
        self.count
    }
}

struct SelectedCandidate {
    order: u64,
    least: f64,
    high: f64,
    candidate: Candidate,
    desired: DesiredState,
    forecast: FillMoments,
    elapsed_seconds: Interval,
    joint_open: bool,
}

/// One Core cut's economic baseline and action comparisons. Every candidate
/// is evaluated on the same public propagation, stopping boundary and
/// terminal inventory policy.
struct JointEconomicScorer<'a> {
    cut: ControlInputs<'a>,
    input: KernelInput<'a>,
    review: &'a kernel::InventoryReview,
    values: &'a super::inventory::InventoryValues,
    inventory_boundary: &'a super::inventory::InventoryBoundary,
    terminal_exit: Option<&'a super::terminal::TerminalExitEvidence>,
    constraints: &'a super::reward::OperatingConstraints,
    quota_priced_constraints: super::reward::OperatingConstraints,
    fee: super::reward::MakerFee,
    boundary: kernel::joint_fill::ReviewBoundary,
    price_running_risk: bool,
    partitions: kernel::EconomicPublicPartitions,
    baselines: std::collections::BTreeMap<i64, kernel::joint_fill::TerminalLaw>,
    baseline_values: std::collections::BTreeMap<(i64, bool), Interval>,
    opening_posts: std::collections::BTreeMap<
        (i64, [Option<i64>; 2]), Option<kernel::joint_fill::TerminalLaw>,
    >,
    disposal_prefixes: std::cell::RefCell<std::collections::BTreeMap<(i64, bool), [Vec<Interval>; 2]>>,
}

impl<'a> JointEconomicScorer<'a> {
    fn new(
        cut: ControlInputs<'a>,
        input: KernelInput<'a>,
        review: &'a kernel::InventoryReview,
        values: &'a super::inventory::InventoryValues,
        inventory_boundary: &'a super::inventory::InventoryBoundary,
        terminal_exit: Option<&'a super::terminal::TerminalExitEvidence>,
        constraints: &'a super::reward::OperatingConstraints,
        price_running_risk: bool,
    ) -> Result<Self> {
        let fee = super::reward::MakerFee::new(cut.contract, cut.now_ns)?
            .with_fee_residual_law(&input.execution.fee_residual)?;
        let boundary = kernel::joint_fill::ReviewBoundary::WorkSettlement {
            cutoff_ns: cut.operating_end_ns,
        };
        let mut quota_priced_constraints = constraints.clone();
        quota_priced_constraints.resources[super::reward::REQUESTS] = 0.0;
        Ok(Self {
            boundary,
            cut,
            input,
            review,
            values,
            inventory_boundary,
            terminal_exit,
            constraints,
            quota_priced_constraints,
            fee,
            price_running_risk,
            partitions: kernel::EconomicPublicPartitions::default(),
            baselines: std::collections::BTreeMap::new(),
            baseline_values: std::collections::BTreeMap::new(),
            opening_posts: std::collections::BTreeMap::new(),
            disposal_prefixes: Default::default(),
        })
    }

    fn ensure_baseline(&mut self, inventory: i64, work: &mut dyn SolverWork) -> Result<()> {
        if self.baselines.contains_key(&inventory) {
            return Ok(());
        }
        let mut cut = self.cut.clone();
        cut.inventory_lots = inventory;
        let law = self.review.economic_core_review_from(
            &cut,
            &self.input,
            None,
            self.boundary,
            0,
            self.price_running_risk,
            &mut self.partitions,
            work,
        )?;
        self.baselines.insert(inventory, law);
        Ok(())
    }

    fn baseline_summary(
        &mut self,
        inventory: i64,
        side: Option<usize>,
        work: &mut dyn SolverWork,
    ) -> Result<(Option<FillMoments>, Interval)> {
        self.ensure_baseline(inventory, work)?;
        let law = self.baselines.get(&inventory)
            .ok_or("joint economic baseline was not retained")?;
        let forecast = side.map(|side| law.economic_fill_moments(side, work)).transpose()?;
        Ok((forecast, law.economic_elapsed_seconds(work)?))
    }

    fn difference(
        &mut self,
        plan: &Plan,
        requests: u32,
        inventory: i64,
        side: usize,
        quota_prices_request_scarcity: bool,
        work: &mut dyn SolverWork,
    ) -> Result<(Interval, FillMoments, Interval)> {
        let candidate = self.candidate_law(plan, requests, inventory, work)?;
        self.compare_law(&candidate, inventory, side, quota_prices_request_scarcity, work)
    }

    fn candidate_law(
        &mut self,
        plan: &Plan,
        requests: u32,
        inventory: i64,
        work: &mut dyn SolverWork,
    ) -> Result<kernel::joint_fill::TerminalLaw> {
        let mut cut = self.cut.clone();
        cut.inventory_lots = inventory;
        self.review.economic_core_review_from(
            &cut,
            &self.input,
            Some(plan),
            self.boundary,
            requests,
            self.price_running_risk,
            &mut self.partitions,
            work,
        )
    }

    fn compare_law(
        &mut self,
        candidate: &kernel::joint_fill::TerminalLaw,
        inventory: i64,
        side: usize,
        quota_prices_request_scarcity: bool,
        work: &mut dyn SolverWork,
    ) -> Result<(Interval, FillMoments, Interval)> {
        self.ensure_baseline(inventory, work)?;
        let baseline = self.baselines
            .get(&inventory)
            .ok_or("joint economic baseline was not retained")?;
        let constraints = if quota_prices_request_scarcity {
            &self.quota_priced_constraints
        } else {
            self.constraints
        };
        let difference = candidate.economic_difference(
            baseline,
            constraints,
            |state, _, remaining, work| {
                self.continuation_value(state, inventory, remaining, constraints, work)
            },
            |state, path, remaining, work| {
                self.unresolved_value(state, inventory, path, remaining, constraints, work)
            },
            |remaining, anchor, work| self.values.strict_time_difference(
                inventory, remaining, anchor, self.cut.operating_end_ns, self.inventory_boundary, work,
            ),
            work,
        )?;
        let forecast = candidate.economic_fill_moments(side, work)?;
        Ok((difference, forecast, candidate.economic_elapsed_seconds(work)?))
    }

    fn reprice_open_posts(
        &self,
        inventory: i64,
        prices: [Option<i64>; 2],
        quantities: [u64; 2],
        work: &mut dyn SolverWork,
    ) -> Result<Option<kernel::joint_fill::TerminalLaw>> {
        let Some(Some(law)) = self.opening_posts.get(&(inventory, prices)) else {
            return Ok(None);
        };
        let mut cut = self.cut.clone();
        cut.inventory_lots = inventory;
        law.reprice_open_posts(
            prices,
            quantities,
            |state, path| kernel::InventoryReview::core_joint_tail_economics(
                &cut, state, path, &self.fee,
                &self.input.execution.fill_price_residual, self.price_running_risk,
            ),
            work,
        )
    }

    fn economic_value(
        &self,
        law: &kernel::joint_fill::TerminalLaw,
        inventory: i64,
        constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        law.economic_value(
            constraints,
            |state, _, remaining, work| {
                self.continuation_value(state, inventory, remaining, constraints, work)?
                    .add(self.values.strict_time_difference(
                        inventory, remaining, 0, self.cut.operating_end_ns, self.inventory_boundary, work,
                    )?)
            },
            |state, path, remaining, work| {
                self.unresolved_value(state, inventory, path, remaining, constraints, work)?
                    .add(self.values.strict_time_difference(
                        inventory, remaining, 0, self.cut.operating_end_ns, self.inventory_boundary, work,
                    )?)
            },
            work,
        )
    }

    /// Upper bound for an entire positive-quantity Post block. Every
    /// unread cell retains the same order prices and opening inventory.
    /// Widening the variable remainder to the block cap includes every
    /// smaller fill, inventory, Funding and responsibility outcome on
    /// that cell, and all candidates pay the same opening request cost.
    fn open_post_block_upper(
        &mut self,
        inventory: i64,
        prices: [Option<i64>; 2],
        caps: [u64; 2],
        quota: Interval,
        work: &mut dyn SolverWork,
    ) -> Result<Option<f64>> {
        let quota_priced = quota.upper > 0.0;
        let Some(candidate) = self.reprice_open_posts(inventory, prices, caps, work)? else {
            return Ok(None);
        };
        let constraints = if quota_priced { &self.quota_priced_constraints } else { self.constraints };
        let key = (inventory, quota_priced);
        let baseline = if let Some(value) = self.baseline_values.get(&key) {
            *value
        } else {
            let law = self.baselines.get(&inventory).ok_or("Post block requires an evaluated baseline")?;
            let value = self.economic_value(law, inventory, constraints, work)?;
            reserve_solver_items::<((i64, bool), Interval)>(work, 1)?;
            self.baseline_values.insert(key, value);
            value
        };
        let upper = self.economic_value(&candidate, inventory, constraints, work)?
            .sub(baseline)?.sub(quota)?.upper;
        Ok(Some(upper))
    }

    fn continuation_value(
        &self,
        state: &kernel::joint_fill::State,
        origin_inventory: i64,
        remaining_ns: [u64; 2],
        constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        self.terminal_support_value(state, origin_inventory, remaining_ns, constraints, work)
    }

    fn unresolved_value(
        &self,
        state: &kernel::joint_fill::State,
        origin_inventory: i64,
        path: kernel::joint_fill::UnresolvedPath,
        remaining_ns: [u64; 2],
        constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        if path.operating_end_ns != self.cut.operating_end_ns {
            return Err("joint terminal continuation requires the Core operating end".into());
        }
        if let Some([first, last]) = path.certified_work_settlement(state) {
            let end = path.operating_end_ns;
            if remaining_ns != [end - last, end - first] {
                return Err("joint continuation clock differs from certified work settlement".into());
            }
            return self.values.strict_difference_support(
                origin_inventory, state.inventory..=state.inventory, remaining_ns, end,
                self.inventory_boundary, constraints, work,
            );
        }
        if remaining_ns != [0, 0] {
            return Err("unread joint obligations lack a terminal continuation".into());
        }
        let low = i64::try_from(i128::from(state.inventory) - i128::from(path.remaining_fill_capacity(state, 1)?))
            .map_err(|_| "joint terminal inventory lower support overflow")?;
        let high = i64::try_from(i128::from(state.inventory) + i128::from(path.remaining_fill_capacity(state, 0)?))
            .map_err(|_| "joint terminal inventory upper support overflow")?;
        let deferred = path.retained_deferred(state);
        let exposures = [0, 1].map(|side| [
            state.orders[side].map(|order| (order.price_ticks, order.remaining)),
            state.pending[side]
                .filter(|_| state.awaiting_receipt[side].is_none() && !path.replacement_excluded(side))
                .and_then(|command| command.replacement)
                .map(|requested| (requested.price_ticks, requested.lots)),
            deferred[side].and_then(|command| command.command.replacement)
                .map(|requested| (requested.price_ticks, requested.lots)),
        ]);
        self.disposal_difference(origin_inventory, low..=high, constraints, work)?
            .add(self.terminal_work_charge(exposures, [low, high], constraints)?)
    }

    fn terminal_support_value(
        &self,
        state: &kernel::joint_fill::State,
        origin_inventory: i64,
        remaining_ns: [u64; 2],
        constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let before_operating_end = remaining_ns[1] > 0;
        let options = [0, 1].map(|side| self.terminal_order_options(state, side, before_operating_end));
        work.charge(options[0].1.saturating_mul(options[1].1))?;
        let future_requests = if before_operating_end {
            state.deferred.iter().flatten().count() as f64
        } else {
            0.0
        };
        let mut future_resources = super::reward::ValueVector::zero();
        future_resources.resources[super::reward::REQUESTS] = Interval::new(0.0, future_requests)?;
        let request_value = constraints.score(&future_resources)?;
        let capacity = |side: usize| -> Result<i128> {
            let active = state.active_fill_capacity(side)?;
            let deferred = state.deferred[side].filter(|_| before_operating_end)
                .and_then(|deferred| deferred.command.replacement).map_or(0, |requested| requested.lots);
            Ok(i128::from(active) + i128::from(deferred))
        };
        let [bid_cap, ask_cap] = [capacity(0)?, capacity(1)?];
        let mut total: Option<Interval> = None;
        for bid in &options[0].0[..options[0].1] {
            for ask in &options[1].0[..options[1].1] {
                let lots = |orders: &[Option<kernel::joint_fill::Order>; 3]| {
                    orders.iter().flatten().map(|order| i128::from(order.remaining)).sum::<i128>()
                };
                let bid_lots = lots(bid).min(bid_cap);
                let ask_lots = lots(ask).min(ask_cap);
                let low = i64::try_from(i128::from(state.inventory) - ask_lots)
                    .map_err(|_| "joint terminal inventory lower support overflow")?;
                let high = i64::try_from(i128::from(state.inventory) + bid_lots)
                    .map_err(|_| "joint terminal inventory upper support overflow")?;
                let inventory_value = if remaining_ns == [0; 2] {
                    self.disposal_difference(origin_inventory, low..=high, constraints, work)?
                } else {
                    self.values.strict_difference_support(
                        origin_inventory, low..=high, remaining_ns, self.cut.operating_end_ns,
                        self.inventory_boundary, constraints, work,
                    )?
                };
                let orders = [*bid, *ask];
                let mut order_value = self.terminal_order_score(orders, [bid_lots, ask_lots], constraints)?;
                if !before_operating_end {
                    let exposures = orders.map(|side| side.map(|order| {
                        order.map(|order| (order.price_ticks, order.remaining))
                    }));
                    order_value = order_value.add(self.terminal_work_charge(exposures, [low, high], constraints)?)?;
                }
                let branch = inventory_value.add(order_value)?.add(request_value)?;
                total = Some(total.map_or(branch, |value| value.hull(branch)));
            }
        }
        total.ok_or_else(|| "joint terminal obligation support is empty".into())
    }

    /// Cancel attempts can be delayed by a pending command and can leave
    /// working margin reserved through the authorized disposal cutoff.
    /// The empty-book disposal row starts when the inventory can be
    /// reduced. Until then the outstanding orders may delay liquidation,
    /// so bound the incremental position lease as well as the order
    /// reservation and protective requests.
    fn terminal_work_charge(
        &self,
        orders: [[Option<(i64, u64)>; 3]; 2],
        inventory: [i64; 2],
        constraints: &super::reward::OperatingConstraints,
    ) -> Result<Interval> {
        use super::reward::{CAPITAL_SECONDS, REQUESTS, ValueVector};
        if !orders.iter().flatten().flatten().any(|&(_, lots)| lots > 0) {
            return Ok(Interval::point(0.0));
        }
        let exit = self.terminal_exit
            .filter(|evidence| evidence.scope.operating_end_ns == self.cut.operating_end_ns)
            .ok_or("Unknown: working terminal responsibility lacks an authorized disposal scope")?;
        let duration = exit.scope.disposal_cutoff_ns.checked_sub(self.cut.operating_end_ns)
            .ok_or("working terminal responsibility cutoff precedes the operating end")?;
        let contract = self.cut.contract;
        let quantity_atoms = |lots: u64| {
            i64::try_from(i128::from(lots) * i128::from(self.cut.lot_atoms))
                .map_err(|_| "terminal working quantity overflow")
        };
        let position = inventory[0].unsigned_abs().max(inventory[1].unsigned_abs());
        let mark_price = self.cut.mark_domain_ticks
            .mul(Interval::from_integer(i128::from(self.cut.tick_atoms)))?.upper.ceil();
        if !(0.0 < mark_price && mark_price < i64::MAX as f64) {
            return Err("Unknown: terminal working inventory lacks a finite Mark support".into());
        }
        let mut margin = contract.position_margin_at_mark(quantity_atoms(position)?, mark_price as i64)?;
        for (price, lots) in orders.into_iter().flatten().flatten() {
            if lots == 0 { continue; }
            let price = price.checked_mul(self.cut.tick_atoms).ok_or("terminal working price overflow")?;
            let gross = position.checked_add(lots).ok_or("terminal working gross overflow")?;
            let required = contract.margin_requirement(contract.notional(price, quantity_atoms(gross)?)?)?;
            margin = margin.checked_add(required).ok_or("terminal working margin overflow")?;
        }
        let money_units = Interval::from_integer(
            10_i128.checked_pow(u32::from(contract.money_decimals)).ok_or("terminal money scale overflow")?,
        );
        let seconds = Interval::from_integer(i128::from(duration))
            .div_positive(Interval::point(1_000_000_000.0))?;
        let mut charge = ValueVector::zero();
        charge.resources[CAPITAL_SECONDS] = Interval::new(
            0.0, Interval::from_integer(margin).div_positive(money_units)?.mul(seconds)?.upper,
        )?;
        let attempts = i128::try_from(self.inventory_boundary.maximum_command_attempts)
            .map_err(|_| "terminal protective request support overflow")?;
        charge.resources[REQUESTS] = Interval::new(0.0, Interval::from_integer(attempts).upper)?;
        constraints.score(&charge)
    }

    /// Path cash includes settlements through the operating end. Compare
    /// the bare disposal value with the published opening-inventory
    /// reference at that endpoint, whose level also anchors early stops.
    fn disposal_difference(
        &self,
        origin_inventory: i64,
        targets: std::ops::RangeInclusive<i64>,
        constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let terminal = &self.inventory_boundary.terminal;
        let index = |lots| terminal.binary_search_by_key(&lots, |state| state.lots)
            .map_err(|_| "Unknown: joint successor leaves the disposal lattice");
        let origin = index(origin_inventory)?;
        let low = index(*targets.start())?;
        let high = index(*targets.end())?;
        work.charge(self.inventory_boundary.funding.len())?;
        let mut funding = Interval::point(0.0);
        for cash in self.inventory_boundary.funding.iter().filter(|cash| cash.remaining_seconds <= 0.0) {
            funding = funding.add(*cash.cash_by_state.get(origin)
                .ok_or("terminal Funding does not cover the origin inventory")?)?;
        }
        let difference = |target: usize| {
            constraints.score(&terminal[target].disposal.sub(&terminal[origin].disposal)?)?
                .sub(funding)
        };
        if low <= origin && origin <= high {
            let mut prefixes = self.disposal_prefixes.borrow_mut();
            let key = (origin_inventory, std::ptr::eq(constraints, &self.quota_priced_constraints));
            if !prefixes.contains_key(&key) {
                reserve_solver_items::<((i64, bool), [Vec<Interval>; 2])>(work, 1)?;
            }
            let prefixes = prefixes.entry(key).or_default();
            let at_origin = difference(origin)?;
            let mut support = at_origin;
            for (side, count) in [origin - low, high - origin].into_iter().enumerate() {
                let prefix = &mut prefixes[side];
                let additional = count.saturating_sub(prefix.len());
                if additional > 0 {
                    work.charge(additional)?;
                    if prefix.capacity() < count {
                        let additional_capacity = additional.max(prefix.capacity());
                        reserve_solver_items::<Interval>(work, additional_capacity)?;
                        prefix.try_reserve_exact(additional_capacity)
                            .map_err(|_| "terminal quantity prefix allocation failed")?;
                    }
                    while prefix.len() < count {
                        let distance = prefix.len() + 1;
                        let target = if side == 0 { origin - distance } else { origin + distance };
                        let previous = prefix.last().copied().unwrap_or(at_origin);
                        prefix.push(previous.hull(difference(target)?));
                    }
                }
                if count > 0 {
                    support = support.hull(prefix[count - 1]);
                }
            }
            return Ok(support);
        }
        work.charge(high - low + 1)?;
        let mut support: Option<Interval> = None;
        for target in low..=high {
            let value = difference(target)?;
            support = Some(support.map_or(value, |held| held.hull(value)));
        }
        support.ok_or_else(|| "joint successor has empty disposal support".into())
    }

    fn terminal_order_options(
        &self,
        state: &kernel::joint_fill::State,
        side: usize,
        before_operating_end: bool,
    ) -> ([[Option<kernel::joint_fill::Order>; 3]; 16], usize) {
        use kernel::joint_fill::{CommandKind, Order, RequestedOrder};
        let working = state.orders[side];
        let replacement = |command: kernel::joint_fill::PendingCommand| {
            command.replacement.map(|RequestedOrder { price_ticks, lots }| Order {
                generation: command.generation,
                price_ticks,
                ahead: 0,
                remaining: lots,
            }).filter(|order| order.remaining > 0)
        };
        let mut options = ([[None; 3]; 16], 0);
        let push = |options: &mut ([[Option<Order>; 3]; 16], usize), orders| {
            if !options.0[..options.1].contains(&orders) {
                options.0[options.1] = orders;
                options.1 += 1;
            }
        };
        push(&mut options, [working, None, None]);
        if let Some(command) = state.pending[side].filter(|_| state.awaiting_receipt[side].is_none()) {
            match command.kind {
                CommandKind::Post => push(&mut options, [replacement(command), None, None]),
                CommandKind::Cancel => push(&mut options, [None, None, None]),
                CommandKind::Amend { previous_generation } => {
                    if working.is_some_and(|order| order.generation == previous_generation) {
                        let requested = replacement(command);
                        push(&mut options, [requested, None, None]);
                        push(&mut options, [working, requested, None]);
                        push(&mut options, [None, None, None]);
                    }
                }
            }
        }
        if before_operating_end && let Some(deferred) = state.deferred[side] {
            let command = deferred.command;
            match command.kind {
                CommandKind::Post | CommandKind::Amend { .. } => {
                    let requested = replacement(command);
                    for index in 0..options.1 {
                        let [working, pending, _] = options.0[index];
                        push(&mut options, [working, pending, requested]);
                    }
                }
                CommandKind::Cancel => push(&mut options, [None, None, None]),
            }
        }
        options
    }

    fn terminal_order_score(
        &self,
        orders: [[Option<kernel::joint_fill::Order>; 3]; 2],
        fill_caps: [i128; 2],
        constraints: &super::reward::OperatingConstraints,
    ) -> Result<Interval> {
        let money_scale = 10_i128.checked_pow(u32::from(self.cut.contract.money_decimals))
            .ok_or("joint terminal money scale overflow")?;
        let tick_money = Interval::from_integer(
            self.cut.contract.notional(self.cut.tick_atoms, self.cut.lot_atoms)?,
        ).div_positive(Interval::from_integer(money_scale))?;
        let mut value = super::reward::ValueVector::zero();
        for (side, side_orders) in orders.into_iter().enumerate() {
            let mut cash = Interval::point(0.0);
            let mut notional = Interval::point(0.0);
            for order in side_orders.into_iter().flatten() {
                let side_sign = if side == 0 { 1.0 } else { -1.0 };
                let edge = self.cut.mark_domain_ticks
                    .sub(Interval::from_integer(i128::from(order.price_ticks)))?;
                let residual = self.input.execution.fill_price_residual
                    .of_side(if side == 0 { 1 } else { -1 });
                let per_lot = edge.add(Interval::point(residual))?
                    .mul(tick_money)?.scale(side_sign)?
                    .sub(self.fee.split_lot(order.price_ticks)
                        .ok_or("joint terminal Maker fee is outside its numeric domain")?)?;
                cash = cash.hull(per_lot);
                let price_atoms = order.price_ticks.checked_mul(self.cut.tick_atoms)
                    .ok_or("joint terminal order price overflow")?;
                notional = notional.hull(Interval::from_integer(
                    self.cut.contract.notional(price_atoms, self.cut.lot_atoms)?,
                ).div_positive(Interval::from_integer(money_scale))?);
            }
            let lots = Interval::from_integer(fill_caps[side]);
            value.profit = value.profit.add(cash.mul(lots)?)?;
            value.maker_notional = value.maker_notional.add(notional.mul(lots)?)?;
        }
        constraints.score(&value)
    }
}

#[derive(Clone, Copy)]
struct CandidateUpperBound {
    order: u64,
    value: f64,
}

/// A Post of fixed price and quantity on the other side.
#[derive(Debug, Clone, Copy)]
struct Leg {
    side: i8,
    price: i64,
    lots: i64,
}

/// A plan another plan is compared with at one end of the outcome support
/// (Keep/Wait, or the two-sided plan without its first command): its value
/// [least, greatest] over the joint command states it leaves open, and the
/// weights of its ordering error (`Valued::reads`, `Valued::spread`).
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
struct Baseline {
    row_width: f64,
    value: [f64; 2],
    reads: f64,
    spread: f64,
}

/// [bound, floor] of a plan against Keep/Wait over the inventories of the
/// cut's support, less the least quota a command of its kind can cost: the
/// greatest and the least advantage, each at the inventory where it is
/// smallest. A candidate worth at most `plan` under every joint law, at
/// every inventory, with a quota of at least `least_quota`, has its
/// greatest advantage at some inventory at most `bound` and its least
/// advantage over the support at most `floor` (`Search::value` takes the
/// least over the inventories, so min_c (x_c − y_c − z_c) ≤ min_c (x_c − y_c)
/// − min_c z_c bounds it).
#[cfg(test)]
fn reach_ends(plan: &[Baseline], keep: &[Baseline], least_quota: f64) -> [f64; 2] {
    [1, 0].map(|end| {
        plan.iter()
            .zip(keep)
            .map(|(plan, keep)| plan.value[end] - keep.value[1 - end])
            .fold(f64::INFINITY, f64::min)
            - least_quota
    })
}

/// Aggregate information needed after one price row has been consumed.
struct RowSummary {
    peak: f64,
    certified: bool,
}

/// The envelope of fill moments valued at each end of the outcome support.
fn envelope(mut moments: impl Iterator<Item = FillMoments>) -> Result<FillMoments> {
    let mut all = moments.next().ok_or("no fill moments to enclose")?;
    for next in moments {
        all.probability = all.probability.hull(next.probability);
        all.lots = all.lots.hull(next.lots);
        all.lots_squared = all.lots_squared.hull(next.lots_squared);
    }
    Ok(all)
}

/// The quota cost of one kind of plan at each inventory of the cut's
/// support (`quota::QuotaValues::cost`): (the plan's requests, its first
/// command beyond the plan without it), [lower, upper] each.
type PlanQuota = Result<Vec<[[f64; 2]; 2]>>;

fn zero_u64(value: &u64) -> bool {
    *value == 0
}
fn zero_u32(value: &u32) -> bool {
    *value == 0
}



#[derive(Debug, Default)]
pub(crate) struct SurfaceHistory {
    /// Persistent public condition basis shared by successive cuts. The
    /// cache is keyed by the actual Hawkes/response dependencies, so a
    /// structural change rebuilds it while unchanged cuts reuse all first-
    /// arrival integrals and conditional response rows.
    condition: Option<kernel::PublicConditionKernel>,
    // Old scores only order work. They have no authority at a new cut.
    preferred: [[Option<i64>; 2]; 3],
}

/// The running state of one live search.
struct Search<'s, 'a> {
    joint: &'s mut JointEconomicScorer<'a>,
    /// The ends of the outcome support each candidate is valued at.
    starting_inventories: &'s [i64],
    /// The largest D of an adjacent pair over the decision's value window
    /// (`PointValueStrip::step_error`), for the decision's record only: the
    /// gate charges every read at its own pair.
    step_error: f64,
    /// The nearest unsigned candidate: (Â − ε, Â, ε by part).
    nearest: Option<(f64, f64, [f64; 2])>,
    /// Every valued candidate so far had strict certificates for the
    /// inventory pairs its action can read.
    all_values_certified: bool,
    /// Rows left without a value by cause: [for want of a law, by an
    /// arithmetic failure] (`Cause::Model`, `Cause::Numerical`); the first
    /// commands of two-sided plans count too.
    unvalued: [u32; 2],
    winner: Option<SelectedCandidate>,
    rejected: RejectedCandidates,
    candidate_order: u64,
    upper_bounds: [Option<CandidateUpperBound>; 2],
    /// Individually admissible Posts retained as possible legs in the joint search.
    single_posts: [Vec<Leg>; 2],
    coverage: LiveScanCoverage,
    /// Possible positive advantages within their error ε: they order
    /// nothing (`LiveStatus::numerical_unresolved`).
    unresolved: usize,
    /// The slowest price row so far: a row is started only with more time
    /// than that left.
    slowest: std::time::Duration,
    open: bool,
}

impl Search<'_, '_> {

    fn record_upper_bound(
        upper_bounds: &mut [Option<CandidateUpperBound>; 2],
        order: u64,
        value: f64,
    ) {
        if value.is_nan() {
            return;
        }
        let candidate = CandidateUpperBound { order, value };
        let precedes = |left: CandidateUpperBound, right: CandidateUpperBound| {
            left.value.total_cmp(&right.value).is_gt()
                || (left.value == right.value && left.order < right.order)
        };
        match upper_bounds[0] {
            None => *upper_bounds = [Some(candidate), None],
            Some(first) if precedes(candidate, first) => {
                *upper_bounds = [Some(candidate), Some(first)];
            }
            Some(_) => match upper_bounds[1] {
                None => upper_bounds[1] = Some(candidate),
                Some(second) if precedes(candidate, second) => {
                    upper_bounds[1] = Some(candidate);
                }
                Some(_) => {}
            },
        }
    }


    /// Value a legal Core command on the sparse joint economic stopping law.
    /// The older row marginal remains available only to unit tests and
    /// presentation diagnostics. It does not decide a live action.
    #[allow(clippy::too_many_arguments)]
    fn value(
        &mut self,
        action: ScanAction,
        command: RowCommand,
        follower: Option<Leg>,
        quota: &PlanQuota,
        decision: &mut Decision,
        validate_candidate: &dyn Fn(
            RowCommand,
            i64,
            Option<Leg>,
            &mut dyn SolverWork,
        ) -> Result<Option<CandidateValidation>>,
        work: &mut dyn SolverWork,
    ) -> Result<Option<RowSummary>> {
        let quotas = match quota {
            Ok(quotas) => quotas,
            Err(reason) => {
                self.coverage.prices_unknown += u32::from(follower.is_none());
                self.unvalued[0] += 1;
                self.all_values_certified = false;
                let subject = command.into();
                decision.push_omission(|| Omission::request_quota(subject, reason.clone()));
                return Ok(None);
            }
        };
        if !self.open || work.time_left().is_some_and(|left| left <= self.slowest) {
            self.open = false;
            self.coverage.budget_ended = true;
            self.coverage.prices_uncovered += 1;
            return Ok(None);
        }
        let count = usize::try_from(
            i128::from(*action.lots.end()) - i128::from(*action.lots.start()) + 1,
        )
        .map_err(|_| "live quantity range overflow")?;
        if count == 0 || self.starting_inventories.len() != quotas.len() {
            return Err("joint live valuation support does not match its request quota".into());
        }
        let generation = action.target.variable()
            .ok_or("joint live command has no target generation")?;
        let side = usize::from(generation.order.side < 0);
        let mut peak = f64::NEG_INFINITY;
        let mut row_certified = true;
        let mut valued_count = 0_u64;
        let reuse_open_posts = matches!(command, RowCommand::Post { .. })
            && self.joint.cut.orders.is_empty() && self.joint.cut.pending.is_empty();
        let mut post_prices = [None; 2];
        post_prices[side] = Some(generation.order.price);
        let mut post_quantities = [0; 2];
        if let Some(other) = follower {
            post_prices[1 - side] = Some(other.price);
            post_quantities[1 - side] = u64::try_from(other.lots)
                .map_err(|_| "negative fixed Post quantity")?;
        }
        if follower.is_some() {
            self.coverage.pair_quantities_domain = self.coverage.pair_quantities_domain
                .saturating_add(count as u64);
        }

        let may_prune = reuse_open_posts && (follower.is_some()
            || self.joint.cut.admitted(CommandOperation::Post).is_some_and(|room| room < 2)
            || self.joint.cut.request_headroom < 2);
        let mut offset = 0_usize;
        while offset < count {
            if !self.open || work.time_left().is_some_and(|left| left <= self.slowest) {
                self.open = false;
                self.coverage.budget_ended = true;
                self.coverage.prices_uncovered += 1;
                row_certified = false;
                break;
            }
            if let Err(reason) = work.charge(1) {
                if !solver_resource_exhausted(&reason) {
                    return Err(reason);
                }
                self.open = false;
                self.coverage.budget_ended = true;
                self.coverage.prices_uncovered += 1;
                row_certified = false;
                break;
            }
            if may_prune && self.starting_inventories.iter().all(|inventory| {
                self.joint.opening_posts.get(&(*inventory, post_prices)).is_some_and(Option::is_some)
            })
                && let Some(winner) = &self.winner
            {
                let floor = winner.least;
                let mut span = 1_usize << (count - offset).ilog2().min(offset.trailing_zeros());
                while span > 1 {
                    let cap = u64::try_from(i128::from(*action.lots.start()) + (offset + span - 1) as i128)
                        .map_err(|_| "invalid Post block quantity cap")?;
                    post_quantities[side] = cap;
                    let upper = (|| -> Result<Option<f64>> {
                        let mut upper = f64::NEG_INFINITY;
                        for (&inventory, quota) in self.starting_inventories.iter().zip(quotas) {
                            let [lower, high] = quota[0];
                            let Some(bound) = self.joint.open_post_block_upper(
                                inventory, post_prices, post_quantities,
                                Interval::new(lower, high)?, work,
                            )? else { return Ok(None) };
                            upper = upper.max(bound);
                            if upper >= floor {
                                return Ok(Some(upper));
                            }
                        }
                        Ok(Some(upper))
                    })();
                    match upper {
                        Ok(Some(upper)) if upper < floor => {
                            let pruned = if follower.is_some() {
                                &mut self.coverage.pair_quantities_pruned
                            } else {
                                &mut self.coverage.quantities_pruned
                            };
                            *pruned = pruned.saturating_add(span as u64);
                            offset += span;
                            break;
                        }
                        Ok(Some(_)) => span /= 2,
                        Ok(None) | Err(_) => break,
                    }
                }
                if offset == count {
                    break;
                }
            }
            let quantity = *action.lots.start() + offset as i64;
            offset += 1;
            let Some(validation) = validate_candidate(command, quantity, follower, work)? else {
                if follower.is_some() {
                    self.coverage.pair_quantities_inadmissible = self
                        .coverage
                        .pair_quantities_inadmissible
                        .saturating_add(1);
                }
                continue;
            };
            let (candidate, desired) = match validation {
                Ok(valid) => valid,
                Err((kind, reason)) => {
                    decision.push_omission(|| Omission::text(
                        OmissionSubject::Candidate(kind),
                        OmissionCode::CandidateRejected,
                        reason,
                    ));
                    if follower.is_some() {
                        self.coverage.pair_quantities_inadmissible = self
                            .coverage
                            .pair_quantities_inadmissible
                            .saturating_add(1);
                    }
                    continue;
                }
            };

            if follower.is_none() && matches!(command, RowCommand::Post { .. }) {
                let side_index = usize::from(generation.order.side > 0);
                let posts = &mut self.single_posts[side_index];
                if posts.len() == posts.capacity() {
                    if let Err(reason) = reserve_solver_items::<Leg>(work, 1) {
                        if solver_resource_exhausted(&reason) {
                            self.open = false;
                            self.coverage.budget_ended = true;
                            self.coverage.prices_uncovered = self
                                .coverage
                                .prices_uncovered
                                .saturating_add(1);
                            row_certified = false;
                            break;
                        }
                        return Err(reason);
                    }
                    posts.try_reserve_exact(1)
                        .map_err(|_| "single Post search allocation failed")?;
                }
                posts.push(Leg {
                    side: generation.order.side,
                    price: generation.order.price,
                    lots: quantity,
                });
            }

            let order = self.candidate_order;
            self.candidate_order = self.candidate_order
                .checked_add(1)
                .ok_or("live candidate ordinal overflow")?;
            let mut least = f64::INFINITY;
            let mut high = f64::NEG_INFINITY;
            let mut forecast: Option<FillMoments> = None;
            let mut elapsed: Option<Interval> = None;
            let mut scored = true;
            let mut failure: Option<(Cause, String)> = None;
            for (&inventory, quota_row) in self.starting_inventories
                .iter()
                .zip(quotas)
            {
                let request_cost = quota_row[0];
                let result = (|| {
                    if !reuse_open_posts {
                        return self.joint.difference(
                            &candidate.plan, candidate.requests, inventory, side,
                            request_cost[1] > 0.0, work,
                        );
                    }
                    post_quantities[side] = u64::try_from(quantity).map_err(|_| "negative Post row quantity")?;
                    if let Some(law) = self.joint.reprice_open_posts(
                        inventory, post_prices, post_quantities, work,
                    )? {
                        return self.joint.compare_law(
                            &law, inventory, side, request_cost[1] > 0.0, work,
                        );
                    }
                    let law = self.joint.candidate_law(
                        &candidate.plan, candidate.requests, inventory, work,
                    )?;
                    let result = self.joint.compare_law(
                        &law, inventory, side, request_cost[1] > 0.0, work,
                    );
                    // The exact first quantity has already been scored.
                    // An optional shared partition cannot invalidate it
                    // if its construction exhausts the remaining budget.
                    let key = (inventory, post_prices);
                    if !self.joint.opening_posts.contains_key(&key)
                        && let Ok(template) = law.compact_open_post_cells(work)
                        && reserve_solver_items::<(
                            (i64, [Option<i64>; 2]), Option<kernel::joint_fill::TerminalLaw>,
                        )>(work, 1).is_ok()
                    {
                        self.joint.opening_posts.insert(key, template);
                    }
                    result
                })();
                let (difference, moments, seconds) = match result {
                    Ok(result) => result,
                    Err(reason) => {
                        let cause = if solver_resource_exhausted(&reason) {
                            Cause::Budget
                        } else if reason.starts_with("Unknown:") {
                            Cause::Model
                        } else {
                            Cause::Numerical
                        };
                        failure = Some((cause, reason));
                        scored = false;
                        break;
                    }
                };
                let net = difference.sub(Interval::new(request_cost[0], request_cost[1])?)?;
                if !net.lower.is_finite() || !net.upper.is_finite() {
                    failure = Some((Cause::Numerical, "joint economic advantage is not finite".into()));
                    scored = false;
                    break;
                }
                elapsed = Some(elapsed.map_or(seconds, |held| held.hull(seconds)));
                least = least.min(net.lower);
                high = high.max(net.upper);
                forecast = Some(forecast.map_or(moments, |held| FillMoments {
                    probability: held.probability.hull(moments.probability),
                    lots: held.lots.hull(moments.lots),
                    lots_squared: held.lots_squared.hull(moments.lots_squared),
                }));
            }
            if !scored {
                row_certified = false;
                self.all_values_certified = false;
                let (cause, reason) = failure.ok_or("joint candidate failure lost its cause")?;
                match cause {
                    Cause::Budget => {
                        self.open = false;
                        self.coverage.budget_ended = true;
                        self.coverage.prices_uncovered += 1;
                    }
                    Cause::Model => {
                        self.coverage.prices_unknown += 1;
                        self.unvalued[0] += 1;
                    }
                    Cause::Numerical => {
                        self.coverage.prices_unknown += 1;
                        self.unvalued[1] += 1;
                    }
                    Cause::Coverage => {
                        self.coverage.prices_uncovered += 1;
                    }
                }
                let subject = command.into();
                decision.push_omission(|| Omission::text(subject, cause.into(), reason));
                if cause == Cause::Budget {
                    break;
                }
                continue;
            }

            let forecast = forecast.ok_or("joint candidate has no opening inventory")?;
            valued_count = valued_count.saturating_add(1);
            self.coverage.quantities_valued = self.coverage.quantities_valued.saturating_add(1);
            if follower.is_some() {
                self.coverage.pair_quantities_valued = self.coverage.pair_quantities_valued
                    .saturating_add(1);
            }
            peak = peak.max(least);
            Self::record_upper_bound(&mut self.upper_bounds, order, high);

            let joint_open = high > least;
            if joint_open && let Some(support) = &mut decision.outcome_support {
                support.joint_states_open = true;
            }
            if least > 0.0 {
                if self.winner.as_ref().is_none_or(|winner| least > winner.least) {
                    self.winner = Some(SelectedCandidate {
                        order,
                        least,
                        high,
                        candidate,
                        desired,
                        forecast,
                        elapsed_seconds: elapsed.ok_or("joint candidate has no elapsed time")?,
                        joint_open,
                    });
                }
            } else if high > 0.0 {
                self.unresolved += 1;
                if self.nearest.is_none_or(|(known, ..)| least > known) {
                    self.nearest = Some((least, least, [0.0; 2]));
                }
            }
        }
        if valued_count > 0 {
            self.coverage.prices_valued = self.coverage.prices_valued.saturating_add(1);
        }
        self.all_values_certified &= row_certified;
        if valued_count == 0 || !peak.is_finite() {
            return Ok(None);
        }
        Ok(Some(RowSummary {
            peak,
            certified: row_certified,
        }))
    }

}

/// What a finished live search found, for its state labels (`live_status`).
struct StatusFacts {
    /// A legal candidate exceeded ε for its advantage and its increment.
    chosen: bool,
    /// The chosen candidate's local reads all had strict certificates.
    chosen_certified: bool,
    /// Every candidate value covered during the scan had strict certificates.
    all_values_certified: bool,
    ranking_unproven: bool,
    search_incomplete: bool,
    model_unidentified: bool,
    /// Candidates within ε of a possible positive advantage.
    unresolved: usize,
}

/// The six state labels of a live decision (R3 §11), each on its own
/// condition; a positive advantage can stand beside an unproven ranking and
/// an incomplete search.
/// - positive_economic_advantage: a candidate exceeds a certified ε. One
///   that exceeds an empirical ε is positive by that estimate only.
/// - numerical_unresolved: some candidate's sign is not known: within ε, or
///   on either side of an ε that is not certified.
/// - no_positive_edge: every candidate was covered, valued under an
///   identified model, and is not positive beyond a certified ε. It is
///   never reported where a sign rests on an estimate, the search is
///   incomplete or a law is missing.
fn live_status(facts: &StatusFacts) -> LiveStatus {
    let empirical = facts.chosen && !facts.chosen_certified;
    LiveStatus {
        positive_economic_advantage: facts.chosen && facts.chosen_certified,
        ranking_unproven: facts.ranking_unproven,
        search_incomplete: facts.search_incomplete,
        model_unidentified: facts.model_unidentified,
        numerical_unresolved: facts.unresolved > 0 || empirical,
        no_positive_edge: !facts.chosen
            && facts.all_values_certified
            && !facts.search_incomplete
            && !facts.model_unidentified
            && facts.unresolved == 0,
    }
}

/// [value, command] of `Search::errors`: the reads of V the two plans do
/// not share, and min(1, 2d) × the branch spread.
fn action_error(value: f64, spread: f64, discretization: f64) -> [f64; 2] {
    let mass = (2.0 * discretization).min(1.0);
    let command = if mass == 0.0 || spread == 0.0 {
        0.0
    } else if mass == 1.0 {
        spread
    } else {
        (mass * spread).next_up()
    };
    [value, command]
}

fn total_action_error([value, command]: [f64; 2]) -> f64 {
    if value == 0.0 || command == 0.0 {
        value + command
    } else {
        (value + command).next_up()
    }
}

/// Â − ε_num > 0 (R3 §11): an advantage orders a command only beyond the
/// bound on its computation error; within it the sign is not known and the
/// candidate is `numerical_unresolved`, never a proven zero.
fn exceeds_error(advantage: f64, error: f64) -> bool {
    advantage.is_finite() && error.is_finite() && advantage > error
}

/// Whether the published values reach every read of V a live decision at
/// `remaining` seconds left can make: its review, `review_seconds` (this
/// decision's own, ending by the publication's review end),
/// The publication covers them through its validity
/// (`InventoryPolicy::finite_horizon_values`); past it, at the end of that
/// validity, the decision is Unknown before any candidate is generated.
fn published_values_reach(
    values: &super::inventory::InventoryValues,
    remaining: f64,
    review_seconds: f64,
) -> Result<()> {
    let low = (remaining - review_seconds).max(0.0);
    if !values.covers_times(low, remaining) {
        return Err(format!(
            "Unknown: the published values reach [{:.3}, …] s left, the live reads need [{low:.3}, {remaining:.3}]: the publication's validity is ending",
            values.first_node()
        ));
    }
    Ok(())
}

/// Compare covered live actions with the legal Keep/Wait at this cut.
/// Working successors require a joint stop law through settlement or expiry.
///
/// Legal domain. Price rows come straight from the cut: the venue's passive
/// range and filters, the depth coverage, the own obligations, each side's
/// capacity from the reconciled margin, the mandate and the orders and
/// commands in flight (`ControlInputs`), and the requests every window
/// still admits. Quantities are the whole legal interval of a row within
/// the published value lattice; nothing is clipped to a size, spread or
/// share of capital.
///
/// Orders in flight. An order whose command is unresolved keeps its
/// obligation and is valued by the node of its command conditioned on the
/// time already in flight (`kernel::InventoryReview::command_nodes_at_age`):
/// a Post by its acceptance and answer, a Cancel by its confirmation, an
/// Amend by both generations. It is not the target of another command (the
/// venue's answer to the first decides which generation exists), and its
/// side takes no Post (one order per side). The other side is valued and
/// can be sent. Quantity that no order accounts for and protective
/// reduce-only fills leave the inventory of the cut within a support: every
/// inventory in it is valued.
///
/// Outcome supports. A Post rejection share ρ without a point law has an
/// interval support [ρ_lo, ρ_hi] (`fill::post_rejection_support`), and a
/// candidate's lower value holds at every ρ inside it, not only at its
/// ends: the minimum over couplings is convex in the marginals and can lie
/// inside (final design §17). A single new Post beside a fixed other side
/// is linear in its per-row acceptance masses, and those masses are one
/// linear program over every allocation whose total acceptance lies in
/// [1 − ρ_hi, 1 − ρ_lo] (`allocate_acceptance`), so its minimum is over the
/// whole support at once. Every other plan takes, per row, the Fréchet
/// acceptance interval over the whole support (`new_post_acceptance`) and
/// a bound linear in each side's marginal (`relaxed_row_bounds`), valid at
/// every marginal of that interval. Keep/Wait sends no Post and does not
/// depend on ρ (`Decision::outcome_support` records the support).
///
/// Order. Keep/Wait, then Cancel of each resting order, then the Posts of
/// each empty side (the side that reduces inventory first, each side from
/// the opposite touch outward), then amendments, then two-sided plans.
///
/// Scan legal quantity blocks against the same Keep/Wait baseline. Shared
/// opening Post cells support quantity reprojection and bounds on unread
/// suffixes. A block can be skipped when its entire support lies below the
/// incumbent. For a paired Post the other leg remains present throughout
/// that comparison. Book entry on each side still depends on its own
/// command outcome and clock.
#[allow(clippy::too_many_arguments)]
fn score_live_candidates(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    queue_law: Option<&kernel::QueueServiceLaw>,
    quota_values: &super::quota::QuotaValues,
    review_ns: u64,
    horizon: f64,
    working: &DesiredState,
    decision: &mut Decision,
    work: &mut dyn SolverWork,
    check_reachable: &dyn Fn(&DesiredState) -> Result<()>,
    quote_legal: &dyn Fn(&Plan, u64) -> Result<()>,
    revalue: Option<&Candidate>,
    history: Option<&std::sync::Mutex<SurfaceHistory>>,
) -> Result<()> {
    let started = std::time::Instant::now();
    let continuation = control.active_continuation();
    let boundary = &continuation.inventory_boundary;
    let values = control.inventory_values.as_ref();
    let constraints = &control.constraints;
    constraints.validate()?;
    let lots = inputs.inventory_lots;
    let lattice = *values.lots().first().ok_or("empty inventory lattice")?
        ..=*values.lots().last().ok_or("empty inventory lattice")?;
    let representative_potential_ticks = queue_law
        .filter(|law| {
            law.market_parameters_sha256 == model.market.parameters_sha256
                && Some(law.time.price_response_version_sha256.as_str())
                    == continuation.price_response_version_sha256()
        })
        .map(|law| law.time.representative_potential_ticks())
        .filter(|potential| potential.is_finite());
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        features: &inputs.features,
        touch: inputs.touch.clone(),
        horizon_seconds: horizon,
        money_per_lot_tick: inputs.money_per_lot_tick,
        mark_variation: continuation.mark_variation()?,
        price_response: continuation.price_response(),
        price_response_version_sha256: continuation.price_response_version_sha256(),
        representative_potential_ticks,
    };
    // The public first-arrival law of this cut, shared by every action.
    let review = {
        let mut held = history.and_then(|slot| slot.try_lock().ok());
        kernel::InventoryReview::live(
            &probe, continuation.operating_end_ns, review_ns,
            held.as_mut().map(|history| &mut history.condition), work,
        )?
    };
    let clock = super::fill::CommandClock::of(&model.execution);
    let rejection = clock.post_rejection();
    let review = &review;
    let price_running_risk = constraints.running_risk > 0.0;
    let mut joint_scorer = JointEconomicScorer::new(
        (*inputs).clone(),
        probe.clone(),
        review,
        values,
        boundary,
        continuation.terminal_exit.as_ref(),
        constraints,
        price_running_risk,
    )?;
    let resting: Vec<&OrderBelief> = inputs
        .orders
        .iter()
        .filter(|order| order.remaining_lots > 0 && !order.reduce_only)
        .collect();
    let protected_sides: Vec<i8> = inputs
        .orders
        .iter()
        .filter(|order| order.remaining_lots > 0 && order.reduce_only)
        .map(|order| order.side)
        .collect();
    // The largest own order this cut can hold: the support and the
    // exchange cap bound it only above the funded gross domain.
    let own_lots = model
        .support
        .maximum_order_lots
        .min(inputs.contract.limits.max_quantity / inputs.lot_atoms)
        .min(i64::from(continuation.maximum_gross_lots));
    let unallocated = inputs
        .unallocated
        .clone()
        .map_err(|reason| -> String { reason })?;
    let inventories = lots
        .checked_add(unallocated[0])
        .ok_or("inventory support overflow")?
        ..=lots
            .checked_add(unallocated[1])
            .ok_or("inventory support overflow")?;
    if !inventories
        .clone()
        .all(|inventory| lattice.contains(&inventory))
    {
        return Err(
            "Unknown: the support of the cut's inventory leaves the published value lattice".into(),
        );
    }
    let entry_queue = |side: i8, price: i64, op: CommandOperation, delayed: bool| -> Outcome<QueueRef> {
        let depth = others_depth_lots(inputs, side, price)
            .ok_or("Unknown: candidate price has no queue coverage")
            .coverage()?;
        let entry = review.entry_position(&clock, op, side, price, depth, delayed);
        Ok(entry.exact().map_or(QueueRef::Entry(entry), QueueRef::Back))
    };
    let slots = std::cell::Cell::new(0_u32);
    let slot = || {
        slots.set(slots.get() + 1);
        slots.get()
    };
    let generation = |order: ScanOrder, lots: i64, life: Life| Generation {
        slot: slot(),
        order,
        lots,
        life,
    };
    let mut occupied = [false; 2];
    let mut free = Vec::with_capacity(2);
    for order in &resting {
        if !matches!(order.side, -1 | 1) {
            return Err("working order has an invalid side".into());
        }
        let side = usize::from(order.side > 0);
        if occupied[side] {
            return Err("more than one working order on one side".into());
        }
        occupied[side] = true;
        if order.resting && !order.command_pending
            && !inputs.pending.iter().any(|command| command.order_id == order.order_id)
        {
            let ahead = order.queue_ahead.as_ref().map(|belief| belief.deepest())
                .or_else(|| others_depth_lots(inputs, order.side, order.price_ticks))
                .or(order.same_level_ahead_lots);
            if let Some(ahead) = ahead {
                free.push((*order, ScanOrder {
                    side: order.side,
                    price: order.price_ticks,
                    queue: QueueRef::Back(ahead),
                    age: 0.0,
                }));
            }
        }
    }
    for command in &inputs.pending {
        occupied[usize::from(command.side > 0)] = true;
    }
    let orders_in_flight = u32::try_from(inputs.pending.len())
        .map_err(|_| "pending command count overflow")?;

    // Value every inventory of the support: value need not be monotone or
    // convex in inventory. Each pass already spans the command support.
    let rejection_unknown = rejection.bound.is_some();
    let width = usize::try_from(inventories.end() - inventories.start() + 1)
        .map_err(|_| "inventory support overflow")?;
    reserve_solver_items::<i64>(work, width)?;
    let starting_inventories = inventories.clone().collect::<Vec<_>>();
    let starting_inventories = starting_inventories.as_slice();
    if rejection_unknown || width > 1 {
        decision.outcome_support = Some(OutcomeSupport {
            post_rejection: rejection_unknown
                .then_some([rejection.share.lower, rejection.share.upper]),
            post_rejection_bound: rejection.bound,
            inventory: (width > 1).then_some([*inventories.start(), *inventories.end()]),
            valuations: width as u32,
            joint_states_open: false,
        });
    }
    let baseline_is_wait = resting.is_empty() && inputs.pending.is_empty();
    let side = resting.first().map(|order| usize::from(order.side < 0));
    let mut baseline_forecast: Option<FillMoments> = None;
    let mut baseline_elapsed: Option<Interval> = None;
    for &inventory in starting_inventories {
        let (forecast, elapsed) = joint_scorer.baseline_summary(inventory, side, work)?;
        baseline_elapsed = Some(baseline_elapsed.map_or(elapsed, |held| held.hull(elapsed)));
        if let Some(moments) = forecast {
            baseline_forecast = Some(baseline_forecast.map_or(moments, |held| FillMoments {
                probability: held.probability.hull(moments.probability),
                lots: held.lots.hull(moments.lots),
                lots_squared: held.lots_squared.hull(moments.lots_squared),
            }));
        }
    }
    decision.evaluated[0].candidate.label_style = if baseline_is_wait {
        CandidateLabelStyle::Wait
    } else {
        CandidateLabelStyle::Keep
    };
    decision.evaluated[0].elapsed_seconds = baseline_elapsed.ok_or("joint baseline has no elapsed time")?;
    decision.evaluated[0].command_fill_forecast = baseline_forecast;
    let mut search = Search {
        joint: &mut joint_scorer,
        starting_inventories,
        step_error: 0.0,
        nearest: None,
        all_values_certified: true,
        unvalued: [0; 2],
        winner: None,
        rejected: RejectedCandidates::default(),
        candidate_order: 0,
        upper_bounds: [None, None],
        single_posts: [Vec::new(), Vec::new()],
        coverage: LiveScanCoverage {
            quantities_valued: 1,
            orders_in_flight,
            ..LiveScanCoverage::default()
        },
        unresolved: 0,
        slowest: std::time::Duration::ZERO,
        open: true,
    };
    // The final Diff may contain a two-sided Post. Reserve its complete
    // command storage before the search consumes its computation budget.
    reserve_live_candidate_storage(work, 2)?;

    // The quota cost of each kind of plan (`quota::QuotaValues::cost`) at each
    // inventory of the support, the same for every price and quantity of
    // the decision: (the plan's requests, its first command beyond the plan
    // without it). Read each inventory's published trajectory at current window counters and clocks.
    let mut quotas: [PlanQuota; 4] = [
        Ok(Vec::new()),
        Ok(Vec::new()),
        Ok(Vec::new()),
        Ok(Vec::new()),
    ];
    for inventory in inventories.clone() {
        let cost = |operation: CommandOperation, spent: u64, count: u64| -> Result<[f64; 2]> {
            let windows = inputs
                .request_windows
                .as_ref()
                .map_err(|reason| reason.to_string())?;
            quota_values.cost(inventory, windows, operation, spent, count)
        };
        let single = |operation: CommandOperation| -> Result<[[f64; 2]; 2]> {
            cost(operation, 0, 1).map(|value| [value, value])
        };
        let costs = [
            single(CommandOperation::Cancel),
            single(CommandOperation::Post),
            single(CommandOperation::Amend),
            cost(CommandOperation::Post, 0, 2)
                .and_then(|both| Ok([both, cost(CommandOperation::Post, 1, 1)?])),
        ];
        for (quota, cost) in quotas.iter_mut().zip(costs) {
            match (quota.as_mut(), cost) {
                (Ok(costs), Ok(cost)) => costs.push(cost),
                (Ok(_), Err(reason)) if solver_resource_exhausted(&reason) => return Err(reason),
                (Ok(_), Err(reason)) => *quota = Err(reason),
                (Err(_), _) => {}
            }
        }
    }
    let [cancel_quota, post_quota, amend_quota, pair_quota] = quotas;
    if let Some(candidate) = revalue {
        let held = |order_id: u64| {
            free.iter()
                .find(|(order, _)| order.order_id == order_id)
                .ok_or_else(|| -> String {
                    "Unknown: the revalued order does not rest free at the cut".into()
                })
        };
        let (operation, side) = match candidate.kind {
            CandidateKind::Keep => {
                decision.revaluation = Some(0.0);
                return Ok(());
            }
            CandidateKind::Cancel { order_id } => {
                let (order, _) = held(order_id)?;
                (CommandOperation::Cancel, usize::from(order.side < 0))
            }
            CandidateKind::Post { side, .. } =>
                (CommandOperation::Post, usize::from(side < 0)),
            CandidateKind::PostPair { first_side, .. } =>
                (CommandOperation::Post, usize::from(first_side < 0)),
            CandidateKind::Amend {
                order_id,
                ..
            } => {
                let (order, _) = held(order_id)?;
                (CommandOperation::Amend, usize::from(order.side < 0))
            }
        };
        let quota = match (operation, candidate.requests) {
            (CommandOperation::Cancel, 1) => &cancel_quota,
            (CommandOperation::Post, 1) => &post_quota,
            (CommandOperation::Post, 2) => &pair_quota,
            (CommandOperation::Amend, 1) => &amend_quota,
            _ => return Err("revaluation plan has an unsupported request count".into()),
        }
        .as_ref()
        .map_err(Clone::clone)?;
        if candidate.plan.commands.is_empty()
            || candidate.plan.commands.len() != candidate.requests as usize
        {
            return Err("revaluation plan does not match its request count".into());
        }
        candidate.plan.validate()?;
        if quota.len() != starting_inventories.len() {
            return Err("revaluation request quota does not cover the opening inventory support".into());
        }
        let mut least = f64::INFINITY;
        for (&inventory, quota_row) in starting_inventories.iter().zip(quota) {
            let request_cost = quota_row[0];
            let (difference, _, _) = search.joint.difference(
                &candidate.plan,
                candidate.requests,
                inventory,
                side,
                request_cost[1] > 0.0,
                work,
            )?;
            least = least.min(difference
                .sub(Interval::new(request_cost[0], request_cost[1])?)?.lower);
        }
        decision.revaluation = Some(least);
        return Ok(());
    }

    // Extra exposure a side may add within the published value lattice.
    let room = |side: i8| {
        if side > 0 {
            lattice
                .end()
                .saturating_sub(inputs.reachable_inventory_lots[1])
        } else {
            inputs.reachable_inventory_lots[0].saturating_sub(*lattice.start())
        }
    };
    let capacity = |side: i8| {
        if side > 0 {
            inputs.bid_lots
        } else {
            inputs.ask_lots
        }
    };
    let post_legal =
        |row: &PostRow, lots: i64| row.certified || row.legal(inputs, lots).unwrap_or(false);
    let command_id = inputs.next_command_id;
    let executable = |command: RowCommand,
                          quantity: i64,
                          follower: Option<Leg>,
                          work: &mut dyn SolverWork|
     -> Result<Option<CandidateValidation>> {
            let candidate = match command {
                RowCommand::Cancel { order_id } => {
                    let key = free.iter()
                        .find(|(order, _)| order.order_id == order_id)
                        .map(|(order, _)| OrderKey {
                            id: order.order_id,
                            generation: order.generation,
                        })
                        .ok_or("cancelled order left the cut")?;
                    Some(Candidate {
                        label_style: CandidateLabelStyle::Action,
                        kind: CandidateKind::Cancel { order_id },
                        plan: Plan {
                            commands: vec![Command {
                                id: command_id,
                                after_ack: Vec::new(),
                                action: Action::Cancel { key },
                            }],
                        },
                        risk_increasing: false,
                        requests: 1,
                    })
                }
                RowCommand::Post { row } => {
                    if !post_legal(&row, quantity) {
                        None
                    } else if let Some(second) = follower {
                        post_pair_candidate(
                            Leg {
                                side: row.side,
                                price: row.price,
                                lots: quantity,
                            },
                            second,
                            inputs.next_order_id,
                            command_id,
                        )
                    } else {
                        Some(post_candidate_unlabelled(
                            row.side,
                            row.price,
                            quantity,
                            inputs.next_order_id,
                            command_id,
                        ))
                    }
                }
                RowCommand::Amend {
                    order_id,
                    price,
                    price_atoms,
                    filled,
                    unchanged,
                } => {
                    let (order, _) = free.iter()
                        .find(|(order, _)| order.order_id == order_id)
                        .ok_or("amended order left the cut")?;
                    let total_lots = quantity + filled;
                    let legal = unchanged != Some(total_lots)
                        && total_lots
                            .checked_mul(inputs.lot_atoms)
                            .is_some_and(|atoms| {
                                inputs
                                    .contract
                                    .limits
                                    .check(price_atoms, atoms, false)
                                    .is_ok()
                            });
                    let key = OrderKey {
                        id: order.order_id,
                        generation: order.generation,
                    };
                    let new_generation = key
                        .generation
                        .checked_add(1)
                        .ok_or("order generation overflow")?;
                    legal.then(|| Candidate {
                        label_style: CandidateLabelStyle::Action,
                        kind: CandidateKind::Amend {
                            order_id,
                            price_ticks: price,
                            total_lots,
                        },
                        plan: Plan {
                            commands: vec![Command {
                                id: command_id,
                                after_ack: Vec::new(),
                                action: Action::Amend {
                                    key,
                                    new_generation,
                                    price,
                                    total_lots,
                                },
                            }],
                        },
                        risk_increasing: true,
                        requests: 1,
                    })
                }
            };
            let Some(candidate) = candidate else {
                return Ok(None);
            };
            let kind = candidate.kind.clone();
            let legal = working.propose(inputs, &candidate).and_then(|desired| {
                check_reachable(&desired)?;
                quote_legal(&candidate.plan, review_ns)?;
                if desired.plan_from(working, inputs, &candidate.plan)? != candidate.plan {
                    return Err("live command differs from its desired transition".into());
                }
                Ok(desired)
            });
            Ok(Some(match legal {
                Ok(desired) => Ok((candidate, desired)),
                Err(reason) => Err((kind, reason)),
            }))
        };
    // Cancel each free resting order (#407 K6/K7): one request; the order
    // rests and can fill at its queue until the cancel is effective, and
    // the queue continuation Keep holds for its remainder is lost.
    if inputs.cancel_allowed
        && inputs.request_headroom > 0
        && inputs.admitted(CommandOperation::Cancel) != Some(0)
    {
        for (order, scan_order) in free.iter() {
            let cancelling = generation(*scan_order, order.remaining_lots, Life::Cancelling);
            let order_id = order.order_id;
            search.value(
                ScanAction {
                    target: SideLaw::One(cancelling),
                    lots: order.remaining_lots..=order.remaining_lots,
                },
                RowCommand::Cancel { order_id },
                None,
                &cancel_quota,
                decision,
                &executable,
                work,
            )?;
        }
    }
    // Posts on each empty side, the side that reduces inventory first,
    // from the opposite touch outward. Paired Posts are evaluated as one
    // plan containing both executable commands at this cut.
    let first_side: i8 = if lots > 0 { -1 } else { 1 };
    // Preview/replay can run beside the live worker. Contention is a cold search.
    let mut held_history = history.and_then(|slot| slot.try_lock().ok());
    let preferred = held_history
        .as_ref()
        .map_or([[None; 2]; 3], |h| h.preferred);
    let leading = std::cell::Cell::new([[None::<(f64, i64)>; 2]; 3]);
    let floor = std::cell::Cell::new(0.0_f64); // Keep/Wait is always feasible here.
    let value_branch = std::cell::RefCell::new(|search: &mut Search<'_, '_>,
                        action: ScanAction,
                        command,
                        follower: Option<Leg>,
                        quota: &PlanQuota,
                        decision: &mut Decision,
                        work: &mut dyn SolverWork|
     -> Result<Option<RowSummary>> {
        let target = action
            .target
            .variable()
            .ok_or("variable quote row has no target")?;
        let (side, price) = (target.order.side, target.order.price);
        let i = usize::from(side > 0);
        let kind = if follower.is_some() {
            2
        } else {
            usize::from(matches!(command, RowCommand::Amend { .. }))
        };
        let Some(result) = search.value(
            action,
            command,
            follower,
            quota,
            decision,
            &executable,
            work,
        )? else {
            return Ok(None);
        };
        let best = result.peak;
        let mut leaders = leading.get();
        if best.is_finite() && leaders[kind][i].is_none_or(|(value, _)| best > value) {
            leaders[kind][i] = Some((best, price));
            leading.set(leaders);
        }
        if result.certified {
            if let Some(winner) = &search.winner {
                let lower = winner.least;
                if lower > floor.get() {
                    floor.set(lower);
                }
            }
        }
        Ok(Some(result))
    });
    let scan_posts = |side: i8,
                      follower: Option<Leg>,
                      search: &mut Search<'_, '_>,
                      decision: &mut Decision,
                      work: &mut dyn SolverWork|
     -> Result<()> {
        let room = room(side).min(own_lots);
        let variable_slot = slot();
        let post = usize::from(side > 0);
        let preferred_price = preferred[if follower.is_some() { 2 } else { 0 }][post];
        let visited = visit_post_rows(
            inputs,
            side,
            true,
            true,
            preferred_price,
            work,
            &mut |row, work| {
                let maximum = row.max_lots.min(room);
                let support_capped = capacity(side).is_some_and(|capacity| {
                    capacity.min(inputs.contract.limits.max_quantity / inputs.lot_atoms) > maximum
                });
                if follower.is_none() {
                    search.coverage.posts[post].prices =
                        search.coverage.posts[post].prices.saturating_add(1);
                    if support_capped {
                        search.coverage.prices_support_capped =
                            search.coverage.prices_support_capped.saturating_add(1);
                    }
                    if maximum < row.minimum {
                        search.coverage.prices_uncovered =
                            search.coverage.prices_uncovered.saturating_add(1);
                        search.coverage.posts[post].uncovered =
                            search.coverage.posts[post].uncovered.saturating_add(1);
                        return Ok(true);
                    }
                } else if maximum < row.minimum {
                    return Ok(true);
                }
                if !search.open {
                    search.coverage.prices_uncovered = search
                        .coverage
                        .prices_uncovered
                        .saturating_add(u32::from(follower.is_none()));
                    search.coverage.posts[post].uncovered = search.coverage.posts[post]
                        .uncovered
                        .saturating_add(u32::from(follower.is_none()));
                    return Ok(false);
                }
                let price = row.price;
                let queue = match entry_queue(side, price, CommandOperation::Post, false) {
                    Ok(queue) => queue,
                    Err(reason) => {
                        if matches!(reason.cause, Cause::Model) {
                            search.unvalued[0] += 1;
                            search.coverage.prices_unknown += u32::from(follower.is_none());
                        } else {
                            search.coverage.prices_uncovered += u32::from(follower.is_none());
                            search.coverage.posts[post].uncovered += u32::from(follower.is_none());
                        }
                        let code = reason.cause.into();
                        let detail = reason.reason;
                        decision.push_omission(|| {
                            Omission::text(
                                OmissionSubject::PostPrice {
                                    side,
                                    price_ticks: price,
                                },
                                code,
                                detail,
                            )
                        });
                        return Ok(true);
                    }
                };
                let target = Generation {
                    slot: variable_slot,
                    order: ScanOrder {
                        side,
                        price,
                        queue,
                        age: 0.0,
                    },
                    lots: maximum,
                    life: Life::Posted,
                };
                let (valued, uncovered) = (
                    search.coverage.prices_valued,
                    search.coverage.prices_uncovered,
                );
                value_branch.borrow_mut()(
                    search,
                    ScanAction {
                        target: SideLaw::One(target),
                        lots: row.minimum..=maximum,
                    },
                    RowCommand::Post { row },
                    follower,
                    if follower.is_some() {
                        &pair_quota
                    } else {
                        &post_quota
                    },
                    decision,
                    work,
                )?;
                if follower.is_none() {
                    search.coverage.posts[post].valued = search.coverage.posts[post]
                        .valued
                        .saturating_add(search.coverage.prices_valued - valued);
                    search.coverage.posts[post].uncovered = search.coverage.posts[post]
                        .uncovered
                        .saturating_add(search.coverage.prices_uncovered - uncovered);
                }
                Ok(search.open)
            },
        )?;
        if visited.budget_ended {
            search.open = false;
            search.coverage.budget_ended = true;
            decision.push_omission(|| {
                Omission::text(
                    OmissionSubject::PostSide { side },
                    OmissionCode::SearchBudgetEnded,
                    "the decision budget ended during price enumeration",
                )
            });
        }
        if follower.is_none() {
            // Covered prices whose venue minimum exceeds the side's capacity.
            search.coverage.depth_incomplete |=
                !visited.complete && !visited.budget_ended && search.open;
            search.coverage.prices_without_quantity = search
                .coverage
                .prices_without_quantity
                .saturating_add(visited.without_quantity);
            search.coverage.posts[post].prices = search.coverage.posts[post]
                .prices
                .saturating_add(visited.without_quantity);
            search.coverage.posts[post].no_legal_quantity = search.coverage.posts[post]
                .no_legal_quantity
                .saturating_add(visited.without_quantity);
            search.coverage.prices_uncovered = search
                .coverage
                .prices_uncovered
                .saturating_add(visited.uncovered);
            search.coverage.posts[post].prices = search.coverage.posts[post]
                .prices
                .saturating_add(visited.uncovered);
            search.coverage.posts[post].uncovered = search.coverage.posts[post]
                .uncovered
                .saturating_add(visited.uncovered);
        }
        Ok(())
    };
    for side in [first_side, -first_side] {
        if !occupied[usize::from(side > 0)] && !protected_sides.contains(&side) {
            scan_posts(side, None, &mut search, decision, work)?;
        }
    }
    // Each amendment introduces a new generation at the back of its level.
    for (order, scan_order) in free.iter() {
        let passive = passive_price_ticks(inputs, order.side);
        let (true, Some(_), true) = (
            inputs.amend_allowed,
            capacity(order.side),
            inputs.request_headroom > 0 && inputs.admitted(CommandOperation::Amend) != Some(0),
        ) else {
            continue;
        };
        let Some(covered) = covered_price_ticks(inputs, order.side, &passive) else {
            search.coverage.depth_incomplete |= !passive.is_empty();
            continue;
        };
        search.coverage.depth_incomplete |= !passive.is_empty() && covered != passive;
        let old = generation(*scan_order, order.remaining_lots, Life::AmendInFlight);
        let other = SideLaw::Empty;
        let variable_slot = slot();
        let minimum_total = order
            .filled_lots
            .checked_add(1)
            .ok_or("amend total overflow")?;
        let total = order
            .filled_lots
            .checked_add(order.remaining_lots)
            .ok_or("amend total overflow")?;
        let maximum_total = own_lots.min(total.saturating_add(room(order.side)));
        let range = covered;
        let mut remaining = i128::from(*range.end()) - i128::from(*range.start()) + 1;
        for price in price_order(
            range,
            order.side > 0,
            [
                Some(order.price_ticks),
                preferred[1][usize::from(order.side > 0)],
            ],
        ) {
            if search.open {
                if let Err(reason) = work.charge(1) {
                    if !solver_resource_exhausted(&reason) {
                        return Err(reason);
                    }
                    search.open = false;
                    search.coverage.budget_ended = true;
                    decision.push_omission(|| {
                        Omission::text(
                            OmissionSubject::AmendOrder {
                                order_id: order.order_id,
                            },
                            OmissionCode::SearchBudgetEnded,
                            reason,
                        )
                    });
                }
            }
            if !search.open {
                let unvisited = u32::try_from(remaining).unwrap_or(u32::MAX);
                search.coverage.prices_uncovered =
                    search.coverage.prices_uncovered.saturating_add(unvisited);
                break;
            }
            remaining -= 1;
            let price_atoms = price
                .checked_mul(inputs.tick_atoms)
                .ok_or("amend price overflow")?;
            let minimum = inputs
                .contract
                .minimum_post_lots(price_atoms)?
                .max(minimum_total);
            // Counted, never silent: no legal total at this price (the
            // venue minimum above the room and the largest order), or no
            // queue coverage to value the new generation from.
            if maximum_total < minimum {
                search.coverage.prices_without_quantity =
                    search.coverage.prices_without_quantity.saturating_add(1);
                continue;
            }
            let queue = match entry_queue(order.side, price, CommandOperation::Amend, false) {
                Ok(queue) => queue,
                Err(reason) => {
                    if matches!(reason.cause, Cause::Model) {
                        search.unvalued[0] += 1;
                        search.coverage.prices_unknown += 1;
                    } else {
                        search.coverage.prices_uncovered += 1;
                    }
                    let code = reason.cause.into();
                    let detail = reason.reason;
                    decision.push_omission(|| {
                        Omission::text(
                            OmissionSubject::AmendPrice {
                                order_id: order.order_id,
                                price_ticks: price,
                            },
                            code,
                            detail,
                        )
                    });
                    continue;
                }
            };
            let new = Generation {
                slot: variable_slot,
                order: ScanOrder {
                    side: order.side,
                    price,
                    queue,
                    age: 0.0,
                },
                lots: maximum_total - order.filled_lots,
                life: Life::Amended,
            };
            let order_id = order.order_id;
            value_branch.borrow_mut()(
                &mut search,
                ScanAction {
                    target: SideLaw::Amend { new, old },
                    lots: minimum - order.filled_lots..=maximum_total - order.filled_lots,
                },
                RowCommand::Amend {
                    order_id,
                    price,
                    price_atoms,
                    filled: order.filled_lots,
                    unchanged: (price == order.price_ticks).then_some(total),
                },
                None,
                &amend_quota,
                decision,
                work,
            )?;
        }
    }
    // Two-sided plans send both Posts from this cut and value their joint
    // command, inventory, capital and stopping-time outcomes together.
    let joint_post_search_open = resting.is_empty()
        && protected_sides.is_empty()
        && inputs.pending.is_empty()
        && inputs.request_headroom >= 2
        && inputs
            .admitted(CommandOperation::Post)
            .is_none_or(|admitted| admitted >= 2)
        && [-1_i8, 1].into_iter().all(|side| capacity(side).is_some());
    if joint_post_search_open {
        let follower_index = usize::from((-first_side) > 0);
        let follower_count = search.single_posts[follower_index].len();
        for index in 0..follower_count {
            if !search.open {
                break;
            }
            let follower = search.single_posts[follower_index][index];
            scan_posts(first_side, Some(follower), &mut search, decision, work)?;
        }
    }
    if let Some(h) = held_history.as_mut() {
        h.preferred = leading
            .get()
            .map(|sides| sides.map(|leader| leader.map(|(_, price)| price)));
    }
    drop(held_history);
    // The winner is the admissible single- or two-sided plan with the largest
    // certified advantage lower bound over Keep/Wait. Without a positive
    // lower bound the baseline stays.
    let rejected_count = search.rejected.count();
    let Search {
        winner: mut chosen,
        rejected,
        upper_bounds,
        mut coverage,
        unresolved,
        all_values_certified,
        unvalued,
        ..
    } = search;
    decision.count_omissions(rejected_count);
    for rejected in rejected.into_sorted() {
        let precedes_winner = chosen.as_ref().is_none_or(|winner| {
            rejected.advantage > winner.least
                || (rejected.advantage == winner.least && rejected.order < winner.order)
        });
        if precedes_winner {
            decision.push_omission_record(|| {
                Omission::text(
                    OmissionSubject::Candidate(rejected.kind),
                    OmissionCode::CandidateRejected,
                    rejected.reason,
                )
            });
        }
    }
    if let Some(winner) = &mut chosen {
        decision.advantage = Some(AdvantageBound {
            lower_bound: winner.least,
            upper_bound: winner.high,
        });
    }
    if coverage.cross_class_skipped > 0 {
        let share = coverage.cross_class_skipped as f64 / coverage.quantities_valued.max(1) as f64;
        decision.push_omission(|| {
            Omission::text(
                OmissionSubject::CrossClass,
                OmissionCode::CrossClass,
                format!(
                    "{} of {} candidate quantities ({:.1} %) read a value difference across closed classes far from every boundary and were left out",
                    coverage.cross_class_skipped,
                    coverage.quantities_valued,
                    share * 100.0
                ),
            )
        });
    }
    if unresolved > 0 {
        decision.push_omission(|| Omission::text(
            OmissionSubject::NumericalUnresolved,
            OmissionCode::NumericalUnresolved,
            format!("{unresolved} candidate quantities have joint advantage intervals spanning zero"),
        ));
    }
    // The state labels (R3 §11).
    let search_incomplete = coverage.budget_ended
        || coverage.depth_incomplete
        || coverage.prices_uncovered > 0
        || coverage.prices_support_capped > 0
        || coverage
            .pair_quantities_valued
            .saturating_add(coverage.pair_quantities_pruned)
            .saturating_add(coverage.pair_quantities_inadmissible)
            < coverage.pair_quantities_domain;
    // A row left out for want of a law, or a difference across closed
    // classes, is the model's; one whose arithmetic failed is a sign the
    // computation did not fix; one a published table does not reach is
    // counted with the uncovered rows above.
    let model_unidentified = unvalued[0] > 0 || coverage.cross_class_skipped > 0;
    let unresolved = unresolved + unvalued[1] as usize;
    let ranking_unproven = search_incomplete
        || !all_values_certified
        || model_unidentified
        || chosen.as_ref().is_some_and(|winner| {
            let competitor_upper = upper_bounds.iter().flatten()
                .find(|bound| bound.order != winner.order)
                .map_or(f64::NEG_INFINITY, |bound| bound.value);
            competitor_upper >= winner.least
        });
    let facts = StatusFacts {
        chosen: chosen.is_some(),
        chosen_certified: chosen.is_some() && all_values_certified,
        all_values_certified,
        ranking_unproven,
        search_incomplete,
        model_unidentified,
        unresolved,
    };
    let status = live_status(&facts);
    decision.live_status = Some(status);
    coverage.elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    decision.evaluated_count = Some(usize::try_from(coverage.quantities_valued).unwrap_or(usize::MAX));
    decision.live_scan = Some(coverage);

    let Some(winner) = chosen else {
        return Ok(());
    };
    // An advantage range from joint command states left open, without any
    // outcome support: recorded as such.
    if winner.joint_open {
        let support = decision.outcome_support.get_or_insert(OutcomeSupport {
            post_rejection: None,
            post_rejection_bound: None,
            inventory: None,
            valuations: width as u32,
            joint_states_open: false,
        });
        support.joint_states_open = true;
    }
    decision.economic_qualification = EconomicQualification::PositiveEstimatedAdvantage;
    decision.choice = Choice::Candidate(decision.evaluated.len());
    decision.evaluated.push(Evaluated {
        candidate: winner.candidate,
        score: Interval::new(winner.least, winner.high)?,
        elapsed_seconds: winner.elapsed_seconds,
        rows: 0,
        command_fill_forecast: Some(winner.forecast),
        forecast_label: None,
    });
    decision.desired_state = Some(winner.desired);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::fill::conditional_share_parts;
    use super::{
        Baseline, Cause, Caused, Fold, JointTable, Marginals, QuantityRows, RemainderLot, Shifted, StatusFacts,
        action_error, allocate_acceptance, centered_branch, couplings, exceeds_error, live_status, reach_ends,
        relaxed_row_bounds, row_ranges, solver_resource_exhausted,
    };

    #[test]
    fn a_post_action_error_uses_the_same_feasible_acceptance_mass() {
        let mut errors = [(0.1, 0.1, 0.5), (0.8, 0.8, 0.5)];
        let mut work = usize::MAX;
        let error = allocate_acceptance(&mut errors, [0.25, 0.75], true, &mut work).unwrap();
        assert!((error - 0.425).abs() <= 1e-15, "{error}");

        let mut point_errors = [(0.1, 0.1, 0.5), (0.8, 0.8, 0.5)];
        let point = allocate_acceptance(&mut point_errors, [0.5, 0.5], true, &mut work).unwrap();
        assert!((point - 0.4).abs() <= 1e-15, "{point}");
    }

    #[test]
    fn confirmed_post_mass_cannot_return_to_pending_entry() {
        use super::{Generation, Interval, Life, QueueRef, ScanOrder};
        let order = ScanOrder {
            side: 1,
            price: 10,
            queue: QueueRef::Back(2),
            age: 1.0,
        };
        let post = Generation {
            slot: 1,
            order,
            lots: 3,
            life: Life::Posted,
        };
        let support = Marginals::post(post, Interval::point(0.75), 0.5);
        let probabilities: Vec<_> = support
            .as_slice()
            .iter()
            .map(|states| states.map(|state| state.0))
            .collect();
        assert_eq!(probabilities, [[0.5, 0.25, 0.25], [0.75, 0.0, 0.25]]);
        let applied = Marginals::post(post, Interval::point(1.0), 1.0);
        assert_eq!(applied.as_slice().len(), 1);
        assert_eq!(applied.as_slice()[0].map(|state| state.0), [1.0, 0.0, 0.0]);
    }

    /// R3 §4/K2: a share of the conditional law (F(t) − F(a))/S(a) read
    /// from an estimate within D of the truth is within 2D/s_min, s_min =
    /// Ŝ(a) − D, for every clock the estimate allows. The bound for two
    /// successive perturbations follows by the triangle inequality.
    #[test]
    fn a_conditional_share_stays_within_its_error() {
        for (answered, thinning, resolution) in [
            (0.0, 0.01, 0.0),
            (0.3, 0.015625, 0.0),
            (0.3, 0.0, 0.015625),
            (0.3, 0.01, 0.005625),
            (0.9, 0.01, 0.005625),
            (0.98, 0.015625, 0.0),
            (0.5, 0.0, 0.0),
        ] {
            let d = thinning + resolution;
            let survival = 1.0 - answered;
            let parts = conditional_share_parts(survival, thinning, resolution);
            assert!(parts.iter().all(|part| (0.0..=1.0).contains(part)));
            assert_eq!(
                parts[0],
                conditional_share_parts(survival, thinning, 0.0)[0]
            );
            if survival - d <= 0.0 {
                assert_eq!(parts[1], f64::from(u8::from(resolution > 0.0)));
                continue;
            }
            // A law without one source of error has none of its part.
            assert_eq!(parts[0] == 0.0, thinning == 0.0);
            assert_eq!(parts[1] == 0.0, resolution == 0.0);
            let bound = (parts[0] + parts[1]).min(1.0);
            // Every true (F(a), F(t)) within d of the estimate, monotone.
            for step in 0..=20 {
                let later = answered + (1.0 - answered) * step as f64 / 20.0;
                let estimate = (later - answered) / (1.0 - answered);
                for before in [-d, 0.0, d] {
                    for after in [-d, 0.0, d] {
                        let (true_before, true_later) = (answered + before, later + after);
                        if !(0.0 <= true_before && true_before <= true_later && true_later <= 1.0) {
                            continue;
                        }
                        let truth = (true_later - true_before) / (1.0 - true_before);
                        assert!(
                            (truth - estimate).abs() <= bound + 1e-12,
                            "{answered} {d} {later}: {truth} {estimate} {bound}"
                        );
                    }
                }
            }
        }
        assert_eq!(conditional_share_parts(0.01, 0.02, 0.0), [1.0, 0.0]);
        assert_eq!(conditional_share_parts(0.01, 0.0, 0.02), [0.0, 1.0]);
        assert_eq!(conditional_share_parts(0.8, f64::NAN, 0.0), [1.0, 0.0]);
        assert_eq!(conditional_share_parts(0.8, 0.0, f64::NAN), [0.0, 1.0]);
    }

    /// A failure keeps the cause stated where it arose (R3 §11): a charge
    /// the budget refused is the budget's and any other failure of it the
    /// arithmetic's, a law computed on the budget is the budget's or the
    /// law's, and the reason reaches a caller that only reports it.
    #[test]
    fn a_failure_keeps_its_cause() {
        let exhausted = "inventory solver budget exhausted";
        assert!(solver_resource_exhausted(exhausted));
        let failed = |reason: &str| -> crate::Result<()> { Err(reason.into()) };
        assert_eq!(failed(exhausted).spent().unwrap_err().cause, Cause::Budget);
        assert_eq!(
            failed("quantity overflow").spent().unwrap_err().cause,
            Cause::Numerical
        );
        assert_eq!(failed(exhausted).lawful().unwrap_err().cause, Cause::Budget);
        assert_eq!(
            failed("Unknown: no answer law").lawful().unwrap_err().cause,
            Cause::Model
        );
        assert_eq!(failed("x").model().unwrap_err().cause, Cause::Model);
        assert_eq!(failed("x").coverage().unwrap_err().cause, Cause::Coverage);
        assert_eq!(failed("x").numerical().unwrap_err().cause, Cause::Numerical);
        let reported: crate::Result<()> = (|| Ok(failed("past the held table").coverage()?))();
        assert_eq!(reported.unwrap_err(), "past the held table");
    }

    /// R3 §11: the six labels each on its own condition. A winner beyond
    /// an empirical ε is not a positive economic advantage and orders
    /// nothing; neither sign of an uncertified ε is reported as no edge; a
    /// certified winner stands beside an unproven ranking and an incomplete
    /// search.
    #[test]
    fn the_live_labels_follow_the_certificate() {
        let facts = |chosen: bool, certified: bool| StatusFacts {
            chosen,
            chosen_certified: certified,
            all_values_certified: certified,
            ranking_unproven: false,
            search_incomplete: false,
            model_unidentified: false,
            unresolved: 0,
        };
        let empirical = live_status(&facts(true, false));
        assert!(
            !empirical.positive_economic_advantage
                && empirical.numerical_unresolved
                && !empirical.no_positive_edge
        );
        let certified = live_status(&StatusFacts {
            ranking_unproven: true,
            search_incomplete: true,
            ..facts(true, true)
        });
        assert!(
            certified.positive_economic_advantage
                && certified.ranking_unproven
                && certified.search_incomplete
        );
        assert!(!certified.numerical_unresolved && !certified.no_positive_edge);
        let none = live_status(&facts(false, true));
        assert!(none.no_positive_edge && !none.numerical_unresolved);
        assert!(!live_status(&facts(false, false)).no_positive_edge);
        for blocked in [
            StatusFacts {
                unresolved: 1,
                ..facts(false, true)
            },
            StatusFacts {
                search_incomplete: true,
                ..facts(false, true)
            },
            StatusFacts {
                model_unidentified: true,
                ..facts(false, true)
            },
        ] {
            let status = live_status(&blocked);
            assert!(!status.no_positive_edge && !status.positive_economic_advantage);
            assert_eq!(status.numerical_unresolved, blocked.unresolved > 0);
            assert_eq!(status.model_unidentified, blocked.model_unidentified);
        }
    }

    fn law(fills: &[f64]) -> std::rc::Rc<Vec<RemainderLot>> {
        std::rc::Rc::new(
            fills
                .iter()
                .map(|&fill| RemainderLot {
                    fill,
                    ..RemainderLot::default()
                })
                .collect(),
        )
    }

    fn one_quantity_rows(values: impl IntoIterator<Item = f64>) -> QuantityRows {
        QuantityRows { values: values.into_iter().collect(), width: 1 }
    }

    /// "最小数学关闭证据" (#407 C): a bid and an ask of one lot each, each
    /// filled later with probability 1/2, from q = 0 under V(n) = −n². The
    /// value E[V(F_b − F_a)] = −E[(F_b − F_a)²] is −1, −1/2 and 0 under the
    /// antitone, independent and comonotone couplings. Its marginal terms
    /// are −1/2 − 1/2 and its two-sided term P(both) κ with κ = 2: the
    /// range is exactly [−1, 0], and the product of the marginals (−1/2) is
    /// one point inside it, not the value.
    #[test]
    fn two_sided_rows_span_every_coupling_of_bernoulli_fills() {
        let value = |n: i64| -(n * n) as f64;
        let kappa = |n: i64| 2.0 * value(n) - value(n - 1) - value(n + 1);
        let marginal = 0.5 * (value(1) - value(0)) + 0.5 * (value(-1) - value(0));
        let mut work = usize::MAX;
        let table =
            JointTable::build(&law(&[0.5]), 1, 1, |_, _| Ok((kappa(0), 2.0)), &mut work).unwrap();
        let [low, high, error] = table.bounds(1, 0.5).unwrap();
        assert_eq!(
            [value(0) + marginal + low, value(0) + marginal + high, error],
            [-1.0, 0.0, 1.0]
        );
        let independent = value(0) + marginal + 0.25 * kappa(0);
        assert!(
            value(0) + marginal + low < independent && independent < value(0) + marginal + high
        );
    }

    /// Two lots a side, every joint law of K_t, K_o ∈ {0, 1, 2} with their
    /// marginals (the vertices of the transportation polytope): the summed
    /// lot rows are the exact extremes when κ keeps one sign and enclose
    /// them when it does not.
    #[test]
    fn two_sided_rows_are_the_coupling_extremes_under_one_curvature_sign() {
        let (target, other) = ([0.7, 0.25], [0.6, 0.45]);
        let tails = |tails: [f64; 2]| [1.0 - tails[0], tails[0] - tails[1], tails[1]];
        let mut vertices = Vec::new();
        let mut work = usize::MAX;
        couplings(tails(target), tails(other), &mut vertices, &mut work).unwrap();
        for kappas in [
            [[1.0, 0.5], [2.0, 0.25]],
            [[-1.0, -0.5], [-2.0, -0.25]],
            [[1.0, -0.5], [-2.0, 0.25]],
        ] {
            let cost = |x: usize, y: usize| -> f64 {
                (0..x)
                    .flat_map(|i| (0..y).map(move |j| (i, j)))
                    .map(|(i, j)| kappas[i][j])
                    .sum()
            };
            let values: Vec<f64> = vertices
                .iter()
                .map(|coupling| {
                    (0..9)
                        .map(|cell| coupling[cell] * cost(cell / 3, cell % 3))
                        .sum()
                })
                .collect();
            let exact = [
                values.iter().copied().fold(f64::INFINITY, f64::min),
                values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            ];
            let table = JointTable::build(
                &law(&other),
                2,
                2,
                |i, j| Ok((kappas[i - 1][j - 1], 0.0)),
                &mut work,
            )
            .unwrap();
            let mut bounds = [0.0; 2];
            for (i, &a) in target.iter().enumerate() {
                let [low, high, _] = table.bounds(i + 1, a).unwrap();
                bounds[0] += low;
                bounds[1] += high;
            }
            let one_sign = kappas.iter().flatten().all(|&k| k >= 0.0)
                || kappas.iter().flatten().all(|&k| k <= 0.0);
            if one_sign {
                assert!(
                    (bounds[0] - exact[0]).abs() < 1e-12 && (bounds[1] - exact[1]).abs() < 1e-12,
                    "{bounds:?} {exact:?}"
                );
            } else {
                assert!(
                    bounds[0] <= exact[0] + 1e-12 && exact[1] <= bounds[1] + 1e-12,
                    "{bounds:?} {exact:?}"
                );
                assert!(
                    bounds[0] < exact[0] - 1e-9 || exact[1] < bounds[1] - 1e-9,
                    "{bounds:?} {exact:?}"
                );
            }
        }
    }

    /// The prefix table reads the same sums as taking each lot pair's own
    /// Fréchet end (#409: the table is an equivalent computation): a law
    /// that is not monotone and has lots that never fill, κ of both signs,
    /// every target tail from 0 to 1.
    #[test]
    fn the_joint_table_equals_the_lot_by_lot_frechet_sum() {
        let other = [0.31, 0.0, 0.92, 0.5, 0.5, 0.07, 1.0, 0.0, 0.64];
        let kappa = |i: usize, j: usize| ((i * 7 + j * 13) % 11) as f64 - 4.5;
        let error = |i: usize, j: usize| 0.25 + ((i + 3 * j) % 5) as f64;
        let mut work = usize::MAX;
        let table = JointTable::build(
            &law(&other),
            other.len(),
            6,
            |i, j| Ok((kappa(i, j), error(i, j))),
            &mut work,
        )
        .unwrap();
        for i in 1..=6 {
            for step in 0..=40 {
                let a = step as f64 / 40.0;
                let mut direct = [0.0; 3];
                for (offset, &b) in other.iter().enumerate() {
                    let (low, high) = ((a + b - 1.0).max(0.0), a.min(b));
                    let kappa = kappa(i, offset + 1);
                    direct[0] += if kappa >= 0.0 { low } else { high } * kappa;
                    direct[1] += if kappa >= 0.0 { high } else { low } * kappa;
                    direct[2] += high * error(i, offset + 1);
                }
                let bounds = table.bounds(i, a).unwrap();
                for (bound, direct) in bounds.iter().zip(direct) {
                    assert!(
                        (bound - direct).abs() < 1e-12,
                        "lot {i}, a {a}: {bounds:?} {direct}"
                    );
                }
            }
        }
    }

    /// "最小数学关闭证据" (#407 C), the same θ: the other side's order is
    /// in the book with an unknown share θ ∈ [0, 1], J_0 = θ without the
    /// target and J_a = θ + 0.02 with it. Ranged under one θ, the
    /// difference is +0.02 at every θ; min J_a − max J_0 is −0.98, a
    /// relaxation whose slack is the baseline's whole width.
    #[test]
    fn a_candidate_and_its_baseline_share_one_theta() {
        let alone = [1.0, 0.0, 0.0];
        let cells = |value: &dyn Fn(usize) -> f64| one_quantity_rows((0..9).map(value));
        let with = cells(&|cell| alone[cell % 3] + 0.02);
        let relative = cells(&|cell| alone[cell % 3] + 0.02 - alone[cell % 3]);
        let baseline = cells(&|cell| alone[cell % 3]);
        let exact = cells(&|_| 0.0);
        let present = Marginals::one([(1.0, None), (0.0, None), (0.0, None)]);
        let share = |theta: f64| [(theta, None), (0.0, None), (1.0 - theta, None)];
        let mut other = Marginals::one(share(0.0));
        other.states[1] = share(1.0);
        other.count = 2;
        let (mut vertices, mut work) = (Vec::new(), usize::MAX);
        let mut range = |cells: &QuantityRows| {
            let mut extremes = one_quantity_rows([0.0; 3]);
            let mut state_bounds = one_quantity_rows([0.0; 9]);
            let mut side_bounds = one_quantity_rows([0.0; 3]);
            row_ranges(
                [cells, cells, &exact],
                1,
                [true, false, false],
                [true, false, true],
                &present,
                &other,
                &mut vertices,
                &mut extremes,
                &mut state_bounds,
                &mut side_bounds,
                &mut work,
            )
            .unwrap();
            [extremes[0][0], extremes[1][0]]
        };
        let (with, relative, baseline) = (range(&with), range(&relative), range(&baseline));
        assert!(
            (relative[0] - 0.02).abs() < 1e-15 && (relative[1] - 0.02).abs() < 1e-15,
            "{relative:?}"
        );
        assert_eq!(baseline, [0.0, 1.0]);
        let relaxed = with[0] - baseline[1];
        assert!((relaxed + 0.98).abs() < 1e-15, "{relaxed}");
        // The slack of the relaxation is at most the baseline's width.
        assert!(relative[0] - relaxed <= baseline[1] - baseline[0] + 1e-15);
    }

    /// "最小数学关闭证据" (#407 B): a common level B of both plans' values
    /// cancels in the action difference the scan forms (`relative_cells`,
    /// then `row_ranges` under one θ of the other side's state): B + 0.030
    /// against B + 0.010 is +0.020 at B = 0, 49.68 and 10⁶ alike, signed
    /// with ε = 0.005 and unresolved with ε = 0.025; a cell without the
    /// target is the baseline itself.
    #[test]
    fn a_common_level_cancels_in_the_action_difference() {
        let present = Marginals::one([(1.0, None), (0.0, None), (0.0, None)]);
        let share = |theta: f64| [(theta, None), (0.0, None), (1.0 - theta, None)];
        let mut other = Marginals::one(share(0.0));
        other.states[1] = share(1.0);
        other.count = 2;
        let (mut vertices, mut work) = (Vec::new(), usize::MAX);
        for level in [0.0, 49.68, 1e6, 1e30] {
            let low = one_quantity_rows([centered_branch(0.030, level, [level, 0.010], 1); 9]);
            let change = one_quantity_rows([0.004; 9]);
            let mut extremes = one_quantity_rows([0.0; 3]);
            let mut state_bounds = one_quantity_rows([0.0; 9]);
            let mut side_bounds = one_quantity_rows([0.0; 3]);
            row_ranges(
                [&low, &low, &change],
                1,
                [true, false, false],
                [true, false, true],
                &present,
                &other,
                &mut vertices,
                &mut extremes,
                &mut state_bounds,
                &mut side_bounds,
                &mut work,
            )
            .unwrap();
            let [least, greatest, value] = [extremes[0][0], extremes[1][0], extremes[2][0]];
            assert!(
                (least - 0.020).abs() < 1e-9 && least == greatest,
                "{level}: {least} {greatest}"
            );
            assert_eq!(value, 0.004);
            let error = |value: f64| action_error(value, 0.5, 0.001).iter().sum::<f64>();
            assert!(exceeds_error(least, error(value)), "{level}");
            assert!(!exceeds_error(least, error(value + 0.020)), "{level}");
        }
        // 2d × spread, and never more than the whole spread.
        assert_eq!(action_error(0.004, 0.5, 0.01), [0.004, 0.01_f64.next_up()]);
        assert_eq!(action_error(0.0, 0.5, 0.75), [0.0, 0.5]);
        assert!(!exceeds_error(f64::INFINITY, 0.0) && !exceeds_error(1.0, f64::NAN));
    }

    /// #409: the fold reads Σ_k P(F = k) V(n + s k, t) from the mixtures of
    /// the two node rows of t's segment, the same as summing V over the
    /// fills: either side's step, the last mass taking the whole tail at the
    /// order's quantity, a row that fills nothing, an order of no lots, and
    /// a fill that is certain (no mass at k = 0).
    #[test]
    fn a_fold_equals_the_sum_over_the_fills() {
        let node = |node: usize, lots: i64, left_limit: bool| {
            (lots * lots) as f64 * 0.01 + (node as f64 + 1.0) * 0.3 * lots as f64
                - if left_limit { 0.07 * lots as f64 } else { 0.0 }
        };
        let value = |lots: i64, share: f64| {
            let left = node(0, lots, false);
            if share == 0.0 {
                left
            } else {
                left + share * (node(1, lots, true) - left)
            }
        };
        let mut work = usize::MAX;
        let cases: [(&[f64], i64, usize); 6] = [
            (&[1.0, 0.6, 0.25, 0.1, 0.03], 1, 3),
            (&[1.0, 0.6, 0.25, 0.1, 0.03], -1, 3),
            (&[1.0, 0.6, 0.25, 0.1, 0.03], -1, 4),
            (&[1.0, 0.0, 0.0], 1, 2),
            (&[1.0], -1, 0),
            (&[1.0, 1.0, 0.4], 1, 2),
        ];
        for (tails, side, lots) in cases {
            let fold = Fold::of(|k| tails[k], side, lots as i64, &mut work).unwrap();
            let mass = |k: usize| {
                if k < lots {
                    tails[k] - tails[k + 1]
                } else {
                    tails[k]
                }
            };
            assert!((fold.total - 1.0).abs() < 1e-15, "{tails:?}");
            assert_eq!(
                fold.masses.len(),
                (0..=lots).filter(|&k| mass(k) > 0.0).count()
            );
            for inventory in [-3_i64, 0, 5] {
                for share in [0.0, 0.37] {
                    let direct: f64 = (0..=lots)
                        .map(|k| mass(k) * value(inventory + side * k as i64, share))
                        .sum();
                    let left = fold
                        .mix(inventory, |lots| Ok::<_, String>(node(0, lots, false)))
                        .unwrap();
                    let folded = if share == 0.0 {
                        left
                    } else {
                        left + share
                            * (fold
                                .mix(inventory, |lots| Ok::<_, String>(node(1, lots, true)))
                                .unwrap()
                                - left)
                    };
                    assert!(
                        (folded - direct).abs() < 1e-12,
                        "{tails:?} {side} {lots} {inventory} {share}: {folded} {direct}"
                    );
                }
            }
            // A read outside the window is Unknown for the whole fold.
            let outside = fold.masses[fold.masses.len() - 1].0;
            assert!(
                fold.mix(0, |lots| if lots == outside {
                    Err(String::from("Unknown"))
                } else {
                    Ok(0.0)
                })
                .is_err()
            );
        }
    }

    /// #407 B: against the same order's reads without the target, only the
    /// mass that the target's immediate fills leave at the cut's inventory
    /// cancels (the same differences, the same weight); every moved mass
    /// counts at both inventories, even where their error bounds are equal.
    #[test]
    fn only_the_unmoved_mass_of_the_other_sides_reads_cancels() {
        let tails = [1.0, 0.5, 0.2, 0.05];
        for errors in [[0.3, 0.7, 0.1, 0.9], [0.4, 0.4, 0.4, 0.4]] {
            for lots in 1..=3_usize {
                let mut shifted = Shifted::new(errors[0], tails[1]);
                for k in 1..=lots {
                    shifted.fill(tails[k], errors[k]);
                }
                let mass = |k: usize| {
                    if k < lots {
                        tails[k] - tails[k + 1]
                    } else {
                        tails[k]
                    }
                };
                let reads: f64 = (0..=lots).map(|k| mass(k) * errors[k]).sum();
                let moved: f64 = (1..=lots).map(|k| mass(k) * (errors[k] + errors[0])).sum();
                assert!(
                    (shifted.reads() - reads).abs() < 1e-15,
                    "{lots}: {} {reads}",
                    shifted.reads()
                );
                assert!(
                    (shifted.moved() - moved).abs() < 1e-15,
                    "{lots}: {} {moved}",
                    shifted.moved()
                );
                // Never less than the moved mass's reads at the cut alone.
                assert!(shifted.moved() >= tails[1] * errors[0] - 1e-15);
            }
        }
        // No immediate fill: everything is common and cancels.
        let unmoved = Shifted::new(0.3, 0.0);
        assert_eq!((unmoved.reads(), unmoved.moved()), (0.3, 0.0));
    }

    /// #409: a candidate worth at most a plan at every inventory and under
    /// every joint law, with a quota no less than the least, has its least
    /// advantage over the support at most the plan's floor and, at the
    /// inventory where it is smallest, its greatest at most the bound: a
    /// floor that is not positive leaves nothing of the row to sign.
    #[test]
    fn an_out_of_reach_amendment_is_bounded_by_its_old_generation_alone() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let range = |low: f64, width: f64| Baseline {
            row_width: 0.0,
            value: [low, low + width],
            reads: 0.0,
            spread: 0.0,
        };
        for _ in 0..500 {
            let corners = 1 + (next() * 3.0) as usize;
            let keep: Vec<Baseline> = (0..corners)
                .map(|_| range(next() - 0.5, next() * 0.3))
                .collect();
            let plan: Vec<Baseline> = (0..corners)
                .map(|_| range(next() - 0.5, next() * 0.3))
                .collect();
            let quotas: Vec<[f64; 2]> = (0..corners)
                .map(|_| {
                    let low = next() * 0.1;
                    [low, low + next() * 0.1]
                })
                .collect();
            let least_quota = quotas
                .iter()
                .map(|quota| quota[0])
                .fold(f64::INFINITY, f64::min);
            let [bound, floor] = reach_ends(&plan, &keep, least_quota);
            assert!(floor <= bound);
            // The candidate: below the plan at each end, by any amount.
            let candidate: Vec<[f64; 2]> = plan
                .iter()
                .map(|plan| {
                    let low = plan.value[0] - next() * 0.2;
                    [low, (plan.value[1] - next() * 0.2).max(low)]
                })
                .collect();
            let least = (0..corners)
                .map(|c| candidate[c][0] - keep[c].value[1] - quotas[c][1])
                .fold(f64::INFINITY, f64::min);
            let greatest = (0..corners)
                .map(|c| candidate[c][1] - keep[c].value[0] - quotas[c][0])
                .fold(f64::INFINITY, f64::min);
            assert!(least <= floor + 1e-15, "{least} > {floor}");
            assert!(greatest <= bound + 1e-15, "{greatest} > {bound}");
        }
    }

    /// Final design §17 "冷启动拒单与相关性": a two-sided plan whose
    /// exact value over the couplings, as a function of the acceptance
    /// 1 − ρ shared by both Posts, is positive at both ends of the rejection
    /// support and negative inside it. The row's bound is not positive, so
    /// the plan cannot be selected; and it lies below the exact minimum at
    /// every acceptance of the support.
    #[test]
    fn a_two_sided_plan_negative_inside_the_rejection_support_is_not_positive() {
        // States 0 (live) and 2 (rejected); B_00 − B_02 − B_20 + B_22 = 1.
        let mut branches = [0.0_f64; 9];
        branches[0] = 0.8;
        branches[2] = -0.05;
        branches[6] = -0.05;
        branches[8] = 0.1;
        let (low, high) = (0.3_f64, 0.7_f64);
        let marginal = |accepted: f64| [accepted, 0.0, 1.0 - accepted];
        let mut vertices = Vec::new();
        let mut work = usize::MAX;
        let mut exact = |accepted: f64| -> f64 {
            couplings(
                marginal(accepted),
                marginal(accepted),
                &mut vertices,
                &mut work,
            )
            .unwrap();
            vertices
                .iter()
                .map(|coupling| {
                    (0..9)
                        .map(|cell| coupling[cell] * branches[cell])
                        .sum::<f64>()
                })
                .fold(f64::INFINITY, f64::min)
        };
        assert!(
            exact(low) > 0.0 && exact(high) > 0.0,
            "{} {}",
            exact(low),
            exact(high)
        );
        let inside = (0..=400)
            .map(|step| exact(low + (high - low) * step as f64 / 400.0))
            .fold(f64::INFINITY, f64::min);
        assert!(inside < 0.0, "{inside}");
        let state = |accepted: f64| [(accepted, None), (0.0, None), (1.0 - accepted, None)];
        let mut ends = Marginals::one(state(low));
        ends.states[1] = state(high);
        ends.count = 2;
        let present = [true, false, true];
        let cells = one_quantity_rows(branches);
        let exact = one_quantity_rows([0.0; 9]);
        let mut extremes = one_quantity_rows([0.0; 3]);
        let mut state_bounds = one_quantity_rows([0.0; 9]);
        let mut side_bounds = one_quantity_rows([0.0; 3]);
        relaxed_row_bounds(
            [&cells, &cells, &exact],
            1,
            present,
            present,
            &ends,
            &ends,
            &mut extremes,
            &mut state_bounds,
            &mut side_bounds,
            &mut work,
        )
        .unwrap();
        let bound = extremes[0][0];
        assert!(bound <= inside + 1e-12, "{bound} > {inside}");
        assert!(bound <= 0.0, "{bound}");
    }
}
