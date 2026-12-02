//! Legal reference actions, inventory-policy rows and published-action
//! execution. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::fill::FillMoments;
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items, reserve_solver_buffers, solver_resource_exhausted, InventoryComparisonScratch, InventoryState};
use super::kernel::{self, CommandTransition, KernelInput, KernelOrder, RestingAge};
use super::market::Touch;
use super::model::{CommandOperation, Model};
use super::reward::ValueVector;
use super::snapshot::LocalContinuation;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
use serde::{Deserialize, Serialize};

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
#[derive(Clone)]
pub struct ControlInputs<'a> {
    pub now_ns: u64,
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
    pub memory_error_by_decay: Vec<f64>,
    pub features: Vec<f64>,
    pub orders: Vec<OrderBelief>,
    /// Every command identity that still owns an order, including waiting commands.
    pub(crate) unresolved_order_ids: std::collections::BTreeSet<u64>,
    pub(crate) reachable_inventory_lots: [i64; 2],
    pub(crate) own_price_bounds: Vec<(i8, i64)>,
    /// Reports or commands whose quantity cannot yet be allocated to an order.
    pub(crate) unallocated_execution: bool,
    /// Additional Post capacity before checking price-specific rules.
    /// None excludes the direction by mandate. Some(0) still permits Amend.
    pub bid_lots: Option<i64>,
    pub ask_lots: Option<i64>,
    pub amend_allowed: bool,
    pub cancel_allowed: bool,
    pub money_per_lot_tick: f64,
    pub maker_fee_rate: f64,
    pub capital_money: f64,
    /// Venue requests still admissible for economic commands at the cut.
    pub request_headroom: u32,
    /// Next official Funding settlement on the decision clock.
    pub funding_review_limit_ns: u64,
    pub seconds_to_expiry: f64,
    pub next_order_id: u64,
    pub next_command_id: u64,
}

