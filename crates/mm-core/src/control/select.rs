//! Legal reference actions, inventory-policy rows and published-action
//! execution. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::fill::FillMoments;
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items, reserve_solver_buffers, solver_resource_exhausted, InventoryState};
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
    /// Historical, read only: decisions journaled on 2026-12-03 between
    /// PR #609 and PR #619 carry it (a side quoted without a positive
    /// advantage, a departure from K7 since withdrawn). Kept so the
    /// authoritative WAL and checkpoints of that night still replay; no
    /// code produces it and `economic_admission_matches` never admits it.
    QuotePresence,
    PositiveReferenceApproximation,
    PositiveMarginalAdvantage,
    PositiveLocalImprovement,
    CertifiedRanking,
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
    /// Coverage of the live price × quantity scan (#407 K7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_scan: Option<LiveScanCoverage>,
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
        let center = chosen.decision_center_per_second.unwrap_or_else(|| score.midpoint());
        score.validate().is_ok() && center > 0.0 && score.contains(center)
            && self.economic_qualification == EconomicQualification::PositiveEstimatedAdvantage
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

/// The others' displayed lots at a price: the covered level without the own
/// confirmed quantity resting there. None where the depth is not covered.
fn others_depth_lots(inputs: &ControlInputs<'_>, side: i8, price: i64) -> Option<i64> {
    let price_atoms = price.checked_mul(inputs.tick_atoms)?;
    let level = super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms)?;
    let own: i64 = inputs.orders.iter().filter(|order| order.resting && order.side == side && order.price_ticks == price)
        .map(|order| order.remaining_lots).sum();
    Some((level - own).max(0))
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
            // A new generation joins the back of its level: the others'
            // displayed lots there are ahead of it (final design §6).
            ahead_point: others_depth_lots(inputs, side, price).map(super::execution::QueueBelief::point),
            level_lots: others_depth_lots(inputs, side, price),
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
        price_response: continuation.price_response(),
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
                continuation_values, forecast.as_ref().map(|_| &mut forecast_data),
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
                    ranking_margin_per_second: None, paired: None,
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
        continuation_replacement_error_per_second: None, resting_propagation: None, live_scan: None,
    };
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
        let values = &control.inventory_values;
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
        // Live scoring at the current cut (#407 K7, #485): one point row
        // law of this cut, a price × quantity scan, the published values V
        // and the published queue service law for remainders.
        if let super::snapshot::ContinuationApproximation::LocalReview { queue_law, .. } = &control.continuation.approximation {
            return score_live_candidates(
                inputs, model, control, queue_law.as_deref(), review_ns, horizon, &working, &mut decision, &mut work,
                &check_reachable, &quote_legal,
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
    reserve_solver_buffers(work, &[
        (count, std::mem::size_of::<Candidate>()),
        (count, std::mem::size_of::<Command>()),
        (count, LABEL_BYTES),
    ])
}


/// How an order lives through the live review step (#407 K2/K7), by the
/// point command law of `kernel::PointCommandCell`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Life {
    /// Confirmed at the venue (Keep), or a remainder resting after the step.
    Resting,
    /// A new Post: rejected with the point rejection share, else it rests
    /// from the back of its level.
    Posted,
    /// Rests while its Cancel is in flight, until the cancel is effective.
    Cancelling,
    /// The new generation of an Amend: rests from the back of its level
    /// once the venue has applied the amendment.
    Amended,
    /// The old generation while its Amend is in flight or refused.
    AmendInFlight,
}

impl Life {
    /// How the order lives after the step if it still rests.
    fn after(self) -> Self {
        match self {
            Self::Resting | Self::Posted | Self::Amended => Self::Resting,
            other => other,
        }
    }
}

/// An own order in the live step: side, price and the law of the external
/// lots ahead of it at the cut (final design §6).
#[derive(Debug, Clone, Copy)]
struct ScanOrder {
    side: i8,
    price: i64,
    queue: QueueRef,
}

/// The queue ahead of an order at the cut: a new generation at the back of
/// a level of this many others' lots, or the Core's belief of a resting
/// order (`LiveScan::beliefs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum QueueRef {
    Back(i64),
    Held(usize),
}

/// One order present in a branch of a live row, with its remaining lots and
/// how it lives after the step. `slot` keys its cached queue values, which
/// cover `width` lots: the largest quantity the scan gives the slot.
#[derive(Debug, Clone, Copy)]
struct Present {
    slot: usize,
    order: ScanOrder,
    lots: i64,
    width: i64,
    life: Life,
}

const TARGET: usize = 0;
const ALTERNATE: usize = 1;
const CONCURRENT: usize = 2;

/// One live action as the scan values it: the target order (its lots range
/// over the scan), the alternate generation that lives where the target
/// does not (the old generation of an Amend), the order on the other side,
/// and the requests sent at the cut.
struct ScanAction {
    target: Option<(ScanOrder, Life)>,
    lots: std::ops::RangeInclusive<i64>,
    alternate: Option<(ScanOrder, i64)>,
    concurrent: Option<(ScanOrder, i64)>,
    requests: f64,
}

impl ScanAction {
    fn prices(&self) -> impl Iterator<Item = i64> + '_ {
        self.target.map(|(order, _)| order.price).into_iter()
            .chain(self.alternate.map(|(order, _)| order.price))
            .chain(self.concurrent.map(|(order, _)| order.price))
    }
}

/// The shared point facts of one live decision (#407 K7): the public rows
/// of this cut under the point conditional law, the published queue service
/// law, the published values V on the decision's inventory and time window,
/// the point command laws and the operating weights. Every action and every
/// quantity is valued from these, so a price row is built once and all its
/// quantities follow from one scan.
struct LiveScan<'a> {
    review: &'a kernel::InventoryReview,
    rows: Vec<kernel::LivePointRow>,
    /// The published queue service rows that serve a resting bid (index 1)
    /// or ask (index 0).
    serving: [Vec<kernel::QueueServiceRow>; 2],
    queue_seconds: f64,
    /// The published queue continuation of a resting remainder, when its
    /// window after the live review lies inside the operating horizon and
    /// before any Funding settlement; without it a resting remainder is
    /// cancelled at the next decision.
    continuation: Option<std::sync::Arc<kernel::QueueContinuationLaw>>,
    /// The service quantity law of each live row measure
    /// (`kernel::LivePointRow::measure`).
    pmfs: Vec<kernel::ServicePmf>,
    /// By (live measure, serving measure, function of the serving measure:
    /// 0 its tail T, 1 its I).
    service_tails: std::cell::RefCell<std::collections::HashMap<(usize, usize, usize), kernel::Series>>,
    values: super::inventory::PointValueStrip,
    latency: Option<&'a super::model::ConfirmationLatencyLaw>,
    rejection: Option<f64>,
    contract: &'a crate::contracts::Contract,
    touch: Touch,
    inventory: i64,
    money_per_lot_tick: f64,
    fee: super::reward::MakerFee,
    risk_weight: f64,
    request_weight: f64,
    capital_weight: f64,
    remaining: f64,
    /// The released law of the queue ahead leaving without a trade.
    removal: Option<&'a super::model::QueueRemovalLaw>,
    /// The Core's queue beliefs of the resting orders (`QueueRef::Held`),
    /// with the others' displayed lots of each one's level at the cut (None
    /// where neither the book nor its track covers it).
    beliefs: Vec<(super::execution::QueueBelief, Option<i64>)>,
    /// The exact queue law of an order at a time after the cut, by (queue,
    /// side, seconds).
    queues: std::cell::RefCell<std::collections::HashMap<(QueueRef, i8, u64), std::rc::Rc<kernel::QueueLaw>>>,
    tails: std::cell::RefCell<std::collections::HashMap<(usize, QueueRef, i8, u64), std::rc::Rc<[[f64; 2]]>>>,
    /// M̃ at the cut (`InventoryReview::point_reference_ticks`).
    reference_ticks: f64,
    capital: std::cell::RefCell<std::collections::HashMap<(i64, u64), f64>>,
}

/// Queue values of one row, cached by (slot, inventory its later fills
/// start from, served by the row): index ℓ is the value of ℓ remaining lots.
type RowCache = std::collections::HashMap<(usize, i64, bool), Vec<f64>>;

