//! Legal reference actions, inventory-policy rows, published-action execution,
//! and identification probes. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::fill::{ConditionalFillForecast, FillContext, FillMoments, OrderForecast};
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items, reserve_solver_buffers, solver_resource_exhausted, InventoryComparisonScratch, InventoryState, InventoryValues};
use super::kernel::{self, CommandTransition, KernelInput, KernelOrder, RestingAge};
use super::market::Touch;
use super::model::{CommandOperation, Model};
use super::reward::{MixtureScratch, ValueVector};
use super::snapshot::LocalContinuation;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
use serde::{Deserialize, Serialize};

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
#[derive(Clone)]
pub struct ControlInputs<'a> {
    pub now_ns: u64,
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
    /// The independent identification authorization is active (final design §11).
    pub identification_only: bool,
}

impl ControlInputs<'_> {
    /// Prove from the current order and venue constraints that Keep is the
    /// only ordinary action. Pending or ambiguous obligations need reconciliation.
    pub(crate) fn only_wait_is_admissible(&self) -> Result<bool> {
        if self.identification_only || self.unallocated_execution || !self.unresolved_order_ids.is_empty()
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
    /// Economic advantage or identification information, per the decision mode.
    pub score: Interval,
    pub elapsed_seconds: Interval,
    pub rows: usize,
    /// Next public step for the observed resting orders or an identification probe.
    pub resting_forecasts: Vec<OrderForecast>,
    /// Fill forecast from the same command branches used to compute value.
    #[serde(deserialize_with = "Option::deserialize")]
    pub command_fill_forecast: Option<FillMoments>,
    /// Paired inventory-generator contribution in score units per second.
    /// Whole-path execution scores remain a separate contribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_jump_advantage_per_second: Option<Interval>,
    /// Value of the target active quote versus leaving it absent, including
    /// queue-conditioned residuals and one request but before command races.
    pub reference_fifo_value: Option<Interval>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// The no-request baseline (Keep): nothing beats it provably.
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
    PositiveMarginalAdvantage,
    PositiveLocalImprovement,
    CertifiedRanking,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub now_ns: u64,
    pub model_sha256: String,
    /// Economic snapshot identity or the independent identification mandate identity.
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
    /// The choice was made under the identification authorization, by
    /// expected information about the fill outcome rather than by value.
    pub identification: bool,
    pub economic_qualification: EconomicQualification,
}
impl Decision {
    pub fn candidate_count(&self) -> usize {
        self.evaluated_count.unwrap_or(self.evaluated.len())
    }

    pub fn omitted_count(&self) -> usize {
        self.omission_count.unwrap_or(self.omissions.len())
    }

    pub(crate) fn retain_execution_evidence(&mut self) {
        // Baseline forecasts feed the Learner. The selected candidate owns
        // the risk authorization and command forecast. Counts feed telemetry.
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
        matches!(self.economic_qualification,
            EconomicQualification::PositiveMarginalAdvantage | EconomicQualification::PositiveLocalImprovement)
    }

    pub fn chosen(&self) -> Option<&Evaluated> {
        match self.choice {
            Choice::Candidate(index) => self.evaluated.get(index),
            _ => None,
        }
    }

