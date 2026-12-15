//! Legal reference actions, inventory-policy rows and published-action
//! execution. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::interval::Interval;
use super::market::Touch;
use super::model::{CommandOperation, Model};
use crate::Result;
use crate::joint::control::{Action, OrderKey, Plan};
use std::borrow::Cow;
use serde::{Deserialize, Serialize};

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
#[derive(Clone)]
pub struct ControlInputs<'a> {
    pub(crate) post_cursor: Option<usize>,
    pub(crate) volume_rate: Option<f64>,
    pub now_ns: u64,
    /// The reconciled economic wealth enclosure (positive) of the cut.
    pub(crate) economic_wealth: Option<super::interval::Interval>,
    pub(crate) isolated_basis: Option<[i128; 2]>,
    pub(crate) official_mark: &'a crate::facts::OfficialMark,
    pub inventory_lots: i64,
    pub touch: Touch,
    pub(crate) economic_bbo: Option<&'a crate::facts::Ticker>,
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
    /// Every protective Reduce the Core holds unresolved at the cut: its
    /// command unanswered, or its reduce-only order still working (not an
    /// economic command: `pending` leaves it out). Its order's obligation
    /// stays real until the venue ends it.
    pub(crate) reductions: Vec<PendingReduce>,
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
    /// A Waiting command (held unsent by the Core) has not acquired a venue
    /// obligation.
    pub waiting: bool,
    pub post: Option<(i8, i64, i64)>,
    /// The requested price (ticks) and total lots of an Amend.
    pub amend: Option<(i64, i64)>,
}

/// One protective Reduce unresolved at the cut, as the Core holds it. Its
/// venue order's id is the command id. Lots and ticks as the Core books
/// them (`Action::Reduce`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct PendingReduce {
    pub command_id: u64,
    /// +1 buys (reduces a short), −1 sells (reduces a long).
    pub side: i8,
    /// The requested quantity, lots.
    pub lots: i64,
    /// The limit price in ticks; None: a market order.
    pub limit_ticks: Option<i64>,
    /// When the Core durably attempted and sent it; None: not yet.
    pub attempted_ns: Option<u64>,
    pub sent_ns: Option<u64>,
    /// Lots the ledger has booked as filled on its order.
    pub booked_filled_lots: i64,
    /// Lots an unsettled terminal report says executed beyond the booked
    /// ones; None: the Core holds no terminal report for the order (its
    /// unreported execution is not known to the Core).
    pub unbooked_filled_lots: Option<i64>,
    /// The command's answer has arrived and its order still works at the
    /// venue (a resting reduce-only order); false: the command itself is
    /// unresolved (waiting, prepared, attempted or sent without answer).
    pub resolved: bool,
}

/// The same authoritative inventory alternatives seed the release and
/// constrain the live decision. No probability is assigned across them.
/// `core_cut_state` applies a known, unbooked protective execution itself
/// (and checks its collateral), so only the residual delta enters this cut.
pub(crate) fn inventory_cuts<'cut, 'facts>(
    inputs: &'cut ControlInputs<'facts>, work: &mut dyn super::inventory::SolverWork,
) -> Result<([i64; 2], Cow<'cut, [ControlInputs<'facts>]>)> {
    let support = inputs.unallocated.clone()?;
    let width = support[1].checked_sub(support[0]).and_then(|span| usize::try_from(span).ok())
        .and_then(|span| span.checked_add(1)).ok_or("Unknown: invalid unbooked inventory support")?;
    let applied = inputs.reductions.iter().try_fold(0_i64, |total, reduction| {
        let Some(lots) = reduction.unbooked_filled_lots else { return Ok::<_, String>(total) };
        if !matches!(reduction.side, -1 | 1) || lots < 0 {
            return Err("Unknown: invalid unbooked protective reduction".into());
        }
        total.checked_add(i64::from(reduction.side) * lots)
            .ok_or_else(|| "Unknown: unbooked reduction overflow".to_string())
    })?;
    work.charge(width)?;
    if support == [applied, applied] {
        return Ok((support, Cow::Borrowed(std::slice::from_ref(inputs))));
    }
    super::inventory::reserve_solver_items::<ControlInputs<'_>>(work, width)?;
    let mut cuts = Vec::new();
    cuts.try_reserve_exact(width)
        .map_err(|_| super::inventory::allocation_refused(work, "solver resource exhausted: inventory support"))?;
    for delta in support[0]..=support[1] {
        let mut cut = inputs.clone();
        cut.inventory_lots = delta.checked_sub(applied).and_then(|rest| inputs.inventory_lots.checked_add(rest))
            .ok_or("Unknown: unbooked inventory overflow")?;
        cuts.push(cut);
    }
    Ok((support, Cow::Owned(cuts)))
}

impl ControlInputs<'_> {
    /// Commands of `operation` the cut's request windows still admit
    /// before the first of them resets: the fewest over the windows that
    /// charge it, with the pending-command capacity. Hard legal domain
    /// (§6.1 request quota). Unknown when a window lacks its server-counter
    /// baseline: a decision that sends at this cut is then Unknown, never
    /// one that ignores the windows.
    pub(crate) fn admitted(&self, operation: CommandOperation) -> Result<u64> {
        let windows = self.request_windows.as_ref()
            .map_err(|reason| format!("Unknown: request windows unavailable at the decision cut: {reason}"))?;
        Ok(windows
            .iter()
            .filter_map(|window| window.admits(operation))
            .fold(u64::from(self.request_headroom), u64::min))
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
    /// A protective Cancel (`EconomicQualification::QueueLawMissing`).
    Cancel {
        order_id: u64,
    },
    /// A joint command plan: at most one leg per side (§2 the select joint
    /// enumeration over Post, Cancel and Amend on both sides).
    Joint {
        legs: Vec<JointLeg>,
    },
}

/// One side's command of a joint candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JointLeg {
    Post { side: i8, price_ticks: i64, lots: i64 },
    Cancel { order_id: u64 },
    Amend { order_id: u64, price_ticks: i64, total_lots: i64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub label_style: CandidateLabelStyle,
    pub kind: CandidateKind,
    pub plan: Plan,
    pub risk_increasing: bool,
}

/// How a candidate's display label is chosen. The label itself is formatted
/// only when a decision is reported, rather than for every reference quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateLabelStyle {
    Action,
    /// a0 with a working order or command: keep the obligations.
    Keep,
    /// a0 with none: no request.
    Wait,
}

impl Candidate {
    pub fn label(&self) -> String {
        match self.label_style {
            CandidateLabelStyle::Action => candidate_label(&self.kind),
            CandidateLabelStyle::Keep => "keep".into(),
            CandidateLabelStyle::Wait => "wait".into(),
        }
    }
}

/// The type of evidence recorded when a candidate or search region is left
/// out. Formatting is deferred to the reporting path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OmissionCode {
    /// A dependency of the plan has no applicable law or value.
    UnvaluedModel,
    /// The decision's resources ended the enumeration.
    SearchBudgetEnded,
    PositiveBoundReached,
    /// The plan is not executable at the cut (quota, mandate, quote gate,
    /// reachable inventory) or not valued at every inventory of the support.
    CandidateRejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum OmissionSubject {
    Candidate(CandidateKind),
    /// The enumeration of the cut's plans, ended by the decision's
    /// resources: the plans valued before it keep their B.
    Search,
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
            OmissionSubject::Search => "search".into(),
        }
    }

    pub fn reason(&self) -> String {
        self.detail.to_string()
    }

    /// Whether the omitted plan posts on `side` (+1 bid, −1 ask).
    pub fn is_post_side(&self, side: i8) -> bool {
        matches!(&self.subject, OmissionSubject::Candidate(CandidateKind::Joint { legs })
            if legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: posted, .. } if *posted == side)))
    }
}

/// One valued plan of a decision: its advantage over the baseline. The
/// fill forecasts its labels are measured against are formed off the
/// decision path from the cut the decision read
/// (`State::decision_fill_forecasts`).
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
}

/// P(F_b > 0, F_a > 0) and E[F_b F_a] (lots²) of a step's two orders.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointFillForecast {
    pub probability: f64,
    pub lots: f64,
    /// The solve's error bound of both (`FillForecastMoments::error`).
    pub error: f64,
}

/// One order's frozen fill forecast at a decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderFillForecast {
    pub side: i8,
    pub order_id: u64,
    pub generation: u64,
    pub price_ticks: i64,
    pub lots: i64,
    /// The mid (ticks) at the cut the label's price change is measured from.
    pub reference_ticks: f64,
    /// The label's endpoint (the decision's review time).
    pub endpoint_ns: u64,
    pub corrected: Option<FillForecastMoments>,
    /// Removal odds 1 (no private queue calibration).
    pub base: Option<FillForecastMoments>,
}

pub use super::forecast::ForecastRefusal;

/// Background predictions and the individual failures that prevented them.
#[derive(Debug, Clone)]
pub struct FillForecastOutcome {
    pub orders: Vec<OrderFillForecast>,
    pub joint: Option<JointFillForecast>,
    pub corrected_error: Option<String>,
    pub base_error: Option<String>,
    /// Why each forecast is Unknown, when it is.
    pub corrected_refusal: Option<ForecastRefusal>,
    pub base_refusal: Option<ForecastRefusal>,
    /// The corrected forecast stands but its tilt response could not be
    /// formed (`forecast::JointStepForecast::response_refusal`): why.
    pub response_refusal: Option<ForecastRefusal>,
    /// The queue states the counted orders can pass through
    /// (`forecast::queue_states`); zero without an order to forecast.
    pub queue_states: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillForecastMoments {
    pub probability: f64,
    pub lots: f64,
    pub lots_squared: f64,
    /// E[F·(M_end − M_cut)], lots × ticks.
    pub lot_mark_ticks: f64,
    /// ∂E[F·(M_end − M_cut)]/∂θ_s (own bids, own asks) at the fill price
    /// tilt θ⁰ the forecast's law applied, lots² × ticks², and that θ⁰
    /// (`ProductionLaw::fill_tilt`, the model's identified tilt): the window
    /// response the Learner fits the private price tilt against. The
    /// production-law (corrected) forecast only.
    pub lot_mark_sensitivity: Option<[f64; 2]>,
    pub applied_tilt: Option<[f64; 2]>,
    /// The sup-norm error bound the solve reports for the probability, the
    /// lots and the lots² (at most `order_fill_forecasts`' resolution): the
    /// Learner's realizability check admits exactly this, besides rounding.
    pub error: f64,
    /// P(F > 0) at every horizon up to the label endpoint: the survival of
    /// a step an own command ends before it (the corrected and the base
    /// forecast each, where their solve traced it).
    #[serde(deserialize_with = "Option::deserialize")]
    pub trace: Option<FillTrace>,
}

/// The probability column of a fill forecast along its uniformized steps:
/// with Λ = `rate`, P(F_t > 0) = Σ_n Pois(n; Λt) v_n for t up to the solved
/// horizon (`kernel::moments::Trace`), v_n = P(F > 0 after n steps). The
/// fill count only grows, so v_n does not decrease: it is kept as a step
/// function, an entry (n, v) where it has risen by more than `resolution`
/// (the solve's own error bound) since the last kept one, read from below.
/// Its size is at most 1/resolution and at most the steps solved
/// (`steps`), whichever is smaller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillTrace {
    pub rate: f64,
    pub steps: u32,
    pub resolution: f64,
    pub levels: Vec<(u32, f64)>,
}