impl LiveScan<'_> {
    /// The queue ahead of `order` `seconds` after the cut, exact on whole
    /// lots: with a ahead among the L others of its level, every lot ahead
    /// at the cut has left without a trade by then with probability
    /// 1 − e^{−r(a)t}, r the released rate of a lot ahead
    /// (`QueueRemovalLaw::ahead_rate`), each atom a becoming
    /// Binomial(a, e^{−r(a)t}) (final design §6: removals first, then the
    /// service of the event). A new order joins the back: its level is
    /// what is ahead of it.
    fn queue_at(&self, order: &ScanOrder, seconds: f64, work: &mut dyn SolverWork) -> Result<std::rc::Rc<kernel::QueueLaw>> {
        let key = (order.queue, order.side, seconds.to_bits());
        if let Some(law) = self.queues.borrow().get(&key) {
            return Ok(std::rc::Rc::clone(law));
        }
        let removal = self.removal.ok_or("Unknown: no released law of the queue ahead leaving without a trade")?;
        if !(seconds.is_finite() && seconds >= 0.0) {
            return Err("Unknown: queue removal over the row is not finite".into());
        }
        let (belief, level) = match order.queue {
            QueueRef::Back(lots) => (super::execution::QueueBelief::point(lots), lots),
            QueueRef::Held(index) => {
                let (belief, level) = self.beliefs.get(index).ok_or("queue belief outside the scan")?;
                (belief.clone(), level.ok_or("Unknown: the level of a resting order is not covered")?)
            }
        };
        let thinned = belief.thinned(|ahead| (-removal.ahead_rate(order.side, ahead, level) * seconds).exp());
        work.charge(thinned.atoms().len().saturating_mul(2).saturating_add(belief.atoms().len()))?;
        reserve_solver_items::<f64>(work, thinned.atoms().len().saturating_mul(4))?;
        let law = std::rc::Rc::new(kernel::QueueLaw::new(&thinned));
        self.queues.borrow_mut().insert(key, std::rc::Rc::clone(&law));
        Ok(law)
    }

    /// [T_k, I_k] for k = 0..=lots (at least) on the live measure `measure`,
    /// with A_t the order's exact queue ahead `seconds` after the cut:
    /// T_k = P(S ≥ A_t + k) (T_0 = 1) and I_k = E[d(S) + ḡ(S)e; S ≥ A_t + k]
    /// (I_0 over every S), both from the one joint law of the trade's
    /// service quantity, its marks and its touch outcome, over the same
    /// atoms of A_t (`kernel::ServicePmf::expected_tails`, #407 K1/K2).
    /// Shared by every action and quantity of the decision.
    fn tails(&self, measure: usize, order: &ScanOrder, seconds: f64, lots: i64, work: &mut dyn SolverWork) -> Result<std::rc::Rc<[[f64; 2]]>> {
        let lots = usize::try_from(lots).map_err(|_| "negative point service quantity")?;
        let key = (measure, order.queue, order.side, seconds.to_bits());
        if let Some(tails) = self.tails.borrow().get(&key).filter(|tails| tails.len() > lots) {
            return Ok(std::rc::Rc::clone(tails));
        }
        let queue = self.queue_at(order, seconds, work)?;
        let (service, marks) = (self.review.service_pmf(measure)?, self.review.impact_pmf(measure)?);
        work.charge(lots.saturating_add(1).saturating_mul(service.work().saturating_mul(2))
            .saturating_add(queue.len().saturating_mul(2)))?;
        reserve_solver_items::<[f64; 2]>(work, lots + 1)?;
        let (reached, changes) = (service.expected_tails(&queue, lots), marks.expected_tails(&queue, lots));
        let mut tails = Vec::with_capacity(lots + 1);
        tails.push([1.0, marks.tail(0)]);
        for k in 1..=lots {
            tails.push([reached[k].clamp(0.0, 1.0), changes[k]]);
        }
        let tails: std::rc::Rc<[[f64; 2]]> = tails.into();
        self.tails.borrow_mut().insert(key, std::rc::Rc::clone(&tails));
        Ok(tails)
    }

    /// C_k = E[ΔM̃ · 1{S ≥ A_t + k}] of a trade row (#407 K4): I_k + k_row·T_k,
    /// ticks, from the row's `carried_ticks` and the channel's [T_k, I_k].
    fn reached_change(carried_ticks: f64, tail: [f64; 2]) -> f64 {
        tail[1] + carried_ticks * tail[0]
    }

    /// Signed Maker fee of one lot filled at `price` (`reward::MakerFee`:
    /// the same per-lot fee as the reference rows, #407 K4).
    fn fee_per_lot(&self, price: i64) -> Result<f64> {
        self.fee.per_lot(price).ok_or_else(|| "Unknown: Maker fee has no exact value at this price".into())
    }

    /// Point margin money of `gross` lots quoted up to `price`.
    fn capital_money(&self, price: i64, gross: u64) -> Result<f64> {
        if let Some(&money) = self.capital.borrow().get(&(price, gross)) {
            return Ok(money);
        }
        let money = kernel::point_capital_money(self.contract, self.touch.margin_mark_atoms, price, gross)?;
        self.capital.borrow_mut().insert((price, gross), money);
        Ok(money)
    }

    fn latency(&self) -> Result<&super::model::ConfirmationLatencyLaw> {
        self.latency.ok_or_else(|| "Unknown: no point command confirmation law".into())
    }

    /// The point probability that an order of this life rests (and can
    /// fill) through a row ending `seconds` after the cut.
    fn alive(&self, life: Life, seconds: f64) -> Result<f64> {
        let point = |value: Option<f64>| value.ok_or_else(|| -> String { "Unknown: command law lacks a point at this time".into() });
        Ok(match life {
            Life::Resting => 1.0,
            // Each command law is the one its own matured commands identify
            // (#407 K2); R3 names no base law for a command's outcome or
            // latency, so before the first sample it is Unknown (K8).
            Life::Posted => 1.0 - self.rejection.ok_or("Unknown: no point Post rejection law before the first own attempt")?,
            Life::Cancelling => 1.0 - point(self.latency()?.confirmed_point(CommandOperation::Cancel, seconds))?,
            Life::Amended => point(self.latency()?.confirmed_point(CommandOperation::Amend, seconds))?,
            Life::AmendInFlight => {
                let latency = self.latency()?;
                (1.0 - point(latency.confirmed_point(CommandOperation::Amend, seconds))?
                    - point(latency.terminated_point(seconds))?).max(0.0)
            }
        }.clamp(0.0, 1.0))
    }

    /// The probability that a remainder resting at the end of the live row
    /// (`start` seconds after the cut) still rests `elapsed` seconds later.
    fn survival(&self, life: Life, start: f64, elapsed: f64) -> Result<f64> {
        if life == Life::Resting {
            return Ok(1.0);
        }
        let at_start = self.alive(life, start)?;
        if at_start <= 0.0 {
            return Ok(0.0);
        }
        Ok((self.alive(life, start + elapsed)? / at_start).clamp(0.0, 1.0))
    }

    fn value(&self, lots: i64, remaining: f64) -> Result<f64> {
        self.values.value(lots, remaining)
    }

    fn at_or_inside(side: i8, price: i64, bid: i64, ask: i64) -> bool {
        if side > 0 { price >= bid } else { price <= ask }
    }

    /// Σ_{0≤k<x} m_live(k) f_serving(x − k): a lot at position x that the live
    /// row's aggregate S on `live` does not fill, served by one aggregate on
    /// `serving` afterwards. `measure` is the live quantity measure: 0 its
    /// probability P(S = k), 1 that probability weighted by the class mark
    /// d(k) + ḡ(k)e. `function` is f of the serving channel: 0 its tail T,
    /// 1 its I (`tails`).
    fn after_service(
        &self, live: usize, measure: usize, serving: usize, function: usize, x: i64, work: &mut dyn SolverWork,
    ) -> Result<f64> {
        let pmf = self.pmfs.get(live).ok_or("queue service channel outside the market law")?;
        let mut tails = self.service_tails.borrow_mut();
        let series = tails.entry((live, serving, function)).or_insert_with(|| kernel::Series::new(pmf.ratio(), 0.0));
        let needed = x.saturating_sub(1);
        if series.len() < needed {
            let more = usize::try_from(needed - series.len()).map_err(|_| "queue tail length overflow")?;
            work.charge(more)?;
            reserve_solver_items::<f64>(work, more.saturating_mul(3))?;
            while series.len() < needed {
                let (tail, impact) = self.review.point_service(serving, series.len() + 1)?;
                series.push(if function == 0 { tail } else { impact });
            }
        }
        work.charge(pmf.work())?;
        // A live trade of no ordinary quantity (k = 0) leaves the lot at x.
        let (tail, impact) = self.review.point_service(serving, x)?;
        let here = if function == 0 { tail } else { impact };
        match measure {
            0 => Ok(pmf.convolve(series, x, needed)? + pmf.zero() * here),
            _ => {
                let marks = self.review.impact_pmf(live)?;
                Ok(marks.convolve(series, x, needed)? + marks.zero() * here)
            }
        }
    }

    /// Queue values U(ℓ), ℓ = 0..=width, of an order after live row `row`
    /// (#407 K6), relative to the no-order value V, with `after` the
    /// inventory its later fills start from. With `served` = the row's
    /// channel, the row is the aggregate trade that reaches this order: the
    /// values are its own future after the row over every quantity S of the
    /// aggregate (the lots S fills now are valued by the row's branches),
    /// the lots S leaves at position A_t + j − S, A_t its queue ahead at the
    /// row's time. Otherwise the order keeps
    /// its queue through the row.
    fn remainder_values(
        &self, row: &kernel::LivePointRow, present: &Present, after: i64, served: Option<usize>,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<f64>> {
        let values = match present.life.after() {
            Life::Resting => self.resting_values(row, present, after, served, work)?,
            _ => self.in_flight_values(row, present, after, served, work)?,
        };
        if values.iter().any(|value| !value.is_finite()) {
            return Err("Unknown: remainder queue value is not finite".into());
        }
        Ok(values)
    }

    /// A resting remainder (#407 K6) is worth the larger of keeping it under
    /// the published queue continuation and cancelling it at once:
    ///   keep(ℓ) = Σ_{j≤ℓ} [W_j (e + V(q'+sj, t_j) − V(q'+s(j−1), t_j)) + s u C_j
    ///             − ν_c Δc_j D_j] − ν_r (1 − N_ℓ − W_ℓ),
    ///   cancel(ℓ) = −ν_r (1 − N_ℓ),
    /// with e = s u (M̃ − p) − fee(p) the edge at the cut's prediction price,
    /// (W, C, F, D)_j the continuation at lot j's position after the row
    /// (its expectation over S when the row serves the order), with the
    /// row's own change added to C_j: W_j ΔM̃_row for a row that does not
    /// serve the order, and Σ_{k<x} P(S = k) ΔM̃_row(k) W(x − k) by the
    /// quantity k of the aggregate when it does (#407 K1/K4), N_j the
    /// probability that the row itself fills lot j, Δc_j lot j's margin and
    /// t_j = t − τ_row − F_j/W_j its conditional mean fill time: exact for V
    /// affine in time over the fill times. An order behind its touch after
    /// the row, or a decision whose continuation window is not covered, is
    /// cancelled at once. Its holding cancels against V, so U is counted
    /// once beside V.
    fn resting_values(
        &self, row: &kernel::LivePointRow, present: &Present, after: i64, served: Option<usize>,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<f64>> {
        let width = usize::try_from(present.width).map_err(|_| "negative remainder quantity")?;
        work.charge(width.saturating_add(1))?;
        reserve_solver_items::<f64>(work, width.saturating_add(1))?;
        let ScanOrder { side, price, .. } = present.order;
        let filled_now = match served {
            Some(channel) => Some(self.tails(channel, &present.order, row.elapsed_seconds, present.width, work)?),
            None => None,
        };
        let now = |j: usize| filled_now.as_ref().map_or(0.0, |tails| tails[j][0]);
        let mut values = Vec::with_capacity(width + 1);
        values.push(0.0);
        // A touch change with the row's trade ends the continuation as any
        // touch change does: the remainder is cancelled after the row.
        let reachable = !row.touch_changed && Self::at_or_inside(side, price, row.bid_after_ticks, row.ask_after_ticks);
        let Some(continuation) = self.continuation.as_deref().filter(|_| reachable) else {
            values.extend((1..=width).map(|j| -self.request_weight * (1.0 - now(j))));
            return Ok(values);
        };
        let table = &continuation.sides[usize::from(side > 0)];
        let series = match served {
            Some(channel) => Some((channel, table.series(channel)
                .ok_or("Unknown: the queue continuation lacks the serving channel of this row")?)),
            None => None,
        };
        // The queue ahead at the row's time, after the removals before it.
        let queue = self.queue_at(&present.order, row.elapsed_seconds, work)?;
        if !table.covers(queue.deepest().saturating_add(present.width)) {
            return Err("Unknown: queue position beyond the published queue continuation".into());
        }
        let s = f64::from(side);
        let u = self.money_per_lot_tick;
        let later = self.remaining - row.elapsed_seconds;
        let edge = s * u * (self.reference_ticks - price as f64)
            - self.fee_per_lot(price)?;
        let mut previous_capital = self.capital_money(price, after.unsigned_abs())?;
        let mut accumulated = 0.0;
        for j in 1..=width {
            let (mut fill, mut mark, mut seconds, mut rest) = (0.0, 0.0, 0.0, 0.0);
            work.charge(queue.len())?;
            for (ahead, weight) in queue.atoms() {
                let x = ahead + j as i64;
                let at = match &series {
                    Some((channel, series)) => {
                        let pmf = &self.pmfs[*channel];
                        let marks = self.review.impact_pmf(*channel)?;
                        work.charge(pmf.work().saturating_mul(5))?;
                        let [w, c, f, d] = *series;
                        // A trade of no ordinary quantity leaves the lot at x.
                        let here = table.at(x);
                        let fill = pmf.convolve(w, x, x - 1)? + pmf.zero() * here.0;
                        // The row's change by the quantity it served, carried
                        // into the later fill.
                        let row_change = marks.convolve(w, x, x - 1)? + marks.zero() * here.0
                            + row.carried_ticks * fill;
                        (fill, pmf.convolve(c, x, x - 1)? + pmf.zero() * here.1 + row_change,
                            pmf.convolve(f, x, x - 1)? + pmf.zero() * here.2,
                            pmf.convolve(d, x, x - 1)? + pmf.zero() * here.3)
                    }
                    None => {
                        let (fill, mark, seconds, rest) = table.at(x);
                        (fill, mark + fill * row.price_change_ticks, seconds, rest)
                    }
                };
                fill += weight * at.0;
                mark += weight * at.1;
                seconds += weight * at.2;
                rest += weight * at.3;
            }
            if fill > 0.0 {
                // Binary64 guard: the conditional mean fill time lies in the
                // continuation's duration.
                // A lot whose mean fill time lies past the operating end
                // takes V at the operating end, the value function's own
                // terminal boundary.
                let time = (later - seconds / fill)
                    .clamp((later - continuation.duration_seconds).max(0.0).min(later), later);
                let lots = after + i64::from(side) * j as i64;
                accumulated += fill * (edge + self.value(lots, time)? - self.value(lots - i64::from(side), time)?);
            }
            accumulated += s * u * mark;
            let capital = self.capital_money(price, after.unsigned_abs() + j as u64)?;
            accumulated -= self.capital_weight * (capital - previous_capital) * rest;
            previous_capital = capital;
            let keep = accumulated - self.request_weight * (1.0 - now(j) - fill).max(0.0);
            values.push(keep.max(-self.request_weight * (1.0 - now(j))));
        }
        Ok(values)
    }

    /// An order whose Cancel is in flight, or the old generation of an
    /// in-flight Amend, rests until its command takes effect: through one
    /// more review of the published
    /// serving rows at its command survival S, and is gone after (no
    /// request):
    ///   U(ℓ) = Σ_{j≤ℓ} [G_j (e + V(q'+sj) − V(q'+s(j−1))) + s u C_j − ν_c Δc_j τ̄ (1 − N_j)],
    /// with e the edge at the cut's prediction price, G_j = Σ π' S T(x_j) and
    /// C_j = Σ π' S E[ΔM̃'; S' ≥ x_j] over the serving rows at lot j's
    /// position x_j after the live row, by the serving trade's quantity S'
    /// (#407 K1/K4), plus the live row's own change carried into the fill
    /// (each an expectation over the live quantity when the row serves the
    /// order, the row's change by that quantity), N_j as for a resting remainder and
    /// τ̄ the review's expected duration; V is taken τ̄ after the live row.
    /// Its exposure after that review is not valued.
    fn in_flight_values(
        &self, row: &kernel::LivePointRow, present: &Present, after: i64, served: Option<usize>,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<f64>> {
        let width = usize::try_from(present.width).map_err(|_| "negative remainder quantity")?;
        work.charge(width.saturating_add(1))?;
        reserve_solver_items::<f64>(work, width.saturating_mul(3).saturating_add(3))?;
        let ScanOrder { side, price, .. } = present.order;
        let s = f64::from(side);
        let u = self.money_per_lot_tick;
        let filled_now = match served {
            Some(channel) => Some(self.tails(channel, &present.order, row.elapsed_seconds, present.width, work)?),
            None => None,
        };
        let now = |j: usize| filled_now.as_ref().map_or(0.0, |tails| tails[j][0]);
        let mut served_tails = vec![0.0; width + 1];
        let mut markout = vec![0.0; width + 1];
        if !row.touch_changed && Self::at_or_inside(side, price, row.bid_after_ticks, row.ask_after_ticks) {
            // Each serving row at its command survival S. A queue the live
            // row did not serve keeps losing lots until the serving row's
            // trade; one it served is taken at the live row's time (the
            // removals after it are left out: fewer fills, never more).
            let queue = self.queue_at(&present.order, row.elapsed_seconds, work)?;
            for serving in &self.serving[usize::from(side > 0)] {
                let weight = serving.probability * self.survival(present.life, row.elapsed_seconds, serving.elapsed_seconds)?;
                if weight == 0.0 { continue; }
                let (channel, carried) = (serving.measure, weight * serving.carried_ticks);
                match served {
                    None => {
                        let tails = self.tails(
                            channel, &present.order, row.elapsed_seconds + serving.elapsed_seconds, present.width, work,
                        )?;
                        for j in 1..=width {
                            let [tail, impact] = tails[j];
                            served_tails[j] += weight * tail;
                            markout[j] += weight * impact + carried * tail + weight * tail * row.price_change_ticks;
                        }
                    }
                    Some(live) => {
                        for j in 1..=width {
                            work.charge(queue.len())?;
                            for (ahead, share) in queue.atoms() {
                                let x = ahead + j as i64;
                                let tail = share * self.after_service(live, 0, channel, 0, x, work)?;
                                served_tails[j] += weight * tail;
                                // The serving trade's change by its quantity,
                                // and the live row's by the quantity it served.
                                markout[j] += weight * share * self.after_service(live, 0, channel, 1, x, work)?
                                    + carried * tail
                                    + weight * (share * self.after_service(live, 1, channel, 0, x, work)? + row.carried_ticks * tail);
                            }
                        }
                    }
                }
            }
        }
        let later = (self.remaining - row.elapsed_seconds - self.queue_seconds).max(0.0);
        let edge = s * u * (self.reference_ticks - price as f64)
            - self.fee_per_lot(price)?;
        let mut previous_capital = self.capital_money(price, after.unsigned_abs())?;
        let mut values = Vec::with_capacity(width + 1);
        values.push(0.0);
        let mut accumulated = 0.0;
        let mut previous = None;
        for j in 1..=width {
            // G_j is nonincreasing: once zero, no later lot is served.
            if served_tails[j] > 0.0 {
                let here = match previous {
                    Some(value) => value,
                    None => self.value(after + i64::from(side) * (j as i64 - 1), later)?,
                };
                let next = self.value(after + i64::from(side) * j as i64, later)?;
                accumulated += served_tails[j] * (edge + next - here) + s * u * markout[j];
                previous = Some(next);
            }
            let capital = self.capital_money(price, after.unsigned_abs() + j as u64)?;
            accumulated -= self.capital_weight * (capital - previous_capital) * self.queue_seconds * (1.0 - now(j));
            previous_capital = capital;
            values.push(accumulated);
        }
        Ok(values)
    }

    fn cached_remainder<'c>(
        &self, cache: &'c mut RowCache, row: &kernel::LivePointRow, present: &Present, after: i64,
        served: Option<usize>, work: &mut dyn SolverWork,
    ) -> Result<&'c Vec<f64>> {
        let key = (present.slot, after, served.is_some());
        if !cache.contains_key(&key) {
            let values = self.remainder_values(row, present, after, served, work)?;
            cache.insert(key, values);
        }
        let values = cache.get(&key).ok_or("queue value cache lost an entry")?;
        if !(0..values.len() as i64).contains(&present.lots) {
            return Err("queue value cache does not cover its remainder".into());
        }
        Ok(values)
    }

    /// Point value of one branch of a live row with these orders present:
    /// the row's aggregate trade fills the order it reaches (at or inside
    /// the cut touch on side −aggressor) by the same-price FIFO law,
    /// F = min(ℓ, K) with P(K ≥ k) = T_k, and the successor inventory takes
    /// V(q', t − τ_row). Lot k fills only when the aggregate's quantity S
    /// reaches it, and the row's price change depends on S, so the fills are
    /// worth Σ_k [T_k e + s u C_k] with e = s u (M̃ − p) − fee(p) the edge at
    /// the cut's prediction price and C_k = E[ΔM̃ · 1{S ≥ A_t + k}]
    /// (`reached_change`, #407 K4): the marginal lot k adds
    /// T_k (e + ΔV_k) + s u C_k, whose price part s·E[ΔM̃ | S ≥ A_t + k] is the
    /// response to the trades large enough to reach it, not the row's mean.
    /// The reached order adds its own future after the row
    /// over every quantity of the aggregate (its unfilled lots advance by
    /// it), every other order still resting adds its queue value at its
    /// queue. One aggregate has one aggressor and one price: at most one
    /// order fills.
    fn branch_value(
        &self, row: &kernel::LivePointRow, present: &[Present], cache: &mut RowCache, work: &mut dyn SolverWork,
    ) -> Result<f64> {
        let q = self.inventory;
        let successor = self.remaining - row.elapsed_seconds;
        let reached = row.aggressor.zip(row.measure).and_then(|(aggressor, channel)| present.iter().position(|order|
            order.order.side == -aggressor && order.lots > 0
                && Self::at_or_inside(order.order.side, order.order.price, self.touch.bid_ticks, self.touch.ask_ticks))
            .map(|index| (index, channel)));
        let Some((index, channel)) = reached else {
            let mut value = self.value(q, successor)?;
            for order in present.iter().filter(|order| order.lots > 0) {
                value += self.cached_remainder(cache, row, order, q, None, work)?[order.lots as usize];
            }
            return Ok(value);
        };
        let filled = present[index];
        let side = i64::from(filled.order.side);
        let tails = self.tails(channel, &filled.order, row.elapsed_seconds, filled.lots, work)?;
        let u = self.money_per_lot_tick;
        let edge = f64::from(filled.order.side) * u * (self.reference_ticks - filled.order.price as f64)
            - self.fee_per_lot(filled.order.price)?;
        work.charge((filled.lots.unsigned_abs() as usize + 1).saturating_mul(2))?;
        // Σ_k k P(K = k) E[ΔM̃ | K = k] = Σ_{k≥1} C_k.
        let mut value = f64::from(filled.order.side) * u * (1..=filled.lots as usize)
            .map(|k| Self::reached_change(row.carried_ticks, tails[k])).sum::<f64>();
        for k in 0..=filled.lots {
            let mass = if k < filled.lots { tails[k as usize][0] - tails[k as usize + 1][0] } else { tails[k as usize][0] }.max(0.0);
            if mass == 0.0 { continue; }
            let after = q + side * k;
            let mut outcome = self.value(after, successor)? + k as f64 * edge;
            for (other, order) in present.iter().enumerate() {
                if other != index && order.lots > 0 {
                    outcome += self.cached_remainder(cache, row, order, after, None, work)?[order.lots as usize];
                }
            }
            value += mass * outcome;
        }
        value += self.cached_remainder(cache, row, &filled, q, Some(channel), work)?[filled.lots as usize];
        Ok(value)
    }

    /// Q(a, L) = Σ_r π_r [λ_r V_r(target L) + λ'_r V_r(alternate) + (1 − λ_r − λ'_r) V_r(none)
    ///   + u q ΔM_r − μ u² q² Var_r − ν_c c(L) τ_r] − ν_r·requests
    /// for every target quantity L in the action's range, from one build of
    /// each row's tails and queue values (#407 K3/K7). The branch values
    /// share the row's tail vectors and queue value cache across L, so each
    /// price row is built once and the quantities follow in one scan.
    fn values(&self, action: &ScanAction, work: &mut dyn SolverWork) -> Result<Vec<f64>> {
        let lots: Vec<i64> = if action.target.is_some() { action.lots.clone().collect() } else { vec![0] };
        if lots.is_empty() || lots.iter().any(|&lots| lots < 0) {
            return Err("live action has no target quantity".into());
        }
        let maximum = *lots.last().ok_or("live action has no target quantity")?;
        let concurrent = action.concurrent.map(|(order, lots)| Present { slot: CONCURRENT, order, lots, width: lots, life: Life::Resting });
        let alternate = action.alternate.map(|(order, lots)| Present { slot: ALTERNATE, order, lots, width: lots, life: Life::AmendInFlight });
        let price = action.prices().fold(self.touch.mark_floor_ticks, i64::max);
        let fixed = self.inventory.unsigned_abs()
            + concurrent.map_or(0, |order| order.lots.unsigned_abs());
        let alternate_lots = alternate.map_or(0, |order| order.lots.unsigned_abs());
        let q = self.inventory as f64;
        let u = self.money_per_lot_tick;
        reserve_solver_items::<f64>(work, lots.len())?;
        let mut totals = vec![-self.request_weight * action.requests; lots.len()];
        let mut cache = RowCache::new();
        for row in &self.rows {
            cache.clear();
            let hold = u * q * row.price_change_ticks - self.risk_weight * u * u * q * q * row.mark_variance_ticks;
            let alive = match action.target { Some((_, life)) => self.alive(life, row.elapsed_seconds)?, None => 0.0 };
            let alternate_alive = if alternate.is_some() { self.alive(Life::AmendInFlight, row.elapsed_seconds)? } else { 0.0 };
            let gone = (1.0 - alive - alternate_alive).max(0.0);
            let mut shared = hold;
            if alternate_alive > 0.0 {
                let present: Vec<Present> = alternate.into_iter().chain(concurrent).collect();
                shared += alternate_alive * self.branch_value(row, &present, &mut cache, work)?;
            }
            if gone > 0.0 {
                let present: Vec<Present> = concurrent.into_iter().collect();
                shared += gone * self.branch_value(row, &present, &mut cache, work)?;
            }
            for (total, &target_lots) in totals.iter_mut().zip(&lots) {
                let mut value = shared;
                if let Some((order, life)) = action.target.filter(|_| alive > 0.0) {
                    // The target's queue values are cached at its largest
                    // quantity, so every L reads the same vectors.
                    let target = Present { slot: TARGET, order, lots: target_lots, width: maximum, life: life.after() };
                    let present: Vec<Present> = std::iter::once(target).chain(concurrent).collect();
                    value += alive * self.branch_value(row, &present, &mut cache, work)?;
                }
                let gross = fixed + alternate_lots.max(target_lots.unsigned_abs());
                value -= self.capital_weight * self.capital_money(price, gross)? * row.elapsed_seconds;
                *total += row.probability * value;
            }
        }
        if totals.iter().any(|value| !value.is_finite()) {
            return Err("Unknown: live action value is not finite".into());
        }
        Ok(totals)
    }

    /// The point fill moments of the action's target order (both
    /// generations of an Amend) through the live step, from the same rows,
    /// command laws and tails that valued it: the decision's first
    /// prediction (#407 K7/K8).
    fn forecast(&self, action: &ScanAction, target_lots: i64, work: &mut dyn SolverWork) -> Result<FillMoments> {
        let (mut fill, mut lots, mut squared) = (0.0, 0.0, 0.0);
        for row in &self.rows {
            let (Some(aggressor), Some(channel)) = (row.aggressor, row.measure) else { continue };
            let generations = action.target.map(|(order, life)| (order, life, target_lots)).into_iter()
                .chain(action.alternate.map(|(order, lots)| (order, Life::AmendInFlight, lots)));
            for (order, life, quantity) in generations {
                if order.side != -aggressor || quantity <= 0
                    || !Self::at_or_inside(order.side, order.price, self.touch.bid_ticks, self.touch.ask_ticks)
                {
                    continue;
                }
                let weight = row.probability * self.alive(life, row.elapsed_seconds)?;
                let tails = self.tails(channel, &order, row.elapsed_seconds, quantity, work)?;
                fill += weight * tails[1][0];
                for k in 1..=quantity as usize {
                    lots += weight * tails[k][0];
                    squared += weight * (2 * k - 1) as f64 * tails[k][0];
                }
            }
        }
        Ok(FillMoments {
            probability: Interval::point(fill.clamp(0.0, 1.0)),
            lots: Interval::point(lots),
            lots_squared: Interval::point(squared),
        })
    }
}

