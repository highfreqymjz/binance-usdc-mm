//! Legal reference actions, inventory-policy rows and published-action
//! execution. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::interval::Interval;
use super::market::Touch;
use super::model::{CommandOperation, Model};
use crate::Result;
use crate::joint::control::{Action, OrderKey, Plan};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
#[derive(Clone)]
pub struct ControlInputs<'a> {
    pub(crate) display_bound: &'a std::collections::BTreeMap<(i64, i64), i128>,
    pub(crate) display_certain: &'a std::collections::BTreeMap<(i64, i64), i128>,
    pub(crate) display_ambiguous: bool,
    pub(crate) ladder_lots: Option<i64>,
    /// Proposal coordinates only. Never reuse a score or a queue.
    pub(crate) previous_quotes: [Option<(i64, i64)>; 2],
    pub(crate) protective: bool,
    pub(crate) protection_ns: Option<u64>,
    pub(crate) pair_handoff: [[f64;3];3],
    pub(crate) volume_rate: Option<f64>,
    pub now_ns: u64,
    /// The reconciled economic wealth enclosure (positive) of the cut.
    pub(crate) economic_wealth: Option<super::interval::Interval>,
    pub(crate) isolated_basis: Option<[i128; 2]>,
    pub(crate) official_mark: &'a crate::facts::OfficialMark,
    pub inventory_lots: i64,
    pub touch: Touch,
    pub(crate) economic_bbo: Option<&'a crate::facts::Ticker>,
    /// Same side-specific evidence policy as the independent send check.
    pub(crate) depth: crate::engine::DepthEvidence,
    pub book: &'a crate::facts::Book,
    pub contract: &'a crate::contracts::Contract,
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub memory_h: Vec<Vec<f64>>,
    pub features: Option<Vec<f64>>,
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
    pub(crate) earliest_funding_ns: u64,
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
    /// unreported execution is not known to the Core). A conditional cut
    /// may also fix this amount to one member of the authoritative support.
    pub unbooked_filled_lots: Option<i64>,
    /// The command's answer has arrived and its order still works at the
    /// venue (a resting reduce-only order); false: the command itself is
    /// unresolved (waiting, prepared, attempted or sent without answer).
    pub resolved: bool,
}

impl ControlInputs<'_> {
    /// Commands of `operation` the cut's request windows still admit
    /// before the first of them resets: the fewest over the windows that
    /// charge it, with the pending-command capacity. Hard legal domain
    /// (§6.1 request quota). Unknown when a window lacks its server-counter
    /// baseline: a decision that sends at this cut is then Unknown, never
    /// one that ignores the windows.
    pub(crate) fn admitted(&self, operation: CommandOperation) -> Result<u64> {
        let windows = self.request_windows.as_ref().map_err(|reason| {
            format!("Unknown: request windows unavailable at the decision cut: {reason}")
        })?;
        Ok(windows
            .iter()
            .filter_map(|window| window.admits(operation))
            .fold(u64::from(self.request_headroom), u64::min))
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
    Post {
        side: i8,
        price_ticks: i64,
        lots: i64,
    },
    Cancel {
        order_id: u64,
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
    pub kind: CandidateKind,
    pub plan: Plan,
    pub risk_increasing: bool,
}

impl Candidate {
    pub fn label(&self) -> String {
        candidate_label(&self.kind)
    }
}

/// The type of evidence recorded when a candidate or search region is left
/// out. Formatting is deferred to the reporting path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OmissionCode {
    /// A dependency of the plan has no applicable law or value.
    UnvaluedModel,
    /// The arithmetic could not enclose this plan's advantage.
    NumericalUnresolved,
    PositiveBoundReached,
    /// The plan is not executable at the cut (quota, mandate, quote gate,
    /// reachable inventory) or not valued at every inventory of the support.
    CandidateRejected,
}