impl FillTrace {
    /// The step function of `values` (non-decreasing up to rounding) at
    /// `resolution`.
    pub fn compressed(rate: f64, values: &[f64], resolution: f64) -> Option<Self> {
        let steps = u32::try_from(values.len()).ok()?;
        let mut levels: Vec<(u32, f64)> = Vec::new();
        for (n, &value) in values.iter().enumerate() {
            if levels.last().is_none_or(|(_, kept)| value - kept > resolution) {
                levels.push((n as u32, value));
            }
        }
        (!levels.is_empty() && resolution.is_finite() && resolution >= 0.0)
            .then_some(Self { rate, steps, resolution, levels })
    }

    /// P(F_t > 0) at `seconds` from the cut, and its error: the Poisson
    /// mass past the solved steps (each value is a probability) plus the
    /// step function's resolution. None for a negative or non-finite time.
    pub fn probability_within(&self, seconds: f64) -> Option<(f64, f64)> {
        if !(seconds.is_finite() && seconds >= 0.0 && self.rate.is_finite() && self.rate >= 0.0) || self.levels.is_empty() {
            return None;
        }
        let mean = self.rate * seconds;
        let (mut value, mut mass) = (0.0, 0.0);
        let mut level = 0;
        for n in 0..self.steps {
            while self.levels.get(level + 1).is_some_and(|(start, _)| *start <= n) {
                level += 1;
            }
            let (weight, _) = super::value::poisson_pmf(u64::from(n), mean);
            value += weight * self.levels[level].1;
            mass += weight;
        }
        Some((value.clamp(0.0, 1.0), (1.0 - mass).max(0.0) + self.resolution))
    }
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
        match &candidate.kind {
            CandidateKind::Keep => Ok(self.clone()),
            CandidateKind::Joint { legs } => self.propose_joint(inputs, candidate, legs),
            &CandidateKind::Cancel { order_id } => {
                let mut target = self.clone();
                let index = self.working_order_index(inputs, order_id)?;
                target.orders.remove(index);
                // The old order remains executable until cancellation is confirmed.
                Ok(target)
            }
        }
    }

    /// A joint target: each leg moves its own side, against the commands
    /// of the plan in order (one per leg), with the reachable inventory
    /// widened by every added lot.
    fn propose_joint(&self, inputs: &ControlInputs<'_>, candidate: &Candidate, legs: &[JointLeg]) -> Result<Self> {
        if legs.is_empty() || legs.len() > 2 || legs.len() != candidate.plan.commands.len() {
            return Err("joint target has no command per leg".into());
        }
        let mut target = self.clone();
        let mut touched = [false; 2];
        for (leg, command) in legs.iter().zip(&candidate.plan.commands) {
            let (quote, extra) = match (leg, &command.action) {
                (&JointLeg::Cancel { order_id }, Action::Cancel { key }) if key.id == order_id => {
                    let index = target.working_order_index(inputs, order_id)?;
                    let removed = target.orders.remove(index);
                    let side = usize::from(removed.side > 0);
                    if std::mem::replace(&mut touched[side], true) {
                        return Err("joint target moves one side twice".into());
                    }
                    continue;
                }
                (&JointLeg::Post { side, price_ticks, lots }, Action::Post { key, side: s, price, lots: l })
                    if (side, price_ticks, lots) == (*s, *price, *l) =>
                {
                    if target.orders.iter().any(|order| order.key.id == key.id) {
                        return Err("joint post reuses a working order identity".into());
                    }
                    (DesiredQuote { key: *key, side, price_ticks, remaining_lots: lots }, lots)
                }
                (&JointLeg::Amend { order_id, price_ticks, total_lots }, Action::Amend { key, new_generation, price, total_lots: t })
                    if key.id == order_id && (price_ticks, total_lots) == (*price, *t) =>
                {
                    let index = target.working_order_index(inputs, order_id)?;
                    let previous = target.orders.remove(index);
                    let filled = inputs.orders.iter()
                        .find(|order| order.order_id == order_id && order.generation == previous.key.generation)
                        .ok_or("missing amendment working order")?.filled_lots;
                    let remaining_lots = total_lots.checked_sub(filled).ok_or("amendment quantity overflow")?;
                    if *new_generation != previous.key.generation.checked_add(1).ok_or("order generation overflow")? {
                        return Err("joint amendment skips a generation".into());
                    }
                    let extra = remaining_lots.saturating_sub(previous.remaining_lots).max(0);
                    (DesiredQuote {
                        key: OrderKey { id: order_id, generation: *new_generation },
                        side: previous.side, price_ticks, remaining_lots,
                    }, extra)
                }
                _ => return Err("joint target leg differs from its command".into()),
            };
            if !matches!(quote.side, -1 | 1) || quote.price_ticks <= 0 || quote.remaining_lots <= 0 {
                return Err("invalid desired quote".into());
            }
            let side = usize::from(quote.side > 0);
            if std::mem::replace(&mut touched[side], true) || target.orders.iter().any(|other| other.side == quote.side) {
                return Err("joint target exceeds one quote per side".into());
            }
            target.reachable_inventory_lots[side] = target.reachable_inventory_lots[side]
                .checked_add(i64::from(quote.side) * extra)
                .ok_or("desired exposure overflow")?;
            target.orders.push(quote);
        }
        if target.orders.len() > 2 {
            return Err("ordinary target exceeds one quote per side".into());
        }
        target.orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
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
        // Per side: nothing, a Post, a Cancel, or an Amend of the same order.
        let mut actions = Vec::with_capacity(expected.commands.len());
        for side in [1i8, -1] {
            let old: Vec<_> = removed.iter().filter(|quote| quote.side == side).collect();
            let new: Vec<_> = added.iter().filter(|quote| quote.side == side).collect();
            match (old.as_slice(), new.as_slice()) {
                ([], []) => {}
                ([], [quote]) => actions.push(Action::Post {
                    key: quote.key.clone(),
                    side: quote.side,
                    price: quote.price_ticks,
                    lots: quote.remaining_lots,
                }),
                ([quote], []) => actions.push(Action::Cancel { key: quote.key.clone() }),
                ([old], [new]) if old.key.id == new.key.id => {
                    let working_order = inputs
                        .orders
                        .iter()
                        .find(|order| order.order_id == old.key.id && order.generation == old.key.generation)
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
    /// The staged law the chosen plan (the baseline without one) was valued
    /// on at the decision cut, for the decision's own consumers (fill
    /// forecasts): runtime only, not part of the record.
    #[serde(skip)]
    pub(crate) chosen_states: Option<Vec<super::pipeline::Branch>>,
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
    pub economic_qualification: EconomicQualification,
    /// Coverage of the live direct enumeration (§6.1).
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_scan: Option<LiveScanCoverage>,
    /// Present when unbooked executions leave the cut's inventory within a
    /// support: every plan was valued at each inventory of it and
    /// `Evaluated::score` holds its least advantage interval (§2).
    #[serde(deserialize_with = "Option::deserialize")]
    pub outcome_support: Option<OutcomeSupport>,
    /// The winner's full action-advantage interval under the shared model.
    #[serde(deserialize_with = "Option::deserialize")]
    pub advantage: Option<AdvantageBound>,
    /// The live selection's state labels (final design §6.1, `LiveStatus`); None
    /// where no live scan ran.
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_status: Option<LiveStatus>,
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

/// The state labels of one live selection (final design §6.1). A positive advantage
/// can stand with an unproven global ranking and with an incomplete
/// search; uncovered candidates or an advantage whose sign the error
/// cannot fix are never reported as no positive edge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveStatus {
    /// A command was chosen with Â − ε > 0 against a certified ε.
    pub positive_economic_advantage: bool,
    /// A winner whose ordering is not proven: the search is incomplete,
    /// a plan's dependency is unidentified, or another valued plan's
    /// greatest advantage reaches the winner's lower bound.
    pub ranking_unproven: bool,
    /// The decision's resources ended the enumeration before every legal
    /// plan of the covered domain was reached.
    pub search_incomplete: bool,
    /// A dependency lacks applicable model support for some candidate.
    pub model_unidentified: bool,
    /// Some candidate's sign is not known: a possible positive advantage
    /// within its error, a sign on either side of an error that is an
    /// empirical estimate and no certificate, or a valuation whose
    /// arithmetic failed.
    pub numerical_unresolved: bool,
    /// Of `numerical_unresolved`, per side (ask 0, bid 1, as the operating
    /// report indexes sides): a valued plan posting on that side whose sign
    /// is not known. Read before the decision keeps only its chosen plan
    /// (`retain_execution_evidence`), so the per-side no-quote time of §6.3
    /// 数值未分辨 has a structured source.
    pub numerical_unresolved_posts: [bool; 2],
    /// Every legal plan of the covered domain was reached and identified,
    /// and none has a possible positive advantage.
    pub no_positive_edge: bool,
}

impl Decision {
    pub fn candidate_count(&self) -> usize {
        self.evaluated_count.unwrap_or(self.evaluated.len())
    }

    pub fn omitted_count(&self) -> usize {
        self.omission_count.unwrap_or(self.omissions.len())
    }



    pub(crate) fn retain_execution_evidence(&mut self) {
        // The selected candidate owns the risk authorization and command
        // forecast. Counts feed telemetry.
        if self.evaluated.len() > 2 && self.baseline == 0 {
            self.evaluated_count.get_or_insert(self.evaluated.len());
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














fn candidate_label(kind: &CandidateKind) -> String {
    match *kind {
        CandidateKind::Keep => "keep".into(),
        CandidateKind::Cancel { order_id } => format!("cancel-{order_id}"),
        CandidateKind::Joint { ref legs } => legs.iter().map(|leg| match *leg {
            JointLeg::Post { side, price_ticks, lots } => format!("post-{side}-{price_ticks}-{lots}"),
            JointLeg::Cancel { order_id } => format!("cancel-{order_id}"),
            JointLeg::Amend { order_id, price_ticks, total_lots } => format!("amend-{order_id}-{price_ticks}-{total_lots}"),
        }).collect::<Vec<_>>().join("+"),
    }
}

thread_local! {
    /// Installed once on the dedicated worker that owns the host reservation.
    pub static DECISION_SCRATCH_RELEASE: std::cell::Cell<Option<fn(u64)>> = const { std::cell::Cell::new(None) };
    /// Host budget on the calling thread, including the worker's freshness limit.
    pub static EVENT_THREAD_COMPUTE_BUDGET_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// The frozen fill forecasts of a decision's chosen plan (Keep when no
/// plan was chosen), for its labels (final design §6.3): the plan staged
/// at the decision's cut, and each order present after it forecast to its
/// first print or touch shift under the production law and the base law
/// (ω = 1), the two-sided joint when both sides have one. Computed
/// off the decision path, by the Learner's thread on the same Core state
/// the decision read; a forecast that cannot be formed leaves the label
/// missing and never touches the decision.
type FillTargets = [Option<(crate::joint::control::OrderKey, i64, u64)>; 2];

fn decision_fill_targets(inputs: &ControlInputs<'_>, decision: &Decision) -> Result<(Option<[i64; 2]>, FillTargets)> {
    let plan = match decision.choice {
        Choice::Candidate(index) => &decision.evaluated.get(index).ok_or("decision choice outside its plans")?.candidate.plan,
        _ => &decision.evaluated.get(decision.baseline).ok_or("decision baseline outside its plans")?.candidate.plan,
    };
    let (core, _) = super::pipeline::core_cut_state(inputs)?;
    let mut targets = core.orders.map(|order| order.map(|order| (order.key, order.price_ticks, order.remaining)));
    for (side, pending) in core.pending.iter().enumerate() {
        if let Some(pending) = pending
            && let Some(replacement) = pending.replacement
            && !matches!(pending.kind, super::kernel::joint_fill::CommandKind::Reduce)
        {
            targets[side] = Some((pending.key, replacement.price_ticks, replacement.lots));
        }
    }
    if !plan.commands.is_empty() {
        for intent in super::pipeline::plan_intents(inputs, plan)? {
            let super::pipeline::PlanIntent::Send { side, command } = intent;
            if let Some(replacement) = command.replacement
                && !matches!(command.kind, super::kernel::joint_fill::CommandKind::Reduce)
            {
                targets[side] = Some((command.key, replacement.price_ticks, replacement.lots));
            }
        }
    }
    Ok((core.economic_bbo_atoms, targets))

}

/// Freeze identifiable exposure independently of the diagnostic solver.
pub(crate) fn fill_exposures_of_decision(inputs: &ControlInputs<'_>, decision: &Decision) -> Result<Vec<OrderFillForecast>> {
    let (bbo, targets) = decision_fill_targets(inputs, decision)?;
    let Some([bid, ask]) = bbo else { return Ok(Vec::new()) };
    let reference_ticks = (bid as f64 + ask as f64) / (2.0 * inputs.tick_atoms as f64);
    targets.into_iter().enumerate().filter_map(|(side, target)| target.filter(|(_, _, lots)| *lots > 0)
        .map(|(key, price_ticks, lots)| Ok(OrderFillForecast {
            side: if side == 0 { 1 } else { -1 }, order_id: key.id, generation: key.generation, price_ticks,
            lots: i64::try_from(lots).map_err(|_| "fill exposure quantity overflow")?,
            reference_ticks, endpoint_ns: decision.review_ns, corrected: None, base: None,
        }))).collect()
}

pub(crate) fn fill_forecasts_of_decision(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    condition_cache: &super::kernel::market_events::ConditionCache,
    decision: &Decision,
    work: &mut dyn super::inventory::SolverWork,
) -> Result<FillForecastOutcome> {
    // A robust minimum over authoritative inventories is not a
    // probability law. Neither the first inventory nor the booked one
    // licenses a point label. The caller retains the order exposures
    // independently when this conditional forecast is unidentified.
    let support = inputs.unallocated.clone()?;
    if support[0] != support[1] {
        return Err("Unknown: no point law for protective inventory alternatives".into());
    }
    let (bbo, targets) = decision_fill_targets(inputs, decision)?;
    let Some(bbo) = bbo.filter(|_| targets.iter().flatten().any(|(_, _, lots)| *lots > 0)) else {
        return Ok(FillForecastOutcome {
            orders: Vec::new(), joint: None, corrected_error: None, base_error: None,
            corrected_refusal: None, base_refusal: None, response_refusal: None, queue_states: 0,
        });
    };
    let continuation = control.continuation.as_ref();
    let table = continuation.released.as_ref().ok_or("Unknown: the decision read no released value table")?;
    if table.merged_memory_mass.is_some() {
        return Err("Unknown: merged Hawkes cash bounds do not identify joint fill or price forecasts".into());
    }
    let mark = continuation.official_mark_risk.as_ref()
        .ok_or("Unknown: the release lacks its Official Mark risk evidence")?;
    let law = super::kernel::market_events::ProductionLaw::from_model(
        model, mark, inputs.tick_atoms, &table.condition_partition, Some(condition_cache), work,
    )?;
    // The law the decision valued (`Decision::chosen_states`); staged
    // here only for a decision that did not keep it.
    let staged_states = match &decision.chosen_states {
        Some(states) => Cow::Borrowed(states.as_slice()),
        None => {
            // A restored decision has no runtime-only staged states.
            // Reconstruct the same singleton cut, including a known fill.
            let phases = super::pipeline::CommandPhases {
                laws: [&law.frozen.phases[0], &law.frozen.phases[1], &law.frozen.phases[2]],
                fill_fee: super::reward::MakerFee::new(inputs.contract, inputs.now_ns)
                    .and_then(|fee| fee.with_fee_residual_law(&model.execution.fee_residual)).ok(),
            };
            let condition = super::pipeline::cut_condition(inputs, &law.chain.0, &model.market.parameters)?;
            let chosen = match decision.choice { Choice::Candidate(index) => index, _ => decision.baseline };
            let plan = &decision.evaluated.get(chosen).ok_or("decision choice outside its plans")?.candidate.plan;
            let (_, cuts) = inventory_cuts(inputs, work)?;
            Cow::Owned(super::pipeline::stage(
                &cuts[0], condition, (!plan.commands.is_empty()).then_some(plan), &phases, work,
            )?.states)
        }
    };
    let corrected = law.as_law();
    let base_queue = law.queue.map(|queue| crate::control::model::QueueRemovalLaw { ahead_odds: 1.0, ..queue.clone() });
    let mut base = law.as_law();
    base.queue = base_queue.as_ref();
    let endpoint_ns = decision.review_ns;
    let seconds = endpoint_ns.checked_sub(inputs.now_ns).filter(|span| *span > 0)
        .ok_or("the label endpoint does not follow the decision")? as f64 / 1e9;
    // The forecast's rows are priced by the release's one constructor
    // (`RowEconomics::ordinary`, as `release_from_facts`) at the release's
    // own instant: its continuation's valid_from, the cut it was solved at.
    let (economics, _fee_schedule_until_ns) = super::kernel::generator::RowEconomics::ordinary(
        inputs.contract, model, inputs.tick_atoms, continuation.valid_from_ns,
    )?;
    order_fill_forecasts(&staged_states, targets, bbo, &corrected, &base, &economics, seconds, endpoint_ns, work)
}

/// Optimize one executable command against Wait or Keep using one live review.
pub(crate) fn optimize_live_quotes(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    latest_review_ns: u64,
    started: std::time::Instant,
    check_solver_resources: fn(usize) -> Result<()>,
    // The last committed decision's winner (`Decision::chosen`): visited
    // right after Keep/Wait where still compatible (final design "联合报价搜索",
    // `decide::previous_plan`).
    previous_winner: Option<&Candidate>,
    // The engine's send-boundary checks of a plan at the review deadline,
    // charged to the decision's work.
    quote_legal: impl Fn(&Plan, u64, &mut dyn super::inventory::SolverWork) -> Result<()>,
) -> Result<Decision> {
    let room_ns = latest_review_ns
        .checked_sub(inputs.now_ns)
        .filter(|elapsed| *elapsed > 0)
        .ok_or("published reference review deadline has elapsed")?;
    // The decision runs on the event thread, which must also renew its writer
    // lease; its compute time is bounded by that host budget as well.
    let budget_ns = EVENT_THREAD_COMPUTE_BUDGET_NS.with(std::cell::Cell::get);
    // Only a positive remaining budget starts the economic search; without
    // one the decision is Unknown (no fabricated completed decision), and
    // due obligations are served by the protective path, which does not
    // depend on it.
    if budget_ns == 0 {
        return Err("Unknown: no event-thread decision budget remains".into());
    }
    let mut work = super::inventory::ResourceLimitedWork::new(
        control
            .continuation
            .inventory_boundary
            .maximum_solver_work,
        check_solver_resources,
        started,
        std::time::Duration::from_nanos(room_ns.min(budget_ns)),
    )?;
    if let Some(release) = DECISION_SCRATCH_RELEASE.get() {
        work = work.with_scratch_release(release);
    }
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
        },
        score: Interval::point(0.0),
        elapsed_seconds,
    });
    let mut decision = Decision {
        now_ns: inputs.now_ns,
        model_sha256: model.sha256()?,
        basis_sha256: control.sha256()?,
        evaluated_count: None,
        chosen_states: None,
        omission_count: None,
        evaluated,
        baseline: 0,
        choice: Choice::Baseline,
        desired_state: Some(working.clone()),
        review_ns,
        omissions: Vec::with_capacity(4),
        economic_qualification: EconomicQualification::NotApplicable,
        live_scan: None,
        outcome_support: None,
        advantage: None,
        live_status: None,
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
        let continuation = control.continuation.as_ref();
        let check_reachable = |state: &DesiredState| {
            continuation.check_portfolio(inputs.inventory_lots, state.reachable_inventory_lots)
        };
        check_reachable(&working)?;
        if only_wait {
            return Ok(());
        }
        // An exact settled-flat publication supports waiting. A resting
        // order requires a continuation that covers its obligations.
        let Some(table) = continuation.released.as_ref() else {
            if inputs.orders.iter().any(|order| order.remaining_lots > 0) {
                return Err("Unknown: no applicable continuation for a resting order at this cut".into());
            }
            return Ok(());
        };
        // Every legal joint plan at the cut, valued on the one release
        // (`decide::decide`: Q = j + wᵀV, B = A − ε_num, largest positive B).
        let phases = super::pipeline::CommandPhases {
            laws: table.command_phases.each_ref(),
            fill_fee: super::reward::MakerFee::new(inputs.contract, inputs.now_ns)
                .and_then(|fee| fee.with_fee_residual_law(&model.execution.fee_residual)).ok(),
        };
        let rates = super::condition::intensities(&model.market.parameters, &inputs.memory_h, &inputs.features)?;
        let condition = table.condition_partition.project(&rates)?;
        if let Some(bound) = table.merged_memory_mass {
            super::condition::projection::check_memory(&model.market.parameters, &inputs.memory_h, bound)?;
        }
        if table.condition_partition.boxes.len() > 1 {
            let horizon = continuation.funding_evidence.as_ref().ok_or("Unknown: missing decay horizon")?
                .disposal_cutoff_ns.checked_sub(continuation.valid_from_ns).ok_or("invalid decay horizon")?;
            if table.condition_partition.projection_risks(&model.market.parameters, &inputs.memory_h, &inputs.features,
                ((horizon as f64).next_up() / 1e9).next_up())? != (false, false) {
                return Err("Unknown: decay or compound jump crosses a released cell".into());
            }
        }
        let lattice = &continuation.inventory_boundary.inventory_lattice;
        let decision_law = super::decide::DecisionLaw {
            phases: &phases,
            condition,
            domain: super::reference::Domain {
                quote_sides: [inputs.bid_lots.is_some(), inputs.ask_lots.is_some()],
                maximum_inventory_lots: lattice.start().unsigned_abs().max(lattice.end().unsigned_abs()),
                depth: super::reference::Domain::depth_at_cut(inputs, model.execution.queue_removal.as_ref()),
            },
        };
        // Executable here: the engine's quote gate, and resting orders and
        // reachable inventory inside the released lattice (checked before
        // staging; a refused plan is outside the legal domain).
        let legal = |candidate: &Candidate, work: &mut dyn super::inventory::SolverWork| -> Result<()> {
            quote_legal(&candidate.plan, review_ns, work)?;
            check_reachable(&working.propose(inputs, candidate)?)
        };
        // The inventory at the cut (`State::unallocated_inventory_lots`):
        // an unsettled terminal report shifts it by its exact unbooked
        // quantity (a point: no worst case is taken over it); the possible
        // fills of protective reduce-only orders and Reduce commands widen
        // it to an authoritative interval the economic model has no law
        // over (protection is independent of the model, §2), the one case
        // where B is the least over the support. Every quantity the Trader
        // holds a conditional belief over (FIFO position, command phase) is
        // integrated in the staged law S_a instead (max E[Q], not E[max Q]).
        let (support, cuts) = inventory_cuts(inputs, &mut work)?;
        let selection = super::decide::decide_over_support(&cuts, &decision_law, table, previous_winner, &legal, true, &mut work)?;
        let stop_code = selection.search_ended.as_deref().map(|reason| match reason {
            super::decide::POSITIVE_END => OmissionCode::PositiveBoundReached,
            super::decide::UNSUPPORTED_POSTS => OmissionCode::UnvaluedModel,
            _ => OmissionCode::SearchBudgetEnded,
        });
        decision.live_scan = Some(LiveScanCoverage::of(
            &selection.coverage, stop_code == Some(OmissionCode::SearchBudgetEnded),
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        ));
        if support != [0, 0] {
            decision.outcome_support = Some(OutcomeSupport {
                inventory: support,
                valuations: u32::try_from(cuts.len()).unwrap_or(u32::MAX),
            });
        }
        let search_ended = selection.search_ended.is_some();
        if let (Some(reason), Some(code)) = (&selection.search_ended, stop_code) {
            decision.omissions.push(Omission::text(OmissionSubject::Search, code, reason.clone()));
        }
        let model_unidentified = selection.model_unidentified
            || stop_code == Some(OmissionCode::UnvaluedModel);
        decision.evaluated_count = Some(selection.valued_count);
        decision.omission_count = Some(selection.omitted_count);
        for (candidate, reason) in selection.omitted {
            let unknown = reason.starts_with("Unknown");
            let code = if unknown { OmissionCode::UnvaluedModel } else { OmissionCode::CandidateRejected };
            decision.omissions.push(Omission::text(OmissionSubject::Candidate(candidate.kind), code, reason));
        }
        // The streaming scan retains only the baseline and its winner.
        // Both fit the original decision buffer. Do not ask an exhausted
        // search budget to re-admit already owned plans and states.
        if selection.valued.len() > decision.evaluated.capacity() {
            return Err("unexpected non-streaming live selection".into());
        }
        let numerical_unresolved = selection.numerical_unresolved;
        let numerical_unresolved_posts = selection.numerical_unresolved_posts;
        let positive = selection.choice.is_some();
        // Plans the quote gate, quota or reachable lattice refuse are
        // outside the legal domain: not a gap of the search.
        // A geometric shortcut can exhaust the released rows without
        // exhausting the legal quote domain. Never report that as a loss.
        let search_incomplete = search_ended || selection.coverage.sides.iter().any(|s| s.uncovered > 0);
        let ranking_unproven = selection.choice.is_some_and(|position| {
            let winner = selection.valued[position].bound();
            search_incomplete || model_unidentified || selection.runner_up_upper >= winner
        });
        decision.chosen_states = if cuts.len() != 1 {
            None
        } else if selection.choice.is_some() {
            selection.best_states
        } else {
            selection.baseline_states
        };
        if let Some(position) = selection.choice {
            let valued = &selection.valued[position];
            decision.choice = Choice::Candidate(position);
            decision.desired_state = Some(working.propose(inputs, &valued.candidate)?);
            decision.economic_qualification = EconomicQualification::PositiveEstimatedAdvantage;
            let score = super::decide::advantage_interval(valued)?;
            decision.advantage = Some(AdvantageBound {
                lower_bound: score.lower,
                upper_bound: score.upper,
            });
        }
        decision.evaluated.clear();
        for valued in selection.valued {
            let score = super::decide::advantage_interval(&valued)?;
            decision.evaluated.push(Evaluated { candidate: valued.candidate, score, elapsed_seconds });
        }
        decision.live_status = Some(LiveStatus {
            positive_economic_advantage: positive,
            ranking_unproven,
            search_incomplete,
            model_unidentified,
            numerical_unresolved,
            numerical_unresolved_posts,
            no_positive_edge: selection.valued_count > 1 && !positive
                && !search_incomplete && !model_unidentified && !numerical_unresolved,
        });
        Ok(())
    })();
    if let Err(reason) = execute {
        decision.choice = Choice::Unknown(reason);
        decision.desired_state = None;
    }
    Ok(decision)
}





/// Coverage of the live direct enumeration (§6.1: evaluated, eligible and
/// uncovered counts). Plan counts saturate at u64::MAX. Sides are indexed
/// ask 0, bid 1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveScanCoverage {
    /// Next sparse tuple on resource interruption. Only an ordering hint.
    #[serde(deserialize_with = "Option::deserialize")]
    pub next_post: Option<usize>,
    /// Plans of the covered legal domain: the baseline, every one-sided
    /// command and every pair whose prices do not cross.
    pub plans_domain: u64,
    /// Plans the enumeration reached: valued, or omitted with a reason.
    pub plans_visited: u64,
    /// Plans skipped under one upper bound for the remaining region.
    pub plans_bounded: u64,
    /// Plans the quote gate, request quota, mandate or reachable lattice
    /// refused; of them, those the request windows refused now.
    pub plans_refused: u64,
    pub plans_quota_refused: u64,
    /// Plans valued after the baseline, one- and two-sided.
    pub quantities_valued: u64,
    /// Passive prices of both sides whose every legal size was valued.
    pub prices_valued: u32,
    /// Passive prices of both sides with a legal size not reached.
    pub prices_uncovered: u32,
    /// The decision budget ended the enumeration.
    pub budget_ended: bool,
    pub elapsed_ns: u64,
    pub posts: [PostSideCoverage; 2],
    /// Two-sided plans valued, and of the domain.
    pub pair_quantities_valued: u64,
    pub pair_quantities_domain: u64,
}

impl LiveScanCoverage {
    fn of(coverage: &super::decide::Coverage, budget_ended: bool, elapsed_ns: u64) -> Self {
        let post = |side: &super::decide::SideCoverage| PostSideCoverage {
            prices: side.prices, valued: side.valued, no_legal_quantity: side.no_legal_quantity, uncovered: side.uncovered,
            refused: side.refused, lawless: side.lawless, sizes_beyond_room: side.sizes_beyond_room,
            covered_depth_ticks: side.covered_depth_ticks,
        };
        Self {
            next_post: coverage.next_post,
            plans_domain: coverage.plans,
            plans_visited: coverage.visited,
            plans_bounded: coverage.bounded,
            plans_refused: coverage.refused,
            plans_quota_refused: coverage.quota_refused,
            quantities_valued: coverage.valued.saturating_sub(1),
            prices_valued: coverage.sides[0].valued.saturating_add(coverage.sides[1].valued),
            prices_uncovered: coverage.sides[0].uncovered.saturating_add(coverage.sides[1].uncovered),
            budget_ended,
            elapsed_ns,
            // The report indexes the ask 0, the bid 1; the decision bid 0, ask 1.
            posts: [post(&coverage.sides[1]), post(&coverage.sides[0])],
            pair_quantities_valued: coverage.pairs_valued,
            pair_quantities_domain: coverage.pairs,
        }
    }
}

/// What became of one side's passive prices in a live enumeration. `prices`
/// is every covered price with a law; `valued` and `no_legal_quantity` are
/// disjoint, `uncovered` counts prices with a legal size not reached.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostSideCoverage {
    pub prices: u32,
    /// Every legal size valued as a one-sided plan.
    pub valued: u32,
    /// No legal size: the mandate capacity or inventory room is below the
    /// venue minimum at the price.
    pub no_legal_quantity: u32,
    /// A legal size the enumeration did not reach (deadline or budget).
    pub uncovered: u32,
    /// A size the quote gate, request quota or reachable lattice refused.
    pub refused: u32,
    /// Legal prices inside the covered book with no queue law on the side:
    /// outside the covered domain.
    pub lawless: u32,
    /// Sizes the venue and mandate admit above the inventory room.
    pub sizes_beyond_room: u64,
    /// Ticks behind the best through which the side's depth has a law.
    pub covered_depth_ticks: u64,
}

/// The support of the inventory at the cut when the possible fills of
/// protective reduce-only orders or Reduce commands leave it in an
/// authoritative interval without a law in the economic model (§2;
/// unsettled terminal reports only shift it by their exact quantity):
/// every plan is valued at each inventory of it, paired with the baseline
/// there, and its B is the least over them.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutcomeSupport {
    /// Lots added to the booked inventory, [lower, upper].
    pub inventory: [i64; 2],
    /// Inventories valued per plan.
    pub valuations: u32,
}









