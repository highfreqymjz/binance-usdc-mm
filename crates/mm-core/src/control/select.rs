//! Legal reference actions, inventory-policy rows and published-action
//! execution. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::fill::PostRejectionBound;
use super::fill::FillMoments;
use super::interval::Interval;
use super::inventory::{
    SolverWork, reserve_solver_buffers, reserve_solver_items, solver_resource_exhausted,
};
use super::kernel::{self, KernelInput};
use super::market::Touch;
use super::model::{CommandOperation, Model};
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
use std::borrow::Cow;
use serde::{Deserialize, Serialize};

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
    UnvaluedModel,
    UnvaluedCoverage,
    UnvaluedNumerical,
    UnvaluedBudget,
    SearchBudgetEnded,
    CandidateRejected,
    NumericalUnresolved,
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
    NumericalUnresolved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Omission {
    pub subject: OmissionSubject,
    pub code: OmissionCode,
    detail: Cow<'static, str>,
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
            detail: detail.into(),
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
            OmissionSubject::NumericalUnresolved => "numerical_unresolved".into(),
        }
    }

    pub fn reason(&self) -> String {
        self.detail.to_string()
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
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvantageBound {
    pub lower_bound: f64,
    pub upper_bound: f64,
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
    /// A dependency lacks applicable model support for some candidate.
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
/// generator (`visit_post_rows`).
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
        let boundary = &control.active_continuation().inventory_boundary;
        let check_reachable = |state: &DesiredState| -> Result<()> {
            if state
                .reachable_inventory_lots
                .iter()
                .any(|&lots| !boundary.covers_inventory(lots))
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
        // Compare the actual commands against Keep/Wait at one endpoint.
        if let super::snapshot::ContinuationApproximation::LocalReview {
            ..
        } = &control.continuation.approximation
        {
            return score_live_candidates(
                inputs,
                model,
                control,
                review_ns,
                horizon,
                &working,
                &mut decision,
                &mut work,
                &check_reachable,
                &quote_legal,
                revalue,
            );
        }
        // An exact settled-flat publication supports waiting. A resting
        // order requires a continuation that covers its obligations.
        if inputs.orders.iter().any(|order| order.remaining_lots > 0) {
            return Err("Unknown: no applicable continuation for a resting order at this cut".into());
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

/// One price and its legal quantity range in the joint search.
struct ScanAction {
    side: i8,
    price: i64,
    lots: std::ops::RangeInclusive<i64>,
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
#[cfg(test)]
#[derive(Debug, Clone)]
struct Unvalued {
    cause: Cause,
    reason: Cow<'static, str>,
}

#[cfg(test)]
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

#[cfg(test)]
impl From<Unvalued> for String {
    fn from(unvalued: Unvalued) -> Self {
        unvalued.reason.into_owned()
    }
}

/// A step of a live valuation. No conversion from a bare reason exists:
/// every failure states its cause where it arises (`Caused`).
#[cfg(test)]
type Outcome<T> = std::result::Result<T, Unvalued>;

/// The cause of a failure, stated at the call that can fail.
#[cfg(test)]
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

#[cfg(test)]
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

#[derive(Clone, Copy)]
struct DisposalRead<'a> {
    origin: usize,
    inventory: i64,
    constraints: &'a super::reward::OperatingConstraints,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DisposalRange {
    origin: usize,
    inventory: i64,
    slopes: [[u64; 2]; 2],
    start: usize,
    len: usize,
}

/// One Core cut's economic baseline and action comparisons. Every candidate
/// is evaluated on the same public propagation, stopping boundary and
/// terminal inventory policy.
struct JointEconomicScorer<'a> {
    cut: ControlInputs<'a>,
    input: KernelInput<'a>,
    review: &'a kernel::InventoryReview,
    inventory_boundary: &'a super::inventory::InventoryBoundary,
    terminal_exit: Option<&'a super::terminal::TerminalExitEvidence>,
    constraints: &'a super::reward::OperatingConstraints,
    fee: super::reward::MakerFee,
    boundary: kernel::joint_fill::ReviewBoundary,
    price_running_risk: bool,
    partitions: kernel::EconomicPublicPartitions,
    baselines: std::collections::BTreeMap<i64, kernel::joint_fill::TerminalLaw>,
    opening_posts: std::collections::BTreeMap<
        (i64, [Option<i64>; 2]), Option<kernel::joint_fill::TerminalLaw>,
    >,
    disposal_prefixes: std::cell::RefCell<std::collections::BTreeMap<i64, [Vec<Interval>; 2]>>,
    disposal_ranges: std::cell::RefCell<std::collections::BTreeMap<DisposalRange, [f64; 2]>>,
}

impl<'a> JointEconomicScorer<'a> {
    fn new(
        cut: ControlInputs<'a>,
        input: KernelInput<'a>,
        review: &'a kernel::InventoryReview,
        inventory_boundary: &'a super::inventory::InventoryBoundary,
        terminal_exit: Option<&'a super::terminal::TerminalExitEvidence>,
        constraints: &'a super::reward::OperatingConstraints,
        price_running_risk: bool,
        review_ns: u64,
    ) -> Result<Self> {
        let fee = super::reward::MakerFee::new(cut.contract, cut.now_ns)?
            .with_fee_residual_law(&input.execution.fee_residual)?;
        let boundary = kernel::joint_fill::ReviewBoundary { scheduled_ns: review_ns };
        Ok(Self {
            boundary,
            cut,
            input,
            review,
            inventory_boundary,
            terminal_exit,
            constraints,
            fee,
            price_running_risk,
            partitions: kernel::EconomicPublicPartitions::default(),
            baselines: std::collections::BTreeMap::new(),
            opening_posts: std::collections::BTreeMap::new(),
            disposal_prefixes: Default::default(),
            disposal_ranges: Default::default(),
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
        work: &mut dyn SolverWork,
    ) -> Result<(Interval, FillMoments, Interval)> {
        let candidate = self.candidate_law(plan, requests, inventory, work)?;
        self.compare_law(&candidate, inventory, side, work)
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
        work: &mut dyn SolverWork,
    ) -> Result<(Interval, FillMoments, Interval)> {
        let difference = self.signed_law_value(candidate, inventory, work)?;
        let forecast = candidate.economic_fill_moments(side, work)?;
        Ok((difference, forecast, candidate.economic_elapsed_seconds(work)?))
    }

    fn signed_law_value(
        &mut self,
        candidate: &kernel::joint_fill::TerminalLaw,
        inventory: i64,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        self.ensure_baseline(inventory, work)?;
        let baseline = self.baselines.get(&inventory)
            .ok_or("joint economic baseline was not retained")?;
        let constraints = self.constraints;
        candidate.economic_difference(
            baseline,
            constraints,
            |state, _, remaining, work| {
                self.continuation_value(state, inventory, remaining, constraints, work)
            },
            |state, path, remaining, work| {
                self.unresolved_value(state, inventory, path, remaining, constraints, work)
            },
            work,
        )
    }

    fn reprice_open_posts(
        &self,
        inventory: i64,
        prices: [Option<i64>; 2],
        quantities: [u64; 2],
        block: bool,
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
            |state, path| {
                let mut tail = kernel::InventoryReview::core_joint_tail_economics(
                    &cut, state, path, &self.fee,
                    &self.input.execution.fill_price_residual, self.price_running_risk,
                )?;
                if block {
                    // A smaller order can reserve less capital than the
                    // cap, even with the same rejection receipt and stop.
                    tail.value.resources[super::reward::CAPITAL_SECONDS].lower = 0.0;
                }
                Ok(tail)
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
        work: &mut dyn SolverWork,
    ) -> Result<Option<f64>> {
        let Some(candidate) = self.reprice_open_posts(inventory, prices, caps, true, work)? else {
            return Ok(None);
        };
        let upper = self.signed_law_value(&candidate, inventory, work)?.upper;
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
        let low = i64::try_from(i128::from(state.inventory) - i128::from(path.remaining_fill_capacity(state, 1)?))
            .map_err(|_| "joint terminal inventory lower support overflow")?;
        let high = i64::try_from(i128::from(state.inventory) + i128::from(path.remaining_fill_capacity(state, 0)?))
            .map_err(|_| "joint terminal inventory upper support overflow")?;
        if remaining_ns != [0, 0] {
            return Err("unread joint obligations lack a terminal continuation".into());
        }
        let deferred = path.retained_deferred(state);
        let exposures = [0, 1].map(|side| [
            state.orders[side].filter(|_| path.previous_generation_ends_by_ns(side).is_none())
                .map(|order| (order.price_ticks, order.remaining)),
            state.pending[side]
                .filter(|_| state.awaiting_receipt[side].is_none() && !path.replacement_excluded(side))
                .and_then(|command| command.replacement)
                .map(|requested| (requested.price_ticks, requested.lots)),
            deferred[side].and_then(|command| command.command.replacement)
                .map(|requested| (requested.price_ticks, requested.lots)),
        ]);
        self.terminal_fill_and_disposal(
            state.inventory, origin_inventory, low..=high, exposures, true, constraints, work,
        )?
            .add(self.terminal_work_charge(
                exposures, [low, high], path.has_unread_command_at_boundary(state), constraints,
            )?)
    }

    fn terminal_support_value(
        &self,
        state: &kernel::joint_fill::State,
        origin_inventory: i64,
        remaining_ns: [u64; 2],
        constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        if remaining_ns != [0; 2] {
            return Err("Unknown: no R4 reference value for this nonterminal endpoint".into());
        }
        let options = [0, 1].map(|side| self.terminal_order_options(state, side));
        work.charge(options[0].1.saturating_mul(options[1].1))?;
        let capacity = |side| state.active_fill_capacity(side).map(i128::from);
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
                let exposures = [*bid, *ask].map(|side| side.map(|order| {
                    order.map(|order| (order.price_ticks, order.remaining))
                }));
                let branch = self.terminal_fill_and_disposal(
                    state.inventory, origin_inventory, low..=high, exposures, false, constraints, work,
                )?.add(self.terminal_work_charge(
                    exposures, [low, high], state.pending.iter().any(Option::is_some), constraints,
                )?)?;
                total = Some(total.map_or(branch, |value| value.hull(branch)));
            }
        }
        total.ok_or_else(|| "joint terminal obligation support is empty".into())
    }

    /// Flat residual work can carry an order reservation and use protective
    /// requests through the authorized disposal cutoff. With inventory, a
    /// delay in settling the work also needs conditional exit cash and risk.
    fn terminal_work_charge(
        &self,
        orders: [[Option<(i64, u64)>; 3]; 2],
        inventory: [i64; 2],
        unread_command: bool,
        constraints: &super::reward::OperatingConstraints,
    ) -> Result<Interval> {
        use super::reward::{CAPITAL_SECONDS, REQUESTS, ValueVector};
        if !unread_command && !orders.iter().flatten().flatten().any(|&(_, lots)| lots > 0) {
            return Ok(Interval::point(0.0));
        }
        let exit = self.terminal_exit
            .filter(|evidence| evidence.scope.operating_end_ns == self.cut.operating_end_ns)
            .ok_or("Unknown: working terminal responsibility lacks an authorized disposal scope")?;
        if inventory != [0, 0] {
            return Err("Unknown: residual orders or receipts can delay inventory disposal beyond the evidenced exit path".into());
        }
        let duration = exit.scope.disposal_cutoff_ns.checked_sub(self.cut.operating_end_ns)
            .ok_or("working terminal responsibility cutoff precedes the operating end")?;
        let contract = self.cut.contract;
        let quantity_atoms = |lots: u64| {
            i64::try_from(i128::from(lots) * i128::from(self.cut.lot_atoms))
                .map_err(|_| "terminal working quantity overflow")
        };
        let mut margin = 0_i128;
        for (price, lots) in orders.into_iter().flatten().flatten() {
            if lots == 0 { continue; }
            let price = price.checked_mul(self.cut.tick_atoms).ok_or("terminal working price overflow")?;
            let quantity = quantity_atoms(lots)?;
            let required = contract.opening_order_margin_upper(quantity, quantity, price)?;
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
        let (origin, low, high) = self.disposal_coordinates(origin_inventory, targets)?;
        let difference = |target| self.disposal_at(origin, target, constraints);
        if low <= origin && origin <= high {
            let mut prefixes = self.disposal_prefixes.borrow_mut();
            let key = origin_inventory;
            if !prefixes.contains_key(&key) {
                reserve_solver_items::<(i64, [Vec<Interval>; 2])>(work, 1)?;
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

    fn disposal_coordinates(
        &self,
        origin_inventory: i64,
        targets: std::ops::RangeInclusive<i64>,
    ) -> Result<(usize, usize, usize)> {
        let terminal = &self.inventory_boundary.terminal;
        let index = |lots| terminal.binary_search_by_key(&lots, |state| state.lots)
            .map_err(|_| "Unknown: joint successor leaves the disposal lattice");
        let origin = index(origin_inventory)?;
        let low = index(*targets.start())?;
        let high = index(*targets.end())?;
        let width = i128::from(*targets.end()) - i128::from(*targets.start());
        if width < 0 || high.checked_sub(low).map(|slots| slots as u128) != Some(width as u128) {
            return Err("Unknown: joint successor encounters a gap in the disposal lattice".into());
        }
        Ok((origin, low, high))
    }

    fn disposal_at(
        &self,
        origin: usize,
        target: usize,
            constraints: &super::reward::OperatingConstraints,
    ) -> Result<Interval> {
        let terminal = &self.inventory_boundary.terminal;
        let origin_row = &terminal[origin];
        let target_row = &terminal[target];
        if target == origin {
            return Ok(Interval::point(0.0));
        }
        constraints.score(&target_row.disposal.sub(&origin_row.disposal)?)
    }

    /// Read the extrema of a disposal range plus affine Maker cash. Aligned
    /// binary ranges are reused across quantity candidates and search
    /// blocks. The intercept may change with quantity without invalidating
    /// these extrema. The two endpoints may use different slopes.
    fn affine_disposal_range(
        &self,
        read: DisposalRead<'_>,
        start: usize,
        end: usize,
        slopes: [Interval; 2],
        intercepts: [Interval; 2],
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let mut ranges = self.disposal_ranges.borrow_mut();
        let mut least = f64::INFINITY;
        let mut most = f64::NEG_INFINITY;
        let mut start = start;
        while start < end {
            let length = end - start;
            let power = (usize::BITS - 1 - length.leading_zeros()).min(start.trailing_zeros());
            let len = 1_usize << power;
            let [lower, upper] = self.affine_disposal_cell(read, start, len, slopes, &mut ranges, work)?;
            least = least.min(lower);
            most = most.max(upper);
            start += len;
        }
        Interval::new(
            Interval::point(least).add(intercepts[0])?.lower,
            Interval::point(most).add(intercepts[1])?.upper,
        )
    }

    fn affine_disposal_cell(
        &self,
        read: DisposalRead<'_>,
        start: usize,
        len: usize,
        slopes: [Interval; 2],
        ranges: &mut std::collections::BTreeMap<DisposalRange, [f64; 2]>,
        work: &mut dyn SolverWork,
    ) -> Result<[f64; 2]> {
        work.charge(1)?;
        let key = DisposalRange {
            origin: read.origin,
            inventory: read.inventory,
            slopes: slopes.map(|slope| [slope.lower.to_bits(), slope.upper.to_bits()]),
            start,
            len,
        };
        if let Some(&extrema) = ranges.get(&key) {
            return Ok(extrema);
        }
        let extrema = if len == 1 {
            let disposal = self.disposal_at(read.origin, start, read.constraints)?;
            let lots = self.inventory_boundary.terminal[start].lots;
            let net = Interval::from_integer(i128::from(lots) - i128::from(read.inventory));
            [
                Interval::point(disposal.lower).add(slopes[0].mul(net)?)?.lower,
                Interval::point(disposal.upper).add(slopes[1].mul(net)?)?.upper,
            ]
        } else {
            let half = len / 2;
            let left = self.affine_disposal_cell(read, start, half, slopes, ranges, work)?;
            let right = self.affine_disposal_cell(read, start + half, half, slopes, ranges, work)?;
            [left[0].min(right[0]), left[1].max(right[1])]
        };
        reserve_solver_items::<(DisposalRange, [f64; 2])>(work, 1)?;
        ranges.insert(key, extrema);
        Ok(extrema)
    }

    /// For a fixed net inventory the residual cash bounds are piecewise
    /// affine. The knots are where a side reaches its feasible fill cap or
    /// where an identified net fill changes sign.
    fn terminal_disposal_range(
        &self,
        read: DisposalRead<'_>,
        first: usize,
        total_caps: [i128; 2],
        residual_caps: [i128; 2],
        cash: [Interval; 3],
        unread_arrival: bool,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let [bid, ask] = total_caps;
        let bid_residual = residual_caps[0].min(bid);
        let ask_residual = residual_caps[1].min(ask);
        let bid_cap_at = bid_residual - ask;
        let ask_decreases_at = bid - ask_residual + 1;
        let first_net = -ask;
        let after_last_net = bid + 1;
        let knots = if unread_arrival {
            [bid_cap_at, ask_decreases_at]
        } else {
            [0, bid - ask]
        };
        let mut cuts = [
            first_net,
            knots[0].clamp(first_net, after_last_net),
            knots[1].clamp(first_net, after_last_net),
            after_last_net,
        ];
        cuts.sort_unstable();
        let index = |net: i128| {
            usize::try_from(net - first_net)
                .ok()
                .and_then(|delta| first.checked_add(delta))
                .ok_or("terminal disposal range index overflow")
        };
        let mut value: Option<Interval> = None;
        for (from, to) in cuts.into_iter().zip(cuts.into_iter().skip(1)) {
            if from == to {
                continue;
            }
            let zero = Interval::point(0.0);
            let (terms, coefficients) = if unread_arrival {
                let bid_fill = if from < bid_cap_at {
                    (ask, 1.0)
                } else {
                    (bid_residual, 0.0)
                };
                let ask_fill = if from < ask_decreases_at {
                    (ask_residual, 0.0)
                } else {
                    (bid, -1.0)
                };
                (
                    [bid_fill, ask_fill, (0, 0.0)],
                    [cash[0].hull(zero), cash[1].hull(zero), zero],
                )
            } else {
                let (bid_fill, ask_fill) = if from >= 0 {
                    ((0, 1.0), (0, 0.0))
                } else {
                    ((0, 0.0), (0, -1.0))
                };
                // The two sides of a pair cancel their common Mark. At
                // the knot either expression gives the same pair cap.
                let pair_cap = match (from >= 0, from < bid - ask) {
                    (true, true) => (ask, 0.0),
                    (true, false) => (bid, -1.0),
                    (false, true) => (ask, 1.0),
                    (false, false) => (bid, 0.0),
                };
                (
                    [bid_fill, ask_fill, pair_cap],
                    [cash[0], cash[1], cash[2].hull(zero)],
                )
            };
            let affine = |endpoints: [f64; 3]| -> Result<(Interval, Interval)> {
                let (mut slope, mut intercept) = (zero, zero);
                for ((base, increment), endpoint) in terms.into_iter().zip(endpoints) {
                    let coefficient = Interval::point(endpoint);
                    slope = slope.add(coefficient.scale(increment)?)?;
                    intercept = intercept.add(coefficient.mul(Interval::from_integer(base))?)?;
                }
                Ok((slope, intercept))
            };
            let (lower_slope, lower_offset) = affine(coefficients.map(|term| term.lower))?;
            let (upper_slope, upper_offset) = affine(coefficients.map(|term| term.upper))?;
            let scored = self.affine_disposal_range(
                read, index(from)?, index(to)?, [lower_slope, upper_slope],
                [lower_offset, upper_offset], work,
            )?;
            value = Some(value.map_or(scored, |held| held.hull(scored)));
        }
        value.ok_or_else(|| "joint terminal fill and disposal support is empty".into())
    }

    fn terminal_order_options(
        &self,
        state: &kernel::joint_fill::State,
        side: usize,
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
        options
    }

    /// Fold residual Maker cash and disposal over the same net inventory.
    /// If the path before the operating end is unread, the net inventory
    /// constrains total fills across the boundary. Only the fraction filled
    /// after the boundary belongs in this continuation's cash.
    fn terminal_fill_and_disposal(
        &self,
        inventory: i64,
        origin_inventory: i64,
        targets: std::ops::RangeInclusive<i64>,
        exposures: [[Option<(i64, u64)>; 3]; 2],
        unread_arrival: bool,
        constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let bid_cap = i128::from(*targets.end()) - i128::from(inventory);
        let ask_cap = i128::from(inventory) - i128::from(*targets.start());
        let residual_caps = exposures.map(|orders| {
            orders.into_iter().flatten().map(|(_, lots)| i128::from(lots)).sum::<i128>()
        });
        if (bid_cap == 0 && ask_cap == 0) || residual_caps == [0, 0] {
            return self.disposal_difference(origin_inventory, targets, constraints, work);
        }
        let (origin, low, _) = self.disposal_coordinates(origin_inventory, targets)?;
        let money_scale = 10_i128.checked_pow(u32::from(self.cut.contract.money_decimals))
            .ok_or("joint terminal money scale overflow")?;
        let tick_money = Interval::from_integer(
            self.cut.contract.notional(self.cut.tick_atoms, self.cut.lot_atoms)?,
        ).div_positive(Interval::from_integer(money_scale))?;
        let mark_money = self.cut.mark_domain_ticks.mul(tick_money)?;
        let mut excluding_mark = [Interval::point(0.0); 2];
        for (side, side_orders) in exposures.into_iter().enumerate() {
            let sign = if side == 0 { 1 } else { -1 };
            let residual = Interval::point(self.input.execution.fill_price_residual.of_side(sign));
            let mut cash: Option<Interval> = None;
            for (price_ticks, _) in side_orders.into_iter().flatten().filter(|&(_, lots)| lots > 0) {
                let price = Interval::from_integer(i128::from(price_ticks));
                let per_lot = residual.sub(price)?.mul(tick_money)?.scale(f64::from(sign))?
                    .sub(self.fee.split_lot(price_ticks)
                        .ok_or("joint terminal Maker fee is outside its numeric domain")?)?;
                cash = Some(cash.map_or(per_lot, |value| value.hull(per_lot)));
            }
            if let Some(cash) = cash {
                excluding_mark[side] = cash;
            }
        }
        let paired_cash = excluding_mark[0].add(excluding_mark[1])?;
        let bid_cash = excluding_mark[0].add(mark_money)?;
        let ask_cash = excluding_mark[1].sub(mark_money)?;
        self.terminal_disposal_range(
            DisposalRead { origin, inventory, constraints }, low,
            [bid_cap, ask_cap], residual_caps, [bid_cash, ask_cash, paired_cash], unread_arrival, work,
        )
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

#[derive(Clone, Copy)]
struct PostQuantityRow {
    row: PostRow,
    maximum: i64,
}

#[derive(Clone, Copy)]
struct QuantityBlock {
    low: [i64; 2],
    high: [i64; 2],
}

impl QuantityBlock {
    fn widths(self) -> [i128; 2] {
        [0, 1].map(|side| i128::from(self.high[side]) - i128::from(self.low[side]) + 1)
    }

    fn count(self) -> u64 {
        let [first, second] = self.widths().map(|width| u64::try_from(width).unwrap_or(u64::MAX));
        first.saturating_mul(second)
    }

    fn split(self, balanced: bool) -> Option<(Self, Self)> {
        let widths = self.widths();
        let side = usize::from(widths[1] > widths[0]);
        if widths[side] <= 1 {
            return None;
        }
        let mut first = self;
        let mut second = self;
        let middle = if balanced {
            self.low[side].midpoint(self.high[side])
        } else {
            self.low[side]
        };
        first.high[side] = middle;
        second.low[side] = middle + 1;
        Some((first, second))
    }
}

/// Aggregate information needed after one price row has been consumed.
struct RowSummary {
    peak: f64,
    certified: bool,
}

fn zero_u64(value: &u64) -> bool {
    *value == 0
}
fn zero_u32(value: &u32) -> bool {
    *value == 0
}


/// The running state of one live search.
struct Search<'s, 'a> {
    joint: &'s mut JointEconomicScorer<'a>,
    /// The ends of the outcome support each candidate is valued at.
    starting_inventories: &'s [i64],
    /// Every valued candidate so far had strict certificates for the
    /// inventory pairs its action can read.
    /// Rows left without a value by cause: [for want of a law, by an
    /// arithmetic failure] (`Cause::Model`, `Cause::Numerical`); the first
    /// commands of two-sided plans count too.
    unvalued: [u32; 2],
    winner: Option<SelectedCandidate>,
    candidate_order: u64,
    upper_bounds: [Option<CandidateUpperBound>; 2],
    /// Opposite-side price rows retained for the joint quantity search.
    joint_post_rows: Vec<PostQuantityRow>,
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
    #[allow(clippy::too_many_arguments)]
    fn value(
        &mut self,
        action: ScanAction,
        command: RowCommand,
        follower: Option<PostQuantityRow>,

        decision: &mut Decision,
        validate_candidate: &dyn Fn(
            RowCommand,
            i64,
            Option<Leg>,
            &mut dyn SolverWork,
        ) -> Result<Option<CandidateValidation>>,
        work: &mut dyn SolverWork,
    ) -> Result<Option<RowSummary>> {
        if !self.open || work.time_left().is_some_and(|left| left <= self.slowest) {
            self.open = false;
            self.coverage.budget_ended = true;
            self.coverage.prices_uncovered += 1;
            return Ok(None);
        }
        if action.lots.is_empty() || self.starting_inventories.is_empty() {
            return Err("joint live valuation has empty quantity or inventory support".into());
        }
        let side = usize::from(action.side < 0);
        let mut peak = f64::NEG_INFINITY;
        let mut row_certified = true;
        let mut valued_count = 0_u64;
        let reuse_open_posts = matches!(command, RowCommand::Post { .. })
            && self.joint.cut.orders.is_empty() && self.joint.cut.pending.is_empty();
        let mut post_prices = [None; 2];
        post_prices[side] = Some(action.price);
        let mut domain = QuantityBlock { low: [0; 2], high: [0; 2] };
        domain.low[side] = *action.lots.start();
        domain.high[side] = *action.lots.end();
        if let Some(other) = follower {
            post_prices[1 - side] = Some(other.row.price);
            domain.low[1 - side] = other.row.minimum;
            domain.high[1 - side] = other.maximum;
        }

        let may_prune = reuse_open_posts && (follower.is_some()
            || self.joint.cut.admitted(CommandOperation::Post).is_some_and(|room| room < 2)
            || self.joint.cut.request_headroom < 2);
        // Bisection keeps at most one deferred sibling per level. Each
        // axis contains positive i64 quantities, so 127 slots cover both.
        let mut deferred = [domain; 127];
        let mut deferred_count = 1;
        while deferred_count > 0 {
            deferred_count -= 1;
            let block = deferred[deferred_count];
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
            if let Some((first, second)) = block.split(may_prune) {
                let pruned = if may_prune && self.starting_inventories.iter().all(|inventory| {
                    self.joint.opening_posts.get(&(*inventory, post_prices)).is_some_and(Option::is_some)
                }) {
                    // The legal Keep/Wait comparison starts with exact zero
                    // advantage. The floor can only increase as certified
                    // actions become incumbents.
                    let floor = self.winner.as_ref().map_or(0.0, |winner| winner.least);
                    let caps = [0, 1].map(|axis| u64::try_from(block.high[axis])
                        .map_err(|_| "invalid Post block quantity cap"));
                    let [bid, ask] = caps;
                    let caps = [bid?, ask?];
                    let upper = (|| -> Result<Option<f64>> {
                        let mut upper = f64::NEG_INFINITY;
                        for &inventory in self.starting_inventories {
                            let Some(bound) = self.joint.open_post_block_upper(
                                inventory, post_prices, caps, work,
                            )? else { return Ok(None) };
                            upper = upper.max(bound);
                            if upper >= floor {
                                return Ok(Some(upper));
                            }
                        }
                        Ok(Some(upper))
                    })();
                    matches!(upper, Ok(Some(upper)) if upper < floor)
                } else {
                    false
                };
                if pruned {
                    let pruned = if follower.is_some() {
                        &mut self.coverage.pair_quantities_pruned
                    } else {
                        &mut self.coverage.quantities_pruned
                    };
                    *pruned = pruned.saturating_add(block.count());
                } else {
                    deferred[deferred_count] = second;
                    deferred[deferred_count + 1] = first;
                    deferred_count += 2;
                }
                continue;
            }
            let quantity = block.low[side];
            let (follower, opposite_legal) = if let Some(other) = follower {
                let lots = block.low[1 - side];
                let legal = other.row.certified || other.row.legal(&self.joint.cut, lots)?;
                (Some(Leg { side: other.row.side, price: other.row.price, lots }), legal)
            } else {
                (None, true)
            };
            let validation = if opposite_legal {
                validate_candidate(command, quantity, follower, work)?
            } else {
                None
            };
            let Some(validation) = validation else {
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
            for &inventory in self.starting_inventories {
                let result = (|| {
                    if !reuse_open_posts {
                        return self.joint.difference(
                            &candidate.plan, candidate.requests, inventory, side,
                            work,
                        );
                    }
                    let post_quantities = [
                        u64::try_from(block.low[0]).map_err(|_| "negative bid quantity")?,
                        u64::try_from(block.low[1]).map_err(|_| "negative ask quantity")?,
                    ];
                    if let Some(law) = self.joint.reprice_open_posts(
                        inventory, post_prices, post_quantities, false, work,
                    )? {
                        return self.joint.compare_law(
                            &law, inventory, side, work,
                        );
                    }
                    let law = self.joint.candidate_law(
                        &candidate.plan, candidate.requests, inventory, work,
                    )?;
                    let result = self.joint.compare_law(
                        &law, inventory, side, work,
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
                if !difference.lower.is_finite() || !difference.upper.is_finite() {
                    failure = Some((Cause::Numerical, "joint economic advantage is not finite".into()));
                    scored = false;
                    break;
                }
                elapsed = Some(elapsed.map_or(seconds, |held| held.hull(seconds)));
                least = least.min(difference.lower);
                high = high.max(difference.upper);
                forecast = Some(forecast.map_or(moments, |held| FillMoments {
                    probability: held.probability.hull(moments.probability),
                    lots: held.lots.hull(moments.lots),
                    lots_squared: held.lots_squared.hull(moments.lots_squared),
                }));
            }
            if !scored {
                row_certified = false;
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
            }
        }
        if valued_count > 0 {
            self.coverage.prices_valued = self.coverage.prices_valued.saturating_add(1);
        }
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
            && !facts.search_incomplete
            && !facts.model_unidentified
            && facts.unresolved == 0,
    }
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
/// Unresolved commands retain their old and proposed order obligations.
/// Outcome supports come from the joint economic kernel. Its result includes
/// the remaining uncertainty in the comparison against Keep/Wait.
///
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
    review_ns: u64,
    horizon: f64,
    working: &DesiredState,
    decision: &mut Decision,
    work: &mut dyn SolverWork,
    check_reachable: &dyn Fn(&DesiredState) -> Result<()>,
    quote_legal: &dyn Fn(&Plan, u64) -> Result<()>,
    revalue: Option<&Candidate>,
) -> Result<()> {
    let started = std::time::Instant::now();
    let continuation = control.active_continuation();
    // Check for published reference values for the common endpoint
    let boundary = &continuation.inventory_boundary;
    let constraints = &control.constraints;
    constraints.validate()?;
    let lots = inputs.inventory_lots;
    let lattice = boundary.lots().next().ok_or("empty inventory lattice")?
        ..=boundary.lots().next_back().ok_or("empty inventory lattice")?;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        features: &inputs.features,
        touch: inputs.touch.clone(),
        horizon_seconds: horizon,
        price_response: continuation.price_response(),
    };
    // The public first-arrival law of this cut, shared by every action.
    let review = kernel::InventoryReview::live(
        &probe, continuation.operating_end_ns, review_ns, work,
    )?;
    let rejection = super::fill::post_rejection_support(&model.execution, [], None);
    let review = &review;
    let price_running_risk = constraints.running_risk > 0.0;
    let mut joint_scorer = JointEconomicScorer::new(
        (*inputs).clone(),
        probe.clone(),
        review,
        boundary,
        continuation.terminal_exit.as_ref(),
        constraints,
        price_running_risk,
        review_ns,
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
    boundary.require_lattice_coverage(&inventories)?;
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
            if ahead.is_some() {
                free.push(*order);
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
        unvalued: [0; 2],
        winner: None,
        candidate_order: 0,
        upper_bounds: [None, None],
        joint_post_rows: Vec::new(),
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

    if let Some(candidate) = revalue {
        let held = |order_id: u64| {
            free.iter()
                .find(|order| order.order_id == order_id)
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
                let order = held(order_id)?;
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
                let order = held(order_id)?;
                (CommandOperation::Amend, usize::from(order.side < 0))
            }
        };
        if !matches!((operation, candidate.requests),
            (CommandOperation::Cancel | CommandOperation::Amend, 1) | (CommandOperation::Post, 1 | 2))
        {
            return Err("revaluation plan has an unsupported request count".into());
        }
        if candidate.plan.commands.is_empty()
            || candidate.plan.commands.len() != candidate.requests as usize
        {
            return Err("revaluation plan does not match its request count".into());
        }
        candidate.plan.validate()?;
        let mut least = f64::INFINITY;
        for &inventory in starting_inventories {
            let (difference, _, _) = search.joint.difference(
                &candidate.plan,
                candidate.requests,
                inventory,
                side,
                work,
            )?;
            least = least.min(difference.lower);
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
                          _work: &mut dyn SolverWork|
     -> Result<Option<CandidateValidation>> {
            let candidate = match command {
                RowCommand::Cancel { order_id } => {
                    let key = free.iter()
                        .find(|order| order.order_id == order_id)
                        .map(|order| OrderKey {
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
                    let order = free.iter()
                        .find(|order| order.order_id == order_id)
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
        for order in &free {
            let order_id = order.order_id;
            search.value(
                ScanAction {
                    side: order.side,
                    price: order.price_ticks,
                    lots: order.remaining_lots..=order.remaining_lots,
                },
                RowCommand::Cancel { order_id },
                None,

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
    let joint_post_search_open = resting.is_empty()
        && protected_sides.is_empty()
        && inputs.pending.is_empty()
        && inputs.request_headroom >= 2
        && inputs
            .admitted(CommandOperation::Post)
            .is_none_or(|admitted| admitted >= 2)
        && [-1_i8, 1].into_iter().all(|side| capacity(side).is_some());
    // Preview/replay can run beside the live worker. Contention is a cold search.
    let preferred = [[None; 2]; 3];
    let leading = std::cell::Cell::new([[None::<(f64, i64)>; 2]; 3]);
    let floor = std::cell::Cell::new(0.0_f64); // Keep/Wait is always feasible here.
    let value_branch = std::cell::RefCell::new(|search: &mut Search<'_, '_>,
                        action: ScanAction,
                        command,
                        follower: Option<PostQuantityRow>,

                        decision: &mut Decision,
                        work: &mut dyn SolverWork|
     -> Result<Option<RowSummary>> {
        let (side, price) = (action.side, action.price);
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
                      follower: Option<PostQuantityRow>,
                      search: &mut Search<'_, '_>,
                      decision: &mut Decision,
                      work: &mut dyn SolverWork|
     -> Result<()> {
        let room = room(side).min(own_lots);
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
                if let Some(other) = follower {
                    let count = QuantityBlock {
                        low: [row.minimum, other.row.minimum],
                        high: [maximum, other.maximum],
                    }.count();
                    search.coverage.pair_quantities_domain = search.coverage.pair_quantities_domain
                        .saturating_add(count);
                } else if joint_post_search_open && side == -first_side {
                    if search.joint_post_rows.len() == search.joint_post_rows.capacity() {
                        if let Err(reason) = reserve_solver_items::<PostQuantityRow>(work, 1) {
                            if !solver_resource_exhausted(&reason) {
                                return Err(reason);
                            }
                            search.open = false;
                            search.coverage.budget_ended = true;
                            return Ok(false);
                        }
                        search.joint_post_rows.try_reserve_exact(1)
                            .map_err(|_| "joint Post row allocation failed")?;
                    }
                    search.joint_post_rows.push(PostQuantityRow { row, maximum });
                }
                let price = row.price;
                if others_depth_lots(inputs, side, price).is_none() {
                    search.coverage.prices_uncovered += u32::from(follower.is_none());
                    search.coverage.posts[post].uncovered += u32::from(follower.is_none());
                    decision.push_omission(|| Omission::text(
                        OmissionSubject::PostPrice { side, price_ticks: price },
                        Cause::Coverage.into(),
                        "Unknown: candidate price has no queue coverage",
                    ));
                    return Ok(true);
                }
                let (valued, uncovered) = (
                    search.coverage.prices_valued,
                    search.coverage.prices_uncovered,
                );
                value_branch.borrow_mut()(
                    search,
                    ScanAction {
                        side,
                        price,
                        lots: row.minimum..=maximum,
                    },
                    RowCommand::Post { row },
                    follower,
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
        search.coverage.depth_incomplete |= !visited.complete && !visited.budget_ended && search.open;
        if follower.is_none() {
            // Covered prices whose venue minimum exceeds the side's capacity.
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
    for order in &free {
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
            if others_depth_lots(inputs, order.side, price).is_none() {
                search.coverage.prices_uncovered += 1;
                decision.push_omission(|| Omission::text(
                    OmissionSubject::AmendPrice { order_id: order.order_id, price_ticks: price },
                    Cause::Coverage.into(),
                    "Unknown: candidate price has no queue coverage",
                ));
                continue;
            }
            let order_id = order.order_id;
            value_branch.borrow_mut()(
                &mut search,
                ScanAction {
                    side: order.side,
                    price,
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

                decision,
                work,
            )?;
        }
    }
    // Two-sided plans send both Posts from this cut and value their joint
    // command, inventory, capital and stopping-time outcomes together.
    if joint_post_search_open {
        for index in 0..search.joint_post_rows.len() {
            if !search.open {
                break;
            }
            let follower = search.joint_post_rows[index];
            scan_posts(first_side, Some(follower), &mut search, decision, work)?;
        }
    }
    // The winner is the admissible single- or two-sided plan with the largest
    // certified advantage lower bound over Keep/Wait. Without a positive
    // lower bound the baseline stays.
    let Search {
        winner: chosen,
        upper_bounds,
        mut coverage,
        unresolved,
        unvalued,
        ..
    } = search;
    if let Some(winner) = &chosen {
        decision.advantage = Some(AdvantageBound {
            lower_bound: winner.least,
            upper_bound: winner.high,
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
    // Track model gaps apart from numerical failures and uncovered rows.
    let model_unidentified = unvalued[0] > 0;
    let unresolved = unresolved + unvalued[1] as usize;
    let ranking_unproven = search_incomplete
        || model_unidentified
        || unvalued[1] > 0
        || chosen.as_ref().is_some_and(|winner| {
            let competitor_upper = upper_bounds.iter().flatten()
                .find(|bound| bound.order != winner.order)
                .map_or(f64::NEG_INFINITY, |bound| bound.value);
            competitor_upper >= winner.least
        });
    let facts = StatusFacts {
        chosen: chosen.is_some(),
        // An uncovered quantity on the same row only affects ranking.
        // Keep the existing gate for ranged outcomes until those bounds
        // are verified against the common-horizon continuation.
        chosen_certified: chosen.as_ref().is_some_and(|winner| !winner.joint_open),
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
    });
    decision.desired_state = Some(winner.desired);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::fill::conditional_share_parts;
    use super::{Cause, Caused, StatusFacts, live_status, solver_resource_exhausted};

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
}