impl ControlInputs<'_> {
    /// Prove from the current order and venue constraints that Keep is the
    /// only ordinary action. Pending or ambiguous obligations need reconciliation.
    pub(crate) fn only_wait_is_admissible(&self) -> Result<bool> {
        if self.unallocated_execution || !self.unresolved_order_ids.is_empty()
        {
            return Ok(false);
        }
        let mut occupied = [false; 2];
        for order in self.orders.iter().filter(|order| order.remaining_lots > 0) {
            if !order.resting || order.command_pending || order.reduce_only || !matches!(order.side, -1 | 1) {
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
        let can_amend = self.amend_allowed && occupied.into_iter().zip([self.bid_lots, self.ask_lots])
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
        Ok(occupied.into_iter().zip([self.bid_lots, self.ask_lots])
            .all(|(present, room)| present || room.is_none_or(|capacity| capacity < minimum)))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    Amend {
        order_id: u64,
        price_ticks: i64,
        total_lots: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub label: String,
    pub kind: CandidateKind,
    pub plan: Plan,
    pub risk_increasing: bool,
    pub requests: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evaluated {
    pub candidate: Candidate,
    /// Paired vector advantage for Keep and the selected economic action, or
    /// when a joint outstanding-execution bound requires vector scoring.
    pub value: Option<ValueVector>,
    /// Economic advantage of the candidate over the baseline.
    pub score: Interval,
    pub elapsed_seconds: Interval,
    pub rows: usize,
    /// Fill forecast from the same command branches used to compute value.
    #[serde(deserialize_with = "Option::deserialize")]
    pub command_fill_forecast: Option<FillMoments>,
    /// Paired inventory-generator contribution in score units per second.
    /// Whole-path execution scores remain a separate contribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_jump_advantage_per_second: Option<Interval>,
    /// The paired advantage estimate per second that ranked and admitted
    /// this candidate, inside `score`. Absent: the midpoint of `score`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_center_per_second: Option<f64>,
    /// Value of the target active quote versus leaving it absent, including
    /// queue-conditioned residuals and one request but before command races.
    pub reference_fifo_value: Option<Interval>,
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
        let mut orders: Vec<_> = inputs.orders.iter().filter(|order| order.remaining_lots > 0)
            .map(|order| DesiredQuote {
                key: OrderKey { id: order.order_id, generation: order.generation },
                side: order.side,
                price_ticks: order.price_ticks,
                remaining_lots: order.remaining_lots,
            }).collect();
        orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
        Self { orders, reachable_inventory_lots: inputs.reachable_inventory_lots }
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
            CandidateKind::Post { side, price_ticks, lots } => {
                let [Command { action: Action::Post { key, .. }, .. }] = candidate.plan.commands.as_slice() else {
                    return Err("post target lacks a reserved order identity".into());
                };
                if self.orders.iter().any(|order| order.key.id == key.id) {
                    return Err("post target reuses a working order identity".into());
                }
                (DesiredQuote { key: key.clone(), side, price_ticks, remaining_lots: lots }, lots)
            }
            CandidateKind::Amend { order_id, price_ticks, total_lots } => {
                let index = self.working_order_index(inputs, order_id)?;
                let previous = target.orders.remove(index);
                let filled = inputs.orders.iter().find(|order| order.order_id == order_id
                    && order.generation == previous.key.generation)
                    .ok_or("missing amendment working order")?.filled_lots;
                let remaining_lots = total_lots.checked_sub(filled).ok_or("amendment quantity overflow")?;
                let extra = remaining_lots.saturating_sub(previous.remaining_lots).max(0);
                let generation = previous.key.generation.checked_add(1).ok_or("order generation overflow")?;
                (DesiredQuote {
                    key: OrderKey { id: order_id, generation },
                    side: previous.side, price_ticks, remaining_lots,
                }, extra)
            }
        };
        if !matches!(quote.side, -1 | 1) || quote.price_ticks <= 0 || quote.remaining_lots <= 0 {
            return Err("invalid desired quote".into());
        }
        let side = usize::from(quote.side > 0);
        target.reachable_inventory_lots[side] = target.reachable_inventory_lots[side]
            .checked_add(i64::from(quote.side) * extra).ok_or("desired exposure overflow")?;
        if target.orders.iter().any(|other| other.side == quote.side)
            || target.orders.len() >= 2
        {
            return Err("ordinary target exceeds one quote per side".into());
        }
        target.orders.push(quote);
        target.orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
        Ok(target)
    }

    fn working_order_index(&self, inputs: &ControlInputs<'_>, order_id: u64) -> Result<usize> {
        if inputs.unresolved_order_ids.contains(&order_id) {
            return Err("target order has an unresolved command".into());
        }
        let old = inputs.orders.iter().find(|order| order.order_id == order_id && order.resting
            && !order.command_pending && order.remaining_lots > 0)
            .ok_or("target has no confirmed working order")?;
        self.orders.iter().position(|quote| quote.key.id == order_id && quote.key.generation == old.generation)
            .ok_or_else(|| "target has no matching working order generation".into())
    }

    fn plan_from(&self, working: &Self, inputs: &ControlInputs<'_>, command_id: u64) -> Result<Plan> {
        let mut removed = working.orders.iter().filter(|quote| !self.orders.contains(quote));
        let mut added = self.orders.iter().filter(|quote| !working.orders.contains(quote));
        let (old, new) = (removed.next(), added.next());
        if removed.next().is_some() || added.next().is_some() {
            return Err("desired order set has no evaluated single-command transition".into());
        }
        let action = match (old, new) {
            (None, None) => return Ok(Plan::default()),
            (None, Some(quote)) => Action::Post {
                key: quote.key.clone(),
                side: quote.side,
                price: quote.price_ticks,
                lots: quote.remaining_lots,
            },
            (Some(quote), None) => Action::Cancel { key: quote.key.clone() },
            (Some(old), Some(new)) if old.key.id == new.key.id && old.side == new.side => {
                let working_order = inputs.orders.iter()
                    .find(|order| order.order_id == old.key.id && order.generation == old.key.generation)
                    .ok_or("desired amendment has no working order generation")?;
                Action::Amend {
                    key: old.key.clone(),
                    new_generation: new.key.generation,
                    price: new.price_ticks,
                    total_lots: new.remaining_lots.checked_add(working_order.filled_lots)
                        .ok_or("desired amendment total overflow")?,
                }
            }
            _ => return Err("desired replacement lacks an evaluated command sequence".into()),
        };
        let plan = Plan { commands: vec![Command { id: command_id, after_ack: Vec::new(), action }] };
        plan.validate()?;
        Ok(plan)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EconomicQualification {
    NotApplicable,
    PositiveEstimatedAdvantage,
    PositiveReferenceApproximation,
    PositiveMarginalAdvantage,
    PositiveLocalImprovement,
    CertifiedRanking,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReferenceUse {
    Conditional,
    StationaryWait,
    Approximate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub now_ns: u64,
    pub model_sha256: String,
    /// Economic snapshot identity.
    pub basis_sha256: String,
    pub evaluated: Vec<Evaluated>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluated_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omission_count: Option<usize>,
    pub baseline: usize,
    pub choice: Choice,
    /// The economically selected resting inventory obligations, before venue execution.
    #[serde(deserialize_with = "Option::deserialize")]
    pub desired_state: Option<DesiredState>,
    /// When the step is reviewed at the latest (ns).
    pub review_ns: u64,
    /// Candidates generated but not evaluated, with the reason.
    pub omissions: Vec<(String, String)>,
    pub horizon_seconds: f64,
    pub economic_qualification: EconomicQualification,
    /// Scheduling signal from inventory sensitivity or a possible ranking change.
    pub continuation_affects_choice: bool,
    /// Selected versus baseline, or the general bound when no command is selected.
    /// Holds with fixed short-term kernels, using a matching frozen comparison
    /// or a replacement inside the common reference envelope.
    #[serde(deserialize_with = "Option::deserialize")]
    pub continuation_replacement_error_per_second: Option<f64>,
    /// Work of the event-by-event resting propagation in this evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resting_propagation: Option<super::resting::RestingPropagationStats>,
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
            self.evaluated_count = Some(self.evaluated.len());
            if let Choice::Candidate(index) = self.choice && index > 0 {
                self.evaluated.swap(1, index);
                self.choice = Choice::Candidate(1);
                self.evaluated.truncate(2);
            } else {
                self.evaluated.truncate(1);
            }
        }
        if self.omissions.len() > 4 {
            self.omission_count = Some(self.omissions.len());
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

    pub(crate) fn economic_admission_matches(&self, chosen: &Evaluated, reference: ReferenceUse) -> bool {
        let score = chosen.score;
        let center = chosen.decision_center_per_second.unwrap_or_else(|| score.midpoint());
        if score.validate().is_err() || !(center > 0.0) || !score.contains(center) {
            return false;
        }
        if reference == ReferenceUse::Approximate {
            return self.economic_qualification == EconomicQualification::PositiveReferenceApproximation;
        }
        match self.economic_qualification {
            EconomicQualification::PositiveEstimatedAdvantage => score.lower <= 0.0,
            EconomicQualification::PositiveMarginalAdvantage
            | EconomicQualification::PositiveLocalImprovement
            | EconomicQualification::CertifiedRanking => score.lower > 0.0,
            EconomicQualification::NotApplicable | EconomicQualification::PositiveReferenceApproximation => false,
        }
    }

    pub(crate) fn selected_plan(&self, inputs: &ControlInputs<'_>) -> Result<Plan> {
        let chosen = self.chosen().ok_or("execution plan requires a chosen candidate")?;
        let [command] = chosen.candidate.plan.commands.as_slice() else {
            return Err("selected economic transition must have one evaluated command".into());
        };
        let desired = self.desired_state.as_ref().ok_or("economic decision lacks its desired state")?;
        let working = DesiredState::at_cut(inputs);
        if working.propose(inputs, &chosen.candidate)? != *desired {
            return Err("desired order set or exposure changed after valuation".into());
        }
        let plan = desired.plan_from(&working, inputs, command.id)?;
        if plan != chosen.candidate.plan {
            return Err("desired state differs from the economically evaluated transition".into());
        }
        Ok(plan)
    }
}

/// Passive tick range before intersecting it with observed depth.
fn passive_price_ticks(
    inputs: &ControlInputs<'_>,
    side: i8,
) -> std::ops::RangeInclusive<i64> {
    let (Some((venue_bid, venue_ask)), Some([minimum_ask, maximum_bid])) =
        (inputs.venue_passive_touch_atoms, inputs.venue_quote_bounds_atoms)
    else {
        return std::ops::RangeInclusive::new(1, 0);
    };
    let tick = i128::from(inputs.tick_atoms);
    let limits = &inputs.contract.limits;
    let ceiling_tick = |atoms: i128| atoms / tick + i128::from(atoms % tick != 0);
    let (mut low, mut high) = if side > 0 {
        let opposite = inputs.own_price_bounds.iter()
            .filter_map(|&(side, price)| (side < 0).then_some(price))
            .fold(inputs.touch.ask_ticks, i64::min);
        let upper = (i128::from(opposite) - 1)
            .min((i128::from(venue_ask) - 1) / tick)
            .min(maximum_bid / tick);
        (1, upper)
    } else {
        let opposite = inputs.own_price_bounds.iter()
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
    inputs: &ControlInputs<'_>, side: i8, prices: &std::ops::RangeInclusive<i64>,
) -> Option<std::ops::RangeInclusive<i64>> {
    let coverage = inputs.book.coverage.as_ref().filter(|_| inputs.book.invalid.is_none())?;
    let tick = inputs.tick_atoms;
    let floor = coverage.bid_floor.div_euclid(tick) + i64::from(coverage.bid_floor.rem_euclid(tick) != 0);
    Some(if side > 0 {
        (*prices.start()).max(floor)..=*prices.end()
    } else {
        *prices.start()..=(*prices.end()).min(coverage.ask_ceiling / tick)
    })
}

/// Build the bounded quote batch used by the Learner’s reference continuation.
/// Live Trader decisions use `optimize_live_quotes` and retain only an incumbent.
pub(crate) fn quote_candidates_with_work(
    inputs: &ControlInputs<'_>, model: &Model, work: &mut dyn SolverWork,
) -> Result<(Vec<Candidate>, [bool; 2])> {
    let mut candidates = Vec::new();
    reserve_candidate_batch(work, &mut candidates, 1)?;
    candidates.push(Candidate {
        label: "keep".into(),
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

/// One candidate's share of the live search: at most half of the time left
/// when its valuation starts, so a candidate whose propagation cannot finish
/// is omitted and the anytime search moves on to the next one.
struct CandidateSlice<'w> {
    inner: &'w mut dyn SolverWork,
    deadline: std::time::Instant,
    unclocked: u32,
}

const CANDIDATE_SLICE_ENDED: &str = "Unknown: candidate valuation used its share of the live search";

impl<'w> CandidateSlice<'w> {
    fn new(inner: &'w mut dyn SolverWork) -> Option<Self> {
        let left = inner.time_left()?;
        Some(Self { deadline: std::time::Instant::now() + left / 2, inner, unclocked: 0 })
    }

    fn check_time(&self) -> Result<()> {
        if std::time::Instant::now() >= self.deadline {
            return Err(CANDIDATE_SLICE_ENDED.into());
        }
        Ok(())
    }
}

impl SolverWork for CandidateSlice<'_> {
    fn remaining(&self) -> usize { self.inner.remaining() }
    fn constrain(&mut self, maximum: usize) { self.inner.constrain(maximum); }
    fn charge(&mut self, amount: usize) -> Result<()> {
        self.unclocked += 1;
        if self.unclocked >= 64 {
            self.unclocked = 0;
            self.check_time()?;
        }
        self.inner.charge(amount)
    }
    fn reserve(&mut self, additional_bytes: usize) -> Result<()> {
        self.check_time()?;
        self.inner.reserve(additional_bytes)
    }
    fn time_left(&self) -> Option<std::time::Duration> {
        let own = self.deadline.saturating_duration_since(std::time::Instant::now());
        Some(self.inner.time_left().map_or(own, |inner| inner.min(own)))
    }
}

/// One executable Post price with its legal quantity range.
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
        let atoms = lots.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
        Ok(inputs.contract.limits.check(self.price_atoms, atoms, false).is_ok())
    }

    fn visit_lots(
        &self, inputs: &ControlInputs<'_>, lots: i64, work: &mut dyn SolverWork,
        visit: &mut dyn FnMut(Candidate, &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        if lots < self.minimum || lots > self.max_lots { return Ok(()); }
        work.charge(1)?;
        if self.certified || self.legal(inputs, lots)? {
            reserve_live_candidate_storage(work, 1)?;
            visit(post_candidate(self.side, self.price, lots, inputs.next_order_id, inputs.next_command_id), work)?;
        }
        Ok(())
    }
}

/// Executable Post prices with depth coverage, in tick order per side.
/// Coverage is indexed by side > 0 and is returned only after a complete scan.
fn post_rows(
    inputs: &ControlInputs<'_>, model: &Model, occupied: [bool; 2],
    work: &mut dyn SolverWork,
) -> Result<(Vec<PostRow>, [bool; 2])> {
    // Index by side > 0, matching the working-order side table.
    let mut complete_by_side = [true; 2];
    let mut rows = Vec::new();
    if !inputs.contract.capabilities.post_only || inputs.request_headroom == 0 {
        return Ok((rows, complete_by_side));
    }
    for (side, capacity) in [(1i8, inputs.bid_lots), (-1i8, inputs.ask_lots)] {
        let index = usize::from(side > 0);
        if occupied[index] { continue; }
        let Some(max_lots) = capacity else { continue; };
        let complete = &mut complete_by_side[index];
        let max_lots = max_lots.min(model.support.maximum_order_lots)
            .min(inputs.contract.limits.max_quantity / inputs.lot_atoms);
        let passive = passive_price_ticks(inputs, side);
        if passive.is_empty() {
            continue;
        }
        let highest_passive_atoms = passive
            .end()
            .checked_mul(inputs.tick_atoms)
            .ok_or("quote price overflow")?;
        if max_lots < inputs.contract.minimum_post_lots(highest_passive_atoms)? {
            continue;
        }
        let Some(covered) = covered_price_ticks(inputs, side, &passive) else {
            *complete = false;
            continue;
        };
        // The venue minimum is nonincreasing in price. An uncovered lower
        // bid range can be excluded if even its highest tick is too small.
        if covered.is_empty() || *covered.end() < *passive.end() {
            *complete = false;
        } else if *covered.start() > *passive.start() {
            let highest_uncovered_tick = covered.start().checked_sub(1).ok_or("uncovered quote tick underflow")?;
            let highest_uncovered = highest_uncovered_tick
                .checked_mul(inputs.tick_atoms)
                .ok_or("quote price overflow")?;
            *complete &= max_lots < inputs.contract.minimum_post_lots(highest_uncovered)?;
        }
        for price in covered {
            work.charge(1)?;
            let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
            let minimum = inputs.contract.minimum_post_lots(price_atoms)?;
            if max_lots < minimum { continue; }
            let mut row = PostRow { side, price, price_atoms, minimum, max_lots, certified: false };
            if super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms).is_none() {
                *complete &= !row.legal(inputs, max_lots)?;
                continue;
            }
            // The public same-price FIFO law values every legal quantity. At
            // fixed price, quantity and minimum notional are interval
            // constraints on exchange lots: both endpoints certify the range.
            row.certified = row.legal(inputs, minimum)? && row.legal(inputs, max_lots)?
                && inputs.lot_atoms == inputs.contract.limits.units.lot;
            reserve_solver_items::<PostRow>(work, 1)?;
            rows.push(row);
        }
    }
    Ok((rows, complete_by_side))
}

/// Stream executable Post geometries into the caller’s work budget.
/// Coverage is indexed by side > 0 and is returned only after a complete scan.
fn visit_posts(
    inputs: &ControlInputs<'_>, model: &Model, occupied: [bool; 2],
    work: &mut dyn SolverWork,
    mut visit: impl FnMut(Candidate, &mut dyn SolverWork) -> Result<()>,
) -> Result<[bool; 2]> {
    let (rows, complete) = post_rows(inputs, model, occupied, work)?;
    for row in &rows {
        for lots in row.minimum..=row.max_lots {
            row.visit_lots(inputs, lots, work, &mut visit)?;
        }
    }
    Ok(complete)
}

/// Stream Posts nearest the touch first: by ticks away from the own-side
/// touch, then smallest size, alternating sides. Only the price rows are
/// materialized, so a bounded search pays only for the quotes it values.
fn visit_posts_nearest(
    inputs: &ControlInputs<'_>, model: &Model, occupied: [bool; 2],
    work: &mut dyn SolverWork,
    visit: &mut dyn FnMut(Candidate, &mut dyn SolverWork) -> Result<()>,
) -> Result<[bool; 2]> {
    let (mut rows, complete) = post_rows(inputs, model, occupied, work)?;
    let away = |row: &PostRow| (if row.side > 0 {
        inputs.touch.bid_ticks - row.price
    } else {
        row.price - inputs.touch.ask_ticks
    }).max(0);
    rows.sort_unstable_by_key(|row| (away(row), row.side));
    let mut start = 0;
    while start < rows.len() {
        let distance = away(&rows[start]);
        let end = rows[start..].iter().position(|row| away(row) != distance)
            .map_or(rows.len(), |offset| start + offset);
        let group = &rows[start..end];
        let lowest = group.iter().map(|row| row.minimum).min().unwrap_or(0);
        let highest = group.iter().map(|row| row.max_lots).max().unwrap_or(-1);
        // Dyadic multiples of the smallest size and the largest first, as in
        // the reference continuation; a bounded search then spans the whole
        // size range before it refines between those sizes.
        let mut dyadic = Vec::new();
        let mut size = lowest.max(1);
        while size < highest {
            dyadic.push(size);
            size = size.saturating_mul(2);
        }
        if highest >= lowest { dyadic.push(highest); }
        let rest = (lowest..=highest).filter(|lots| dyadic.binary_search(lots).is_err());
        for lots in dyadic.iter().copied().chain(rest) {
            for row in group {
                row.visit_lots(inputs, lots, work, visit)?;
            }
        }
        start = end;
    }
    Ok(complete)
}

/// Admit the quantity search before allocating its plans. The bound includes
/// vector growth while the existing allocation is still live, one command per
/// plan, and formatting storage for three signed 64-bit decimal integers.
fn admit_candidate_batch(work: &mut dyn SolverWork, retained: usize, additional: usize) -> Result<()> {
    work.charge(additional)?;
    let capacity = retained.saturating_add(additional);
    const LABEL_BYTES: usize = "amend-".len() + 3 * "-9223372036854775808".len() + 2;
    reserve_solver_buffers(work, &[
        (capacity, std::mem::size_of::<[Candidate; 2]>()),
        (additional, std::mem::size_of::<Command>()),
        (additional, std::mem::size_of::<[u8; 2 * LABEL_BYTES]>()),
    ])
}

fn reserve_candidate_batch(
    work: &mut dyn SolverWork,
    candidates: &mut Vec<Candidate>,
    additional: usize,
) -> Result<()> {
    admit_candidate_batch(work, candidates.len(), additional)?;
    candidates.try_reserve(additional)
        .map_err(|_| "candidate vector allocation failed".into())
}

/// The own orders the kernel sees under a candidate.
fn resting_orders(inputs: &ControlInputs<'_>) -> Result<Vec<KernelOrder>> {
    inputs.orders.iter().filter(|order| order.resting && !order.command_pending
        && !inputs.unresolved_order_ids.contains(&order.order_id) && order.remaining_lots > 0)
        .map(|order| {
            Ok(KernelOrder {
                key: OrderKey { id: order.order_id, generation: order.generation },
                side: order.side,
                price_ticks: order.price_ticks,
                remaining_lots: order.remaining_lots,
                total_lots: order.remaining_lots.checked_add(order.filled_lots).ok_or("order total overflow")?,
                ahead_lots: order.queue_ahead_lots.ok_or("Unknown: active order has no queue coverage")?,
                resting_age: order.confirmed_resting_since_ns
                    .and_then(|since| inputs.now_ns.checked_sub(since))
                    .map_or(RestingAge::Unknown, RestingAge::Confirmed),
            })
        })
        .collect()
}

// Only reuse entry depth within a single immutable order-book cut.
fn command_transition_with_depth(
    inputs: &ControlInputs<'_>, candidate: &Candidate, last_depth: &mut Option<((i8, i64), Interval)>,
) -> Result<CommandTransition> {
    let mut requested = |key: OrderKey, side: i8, price: i64, lots: i64| -> Result<KernelOrder> {
        let ahead_lots = match *last_depth {
            Some((geometry, ahead)) if geometry == (side, price) => ahead,
            _ => {
                let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("candidate price overflow")?;
                let ahead = super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms)
                    .ok_or("Unknown: candidate price has no queue coverage")?;
                let bounds = Interval::new(0.0, Interval::from_integer(i128::from(ahead)).upper)?;
                *last_depth = Some(((side, price), bounds));
                bounds
            }
        };
        Ok(KernelOrder {
            key, side, price_ticks: price, remaining_lots: lots, total_lots: lots,
            ahead_lots,
            resting_age: RestingAge::Entry,
        })
    };
    let action = &candidate.plan.commands.first().ok_or("candidate has no command")?.action;
    Ok(match action {
        Action::Post { key, side, price, lots } => CommandTransition {
            operation: CommandOperation::Post,
            previous: None,
            requested: Some(requested(key.clone(), *side, *price, *lots)?),
        },
        Action::Cancel { key } => CommandTransition {
            operation: CommandOperation::Cancel,
            previous: Some(key.clone()),
            requested: None,
        },
        Action::Amend { key, new_generation, price, total_lots } => {
            let previous = inputs.orders.iter()
                .find(|order| order.order_id == key.id && order.generation == key.generation && order.resting)
                .ok_or("amendment targets no matching resting generation")?;
            let remaining = total_lots.checked_sub(previous.filled_lots)
                .filter(|&lots| lots > 0).ok_or("amendment has no requested residual")?;
            CommandTransition {
                operation: CommandOperation::Amend,
                previous: Some(key.clone()),
                requested: Some(KernelOrder { total_lots: *total_lots, ..requested(OrderKey { id: key.id, generation: *new_generation },
                    previous.side, *price, remaining)? }),
            }
        }
        Action::Reduce { .. } => return Err("reduce has no passive command race".into()),
    })
}

/// Assemble reference rows under one public market law without sending.
pub(crate) fn inventory_reference_rows(
    inputs: &ControlInputs<'_>,
    model: &Model,
    continuation: &LocalContinuation,
    lattice: &std::ops::RangeInclusive<i64>,
    lots: i64,
    candidates: &[&Candidate],
    review_end_ns: u64,
    deadline_seconds: Interval,
    source_remaining: Interval,
    mut terminal_paths: Option<&mut kernel::TerminalCommandPathProducer<'_>>,
    waiting_capital: Interval,
    disposal: &ValueVector,
    constraints: Option<&super::reward::OperatingConstraints>,
    build_waiting: bool,
    review: &mut Option<kernel::InventoryReview>,
    continuation_values: Option<&super::inventory::InventoryValues>,
    work: &mut dyn SolverWork,
    mut forecast: Option<&mut Option<FillMoments>>,
) -> Result<(Option<InventoryState>, Vec<InventoryState>)> {
    if forecast.is_some() && candidates.len() != 1 {
        return Err("a command forecast requires one selected candidate".into());
    }
    if terminal_paths.is_some() && (candidates.len() != 1 || constraints.is_some()) {
        return Err("truncated path evidence requires one original command review".into());
    }
    if !build_waiting && candidates.is_empty() {
        return Ok((None, Vec::new()));
    }
    waiting_capital.validate()?;
    let horizon_seconds = review_end_ns.checked_sub(inputs.now_ns)
        .ok_or("reference review deadline precedes its source")? as f64 / 1e9;
    let anchor_remaining = Interval::point(
        continuation.operating_end_ns.checked_sub(inputs.now_ns)
            .ok_or("reference review source follows the operating end")? as f64 / 1e9,
    );
    let regional = source_remaining != anchor_remaining;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        mark_support_ticks: inputs.mark_domain_ticks,
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        memory_error_by_decay: &inputs.memory_error_by_decay,
        features: &inputs.features,
        inventory_lots: lots,
        touch: inputs.touch.clone(),
        // Inventory continuation is the no-resting-order reference baseline.
        // Actual orders are valued separately by LocalContinuation so their
        // residual value is not counted again in H(q).
        orders: Vec::new(),
        horizon_seconds,
        money_per_lot_tick: inputs.money_per_lot_tick,
        maker_fee_rate: inputs.maker_fee_rate,
        mark_variation: continuation.mark_variation()?,
        capital_money: waiting_capital.upper,
        requests: 0.0,
    };
    if review.is_none() {
        *review = Some(kernel::InventoryReview::new(
            &probe, continuation.operating_end_ns, review_end_ns, deadline_seconds, work,
        )?);
    }
    let review = review.as_mut().ok_or("reference market review unavailable")?;
    if review.review_end_ns() != review_end_ns {
        return Err("reference market review reused at a different deadline".into());
    }
    review.require_source(&probe, continuation.operating_end_ns, deadline_seconds)?;
    let waiting = build_waiting.then(|| {
        review.waiting_state(lots, waiting_capital, disposal.clone(), constraints, work)
    }).transpose()?;
    if candidates.is_empty() {
        return Ok((waiting, Vec::new()));
    }
    let fee_rounding_scale = inputs.contract.fee_schedule.as_ref()
        .filter(|fees| fees.usable_at(inputs.now_ns / 1_000_000))
        .ok_or("Unknown: reference cycle lacks a current fee schedule")?.rounding_scale;
    let command_probe = KernelInput { requests: 1.0, ..probe };
    reserve_solver_items::<InventoryState>(work, candidates.len())?;
    let mut alternatives = Vec::with_capacity(candidates.len());
    let mut last_depth = None;
    // This reference cycle starts without existing orders. The Learner's
    // lattice and quote gates already reserve the real execution obligations.
    let require_regional_evidence = regional || terminal_paths.is_some();
    for &candidate in candidates {
        let CandidateKind::Post { side, price_ticks, lots: quote_lots } = candidate.kind else {
            return Err("inventory-only reference cycle requires a new quote".into());
        };
        let state = (|| -> Result<InventoryState> {
            let command = command_transition_with_depth(inputs, candidate, &mut last_depth)?;
            let mut forecast_data = kernel::CommandForecast::default();
            let state = kernel::command_inventory_state(
                &command_probe, review, &command, continuation, source_remaining, terminal_paths.take(), fee_rounding_scale,
                lattice, disposal.clone(), constraints, work, inputs.contract,
                // A resting remainder is valued under the installed inventory
                // continuation H; only the first solve, without one, cancels
                // it at the next cut.
                continuation_values, None, forecast.as_ref().map(|_| &mut forecast_data),
            )?;
            if let Some(output) = forecast.as_deref_mut() {
                *output = forecast_data.evaluate(work).unwrap_or_default();
            }
            Ok(state)
        })();
        match state {
            Ok(mut state) => {
                state.reference_action = Some(super::inventory::ReferenceQuote {
                    inventory_lots: lots, side, price_ticks, lots: quote_lots,
                    improvement_per_second: Interval::point(0.0),
                    ranking_margin_per_second: None,
                });
                alternatives.push(state);
            }
            Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
            Err(reason) if require_regional_evidence => return Err(reason),
            Err(reason) if reason.starts_with("Unknown:") => {}
            Err(reason) => return Err(reason),
        }
    }
    Ok((waiting, alternatives))
}

fn visit_cancels(
    inputs: &ControlInputs<'_>, work: &mut dyn SolverWork,
    mut consider: impl FnMut(CandidateKind, Action, &mut dyn SolverWork) -> Result<()>,
) -> Result<()> {
    if inputs.cancel_allowed {
        for order in inputs.orders.iter().filter(|order| order.remaining_lots > 0) {
            work.charge(1)?;
            let key = OrderKey { id: order.order_id, generation: order.generation };
            consider(CandidateKind::Cancel { order_id: key.id }, Action::Cancel { key }, work)?;
        }
    }
        Ok(())
}

fn visit_amends(
    inputs: &ControlInputs<'_>, model: &Model, duplicate: bool, work: &mut dyn SolverWork,
    mut consider: impl FnMut(CandidateKind, Action, &mut dyn SolverWork) -> Result<()>,
) -> Result<bool> {
    let live = || inputs.orders.iter().filter(|order| order.remaining_lots > 0);
    let mut amend_domain_complete = true;
    if !duplicate && inputs.amend_allowed {
            for order in live() {
                work.charge(1)?;
                // None denotes a direction excluded by the mandate.
                // Zero additional Post capacity still allows replacing
                // the executable residual of an existing order.
                let capacity = if order.side > 0 { inputs.bid_lots } else { inputs.ask_lots };
                if capacity.is_none() {
                    continue;
                }
                // Venue filters apply to the amended total, while the
                // command kernel values only its unfilled residual.
                let minimum_residual_total = order.filled_lots.checked_add(1)
                    .ok_or("amend total overflow")?;
                let maximum_total = model.support.maximum_order_lots
                    .min(inputs.contract.limits.max_quantity / inputs.lot_atoms);
                let passive = passive_price_ticks(inputs, order.side);
                if passive.is_empty() || maximum_total < minimum_residual_total {
                    continue;
                }
                let highest_price = passive.end().checked_mul(inputs.tick_atoms)
                    .ok_or("amend price overflow")?;
                if maximum_total < inputs.contract.minimum_post_lots(highest_price)? {
                    continue;
                }
                let Some(covered) = covered_price_ticks(inputs, order.side, &passive) else {
                    amend_domain_complete = false;
                    continue;
                };
                if covered.is_empty() || *covered.end() < *passive.end() {
                    amend_domain_complete = false;
                } else if *covered.start() > *passive.start() {
                    let highest_uncovered = covered.start().checked_sub(1)
                        .and_then(|price| price.checked_mul(inputs.tick_atoms))
                        .ok_or("uncovered amend price overflow")?;
                    amend_domain_complete &= maximum_total
                        < inputs.contract.minimum_post_lots(highest_uncovered)?;
                }
                let new_generation = order.generation.checked_add(1)
                    .ok_or("amend generation overflow")?;
                for price_ticks in covered {
                    work.charge(1)?;
                    let price_atoms = price_ticks.checked_mul(inputs.tick_atoms)
                        .ok_or("amend price overflow")?;
                    let minimum_total = inputs.contract.minimum_post_lots(price_atoms)?
                        .max(minimum_residual_total);
                    for total_lots in minimum_total..=maximum_total {
                        work.charge(1)?;
                        let remaining_lots = total_lots.checked_sub(order.filled_lots)
                            .ok_or("amend residual overflow")?;
                        if order.price_ticks == price_ticks && order.remaining_lots == remaining_lots {
                            continue;
                        }
                        let quantity_atoms = total_lots.checked_mul(inputs.lot_atoms)
                            .ok_or("amend quantity overflow")?;
                        if inputs.contract.limits.check(price_atoms, quantity_atoms, false).is_err() {
                            continue;
                        }
                        let key = OrderKey { id: order.order_id, generation: order.generation };
                        consider(CandidateKind::Amend { order_id: key.id, price_ticks, total_lots },
                            Action::Amend { key, new_generation, price: price_ticks, total_lots }, work)?;
                    }
                }
            }
        }
    Ok(amend_domain_complete)
}

fn working_probe<'a>(
    inputs: &'a ControlInputs<'_>, model: &'a Model, continuation: &LocalContinuation,
    horizon: f64,
) -> Result<(KernelInput<'a>, u8)> {
    let fee_rounding_scale = inputs.contract.fee_schedule.as_ref()
        .filter(|fees| fees.usable_at(inputs.now_ns / 1_000_000))
        .ok_or("Unknown: working transition lacks a current fee schedule")?.rounding_scale;
    let orders = resting_orders(inputs)?;
    let mark_support = inputs.mark_domain_ticks;
    let gross_lots = orders.iter().try_fold(inputs.inventory_lots.unsigned_abs(), |gross, order| {
        gross.checked_add(order.remaining_lots.unsigned_abs()).ok_or("working capital quantity overflow")
    })?;
    let quoted_price = orders.iter().map(|order| order.price_ticks).max().unwrap_or(0);
    let capital_money = kernel::gross_capital_money(inputs.contract, mark_support, quoted_price, gross_lots)?;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        mark_support_ticks: mark_support,
        law: &model.market, execution: &model.execution,
        memory_h: &inputs.memory_h, memory_error_by_decay: &inputs.memory_error_by_decay,
        features: &inputs.features, inventory_lots: inputs.inventory_lots, touch: inputs.touch.clone(),
        orders, horizon_seconds: horizon,
        money_per_lot_tick: inputs.money_per_lot_tick, maker_fee_rate: inputs.maker_fee_rate,
        mark_variation: continuation.mark_variation()?,
        capital_money, requests: 0.0,
    };
    Ok((probe, fee_rounding_scale))
}

fn post_candidate(side: i8, price: i64, lots: i64, order_id: u64, command_id: u64) -> Candidate {
    Candidate {
        label: format!("post-{side}-{price}-{lots}"),
        kind: CandidateKind::Post { side, price_ticks: price, lots },
        plan: Plan {
            commands: vec![Command {
                id: command_id,
                after_ack: Vec::new(),
                action: Action::Post {
                    key: OrderKey { id: order_id, generation: 0 },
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

pub(crate) fn frozen_reference_post(
    inputs: &ControlInputs<'_>, model: &Model, side: i8, price: i64, lots: i64,
    work: &mut dyn SolverWork,
) -> Result<Candidate> {
    let passive = passive_price_ticks(inputs, side);
    if inputs.request_headroom == 0
        || !inputs.contract.capabilities.post_only
        || lots <= 0 || lots > model.support.maximum_order_lots
        || !covered_price_ticks(inputs, side, &passive).is_some_and(|range| range.contains(&price))
    {
        return Err("frozen reference post is outside the current quote domain".into());
    }
    work.charge(1)?;
    reserve_live_candidate_storage(work, 1)?;
    Ok(post_candidate(side, price, lots, inputs.next_order_id, inputs.next_command_id))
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
    reference: ReferenceUse,
    valuation_cut_sha256: Option<&str>,
    latest_review_ns: u64,
    started: std::time::Instant,
    check_solver_resources: fn(usize) -> Result<()>,
    quote_legal: impl Fn(&Plan, u64) -> Result<()>,
) -> Result<Decision> {
    let room_ns = latest_review_ns.checked_sub(inputs.now_ns).filter(|elapsed| *elapsed > 0)
        .ok_or("published reference review deadline has elapsed")?;
    // The decision runs on the event thread, which must also renew its writer
    // lease; its compute time is bounded by that host budget as well.
    let budget_ns = EVENT_THREAD_COMPUTE_BUDGET_NS.with(std::cell::Cell::get);
    let mut work = super::inventory::ResourceLimitedWork::new(
        control.active_continuation().inventory_boundary.maximum_solver_work, check_solver_resources, started,
        std::time::Duration::from_nanos(room_ns.min(budget_ns)),
    )?;
    let only_wait = inputs.only_wait_is_admissible()?;
    let duration_ns = room_ns;
    let review_ns = inputs.now_ns + duration_ns;
    work.limit_duration(started, std::time::Duration::from_nanos(duration_ns))?;
    let horizon = duration_ns as f64 / 1e9;
    let working = DesiredState::at_cut(inputs);
    let elapsed_seconds = Interval::new(0.0, horizon)?;
    let mut decision = Decision {
        now_ns: inputs.now_ns,
        model_sha256: model.sha256()?,
        basis_sha256: control.sha256()?,
        evaluated_count: None, omission_count: None,
        evaluated: vec![Evaluated {
            candidate: Candidate {
                label: "keep".into(), kind: CandidateKind::Keep,
                plan: Plan::default(), risk_increasing: false, requests: 0,
            },
            value: None, score: Interval::point(0.0), elapsed_seconds, rows: 0,
            command_fill_forecast: None,
            inventory_jump_advantage_per_second: None,
            decision_center_per_second: None,
            reference_fifo_value: None,
        }],
        baseline: 0, choice: Choice::Baseline, desired_state: Some(working.clone()),
        review_ns, omissions: Vec::new(), horizon_seconds: horizon,
        economic_qualification: EconomicQualification::NotApplicable,
        continuation_affects_choice: false,
        continuation_replacement_error_per_second: None, resting_propagation: None,
    };
    super::resting::take_propagation_stats();
    let execute = (|| -> Result<()> {
        if inputs.unallocated_execution || !inputs.unresolved_order_ids.is_empty()
            || inputs.orders.iter().any(|order| order.remaining_lots > 0
                && (!order.resting || order.command_pending || order.reduce_only))
        {
            return Err("outstanding execution requires reconciliation".into());
        }
        if review_ns >= inputs.funding_review_limit_ns {
            return Err("reference review reaches the Funding or clock validity limit".into());
        }
        let continuation = control.active_continuation();
        let boundary = &continuation.inventory_boundary;
        let values = &control.inventory_values;
        let lots = inputs.inventory_lots;
        let check_reachable = |state: &DesiredState| -> Result<()> {
            if state.reachable_inventory_lots.iter().any(|lots| values.lots().binary_search(lots).is_err()) {
                return Err("reachable inventory is outside the published reference lattice".into());
            }
            Ok(())
        };
        check_reachable(&working)?;
        if only_wait {
            return Ok(());
        }
        // SMDP policy execution (#485): the published policy's action at the
        // current inventory, at the same distance from its own side's touch
        // as at the solve cut. A resting order that differs from it is
        // cancelled first; the next decision posts the policy quote.
        if let super::snapshot::ContinuationApproximation::LocalReview { frozen_policy, .. } = &continuation.approximation {
            let target = frozen_policy.current_quote(lots, [inputs.touch.bid_ticks, inputs.touch.ask_ticks]);
            let resting: Vec<_> = inputs.orders.iter().filter(|order| order.remaining_lots > 0).collect();
            let candidate = match (target, resting.as_slice()) {
                (Some((side, price, quote_lots, _)), [order])
                    if order.side == side && order.price_ticks == price && order.remaining_lots == quote_lots => None,
                (_, [order, ..]) => {
                    if !inputs.cancel_allowed {
                        return Err("Unknown: the policy needs a cancel that is not allowed now".into());
                    }
                    let key = OrderKey { id: order.order_id, generation: order.generation };
                    Some((live_working_command(inputs, CandidateKind::Cancel { order_id: key.id }, Action::Cancel { key }, &mut work)?, 0.0))
                }
                (Some((side, price, quote_lots, improvement)), []) =>
                    Some((frozen_reference_post(inputs, model, side, price, quote_lots, &mut work)?, improvement)),
                (None, []) => None,
            };
            if let Some((candidate, improvement)) = candidate {
                let desired = working.propose(inputs, &candidate)?;
                check_reachable(&desired)?;
                if desired.plan_from(&working, inputs, inputs.next_command_id)? != candidate.plan {
                    return Err("live command differs from its desired transition".into());
                }
                quote_legal(&candidate.plan, review_ns)?;
                eprintln!("live policy: {} improvement {improvement:.6}/s at inventory {lots} lots", candidate.label);
                decision.economic_qualification = if candidate.risk_increasing {
                    EconomicQualification::PositiveEstimatedAdvantage
                } else {
                    EconomicQualification::NotApplicable
                };
                decision.evaluated_count = Some(1);
                decision.choice = Choice::Candidate(decision.evaluated.len());
                decision.evaluated.push(Evaluated {
                    candidate, value: None, score: Interval::point(improvement), elapsed_seconds, rows: 0,
                    command_fill_forecast: None, inventory_jump_advantage_per_second: None,
                    decision_center_per_second: Some(improvement), reference_fifo_value: None,
                });
                decision.desired_state = Some(desired);
            }
            return Ok(());
        }
        let origin = values.lots().binary_search(&lots)
            .map_err(|_| "Unknown: live action starts outside the inventory lattice")?;
        let lattice = *values.lots().first().ok_or("empty inventory lattice")?
            ..=*values.lots().last().ok_or("empty inventory lattice")?;
        let terminal = boundary.terminal.binary_search_by_key(&lots, |state| state.lots)
            .map_err(|_| "Unknown: live action lacks terminal disposal evidence")?;
        let disposal = &boundary.terminal[terminal].disposal;
        let remaining_at = |ns| continuation.operating_end_ns.checked_sub(ns)
            .map(|remaining| remaining as f64 / 1e9).ok_or("live action review exceeds operating horizon");
        let remaining = Interval::new(remaining_at(review_ns)?, remaining_at(inputs.now_ns)?)?;
        let (points, bands) = values.time_slices(remaining)?;
        let slices = points.len().saturating_add(bands.len());
        let constraints = &control.constraints;
        let (mut probe, fee_scale) = working_probe(inputs, model, continuation, horizon)?;
        if probe.orders.is_empty() {
            probe.capital_money = inputs.capital_money;
        }
        // The cut's displayed book, own quantity removed: the levels a
        // receding touch moves to in the resting propagation.
        let levels = super::resting::DisplayedLevels::from_book(
            inputs.book, inputs.tick_atoms, inputs.lot_atoms, &probe.orders,
        );
        let public_probe = KernelInput { orders: Vec::new(), touch: probe.touch.clone(), ..probe };
        let mut review = kernel::InventoryReview::new(
            &public_probe, continuation.operating_end_ns, review_ns, Interval::point(horizon), &mut work,
        )?;
        let replacement_error = if reference == ReferenceUse::Approximate {
            control.frozen_score_change_at(inputs.now_ns, valuation_cut_sha256)
                .and_then(|change| review.replacement_advantage_error_per_second(change).ok())
                .or_else(|| {
                    let score = constraints.score(continuation.resting_inventory_reference.as_ref()?).ok()?;
                    let change = score.sub(score).ok()?;
                    review.replacement_advantage_error_per_second(change).ok()
                })
        } else {
            None
        };
        let baseline = if probe.orders.is_empty() {
            review.waiting_state(lots, Interval::point(inputs.capital_money), disposal.clone(), Some(constraints), &mut work)?
        } else {
            review.keeping_state(
                &probe, continuation, fee_scale, &lattice, disposal.clone(), constraints,
                Some(values.as_ref()), inputs.contract, levels.as_ref(), &mut work,
            )?
        };
        let command_probe = KernelInput { requests: 1.0, ..probe };
        let stationary_wait = reference == ReferenceUse::StationaryWait;
        let terminal_score = |lot| -> Result<Interval> {
            let index = boundary.terminal.binary_search_by_key(&lot, |row| row.lots)
                .map_err(|_| "stationary Wait successor lacks terminal evidence")?;
            constraints.score(&boundary.terminal[index].disposal)
        };
        work.charge(slices)?;
        let origin_score = if stationary_wait { terminal_score(lots)? } else {
            values.score_at_slices(origin, points.clone(), bands.clone(), constraints)?
        };
        reserve_solver_items::<(i64, Interval)>(&mut work, values.lots().len().saturating_mul(4))?;
        admit_candidate_batch(&mut work, 0, 2)?;
        let mut paired_deltas = std::collections::HashMap::<i64, Interval>::new();
        let mut scratch = InventoryComparisonScratch::default();
        let mut last_depth = None;
        let mut best: Option<(Evaluated, DesiredState)> = None;
        let mut best_forecast = kernel::CommandForecast::default();
        let mut best_index = 0;
        let mut best_without_jump = ((0.0, 0.0), 0, None);
        let mut failure: Option<String> = None;
        let mut evaluated_count = 1usize;
        let mut rival_upper = f64::NEG_INFINITY;
        let mut rival_replacement_upper = f64::NEG_INFINITY;
        let mut best_replacement_error = None;
        let upper_after_replacement = |score: Interval, error: Option<f64>| {
            error.map_or(score.upper, |error| score.add(Interval::point(error))
                .map_or(f64::INFINITY, |shifted| shifted.upper))
        };
        let mut occupied = [false; 2];
        let mut duplicate = false;
        for order in &working.orders {
            duplicate |= std::mem::replace(&mut occupied[usize::from(order.side > 0)], true);
        }
        let mut sampled_scores: Vec<(String, f64, f64, f64)> = Vec::new();
        let mut sampled_stages: Vec<String> = Vec::new();
        let mut best_center: Option<(f64, f64)> = None;
        let mut sampled_action_text = String::new();
        let sampled_action = &mut sampled_action_text;
        let mut consider = |candidate: Candidate, work: &mut dyn SolverWork| -> Result<()> {
            let proposed = (|| -> Result<_> {
                let desired = working.propose(inputs, &candidate)?;
                check_reachable(&desired)?;
                if desired.plan_from(&working, inputs, inputs.next_command_id)? != candidate.plan {
                    return Err("live command differs from its desired transition".into());
                }
                Ok(desired)
            })();
            let desired = match proposed {
                Ok(desired) => desired,
                Err(reason) => {
                    failure.get_or_insert(reason);
                    return Ok(());
                }
            };
            let evaluated = (|| -> Result<_> {
                let mut sliced;
                let work: &mut dyn SolverWork = if work.time_left().is_some() {
                    sliced = CandidateSlice::new(&mut *work).ok_or("candidate slice lacks a deadline")?;
                    &mut sliced
                } else {
                    &mut *work
                };
                let command = command_transition_with_depth(inputs, &candidate, &mut last_depth)?;
                let mut forecast = kernel::CommandForecast::default();
                let action = kernel::command_inventory_state(
                    &command_probe, &mut review, &command, continuation, Interval::point(remaining.upper), None,
                    fee_scale, &lattice, disposal.clone(), Some(constraints), work, inputs.contract,
                    Some(values.as_ref()), levels.as_ref(), Some(&mut forecast),
                )?;
                super::inventory::COMPARISON_STAGES.with(|stages| stages.borrow_mut().clear());
                let (score, inventory_jump) = action.compare_review(
                    &baseline, constraints, &mut scratch, origin_score, work,
                    |successor, work| {
                        if let Some(&delta) = paired_deltas.get(&successor) {
                            return Ok(delta);
                        }
                        work.charge(slices.max(1))?;
                        let target = values.lots().binary_search(&successor)
                            .map_err(|_| "Unknown: live action successor outside the inventory lattice")?;
                        let delta = if stationary_wait { terminal_score(successor)?.sub(origin_score)? } else {
                            values.paired_score_difference(origin, target, points.clone(), bands.clone(), constraints)?
                        };
                        paired_deltas.insert(successor, delta);
                        Ok(delta)
                    },
                )?;
                let error = replacement_error.map(|full| {
                    action.replacement_uncoupled_mass_upper(&baseline, constraints, work)
                        .and_then(|mass| Interval::point(full).scale(mass))
                        .map_or(full, |bounded| bounded.upper.min(full))
                });
                if sampled_scores.is_empty() {
                    *sampled_action = action.summary(constraints);
                }
                Ok((score, inventory_jump, error, forecast))
            })();
            if let Ok((score, _, _, _)) = &evaluated
                && sampled_scores.is_empty()
            {
                static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if inputs.now_ns.saturating_sub(LAST.load(std::sync::atomic::Ordering::Relaxed)) >= 30_000_000_000 {
                    LAST.store(inputs.now_ns, std::sync::atomic::Ordering::Relaxed);
                    let stages = super::inventory::COMPARISON_STAGES.with(|stages| stages.borrow().iter()
                        .map(|(name, value)| format!("{name} ({:.3e}, {:.3e}, {:.3e})", value.lower, value.midpoint(), value.upper))
                        .collect::<Vec<_>>().join("; "));
                    eprintln!("live score stages: {stages}");
                    eprintln!("live score parts: score {score:?} origin {origin_score:?} action [{sampled_action}] baseline [{}] deltas {:?}",
                        baseline.summary(constraints), paired_deltas);
                }
            }
            let (score, inventory_jump, error, forecast) = match evaluated {
                Ok(metrics) => metrics,
                Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
                Err(reason) => {
                    failure.get_or_insert(reason);
                    return Ok(());
                }
            };
            evaluated_count = evaluated_count.saturating_add(1);
            if sampled_scores.len() < 8 {
                sampled_scores.push((candidate.label.clone(), score.lower, score.midpoint(), score.upper));
                sampled_stages.push(format!("{}: {}", candidate.label, super::inventory::COMPARISON_STAGES.with(|stages| stages.borrow().iter()
                    .map(|(name, value)| format!("{name} {:.3e}/{:.3e}", value.midpoint(), value.upper - value.lower))
                    .collect::<Vec<_>>().join(", "))));
            }
            // The decision statistic is the paired estimate: flow plus each
            // jump rate difference times its continuation difference, at
            // their centers. Joint refinement only intersects enclosures;
            // the midpoint of an intersection is not an estimate (a symmetric
            // joint bound erased every quote's sign). The estimate stays
            // inside the final enclosure.
            let center = super::inventory::COMPARISON_STAGES.with(|stages| stages.borrow().iter()
                .find(|(name, _)| *name == "coarse").map(|(_, coarse)| coarse.midpoint()))
                .filter(|center| center.is_finite() && score.contains(*center))
                .unwrap_or_else(|| score.midpoint());
            let rank = (center, score.lower);
            let improves = score.validate().is_ok() && center > 0.0
                && best_center.is_none_or(|current| rank > current);
            let jump_midpoint = inventory_jump.map_or(0.0, Interval::midpoint);
            let without_jump = (rank.0 - jump_midpoint, rank.1 - jump_midpoint);
            let improves_without_jump = reference == ReferenceUse::Approximate
                && without_jump.0.is_finite() && without_jump.1.is_finite()
                && without_jump.0 > 0.0 && without_jump > best_without_jump.0;
            if !improves {
                rival_upper = rival_upper.max(score.upper);
                rival_replacement_upper = rival_replacement_upper.max(upper_after_replacement(score, error));
                if improves_without_jump {
                    best_without_jump = (without_jump, evaluated_count, Some(candidate.plan));
                }
                return Ok(());
            }
            if let Err(reason) = quote_legal(&candidate.plan, review_ns) {
                failure.get_or_insert(reason);
                return Ok(());
            }
            if improves_without_jump {
                best_without_jump = (without_jump, evaluated_count, None);
            }
            best_index = evaluated_count;
            best_center = Some(rank);
            let evaluated = Evaluated {
                candidate, value: None, score, elapsed_seconds, rows: 0,
                command_fill_forecast: None,
                inventory_jump_advantage_per_second: inventory_jump,
                decision_center_per_second: Some(center),
                reference_fifo_value: None,
            };
            if let Some((displaced, _)) = best.replace((evaluated, desired)) {
                rival_upper = rival_upper.max(displaced.score.upper);
                rival_replacement_upper = rival_replacement_upper.max(
                    upper_after_replacement(displaced.score, best_replacement_error),
                );
            }
            best_replacement_error = error;
            best_forecast = forecast;
            Ok(())
        };
        let scan = (|| -> Result<bool> {
            // Search Cancel first and new quotes before scanning amended totals.
            visit_cancels(inputs, &mut work, |kind, action, work| {
                consider(live_working_command(inputs, kind, action, work)?, work)
            })?;
            // The anytime search values quotes nearest the touch first,
            // alternating sides, with the smallest size first: a bounded
            // search then covers the quotes most likely to trade.
            let posts_complete = duplicate || {
                let generation_started = std::time::Instant::now();
                let mut timings = Vec::new();
                let mut total = 0usize;
                let complete = visit_posts_nearest(inputs, model, occupied, &mut work, &mut |candidate: Candidate, work: &mut dyn SolverWork| -> Result<()> {
                    total += 1;
                    let label = (timings.len() < 4).then(|| candidate.label.clone());
                    let candidate_started = std::time::Instant::now();
                    let _ = super::resting::take_propagation_stats();
                    let outcome = consider(candidate, work);
                    if let Some(label) = label {
                        let stats = super::resting::take_propagation_stats();
                        timings.push((label, candidate_started.elapsed().as_millis(), format!(
                            "solves {} roots {} states {} kernels {} stopped {} resting {} ms expansion {} ms",
                            stats.solves, stats.roots, stats.states, stats.kernels, stats.stopped,
                            stats.elapsed_ns / 1_000_000, stats.expansion_ns / 1_000_000,
                        )));
                    }
                    outcome
                });
                {
                    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                    if inputs.now_ns.saturating_sub(LAST.load(std::sync::atomic::Ordering::Relaxed)) >= 30_000_000_000 {
                        LAST.store(inputs.now_ns, std::sync::atomic::Ordering::Relaxed);
                        eprintln!("live search: setup {} ms, {total} posts valued in {} ms, first {:?}",
                            generation_started.duration_since(started).as_millis(),
                            generation_started.elapsed().as_millis(), timings);
                    }
                }
                complete?
            }
                .into_iter().all(|complete| complete);
            let amendments_complete = visit_amends(inputs, model, duplicate, &mut work, |kind, action, work| {
                consider(live_working_command(inputs, kind, action, work)?, work)
            })?;
            Ok(posts_complete && amendments_complete)
        })();
        {
            static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if inputs.now_ns.saturating_sub(LAST.load(std::sync::atomic::Ordering::Relaxed)) >= 30_000_000_000 {
                LAST.store(inputs.now_ns, std::sync::atomic::Ordering::Relaxed);
                eprintln!("live scores (lower, mid, upper per second): {sampled_scores:?}");
                eprintln!("live stages (mid/width): {}", sampled_stages.join(" | "));
            }
        }
        let complete = match scan {
            Ok(complete) => complete,
            Err(reason) => {
                failure.get_or_insert(reason);
                false
            }
        };
        decision.evaluated_count = Some(evaluated_count);
        let covered = complete && failure.is_none();
        if let Some(reason) = failure.as_ref() {
            decision.omissions.push(("live-search".into(), reason.clone()));
        }
        let replacement_can_change_ranking = replacement_error.is_some_and(|error| match best.as_ref() {
            Some((selected, _)) => {
                let selected_error = best_replacement_error.unwrap_or(error);
                let selected_lower = Interval::point(selected.score.lower)
                    .sub(Interval::point(selected_error)).map_or(f64::NEG_INFINITY, |score| score.lower);
                let rival_can_overtake = rival_upper.is_finite() && Interval::point(selected.score.lower)
                    .sub(Interval::point(rival_upper)).map_or(true, |gap| gap.lower <= error)
                    && selected_lower <= rival_replacement_upper;
                selected_lower <= 0.0 || rival_can_overtake
            }
            None => rival_replacement_upper > 0.0,
        });
        if let Some((mut selected, desired)) = best {
            // Work exhaustion can leave a completed incumbent. An expired
            // review cannot be used even if that incumbent was fully evaluated;
            // the compute budget ending first does not expire the review.
            if started.elapsed() >= std::time::Duration::from_nanos(room_ns) {
                return Err("Unknown: inventory solver resource admission stopped: publication deadline".into());
            }
            decision.economic_qualification = if reference == ReferenceUse::Approximate {
                EconomicQualification::PositiveReferenceApproximation
            } else if selected.score.lower <= 0.0 {
                EconomicQualification::PositiveEstimatedAdvantage
            } else if covered && selected.score.lower > rival_upper.max(0.0) {
                EconomicQualification::CertifiedRanking
            } else if covered {
                EconomicQualification::PositiveLocalImprovement
            } else {
                EconomicQualification::PositiveMarginalAdvantage
            };
            let diagnostic = (|| -> Result<Option<super::fill::FillMoments>> {
                let diagnostic_duration = std::time::Duration::from_nanos(duration_ns)
                    .saturating_sub(started.elapsed());
                let mut diagnostic_work = super::inventory::ResourceLimitedWork::new(
                    boundary.maximum_solver_work, check_solver_resources, std::time::Instant::now(), diagnostic_duration,
                )?;
                best_forecast.evaluate(&mut diagnostic_work)
            })();
            match diagnostic {
                Ok(moments) => selected.command_fill_forecast = moments,
                Err(reason) => decision.omissions.push(("command-forecast".into(), reason)),
            }
            eprintln!("live choice: {} score ({}, {}, {}) center {:?} per second, inventory {} lots, {:?}",
                selected.candidate.label, selected.score.lower, selected.score.midpoint(), selected.score.upper, best_center,
                inputs.inventory_lots, decision.economic_qualification);
            decision.choice = Choice::Candidate(decision.evaluated.len());
            decision.evaluated.push(selected);
            decision.desired_state = Some(desired);
        } else if !covered {
            return Err(failure.unwrap_or_else(|| "live action search has incomplete coverage".into()));
        }
        // Check at most one additional plan, after the economic search is complete.
        decision.continuation_replacement_error_per_second = best_replacement_error.or(replacement_error);
        decision.continuation_affects_choice = replacement_can_change_ranking
            || (reference == ReferenceUse::Approximate
                && best_index != best_without_jump.1
                && best_without_jump.2.as_ref().is_none_or(|plan| quote_legal(plan, review_ns).is_ok()));
        Ok(())
    })();
    if let Err(reason) = execute {
        decision.choice = Choice::Unknown(reason);
        decision.desired_state = None;
    }
    let propagation = super::resting::take_propagation_stats();
    decision.resting_propagation = (propagation != Default::default()).then_some(propagation);
    Ok(decision)
}

fn reserve_live_candidate_storage(work: &mut dyn SolverWork, count: usize) -> Result<()> {
    const LABEL_BYTES: usize = 6 + 3 * 20 + 2;
    reserve_solver_buffers(work, &[
        (count, std::mem::size_of::<Candidate>()),
        (count, std::mem::size_of::<Command>()),
        (count, LABEL_BYTES),
    ])
}

fn live_working_command(
    inputs: &ControlInputs<'_>, kind: CandidateKind, action: Action, work: &mut dyn SolverWork,
) -> Result<Candidate> {
    reserve_live_candidate_storage(work, 1)?;
    let risk_increasing = matches!(action, Action::Amend { .. });
    let label = if risk_increasing { "amend" } else { "cancel" };
    Ok(Candidate {
        label: label.into(), kind, risk_increasing, requests: 1,
        plan: Plan { commands: vec![Command { id: inputs.next_command_id, after_ack: Vec::new(), action }] },
    })
}