/// The forecasts of every order the staged plan leaves working on a side
/// (a pending Post or Amend's requested order, else the resting order),
/// jointly, under both laws, and for two orders their joint fill in the
/// step under the production law. Each unavailable prediction is omitted
/// while the order exposure and any successful prediction remain available.
fn order_fill_forecasts(
    states: &[super::pipeline::Branch],
    targets: [Option<(crate::joint::control::OrderKey, i64, u64)>; 2],
    [bid, ask]: [i64; 2],
    corrected: &dyn super::kernel::generator::EventLaw, base: &dyn super::kernel::generator::EventLaw,
    economics: &super::kernel::generator::RowEconomics<'_>, seconds: f64, endpoint_ns: u64,
    work: &mut dyn super::inventory::SolverWork,
) -> Result<FillForecastOutcome> {
    let tick_atoms = economics.tick_atoms;
    // No fixed resolution: each forecast is solved to the arithmetic's own
    // level within the work and memory it is admitted, and reports the
    // error it reached (`FillForecastMoments::error`), which the Learner's
    // realizability check admits. Refused resources leave it Unknown.
    let reference_ticks = (bid as f64 + ask as f64) / (2.0 * tick_atoms as f64);
    let working: Vec<_> = targets.into_iter().enumerate().filter_map(|(side, order)| {
        order.filter(|&(_, _, lots)| lots > 0).map(|(key, price, lots)| (side, key, price, lots))
    }).collect();
    let orders: Vec<_> = working.iter().map(|&(side, key, _, lots)| (side, key, lots)).collect();
    // The corrected (production) law's forecast carries the tilt response
    // the private price tilt is fitted against; the base law's does not.
    let solve = |law: &dyn super::kernel::generator::EventLaw, response: bool, work: &mut dyn super::inventory::SolverWork| {
        let staged = states.iter().map(|branch| (branch.state, branch.mass));
        super::forecast::fill_forecast(law, staged, &orders, seconds, economics, response, work)
    };
    let (corrected, corrected_failure) = match solve(corrected, true, work) {
        Ok(forecast) => (Some(forecast), None),
        Err(failure) => (None, Some(failure)),
    };
    let (base, base_failure) = match solve(base, false, work) {
        Ok(forecast) => (Some(forecast), None),
        Err(failure) => (None, Some(failure)),
    };
    let response_refusal = corrected.as_ref().and_then(|forecast| forecast.response_refusal);
    let joint = corrected.as_ref().and_then(|forecast| {
        let error = forecast.orders.iter().map(|order| order.error).fold(0.0, f64::max);
        forecast.joint.map(|(probability, lots)| JointFillForecast { probability, lots, error })
    });
    let mut corrected = corrected.into_iter().flat_map(|forecast| forecast.orders);
    let mut base = base.into_iter().flat_map(|forecast| forecast.orders);
    let mut forecasts = Vec::with_capacity(working.len());
    for (side, key, price_ticks, lots) in working {
        forecasts.push(OrderFillForecast {
            side: if side == 0 { 1 } else { -1 },
            order_id: key.id, generation: key.generation, price_ticks,
            lots: i64::try_from(lots).map_err(|_| "forecast lots overflow")?,
            reference_ticks, endpoint_ns,
            corrected: corrected.next(),
            base: base.next(),
        });
    }
    Ok(FillForecastOutcome {
        orders: forecasts, joint,
        corrected_refusal: corrected_failure.as_ref().map(|failure| failure.refusal),
        response_refusal,
        base_refusal: base_failure.as_ref().map(|failure| failure.refusal),
        corrected_error: corrected_failure.map(|failure| failure.message),
        base_error: base_failure.map(|failure| failure.message),
        queue_states: super::forecast::queue_states(states, &orders),
    })
}