    pub(crate) fn selected_plan(&self, inputs: &ControlInputs<'_>) -> Result<Plan> {
        let chosen = self.chosen().ok_or("execution plan requires a chosen candidate")?;
        if self.identification {
            return Ok(chosen.candidate.plan.clone());
        }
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

fn order_forecast(input: &KernelInput<'_>, rows: &[kernel::StepRow], index: usize) -> Result<(OrderForecast, u64)> {
    let order = &input.orders[index];
    let mut rows_with_moments = Vec::with_capacity(rows.len());
    let mut scratch = MixtureScratch::default();
    let mut calibrated_rows = 0;
    let mut conditional = Vec::new();
    let mut evidence_until_ns = u64::MAX;
    let mark_support = input.mark_support_ticks.sub(Interval::from_integer(i128::from(input.touch.mark_ticks)))?;
    for row in rows.iter().filter(|row| row.probability.upper > 0.0) {
        let moments = row.fill_moments(index, order.remaining_lots, &mut scratch)?;
        if let Some(key) = row.fill_key(input, index)? {
            if row.has_calibrated_execution_for(index) {
                let evidence = input.execution.fill_cell(key, input.fill_evidence_through_ns())
                    .ok_or("calibrated row has no current fill evidence")?;
                evidence_until_ns = evidence_until_ns.min(evidence.valid_until_ns);
            }
            conditional.push(ConditionalFillForecast {
                key,
                trade_lot_support: row.trade_lot_support,
                moments,
                structural_fill_tails: row.structural_fill_tails(index).unwrap_or_default().to_vec(),
            });
        } else if row.has_calibrated_execution_for(index) {
            return Err("calibrated row has no fill key".into());
        }
        calibrated_rows += usize::from(row.has_calibrated_execution_for(index));
        let joint = match moments.lot_mark_ticks {
            Some(joint) => joint,
            None => moments.lots.mul(mark_support)?,
        };
        rows_with_moments.push((row.probability, [moments.probability, moments.lots, moments.lots_squared, joint]));
    }
    let mut moment = |index: usize| scratch.interval(rows_with_moments.iter().map(|(p, values)| (*p, values[index])));
    let expected_lots = moment(1)?.clamp(0.0, Interval::from_integer(i128::from(order.remaining_lots)).upper)?;
    let lots_squared = moment(2)?;
    let lot_mark_ticks = (calibrated_rows > 0).then(|| moment(3)).transpose()?;
    let mark_ticks_given_fill = lot_mark_ticks.filter(|_| expected_lots.lower > 0.0)
        .map(|joint| joint.div_positive(expected_lots)?.clamp(mark_support.lower, mark_support.upper)).transpose()?;
    Ok((OrderForecast {
        order: order.key.clone(),
        context: FillContext::new(&input.touch, order, &input.law.features, input.features)?,
        price_ticks: order.price_ticks,
        moments: FillMoments {
            probability: moment(0)?.probability()?,
            lots: expected_lots,
            lots_squared,
            lot_mark_ticks,
        },
        mark_ticks_given_fill,
        calibrated_rows,
        conditional,
    }, evidence_until_ns))
}

/// Information in a structural matched-price probe, comparing the two
/// endpoints of the current service support as equally weighted hypotheses.
/// The endpoint experiment is a ranking diagnostic.
fn fill_parameter_information(
    review_kernel: &mut kernel::InventoryReviewKernel,
    input: &KernelInput<'_>,
    order: usize,
    work: &mut dyn SolverWork,
) -> Result<(f64, Interval)> {
    let support = input.execution.service_fraction;
    if support.lower == support.upper {
        return Ok((0.0, Interval::point(0.0)));
    }
    let low = review_kernel.matched_fill_probability(
        input, order, Interval::point(support.lower), work,
    )?;
    let high = review_kernel.matched_fill_probability(
        input, order, Interval::point(support.upper), work,
    )?;
    let difference = high.sub(low)?;
    let reverse_difference = low.sub(high)?;
    let separation = difference.lower.max(reverse_difference.lower).max(0.0);
    IDENTIFICATION_PROBE_TRACE.with(|trace| {
        let mut trace = trace.borrow_mut();
        let reach = high.sub(low)?.upper.max(low.sub(high)?.upper);
        if trace.as_ref().is_none_or(|(best, _)| reach > *best) {
            *trace = Some((reach, format!(
                "service {:?}..{:?}: fill at lower {:?} at upper {:?}",
                support.lower, support.upper, low, high)));
        }
        Ok::<(), String>(())
    })?;
    // The point estimate is the Jensen-Shannon information for equally
    // weighted endpoint hypotheses. Probability enclosures remain visible in
    // the reported score interval and do not veto an authorized experiment.
    let estimate = bernoulli_information(low.midpoint(), high.midpoint())?;
    let lower = (0.5 * separation.powi(2)).next_down().max(0.0)
        .min(std::f64::consts::LN_2);
    let upper = [low.lower, low.upper].into_iter()
        .flat_map(|first| [high.lower, high.upper].map(|second| bernoulli_information(first, second)))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .max_by(f64::total_cmp)
        .ok_or("identification information enclosure has no endpoints")?
        .next_up()
        .min(std::f64::consts::LN_2)
        .max(lower)
        .max(estimate);
    Ok((estimate, Interval::new(lower, upper)?))
}

fn bernoulli_information(first: f64, second: f64) -> Result<f64> {
    if !first.is_finite() || !second.is_finite() || !(0.0..=1.0).contains(&first)
        || !(0.0..=1.0).contains(&second)
    {
        return Err("invalid Bernoulli probability for identification information".into());
    }
    let mixture = (first + second) * 0.5;
    let relative_entropy = |probability: f64| {
        let event = if probability == 0.0 { 0.0 } else { probability * (probability / mixture).ln() };
        let complement = 1.0 - probability;
        let no_event = if complement == 0.0 { 0.0 } else { complement * (complement / (1.0 - mixture)).ln() };
        event + no_event
    };
    let information = 0.5 * relative_entropy(first) + 0.5 * relative_entropy(second);
    if information.is_finite() && information >= 0.0 {
        Ok(information.min(std::f64::consts::LN_2))
    } else {
        Err("invalid Bernoulli information calculation".into())
    }
}
thread_local! {
    /// The probe with the widest possible fill-probability separation in
    /// the current identification decision, for its omission record.
    static IDENTIFICATION_PROBE_TRACE: std::cell::RefCell<Option<(f64, String)>> =
        const { std::cell::RefCell::new(None) };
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

/// Structural probe prices from covered depth and legal price boundaries.
fn identification_prices(
    inputs: &ControlInputs<'_>, side: i8, covered: std::ops::RangeInclusive<i64>,
    work: &mut dyn SolverWork,
) -> Result<std::collections::BTreeSet<i64>> {
    let mut prices = std::collections::BTreeSet::new();
    if covered.is_empty() {
        return Ok(prices);
    }
    let (low, high) = covered.into_inner();
    let tick = inputs.tick_atoms;
    let levels = if side > 0 { &inputs.book.bids } else { &inputs.book.asks };
    let touch_end = if side > 0 { high } else { low };
    prices.insert(touch_end);
    let own_prices = inputs.orders.iter().filter(|order| order.side == side && order.remaining_lots > 0)
        .map(|order| order.price_ticks);
    for price in own_prices.chain(levels.keys().map(|atoms| atoms / tick)) {
        work.charge(1)?;
        if (low..=high).contains(&price) {
            prices.insert(price);
            if price > low {
                prices.insert(price - 1);
            }
            if price < high {
                prices.insert(price + 1);
            }
        }
    }
    Ok(prices)
}

/// Visit every price and size on covered depth and retain evidence-backed quotes.
/// Uncovered geometry or missing fill evidence prevents a ranking certificate.
pub(crate) fn quote_candidates_with_work(
    inputs: &ControlInputs<'_>, model: &Model, work: &mut dyn SolverWork,
) -> Result<(Vec<Candidate>, [bool; 2])> {
    let sink = VecCandidateSink { candidates: Vec::new() };
    let (sink, complete_by_side) = enumerate_quote_candidates_with_work(inputs, model, work, sink)?;
    Ok((sink.candidates, complete_by_side))
}

/// Visit Keep first, then each legal, execution-supported quote synchronously
/// without retaining the candidate domain. The visitor may retain a candidate
/// only after accounting for that retained storage in its own solver budget.
/// If this returns an error, enumeration did not complete and no side-coverage
/// claim is available. On success, `complete_by_side` retains the existing meaning:
/// element 0 covers bids and element 1 covers asks, and is true only when that
/// side's legal candidate domain was completely supported.
pub(crate) fn visit_quote_candidates_with_work(
    inputs: &ControlInputs<'_>,
    model: &Model,
    work: &mut dyn SolverWork,
    visitor: impl FnMut(&Candidate) -> Result<()>,
) -> Result<[bool; 2]> {
    let sink = VisitorCandidateSink { visitor };
    let (_, complete_by_side) = enumerate_quote_candidates_with_work(inputs, model, work, sink)?;
    Ok(complete_by_side)
}

trait QuoteCandidateSink {
    fn begin(&mut self, work: &mut dyn SolverWork) -> Result<()>;
    fn admit_batch(&mut self, work: &mut dyn SolverWork, additional: usize) -> Result<()>;
    fn visit(&mut self, candidate: Candidate) -> Result<()>;
}

struct VecCandidateSink {
    candidates: Vec<Candidate>,
}

impl QuoteCandidateSink for VecCandidateSink {
    fn begin(&mut self, work: &mut dyn SolverWork) -> Result<()> {
        self.admit_batch(work, 1)
    }

    fn admit_batch(&mut self, work: &mut dyn SolverWork, additional: usize) -> Result<()> {
        admit_candidate_batch(work, self.candidates.len(), additional)?;
        self.candidates
            .try_reserve(additional)
            .map_err(|_| "candidate vector allocation failed".to_owned())
    }

    fn visit(&mut self, candidate: Candidate) -> Result<()> {
        self.candidates.push(candidate);
        Ok(())
    }
}

struct VisitorCandidateSink<F> {
    visitor: F,
}

impl<F> QuoteCandidateSink for VisitorCandidateSink<F>
where
    F: FnMut(&Candidate) -> Result<()>,
{
    fn begin(&mut self, work: &mut dyn SolverWork) -> Result<()> {
        work.charge(1)?;
        reserve_solver_buffers(work, &[
            (1, std::mem::size_of::<Candidate>()),
            (1, std::mem::size_of::<Command>()),
            (1, 2 * "amend-".len() + 3 * "-9223372036854775808".len() + 2),
        ])
    }

    fn admit_batch(&mut self, work: &mut dyn SolverWork, additional: usize) -> Result<()> {
        work.charge(additional)
    }

    fn visit(&mut self, candidate: Candidate) -> Result<()> {
        (self.visitor)(&candidate)
    }
}

fn enumerate_quote_candidates_with_work<S: QuoteCandidateSink>(
    inputs: &ControlInputs<'_>,
    model: &Model,
    work: &mut dyn SolverWork,
    mut sink: S,
) -> Result<(S, [bool; 2])> {
    sink.begin(work)?;
    let keep = Candidate {
        label: "keep".into(),
        kind: CandidateKind::Keep,
        plan: Plan::default(),
        risk_increasing: false,
        requests: 0,
    };
    sink.visit(keep)?;
    // Index by side > 0, matching the working-order side table.
    let mut complete_by_side = [true; 2];
    if !inputs.contract.capabilities.post_only || inputs.request_headroom == 0 {
        return Ok((sink, complete_by_side));
    }
    for (side, capacity) in [(1i8, inputs.bid_lots), (-1i8, inputs.ask_lots)] {
        let Some(max_lots) = capacity else { continue; };
        let complete = &mut complete_by_side[usize::from(side > 0)];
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
        *complete &= !inputs.identification_only;
        let (probes, prices) = if inputs.identification_only {
            (identification_prices(inputs, side, covered, work)?, None)
        } else {
            (Default::default(), Some(covered))
        };
        let prices = probes.into_iter().chain(prices.into_iter().flatten());
        for price in prices {
            work.charge(1)?;
            let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
            let minimum = inputs.contract.minimum_post_lots(price_atoms)?;
            let post_upper = if inputs.identification_only { minimum.min(max_lots) } else { max_lots };
            if post_upper < minimum { continue; }
            let legal = |lots: i64| -> Result<bool> {
                let atoms = lots.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
                Ok(inputs.contract.limits.check(price_atoms, atoms, false).is_ok())
            };
            if inputs.identification_only {
                work.charge(1)?;
                if legal(minimum)? {
                    sink.admit_batch(work, 1)?;
                    let candidate = post_candidate(side, price, minimum, inputs.next_order_id, inputs.next_command_id);
                    sink.visit(candidate)?;
                }
                continue;
            }
            let Some(mut context) = reference_fill_context(inputs, model, side, price, minimum)? else {
                *complete &= !legal(post_upper)?;
                continue;
            };
            let mut first = minimum;
            loop {
                context.quote.remaining_lots = first;
                let last = if first == 1 {
                    1
                } else {
                    (i64::MAX >> (first.leading_zeros() - 1)).min(post_upper)
                };
                let cells = &model.execution.fill_cells;
                let search_cost = (usize::BITS - cells.len().leading_zeros()) as usize + 1;
                let shared = reference_fill_keys(context)
                    .any(|key| model.execution.shared_fill_cell(key, inputs.now_ns).is_some());
                work.charge(search_cost.saturating_mul(kernel::ARRIVAL_BOUNDARIES_NS.len() + 1))?;
                if shared {
                    // At fixed price, quantity and minimum notional are interval
                    // constraints on exchange lots. Both endpoints certify the band.
                    if legal(first)? && legal(last)? && inputs.lot_atoms == inputs.contract.limits.units.lot {
                        let count = usize::try_from(i128::from(last) - i128::from(first) + 1)
                            .map_err(|_| "candidate quantity band exceeds addressable memory")?;
                        work.charge(count)?;
                        sink.admit_batch(work, count)?;
                        for lots in first..=last {
                            let candidate = post_candidate(side, price, lots, inputs.next_order_id, inputs.next_command_id);
                            sink.visit(candidate)?;
                        }
                    } else {
                        for lots in first..=last {
                            work.charge(1)?;
                            if legal(lots)? {
                                sink.admit_batch(work, 1)?;
                                let candidate = post_candidate(side, price, lots, inputs.next_order_id, inputs.next_command_id);
                                sink.visit(candidate)?;
                            }
                        }
                    }
                } else {
                    work.charge(search_cost)?;
                    let start = cells.partition_point(|cell| !cell.shared_service && cell.key.context.quote < context.quote);
                    let mut upper_quote = context.quote;
                    upper_quote.remaining_lots = last;
                    let mut previous = first - 1;
                    for cell in &cells[start..] {
                        work.charge(1)?;
                        let quote = cell.key.context.quote;
                        if cell.shared_service || quote > upper_quote { break; }
                        let lots = quote.remaining_lots;
                        if lots == previous || inputs.now_ns >= cell.valid_until_ns { continue; }
                        let mut sized = context;
                        sized.quote.remaining_lots = lots;
                        if cell.key.context != sized || !reference_fill_keys(sized).any(|key| key == cell.key) { continue; }
                        // At a fixed valid price, lot-aligned quantities up to post_upper
                        // satisfy the minimum filters monotonically. Check the end of each hole.
                        if previous < lots - 1 { *complete &= !legal(lots - 1)?; }
                        if legal(lots)? {
                            sink.admit_batch(work, 1)?;
                            let candidate = post_candidate(side, price, lots, inputs.next_order_id, inputs.next_command_id);
                            sink.visit(candidate)?;
                        }
                        previous = lots;
                    }
                    if previous < last { *complete &= !legal(last)?; }
                }
                if last == post_upper { break; }
                first = last + 1;
            }
        }
    }
    Ok((sink, complete_by_side))
}

/// Admit the quantity search before allocating its plans. The bound includes
/// vector growth while the existing allocation is still live, one command per
/// plan, and formatting storage for three signed 64-bit decimal integers.
fn admit_candidate_batch(work: &mut dyn SolverWork, retained: usize, additional: usize) -> Result<()> {
    work.charge(additional)?;
    let capacity = retained.checked_add(additional).ok_or("candidate enumeration size overflow")?;
    const LABEL_BYTES: usize = "amend-".len() + 3 * "-9223372036854775808".len() + 2;
    reserve_solver_buffers(work, &[
        (capacity, std::mem::size_of::<[Candidate; 2]>()),
        (additional, std::mem::size_of::<Command>()),
        (additional, std::mem::size_of::<[u8; 2 * LABEL_BYTES]>()),
    ])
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

pub(super) fn working_command_scope(
    inputs: &ControlInputs<'_>, candidate: &Candidate,
) -> Result<(CommandOperation, super::model::CommandGeometry, [u8; 32])> {
    use super::model::{CommandGeometry, CommandQuote};
    let orders = resting_orders(inputs)?;
    let command = command_transition(inputs, candidate)?;
    let geometry = CommandGeometry::at_touch(&inputs.touch, command.previous(&orders)?, command.requested.as_ref())?;
    let other = orders.iter().filter(|order| Some(&order.key) != command.previous.as_ref())
        .map(|order| CommandQuote::at_touch(order, &inputs.touch)).collect::<Result<Vec<_>>>()?;
    Ok((command.operation, geometry, CommandQuote::concurrent_order_geometry(other)))
}

fn command_transition(inputs: &ControlInputs<'_>, candidate: &Candidate) -> Result<CommandTransition> {
    command_transition_with_depth(inputs, candidate, &mut None)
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
        mark_support_ticks: model.support.mark_ticks_interval()?,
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
        let state = (|| {
            let command = command_transition_with_depth(inputs, candidate, &mut last_depth)?;
            kernel::command_inventory_state(
                &command_probe, review, &command, continuation, source_remaining, terminal_paths.take(), fee_rounding_scale,
                lattice, disposal.clone(), constraints, work, inputs.contract, forecast.as_deref_mut(),
            )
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

/// Compare one-command steps toward the inventory target against keeping
/// all current orders. The Learner publishes at most one step per cut.
/// The legality check returns false for a proved inadmissible command and
/// an error when eligibility cannot be established at this cut.
pub(crate) fn working_transition(
    inputs: &ControlInputs<'_>, model: &Model, continuation: &LocalContinuation,
    constraints: &super::reward::OperatingConstraints, lattice: &std::ops::RangeInclusive<i64>,
    values: &InventoryValues, surface: &[Candidate], surface_complete_by_side: [bool; 2], horizon: f64, remaining: Interval,
    disposal: &ValueVector, review: &mut kernel::InventoryReview, work: &mut dyn SolverWork,
    legal: impl Fn(&Plan) -> Result<bool>,
    cut_sha256: String, review_duration_ns: u64,
) -> Result<super::snapshot::WorkingAssessment> {
    use super::snapshot::{WorkingAssessment, WorkingTransition};
    if inputs.unallocated_execution || !inputs.unresolved_order_ids.is_empty() || inputs.request_headroom == 0
    {
        return Ok(WorkingAssessment::Unknown { reason: "unresolved execution, request budget, or working-order coverage".into() });
    }
    let live = || inputs.orders.iter().filter(|order| order.remaining_lots > 0);
    let mut sides = [None, None];
    let mut duplicate = false;
    for order in live() {
        if !order.resting || order.command_pending || order.reduce_only {
            return Ok(WorkingAssessment::Unknown { reason: "unresolved execution, request budget, or working-order coverage".into() });
        }
        duplicate |= sides[usize::from(order.side > 0)].replace(order).is_some();
    }
    if sides.iter().all(Option::is_none) || duplicate && !inputs.cancel_allowed {
        return Ok(WorkingAssessment::Unknown { reason: "unresolved execution, request budget, or working-order coverage".into() });
    }
    let (probe, fee_rounding_scale) = working_probe(inputs, model, continuation, horizon)?;
    let keep = review.keeping_state(&probe, continuation, fee_rounding_scale, lattice, disposal.clone(), constraints, work)?;
    let command_probe = KernelInput { requests: 1.0, ..probe };
    let origin_index = values.lots().binary_search(&inputs.inventory_lots)
        .map_err(|_| "Unknown: working inventory outside reference lattice")?;
    let (points, bands) = values.time_slices(remaining)?;
    let slices = points.len().checked_add(bands.len()).ok_or("working transition value lookup work overflow")?;
    // Every command shares one origin and remaining-time domain. Retain each
    // paired successor difference once, before taking the time envelope.
    reserve_solver_items::<(i64, Interval)>(work, values.lots().len().checked_mul(4)
        .ok_or("working transition difference allocation overflow")?)?;
    let mut paired_deltas = std::collections::HashMap::<i64, Interval>::new();
    let mut selected: Option<(Candidate, Interval)> = None;
    let mut rival_upper = 0.0_f64; // Keep has zero advantage against itself.
    let mut coverage_complete = duplicate || sides.iter().zip(surface_complete_by_side)
        .all(|(order, complete)| order.is_some() || complete);
    work.charge(slices)?;
    let origin_score = values.score_at_slices(origin_index, points.clone(), bands.clone(), constraints)?;
    let mut comparison_scratch = InventoryComparisonScratch::default();
    let mut last_depth = None;
    let mut consider = |kind: CandidateKind, action: Action, work: &mut dyn SolverWork| -> Result<()> {
        let risk_increasing = matches!(action, Action::Post { .. } | Action::Amend { .. });
        let candidate = Candidate {
            label: match action {
                Action::Post { .. } => "published-post",
                Action::Amend { .. } => "published-amend",
                _ => "published-cancel",
            }.into(),
            kind, risk_increasing, requests: 1,
            plan: Plan { commands: vec![Command { id: inputs.next_command_id, after_ack: Vec::new(), action }] },
        };
        match legal(&candidate.plan) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(_) => {
                coverage_complete = false;
                return Ok(());
            }
        }
        // A tighter interval cannot change the winner or the strongest rival
        // if its entire upper bound already sits below both cutoffs.
        let cutoff = selected.as_ref().map_or(0.0, |(_, best)| best.lower.min(rival_upper));
        let advantage = (|| {
            let transition = command_transition_with_depth(inputs, &candidate, &mut last_depth)?;
            let changed = kernel::command_inventory_state(
                &command_probe, review, &transition, continuation, Interval::point(remaining.upper), None, fee_rounding_scale, lattice,
                disposal.clone(), Some(constraints), work, inputs.contract, None,
            )?;
            changed.compare_review_until(&keep, constraints, &mut comparison_scratch, origin_score, work,
                Some(&|bound| bound.upper <= cutoff), |lots, work| {
                    if let Some(&delta) = paired_deltas.get(&lots) {
                        return Ok(delta);
                    }
                    work.charge(slices.max(1))?;
                    let target_index = values.lots().binary_search(&lots)
                        .map_err(|_| "Unknown: working successor outside reference lattice")?;
                    let delta = values.paired_score_difference(
                        origin_index, target_index, points.clone(), bands.clone(), constraints,
                    )?;
                    paired_deltas.insert(lots, delta);
                    Ok(delta)
                })
        })();
        let advantage = match advantage {
            Ok(advantage) => advantage,
            Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
            Err(reason) if reason.starts_with("Unknown:") => {
                coverage_complete = false;
                return Ok(());
            }
            Err(reason) => return Err(reason),
        };
        if advantage.lower > 0.0 && selected.as_ref().is_none_or(|(_, best)| advantage.lower > best.lower) {
            if let Some((_, displaced)) = selected.replace((candidate, advantage)) {
                rival_upper = rival_upper.max(displaced.upper);
            }
        } else {
            rival_upper = rival_upper.max(advantage.upper);
        }
        Ok(())
    };
    // Only the incumbent and the command being evaluated have owned plans.
    admit_candidate_batch(work, 0, 2)?;
    let mut amend_domain_complete = true;
    let scan = (|| -> Result<()> {
        if inputs.cancel_allowed {
            for order in live() {
                work.charge(1)?;
                let key = OrderKey { id: order.order_id, generation: order.generation };
                consider(CandidateKind::Cancel { order_id: key.id }, Action::Cancel { key }, work)?;
            }
        }
        if !duplicate {
            for quote in surface {
                work.charge(1)?;
                let CandidateKind::Post { side, price_ticks, lots } = quote.kind else { continue };
                if sides[usize::from(side > 0)].is_none()
                    && (if side > 0 { inputs.bid_lots } else { inputs.ask_lots })
                        .is_some_and(|maximum| lots <= maximum)
                {
                    let key = OrderKey { id: inputs.next_order_id, generation: 0 };
                    consider(quote.kind.clone(), Action::Post { key, side, price: price_ticks, lots }, work)?;
                }
            }
            if inputs.amend_allowed {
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
        }
        Ok(())
    })();
    coverage_complete &= amend_domain_complete;
    let interruption = match scan {
        Ok(()) => None,
        Err(reason) if solver_resource_exhausted(&reason) => {
            coverage_complete = false;
            Some(reason)
        }
        Err(reason) => return Err(reason),
    };
    match selected {
        Some((candidate, advantage_per_second)) => {
            let lower = advantage_per_second.sub(Interval::point(rival_upper))?.lower;
            let ranking_margin_per_second = if coverage_complete && lower > 0.0 {
                Some(Interval::new(lower, advantage_per_second.upper)?)
            } else {
                None
            };
            Ok(WorkingAssessment::Transition(WorkingTransition {
                cut_sha256, review_duration_ns, candidate, advantage_per_second, ranking_margin_per_second,
            }))
        }
        None if coverage_complete && rival_upper <= 0.0 => {
            Ok(WorkingAssessment::Keep { cut_sha256, review_duration_ns })
        }
        None => Ok(WorkingAssessment::Unknown {
            reason: interruption.unwrap_or_else(||
                "working competitors lack complete nonpositive advantage bounds".into()),
        }),
    }
}

fn working_probe<'a>(
    inputs: &'a ControlInputs<'_>, model: &'a Model, continuation: &LocalContinuation,
    horizon: f64,
) -> Result<(KernelInput<'a>, u8)> {
    let fee_rounding_scale = inputs.contract.fee_schedule.as_ref()
        .filter(|fees| fees.usable_at(inputs.now_ns / 1_000_000))
        .ok_or("Unknown: working transition lacks a current fee schedule")?.rounding_scale;
    let orders = resting_orders(inputs)?;
    let mark_support = model.support.mark_ticks_interval()?;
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

fn supported_reference_post(
    inputs: &ControlInputs<'_>, model: &Model, side: i8, price: i64, lots: i64,
) -> Result<bool> {
    let capacity = match side {
        1 => inputs.bid_lots,
        -1 => inputs.ask_lots,
        _ => return Ok(false),
    };
    if inputs.identification_only || lots <= 0 || !passive_price_ticks(inputs, side).contains(&price)
        || !inputs.contract.capabilities.post_only
        || capacity.is_none_or(|maximum| lots > maximum)
        || lots > model.support.maximum_order_lots
    {
        return Ok(false);
    }
    let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
    let quantity_atoms = lots.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
    if lots < inputs.contract.minimum_post_lots(price_atoms)?
        || inputs.contract.limits.check(price_atoms, quantity_atoms, false).is_err()
    {
        return Ok(false);
    }
    Ok(reference_fill_context(inputs, model, side, price, lots)?
        .is_some_and(|context| reference_fill_supported(model, context, inputs.now_ns)))
}

fn reference_fill_context(
    inputs: &ControlInputs<'_>, model: &Model, side: i8, price: i64, lots: i64,
) -> Result<Option<FillContext>> {
    let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
    let Some(ahead) = super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms) else {
        return Ok(None);
    };
    FillContext::new(
        &inputs.touch,
        &KernelOrder {
            key: OrderKey { id: inputs.next_order_id, generation: 0 },
            side,
            price_ticks: price,
            remaining_lots: lots, total_lots: lots,
            ahead_lots: Interval::from_integer(i128::from(ahead)),
            resting_age: RestingAge::Entry,
        },
        &model.market.features,
        &inputs.features,
    ).map(Some)
}

fn reference_fill_supported(model: &Model, query: FillContext, now_ns: u64) -> bool {
    reference_fill_keys(query).any(|key| model.execution.fill_cell(key, now_ns).is_some())
}

fn reference_fill_keys(context: FillContext) -> impl Iterator<Item = super::fill::FillCellKey> {
    kernel::ARRIVAL_BOUNDARIES_NS.into_iter().chain(std::iter::once(u64::MAX)).enumerate()
        .map(move |(arrival_band, end_ns)| super::fill::FillCellKey { context, arrival_band, end_ns })
}

fn live_action_advantage(
    inputs: &ControlInputs<'_>, model: &Model, control: &super::snapshot::ControlSnapshot,
    candidate: &Candidate, working: bool, review_ns: u64, horizon: f64, work: &mut dyn SolverWork,
) -> Result<(Interval, Option<FillMoments>, Option<Interval>)> {
    let continuation = &control.continuation;
    let boundary = &continuation.inventory_boundary;
    let values = &control.inventory_values;
    let lots = inputs.inventory_lots;
    let origin = values.lots().binary_search(&lots)
        .map_err(|_| "Unknown: live action starts outside the inventory lattice")?;
    let first = *values.lots().first().ok_or("empty inventory lattice")?;
    let last = *values.lots().last().ok_or("empty inventory lattice")?;
    let terminal = boundary.terminal.binary_search_by_key(&lots, |state| state.lots)
        .map_err(|_| "Unknown: live action lacks terminal disposal evidence")?;
    let remaining_at = |ns| continuation.operating_end_ns.checked_sub(ns)
        .map(|remaining| remaining as f64 / 1e9).ok_or("live action review exceeds operating horizon");
    let remaining = Interval::new(remaining_at(review_ns)?, remaining_at(inputs.now_ns)?)?;
    let (points, bands) = values.time_slices(remaining)?;
    let lattice = first..=last;
    let disposal = &boundary.terminal[terminal].disposal;
    let constraints = &control.constraints;
    let mut forecast = None;
    let (baseline, action) = if working {
        let (probe, fee_scale) = working_probe(inputs, model, continuation, horizon)?;
        let public_probe = KernelInput {
            orders: Vec::new(),
            touch: probe.touch.clone(),
            ..probe
        };
        let mut review = kernel::InventoryReview::new(
            &public_probe, continuation.operating_end_ns, review_ns, Interval::point(horizon), work,
        )?;
        let keep = review.keeping_state(
            &probe, continuation, fee_scale, &lattice, disposal.clone(), constraints, work,
        )?;
        let probe = KernelInput { requests: 1.0, ..probe };
        let command = command_transition(inputs, candidate)?;
        let action = kernel::command_inventory_state(
            &probe, &mut review, &command, continuation, Interval::point(remaining.upper), None, fee_scale, &lattice, disposal.clone(),
            Some(constraints), work, inputs.contract, Some(&mut forecast),
        )?;
        (keep, action)
    } else {
        let (waiting, alternatives) = inventory_reference_rows(
            inputs, model, continuation, &lattice, lots, &[candidate], review_ns,
            Interval::point(horizon), Interval::point(remaining.upper), None, Interval::point(inputs.capital_money), disposal,
            Some(constraints), true, &mut None, work, Some(&mut forecast),
        )?;
        let action = alternatives.into_iter().next()
            .ok_or("Unknown: live Post lacks covered execution outcomes")?;
        (waiting.ok_or("live Post lacks a waiting baseline")?, action)
    };
    reserve_solver_items::<(i64, Interval)>(work, values.lots().len().checked_mul(4)
        .ok_or("live action difference allocation overflow")?)?;
    let mut paired_deltas = std::collections::HashMap::<i64, Interval>::new();
    let mut comparison_scratch = InventoryComparisonScratch::default();
    work.charge(points.len().saturating_add(bands.len()))?;
    let stationary_wait = matches!(&continuation.approximation,
        super::snapshot::ContinuationApproximation::LocalReview { stationary_wait_inputs: Some(_), .. });
    let terminal_score = |lot| -> Result<Interval> {
        let index = boundary.terminal.binary_search_by_key(&lot, |row| row.lots)
            .map_err(|_| "stationary Wait successor lacks terminal evidence")?;
        constraints.score(&boundary.terminal[index].disposal)
    };
    let origin_score = if stationary_wait { terminal_score(lots)? } else {
        values.score_at_slices(origin, points.clone(), bands.clone(), constraints)?
    };
    let (score, inventory_jump_advantage) = action.compare_review(
        &baseline, constraints, &mut comparison_scratch, origin_score, work,
        |successor, work| {
            if let Some(&delta) = paired_deltas.get(&successor) {
                return Ok(delta);
            }
            work.charge(points.len().saturating_add(bands.len()).max(1))?;
            let successor_index = values.lots().binary_search(&successor)
                .map_err(|_| "Unknown: live action successor outside the inventory lattice")?;
            let delta = if stationary_wait { terminal_score(successor)?.sub(origin_score)? } else {
                values.paired_score_difference(origin, successor_index, points.clone(), bands.clone(), constraints)?
            };
            paired_deltas.insert(successor, delta);
            Ok(delta)
        },
    )?;
    Ok((score, forecast, inventory_jump_advantage.filter(|_| score.lower > 0.0)))
}

/// Translate the published reference only within its covered order state.
pub(crate) fn follow_reference(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    review_ns: u64,
    inventory_decision: &super::snapshot::InventoryDecision,
    transition: Option<&super::snapshot::WorkingTransition>,
    started: std::time::Instant,
    check_solver_resources: fn(usize) -> Result<()>,
    working_keep_applicable: bool,
    published_comparison_applicable: bool,
    quote_legal: impl Fn(&Plan) -> Result<()>,
) -> Result<Decision> {
    let working = DesiredState::at_cut(inputs);
    let horizon = review_ns.checked_sub(inputs.now_ns).filter(|elapsed| *elapsed > 0)
        .ok_or("published reference review deadline has elapsed")? as f64 / 1e9;
    let lifetime = std::time::Duration::from_nanos(review_ns.min(control.valid_until_ns).saturating_sub(inputs.now_ns));
    let mut work = super::inventory::ResourceLimitedWork::new(
        control.continuation.inventory_boundary.maximum_solver_work, check_solver_resources, started, lifetime,
    )?;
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
            resting_forecasts: Vec::new(), command_fill_forecast: None,
            inventory_jump_advantage_per_second: None,
            reference_fifo_value: None,
        }],
        baseline: 0, choice: Choice::Baseline, desired_state: Some(working.clone()),
        review_ns, omissions: Vec::new(), horizon_seconds: horizon, identification: false,
        economic_qualification: EconomicQualification::NotApplicable,
    };
    let mut live_post_metrics = None;
    let mut live_post_reoptimized = false;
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
        let lattice = control.inventory_values.lots();
        let check_reachable = |state: &DesiredState| -> Result<()> {
            for lots in state.reachable_inventory_lots {
                if lattice.binary_search(&lots).is_err() {
                    return Err("reachable inventory is outside the published reference lattice".into());
                }
            }
            Ok(())
        };
        check_reachable(&working)?;
        if inputs.only_wait_is_admissible()? {
            return Ok(());
        }
        let candidate = match working.orders.as_slice() {
            [] => {
                let (candidates, complete_by_side) = quote_candidates_with_work(inputs, model, &mut work)?;
                let mut best: Option<(f64, f64, Candidate, Interval, Option<FillMoments>, Option<Interval>)> = None;
                let mut candidate_failures = Vec::new();
                for candidate in candidates.into_iter().filter(|candidate| matches!(candidate.kind, CandidateKind::Post { .. })) {
                    let score = match live_action_advantage(
                        inputs, model, control, &candidate, false, review_ns, horizon, &mut work,
                    ) {
                        Ok((score, fill, inventory_jump)) => (score, fill, inventory_jump),
                        Err(reason) => {
                            if candidate_failures.len() < 3 { candidate_failures.push(reason.to_string()); }
                            continue;
                        }
                    };
                    let midpoint = score.0.midpoint();
                    if midpoint <= 0.0 { continue; }
                    let rank = (score.0.lower, midpoint);
                    if best.as_ref().is_none_or(|current| rank > (current.0, current.1)) {
                        best = Some((rank.0, rank.1, candidate, score.0, score.1, score.2));
                    }
                }
                let Some((_, _, candidate, advantage, fill, inventory_jump)) = best else {
                    if !complete_by_side.into_iter().all(|complete| complete) || !candidate_failures.is_empty() {
                        return Err(candidate_failures.first().cloned().unwrap_or_else(||
                            "live quote domain is incomplete and has no positive estimated advantage".into()));
                    }
                    decision.omissions.push(("post".into(), "complete live quote search found no positive estimated advantage".into()));
                    return Ok(());
                };
                live_post_metrics = Some((advantage, fill, inventory_jump));
                live_post_reoptimized = true;
                candidate
            }
            [_, ..] => {
                let Some(transition) = transition else {
                    if working_keep_applicable {
                        decision.omissions.push(("working-keep".into(),
                            "all legal working transitions were evaluated and none had positive advantage".into()));
                        return Ok(());
                    }
                    return Err("working order requires an applicable published execution transition".into());
                };
                let mut candidate = transition.candidate.clone();
                if let Action::Post { key, side, price, lots } = &candidate.plan.commands[0].action {
                    if key.id != inputs.next_order_id || !supported_reference_post(inputs, model, *side, *price, *lots)? {
                        return Err("published working Post outside current quote support".into());
                    }
                }
                candidate.plan.commands[0].id = inputs.next_command_id;
                candidate
            }
        };
        if inputs.request_headroom == 0 {
            return Err("no economic request headroom".into());
        }
        let desired = working.propose(inputs, &candidate)?;
        check_reachable(&desired)?;
        let plan = desired.plan_from(&working, inputs, inputs.next_command_id)?;
        if plan != candidate.plan {
            return Err("published command differs from its desired transition".into());
        }
        quote_legal(&plan)?;
        let (score, command_fill_forecast, inventory_jump_advantage_per_second) = match live_post_metrics.take() {
            Some(metrics) => metrics,
            None => live_action_advantage(
                inputs, model, control, &candidate, !working.orders.is_empty(), review_ns, horizon, &mut work,
            )?,
        };
        let candidate_index = decision.evaluated.len();
        decision.evaluated.push(Evaluated {
            candidate, value: None, score,
            elapsed_seconds, rows: 0, resting_forecasts: Vec::new(),
            command_fill_forecast, inventory_jump_advantage_per_second, reference_fifo_value: None,
        });
        if score.midpoint() <= 0.0 {
            return Err("live economic advantage estimate is not positive".into());
        }
        work.charge(0)?;
        decision.choice = Choice::Candidate(candidate_index);
        let margin = transition.map(|value| value.ranking_margin_per_second)
            .unwrap_or_else(|| inventory_decision.quote().and_then(|quote| quote.ranking_margin_per_second));
        decision.economic_qualification = if live_post_reoptimized {
            EconomicQualification::PositiveMarginalAdvantage
        } else { match published_comparison_applicable {
            true if margin.is_some_and(|value| value.lower > 0.0) => EconomicQualification::CertifiedRanking,
            true => EconomicQualification::PositiveLocalImprovement,
            false => EconomicQualification::PositiveMarginalAdvantage,
        }};
        decision.desired_state = Some(desired);
        Ok(())
    })();
    if let Err(reason) = execute {
        decision.choice = Choice::Unknown(reason.to_string());
        decision.desired_state = None;
    }
    if !working.orders.is_empty() {
        // These forecasts supply calibration evidence for resting orders.
        let forecast = (|| -> Result<_> {
            let orders = resting_orders(inputs)?;
            if orders.is_empty() {
                return Ok((0, Vec::new()));
            }
            let probe = KernelInput {
                now_ns: inputs.now_ns,
                mark_support_ticks: model.support.mark_ticks_interval()?,
                law: &model.market, execution: &model.execution,
                memory_h: &inputs.memory_h, memory_error_by_decay: &inputs.memory_error_by_decay,
                features: &inputs.features, inventory_lots: inputs.inventory_lots,
                touch: inputs.touch.clone(), orders, horizon_seconds: horizon,
                money_per_lot_tick: inputs.money_per_lot_tick,
                maker_fee_rate: inputs.maker_fee_rate,
                mark_variation: control.continuation.mark_variation()?,
                capital_money: inputs.capital_money, requests: 0.0,
            };
            work.charge(1)?;
            let rows = kernel::InventoryReviewKernel::new(&probe, &mut work)?.fill_forecast_rows(&probe, &mut work)?;
            let forecasts = (0..probe.orders.len())
                .map(|index| order_forecast(&probe, &rows, index).map(|(forecast, _)| forecast))
                .collect::<Result<Vec<_>>>()?;
            Ok((rows.len(), forecasts))
        })();
        match forecast {
            Ok((rows, forecasts)) => {
                decision.evaluated[0].rows = rows;
                decision.evaluated[0].resting_forecasts = forecasts;
            }
            Err(reason) => decision.omissions.push(("resting-forecast".into(), reason.to_string())),
        }
    }
    Ok(decision)
}

pub(crate) fn identify(
    inputs: &ControlInputs<'_>,
    model: &Model,
    basis_sha256: String,
    review_ns: u64,
    started: std::time::Instant,
    lifetime: std::time::Duration,
    maximum_solver_time: std::time::Duration,
    maximum_solver_work: usize,
    check_solver_resources: fn(usize) -> Result<()>,
    admitted_reserve: impl Fn(&Plan) -> Result<std::result::Result<i128, String>>,
) -> Result<Decision> {
    let horizon_seconds = review_ns.checked_sub(inputs.now_ns)
        .filter(|elapsed| *elapsed > 0).ok_or("identification review elapsed")? as f64 / 1e9;
    let mut evaluated = Vec::new();
    let mut omissions = Vec::new();
    let mut best = None;
    let mut best_post = None;
    let mut shared_kernel = None;
    let mut evaluation = super::inventory::ResourceLimitedWork::new(
        maximum_solver_work, check_solver_resources, started, lifetime.min(maximum_solver_time),
    )?;
    IDENTIFICATION_PROBE_TRACE.with(|trace| trace.borrow_mut().take());
    // Walk outward from the passive touch on each side. Keeping two cursors
    // lets the first admissible probe compete before deeper prices are visited.
    let mut ranges = [1i8, -1].map(|side| {
        let passive = passive_price_ticks(inputs, side);
        covered_price_ticks(inputs, side, &passive).unwrap_or(1..=0)
    });
    let capacities = [inputs.bid_lots, inputs.ask_lots].map(|lots| {
        lots.unwrap_or(0).min(model.support.maximum_order_lots)
            .min(inputs.contract.limits.max_quantity / inputs.lot_atoms)
    });
    let mut turn = 0;
    let mut keep = Some(Candidate {
        label: "keep".into(), kind: CandidateKind::Keep, plan: Plan::default(),
        risk_increasing: false, requests: 0,
    });
    let mut evaluated_count = 0;
    let mut omission_count = 0;
    let mut omit = |label: String, reason: String| {
        omission_count += 1;
        if omissions.len() < 4 { omissions.push((label, reason)); }
    };
    loop {
        let candidate = if let Some(baseline) = keep.take() {
            baseline
        } else {
            if !inputs.contract.capabilities.post_only || inputs.request_headroom == 0
                || (0..2).all(|idx| capacities[idx] <= 0 || ranges[idx].is_empty()) {
                break;
            }
            if let Err(reason) = evaluation.charge(1) {
                omit("identification-budget".into(), reason);
                break;
            }
            let index = turn;
            turn = 1 - turn;
            if capacities[index] <= 0 { continue; }
            let side = [1i8, -1][index];
            let price = if side > 0 { ranges[index].next_back() } else { ranges[index].next() };
            let Some(price) = price else { continue; };
            let atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
            let lots = inputs.contract.minimum_post_lots(atoms)?;
            if lots > capacities[index] { continue; }
            let quantity = lots.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
            if inputs.contract.limits.check(atoms, quantity, false).is_err() { continue; }
            post_candidate(side, price, lots, inputs.next_order_id, inputs.next_command_id)
        };
        let is_post = matches!(candidate.kind, CandidateKind::Post { .. });
        let reserve = if is_post {
            let admitted = if candidate.requests <= inputs.request_headroom {
                admitted_reserve(&candidate.plan)?
            } else {
                Err(format!(
                    "request headroom {} below {} requests",
                    inputs.request_headroom, candidate.requests
                ))
            };
            let reserve = match admitted {
                Ok(reserve) => reserve,
                Err(reason) => {
                    omit(candidate.label.clone(), format!("identification refused: {reason}"));
                    continue;
                }
            };
            reserve
        } else {
            0
        };
        let result = (|| -> Result<(f64, Interval, usize, Vec<OrderForecast>)> {
            let resting = resting_orders(inputs)?;
            let orders = if is_post {
                command_transition(inputs, &candidate)?.requested_at_cut(&resting)?
            } else {
                resting
            };
            if orders.is_empty() {
                return Ok((0.0, Interval::point(0.0), 0, Vec::new()));
            }
            let probe = KernelInput {
                now_ns: inputs.now_ns,
                mark_support_ticks: model.support.mark_ticks_interval()?,
                law: &model.market,
                execution: &model.execution,
                memory_h: &inputs.memory_h,
                memory_error_by_decay: &inputs.memory_error_by_decay,
                features: &inputs.features,
                inventory_lots: inputs.inventory_lots,
                touch: inputs.touch.clone(),
                orders,
                horizon_seconds,
                money_per_lot_tick: inputs.money_per_lot_tick,
                maker_fee_rate: inputs.maker_fee_rate,
                // Only fill events are read from the kernel in this statistic.
                mark_variation: super::mark_risk::MarkVariation::ZERO,
                capital_money: inputs.capital_money,
                requests: 0.0,
            };
            let review_kernel = match &mut shared_kernel {
                Some(kernel) => kernel,
                slot @ None => slot.insert(kernel::InventoryReviewKernel::new(&probe, &mut evaluation)?),
            };
            let (gain, gain_bounds) = if is_post {
                let index = probe.orders.len() - 1;
                let (estimate, bounds) = fill_parameter_information(review_kernel, &probe, index, &mut evaluation)?;
                (estimate, bounds)
            } else {
                (0.0, Interval::point(0.0))
            };
            let score = if reserve == 0 { gain } else { gain / reserve as f64 };
            let should_retain = !is_post || (score > 0.0 && score.is_finite());
            if !should_retain {
                return Ok((gain, gain_bounds, 0, Vec::new()));
            }
            if is_post {
                return Ok((gain, gain_bounds, 0, Vec::new()));
            }
            let rows = review_kernel.fill_forecast_rows(&probe, &mut evaluation)?;
            let forecasts = (0..probe.orders.len())
                .map(|index| order_forecast(&probe, &rows, index).map(|(forecast, _)| forecast))
                .collect::<Result<Vec<_>>>()?;
            Ok((gain, gain_bounds, rows.len(), forecasts))
        })();
        match result {
            Ok((gain, gain_bounds, rows, resting_forecasts)) => {
                evaluated_count += 1;
                let score = if reserve == 0 { gain } else { gain / reserve as f64 };
                let score_bounds = if reserve == 0 { gain_bounds }
                    else { gain_bounds.scale(1.0 / reserve as f64)? };
                let rank = (reserve == 0, score);
                if is_post {
                    if score <= 0.0 || !score.is_finite() {
                        continue;
                    }
                    if best_post.as_ref().is_none_or(|(current, _)| rank > *current) {
                        best_post = Some((rank, Evaluated {
                            candidate,
                            value: None,
                            score: score_bounds,
                            elapsed_seconds: Interval::new(0.0, horizon_seconds)?,
                            rows,
                            resting_forecasts,
                            command_fill_forecast: None,
                            inventory_jump_advantage_per_second: None,
                            reference_fifo_value: None,
                        }));
                    }
                } else {
                    evaluated.push(Evaluated {
                        candidate,
                        value: None,
                        score: score_bounds,
                        elapsed_seconds: Interval::new(0.0, horizon_seconds)?,
                        rows,
                        resting_forecasts,
                        command_fill_forecast: None,
                        inventory_jump_advantage_per_second: None,
                        reference_fifo_value: None,
                    });
                }
            }
            Err(reason) if !is_post => return Err(format!("Unknown: identification Keep baseline: {reason}")),
            Err(reason) if solver_resource_exhausted(&reason) => {
                omit("identification-budget".into(), format!(
                    "evaluation budget {lifetime:?} spent after {} probes",
                    evaluated_count));
                break;
            }
            Err(reason) => omit(candidate.label.clone(), reason),
        }
    }
    if let Some((rank, mut evaluated_post)) = best_post {
        let candidate = &evaluated_post.candidate;
        let forecast = (|| -> Result<(usize, OrderForecast)> {
            let resting = resting_orders(inputs)?;
            let orders = command_transition(inputs, candidate)?.requested_at_cut(&resting)?;
            if orders.is_empty() {
                return Err("selected identification Post has no forecast orders".into());
            }
            let probe = KernelInput {
                now_ns: inputs.now_ns,
                mark_support_ticks: model.support.mark_ticks_interval()?,
                law: &model.market,
                execution: &model.execution,
                memory_h: &inputs.memory_h,
                memory_error_by_decay: &inputs.memory_error_by_decay,
                features: &inputs.features,
                inventory_lots: inputs.inventory_lots,
                touch: inputs.touch.clone(),
                orders,
                horizon_seconds,
                money_per_lot_tick: inputs.money_per_lot_tick,
                maker_fee_rate: inputs.maker_fee_rate,
                mark_variation: super::mark_risk::MarkVariation::ZERO,
                capital_money: inputs.capital_money,
                requests: 0.0,
            };
            let review_kernel = shared_kernel.as_mut()
                .ok_or("identification review kernel was not initialized")?;
            let rows = review_kernel.fill_forecast_rows(&probe, &mut evaluation)?;
            let forecast = order_forecast(&probe, &rows, probe.orders.len() - 1)?.0;
            Ok((rows.len(), forecast))
        })()?;
        evaluated_post.rows = forecast.0;
        evaluated_post.resting_forecasts.push(forecast.1);
        best = Some(rank);
        evaluated.push(evaluated_post);
    }
    if best.is_none() && let Some((reach, trace)) = IDENTIFICATION_PROBE_TRACE.with(|trace| trace.borrow_mut().take()) {
        omit("identification-information".into(), format!(
            "best separation upper {reach:.3e}; {trace}; probes {}", evaluated_count));
    }
    if evaluated.first().is_none_or(|row| !matches!(row.candidate.kind, CandidateKind::Keep)) {
        return Err("Unknown: identification review lacks the Keep baseline".into());
    }
    if evaluated_count <= 1 {
        omit("identification-no-probe".into(), "no post evaluation completed".into());
    }
    let choice = match best {
        Some(_) => Choice::Candidate(1),
        None if !omissions.is_empty() => Choice::Unknown("no admissible informative identification probe".into()),
        None => Choice::Baseline,
    };
    Ok(Decision {
        now_ns: inputs.now_ns,
        model_sha256: model.sha256()?,
        basis_sha256,
        evaluated_count: Some(evaluated_count), omission_count: Some(omission_count),
        evaluated,
        baseline: 0,
        choice,
        desired_state: None,
        review_ns,
        omissions,
        horizon_seconds,
        identification: true,
        economic_qualification: EconomicQualification::NotApplicable,
    })
}