impl OmissionCode {
    pub(super) fn candidate(reason: &str) -> Self {
        if reason.starts_with("Unknown: numerically unresolved:") {
            Self::NumericalUnresolved
        } else if reason.starts_with("Unknown") {
            Self::UnvaluedModel
        } else {
            Self::CandidateRejected
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum OmissionSubject {
    Candidate(CandidateKind),
    /// The enumeration of the cut's plans, ended by the decision's
    /// resources: previously valued plans retain their economic scores.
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
    /// Dimensionless expected utility difference against Keep/Wait.
    /// Multiply by the common positive cut wealth to express it in money.
    /// Includes numerical enclosures even when command masses are known.
    pub score: Interval,
    pub elapsed_seconds: Interval,
}

/// P(F_b > 0, F_a > 0) and E[F_b F_a] (lots²) of a step's two orders.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointFillForecast {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_public: Option<[f64;4]>,
    pub probability: f64,
    pub lots: f64,
    /// The solve's error bound of both (`FillForecastMoments::error`).
    pub error: f64,
}

/// Effective change on the accepted branch. Exposure also covers the
/// surviving old order in a rejected or racing amendment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum ForecastChange {
    Keep,
    Cancel,
    Place(i64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderFillForecast {
    pub(super) change: ForecastChange,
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
    /// One schedule from the same contract cut as the exposures.
    pub maker_fee: super::reward::MakerFee,
    pub corrected_error: Option<(ForecastRefusal, String)>,
    pub base_error: Option<String>,
    /// Number of joint FIFO ranks, zero if preparation did not finish.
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
    #[serde(rename = "conditional_lot_mark_sensitivity")]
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

/// Cumulative first-fill probabilities at observed time boundaries in ns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillTrace {
    pub levels: Vec<(u64, f64)>,
}
impl FillTrace {
    pub fn probability_within(&self, seconds: f64) -> Option<(f64, f64)> {
        if !seconds.is_finite() || seconds < 0. {
            return None;
        }
        let at = (seconds * 1e9).round() as u64;
        if at == 0 {
            return Some((0., 0.));
        }
        let mut previous = 0.;
        for &(end, p) in &self.levels {
            if !p.is_finite() {
                return None;
            }
            let next = p.clamp(previous, 1.);
            if at == end {
                return Some((next, 0.));
            }
            if at < end {
                return Some(((previous + next) * 0.5, (next - previous) * 0.5));
            }
            previous = next;
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// The no-request baseline (Keep) when no candidate has a positive estimate.
    Baseline,
    /// The index into `Decision::evaluated`.
    Candidate(usize),
    /// Entry or venue transition in progress. Retain all obligations.
    PendingEntry,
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
    pub fn dual(&self) -> bool {
        self.quote_coordinates().iter().all(Option::is_some)
    }

    pub(crate) fn quote_coordinates(&self) -> [Option<(i64, i64)>; 2] {
        std::array::from_fn(|s| self.orders.iter()
            .find(|o| usize::from(o.side < 0) == s)
            .map(|o| (o.price_ticks, o.remaining_lots)))
    }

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
    fn propose_joint(
        &self,
        inputs: &ControlInputs<'_>,
        candidate: &Candidate,
        legs: &[JointLeg],
    ) -> Result<Self> {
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
                (
                    &JointLeg::Post {
                        side,
                        price_ticks,
                        lots,
                    },
                    Action::Post {
                        key,
                        side: s,
                        price,
                        lots: l,
                    },
                ) if (side, price_ticks, lots) == (*s, *price, *l) => {
                    if target.orders.iter().any(|order| order.key.id == key.id) {
                        return Err("joint post reuses a working order identity".into());
                    }
                    (
                        DesiredQuote {
                            key: *key,
                            side,
                            price_ticks,
                            remaining_lots: lots,
                        },
                        lots,
                    )
                }
                (
                    &JointLeg::Amend {
                        order_id,
                        price_ticks,
                        total_lots,
                    },
                    Action::Amend {
                        key,
                        new_generation,
                        price,
                        total_lots: t,
                    },
                ) if key.id == order_id && (price_ticks, total_lots) == (*price, *t) => {
                    let index = target.working_order_index(inputs, order_id)?;
                    let previous = target.orders.remove(index);
                    let filled = inputs
                        .orders
                        .iter()
                        .find(|order| {
                            order.order_id == order_id
                                && order.generation == previous.key.generation
                        })
                        .ok_or("missing amendment working order")?
                        .filled_lots;
                    let remaining_lots = total_lots
                        .checked_sub(filled)
                        .ok_or("amendment quantity overflow")?;
                    if *new_generation
                        != previous
                            .key
                            .generation
                            .checked_add(1)
                            .ok_or("order generation overflow")?
                    {
                        return Err("joint amendment skips a generation".into());
                    }
                    let extra = remaining_lots
                        .saturating_sub(previous.remaining_lots)
                        .max(0);
                    (
                        DesiredQuote {
                            key: OrderKey {
                                id: order_id,
                                generation: *new_generation,
                            },
                            side: previous.side,
                            price_ticks,
                            remaining_lots,
                        },
                        extra,
                    )
                }
                _ => return Err("joint target leg differs from its command".into()),
            };
            if !matches!(quote.side, -1 | 1) || quote.price_ticks <= 0 || quote.remaining_lots <= 0
            {
                return Err("invalid desired quote".into());
            }
            let side = usize::from(quote.side > 0);
            if std::mem::replace(&mut touched[side], true)
                || target.orders.iter().any(|other| other.side == quote.side)
            {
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
                ([quote], []) => actions.push(Action::Cancel {
                    key: quote.key.clone(),
                }),
                ([old], [new]) if old.key.id == new.key.id => {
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
        }
        if expected.commands.len() != actions.len()
            || expected
                .commands
                .iter()
                .any(|command| !actions.contains(&command.action))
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

/// Expected diagnostics for the selected economic plan, never ledger entries.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteDiagnostics {
    pub maker_notional: f64,
    pub release_wait_seconds: f64,
    pub inventory_lots_squared_seconds: f64,
    pub terminal_lots: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    #[serde(deserialize_with = "Option::deserialize")]
    pub quote_diagnostics: Option<QuoteDiagnostics>,
    pub now_ns: u64,
    pub model_sha256: String,
    /// Economic snapshot identity.
    pub basis_sha256: String,
    pub evaluated: Vec<Evaluated>,
    pub evaluated_count: usize,
    pub omission_count: usize,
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
    /// Exported directly by the run log. Excluded from decision identity,
    /// the permanent command chain and the recovery checkpoint.
    #[serde(skip)]
    pub live_scan: Option<LiveScanCoverage>,
    /// The winner's full action-advantage interval under the shared model.
    #[serde(deserialize_with = "Option::deserialize")]
    pub advantage: Option<AdvantageBound>,
    /// The live selection's state labels (final design §6.1, `LiveStatus`); None
    /// where no live scan ran.
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_status: Option<LiveStatus>,
}

/// A live winner's dimensionless utility difference under the shared declared
/// model, including local successor support and its numerical enclosure.
/// The endpoints enclose arithmetic rounding in the utility sum.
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
    /// Positive expected utility with a resolved arithmetic sign.
    pub positive_economic_advantage: bool,
    /// The search is incomplete or a dependency or sign remains unidentified.
    pub ranking_unproven: bool,
    /// The search ended before establishing coverage of every legal
    /// plan of the covered domain, including joint plans.
    pub search_incomplete: bool,
    /// A dependency lacks applicable model support for some candidate.
    pub model_unidentified: bool,
    /// Floating-point accumulation straddled zero for a priced plan.
    pub numerical_unresolved: bool,
    /// Of `numerical_unresolved`, per side (ask 0, bid 1, as the operating
    /// report indexes sides): a valued plan posting on that side whose sign
    /// is not known.
    pub numerical_unresolved_posts: [bool; 2],
    /// Every legal plan of the covered domain was reached and identified,
    /// and none has a possible positive advantage.
    pub no_positive_edge: bool,
}

impl Decision {
    pub fn candidate_count(&self) -> usize {
        self.evaluated_count
    }

    pub fn omitted_count(&self) -> usize {
        self.omission_count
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
            && self
                .live_status
                .is_some_and(|status| status.positive_economic_advantage)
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
        CandidateKind::Joint { ref legs } => legs
            .iter()
            .map(|leg| match *leg {
                JointLeg::Post {
                    side,
                    price_ticks,
                    lots,
                } => format!("post-{side}-{price_ticks}-{lots}"),
                JointLeg::Cancel { order_id } => format!("cancel-{order_id}"),
                JointLeg::Amend {
                    order_id,
                    price_ticks,
                    total_lots,
                } => format!("amend-{order_id}-{price_ticks}-{total_lots}"),
            })
            .collect::<Vec<_>>()
            .join("+"),
    }
}

thread_local! {
    /// Installed once on the dedicated worker that owns the host reservation.
    pub static DECISION_SCRATCH_RELEASE: std::cell::Cell<Option<fn(u64)>> = const { std::cell::Cell::new(None) };
    /// Fresh host headroom net of all solver reservations.
    pub static DECISION_HEADROOM: std::cell::Cell<Option<fn() -> Option<u64>>> = const { std::cell::Cell::new(None) };
    /// Host budget on the calling thread, including the worker's freshness limit.
    pub static EVENT_THREAD_COMPUTE_BUDGET_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// Resolve the actual plan once at the decision cut, before moment work.
/// Each side has at most one ordinary order. An amend changes generation
/// but does not eliminate the old remainder on the rejection branch.
pub(crate) fn fill_exposures_of_decision(
    inputs: &ControlInputs<'_>,
    decision: &Decision,
) -> Result<Vec<OrderFillForecast>> {
    let index = match decision.choice {
        Choice::Candidate(index) => index,
        Choice::Baseline => decision.baseline,
        Choice::PendingEntry => return Err("pending FIFO entry has no forecast plan".into()),
        Choice::Unknown(_) => return Err("unknown decision has no forecast plan".into()),
    };
    let plan = &decision.evaluated.get(index).ok_or("decision choice outside its plans")?.candidate.plan;
    let touch = inputs.economic_bbo.ok_or("missing forecast reference touch")?;
    let reference_ticks = (touch.bid as f64 + touch.ask as f64) / (2. * inputs.tick_atoms as f64);
    let order = |side, order_id, generation, price_ticks, lots, change| OrderFillForecast {
        side, order_id, generation, price_ticks, lots, change, reference_ticks,
        endpoint_ns: decision.review_ns, corrected: None, base: None,
    };
    let mut targets = [None, None];
    let mut filled = [0; 2];
    for o in inputs.orders.iter().filter(|o| !o.reduce_only && o.remaining_lots > 0) {
        let side = usize::from(o.side < 0);
        if targets[side].is_some() { return Err("multiple forecast orders on one side".into()); }
        filled[side] = o.filled_lots;
        targets[side] = Some(order(o.side, o.order_id, o.generation, o.price_ticks,
            o.remaining_lots, ForecastChange::Keep));
    }
    for cmd in &plan.commands {
        match &cmd.action {
            Action::Post { key, side, price, lots } => {
                let target = &mut targets[usize::from(*side < 0)];
                if target.is_some() || *lots <= 0 { return Err("invalid post exposure".into()); }
                *target = Some(order(*side, key.id, key.generation, *price, *lots, ForecastChange::Place(*lots)));
            }
            Action::Cancel { key } | Action::Amend { key, .. } => {
                let target = targets.iter_mut().flatten().find(|o| {
                    o.order_id == key.id && o.generation == key.generation && o.change == ForecastChange::Keep
                }).ok_or("missing working forecast generation")?;
                if let Action::Amend { total_lots, new_generation, price, .. } = &cmd.action {
                    let n = total_lots.checked_sub(filled[usize::from(target.side < 0)])
                        .filter(|n| *n > 0).ok_or("invalid amended remainder")?;
                    target.change = ForecastChange::Place(n);
                    target.lots = target.lots.max(n);
                    target.price_ticks = *price;
                    target.generation = *new_generation;
                } else {
                    target.change = ForecastChange::Cancel;
                }
            }
            Action::Reduce { .. } => return Err("protective command forecast".into()),
        }
    }
    // Preserve the chosen dispatch order for the non-atomic fill law.
    if plan.commands.len() == 2 {
        let id = match &plan.commands[0].action {
            Action::Post{key,..}|Action::Amend{key,..}|Action::Cancel{key} => key.id,
            Action::Reduce{..} => return Err("protective command forecast".into()),
        };
        if targets[1].as_ref().is_some_and(|o|o.order_id == id) { targets.swap(0,1); }
    }
    Ok(targets.into_iter().flatten().collect())
}

pub(crate) fn optimize_live_quotes(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    surface: &super::surface::Surface,
    epochs: &super::snapshot::EpochTrace,
    latest_review_ns: u64,
    started: std::time::Instant,
    check_solver_resources: fn(usize) -> Result<()>,
    // The engine's send-boundary checks of a plan at the review deadline,
    // charged to the decision's work.
    quote_legal: impl Fn(&Plan, u64, &mut dyn super::inventory::SolverWork) -> Result<Option<FundingAudit>>,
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
        control.continuation.inventory_boundary.maximum_solver_work,
        check_solver_resources,
        started,
        std::time::Duration::from_nanos(room_ns.min(budget_ns)),
    )?;
    if let Some(release) = DECISION_SCRATCH_RELEASE.get() {
        work = work.with_scratch_release(release);
    }
    if let Some(headroom) = DECISION_HEADROOM.get() {
        work = work.with_headroom(headroom);
    }
    let duration_ns = room_ns;
    let review_ns = inputs.now_ns + duration_ns;
    work.limit_duration(started, std::time::Duration::from_nanos(duration_ns))?;
    let horizon = duration_ns as f64 / 1e9;
    let working = DesiredState::at_cut(inputs);
    let elapsed_seconds = Interval::new(0.0, horizon)?;
    let mut evaluated = Vec::with_capacity(2);
    evaluated.push(Evaluated {
        candidate: Candidate {
            kind: CandidateKind::Keep,
            plan: Plan::default(),
            risk_increasing: false,
        },
        score: Interval::point(0.0),
        elapsed_seconds,
    });
    let mut decision = Decision {
        quote_diagnostics: None,
        now_ns: inputs.now_ns,
        model_sha256: epochs.model_sha256.clone(),
        basis_sha256: epochs.value_sha256.clone(),
        evaluated_count: evaluated.len(),
        omission_count: 0,
        evaluated,
        baseline: 0,
        choice: Choice::Baseline,
        desired_state: Some(working.clone()),
        review_ns,
        omissions: Vec::with_capacity(4),
        economic_qualification: EconomicQualification::NotApplicable,
        live_scan: None,
        advantage: None,
        live_status: None,
    };
    let execute = (|| -> Result<()> {
        // Ordinary valuation requires settled delivery. Keep the protective
        // cancellation path independent of pricing and the release table.
        let continuation = control.continuation.as_ref();
        let check_reachable = |state: &DesiredState| {
            continuation.check_portfolio(inputs.inventory_lots, state.reachable_inventory_lots)
        };
        // Loss of support never establishes an economic edge. Withdraw one
        // identified generation while preserving liability through the ACK.
        if inputs.cancel_allowed
            && inputs.request_headroom > 0
            && inputs.admitted(CommandOperation::Cancel)? > 0
        {
            // A proposal grid is never evidence that a resting generation
            // lost its queue. Only a missing or invalid posterior is.
            if let Some(o) = inputs.orders.iter().find(|o| {
                if o.remaining_lots <= 0 || !o.resting || o.reduce_only || o.command_pending {
                    return false;
                }
                !o.awaiting_rank() && o.queue_ahead.as_ref().is_none_or(|q| q.validate().is_err())
            }) {
                let key = OrderKey {
                    id: o.order_id,
                    generation: o.generation,
                };
                let candidate = Candidate {
                    kind: CandidateKind::Cancel { order_id: key.id },
                    plan: Plan {
                        commands: vec![crate::joint::control::Command {
                            id: inputs.next_command_id,
                            action: Action::Cancel { key },
                        }],
                    },
                    risk_increasing: false,
                };
                quote_legal(&candidate.plan, review_ns, &mut work)?;
                let target = working.propose(inputs, &candidate)?;
                check_reachable(&target)?;
                decision.evaluated.push(Evaluated {
                    candidate,
                    score: Interval::point(0.),
                    elapsed_seconds,
                });
                decision.evaluated_count = decision.evaluated.len();
                decision.choice = Choice::Candidate(1);
                decision.desired_state = Some(target);
                decision.economic_qualification = EconomicQualification::QueueLawMissing;
                return Ok(());
            }
        }
        let support = *inputs.unallocated.as_ref().map_err(Clone::clone)?;
        if review_ns >= inputs.earliest_funding_ns {
            return Err("Unknown: reference review reaches funding settlement".into());
        }
        if review_ns >= inputs.funding_review_limit_ns {
            return Err("Unknown: reference review exceeds exchange clock proof".into());
        }
        check_reachable(&working)?;
        // An exact settled-flat publication supports waiting. A resting
        // order requires a continuation that covers its obligations.
        let Some(table) = continuation.released.as_ref() else {
            if inputs.inventory_lots != 0
                || support != [0, 0]
                || !inputs.pending.is_empty()
                || !inputs.reductions.is_empty()
                || inputs.orders.iter().any(|order| order.remaining_lots > 0)
            {
                return Err(
                    "Unknown: exact settled-flat continuation has unresolved obligations".into(),
                );
            }
            return Ok(());
        };
        if support != [0, 0] || !inputs.reductions.is_empty() {
            return Err("Unknown: unresolved delivery or position".into());
        }
        let legal = |candidate: &Candidate, w: &mut dyn super::inventory::SolverWork| {
            let funding = quote_legal(&candidate.plan, review_ns, w)?;
            check_reachable(&working.propose(inputs, candidate)?)?;
            Ok(funding)
        };
        let mut evidence = ScanEvidence {
            depth_class: inputs.depth.class() as u8,
            aligned_touch: inputs.depth.touch(),
            depth_receive_ns: inputs.book.receive_ns,
            ticker_receive_ns: inputs.economic_bbo.map(|t| t.receive_ns),
            ..Default::default()
        };
        let mut selection = super::decide::Selection::default();
        let outcome = super::decide::select(
            surface,
            inputs,
            model,
            decision.evaluated[0].candidate.clone(),
            legal,
            &mut work,
            &mut evidence,
            &mut selection,
        );
        // Even a scan blocked before pricing must explain its missing evidence.
        let mut scan = LiveScanCoverage::of(
            &mut selection.coverage,
            &table.valuation_touch,
            &inputs.touch,
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            work.peak_bytes(),
        );
        if let Some(candidate) = selection.economic.as_ref() {
            evidence.economic_quotes = working.propose(inputs, candidate).ok()
                .map(|target| target.quote_coordinates());
        }
        scan.evidence = evidence;
        decision.live_scan = Some(scan);
        // A missing path or FIFO bound is a failed valuation even
        // during entry. Preserve its cause for the next decision.
        outcome?;
        // A deferred depth-only removal with proven rank invariance
        // has received a full comparison. Only a still-frozen generation
        // constitutes an actual entry wait.
        let entering = inputs.orders.iter().any(|o| o.awaiting_rank()
            && evidence.locked_side[usize::from(o.side < 0)]);
        let pending_entry = selection.choice.is_none() && (entering
            || evidence.pending_dependency.contains(&true) || evidence.conditional_book);
        if pending_entry {
            // The frozen generation cannot dispatch, but the sibling may
            // have been fully scored. Preserve its coverage and omissions.
            decision.choice = Choice::PendingEntry;
            decision.desired_state = Some(working.clone());
        }
        if selection.stopped_positive {
            decision.omissions.push(Omission::text(
                OmissionSubject::Search,
                OmissionCode::PositiveBoundReached,
                super::decide::POSITIVE_END,
            ));
        }
        let model_unidentified = selection.model_unidentified;
        decision.evaluated_count = selection.valued_count;
        decision.omission_count = selection.omitted_count;
        for (candidate, reason) in selection.omitted {
            let code = OmissionCode::candidate(&reason);
            decision.omissions.push(Omission::text(
                OmissionSubject::Candidate(candidate.kind),
                code,
                reason,
            ));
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
        // Price and size proposals cover a strict subset of the legal grid.
        let search_incomplete = pending_entry || selection.stopped_positive
            || selection
                .coverage
                .sides
                .iter()
                .any(|s| s.prices > 0 || s.uncovered > 0)
            || selection.coverage.visited < selection.coverage.plans;
        let ranking_unproven = positive && (search_incomplete || model_unidentified || numerical_unresolved);
        if let Some(position) = selection.choice {
            let valued = &selection.valued[position];
            decision.choice = Choice::Candidate(position);
            decision.desired_state = Some(working.propose(inputs, &valued.candidate)?);
            decision.economic_qualification = EconomicQualification::PositiveEstimatedAdvantage;
            decision.quote_diagnostics = selection.diagnostics;
            let score = valued.score;
            decision.advantage = Some(AdvantageBound {
                lower_bound: score.lower,
                upper_bound: score.upper,
            });
        }
        decision.evaluated.clear();
        for valued in selection.valued {
            decision.evaluated.push(Evaluated {
                candidate: valued.candidate,
                score: valued.score,
                elapsed_seconds,
            });
        }
        decision.live_status = Some(LiveStatus {
            positive_economic_advantage: positive,
            ranking_unproven,
            search_incomplete,
            model_unidentified,
            numerical_unresolved,
            numerical_unresolved_posts,
            no_positive_edge: selection.valued_count > 1
                && !positive
                && !search_incomplete
                && !model_unidentified
                && !numerical_unresolved,
        });
        Ok(())
    })();
    if let Err(reason) = execute {
        decision.choice = Choice::Unknown(reason);
        decision.desired_state = None;
    }
    Ok(decision)
}

/// Conditional path mass before command and private calibration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceEvidence {
    pub max_hold_lots: i64,
    pub minimum_lots: i64,
    pub max_lots: i64,
    pub positive_paths: u32,
    pub positive_pico: u64,
    pub unknown_paths: u32,
    pub unknown_pico: u64,
    pub resolved_paths: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowService {
    pub hold_release_ns: [u64;2],
    pub rows: u32,
    pub entry_unknown: [u32;2],
    pub served: [u32;2],
    pub reverse_unknown: [u32;2],
    pub reverse_partial: [u32;2],
    pub reverse_full: [u32;2],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpeningEvidence {
    pub parameters_sha256: Option<[u8;32]>,
    pub packet_ns: Option<[u64;3]>,
    pub queue_ns: Option<[u64;3]>,
    /// Unweighted touch service for exact packet and queue labels.
    /// No sample pooling or horizon selection by P&L.
    pub windows: [Option<WindowService>;2],
    pub min_touch_coverage_pico: [Option<i64>;2],
    pub placement_shift_pico: [Option<i64>;2],
    pub tilt_pico: [Option<i64>;2],
    pub tilt_labels: [u64;2],
    pub path_counts: [u64; 4],
    pub capacity_lots: [Option<i64>; 2],
    pub request_headroom: u32,
    pub fees_millibp: [i64; 2],
    /// Sample count and exact IEEE bits of the maker-only rate endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker_residual: Option<[u64; 3]>,
    pub fee_version: u64,
    pub fee_distance_ticks: Option<u32>,
    pub observed_post_refusal_pico: Option<i64>,
    pub minimum_touch_lots: [Option<i64>; 2],
    pub tick_picobp: Option<i64>,
    pub spread_after_maker_pico: Option<i64>,
    pub omitted_nonpositive: u64,
    pub touch_ticks: Option<[i64; 2]>,
    pub external_lots: Option<[i64; 2]>,
    // Expected lots consuming bid, ask during [L,H), [H+L,H+R).
    pub flow_microlots: [[Option<i64>; 2]; 2],
    pub service: [[Option<ServiceEvidence>; super::surface::GRID]; 2],
}

/// Exact operands from the admitted plan. Money is in contract money atoms.
/// The three monetary values are different checks, not additive costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FundingAudit {
    pub reachable_atoms: [i64; 2],
    pub gross_atoms: i64,
    pub reserved_atoms: i64,
    pub margin_price_atoms: i64,
    pub margin_atoms: i128,
    pub added_margin_atoms: i128,
    pub prepaid_order_margin_atoms: i128,
    pub additional_funding_atoms: i128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SizeAlternative {
    pub lots: i64,
    pub verdict: i64,
    pub capital_rate_pico: Option<i64>,
    pub executable_gain_pico: Option<i64>,
    pub net_cash_pico: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SizeAudit {
    pub minimum_lots: i64,
    pub capacity_lots: i64,
    pub refinement_limit_lots: i64,
    pub largest_checked_legal_lots: i64,
    /// Highest rate among fully evaluated larger sizes in the retained trace,
    /// holding this price and the opposite action fixed. None if unobserved.
    pub larger_alternative: Option<SizeAlternative>,
    pub adjacent_lots: Option<i64>,
    /// Larger minus smaller, holding price and the opposite leg fixed.
    pub delta_cash_pico: Option<i64>,
    pub delta_utility_pico: Option<i64>,
}

/// Operation arrays use Post, Cancel, Amend. Side arrays use bid, ask.
/// Fixed-point units below are journal diagnostics, never decision inputs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PricedTotals {
    pub rows: u64,
    pub pairs: u64,
    pub incomplete_service: u64,
    pub positive_hold: u64,
    pub positive_marked: u64,
    pub positive_final: u64,
    pub lost_to_terminal: u64,
    pub lost_to_dispatch: u64,
    pub sums_pico: [i128; 23],
    pub missing: [u64; 23],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanEvidence {
    pub all_priced: PricedTotals,
    /// Economic intent before transport, contingent-risk and quota checks.
    /// None means unpriced. Some([None, None]) means target an empty book.
    pub economic_quotes: Option<[Option<(i64, i64)>; 2]>,
    pub economic_gain_pico: Option<i64>,
    pub economic_valued: u64,
    pub service_demand: [Option<(i64, i64)>; 2],
    /// Bid and ask tick prices by frozen slot in candidates.
    pub anchor_ticks: Option<[[i64; super::surface::GRID]; 2]>,
    pub queue_window: bool,
    pub pending_dependency: [bool; 2],
    pub conditional_book: bool,
    pub pending_deferred: u64,
    pub pending_invariant: u64,
    pub pending_robust: u64,
    pub warm_start: bool,
    pub price_pairs_refined: u64,
    pub margin_proposals: u64,
    /// Negative, zero and positive raw interaction, before pico rounding.
    pub interaction_counts: [u64; 3],
    pub trace_omitted: usize,
    /// Bid, ask. Keep these obligations in both branches, never target them.
    #[serde(default)]
    pub locked_side: [bool; 2],
    #[serde(default)]
    pub no_service_by_side: [u64; 2],
    #[serde(default)]
    pub funding_refused: [u64; 2],
    #[serde(default)]
    pub pair_funding_refused: u64,
    #[serde(skip)]
    pub funding: Option<FundingAudit>,
    #[serde(skip)]
    pub sizes: [Option<SizeAudit>; 2],
    #[serde(skip)]
    pub quote_ticks: Option<[i64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<OpeningEvidence>,
    /// Decision cut, not the asynchronously sampled operator report.
    pub aligned_touch: [bool; 2],
    pub depth_receive_ns: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub ticker_receive_ns: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub clocks_ns: Option<[u64; 3]>,
    pub operation_ns: [Option<u64>; 3],
    /// Preserve the deployed seven-coordinate WAL prefix, times 1e9.
    #[serde(deserialize_with = "Option::deserialize")]
    pub features_nano: Option<[i64; 7]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_features_nano: Option<[i64; 3]>,
    pub answer_mass_ppm: [Option<u64>; 3],
    pub clock_source: [super::model::CommandLawSource; 3],
    pub rejection_source: [super::model::ShareSource; 3],
    pub termination_missing: bool,
    pub timing_missing: [bool; 3],
    pub outcome_missing: [bool; 3],
    pub channel_samples: [u64; 3],
    pub own_samples: [u64; 3],
    pub operation_missing: [u64; 3],
    pub joint_prices: [u64; 2],
    pub pair_blocked: [u64; 2],
    pub single_illegal: [u64; 2],
    pub single_unknown: [u64; 2],
    pub single_nonpositive: [u64; 2],
    pub single_numerical: [u64; 2],
    pub depth_omitted: [u64; 2],
    #[serde(default)]
    pub terminal_fee_missing: u64,
    #[serde(default)]
    pub reverse_queue_missing: u64,
    #[serde(default)]
    pub fee_omitted: [u64; 2],
    /// 0 unavailable, 1 aligned, 2 ticker ahead, 3 service ahead, 4 both.
    pub depth_class: u8,
    pub exit_uncovered: u64,
    /// Midpoint movement under the common path measure before private tilting.
    #[serde(deserialize_with = "Option::deserialize")]
    pub path_move_microticks: Option<i64>,
    #[serde(default, skip_serializing_if = "absent_diagnostic")]
    pub fair_microticks: [Option<i64>;3],
    /// Weighted variance at L, H, H+R in ticks squared multiplied by 1e6.
    #[serde(default, skip_serializing_if = "absent_diagnostic")]
    pub variance_microticks_squared: [Option<i64>;3],
    #[serde(default, skip_serializing_if = "absent_diagnostic")]
    pub reservation_microticks: [Option<i64>;2],
    /// Sequential exclusions by horizon, release, lag, spread and working price.
    pub match_excluded: [u64; 5],
    pub interval_views: u64,
    pub renewal_paths: u64,
    pub renewal_query_ns: u64,
    pub duplicate_origins: u64,
    pub interval_query_ns: u64,
    pub release_eligible: [u64;2],
    pub release_identified: [u64;2],
    pub matched: u64,
    pub incompatible_origins: u64,
    pub weighted_paths: u64,
    pub fifo_atoms: [u64; 2],
    pub fifo_classes: [u64; 2],
    pub effective_milli: u64,
    pub max_weight_ppm: u64,
    /// Selected plan or highest-value rejected plan. First four
    /// coordinates are money (gross, fee, release, net).
    #[serde(deserialize_with = "Option::deserialize")]
    pub economics: Option<[i64; 4]>,
    /// Signed terms sum to net cash before fixed-point rounding.
    #[serde(deserialize_with = "Option::deserialize")]
    pub cash_parts_pico: Option<[i64; 6]>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub rejected_cash_parts_pico: Option<[i64; 6]>,
    /// At H: candidate, Keep, utility gain. At H+R before stress: candidate, Keep.
    pub release_pico: [Option<i64>;5],
    pub rejected_release_pico: [Option<i64>;5],
    /// Expected net cash strictly above paired Keep. Independent of utility.
    pub positive_cash: u64,
    pub omitted_positive_audits: u64,
    pub robust_fifo: bool,
    pub legal: u64,
    /// Utility gain, marked gain,
    /// terminal sweep cash cost and residual lots, each scaled by 1e12.
    #[serde(deserialize_with = "Option::deserialize")]
    pub attribution_pico: Option<[i64;4]>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub rejected_attribution_pico: Option<[i64;4]>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub fills_ppm: Option<[u64; 3]>,
}

/// Exclusive reason for a priced candidate, before transport checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum EconomicVerdict {
    Nonpositive, Numerical, Eligible,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateAudit {
    /// Neither, bid only, ask only, both. Direct masses on shared paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joint_outcomes_pico: Option<[Option<i64>; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_lots_pico: Option<[Option<i64>; 2]>,
    /// Expected taker charge on the remaining terminal sweep alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_paid_pico: Option<i64>,
    /// Filled probability mass with positive and negative paired utility.
    pub signed_fill_mass_pico: Option<[Option<i64>;2]>,
    /// Bid/ask fresh Post conditional on modeled FIFO fills. Signed edge
    /// at service and service-to-H move (pico ticks/lot), mean age (ns).
    /// Missing when no fill or the complete service trace is unavailable.
    #[serde(default, skip_serializing_if = "absent_diagnostic")]
    pub adverse_microticks: [Option<[i64;3]>;2],
    #[serde(default, skip_serializing_if = "absent_diagnostic")]
    pub timed_response_microticks: [[Option<[i64;2]>;2];2],
    pub service_by_side: [Option<[i64;3]>;2],
    /// Signed origin-to-H move per filled lot (bid, ask), P(exit needed),
    /// P(any reverse fill | needed), P(full release | needed),
    /// stress drag on utility and net cash over Keep. Each scaled by 1e12.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_pico: Option<[Option<i64>; 7]>,
    /// Touch flow relative to visible external queue plus proposed lots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch_coverage_pico: Option<[Option<i64>; 2]>,
    pub index: usize,
    pub plan: [i64;4],
    pub verdict: EconomicVerdict,
    pub cash_positive: bool,
    pub cash_over_keep: bool,
    pub gain_positive: bool,
    /// Bid, ask, both. Same posterior mixture used by the valuation.
    pub fills_pico: [Option<i64>;3],
    pub release_pico: [Option<i64>;5],
    /// Standalone gain signs for attribution only.
    pub legs: [Option<bool>;2],
    /// Full-window gain when the other leg never arrives, bid and ask.
    pub standalone_pico: [Option<i64>;2],
    pub first_side: Option<u8>,
    pub second_write_pico: Option<i64>,
    pub both_sent_gain_pico: Option<i64>,
    pub executable_gain_pico: Option<i64>,
    pub capital_rate_pico: Option<i64>,
    pub renewal_pico: [Option<i64>;4],
    /// Both submitted minus both standalone gains. For robust FIFO
    /// conditional gain uses the executable plan's adverse rank.

    pub interaction_pico: Option<i64>,
    /// Held seconds and absolute lot-seconds across both windows.
    pub inventory_time_pico: Option<[i64; 2]>,
    pub inherited_reverse_pico: Option<i64>,
    /// Expected integral of squared inventory through H, in lot² seconds
    /// scaled by 1e12. Absent if any filled path lacks full service timing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_exposure_pico: Option<i64>,
    /// Raw, fee, release, net, Keep net, initial credit, entry spread,
    /// movement, reverse maker gross, maker fee, terminal stress, residual lots.
    pub cash_pico: [Option<i64>;12],
    /// Paired utility after and before terminal stress.
    pub utility_pico: [Option<i64>;2],
    pub fifo_range_pico: Option<[Option<i64>;2]>,
    pub arithmetic_pico: [Option<i64>;2],
}

/// Coverage of the live direct enumeration (§6.1: evaluated, eligible and
/// uncovered counts). Plan counts saturate at u64::MAX. Candidate columns
/// and evidence use bid 0, ask 1. The posts array uses report order (ask 0).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveScanCoverage {
    #[serde(skip)]
    pub winner: Option<CandidateAudit>,
    /// [bid grid, bid lots, ask grid, ask lots, outcome]. Grid -1 is
    /// unchanged, 0 cancel, positive values are one-based grid indices.
    pub candidates: Vec<[i64; 5]>,
    /// Same index as candidates. Net cash and utility gain over Keep.
    /// Missing for unpriced proposals or values outside the reporting range.
    pub candidate_values_pico: Vec<Option<[i64; 2]>>,
    pub positive_audits: Vec<CandidateAudit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opening_nonpositive: Vec<CandidateAudit>,
    pub pair_nonpositive_leg: u64,
    pub pair_positive_mixed: u64,
    pub pair_crossed: u64,
    pub terminal_unavailable: u64,
    pub score_unavailable: u64,
    pub legal_refused: u64,
    pub positive_gain: u64,
    pub evidence: ScanEvidence,
    pub no_service: u64,
    pub mandate_refused: u64,
    pub unsafe_pair: u64,
    pub nonpositive_gain: u64,
    pub numerical_gain: u64,
    /// Best rejected economic gain.
    #[serde(deserialize_with = "Option::deserialize")]
    pub best_rejected_pico: Option<i64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub rejected_index: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub rejected_opening_nano: Option<[i64; 5]>,
    pub reference_lots: i64,
    pub peak_reserved_bytes: u64,
    pub local_rows: usize,
    /// Differences from the publication touch. The surface uses the live cut.
    pub bbo_changed: bool,
    pub depth_changed: bool,
    pub mark_changed: bool,
    /// Finite proposals including Keep, before venue checks.
    pub plans_domain: u64,
    /// Plans the enumeration reached: valued, or omitted with a reason.
    pub plans_visited: u64,
    /// Plans the quote gate, request quota, mandate or reachable lattice
    /// refused; of them, those the request windows refused now.
    pub plans_refused: u64,
    pub plans_quota_refused: u64,
    /// Plans valued after the baseline, one- and two-sided.
    pub quantities_valued: u64,
    /// Passive prices with at least one fully valued proposal.
    pub prices_valued: u32,
    /// Passive prices without a supported size proposal.
    pub prices_uncovered: u32,
    pub elapsed_ns: u64,
    pub posts: [PostSideCoverage; 2],
    /// Two-sided plans valued, and of the domain.
    pub pair_quantities_valued: u64,
    pub pair_quantities_domain: u64,
}

impl LiveScanCoverage {
    fn of(
        coverage: &mut super::decide::Coverage,
        priced: &Touch,
        live: &Touch,
        elapsed_ns: u64,
        peak_reserved_bytes: u64,
    ) -> Self {
        let post = |side: &super::decide::SideCoverage| PostSideCoverage {
            prices: side.prices,
            valued: side.valued,
            no_legal_quantity: side.no_legal_quantity,
            uncovered: side.uncovered,
        };
        Self {
            pair_nonpositive_leg: coverage.pair_nonpositive_leg,
            pair_positive_mixed: coverage.pair_positive_mixed,
            pair_crossed: coverage.pair_crossed,
            terminal_unavailable: coverage.terminal_unavailable,
            score_unavailable: coverage.score_unavailable,
            legal_refused: coverage.legal_refused,
            positive_gain: coverage.positive_gain,
            candidates: std::mem::take(&mut coverage.candidates),
            candidate_values_pico: std::mem::take(&mut coverage.candidate_values_pico),
            winner: coverage.winner.take(),
            positive_audits: std::mem::take(&mut coverage.positive_audits),
            opening_nonpositive: std::mem::take(&mut coverage.opening_nonpositive),
            evidence: ScanEvidence::default(),
            no_service: coverage.no_service,
            mandate_refused: coverage.mandate_refused,
            unsafe_pair: coverage.unsafe_pair,
            nonpositive_gain: coverage.nonpositive_gain,
            numerical_gain: coverage.numerical_gain,
            best_rejected_pico: coverage.best_rejected_pico,
            rejected_index: coverage.rejected_index,
            rejected_opening_nano: coverage.rejected_opening_nano,
            reference_lots: coverage.reference_lots,
            peak_reserved_bytes,
            local_rows: coverage.matched_rows,
            bbo_changed: (priced.bid_ticks, priced.ask_ticks) != (live.bid_ticks, live.ask_ticks),
            depth_changed: priced.depth_lots != live.depth_lots
                || priced.next_gap_ticks != live.next_gap_ticks
                || priced.next_depth_lots != live.next_depth_lots,
            mark_changed: priced.mark_ticks != live.mark_ticks
                || priced.mark_floor_ticks != live.mark_floor_ticks
                || priced.margin_mark_atoms != live.margin_mark_atoms,
            plans_domain: coverage.plans,
            plans_visited: coverage.visited,
            plans_refused: coverage.refused,
            plans_quota_refused: coverage.quota_refused,
            quantities_valued: coverage.valued.saturating_sub(1),
            prices_valued: coverage.sides[0]
                .valued
                .saturating_add(coverage.sides[1].valued),
            prices_uncovered: coverage.sides[0]
                .uncovered
                .saturating_add(coverage.sides[1].uncovered),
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
/// disjoint, `uncovered` counts prices without size support.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostSideCoverage {
    pub prices: u32,
    /// At least one proposal valued, including joint proposals.
    pub valued: u32,
    /// No legal size: the mandate capacity or inventory room is below the
    /// venue minimum at the price.
    pub no_legal_quantity: u32,
    /// No supported size proposal.
    pub uncovered: u32,
}

#[cfg(test)]
mod current_format {
    use super::*;

    #[test]
    fn scan_requires_current_fields_and_rejects_retired_fields() {
        let current = serde_json::to_value(LiveScanCoverage::default()).unwrap();
        assert!(serde_json::from_value::<LiveScanCoverage>(current.clone()).is_ok());
        for field in ["local_rows", "peak_reserved_bytes", "positive_audits"] {
            let mut missing = current.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<LiveScanCoverage>(missing).is_err());
        }
        let mut stale = current;
        stale["next_post"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<LiveScanCoverage>(stale).is_err());
    }

    #[test]
    fn missing_fifo_tail_is_not_an_empty_tail() {
        let current = serde_json::to_value(super::super::execution::QueueBelief::point(1)).unwrap();
        let mut missing = current.clone();
        missing.as_object_mut().unwrap().remove("beyond");
        assert!(serde_json::from_value::<super::super::execution::QueueBelief>(current).is_ok());
        assert!(serde_json::from_value::<super::super::execution::QueueBelief>(missing).is_err());
    }
}


fn absent_diagnostic<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[test]
fn legacy_scan_keeps_its_coordinates_and_does_not_invent_fair_prices() {
    let old = ScanEvidence {
        features_nano: Some([1,2,3,4,5,6,7]),
        path_move_microticks: Some(-125000),
        ..Default::default()
    };
    let encoded = serde_json::to_string(&old).unwrap();
    assert!(!encoded.contains("fair_microticks"));
    assert!(!encoded.contains("response_features_nano"));
    let decoded:ScanEvidence=serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded,old);
    assert_eq!(serde_json::to_string(&decoded).unwrap(),encoded);
    let new=ScanEvidence { response_features_nano:Some([8,9,10]),
        fair_microticks:[Some(10);3],..old };
    assert_eq!(serde_json::from_slice::<ScanEvidence>(&serde_json::to_vec(&new).unwrap()).unwrap(),new);
}