/// §8 production consumers: a real cut, the production enumeration,
/// `StageCut::stage`, the released value table, `decide::decide`, and the
/// Desired → Diff transition of the winner. The table's values are the §8
/// walk-through's inputs (USDC; not market parameters), set per class of
/// the staged states and split on one feature.
#[cfg(test)]
mod tests {
    use super::*;

    /// A fill at rate λ uniformized at Λ = λ fills on the first step: the
    /// trace's steps are 0 then 1, and P(F_t > 0) = 1 − e^{−λt} at every
    /// horizon, with the omitted Poisson mass reported.
    #[test]
    fn a_fill_trace_reads_every_horizon() {
        let lambda = 2.0;
        let mut steps = vec![0.0];
        steps.extend(std::iter::repeat_n(1.0, 60));
        let trace = FillTrace::compressed(lambda, &steps, 0.0).unwrap();
        assert_eq!(trace.levels, vec![(0, 0.0), (1, 1.0)]);
        for seconds in [0.0, 0.1, 0.5, 2.0] {
            let (probability, omitted) = trace.probability_within(seconds).unwrap();
            assert!((probability - (1.0 - (-lambda * seconds).exp())).abs() < 1e-12 + omitted);
            assert!(omitted < 1e-12);
        }
        assert!(trace.probability_within(-1.0).is_none());
    }
    use crate::control::condition::ConditionPartition;
    use crate::control::decide::{self, DecisionLaw, Selection};
    use crate::control::execution::QueueBelief;
    use crate::control::kernel::generator::{ClassKey, ModelState};
    use crate::control::kernel::phases::PhaseLaw;
    use crate::control::pipeline::CommandPhases;
    use crate::control::publication::{MomentNode, ReleasedMoments, ReleasedPiece, ReleasedTable};
    use crate::control::reference::Domain;