/// Coverage of one live price × quantity scan (#407 K7): the prices whose
/// quantities were all valued, those excluded by a proven upper bound, and
/// those the decision deadline left unvalued.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveScanCoverage {
    pub prices_valued: u32,
    pub prices_bounded: u32,
    pub prices_uncovered: u32,
    pub quantities_valued: u64,
    pub elapsed_ns: u64,
    /// The post prices of each side without an order (0 the ask, 1 the bid).
    /// Counts only: nothing reads them to value or choose.
    pub posts: [PostSideCoverage; 2],
}

/// What became of one side's post prices in a live scan. `prices` is every
/// price generated; each is in exactly one of the other counts, or was left
/// out with a reason in `Decision::omissions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostSideCoverage {
    pub prices: u32,
    /// All legal quantities valued.
    pub valued: u32,
    /// Excluded by the proven upper bound (out of every row's reach).
    pub out_of_reach: u32,
    /// No legal quantity: the inventory room is below the venue minimum.
    pub no_legal_quantity: u32,
    /// Left unvalued by the deadline or the work budget.
    pub uncovered: u32,
}

/// A valued live command, before its plan is formed.
#[derive(Debug, Clone, Copy)]
enum LiveCommand {
    Cancel { order_id: u64 },
    Post { side: i8, price: i64, lots: i64 },
    Amend { order_id: u64, price: i64, total_lots: i64 },
}