    const END_NS: u64 = 10_000_000_000;

    struct Venue {
        mark: crate::facts::OfficialMark,
        book: crate::facts::Book,
        contract: crate::contracts::Contract,
        ticker: crate::facts::Ticker,
    }

    /// BBO `bid`/`ask` ticks (tick 1, lot 1) with `levels` displayed
    /// (price, lots, including own) inside a covered book.
    fn venue(bid: i64, ask: i64, levels: &[(i64, i64)]) -> Venue {
        let contract = crate::control::kernel::joint_fill::tests::test_contract();
        let mut book = crate::facts::Book::new(contract.limits.units.clone()).unwrap();
        book.invalid = None;
        book.coverage = Some(crate::facts::Coverage { bid_floor: bid - 10, ask_ceiling: ask + 10 });
        for &(price, lots) in levels {
            if price <= bid { book.bids.insert(price, lots); } else { book.asks.insert(price, lots); }
        }
        Venue {
            mark: crate::facts::OfficialMark::from_venue(i128::from(bid + ask) / 2, 0, 0, 1).unwrap(),
            book,
            contract,
            ticker: crate::facts::Ticker { bid, bid_quantity: 1, ask, ask_quantity: 1, receive_ns: 1 },
        }
    }

    fn resting(order_id: u64, side: i8, price_ticks: i64, remaining_lots: i64, ahead: i64) -> OrderBelief {
        OrderBelief {
            order_id, generation: 1, side, price_ticks, remaining_lots,
            queue_ahead_lots: None, same_level_ahead_lots: None, conditioned_effect_ms: None,
            queue_ahead: Some(QueueBelief::point(ahead)), queue_track: None, queue_entry: None, amend_entry: None,
            queue_entering: false, filter_refusals: Default::default(), filter_evaluations: Default::default(), filled_lots: 0, resting: true, command_pending: false, reduce_only: false,
        }
    }

    const TEST_WEALTH: f64 = 10_000.0;

    fn cut(venue: &Venue, inventory_lots: i64, orders: Vec<OrderBelief>) -> ControlInputs<'_> {
        let (bid, ask) = (venue.ticker.bid, venue.ticker.ask);
        ControlInputs {
            post_cursor: None,
            volume_rate: None,
            now_ns: 1_000,
            // 10 000 USDC of reconciled wealth against lots of ~100 USDC.
            economic_wealth: Some(super::super::interval::Interval::point(TEST_WEALTH)),
            isolated_basis: None,
            official_mark: &venue.mark,
            inventory_lots,
            touch: Touch {
                bid_ticks: bid, ask_ticks: ask, depth_lots: [0; 2], next_gap_ticks: [1; 2], next_depth_lots: [0; 2],
                mark_ticks: Interval::point(((bid + ask) / 2) as f64), mark_floor_ticks: (bid + ask) / 2,
                margin_mark_atoms: (bid + ask) / 2,
            },
            economic_bbo: Some(&venue.ticker),
            book: &venue.book,
            contract: &venue.contract,
            tick_atoms: 1,
            lot_atoms: 1,
            memory_h: Vec::new(),
            features: Vec::new(),
            orders,
            pending: Vec::new(),
            reductions: Vec::new(),
            reachable_inventory_lots: [inventory_lots; 2],
            own_price_bounds: Vec::new(),
            unallocated: Ok([0, 0]),
            bid_lots: Some(1),
            ask_lots: Some(1),
            amend_allowed: true,
            cancel_allowed: true,
            money_per_lot_tick: 0.01,
            request_headroom: 10,
            // No window charges an economic command: the pending-command
            // headroom alone bounds them.
            request_windows: Ok(Vec::new()),
            funding_review_limit_ns: END_NS,
            funding_time_support_ns: [END_NS; 2],
            next_order_id: 100,
            next_command_id: 200,
        }
    }


    /// Every command answered on sending (the venue's immediate atom).
    fn answered() -> [crate::Result<PhaseLaw>; 3] {
        std::array::from_fn(|_| Ok(PhaseLaw { immediate: [1.0, 0.0, 0.0], phases: Vec::new(), breakpoints: Vec::new() }))
    }

    /// A measure of a staged state the walk-through's values split on.
    type Measure = fn(&ModelState) -> f64;

    /// No split: every state measures 0.
    fn flat(_: &ModelState) -> f64 {
        0.0
    }

    /// The lots ahead of the resting bid (0 without one).
    fn bid_ahead(state: &ModelState) -> f64 {
        state.core.orders[0].map_or(0.0, |order| order.ahead as f64)
    }

    /// The remaining lots of the resting order on a side (0 without one).
    fn bid_remaining(state: &ModelState) -> f64 {
        state.core.orders[0].map_or(0.0, |order| order.remaining as f64)
    }

    fn ask_remaining(state: &ModelState) -> f64 {
        state.core.orders[1].map_or(0.0, |order| order.remaining as f64)
    }

    /// The release whose rows are the canonical states the cut's legal
    /// plans reach under each of `exposed` (`decide::exposure`), one row per
    /// state, each valued `value(state)`: the representation production
    /// releases.
    fn release_rows(
        cut: &ControlInputs<'_>, exposed: &[&DecisionLaw<'_>], laws: &[crate::Result<PhaseLaw>; 3], value: &dyn Fn(&ModelState) -> f64,
    ) -> ReleasedTable {
        let mut states = std::collections::BTreeSet::<ModelState>::new();
        for law in exposed {
            let mut work = usize::MAX;
            let exposure = decide::exposure(usize::MAX, &mut [0; 4], cut, law, None, &|_, _| Ok(()), &mut work).unwrap();
            states.extend(exposure.points().iter().map(|(state, _)| state.canonical()));
        }
        let rows: Vec<ModelState> = states.into_iter().collect();
        let values: Vec<f64> = rows.iter().map(value).collect();
        let n = rows.len();
        use crate::control::interval::Interval;
        use crate::control::value::reward_moments::RewardMoments;
        // The cash whose utility u(C/W) is the value: u⁻¹(v) = eᵛ − 1 for
        // v ≥ 0 and 1 − √(1 − 2v) for v < 0.
        let inverse = |v: f64| if v >= 0.0 { v.exp_m1() } else { 1.0 - (1.0 - 2.0 * v).sqrt() };
        let cash: Vec<_> = values.into_iter().map(|v| Interval::point(TEST_WEALTH * inverse(v))).collect();
        let zero = Interval::point(0.0);
        let node = |seconds: f64| MomentNode {
            seconds, at: Interval::point(seconds), poisson: Default::default(),
            moments: std::sync::Arc::new(cash.iter().map(|&c| Some(RewardMoments::deterministic(c).unwrap())).collect()),
        };
        let moments = ReleasedMoments::new(
            (0..n).map(Some).collect(), zero, zero, [0.0; 2],
            vec![node(0.0), node(END_NS as f64 / 1e9)], vec![Some(zero); n],
        ).unwrap();
        let pending_upper = moments.pending_bounds(&rows);
        let table = ReleasedTable {
            merged_memory_mass: None,
            pending_posts: Default::default(),
            proposal: Vec::new(),
            search_start: None,
            tick_atoms: 1,
            operating_end_ns: END_NS,
            rolling: false,
            bridge_ns: END_NS,
            disposal_reward: None,
            condition_partition: ConditionPartition::coarse(0),
            command_phases: laws.clone(),
            rows,
            rows_by_state: (0..n).collect(),
            exposure_ended: None,
            pieces: vec![ReleasedPiece {
                start_ns: 0, end_ns: END_NS, reference_wealth: Interval::point(TEST_WEALTH),
                pending_upper, moments, interpolation_error: 0.0, enclosure: 0.0,
                reward: crate::control::EnclosureTerm { moment_errors: None, row: None, reward_lower: None, reward_upper: None, half_width: 0.0, multiplier: 0.0, contribution: 0.0 },
                solve_work: 0,
            }],
        };
        table.validate().unwrap();
        table
    }

    /// The release on the states the cut's legal plans reach, each valued
    /// `value(class, measure ≥ threshold)`.
    fn release(
        cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, laws: &[crate::Result<PhaseLaw>; 3], measure: Measure, threshold: f64, value: &dyn Fn(&ClassKey, bool) -> f64,
    ) -> ReleasedTable {
        release_over(cut, &[law], laws, measure, threshold, value)
    }

    /// `release` on the states the plans reach under each of `exposed`.
    fn release_over(
        cut: &ControlInputs<'_>, exposed: &[&DecisionLaw<'_>], laws: &[crate::Result<PhaseLaw>; 3], measure: Measure, threshold: f64, value: &dyn Fn(&ClassKey, bool) -> f64,
    ) -> ReleasedTable {
        release_rows(cut, exposed, laws, &|state| value(&ClassKey::of(state), measure(state) >= threshold))
    }

    /// A release whose values split `measure` at every one of `thresholds`
    /// (ascending): band 0 below the first, band k between thresholds k−1
    /// and k, the last at or above the last. `value(class, band)`.
    fn release_bands(
        cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, laws: &[crate::Result<PhaseLaw>; 3], measure: Measure, thresholds: &[f64], value: &dyn Fn(&ClassKey, usize) -> f64,
    ) -> ReleasedTable {
        assert!(!thresholds.is_empty() && thresholds.windows(2).all(|pair| pair[0] < pair[1]));
        release_rows(cut, &[law], laws, &|state| {
            let at = measure(state);
            value(&ClassKey::of(state), thresholds.iter().filter(|&&threshold| at >= threshold).count())
        })
    }

    /// The live decision on one table, checked complete: every plan of the
    /// domain visited, and every one of them valued or refused (no lots is
    /// passed over).
    fn decide_every_lots(cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, table: &ReleasedTable) -> Selection {
        decide_every_lots_sending(cut, law, table, true)
    }

    /// `decide_every_lots` as a release's own-cut decision (`send_now`
    /// false): every valued plan is retained in `valued`. The live decision
    /// streams (only the baseline and the best stay, and plans its release
    /// region dominates are not valued, `decide::Selector`), so a test
    /// that reads the plans one by one decides this way.
    fn decide_every_lots_sending(cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, table: &ReleasedTable, send_now: bool) -> Selection {
        let mut work = usize::MAX;
        let selection = decide::search(std::slice::from_ref(cut), law, table, None, &|_, _| Ok(()), send_now, false, &mut work).unwrap();
        assert!(selection.search_ended.is_none());
        assert_eq!(selection.coverage.visited, selection.coverage.plans);
        assert_eq!(selection.coverage.valued + selection.coverage.refused, selection.coverage.plans);
        selection
    }

    fn working(class: &ClassKey) -> [bool; 2] {
        [class.duties[0].working, class.duties[1].working]
    }

    /// Decide at the cut on a release built by `value`, and return the
    /// selection with the chosen plan's Desired → Diff transition checked.
    fn decide_at(
        cut: &ControlInputs<'_>, maximum_inventory_lots: u64, measure: Measure, threshold: f64,
        value: &dyn Fn(&ClassKey, bool) -> f64,
    ) -> Selection {
        decide_with(cut, answered(), maximum_inventory_lots, measure, threshold, value)
    }

    /// `decide_at` retaining every valued plan (`decide_every_lots_sending`).
    fn decide_at_retaining(
        cut: &ControlInputs<'_>, maximum_inventory_lots: u64, measure: Measure, threshold: f64,
        value: &dyn Fn(&ClassKey, bool) -> f64,
    ) -> Selection {
        decide_with_sending(cut, answered(), maximum_inventory_lots, measure, threshold, value, false)
    }

    fn decide_with(
        cut: &ControlInputs<'_>, laws: [crate::Result<PhaseLaw>; 3], maximum_inventory_lots: u64, measure: Measure,
        threshold: f64, value: &dyn Fn(&ClassKey, bool) -> f64,
    ) -> Selection {
        decide_with_sending(cut, laws, maximum_inventory_lots, measure, threshold, value, true)
    }

    fn decide_with_sending(
        cut: &ControlInputs<'_>, laws: [crate::Result<PhaseLaw>; 3], maximum_inventory_lots: u64, measure: Measure,
        threshold: f64, value: &dyn Fn(&ClassKey, bool) -> f64, send_now: bool,
    ) -> Selection {
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw {
            phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, true], maximum_inventory_lots, depth: None },
        };
        let table = release(cut, &law, &laws, measure, threshold, value);
        let mut work = usize::MAX;
        let selection = decide::search(std::slice::from_ref(cut), &law, &table, None, &|_, _| Ok(()), send_now, false, &mut work).unwrap();
        assert!(selection.search_ended.is_none());
        assert_eq!(selection.coverage.visited, selection.coverage.plans);
        if let Some(index) = selection.choice {
            let chosen = &selection.valued[index].candidate;
            let current = DesiredState::at_cut(cut);
            let target = current.propose(cut, chosen).unwrap();
            assert_eq!(target.plan_from(&current, cut, &chosen.plan).unwrap(), chosen.plan);
        }
        selection
    }

    fn legs(selection: &Selection) -> Vec<JointLeg> {
        let index = selection.choice.expect("a chosen plan");
        match &selection.valued[index].candidate.kind {
            CandidateKind::Joint { legs } => legs.clone(),
            other => panic!("not a joint plan: {other:?}"),
        }
    }

    /// §8 positive opportunity, flat with no order: the continuation of a
    /// bid alone .0019, an ask alone .00105, both .00395 in E u(C/W) units
    /// (a request has no monetary cost: Q − Q(Wait) is the continuation
    /// itself). Production chooses both sides; ties among equal-valued
    /// prices go to the first legal one.
    /// The refresh's coverage (`ReleasedTable::covers`): every state the
    /// cut's plans reach reads a row of a release built on them; a state
    /// holding 5 lots, outside its rows, does not.
    #[test]
    fn coverage_reads_the_released_rows() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let cut = cut(&venue, 0, Vec::new());
        let laws = answered();
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw {
            phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, true], maximum_inventory_lots: 1, depth: None },
        };
        let table = release(&cut, &law, &laws, flat, f64::MAX, &|_, _| 0.0);
        let mut work = usize::MAX;
        let exposure = decide::exposure(usize::MAX, &mut [0; 4], &cut, &law, None, &|_, _| Ok(()), &mut work).unwrap();
        assert!(!exposure.points().is_empty());
        let branches: Vec<_> = exposure.points().iter().map(|&(state, mass)| crate::control::pipeline::Branch {
            state, wealth: exposure.wealth, cash: crate::control::interval::Interval::point(0.0), mass,
        }).collect();
        let reader = table.reader(0).unwrap();
        assert!(reader.read(&branches).is_ok());
        let mut far = branches[0];
        far.state.core.inventory = 5;
        assert!(reader.read(&[far]).unwrap_err().starts_with("Unknown"));
    }

    // Independent deterministic tape: both queues are swept once, then
    // replenished at the original BBO. Any residual is crossed at touch.
    // Price every legal plan from its actual FIFO fills and venue fees.
    #[test]
    fn live_selection_books_both_services_and_requotes_after_reports() {
        use crate::control::kernel::joint_fill::{Change, EventPricing};
        use crate::control::reward::{EconomicPrice, MakerFee};
        let venue = venue(100, 104, &[(100, 4), (104, 4)]);
        let mut cut = cut(&venue, 0, Vec::new());
        let laws = answered();
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw { phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, true], maximum_inventory_lots: 1, depth: None } };
        let pricing = EventPricing {
            contract: &venue.contract,
            maker_fee: MakerFee::new(&venue.contract, 1_000_000).unwrap(),
            taker_fee: Some(MakerFee::taker(&venue.contract, 1_000_000).unwrap()),
        };
        let x = Some(EconomicPrice::from_bbo_atoms(100, 104).unwrap());
        let tape = |mut state: ModelState| {
            let core = &mut state.core;
            let mut cash = Interval::point(0.0);
            for side in 0..2 {
                let Some(order) = core.orders[side] else { continue };
                let serve = Change::Serve { side, price_ticks: order.price_ticks, lots: 5 };
                let Some(fill) = core.apply_change([core.time; 2], serve).unwrap() else { continue };
                let (_, proceeds) = pricing.maker_execution(x, fill).unwrap();
                cash = cash.add(proceeds).unwrap();
                core.apply_change([core.time; 2], Change::Report { side }).unwrap();
            }
            if core.inventory != 0 {
                let side = usize::from(core.inventory > 0);
                let lots = core.inventory.unsigned_abs();
                let (_, close) = pricing.taker_reduction(x, side, lots, Interval::point(2.0 * lots as f64)).unwrap();
                cash = cash.add(close).unwrap();
            }
            (cash, state)
        };
        let mut ids = std::collections::BTreeSet::new();
        for _ in 0..2 {
            let table = release_rows(&cut, &[&law], &laws, &|state| {
                let cash = tape(*state).0.lower;
                let gain = cash / TEST_WEALTH;
                if gain >= 0.0 { gain.ln_1p() } else { gain - 0.5 * gain * gain }
            });
            let mut work = usize::MAX;
            let result = decide::decide(&cut, &law, &table, None, &|_, _| Ok(()), true, &mut work).unwrap();
            let winner = &result.valued[result.choice.unwrap()];
            assert!(winner.bound() > 0.0);
            assert_eq!(winner.candidate.plan.commands.len(), 2);
            for command in &winner.candidate.plan.commands { assert!(ids.insert(command.id)); }
            let states = result.best_states.unwrap();
            assert_eq!(states.len(), 1);
            let (cash, after) = tape(states[0].state);
            assert!(cash.lower > 0.0);
            assert_eq!(after.core.inventory, 0);
            assert!(after.core.orders.iter().all(Option::is_none));
            assert!(after.core.unreported.iter().all(Option::is_none));
            cut.economic_wealth = Some(cut.economic_wealth.unwrap().add(cash).unwrap());
            cut.inventory_lots = after.core.inventory;
            cut.now_ns += 1;
            cut.next_command_id += 2;
            cut.next_order_id += 2;
        }
    }

    #[test]
    fn positive_opportunity_quotes_both_sides() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let cut = cut(&venue, 0, Vec::new());
        let selection = decide_at(&cut, 1, flat, f64::MAX, &|class, _| match working(class) {
            [true, true] => 0.00395,
            [true, false] => 0.00190,
            [false, true] => 0.00105,
            [false, false] => 0.0,
        });
        let legs = legs(&selection);
        assert_eq!(legs.len(), 2);
        assert!(legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: 1, .. })));
        assert!(legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: -1, .. })));
        let winner = &selection.valued[selection.choice.unwrap()];
        assert!((winner.advantage - 0.00395).abs() < 1e-12);
        // B = A − ε, ε the two reads' span errors.
        assert!((winner.bound() - (0.00395 - winner.error)).abs() < 1e-15 && winner.error <= 0.00005 + 1e-15);
        // Every legal plan was reached: one-sided and the non-crossing pairs.
        assert!(selection.coverage.pairs_valued > 0);
    }

    /// Bid and ask capacity 6 lots, a release whose value splits at 3.5
    /// bid lots. Every one-sided plan is below its request cost (negative
    /// B); a pair is positive only with 4 or more bid lots. Every legal lots
    /// is valued and the chosen pair holds at least 4 bid lots.
    #[test]
    fn a_pair_is_chosen_only_past_its_value_boundary() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let mut cut = cut(&venue, 0, Vec::new());
        cut.bid_lots = Some(6);
        cut.ask_lots = Some(6);
        let laws = answered();
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw {
            phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, true], maximum_inventory_lots: 6, depth: None },
        };
        let bid_lots: Measure = bid_remaining;
        let table = release(&cut, &law, &laws, bid_lots, 3.5, &|class, above| match (working(class), above) {
            ([true, true], true) => 0.00040,
            ([true, true], false) => 0.00010,
            ([true, false], true) => 0.00008,
            ([true, false], false) | ([false, true], _) => 0.00005,
            _ => 0.0,
        });
        let selection = decide_every_lots(&cut, &law, &table);
        let legs = legs(&selection);
        assert_eq!(legs.len(), 2);
        assert!(legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: 1, lots, .. } if *lots >= 4)));
    }

    /// The P0 regression (canonical rows are states, not leaf boxes): each
    /// bid lots stages onto its own canonical state and row, valued
    /// non-monotonically in the installed bid's size (best at 3 lots, and
    /// 4 and 6 above 5). Equal classes and unbounded boxes do not make two
    /// lots' values equal: every lots is valued, and the interior best
    /// one-sided bid (3 lots) is chosen, as valuing each alone finds.
    #[test]
    fn canonical_rows_value_every_lots_of_a_side() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let mut cut = cut(&venue, 0, Vec::new());
        cut.bid_lots = Some(6);
        cut.ask_lots = Some(0);
        let laws = answered();
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw {
            phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, false], maximum_inventory_lots: 6, depth: None },
        };
        let worth = |lots: u64| -> f64 { match lots { 1 => 0.00020, 2 => 0.00030, 3 => 0.00090, 4 => 0.00040, 5 => 0.00025, 6 => 0.00035, _ => 0.0 } };
        let table = release_rows(&cut, &[&law], &laws, &|state| {
            state.core.orders[0].map_or(0.0, |order| worth(order.remaining))
                .max(state.core.pending[0].and_then(|command| command.replacement).map_or(0.0, |requested| worth(requested.lots)))
        });
        let selection = decide_every_lots_sending(&cut, &law, &table, false);
        let legs = legs(&selection);
        assert!(matches!(legs.as_slice(), [JointLeg::Post { side: 1, lots: 3, .. }]), "{legs:?}");
        // Each legal bid lots at the chosen price was valued as its own plan.
        let [JointLeg::Post { price_ticks, .. }] = legs.as_slice() else { unreachable!() };
        let valued: std::collections::BTreeSet<i64> = selection.valued.iter().filter_map(|valued| match &valued.candidate.kind {
            CandidateKind::Joint { legs } => match legs.as_slice() {
                [JointLeg::Post { side: 1, price_ticks: price, lots }] if price == price_ticks => Some(*lots),
                _ => None,
            },
            _ => None,
        }).collect();
        assert_eq!(valued, (1..=6).collect());
    }

    /// A non-convex value in the bid size: three bands split at 2.5 and
    /// 4.5 bid lots, the middle band worth most to a two-sided book. The
    /// best bid size is interior (3 or 4 lots), neither end, and valuing
    /// every lots finds it.
    #[test]
    fn an_interior_quantity_optimum_is_found_as_lot_by_lot_finds_it() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let mut cut = cut(&venue, 0, Vec::new());
        cut.bid_lots = Some(6);
        cut.ask_lots = Some(6);
        let laws = answered();
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw {
            phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, true], maximum_inventory_lots: 6, depth: None },
        };
        let bid_lots: Measure = bid_remaining;
        let table = release_bands(&cut, &law, &laws, bid_lots, &[2.5, 4.5], &|class, band| match (working(class), band) {
            ([true, true], 1) => 0.00045,
            ([true, true], _) => 0.00012,
            ([true, false], 1) => 0.00009,
            ([true, false], _) | ([false, true], _) => 0.00005,
            _ => 0.0,
        });
        let selection = decide_every_lots(&cut, &law, &table);
        let legs = legs(&selection);
        assert!(legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: 1, lots, .. } if (3..=4).contains(lots))), "{legs:?}");
    }

    /// The best size is the deepest: ask bands split at 1.5 and 5.5 ask
    /// lots, worth most above 5.5: the last lot is valued and chosen.
    #[test]
    fn the_largest_size_is_valued_at_its_boundary() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let mut cut = cut(&venue, 0, Vec::new());
        cut.bid_lots = Some(6);
        cut.ask_lots = Some(6);
        let laws = answered();
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw {
            phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, true], maximum_inventory_lots: 6, depth: None },
        };
        let ask_lots: Measure = ask_remaining;
        let table = release_bands(&cut, &law, &laws, ask_lots, &[1.5, 5.5], &|class, band| match (working(class), band) {
            ([true, true], 2) => 0.00050,
            ([true, true], 1) => 0.00015,
            ([true, true], _) | ([false, true], _) | ([true, false], _) => 0.00005,
            _ => 0.0,
        });
        let selection = decide_every_lots(&cut, &law, &table);
        let legs = legs(&selection);
        assert!(legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: -1, lots: 6, .. })), "{legs:?}");
    }

    /// A search cut short by its work budget: whatever it chose is a plan
    /// with positive B that the complete enumeration also valued with the
    /// same bound, and it never reports no positive edge for a domain it
    /// did not finish.
    #[test]
    fn a_truncated_search_keeps_a_positive_plan_it_valued() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let mut cut = cut(&venue, 0, Vec::new());
        cut.bid_lots = Some(6);
        cut.ask_lots = Some(6);
        let laws = answered();
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw {
            phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, true], maximum_inventory_lots: 6, depth: None },
        };
        let bid_lots: Measure = bid_remaining;
        let table = release(&cut, &law, &laws, bid_lots, 3.5, &|class, above| match (working(class), above) {
            ([true, true], true) => 0.00040,
            ([true, true], false) => 0.00010,
            ([true, false], _) | ([false, true], _) => 0.00005,
            _ => 0.0,
        });
        let every = decide_every_lots(&cut, &law, &table);
        let complete: std::collections::BTreeSet<u64> = every.valued.iter().map(|valued| valued.bound().to_bits()).collect();
        let mut truncated_once = false;
        for budget in [1usize, 4, 16, 64, 256, 1024, 4096] {
            let mut work = budget;
            let Ok(selection) = decide::decide(&cut, &law, &table, None, &|_, _| Ok(()), true, &mut work) else { continue };
            if selection.search_ended.is_none() {
                continue;
            }
            truncated_once = true;
            for valued in &selection.valued {
                assert!(complete.contains(&valued.bound().to_bits()), "a truncated search valued a plan the complete one did not");
            }
            if let Some(choice) = selection.choice {
                assert!(selection.valued[choice].bound() > 0.0);
            }
        }
        assert!(truncated_once, "no budget truncated the search");
    }

    /// A negative opportunity waits: every quote's continuation is below
    /// Wait's in E u(C/W) (the quotes' expected utility is negative).
    #[test]
    fn negative_opportunity_waits() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let cut = cut(&venue, 0, Vec::new());
        let selection = decide_at(&cut, 1, flat, f64::MAX, &|class, _| match working(class) {
            [true, true] => -0.00010,
            [true, false] | [false, true] => -0.00005,
            [false, false] => 0.0,
        });
        assert_eq!(selection.choice, None);
        assert_eq!(selection.valued[0].candidate.label_style, CandidateLabelStyle::Wait);
    }

    /// §8 Keep over re-queueing: a bid at the front of 101 (nothing ahead)
    /// continues at .0030; the same price re-queued behind the 3 external
    /// lots continues at .0019: Keep is .0011 better (a request costs no
    /// wealth), and no other plan has a positive B.
    #[test]
    fn good_queue_keeps() {
        let venue = venue(101, 103, &[(101, 4), (103, 4)]);
        let cut = cut(&venue, 0, vec![resting(5, 1, 101, 1, 0)]);
        // Feature 6: the bid's lots ahead.
        let selection = decide_at_retaining(&cut, 1, bid_ahead, 0.5, &|class, behind| match (working(class), behind) {
            ([true, _], false) => 0.0030,
            ([true, _], true) => 0.0019,
            ([false, _], _) => 0.0,
        });
        assert_eq!(selection.choice, None);
        assert_eq!(selection.valued[0].candidate.label_style, CandidateLabelStyle::Keep);
        let requeue = selection.valued.iter().find(|plan| matches!(&plan.candidate.kind,
            CandidateKind::Joint { legs } if legs == &[JointLeg::Amend { order_id: 5, price_ticks: 101, total_lots: 1 }]))
            .expect("the same-price amendment is valued");
        assert!((requeue.advantage + 0.0011).abs() < 1e-12);
    }

    /// After a real fill of the bid (inventory +1, the ask of 1 lot still
    /// at 103) the decision re-sizes and refills: with the ask's
    /// continuation higher at 2 lots or more and a bid working again, the
    /// winner posts a new bid and amends the ask to 2 lots together. The
    /// bid at 102 inside the 100/103 spread moves the economic BBO the long
    /// lot is valued at by one tick (+1 USDC, ln(1 + 1/w) at w = 10 000);
    /// a release's own continuation carries its reversal when the bid
    /// leaves, this synthetic table does not, so it decides the price.
    #[test]
    fn real_fill_refills_and_resizes() {
        let venue = venue(100, 103, &[(100, 5), (103, 3)]);
        let cut = cut(&venue, 1, vec![resting(5, -1, 103, 1, 0)]);
        // Feature 8: the ask's remaining lots.
        let selection = decide_at(&cut, 2, ask_remaining, 1.5, &|class, larger| match (working(class), larger) {
            ([true, true], true) => 0.0050,
            ([true, true], false) => 0.0030,
            ([false, true], true) => 0.0015,
            ([false, true], false) => 0.0010,
            _ => 0.0,
        });
        let legs = legs(&selection);
        assert!(legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: 1, lots: 1, .. })));
        assert!(legs.iter().any(|leg| matches!(leg, JointLeg::Amend { order_id: 5, total_lots: 2, .. })));
        // .0050 against Keep's .0010 (the ask of 1 lot alone), plus the
        // revaluation of the long lot at the new economic BBO.
        let winner = &selection.valued[selection.choice.unwrap()];
        assert!(legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: 1, price_ticks: 102, lots: 1 })), "{legs:?} {}", winner.advantage);
        // The one-USDC mark gain is added to cash before applying log
        // utility. Its marginal value depends on the continuation cash.
        let revaluation = (1.0 / (TEST_WEALTH * 0.005_f64.exp())).ln_1p();
        assert!((winner.advantage - (0.0040 + revaluation)).abs() < 1e-12, "{}", winner.advantage);
    }

    /// An Amend's sizes stop at the side's Post capacity added to what the
    /// order has left: with 1 lot left and capacity 1, 2 lots at most,
    /// though the inventory room is 3.
    #[test]
    fn amend_sizes_stop_at_the_capacity() {
        let venue = venue(100, 103, &[(100, 5), (103, 3)]);
        let cut = cut(&venue, 0, vec![resting(5, -1, 103, 1, 0)]);
        let selection = decide_at_retaining(&cut, 3, ask_remaining, 1.5, &|_, _| 0.0);
        assert!(selection.omitted.is_empty());
        let largest = selection.valued.iter()
            .filter_map(|plan| match &plan.candidate.kind {
                CandidateKind::Joint { legs } => legs.iter().filter_map(|leg| match leg {
                    JointLeg::Amend { total_lots, .. } => Some(*total_lots),
                    _ => None,
                }).max(),
                _ => None,
            }).max();
        assert_eq!(largest, Some(2));
        assert_eq!(selection.coverage.sides[1].sizes_beyond_room, 0);
    }

    /// The decision integrates over the Trader's conditional belief before
    /// it maximizes (max E[Q], not E[max Q]): a bid at 101 is at the front
    /// (nothing ahead, continuation .0040) or behind 20 lots (0) with
    /// probability ½ each. Re-pricing it to 102 puts it at the front
    /// (.0040; a request costs no wealth). The one common action for the
    /// shared observation is read on the integrated law: the amendment,
    /// A = .0040 − E[Q(Keep)] = .0040 − .0020 = .0020 — neither the front
    /// state's reading alone (A = 0, Keep) nor the back state's (.0040).
    #[test]
    fn one_common_action_after_conditional_integration() {
        let venue = venue(101, 104, &[(101, 25), (104, 4)]);
        let mut order = resting(5, 1, 101, 1, 0);
        order.queue_ahead = Some(serde_json::from_value(serde_json::json!({ "atoms": [[0, 0.5], [20, 0.5]] })).unwrap());
        let cut = cut(&venue, 0, vec![order]);
        // Feature 6: the bid's lots ahead.
        let selection = decide_at(&cut, 1, bid_ahead, 10.0, &|class, behind| match (working(class), behind) {
            ([true, _], false) => 0.0040,
            _ => 0.0,
        });
        assert_eq!(legs(&selection), vec![JointLeg::Amend { order_id: 5, price_ticks: 102, total_lots: 1 }]);
        let winner = &selection.valued[selection.choice.unwrap()];
        assert!((winner.advantage - 0.0020).abs() < 1e-12, "{}", winner.advantage);
    }

    /// An effect without its report triggers nothing early: a bid Post sent
    /// at 500 ns has no answer at the cut (its order not seen), so however
    /// the release values a working bid, no plan cancels, amends or
    /// re-posts the bid side; only the ask side is enumerated.
    #[test]
    fn unreported_effect_triggers_no_early_command() {
        let venue = venue(101, 104, &[(101, 4), (104, 4)]);
        let mut cut = cut(&venue, 0, Vec::new());
        cut.pending = vec![PendingCommand {
            command_id: 300, order_id: 50, operation: CommandOperation::Post, side: 1, booked_filled_lots: 0,
            fully_filled_generation: None, order_generation: 1, new_generation: None, decision_ns: 400,
            attempted_ns: Some(450), sent_ns: Some(500), waiting: false, post: Some((1, 102, 1)), amend: None,
        }];
        // Unanswered commands age in one phase answered at rate 1/s.
        let laws: [crate::Result<PhaseLaw>; 3] = std::array::from_fn(|_| Ok(PhaseLaw {
            immediate: [0.0; 3],
            phases: vec![crate::control::kernel::phases::Phase { answer: [1.0, 0.0, 0.0], advance: 0.0 }],
            breakpoints: Vec::new(),
        }));
        let busy = |class: &ClassKey, side: usize| class.duties[side].working || class.duties[side].in_flight.is_some();
        let selection = decide_with(&cut, laws, 2, flat, f64::MAX, &|class, _| {
            0.0050 * f64::from(u8::from(busy(class, 0))) + 0.0010 * f64::from(u8::from(busy(class, 1)))
        });
        let bid_leg = |candidate: &Candidate| matches!(&candidate.kind, CandidateKind::Joint { legs }
            if legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: 1, .. } | JointLeg::Cancel { .. } | JointLeg::Amend { .. })));
        assert!(selection.valued.iter().all(|plan| !bid_leg(&plan.candidate)));
        assert!(selection.omitted.iter().all(|(candidate, _)| !bid_leg(candidate)));
        // Coverage counts the bid as side 0: no price enumerated there.
        assert_eq!(selection.coverage.sides[0].prices, 0);
        assert!(legs(&selection).iter().all(|leg| matches!(leg, JointLeg::Post { side: -1, .. })));
    }

    /// §6.1 request quota: a window admitting one more Post this second
    /// bounds the live decision (no two-Post plan is staged, a one-sided
    /// Post is), while the release's exposure, read by later cuts with
    /// their own windows, is not bounded by it. A cut whose windows cannot
    /// be read makes the live decision Unknown, never one that ignores them.
    #[test]
    fn request_windows_bound_only_what_is_sent_now() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let mut cut = cut(&venue, 0, Vec::new());
        cut.request_windows = Ok(vec![RequestWindow {
            state: crate::request_budget::WindowState {
                dimension: "orders".into(), window_ms: 1_000, capacity: 10, remaining: 1, in_flight: 0, to_reset_ms: 400,
            },
            costs: [1, 1, 1],
        }]);
        let two_posts = |candidate: &Candidate| candidate.plan.commands.len() == 2;
        let selection = decide_at(&cut, 1, flat, f64::MAX, &|class, _| match working(class) {
            [true, true] => 0.00395,
            [true, false] => 0.00190,
            [false, true] => 0.00105,
            [false, false] => 0.0,
        });
        assert!(selection.valued.iter().all(|plan| !two_posts(&plan.candidate)));
        assert!(selection.omitted.iter().any(|(candidate, _)| two_posts(candidate)));
        assert!(selection.coverage.quota_refused > 0 && selection.coverage.quota_refused <= selection.coverage.refused);
        // The quota leaves the bid alone, the best one-sided plan.
        assert_eq!(legs(&selection).len(), 1);
        assert!(matches!(legs(&selection)[0], JointLeg::Post { side: 1, .. }));
        // The exposure keeps the pairs: their states are there for later cuts.
        let laws = answered();
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw {
            phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, true], maximum_inventory_lots: 1, depth: None },
        };
        let mut work = usize::MAX;
        let states = decide::exposure(usize::MAX, &mut [0; 4], &cut, &law, None, &|_, _| Ok(()), &mut work).unwrap().points();
        assert!(states.iter().any(|(state, _)| state.core.orders.iter().all(Option::is_some)));
        // Unreadable windows: the live decision is Unknown.
        cut.request_windows = Err("no server-counter baseline".into());
        let table = release(&cut, &law, &laws, flat, f64::MAX, &|_, _| 0.0);
        let mut work = usize::MAX;
        let unknown = decide::decide(&cut, &law, &table, None, &|_, _| Ok(()), true, &mut work).unwrap_err();
        assert!(unknown.starts_with("Unknown: request windows unavailable"), "{unknown}");
        // The release's own-cut decision sends nothing: unreadable windows
        // neither fail it nor bound it.
        let mut work = usize::MAX;
        let release_cut = decide::decide(&cut, &law, &table, None, &|_, _| Ok(()), false, &mut work).unwrap();
        assert_eq!(release_cut.coverage.quota_refused, 0);
        assert!(release_cut.valued.iter().any(|plan| plan.candidate.plan.commands.len() == 2));
    }

    /// A `legal` check that runs out of the decision's resources ends the
    /// search like any other charge (search_ended, the plans valued before
    /// it kept); it is no refusal of the plan.
    #[test]
    fn legal_exhaustion_ends_the_search() {
        let venue = venue(100, 103, &[(100, 4), (103, 4)]);
        let cut = cut(&venue, 0, Vec::new());
        let laws = answered();
        let phases = CommandPhases { laws: laws.each_ref(), fill_fee: None };
        let law = DecisionLaw {
            phases: &phases, condition: 0,
            domain: Domain { quote_sides: [true, true], maximum_inventory_lots: 1, depth: None },
        };
        // Allow a pair to beat Keep so global dominance does not
        // correctly finish this scan before checking the first leg.
        let table = release(&cut, &law, &laws, flat, f64::MAX, &|class, _| {
            if working(class) == [true, true] { 1.0 / TEST_WEALTH } else { 0.0 }
        });
        // The third check exhausts the resources: it spends the whole
        // budget and its next charge is refused (the decision reads the
        // exhaustion from the budget, not from the message).
        let checks = std::cell::Cell::new(0);
        let legal = |_: &Candidate, work: &mut dyn crate::control::inventory::SolverWork| -> Result<()> {
            checks.set(checks.get() + 1);
            if checks.get() == 3 {
                let left = work.remaining();
                work.charge(left).and_then(|()| work.charge(1))
                    .map_err(|_| "solver resource exhausted: send-boundary check".to_string())
            } else {
                Ok(())
            }
        };
        let mut work = usize::MAX;
        let selection = decide::decide(&cut, &law, &table, None, &legal, true, &mut work).unwrap();
        assert_eq!(checks.get(), 3);
        assert!(selection.search_ended.as_deref().is_some_and(|reason| reason.contains("send-boundary")));
        assert_eq!(selection.coverage.refused, 0);
        // Count the baseline and both completed checks.
        assert_eq!(selection.valued_count, 3);
    }




}