/// Value the live actions at the current cut and choose (#407 K7):
/// `Q(a) = Σ_r π_r [R_r(a) + V(q', t − τ_r) + U(z')]` from the cut's public
/// rows under the point law, the point command and FIFO laws, the published
/// values V and the published queue service law for the queue value U of
/// every remainder: a resting one by its published queue continuation
/// (kept until it fills or the touch changes, or cancelled when that is
/// worth more), an in-flight generation by one more review at its command
/// survival. The winner is the argmax of `Q(a) − Q(Keep/Wait)` when
/// that advantage is positive, among commands that can be sent now (one
/// command per decision; the other side follows at the next decision).
/// Keep/Wait, Cancel and the empty sides' posts are valued first, then
/// amendments. Each price row is built once and all its legal quantities
/// follow from one scan; a price outside every row's reach is excluded by
/// its proven upper bound, and prices past the deadline are recorded as
/// uncovered.
#[allow(clippy::too_many_arguments)]
fn score_live_candidates(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    queue_law: Option<&kernel::QueueServiceLaw>,
    review_ns: u64,
    horizon: f64,
    working: &DesiredState,
    decision: &mut Decision,
    work: &mut dyn SolverWork,
    check_reachable: &dyn Fn(&DesiredState) -> Result<()>,
    quote_legal: &dyn Fn(&Plan, u64) -> Result<()>,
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
    let remaining_ns = continuation.operating_end_ns.checked_sub(inputs.now_ns)
        .ok_or("live decision follows the operating end")?;
    let remaining = remaining_ns as f64 / 1e9;
    let mark_atoms = inputs.touch.margin_mark_atoms;
    let money_scale = 10_f64.powi(i32::from(inputs.contract.money_decimals));
    let quantity = i64::try_from(i128::from(lots).abs() * i128::from(inputs.lot_atoms))
        .map_err(|_| "live waiting exposure overflow")?;
    let waiting_capital = inputs.contract.required_margin(inputs.contract.notional(mark_atoms, quantity)?)? as f64 / money_scale;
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
        orders: Vec::new(),
        horizon_seconds: horizon,
        money_per_lot_tick: inputs.money_per_lot_tick,
        maker_fee_rate: inputs.maker_fee_rate,
        mark_variation: continuation.mark_variation()?,
        capital_money: waiting_capital,
        requests: 0.0,
        price_response: continuation.price_response(),
    };
    // The public first-arrival law of this cut, shared by every action.
    let review = kernel::InventoryReview::new(
        &probe, continuation.operating_end_ns, review_ns, Interval::point(horizon), work,
    )?;
    let rows = review.live_point_rows(work)?;
    let review_ms = started.elapsed().as_secs_f64() * 1e3;
    let longest = rows.iter().map(|row| row.support_upper_seconds).fold(0.0, f64::max);
    if !(remaining - longest >= 0.0) {
        return Err("Unknown: live review outlasts the operating horizon".into());
    }
    // V(q', t − τ) carries Funding settled after the review; the rows hold
    // no inventory at a settlement inside them.
    if boundary.funding.iter().any(|cash| cash.remaining_seconds < remaining
        && cash.earliest_remaining_seconds >= remaining - longest)
    {
        return Err("Unknown: live review overlaps a Funding settlement".into());
    }
    // Without the published queue service law and its continuation no
    // order remainder has a value: never treat it as worthless.
    let law = queue_law.filter(|law| law.market_parameters_sha256 == review.market_parameters_sha256())
        .ok_or("Unknown: no published queue service law values order remainders")?;
    let resting: Vec<&OrderBelief> = inputs.orders.iter().filter(|order| order.remaining_lots > 0).collect();
    // The largest own order this cut can hold: the support and the
    // exchange cap bound it only above the funded gross domain.
    let own_lots = model.support.maximum_order_lots
        .min(inputs.contract.limits.max_quantity / inputs.lot_atoms)
        .min(i64::from(continuation.maximum_gross_lots));
    // The queue positions this cut needs the continuation to cover (ask,
    // bid): every resting order behind its belief, and a new order of the
    // largest quantity this side can post behind the others' lots at each
    // price it can be placed at (the covered levels in its passive range;
    // an empty level has none ahead). A side that can post nothing needs
    // only its resting orders.
    let mut need = [-1_i8, 1].map(|side| {
        let capacity = if side > 0 { inputs.bid_lots } else { inputs.ask_lots };
        let Some(new_lots) = capacity.map(|lots| lots.min(own_lots)).filter(|lots| *lots > 0) else { return 0 };
        let prices = passive_price_ticks(inputs, side);
        let levels = if side > 0 { &inputs.book.bids } else { &inputs.book.asks };
        levels.iter().filter_map(|(&price_atoms, _)| {
            let price = price_atoms / inputs.tick_atoms;
            (price_atoms % inputs.tick_atoms == 0 && prices.contains(&price)).then(|| others_depth_lots(inputs, side, price))?
        }).max().unwrap_or(0).saturating_add(new_lots)
    });
    for order in &resting {
        if let Some(belief) = &order.queue_ahead {
            let side = usize::from(order.side > 0);
            need[side] = need[side].max(belief.deepest().saturating_add(order.remaining_lots));
        }
    }
    // Carried in memory from the Learner; solved here, on the decision
    // worker, for a law read back from the WAL or a checkpoint, or deeper
    // when the cut needs positions the held table does not reach.
    let published = match review.queue_continuation_covering(law, need, work) {
        Ok(published) => published,
        Err(reason) if solver_resource_exhausted(&reason) => {
            decision.omissions.push(("queue-continuation".into(), format!("not extended to this cut's queues: {reason}")));
            review.queue_continuation(law, work)?
        }
        Err(reason) => return Err(reason),
    };
    // A resting order without a queue law at this cut cannot be kept on a
    // valuation; it is cancelled, and nothing else is decided until the
    // cancel is confirmed (one command per decision).
    // An order still entering its queue (its effect time, or the depth
    // update after it, has not arrived) gets its law from the next committed
    // messages: the decision waits for it (Unknown, no command).
    if resting.iter().any(|order| order.queue_ahead.is_none() && order.queue_entering) {
        return Err("Unknown: a resting order is still entering its queue".into());
    }
    let lawless = resting.iter().find_map(|order| match &order.queue_ahead {
        None => Some((*order, "resting order lost its queue law")),
        Some(belief) if !published.sides[usize::from(order.side > 0)].covers(belief.deepest().saturating_add(order.remaining_lots)) =>
            Some((*order, "resting order's queue lies beyond the queue continuation")),
        Some(_) => None,
    });
    if let Some((order, reason)) = lawless {
        if !inputs.cancel_allowed || inputs.request_headroom == 0 {
            return Err(format!("Unknown: {reason}, and no cancel can be sent at this cut").into());
        }
        let key = OrderKey { id: order.order_id, generation: order.generation };
        let candidate = Candidate {
            label: format!("protect-cancel-{}", order.order_id), kind: CandidateKind::Cancel { order_id: order.order_id },
            plan: Plan { commands: vec![Command { id: inputs.next_command_id, after_ack: Vec::new(), action: Action::Cancel { key } }] },
            risk_increasing: false, requests: 1,
        };
        let desired = working.propose(inputs, &candidate)?;
        check_reachable(&desired)?;
        quote_legal(&candidate.plan, review_ns)?;
        if desired.plan_from(working, inputs, inputs.next_command_id)? != candidate.plan {
            return Err("protective cancel differs from its desired transition".into());
        }
        eprintln!("live scoring: {} (model missing: {reason})", candidate.label);
        decision.omissions.push(("queue-law".into(), format!("Unknown: {reason}")));
        decision.economic_qualification = EconomicQualification::QueueLawMissing;
        decision.choice = Choice::Candidate(decision.evaluated.len());
        decision.evaluated.push(Evaluated {
            candidate, value: None, score: Interval::point(0.0), elapsed_seconds: Interval::point(horizon), rows: 0,
            command_fill_forecast: None, inventory_jump_advantage_per_second: None, decision_center_per_second: None,
            reference_fifo_value: None,
        });
        decision.desired_state = Some(desired);
        return Ok(());
    }
    let mut serving: [Vec<kernel::QueueServiceRow>; 2] = [Vec::new(), Vec::new()];
    for row in &law.rows {
        serving[usize::from(-row.aggressor > 0)].push(*row);
    }
    let queue_seconds = law.expected_seconds;
    // A resting remainder follows the continuation after the live review.
    // Its fills take V(q', t − τ) at their conditional mean times, which lie
    // within the review horizon of the cut in all but a vanishing mass (an
    // order rests about 1/P(touch change) events); the continuation's
    // duration is the bound at which that mass is below binary64 precision
    // (1050 s on Tokyo against an operating window of 30–60 s, so
    // requiring the whole duration inside the window disabled the
    // continuation at every decision). Past the operating end V is its
    // terminal boundary. The window holds no Funding settlement; otherwise
    // the remainder is cancelled at the next decision (a realizable
    // policy, so a lower bound on its value).
    let window_end = (remaining - longest - published.duration_seconds).max(0.0);
    let continuation = if boundary.funding.iter().any(|cash| cash.remaining_seconds < remaining
        && cash.earliest_remaining_seconds >= window_end)
    {
        decision.omissions.push(("queue-continuation".into(), "queue continuation overlaps a Funding settlement".into()));
        None
    } else {
        Some(std::sync::Arc::clone(&published))
    };
    let resting_lots: i64 = resting.iter().map(|order| order.remaining_lots).sum();
    // The inventories any action can reach through the step and the
    // remainder's later fills: every order and the largest new quantity.
    let reach = own_lots.saturating_mul(2).saturating_add(resting_lots);
    let window = lots.saturating_sub(reach).max(*lattice.start())..=lots.saturating_add(reach).min(*lattice.end());
    let after_review = continuation.as_ref().map_or(0.0, |continuation| continuation.duration_seconds).max(queue_seconds);
    let earliest = (remaining - longest - after_review).max(0.0);
    let strip = values.point_strip(window, earliest, remaining, constraints, work)?;
    let scan = LiveScan {
        review: &review,
        rows,
        serving,
        queue_seconds,
        continuation,
        pmfs: review.service_pmfs()?,
        removal: model.execution.queue_removal.as_ref(),
        beliefs: resting.iter().filter_map(|order| order.queue_ahead.clone().map(|belief| (belief,
            others_depth_lots(inputs, order.side, order.price_ticks)
                .or(order.queue_track.as_ref().and_then(|track| track.others_level_lots))))).collect(),
        queues: Default::default(),
        service_tails: Default::default(),
        values: strip,
        latency: model.execution.confirmation_latency.as_ref(),
        rejection: kernel::point_post_rejection(&model.execution),
        contract: inputs.contract,
        touch: inputs.touch.clone(),
        inventory: lots,
        money_per_lot_tick: inputs.money_per_lot_tick,
        fee: super::reward::MakerFee::new(inputs.contract, inputs.now_ns)?,
        risk_weight: constraints.running_risk,
        request_weight: constraints.resources[super::reward::REQUESTS],
        capital_weight: constraints.resources[super::reward::CAPITAL_SECONDS],
        remaining,
        tails: Default::default(),
        reference_ticks: review.point_reference_ticks()?,
        capital: Default::default(),
    };
    let expected_seconds: f64 = scan.rows.iter().map(|row| row.probability * row.elapsed_seconds).sum();
    // The resting orders at their queue beliefs (final design §6): the
    // distribution the Core conditioned on the committed prints, removals
    // and fills (every one has one here, in `scan.beliefs` in this order).
    let mut orders = Vec::with_capacity(resting.len());
    for (index, order) in resting.iter().enumerate() {
        orders.push((*order, ScanOrder { side: order.side, price: order.price_ticks, queue: QueueRef::Held(index) }));
    }
    let other_than = |order_id: u64| orders.iter().find(|(order, _)| order.order_id != order_id)
        .map(|(order, scan)| (*scan, order.remaining_lots));
    // A new generation joins the back of its level: the others' displayed
    // lots there are ahead of it.
    let entry_queue = |side: i8, price: i64| -> Result<QueueRef> {
        others_depth_lots(inputs, side, price).map(QueueRef::Back)
            .ok_or_else(|| "Unknown: candidate price has no queue coverage".into())
    };

    // Baseline: Keep what rests, or Wait.
    let baseline = ScanAction {
        target: orders.first().map(|(_, order)| (*order, Life::Resting)),
        lots: orders.first().map_or(0..=0, |(order, _)| order.remaining_lots..=order.remaining_lots),
        alternate: None,
        concurrent: orders.get(1).map(|(order, scan)| (*scan, order.remaining_lots)),
        requests: 0.0,
    };
    let keep_q = *scan.values(&baseline, work)?.first().ok_or("live baseline lacks a value")?;
    decision.evaluated[0].candidate.label = if orders.is_empty() { "wait".into() } else { "keep".into() };
    decision.evaluated[0].elapsed_seconds = Interval::point(expected_seconds);
    decision.evaluated[0].command_fill_forecast = orders.first()
        .map(|(order, _)| scan.forecast(&baseline, order.remaining_lots, work)).transpose()?;
    let mut coverage = LiveScanCoverage { quantities_valued: 1, ..LiveScanCoverage::default() };
    let mut positives: Vec<(f64, LiveCommand)> = Vec::new();
    let mut best_q = keep_q;
    let mut slowest = std::time::Duration::ZERO;
    // Value one action over its quantity range within the deadline. A
    // false return stops the scan: the deadline or the work budget ended it.
    let mut value_action = |action: ScanAction, command: &dyn Fn(i64) -> Option<LiveCommand>,
                            label: &str, decision: &mut Decision, coverage: &mut LiveScanCoverage,
                            positives: &mut Vec<(f64, LiveCommand)>, best_q: &mut f64, work: &mut dyn SolverWork| -> Result<bool> {
        if work.time_left().is_some_and(|left| left <= slowest) {
            coverage.prices_uncovered += 1;
            return Ok(false);
        }
        let begun = std::time::Instant::now();
        let result = scan.values(&action, work);
        slowest = slowest.max(begun.elapsed());
        match result {
            Ok(values) => {
                coverage.prices_valued += 1;
                coverage.quantities_valued += values.len() as u64;
                for (q, target_lots) in values.into_iter().zip(action.lots.clone()) {
                    let Some(command) = command(target_lots) else { continue };
                    *best_q = best_q.max(q);
                    if q - keep_q > 0.0 {
                        reserve_solver_items::<(f64, LiveCommand)>(work, 1)?;
                        positives.push((q - keep_q, command));
                    }
                }
                Ok(true)
            }
            Err(reason) if solver_resource_exhausted(&reason) => {
                coverage.prices_uncovered += 1;
                decision.omissions.push((label.into(), reason));
                Ok(false)
            }
            Err(reason) => {
                decision.omissions.push((label.into(), reason));
                Ok(true)
            }
        }
    };

    let mut open = true;
    // Cancel each resting order (#407 K6/K7): one request; the order rests
    // and can fill at its queue until the cancel is effective, and the
    // queue continuation Keep holds for its remainder is lost.
    if inputs.cancel_allowed && inputs.request_headroom > 0 {
        for (order, scan_order) in &orders {
            let action = ScanAction {
                target: Some((*scan_order, Life::Cancelling)),
                lots: order.remaining_lots..=order.remaining_lots,
                alternate: None, concurrent: other_than(order.order_id), requests: 1.0,
            };
            let order_id = order.order_id;
            open = value_action(action, &|_| Some(LiveCommand::Cancel { order_id }), &format!("cancel-{order_id}"),
                decision, &mut coverage, &mut positives, &mut best_q, work)?;
            if !open { break; }
        }
    }
    // The reach of each side: a price neither at or inside the cut touch
    // nor at or inside its own side's touch after any row is never served
    // in the step or by its remainder's queue continuation.
    let reach_bid = scan.rows.iter().map(|row| row.bid_after_ticks).fold(inputs.touch.bid_ticks, i64::min);
    let reach_ask = scan.rows.iter().map(|row| row.ask_after_ticks).fold(inputs.touch.ask_ticks, i64::max);
    let reaches = |side: i8, price: i64| if side > 0 { price >= reach_bid } else { price <= reach_ask };
    // Posts on each empty side, the side that reduces inventory first. A
    // post out of reach fills nothing and its remainder is cancelled at the
    // next decision (−ν_r ≤ 0) while it spends a request and margin over the
    // step: Q ≤ Q(Keep/Wait).
    let mut occupied = [false; 2];
    for (order, _) in &orders {
        occupied[usize::from(order.side > 0)] = true;
    }
    let (post_rows, _) = post_rows(inputs, model, occupied, work)?;
    let first_side: i8 = if lots > 0 { -1 } else { 1 };
    for side in [first_side, -first_side] {
        if !open { break; }
        let room = if side > 0 {
            lattice.end().saturating_sub(inputs.reachable_inventory_lots[1])
        } else {
            inputs.reachable_inventory_lots[0].saturating_sub(*lattice.start())
        };
        // Nearest the opposite side first.
        let mut side_rows: Vec<&PostRow> = post_rows.iter().filter(|row| row.side == side).collect();
        if side > 0 { side_rows.reverse(); }
        for row in side_rows {
            let post = usize::from(side > 0);
            coverage.posts[post].prices += 1;
            if !open {
                coverage.prices_uncovered += 1;
                coverage.posts[post].uncovered += 1;
                continue;
            }
            let maximum = row.max_lots.min(room);
            if !reaches(side, row.price) || maximum < row.minimum {
                coverage.prices_bounded += 1;
                if reaches(side, row.price) {
                    coverage.posts[post].no_legal_quantity += 1;
                } else {
                    coverage.posts[post].out_of_reach += 1;
                }
                continue;
            }
            let queue = match entry_queue(side, row.price) {
                Ok(queue) => queue,
                Err(reason) => {
                    decision.omissions.push((format!("post-{side}-{}", row.price), reason));
                    continue;
                }
            };
            let action = ScanAction {
                target: Some((ScanOrder { side, price: row.price, queue }, Life::Posted)),
                lots: row.minimum..=maximum,
                alternate: None,
                concurrent: orders.first().map(|(order, scan)| (*scan, order.remaining_lots)),
                requests: 1.0,
            };
            let price = row.price;
            let legal = |target_lots: i64| (row.certified || row.legal(inputs, target_lots).unwrap_or(false))
                .then_some(LiveCommand::Post { side, price, lots: target_lots });
            let (valued, uncovered) = (coverage.prices_valued, coverage.prices_uncovered);
            open = value_action(action, &legal, &format!("post-{side}-{price}"),
                decision, &mut coverage, &mut positives, &mut best_q, work)?;
            coverage.posts[post].valued += coverage.prices_valued - valued;
            coverage.posts[post].uncovered += coverage.prices_uncovered - uncovered;
        }
    }
    // Amendments of each resting order. The new generation joins the back
    // of its level (the venue requeues every Modify). Out of reach it fills
    // nothing and its remainder is cancelled at the next decision (−ν_r ≤ 0), so its
    // value is at most that of the in-flight old generation alone, with the
    // same request: when that bound does not exceed the best value already
    // found, no such amendment can win.
    for (order, scan_order) in &orders {
        let capacity = if order.side > 0 { inputs.bid_lots } else { inputs.ask_lots };
        let passive = passive_price_ticks(inputs, order.side);
        let (true, Some(_), Some(covered), true) = (inputs.amend_allowed, capacity, covered_price_ticks(inputs, order.side, &passive), inputs.request_headroom > 0)
        else { continue };
        let concurrent = other_than(order.order_id);
        let bound = scan.values(&ScanAction {
            target: None, lots: 0..=0, alternate: Some((*scan_order, order.remaining_lots)), concurrent, requests: 1.0,
        }, work).ok().and_then(|values| values.first().copied());
        let minimum_total = order.filled_lots.checked_add(1).ok_or("amend total overflow")?;
        let maximum_total = own_lots;
        let total = order.filled_lots.checked_add(order.remaining_lots).ok_or("amend total overflow")?;
        // Extra exposure the amendment may add, within the lattice.
        let room = if order.side > 0 {
            lattice.end().saturating_sub(inputs.reachable_inventory_lots[1])
        } else {
            inputs.reachable_inventory_lots[0].saturating_sub(*lattice.start())
        };
        let maximum_total = maximum_total.min(total.saturating_add(room));
        let mut prices: Vec<i64> = covered.collect();
        if order.side > 0 { prices.reverse(); }
        for price in prices {
            if !open {
                coverage.prices_uncovered += 1;
                continue;
            }
            work.charge(1)?;
            if !reaches(order.side, price) && bound.is_some_and(|bound| bound <= best_q) {
                coverage.prices_bounded += 1;
                continue;
            }
            let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("amend price overflow")?;
            let minimum = inputs.contract.minimum_post_lots(price_atoms)?.max(minimum_total);
            if maximum_total < minimum { continue; }
            let queue = match entry_queue(order.side, price) {
                Ok(queue) => queue,
                Err(_) => continue,
            };
            let action = ScanAction {
                target: Some((ScanOrder { side: order.side, price, queue }, Life::Amended)),
                lots: minimum - order.filled_lots..=maximum_total - order.filled_lots,
                alternate: Some((*scan_order, order.remaining_lots)),
                concurrent,
                requests: 1.0,
            };
            let (order_id, filled, unchanged) = (order.order_id, order.filled_lots, (price == order.price_ticks).then_some(total));
            let legal = |remaining: i64| {
                let total_lots = remaining + filled;
                let atoms = total_lots.checked_mul(inputs.lot_atoms)?;
                (unchanged != Some(total_lots) && inputs.contract.limits.check(price_atoms, atoms, false).is_ok())
                    .then_some(LiveCommand::Amend { order_id, price, total_lots })
            };
            open = value_action(action, &legal, &format!("amend-{order_id}-{price}"),
                decision, &mut coverage, &mut positives, &mut best_q, work)?;
        }
    }

    // The winner: the largest positive advantage among commands that are
    // legal to send now, in descending advantage. Without one the baseline
    // stays (#407 K7): no command is sent for an advantage that is not
    // positive.
    work.charge(positives.len().saturating_mul(usize::BITS as usize))?;
    positives.sort_by(|a, b| b.0.total_cmp(&a.0));
    let command_id = inputs.next_command_id;
    let mut chosen = None;
    for (advantage, command) in positives {
        let candidate = match command {
            LiveCommand::Cancel { order_id } => {
                let key = orders.iter().find(|(order, _)| order.order_id == order_id)
                    .map(|(order, _)| OrderKey { id: order.order_id, generation: order.generation })
                    .ok_or("cancelled order left the cut")?;
                Candidate {
                    label: format!("cancel-{order_id}"), kind: CandidateKind::Cancel { order_id },
                    plan: Plan { commands: vec![Command { id: command_id, after_ack: Vec::new(), action: Action::Cancel { key } }] },
                    risk_increasing: false, requests: 1,
                }
            }
            LiveCommand::Post { side, price, lots: quote_lots } => {
                reserve_live_candidate_storage(work, 1)?;
                post_candidate(side, price, quote_lots, inputs.next_order_id, command_id)
            }
            LiveCommand::Amend { order_id, price, total_lots } => {
                let (order, _) = orders.iter().find(|(order, _)| order.order_id == order_id)
                    .ok_or("amended order left the cut")?;
                let key = OrderKey { id: order.order_id, generation: order.generation };
                let new_generation = key.generation.checked_add(1).ok_or("order generation overflow")?;
                Candidate {
                    label: format!("amend-{order_id}-{price}-{total_lots}"),
                    kind: CandidateKind::Amend { order_id, price_ticks: price, total_lots },
                    plan: Plan { commands: vec![Command { id: command_id, after_ack: Vec::new(),
                        action: Action::Amend { key, new_generation, price, total_lots } }] },
                    risk_increasing: true, requests: 1,
                }
            }
        };
        let label = candidate.label.clone();
        let legal = working.propose(inputs, &candidate).and_then(|desired| {
            check_reachable(&desired)?;
            quote_legal(&candidate.plan, review_ns)?;
            if desired.plan_from(working, inputs, command_id)? != candidate.plan {
                return Err("live command differs from its desired transition".into());
            }
            Ok(desired)
        });
        match legal {
            Ok(desired) => {
                chosen = Some((advantage, command, candidate, desired));
                break;
            }
            Err(reason) => decision.omissions.push((label, reason)),
        }
    }
    let omitted = decision.omissions.len();
    coverage.elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
    decision.evaluated_count = Some(usize::try_from(coverage.quantities_valued).unwrap_or(usize::MAX));
    decision.live_scan = Some(coverage);
    let Some((advantage, command, candidate, desired)) = chosen else {
        static LAST_WAIT_LOG_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if inputs.now_ns.saturating_sub(LAST_WAIT_LOG_NS.load(std::sync::atomic::Ordering::Relaxed)) >= 10_000_000_000 {
            LAST_WAIT_LOG_NS.store(inputs.now_ns, std::sync::atomic::Ordering::Relaxed);
            eprintln!("live scoring: {} Q {keep_q:.6} best, {} prices valued, {} bounded, {} uncovered, {} quantities, {omitted} omitted, review {review_ms:.2} ms, total {elapsed_ms:.2} ms",
                decision.evaluated[0].candidate.label, coverage.prices_valued, coverage.prices_bounded,
                coverage.prices_uncovered, coverage.quantities_valued);
        }
        return Ok(());
    };
    // The winner's first prediction, from the law that valued it.
    let forecast = match command {
        LiveCommand::Cancel { order_id } => orders.iter().find(|(order, _)| order.order_id == order_id)
            .map(|(order, scan_order)| scan.forecast(&ScanAction {
                target: Some((*scan_order, Life::Cancelling)), lots: order.remaining_lots..=order.remaining_lots,
                alternate: None, concurrent: None, requests: 1.0,
            }, order.remaining_lots, work)).transpose()?,
        LiveCommand::Post { side, price, lots: quote_lots } => Some(scan.forecast(&ScanAction {
            target: Some((ScanOrder { side, price, queue: entry_queue(side, price)? }, Life::Posted)),
            lots: quote_lots..=quote_lots, alternate: None, concurrent: None, requests: 1.0,
        }, quote_lots, work)?),
        LiveCommand::Amend { order_id, price, total_lots } => orders.iter().find(|(order, _)| order.order_id == order_id)
            .map(|(order, scan_order)| -> Result<FillMoments> {
                let remaining = total_lots - order.filled_lots;
                scan.forecast(&ScanAction {
                    target: Some((ScanOrder { side: order.side, price, queue: entry_queue(order.side, price)? }, Life::Amended)),
                    lots: remaining..=remaining, alternate: Some((*scan_order, order.remaining_lots)),
                    concurrent: None, requests: 1.0,
                }, remaining, work)
            }).transpose()?,
    };
    eprintln!("live scoring: {} advantage {advantage:.6} over {} (Q {keep_q:.6}), {} prices valued, {} bounded, {} uncovered, {} quantities, {omitted} omitted, review {review_ms:.2} ms, total {elapsed_ms:.2} ms",
        candidate.label, decision.evaluated[0].candidate.label, coverage.prices_valued, coverage.prices_bounded,
        coverage.prices_uncovered, coverage.quantities_valued);
    decision.economic_qualification = EconomicQualification::PositiveEstimatedAdvantage;
    decision.choice = Choice::Candidate(decision.evaluated.len());
    decision.evaluated.push(Evaluated {
        candidate,
        value: None,
        score: Interval::point(advantage),
        elapsed_seconds: Interval::point(expected_seconds),
        rows: scan.rows.len(),
        command_fill_forecast: forecast,
        inventory_jump_advantage_per_second: None,
        decision_center_per_second: None,
        reference_fifo_value: None,
    });
    decision.desired_state = Some(desired);
    Ok(())
}
