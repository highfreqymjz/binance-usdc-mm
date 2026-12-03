//! Inventory review kernel (final design §6, §8.1, §14.2): the transition
//! rows of one random step from the current cut under one legal action.
//!
//! The step ends at the first of: a public aggregate trade on either side
//! (the marked QR-Hawkes channels, with the analytic memory decaying over
//! the step), an observable change of the external touch, or the review
//! horizon. Each row carries
//! an enclosure of its probability and elapsed time, the fills it implies
//! for the own orders through the same-price FIFO reduction S = A + r, the
//! mark change it implies, and the one reward vector of §8.2. Nothing here
//! enumerates hidden public paths: every quantity is a function of the
//! observed memory, the displayed external depth and the released laws.
use super::fill::FillMoments;
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_buffers, reserve_solver_items, InventoryPointBranch, InventoryReviewLaw, InventoryReviewOutcome, InventoryReviewPath, InventoryReviewRow, InventoryReviewTiming, InventoryState};
use super::market::Touch;
use super::model::{CommandOperation, ExecutionLaw, MarketLaw};
use crate::joint::control::OrderKey;
use super::reward::{CAPITAL_SECONDS, MixtureScratch, REQUESTS, ValueVector, validate_mixture_mass_iter};
use crate::Result;
use serde::{Deserialize, Serialize};

/// An own order as the kernel sees it under the evaluated action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelOrder {
    pub key: OrderKey,
    /// +1 bid, −1 ask.
    pub side: i8,
    pub price_ticks: i64,
    pub remaining_lots: i64,
    pub total_lots: i64,
    /// External lots ahead at its price: the support.
    pub ahead_lots: Interval,
    /// The law of the external lots ahead at the cut (final design §6),
    /// exact on whole lots. None where the queue has no law.
    #[serde(deserialize_with = "Option::deserialize")]
    pub ahead_point: Option<super::execution::QueueBelief>,
    /// Others' displayed lots at its price at the cut, ahead of it or
    /// behind: the level its lots ahead leave from
    /// (`QueueRemovalLaw::ahead_rate`). None where the depth is not covered.
    pub level_lots: Option<i64>,
    pub resting_age: RestingAge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RestingAge {
    Entry,
    Confirmed(u64),
    Unknown,
}

#[derive(Clone)]
pub struct KernelInput<'a> {
    pub now_ns: u64,
    pub mark_support_ticks: Interval,
    pub law: &'a MarketLaw,
    pub execution: &'a ExecutionLaw,
    /// Hawkes memory coordinates at the cut, h[channel][basis].
    pub memory_h: &'a [Vec<f64>],
    /// Upper bound on omitted prehistory in each decay, for every channel.
    pub memory_error_by_decay: &'a [f64],
    /// Baseline covariates at the cut.
    pub features: &'a [f64],
    pub inventory_lots: i64,
    pub touch: Touch,
    pub orders: Vec<KernelOrder>,
    /// Review horizon of the local event law, in seconds.
    pub horizon_seconds: f64,
    /// Money of one lot moving one tick.
    pub money_per_lot_tick: f64,
    /// Maker fee as a fraction of notional; negative is a rebate.
    pub maker_fee_rate: f64,
    /// Conditional mark variance rate, ticks²/s.
    pub mark_variation: super::mark_risk::MarkVariation,
    /// Margin the position and orders occupy during the step (money).
    pub capital_money: f64,
    /// Venue requests the action spends at the cut.
    pub requests: f64,
    /// Conditional price response of the market law (K1), when published.
    pub price_response: Option<&'a crate::joint::response::PriceResponse>,
}

/// Shared strata for prediction and prospective execution evidence.
pub const ARRIVAL_BOUNDARIES_NS: [u64; 6] =
    [1_000_000, 5_000_000, 20_000_000, 100_000_000, 500_000_000, 2_000_000_000];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventTag {
    /// A same-price public aggregate trade with the given aggressor.
    AggregateTrade { aggressor: i8 },
    /// An observable external touch change, improving or receding.
    TouchShift { side: i8, up: bool },
    /// Nothing happened by the horizon.
    Horizon,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fill {
    /// Index into `KernelInput::orders`.
    pub order: usize,
    /// Executed lots (an enclosure for a partial execution).
    pub lots: Interval,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct StepRow {
    pub event: EventTag,
    pub probability: Interval,
    pub elapsed_seconds: Interval,
    /// Support of arrival times, distinct from the conditional mean.
    pub time_support_seconds: Interval,
    pub reward: ValueVector,
    pub fills: Vec<Fill>,
    /// The single own order this row's aggregate can serve, valued by the
    /// structural same-price FIFO law.
    execution: Option<usize>,
    shared_fill_moments: Option<(usize, FillMoments)>,
    pub aggregate_channel: Option<usize>,
    /// Mark change over the step, ticks.
    pub mark_change_ticks: Interval,

    /// Inclusive lot bounds, with an open upper tail represented by None.
    pub trade_lot_support: Option<(i64, Option<i64>)>,
    /// External touch after the step, ticks.
    pub bid_after_ticks: i64,
    pub ask_after_ticks: i64,
    /// The service measure of a trade row (`PointPrices::branch_service`):
    /// 2·channel + 1 when the touch changed with the trade, 2·channel when
    /// it did not. None without a published joint service law, and for
    /// every other row.
    pub measure: Option<usize>,
    /// The touch changed with the row's trade (final design §5: the trade
    /// and the quote change of its millisecond are one node): every order
    /// still resting after the row is cancelled after it.
    pub touch_changed: bool,
    /// The same row under the point conditional law (#407 K1/K3): its
    /// probability and conditional elapsed time from the point hazards at the
    /// cut. None where the row has no point law (a variable deadline, or
    /// evidence that leaves a point Unknown); never a midpoint.
    pub point: Option<PointRow>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PointRow {
    pub probability: f64,
    pub elapsed_seconds: f64,
    /// The row's conditional price law (K1); Unknown without a published
    /// response for this market law and horizon.
    pub price: Option<PointPrice>,
}

/// Point conditional price of one review row in the prediction coordinate
/// M̃ = BBO mid + Ψ(L; h) (design K1; K4 potential transformation with
/// α = M̃ − Official Mark and Φ = u·q·α), ticks. h is the Hawkes memory and
/// L the horizon of the published response,
/// `PriceResponse::maximum_seconds`: one L for every cut, so α is a function
/// of the state alone and Φ(s′) of one step is the Φ(s) of the next (the
/// telescoping of design §8). cᵀΦ(L) is read once per cut.
///
/// With h′ = e^{−Bv}h_t the memory after v seconds without an event:
///   aggregate trade of quantity S on channel i:
///       d_i(S) + ḡ_i(S)·e_i + Ψ(L; h′) − Ψ(L; h_t),   e_i = Σ_k β_k [cᵀΦ(L)]_(i,k),
///   touch shift:           Δmid + Ψ(L; h′) − Ψ(L; h_t),
///   nothing by the horizon:        Ψ(L; h′) − Ψ(L; h_t),
/// d_i(S), ḡ_i(S) the learned marks of the trade's quantity class
/// (`joint::response::QuantityImpact`), v the row's point time.
/// `carried_ticks` is the part no quantity changes (for a row that is not a
/// trade, its whole change); `change_ticks` is the row's mean, over the
/// quantity law for a trade row. With I_i(x) = E[d_i(S) + ḡ_i(S)e_i; S ≥ x]
/// and T_i(x) = P(S ≥ x) of the channel (`InventoryReview::point_service`),
///   E[change · 1{S ≥ x}] = I_i(x) + `carried_ticks`·T_i(x).
/// A position q held through the row earns u·q·change; a fill of side s at
/// p earns u·s·(M̃_t + change − p), M̃_t = `InventoryReview::point_reference_ticks`:
/// the transformed step reward D′ = D + Φ(s′) − Φ(s) (`reward::StepReward`).
/// The terminal value subtracts Φ(s_T) = u·q_T·(mid_T − M_T + Ψ(L; h_T))
/// (`terminal::TerminalExitRow::arriving_potential_money`), which returns
/// the accumulated wealth to Official Mark accounting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PointPrice {
    pub change_ticks: f64,
    pub carried_ticks: f64,
}

impl StepRow {
    fn review_timing(&self) -> InventoryReviewTiming {
        InventoryReviewTiming {
            expected_seconds: self.elapsed_seconds,
            support_seconds: self.time_support_seconds,
            at_deadline: self.event == EventTag::Horizon,
        }
    }

    fn point_law(&self) -> Option<(f64, f64)> {
        self.point.map(|point| (point.probability, point.elapsed_seconds))
    }

    fn terminal_branch_sha256(&self, context_sha256: &str) -> Result<String> {
        crate::joint::controller::fingerprint(&(
            "terminal-command-public-row-v3", context_sha256, self.event, self.aggregate_channel,
            self.measure, self.touch_changed,
            self.probability, self.review_timing(), self.mark_change_ticks,
            self.trade_lot_support, self.bid_after_ticks, self.ask_after_ticks,
        ))
    }
}

pub struct TerminalCommandBranchBounds {
    pub public_row_sha256: String,
    pub conditional_path_evidence_sha256: String,
    pub outcomes: Vec<TerminalCommandOutcome>,
}

pub struct TerminalCommandPublicBranch {
    pub sha256: String,
    pub event: EventTag,
    pub aggregate_channel: Option<usize>,
    pub probability: Interval,
    pub expected_seconds: Interval,
    pub time_support_seconds: Interval,
    pub mark_change_ticks: Interval,
    pub trade_lot_support: Option<(i64, Option<i64>)>,
    pub bid_after_ticks: i64,
    pub ask_after_ticks: i64,
}

pub struct TerminalCommandReview<'a, 'model> {
    pub input: &'a KernelInput<'model>,
    pub command: &'a CommandTransition,
    pub source_remaining_seconds: Interval,
    pub deadline_seconds: Interval,
    pub executable_fills: (i64, i64),
    pub fee_rounding_scale: u8,
    pub funding: &'a [super::inventory::InventoryFunding],
    pub branches: &'a [TerminalCommandPublicBranch],
}

/// Residual after one command review row under structural evidence: the
/// target generation keeps `target_fill_lots` filled (and rests if it
/// survives); every other order rests, and only an order on the side this
/// row's single aggressor reaches, at or inside the touch, may have filled,
/// and then only when the target did not fill in the same event. A target
/// whose Cancel is still unconfirmed keeps being served until the cancel law
/// makes it effective. Each
/// successor is propagated event by event through the review; the row's
/// residual is the hull over its successors.
fn structural_command_residual(
    valuation: &mut super::resting::RestingValuation<'_, '_>, input: &KernelInput<'_>, row: &StepRow,
    target: &KernelOrder, target_fill_lots: i64, target_survives: bool, cancel_in_flight: bool,
    other_fill: Option<i64>, work: &mut dyn SolverWork,
) -> Result<ValueVector> {
    if !(0..=target.remaining_lots).contains(&target_fill_lots)
        || (target_survives && target_fill_lots == target.remaining_lots)
    {
        return Err("Unknown: command target fill is incompatible with its successor".into());
    }
    let inventory = input.inventory_lots.checked_add(i64::from(target.side) * target_fill_lots)
        .ok_or("command successor inventory overflow")?;
    let mut base = Vec::new();
    if target_survives {
        let mut survivor = target.clone();
        survivor.remaining_lots -= target_fill_lots;
        if target_fill_lots > 0 {
            survivor.ahead_lots = Interval::point(0.0);
            survivor.ahead_point = Some(super::execution::QueueBelief::point(0));
        }
        base.push(survivor);
    }
    let others: Vec<&KernelOrder> = input.orders.iter().filter(|order| order.key.id != target.key.id).collect();
    let reached = |order: &KernelOrder| match row.event {
        EventTag::AggregateTrade { aggressor } => target_fill_lots == 0 && order.side == -aggressor
            && if order.side > 0 { order.price_ticks >= input.touch.bid_ticks } else { order.price_ticks <= input.touch.ask_ticks },
        _ => false,
    };
    // Successor portfolios: one entry per joint fill of the reached orders.
    // A row outcome that already fixes the reached order's fill keeps only it.
    if other_fill.is_some_and(|lots| lots > 0) && !others.iter().any(|order| reached(order)) {
        return Err("command row fixes a fill of an order its event cannot reach".into());
    }
    let mut portfolios: Vec<(i64, Vec<KernelOrder>)> = vec![(inventory, base)];
    for order in others {
        work.charge(portfolios.len())?;
        let (minimum, maximum) = match (reached(order), other_fill) {
            (false, _) => (0, 0),
            (true, Some(lots)) if (0..=order.remaining_lots).contains(&lots) => (lots, lots),
            (true, Some(_)) => return Err("fixed concurrent fill exceeds the order".into()),
            (true, None) => (0, order.remaining_lots),
        };
        let mut next = Vec::with_capacity(portfolios.len().saturating_mul((maximum - minimum) as usize + 1));
        for (inventory, orders) in &portfolios {
            for lots in minimum..=maximum {
                let mut orders = orders.clone();
                if lots < order.remaining_lots {
                    let mut survivor = order.clone();
                    survivor.remaining_lots -= lots;
                    if lots > 0 {
                        survivor.ahead_lots = Interval::point(0.0);
                        survivor.ahead_point = Some(super::execution::QueueBelief::point(0));
                    }
                    orders.push(survivor);
                }
                let inventory = inventory.checked_add(i64::from(order.side) * lots)
                    .ok_or("command successor inventory overflow")?;
                next.push((inventory, orders));
            }
        }
        portfolios = next;
    }
    // An unconfirmed Cancel of the surviving target is in flight since the
    // cut. A trade that changed the touch leaves every survivor to be
    // cancelled after the row, as the queue continuation does.
    let target_cancelled: Vec<_> = (cancel_in_flight && target_survives).then(|| target.key.clone()).into_iter().collect();
    let roots = portfolios.into_iter()
        .map(|(inventory, orders)| {
            let cancelled = if row.touch_changed {
                orders.iter().map(|order| order.key.clone()).collect()
            } else {
                target_cancelled.clone()
            };
            valuation.successor(row, inventory, orders, &cancelled)
        })
        .collect::<Result<Vec<_>>>()?;
    hull_values(&valuation.residuals(&roots, work)?)
}

/// Produce one joint conditional law for each positive-mass public branch,
/// in branch order. Each law applies throughout the source-time region.
pub type TerminalCommandPathProducer<'a> = dyn FnMut(
    TerminalCommandReview<'_, '_>,
    &mut dyn SolverWork,
) -> Result<Vec<TerminalCommandBranchBounds>> + 'a;

pub struct TerminalCommandOutcome {
    /// Conditional on this public row across its certified deadline interval.
    pub probability: Interval,
    /// Net fills of the target generations and all concurrent orders by review.
    pub signed_fill_lots: (i64, i64),
    /// Complete value through disposal. Includes Funding cash conditioned on
    /// inventory at each settlement. The core adds the initial request.
    pub path: super::snapshot::ContinuationLotBounds,
}

#[derive(Debug, Clone)]
pub struct CommandTransition {
    pub operation: CommandOperation,
    pub previous: Option<OrderKey>,
    /// Remaining at the cut, before any further fill of the old generation.
    pub requested: Option<KernelOrder>,
}

impl CommandTransition {
    pub(super) fn previous<'a>(&self, orders: &'a [KernelOrder]) -> Result<Option<&'a KernelOrder>> {
        self.previous.as_ref().map(|key| {
            orders.iter().find(|order| order.key == *key)
                .ok_or_else(|| "command targets no matching order generation".into())
        }).transpose()
    }

    pub fn requested_at_cut(&self, orders: &[KernelOrder]) -> Result<Vec<KernelOrder>> {
        let previous = self.previous(orders)?;
        let valid_shape = match (self.operation, previous, self.requested.as_ref()) {
            (CommandOperation::Post, None, Some(new)) =>
                !orders.iter().any(|order| order.key.id == new.key.id),
            (CommandOperation::Cancel, Some(_), None) => true,
            (CommandOperation::Amend, Some(old), Some(new)) =>
                old.key.id == new.key.id && old.key.generation < new.key.generation && old.side == new.side,
            _ => false,
        };
        if !valid_shape {
            return Err("invalid command generation transition".into());
        }
        let mut successor: Vec<_> = orders.iter()
            .filter(|order| self.previous.as_ref() != Some(&order.key))
            .cloned()
            .collect();
        if let Some(requested) = &self.requested {
            successor.push(requested.clone());
        }
        Ok(successor)
    }

}

fn fill_total_bounds(
    orders: &[KernelOrder],
    fills: &[Fill],
) -> Result<(i64, i64)> {
    let (mut low, mut high) = (0i64, 0i64);
    for fill in fills {
        let minimum = (fill.lots.lower.ceil() as i64).max(0);
        let maximum = (fill.lots.upper.floor() as i64).min(orders[fill.order].remaining_lots);
        if minimum > maximum {
            return Err("fill interval has no legal integer quantity".into());
        }
        low = low.saturating_add(minimum);
        high = high.saturating_add(maximum);
    }
    Ok((low, high))
}

/// The public first-arrival law for one inventory-only publication cut.
/// With no own orders, it is independent of inventory and occupied margin.
pub(crate) struct InventoryReview {
    rows: Vec<StepRow>,
    kernel: InventoryReviewKernel,
    law: std::sync::Arc<InventoryReviewLaw>,
    market_parameters_sha256: String,
    touch: Touch,
    mark_support_ticks: Interval,
    touch_shift_up_fraction: [Interval; 2],
    mark_ticks_per_second: Interval,
    money_per_lot_tick: f64,
    mark_variation: super::mark_risk::MarkVariation,
    mark_variation_by_row: Vec<Interval>,
    mark_variation_per_second: Interval,
}

impl InventoryReview {
    pub(crate) fn new(
        input: &KernelInput<'_>, operating_end_ns: u64, review_end_ns: u64, deadline_seconds: Interval,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        if !input.orders.is_empty() || input.requests != 0.0 {
            return Err("inventory-only review must exclude working orders and requests".into());
        }
        if review_end_ns > operating_end_ns || review_end_ns.checked_sub(input.now_ns)
            .is_none_or(|duration| duration == 0 || duration as f64 / 1e9 != input.horizon_seconds)
        {
            return Err("inventory review deadline differs from its kernel horizon".into());
        }
        deadline_seconds.validate()?;
        if deadline_seconds.lower <= 0.0 || deadline_seconds.upper != input.horizon_seconds {
            return Err("invalid inventory review deadline support".into());
        }
        work.reserve(0)?;
        let mut kernel = InventoryReviewKernel::new(input, work)?;
        let mut rows = kernel.review_rows(input, deadline_seconds.lower, work)?;
        // The Official Mark law bounds each row's second moment E[dM^2];
        // |E[dM]| <= sqrt(E[dM^2]) (Cauchy-Schwarz) bounds the row's expected
        // Mark change inside the valuation domain. Like the second moment
        // this is the law's estimate, not a pathwise bound.
        for row in rows.iter_mut() {
            let second = input.mark_variation.for_review(row.time_support_seconds)?;
            if second.upper.is_finite() && second.upper >= 0.0 {
                let mean = Interval::point(second.upper).sqrt()?.upper;
                row.mark_change_ticks = row.mark_change_ticks.clamp(-mean, mean)
                    .unwrap_or(Interval::new(-mean, mean)?);
            }
        }
        if deadline_seconds.lower != deadline_seconds.upper {
            work.charge(rows.len())?;
            // Over a fixed market law, an arrival bucket gains mass as the
            // deadline moves right. The no-arrival branch loses mass.
            let earliest_survival = kernel.boundaries.get(&deadline_seconds.lower.to_bits())
                .ok_or("inventory review lacks the earliest deadline boundary")?.survival;
            let reward_base = RewardContext::from_input(input);
            for row in &mut rows {
                // The enclosure covers every deadline in the range. The point
                // law is the one at the review's own source cut, where the
                // deadline is the kernel horizon: the point rows were built
                // over the whole horizon (the earliest deadline is only a
                // breakpoint), with the Horizon row at S(H) (#407 K1). Other
                // source times are the finite-horizon values' interpolation.
                if row.event == EventTag::Horizon {
                    row.probability = Interval::new(row.probability.lower, earliest_survival.upper)?;
                    row.elapsed_seconds = deadline_seconds;
                    row.time_support_seconds = deadline_seconds;
                    row.reward = reward_base.row(
                        &[], &[], row.mark_change_ticks, deadline_seconds, deadline_seconds,
                    )?;
                } else if row.time_support_seconds.upper > deadline_seconds.lower {
                    row.probability = Interval::new(0.0, row.probability.upper)?;
                    // The full bucket's conditional mean need not enclose
                    // the mean of a prefix left by an earlier deadline.
                    row.elapsed_seconds = row.time_support_seconds;
                    row.reward = reward_base.row(
                        &[], &[], row.mark_change_ticks, row.elapsed_seconds, row.time_support_seconds,
                    )?;
                }
            }
        }
        let cost = rows.len().saturating_mul(2);
        work.charge(cost)?;
        let mut scratch = MixtureScratch::default();
        let duration = scratch.interval(rows.iter().map(|row| (row.probability, row.elapsed_seconds)))?;
        if duration.lower <= 0.0 {
            return Err("Unknown: reference review has no positive expected duration bound".into());
        }
        let mark_move = scratch.interval(rows.iter().map(|row| (row.probability, row.mark_change_ticks)))?;
        // Mark drift per second over the same review law, bounded jointly
        // with the review length.
        let mark_ticks_per_second = {
            let separate = mark_move.div_positive(duration)?;
            let drift_rows = rows.iter()
                .map(|row| (row.probability, row.mark_change_ticks, row.elapsed_seconds)).collect::<Vec<_>>();
            work.charge(rows.len().saturating_mul(128))?;
            match scratch.ratio(&drift_rows) {
                Ok(joint) => joint.clamp(separate.lower, separate.upper).unwrap_or(joint),
                Err(_) => separate,
            }
        };
        let reviews_per_second = Interval::point(1.0).div_positive(duration)?;
        reserve_solver_items::<Interval>(work, rows.len())?;
        work.charge(rows.len())?;
        let mark_variation_by_row = rows.iter().map(|row| input.mark_variation.for_review(row.time_support_seconds))
            .collect::<Result<Vec<_>>>()?;
        let separate = scratch.interval(rows.iter().map(|row| row.probability)
            .zip(mark_variation_by_row.iter().copied()))?.mul(reviews_per_second)?;
        // Variation per second over the same review law, bounded jointly.
        work.charge(rows.len().saturating_mul(128))?;
        let joint_rows = rows.iter().zip(&mark_variation_by_row)
            .map(|(row, variation)| (row.probability, *variation, row.elapsed_seconds)).collect::<Vec<_>>();
        let mark_variation_per_second = match scratch.ratio(&joint_rows) {
            Ok(joint) => joint.clamp(separate.lower, separate.upper)?,
            Err(_) => separate,
        };
        let law = InventoryReviewLaw::new(
            rows.iter().filter(|row| row.probability.upper > 0.0)
                .map(|row| (row.probability, row.review_timing(), row.point_law())),
            reviews_per_second, input.now_ns, operating_end_ns, review_end_ns, deadline_seconds, work,
        )?;
        Ok(Self {
            rows,
            kernel,
            law,
            market_parameters_sha256: input.law.parameters_sha256.clone(),
            touch: input.touch.clone(),
            mark_support_ticks: input.mark_support_ticks,
            touch_shift_up_fraction: input.execution.touch_shift_up_fraction,
            mark_ticks_per_second,
            money_per_lot_tick: input.money_per_lot_tick,
            mark_variation: input.mark_variation,
            mark_variation_by_row,
            mark_variation_per_second,
        })
    }

    pub(crate) fn waiting_state(
        &self, lots: i64, capital_money: Interval, disposal: ValueVector,
        constraints: Option<&super::reward::OperatingConstraints>, work: &mut dyn SolverWork,
    ) -> Result<InventoryState> {
        work.charge(1)?;
        capital_money.validate()?;
        if capital_money.lower < 0.0 {
            return Err("negative capital support for inventory waiting review".into());
        }
        let exposure = Interval::from_integer(i128::from(lots)).scale(self.money_per_lot_tick)?;
        // Capital is constant until review. Mark risk can include clock atoms.
        let mut rate = ValueVector::zero();
        rate.profit = exposure.mul(self.mark_ticks_per_second)?;
        let exposure_squared = exposure.mul(exposure)?.max(Interval::point(0.0));
        rate.running_risk = exposure_squared.mul(self.mark_variation_per_second)?.max(Interval::point(0.0));
        rate.resources[CAPITAL_SECONDS] = capital_money;
        rate.validate()?;
        let mut waiting = InventoryState::waiting(lots, rate.clone(), disposal);
        work.charge(self.rows.len())?;
        reserve_solver_items::<ValueVector>(work, self.rows.len())?;
        let mut rewards = Vec::with_capacity(self.rows.len());
        reserve_solver_items::<Option<ValueVector>>(work, self.rows.len())?;
        let mut point_rewards = Vec::with_capacity(self.rows.len());
        // Waiting holds q through the row: its point reward is the row's
        // point reward without fills (#407 K4).
        let point_capital = (capital_money.lower == capital_money.upper).then_some(capital_money.lower);
        for (row, &variation) in self.rows.iter().zip(&self.mark_variation_by_row)
            .filter(|(row, _)| row.probability.upper > 0.0)
        {
            let mut reward = ValueVector::zero();
            reward.profit = exposure.mul(row.mark_change_ticks)?;
            reward.running_risk = exposure_squared.mul(variation)?.max(Interval::point(0.0));
            reward.resources[CAPITAL_SECONDS] = rate.resources[CAPITAL_SECONDS].mul(row.elapsed_seconds)?;
            rewards.push(reward);
            point_rewards.push(point_capital.and_then(|capital| PointRowReward::of_review(self, row, lots, capital))
                .and_then(|point| point.reward(&[])));
        }
        if let Some(constraints) = constraints {
            reserve_solver_items::<Interval>(work, rewards.len())?;
            work.charge(rewards.len())?;
            let row_scores = rewards.iter().map(|reward| constraints.score(reward)).collect::<Result<Vec<_>>>()?;
            waiting.bind_waiting_review(&self.law, row_scores, &point_rewards, constraints, work)?;
        }
        waiting.bind_original_waiting_review(&self.law, rewards, &point_rewards, work)?;
        Ok(waiting)
    }

    pub(crate) fn require_source(
        &self, input: &KernelInput<'_>, operating_end_ns: u64, deadline_seconds: Interval,
    ) -> Result<()> {
        if deadline_seconds.upper != input.horizon_seconds
            || !self.law.matches_source(input.now_ns, operating_end_ns, deadline_seconds)
        {
            return Err("Unknown: inventory review reused outside its operating cut or review clock".into());
        }
        if self.mark_variation != input.mark_variation || self.money_per_lot_tick != input.money_per_lot_tick {
            return Err("Unknown: inventory review reused with different Official Mark risk inputs".into());
        }
        if self.market_parameters_sha256 != input.law.parameters_sha256
            || self.touch != input.touch || self.mark_support_ticks != input.mark_support_ticks
            || self.touch_shift_up_fraction != input.execution.touch_shift_up_fraction || !self.kernel.matches(input)
        {
            return Err("Unknown: inventory review reused with different public market inputs".into());
        }
        Ok(())
    }

    pub(crate) fn review_end_ns(&self) -> u64 {
        self.law.review_end_ns()
    }

    /// The positive-mass public rows of this review under the point
    /// conditional law (#407 K1/K3/K4), normalized, as the live price ×
    /// quantity scan reads them (#407 K7). Unknown when a row lacks its point
    /// law or point Mark law: never a midpoint.
    pub(super) fn live_point_rows(&self, work: &mut dyn SolverWork) -> Result<Vec<LivePointRow>> {
        work.charge(self.rows.len())?;
        reserve_solver_items::<LivePointRow>(work, self.rows.len())?;
        let mut rows = Vec::with_capacity(self.rows.len());
        for row in self.rows.iter().filter(|row| row.probability.upper > 0.0) {
            let point = row.point.ok_or("Unknown: live review row lacks its point law")?;
            let aggressor = match row.event {
                EventTag::AggregateTrade { aggressor } => Some(aggressor),
                _ => None,
            };
            let price = point.price
                .ok_or("Unknown: live review row lacks its conditional price response")?;
            let variance = self.mark_variation.point_variance(point.elapsed_seconds)
                .filter(|variance| variance.is_finite())
                .ok_or("Unknown: live review row lacks a point Official Mark variance")?;
            rows.push(LivePointRow {
                probability: point.probability,
                elapsed_seconds: point.elapsed_seconds,
                support_upper_seconds: row.time_support_seconds.upper,
                aggressor,
                measure: row.measure.filter(|_| aggressor.is_some()),
                touch_changed: row.touch_changed,
                price_change_ticks: price.change_ticks,
                carried_ticks: price.carried_ticks,
                mark_variance_ticks: variance,
                bid_after_ticks: row.bid_after_ticks,
                ask_after_ticks: row.ask_after_ticks,
            });
            if aggressor.is_some() && row.measure.is_none() {
                return Err("Unknown: no joint law of the service quantity and its marks".into());
            }
        }
        let total: f64 = rows.iter().map(|row| row.probability).sum();
        if !(total.is_finite() && total > 0.0) {
            return Err("Unknown: live review has no point probability mass".into());
        }
        for row in &mut rows {
            row.probability /= total;
        }
        Ok(rows)
    }

    /// (T(x), I(x)) on the service measure `measure` of a live row
    /// (`LivePointRow::measure`): P(S ≥ x) and E[d(S) + ḡ(S)e; S ≥ x] (ticks)
    /// of the service quantity S of one aggregate trade given the row's
    /// touch outcome (#407 K1/K2/K4), both from the one joint law of the
    /// quantity class, its marks and its touch transition (`PointPrices`).
    /// With a row's `carried_ticks` k they give E[ΔM̃ · 1{S ≥ x}] = I + k·T.
    /// At x ≤ 0 they are 1 and the row's mean mark.
    pub(super) fn point_service(&self, measure: usize, threshold: i64) -> Result<(f64, f64)> {
        Ok((self.service_pmf(measure)?.tail(threshold), self.impact_pmf(measure)?.tail(threshold)))
    }

    /// The service quantity law of `measure`, given its touch outcome.
    pub(super) fn service_pmf(&self, measure: usize) -> Result<&ServicePmf> {
        self.kernel.point_prices.as_ref().and_then(|prices| prices.branch_service.get(measure))
            .ok_or_else(|| "Unknown: no joint law of the service quantity and its marks for this row".into())
    }

    /// The same law weighted by the class mark d(S) + ḡ(S)e, for
    /// convolutions over the trade's quantity.
    pub(super) fn impact_pmf(&self, measure: usize) -> Result<&ServicePmf> {
        self.kernel.point_prices.as_ref().and_then(|prices| prices.branch_impact.get(measure))
            .ok_or_else(|| "Unknown: no conditional price response by quantity for this row".into())
    }

    /// M̃ at the cut: mid + Ψ(L; h), ticks.
    pub(super) fn point_reference_ticks(&self) -> Result<f64> {
        self.kernel.point_prices.as_ref().map(|prices| prices.reference_ticks)
            .ok_or_else(|| "Unknown: no conditional price response at this cut".into())
    }

    pub(super) fn market_parameters_sha256(&self) -> &str {
        &self.market_parameters_sha256
    }

    /// The point queue service law of this review (#407 K6), published with
    /// the reference so the live decision only reads it: the aggregate-trade
    /// rows that can serve a resting order, with their point probability,
    /// point time and point change of the prediction price, the review's expected
    /// point duration, every row as the queue continuation reads it, and
    /// that continuation solved here (on the Learner thread) and carried in
    /// memory only.
    ///
    /// `removal` is the released law of the queue ahead leaving without a
    /// trade, `own_lots` the largest own order (its lots never cancel),
    /// `level_lots` the others' displayed lots at the touch and
    /// `position_limits` the deepest queue position, per ask (0) and bid
    /// (1), that the continuation has to cover: the displayed depth.
    pub(crate) fn queue_service_law(
        &self, removal: &super::model::QueueRemovalLaw, own_lots: i64, level_lots: [i64; 2], position_limits: [i64; 2],
        work: &mut dyn SolverWork,
    ) -> Result<QueueServiceLaw> {
        let rows = self.live_point_rows(work)?;
        let expected_seconds = rows.iter().map(|row| row.probability * row.elapsed_seconds).sum();
        let events = rows.iter().map(|row| QueueEventRow {
            probability: row.probability,
            elapsed_seconds: row.elapsed_seconds,
            support_upper_seconds: row.support_upper_seconds,
            price_change_ticks: row.price_change_ticks,
            carried_ticks: row.carried_ticks,
            trade: row.aggressor.zip(row.measure),
            touch_changed: row.touch_changed
                || row.bid_after_ticks != self.touch.bid_ticks || row.ask_after_ticks != self.touch.ask_ticks,
        }).collect();
        let law = QueueServiceLaw {
            market_parameters_sha256: self.market_parameters_sha256.clone(),
            expected_seconds,
            rows: rows.iter().filter_map(|row| Some(QueueServiceRow {
                probability: row.probability,
                elapsed_seconds: row.elapsed_seconds,
                aggressor: row.aggressor?,
                measure: row.measure?,
                touch_changed: row.touch_changed,
                price_change_ticks: row.price_change_ticks,
                carried_ticks: row.carried_ticks,
            })).collect(),
            events,
            removal: QueueContinuationRemoval {
                // `per_lot_second` is by bid (0), ask (1).
                per_lot_rates: [removal.per_lot_second[1], removal.per_lot_second[0]],
                ahead_odds: removal.ahead_odds,
                level_lots,
                own_lots,
                position_limits,
            },
            continuation: SolvedContinuation::default(),
        };
        law.validate()?;
        self.queue_continuation(&law, work)?;
        Ok(law)
    }

    /// The queue continuation of `law` (#407 K6): the one it carries, or
    /// solved now from its rows and this review's quantity laws, which must
    /// be the law's market law, and kept with it. The solve is deterministic
    /// in those inputs. Callers: the Learner thread when it publishes the
    /// law, and the live decision on the decision worker when a law read
    /// back from the WAL or a checkpoint lacks it.
    pub(crate) fn queue_continuation(
        &self, law: &QueueServiceLaw, work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueContinuationLaw>> {
        self.queue_continuation_covering(law, law.removal.position_limits, work)
    }

    /// The queue continuation of `law` covering at least the queue positions
    /// `need` (ask, bid) the current cut needs: the one held with the law
    /// when it covers them, or solved again to the deeper of its limits and
    /// `need` and kept with the law in its place (#407 K2/K6). The table is
    /// a function of the law, so a deeper one agrees with the shallower one
    /// on every position both hold.
    pub(crate) fn queue_continuation_covering(
        &self, law: &QueueServiceLaw, need: [i64; 2], work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueContinuationLaw>> {
        let (held, attempted) = law.continuation.state();
        if let Some(solved) = held.as_ref().filter(|solved| (0..2).all(|side| solved.sides[side].covers(need[side]))) {
            return Ok(std::sync::Arc::clone(solved));
        }
        // A deeper table was already tried for this law and ended where the
        // budget did: solving it again from x = 1 would end there again.
        if let Some(solved) = held.as_ref().filter(|_| (0..2).all(|side| need[side] <= attempted[side])) {
            return Ok(std::sync::Arc::clone(solved));
        }
        if law.market_parameters_sha256 != self.market_parameters_sha256 {
            return Err("Unknown: queue service law belongs to another market law".into());
        }
        if law.events.is_empty() {
            return Err("Unknown: the published queue service law lacks the rows of its queue continuation".into());
        }
        let mut removal = law.removal;
        for side in 0..2 {
            removal.position_limits[side] = removal.position_limits[side].max(need[side])
                .max(held.as_ref().map_or(0, |solved| solved.sides[side].positions as i64));
        }
        let started = std::time::Instant::now();
        let budget = work.remaining();
        let prices = self.kernel.point_prices.as_ref()
            .ok_or("Unknown: the queue continuation has no joint law of the service quantity and its marks")?;
        // The rows carry the live measures (channel and touch outcome).
        law.continuation.attempt(removal.position_limits);
        let solved = queue_continuation(&law.events, &prices.branch_service, &prices.branch_impact, &removal, work)?;
        let charged = budget.saturating_sub(work.remaining());
        static LAST_LOG_SECONDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now_seconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs());
        if now_seconds.saturating_sub(LAST_LOG_SECONDS.load(std::sync::atomic::Ordering::Relaxed)) >= 60 {
            LAST_LOG_SECONDS.store(now_seconds, std::sync::atomic::Ordering::Relaxed);
            eprintln!("queue continuation: positions ask {} bid {}, duration {:.3} s, P(touch change) {:.6} per event, solve {:.2} ms, work {charged}",
                solved.sides[0].positions, solved.sides[1].positions, solved.duration_seconds,
                solved.touch_change_probability, started.elapsed().as_secs_f64() * 1e3);
        }
        Ok(law.continuation.install(std::sync::Arc::new(solved)))
    }

    /// The service quantity law of each live row measure
    /// (`LivePointRow::measure`), as probability mass (#407 K2/K6). Unknown
    /// without a released law.
    pub(super) fn service_pmfs(&self) -> Result<Vec<ServicePmf>> {
        self.kernel.point_prices.as_ref().map(|prices| prices.branch_service.clone())
            .ok_or_else(|| "Unknown: no joint law of the service quantity and its marks at this cut".into())
    }
}

/// The queue continuation of a resting order on each side (#407 K6, final
/// design §6/§10), solved once per published reference on the rows of its
/// point review law, so the live decision only reads it.
///
/// The rows are the law of one service event at the reference touch. A row
/// whose touch after differs from the reference touch moves the book out of
/// the law's domain: there the order is cancelled (one request, charged by
/// the reader). A same-price aggregate trade on the order's side serves the
/// queue: its quantity S, from the channel's point quantity law, first
/// consumes the queue ahead and then fills the order, a' = max(a − S, 0).
/// Every other row (the other side's trades, nothing by the review horizon)
/// leaves the order where it is, and so does a serving trade of no ordinary
/// quantity (S = 0, mass z_c of its channel). A trade row is split by its
/// touch outcome (`LivePointRow::touch_changed`): a serving trade that
/// changes the touch may fill the lot (its tail T'_c(x), with its own
/// quantity law) and ends the order otherwise; a trade on the other side
/// that changes the touch ends it like a touch shift.
///
/// Between those events the queue ahead also leaves without a trade
/// (final design §6): every external lot ahead at the released rate
/// r(n) = ωκL/(ωn + L − n) of the order's side with n ahead among the L
/// others of its level (`QueueRemovalLaw::ahead_rate`). The table does not
/// follow the lots behind a position: it takes the level as the others
/// displayed at the touch when the law was published, L = max(that, n),
/// a declared approximation that is exact at ω = 1, where r = κ. The own
/// lots ahead of lot j never cancel, so at position x its cancellable lots
/// are x − j. One table per own lot index is not affordable (positions ×
/// order lots), so the table takes n(x) = max(x − Q̄, 0) with Q̄ the largest
/// own order: exact for lot Q̄, and for lot j < Q̄ it leaves out the removal
/// of at most Q̄ − j external lots nearest to the order; it never moves a
/// lot by a removal of own lots. A removal is a single-lot jump x → x − 1
/// that competes with the review step as two exponential clocks (rates
/// n(x) r(n(x)) and 1/τ̄, τ̄ the step's mean time; an equivalent-CTMC
/// statement of the step, final design §10): with g(x) = τ̄ n(x) r(n(x))
/// the next jump is a removal with probability
/// g/(1 + g) and a review step otherwise, and either lasts τ̄/(1 + g) in
/// expectation, the rows' own times scaled by 1/(1 + g). A removal carries
/// no price change of its own: the change accrues on the review rows.
///
/// Lot j of an order whose queue ahead is a fills at the first event that
/// brings the served volume to x = a + j, and lots fill in queue order, so
/// the order's continuation decomposes over these positions x. Under the
/// policy that keeps the order until it is filled or the touch changes,
/// with π the row masses, p₀ the mass of rows that leave it where it is
/// (with mark change M₀ and time E₀ summed over them), and per serving
/// channel c its mass π_c, mark change m_c, time e_c, tail T_c(x) = P(S ≥ x)
/// and convolution (p_c ∗ f)(x) = Σ_{k<x} P(S = k) f(x − k):
/// With u = 1 − p₀ − Σ_c π_c z_c + g and R_c = T_c + p_c ∗ W + z_c W (the lot
/// fills in this trade or later):
///   W(x) u = g W(x−1) + Σ_c π_c [T_c(x) + (p_c ∗ W)(x)]                 fill probability
///   C(x) u = g C(x−1) + M₀ W(x) + Σ_c [π_c (I_c + i_c ∗ W)(x) + π_c i_c(0) W(x)
///                                       + κ_c R_c(x) + π_c (p_c ∗ C)(x)]
/// where the change of a serving row r given its quantity S is
/// d_c(S) + ḡ_c(S) e_c + k_r (`PointPrice`), κ_c = Σ_r π_r k_r, i_c is the
/// quantity law weighted by the class mark d_c(S) + ḡ_c(S) e_c and I_c its
/// tail: the filling event contributes E[change; S ≥ x]
/// and an event that leaves the lot at x − S carries E[change; S = k] into
/// the later fill, both by the trade's quantity.
///   F(x) u = g F(x−1) + [g τ̄ W(x−1) + E₀ W(x) + Σ_c e_c R_c(x)]/(1 + g) + Σ_c π_c (p_c ∗ F)(x)
///   D(x) u = g D(x−1) + Σ_r π_r τ_r + Σ_c π_c (p_c ∗ D)(x)
/// (i_c(0) is the mark mass of the class of no ordinary quantity.)
/// C is E[change of the prediction price M̃ (`PointPrice`) from the start to
/// the filling event; filled], in ticks; F is E[time of the fill; filled]; D the expected seconds the lot
/// rests (until it fills or the order is cancelled). Positions are solved
/// in increasing x until W, C and F are below binary64 precision of their
/// scale; then D is D(∞) = Σ π_r τ_r / P(touch change) to that relative
/// precision, since D(∞) − D(x) = W(x) D(∞), and every lot further back is
/// these values to within the same precision (W is nonincreasing in x).
/// With removals W falls off slowly in x (a deep lot still advances), so
/// the table also ends at the deepest position the published law has to
/// cover (`QueueContinuationRemoval::position_limits`) or where the solver
/// budget ends; it is then incomplete and has no value past its last
/// position. The law's
/// duration bounds the policy: after N events the order still rests with
/// probability (1 − P(touch change))^N ≤ ε (binary64), and no event lasts
/// longer than its row's time support.
fn queue_continuation(
    rows: &[QueueEventRow], pmfs: &[ServicePmf], impacts: &[ServicePmf], removal: &QueueContinuationRemoval,
    work: &mut dyn SolverWork,
) -> Result<QueueContinuationLaw> {
    if impacts.len() != pmfs.len() {
        return Err("queue continuation price marks do not match the service quantity laws".into());
    }
    removal.validate()?;
    work.charge(rows.len().saturating_mul(3))?;
    let terminal: f64 = rows.iter().filter(|row| row.touch_changed).map(|row| row.probability).sum();
    if !(terminal.is_finite() && terminal > 0.0) {
        return Err("Unknown: the queue service law has no touch change that ends a resting order".into());
    }
    let resting_seconds: f64 = rows.iter().map(|row| row.probability * row.elapsed_seconds).sum();
    let longest_event = rows.iter().map(|row| row.support_upper_seconds).fold(0.0, f64::max);
    let beyond_rest = resting_seconds / terminal;
    let events = if terminal >= 1.0 { 1.0 } else { (f64::EPSILON.ln() / (-terminal).ln_1p()).ceil().max(1.0) };
    let mut longest_fill = 0.0_f64;
    let mut sides = Vec::with_capacity(2);
    for side in [-1_i8, 1] {
        // (measure, mass, mass × k, mass × time) of the serving rows that
        // leave the touch as it is, and of those that change it: the lot
        // may fill in such a trade, and the order ends after it.
        let mut channels: Vec<(usize, f64, f64, f64)> = Vec::new();
        let mut ending: Vec<(usize, f64, f64, f64)> = Vec::new();
        let (mut idle_mark, mut idle_seconds) = (0.0, 0.0);
        for row in rows {
            match row.trade {
                Some((aggressor, channel)) if aggressor == -side => {
                    if channel >= pmfs.len() {
                        return Err("queue service channel outside the market law".into());
                    }
                    let list = if row.touch_changed { &mut ending } else { &mut channels };
                    match list.iter_mut().find(|entry| entry.0 == channel) {
                        Some(entry) => {
                            entry.1 += row.probability;
                            entry.2 += row.probability * row.carried_ticks;
                            entry.3 += row.probability * row.elapsed_seconds;
                        }
                        None => list.push((channel, row.probability,
                            row.probability * row.carried_ticks, row.probability * row.elapsed_seconds)),
                    }
                }
                _ if row.touch_changed => {}
                _ => {
                    idle_mark += row.probability * row.price_change_ticks;
                    idle_seconds += row.probability * row.elapsed_seconds;
                }
            }
        }
        // 1 − p₀: the touch changes (with a trade or without) or the
        // order's side is served.
        let stay = terminal + channels.iter().map(|entry| entry.1).sum::<f64>();
        let mut series: Vec<[Series; 4]> = channels.iter().map(|&(channel, ..)| {
            let ratio = pmfs[channel].ratio();
            [Series::new(ratio, 0.0), Series::new(ratio, 0.0), Series::new(ratio, 0.0), Series::new(ratio, beyond_rest)]
        }).collect();
        let per_position = channels.iter().map(|&(channel, ..)| pmfs[channel].work()).sum::<usize>()
            .saturating_mul(5).saturating_add(ending.len().saturating_mul(2)).saturating_add(4);
        let (mut mark_scale, mut time_scale) = (0.0_f64, 0.0_f64);
        let side_index = usize::from(side > 0);
        let removal_rate = removal.per_lot_rates[side_index];
        let (odds, level) = (removal.ahead_odds, removal.level_lots[side_index]);
        let position_limit = removal.position_limits[side_index].max(1);
        // (W, C, F, D) at the position before.
        let mut before = (0.0, 0.0, 0.0, 0.0);
        let complete;
        let mut x: i64 = 0;
        loop {
            x = x.checked_add(1).ok_or("queue continuation position overflow")?;
            work.charge(per_position)?;
            reserve_solver_items::<f64>(work, series.len().saturating_mul(12))?;
            let (mut fill, mut mark, mut row_seconds, mut seconds, mut rest) = (0.0, 0.0, 0.0, 0.0, resting_seconds);
            // A serving trade of no ordinary quantity leaves the lot at x:
            // its mass, and the mark and time it carries into the later fill.
            let (mut empty, mut empty_mark, mut empty_seconds) = (0.0, 0.0, 0.0);
            for (&(channel, mass, mass_carried, mass_seconds), [w, c, f, d]) in channels.iter().zip(&series) {
                let pmf = &pmfs[channel];
                let impact = &impacts[channel];
                let reached = pmf.tail(x) + pmf.convolve(w, x, x - 1)?;
                fill += mass * reached;
                mark += mass * (impact.tail(x) + impact.convolve(w, x, x - 1)?)
                    + mass_carried * reached + mass * pmf.convolve(c, x, x - 1)?;
                row_seconds += mass_seconds * reached;
                seconds += mass * pmf.convolve(f, x, x - 1)?;
                rest += mass * pmf.convolve(d, x, x - 1)?;
                empty += mass * pmf.zero();
                empty_mark += mass * impact.zero() + mass_carried * pmf.zero();
                empty_seconds += mass_seconds * pmf.zero();
            }
            for &(channel, mass, mass_carried, mass_seconds) in &ending {
                let reached = pmfs[channel].tail(x);
                fill += mass * reached;
                mark += mass * impacts[channel].tail(x) + mass_carried * reached;
                row_seconds += mass_seconds * reached;
            }
            // g(x) = τ̄ n r(n), n = max(x − Q̄, 0) the external lots ahead,
            // r(n) = ωκL/(ωn + L − n) the rate of each with L = max(level, n)
            // others at the level (`QueueRemovalLaw::ahead_rate`): zero at
            // x = 1, where nothing is before.
            let ahead = (x - removal.own_lots).max(0) as f64;
            let others = (level as f64).max(ahead);
            let removals = if ahead > 0.0 {
                resting_seconds * ahead * removal_rate * odds * others / (odds * ahead + others - ahead)
            } else {
                0.0
            };
            let leave = stay - empty + removals;
            let fill = ((fill + removals * before.0) / leave).clamp(0.0, 1.0);
            let mark = ((idle_mark + empty_mark) * fill + mark + removals * before.1) / leave;
            let seconds = ((removals * resting_seconds * before.0 + (idle_seconds + empty_seconds) * fill + row_seconds)
                / (1.0 + removals) + seconds + removals * before.2) / leave;
            let rest = (rest + removals * before.3) / leave;
            if ![fill, mark, seconds, rest].iter().all(|value| value.is_finite()) {
                return Err("Unknown: queue continuation is not finite".into());
            }
            for [w, c, f, d] in &mut series {
                w.push(fill);
                c.push(mark);
                f.push(seconds);
                d.push(rest);
            }
            mark_scale = mark_scale.max(mark.abs());
            time_scale = time_scale.max(seconds);
            if fill > 0.0 {
                longest_fill = longest_fill.max(seconds / fill);
            }
            // D(∞) − D(x) = W(x) D(∞): the time a filled lot no longer rests
            // is the stationary time to the touch change, so once W is below
            // precision D is D(∞) to the same relative precision.
            before = (fill, mark, seconds, rest);
            if fill <= f64::EPSILON && mark.abs() <= f64::EPSILON * mark_scale && seconds <= f64::EPSILON * time_scale {
                complete = true;
                break;
            }
            // With removals the table ends where the published law has to
            // reach, or where the solver budget does: a shorter table is
            // incomplete past its last position, not a failed publication.
            if removal_rate > 0.0 && (x >= position_limit || work.remaining() < per_position.saturating_mul(2)) {
                complete = false;
                break;
            }
        }
        let positions = usize::try_from(x).map_err(|_| "queue continuation position overflow")?;
        // Held with the snapshot: release the growth slack.
        for series in series.iter_mut().flatten() {
            series.shrink();
        }
        sides.push(QueueContinuation {
            channels: channels.iter().map(|entry| entry.0).zip(series).collect(),
            positions,
            complete,
            rest_seconds_beyond: beyond_rest,
        });
    }
    let [ask, bid]: [QueueContinuation; 2] = sides.try_into().map_err(|_| "queue continuation lost a side")?;
    let duration_seconds = (events * longest_event).max(longest_fill);
    if !(duration_seconds.is_finite() && duration_seconds > 0.0 && beyond_rest.is_finite()) {
        return Err("Unknown: queue continuation duration is not finite".into());
    }
    Ok(QueueContinuationLaw { sides: [ask, bid], duration_seconds, touch_change_probability: terminal })
}

/// A measure on the service quantity S ≥ 0 of one aggregate trade, in lots
/// (#407 K1/K2/K6): the probability mass of S, or that mass weighted by a
/// mark that is constant on each quantity class. Uniform within each bin,
/// geometric past the tail start, and a point mass at S = 0 (a trade of no
/// ordinary quantity serves no queue).
#[derive(Debug, Clone)]
pub(super) struct ServicePmf {
    /// The measure of S = 0.
    zero: f64,
    /// (lower, upper, mass of each lot) of each bin.
    bins: Vec<(i64, i64, f64)>,
    /// (start, mass at start, ratio) of the geometric tail.
    tail: Option<(i64, f64, f64)>,
}

impl ServicePmf {
    /// The ratio of the geometric tail; a `Series` convolved with this law
    /// carries its geometric running sums at this ratio.
    pub(super) fn ratio(&self) -> f64 {
        self.tail.map_or(0.0, |(_, _, ratio)| ratio)
    }

    /// Work of one `convolve`.
    pub(super) fn work(&self) -> usize {
        self.bins.len().saturating_add(1)
    }

    /// The same support with every lot's mass multiplied by the weight of
    /// its mark category (`weight` of the bin's lower bound, of the tail's
    /// start): the measure P(S = k)·w(k) of a mark w that is constant on
    /// each category. Its tail and convolutions are E[w(S); ·].
    fn weighted(&self, weight: impl Fn(i64) -> f64) -> Self {
        Self {
            zero: self.zero * weight(0),
            bins: self.bins.iter().map(|&(lower, upper, mass)| (lower, upper, mass * weight(lower))).collect(),
            tail: self.tail.map(|(start, mass, ratio)| (start, mass * weight(start), ratio)),
        }
    }

    pub(super) fn zero(&self) -> f64 {
        self.zero
    }

    /// The service quantity law of one channel from the joint class law of
    /// the published response (`joint::response::ClassKey`): each class
    /// has its probability under the conditional class law at the cut
    /// (`PriceResponse::class_probabilities`, in `classes` order); a quantity
    /// bin spreads it evenly over its lots, the tail class is geometric
    /// with the success probability its mean quantity gives (the maximum
    /// likelihood of a geometric law from `tail_start`), and the class of
    /// no ordinary quantity is the mass at zero. None when a class is not a
    /// category of `marks`.
    fn joint(
        marks: &crate::joint::hawkes::MarkLaw, classes: &[crate::joint::response::QuantityImpact], probabilities: &[f64],
    ) -> Option<Self> {
        if probabilities.len() != classes.len() {
            return None;
        }
        let mut law = Self { zero: 0.0, bins: Vec::new(), tail: None };
        for (class, &mass) in classes.iter().zip(probabilities) {
            if class.lower_lots == 0 {
                law.zero = mass;
            } else if class.lower_lots == marks.tail_start && marks.tail_offset == 0 {
                let excess = (class.mean_lots - marks.tail_start as f64).max(0.0);
                let success = 1.0 / (1.0 + excess);
                law.tail = Some((marks.tail_start, mass * success, 1.0 - success));
            } else {
                let bin = marks.bins.iter().find(|bin| bin.offset == 0 && bin.lower == class.lower_lots)?;
                law.bins.push((bin.lower, bin.upper, mass / (i128::from(bin.upper) - i128::from(bin.lower) + 1) as f64));
            }
        }
        Some(law)
    }

    /// E[m([A + k, ∞))] for k = 0..=lots over the exact queue law of A: the
    /// tail of this measure at every lot of an order behind A. Each k costs
    /// one term per bin, from the queue law's prefix sums, and one geometric
    /// suffix sum H(j) = Σ_{y ≥ j} P(A = y) r^{y − j} shared by every k.
    pub(super) fn expected_tails(&self, queue: &QueueLaw, lots: usize) -> Vec<f64> {
        // H at each atom, from the deepest one up.
        let ratio = self.ratio();
        let mut suffix = vec![0.0; queue.lots.len() + 1];
        for index in (0..queue.lots.len()).rev() {
            let next = if index + 1 < queue.lots.len() {
                ratio.powf((queue.lots[index + 1] - queue.lots[index]) as f64) * suffix[index + 1]
            } else {
                0.0
            };
            suffix[index] = queue.mass[index] + next;
        }
        let geometric_from = |j: i64| -> f64 {
            let index = queue.lots.partition_point(|&lots| lots < j);
            match queue.lots.get(index) {
                Some(&first) => ratio.powf((first - j) as f64) * suffix[index],
                None => 0.0,
            }
        };
        (0..=lots as i64).map(|k| {
            let mut total = self.zero * queue.up_to(-k).0;
            for &(lower, upper, mass) in &self.bins {
                let (full, _) = queue.up_to(lower - k);
                let (within, within_lots) = queue.up_to(upper - k);
                let (base, base_lots) = queue.up_to(lower - k);
                total += mass * ((upper - lower + 1) as f64 * full
                    + (upper + 1 - k) as f64 * (within - base) - (within_lots - base_lots));
            }
            if let Some((start, mass, ratio)) = self.tail {
                let scale = mass / (1.0 - ratio);
                total += scale * (queue.up_to(start - k - 1).0 + geometric_from(start - k));
            }
            total
        }).collect()
    }

    /// Σ_{k ≥ x} of the measure; the whole of it, zero included, at x ≤ 0.
    pub(super) fn tail(&self, x: i64) -> f64 {
        let mut total = if x <= 0 { self.zero } else { 0.0 };
        for &(lower, upper, mass) in &self.bins {
            let first = x.max(lower);
            if first <= upper {
                total += mass * (i128::from(upper) - i128::from(first) + 1) as f64;
            }
        }
        if let Some((start, mass, ratio)) = self.tail {
            let exponent = x.saturating_sub(start).max(0);
            total += mass * ratio.powf(exponent as f64) / (1.0 - ratio);
        }
        total
    }

    /// Σ_{k=1}^{min(x−1, last)} P(S = k) f(x − k): each bin from the prefix
    /// sums of f, the geometric tail from its geometric running sums.
    pub(super) fn convolve(&self, f: &Series, x: i64, last: i64) -> Result<f64> {
        if f.ratio != self.ratio() {
            return Err("queue series does not carry the quantity law's geometric ratio".into());
        }
        let last = last.min(x.saturating_sub(1));
        if last < 1 {
            return Ok(0.0);
        }
        let mut total = 0.0;
        for &(lower, upper, mass) in &self.bins {
            let high = upper.min(last);
            if lower <= high {
                total += mass * f.range(x - high, x - lower);
            }
        }
        if let Some((start, mass, _)) = self.tail.filter(|&(start, ..)| start <= last) {
            // Σ_{k=start}^{last} mass r^{k−start} f(x − k) = mass Σ_{i=x−last}^{x−start} r^{x−start−i} f(i).
            total += mass * f.geometric_range(x - last, x - start);
        }
        Ok(total)
    }
}

/// A function on queue positions x = 1, 2, … held up to its last entry and
/// constant (`beyond`) past it, with its prefix sums and its geometric
/// running sums G(y) = Σ_{i≤y} r^{y−i} f(i), so a convolution with a
/// `ServicePmf` of ratio r costs one term per bin.
#[derive(Debug, Clone)]
pub(super) struct Series {
    ratio: f64,
    beyond: f64,
    values: Vec<f64>,
    prefix: Vec<f64>,
    geometric: Vec<f64>,
}

impl Series {
    pub(super) fn new(ratio: f64, beyond: f64) -> Self {
        Self { ratio, beyond, values: Vec::new(), prefix: vec![0.0], geometric: vec![0.0] }
    }

    pub(super) fn push(&mut self, value: f64) {
        let last = self.values.len();
        self.prefix.push(self.prefix[last] + value);
        self.geometric.push(self.ratio * self.geometric[last] + value);
        self.values.push(value);
    }

    pub(super) fn len(&self) -> i64 {
        self.values.len() as i64
    }

    pub(super) fn shrink(&mut self) {
        self.values.shrink_to_fit();
        self.prefix.shrink_to_fit();
        self.geometric.shrink_to_fit();
    }

    /// f(x): the held entry, `beyond` past the last one.
    pub(super) fn value(&self, x: i64) -> f64 {
        match usize::try_from(x - 1).ok().and_then(|index| self.values.get(index)) {
            Some(&value) => value,
            None if x >= 1 => self.beyond,
            None => 0.0,
        }
    }

    fn prefix_at(&self, y: i64) -> f64 {
        let held = self.len();
        if y <= 0 {
            0.0
        } else if y <= held {
            self.prefix[y as usize]
        } else {
            self.prefix[held as usize] + self.beyond * (y - held) as f64
        }
    }

    fn geometric_at(&self, y: i64) -> f64 {
        let held = self.len();
        if y <= 0 {
            0.0
        } else if y <= held {
            self.geometric[y as usize]
        } else {
            let decay = self.ratio.powf((y - held) as f64);
            let constant = if self.ratio < 1.0 { (1.0 - decay) / (1.0 - self.ratio) } else { (y - held) as f64 };
            decay * self.geometric[held as usize] + self.beyond * constant
        }
    }

    /// Σ_{i=a}^{b} f(i), a ≥ 1.
    fn range(&self, a: i64, b: i64) -> f64 {
        let a = a.max(1);
        if b < a { 0.0 } else { self.prefix_at(b) - self.prefix_at(a - 1) }
    }

    /// Σ_{i=a}^{b} r^{b−i} f(i), a ≥ 1.
    fn geometric_range(&self, a: i64, b: i64) -> f64 {
        let a = a.max(1);
        if b < a {
            return 0.0;
        }
        self.geometric_at(b) - self.ratio.powf((b - a + 1) as f64) * self.geometric_at(a - 1)
    }
}

/// One public review row under the point conditional law, as the live
/// price × quantity scan reads it (#407 K7). Probabilities are normalized
/// over the review's positive-mass rows.
#[derive(Debug, Clone, Copy)]
pub(super) struct LivePointRow {
    pub probability: f64,
    pub elapsed_seconds: f64,
    pub support_upper_seconds: f64,
    /// The aggressor of a same-price aggregate trade row.
    pub aggressor: Option<i8>,
    /// The service measure of a trade row: 2·channel + 1 when the touch
    /// changed with the trade, 2·channel when it did not
    /// (`InventoryReview::point_service`).
    pub measure: Option<usize>,
    /// The touch changed with the row's trade: an order resting through it
    /// is cancelled after it (final design §6, the queue continuation).
    pub touch_changed: bool,
    /// `PointPrice::change_ticks` and `PointPrice::carried_ticks`.
    pub price_change_ticks: f64,
    pub carried_ticks: f64,
    /// Point Official Mark variance over the row, ticks².
    pub mark_variance_ticks: f64,
    pub bid_after_ticks: i64,
    pub ask_after_ticks: i64,
}

/// The point queue service law of the published reference review (#407
/// K6): what the following service events do to a resting order that is
/// at or inside its own side's touch. The live decision values the
/// unfilled remainder of an order with it (`select.rs`, the queue value U):
/// a resting remainder by the queue continuation (`queue_continuation`),
/// kept until it fills or the touch changes, or cancelled at once when
/// that is worth more; an order whose Cancel is in flight and the old
/// generation of an in-flight Amend
/// through one more review of the serving rows at its command survival.
/// Each serving row's fill of lot k is P(S ≥ A + k) of the row's service
/// quantity law, in expectation over the queue ahead A.
///
/// The continuation is a function of `events` and the quantity laws of the
/// market law `market_parameters_sha256`, both published, so it is never
/// serialized: the reference solves it where it builds the law (the
/// Learner thread) and carries it in memory with the snapshot; a law read
/// back from the WAL or a checkpoint solves it again, deterministically,
/// on the decision worker (`InventoryReview::queue_continuation`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueServiceLaw {
    /// The market law whose quantity laws serve the rows.
    pub market_parameters_sha256: String,
    /// Point expected duration of the whole review, seconds.
    pub expected_seconds: f64,
    pub rows: Vec<QueueServiceRow>,
    /// Every positive-mass row of the review, as the queue continuation
    /// reads it.
    pub events: Vec<QueueEventRow>,
    /// How the queue ahead leaves without a trade in the continuation.
    pub removal: QueueContinuationRemoval,
    #[serde(skip)]
    pub continuation: SolvedContinuation,
}

/// The removal inputs of a queue continuation (`queue_continuation`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueContinuationRemoval {
    /// κ: removals per displayed lot and second at the best ask (0) and
    /// bid (1), 1/s (`QueueRemovalLaw::per_lot_second`).
    pub per_lot_rates: [f64; 2],
    /// ω (`QueueRemovalLaw::ahead_odds`).
    pub ahead_odds: f64,
    /// Others' displayed lots at the best ask (0) and bid (1) when the law
    /// was published: the level a position's lots ahead leave from.
    pub level_lots: [i64; 2],
    /// The largest own order, lots: the Q̄ of the continuation.
    pub own_lots: i64,
    /// The deepest queue position the table has to cover on each side.
    pub position_limits: [i64; 2],
}

impl QueueContinuationRemoval {
    fn validate(&self) -> Result<()> {
        if self.per_lot_rates.iter().any(|rate| !(rate.is_finite() && *rate >= 0.0))
            || !(self.ahead_odds.is_finite() && self.ahead_odds > 0.0)
            || self.level_lots.iter().any(|lots| *lots < 0)
            || self.own_lots < 1 || self.position_limits.iter().any(|limit| *limit < 0)
        {
            return Err("invalid queue continuation removal".into());
        }
        Ok(())
    }
}

/// One row of the review as the queue continuation reads it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueEventRow {
    /// Point probability, normalized over the review's rows.
    pub probability: f64,
    pub elapsed_seconds: f64,
    /// Upper end of the row's time support, seconds.
    pub support_upper_seconds: f64,
    /// `PointPrice::change_ticks` and `carried_ticks` of the row.
    pub price_change_ticks: f64,
    pub carried_ticks: f64,
    /// (aggressor, service measure) of a same-price aggregate trade row.
    #[serde(deserialize_with = "Option::deserialize")]
    pub trade: Option<(i8, usize)>,
    /// The touch after the row differs from the reference touch.
    pub touch_changed: bool,
}

/// The queue continuation solved on a `QueueServiceLaw`, held in memory
/// only. It is derived from the law's serialized fields, so two laws equal
/// in those fields are equal: it takes no part in equality, serialization
/// or fingerprints.
#[derive(Clone, Default)]
pub struct SolvedContinuation(std::sync::Arc<std::sync::Mutex<(Option<std::sync::Arc<QueueContinuationLaw>>, [i64; 2])>>);

impl SolvedContinuation {
    pub(super) fn get(&self) -> Option<std::sync::Arc<QueueContinuationLaw>> {
        self.0.lock().ok()?.0.clone()
    }

    /// The table held and the deepest position limits a solve was started
    /// with (ask, bid).
    fn state(&self) -> (Option<std::sync::Arc<QueueContinuationLaw>>, [i64; 2]) {
        self.0.lock().map_or((None, [0, 0]), |held| held.clone())
    }

    fn attempt(&self, limits: [i64; 2]) {
        if let Ok(mut held) = self.0.lock() {
            for side in 0..2 {
                held.1[side] = held.1[side].max(limits[side]);
            }
        }
    }

    /// Keep the deepest solution: every solution of one law agrees on the
    /// positions both hold.
    pub(super) fn install(&self, law: std::sync::Arc<QueueContinuationLaw>) -> std::sync::Arc<QueueContinuationLaw> {
        let Ok(mut held) = self.0.lock() else { return law };
        let deeper = held.0.as_ref().is_none_or(|current| (0..2).all(|side| {
            law.sides[side].complete || law.sides[side].positions >= current.sides[side].positions
        }));
        if deeper {
            held.0 = Some(std::sync::Arc::clone(&law));
        }
        held.0.clone().unwrap_or(law)
    }
}

impl PartialEq for SolvedContinuation {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for SolvedContinuation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.get() {
            Some(law) => write!(formatter, "SolvedContinuation({}, {} positions)",
                law.sides[0].positions, law.sides[1].positions),
            None => formatter.write_str("SolvedContinuation(absent)"),
        }
    }
}

/// The queue continuation of a resting order on each side
/// (`queue_continuation`): per queue position x = a + j of its lot j.
#[derive(Debug)]
pub struct QueueContinuationLaw {
    /// Index 0: an ask (served by buy aggressors); 1: a bid.
    pub(super) sides: [QueueContinuation; 2],
    /// Bound on the policy's length from its start, seconds: it covers every
    /// conditional mean fill time and, but for binary64 precision, the
    /// time at which the order is cancelled.
    pub duration_seconds: f64,
    /// Point probability that one service event changes the touch.
    pub touch_change_probability: f64,
}

/// One side of a `QueueContinuationLaw`: (W, C, F, D) at positions
/// x = 1..=`positions` as `Series` carrying the geometric ratio of each
/// channel that serves the side, so a convolution with that channel's
/// quantity law costs one term per bin. Past the last position W, C and F
/// are 0 and D is `rest_seconds_beyond`, to binary64 precision.
#[derive(Debug)]
pub(super) struct QueueContinuation {
    channels: Vec<(usize, [Series; 4])>,
    pub(super) positions: usize,
    /// The table ended below binary64 precision; otherwise it ended at its
    /// position limit or budget and has no value past `positions`.
    complete: bool,
    rest_seconds_beyond: f64,
}

impl QueueContinuation {
    /// Whether the table holds position x.
    pub(super) fn covers(&self, x: i64) -> bool {
        self.complete || usize::try_from(x).is_ok_and(|x| x <= self.positions)
    }


    /// (W, C, F, D) at position x ≥ 1: W the probability that the lot
    /// fills, C E[Official Mark change from the start to its fill; filled]
    /// in ticks, F E[seconds to its fill; filled], D its expected resting
    /// seconds. Past the solved positions, the below-precision limit.
    pub(super) fn at(&self, x: i64) -> (f64, f64, f64, f64) {
        match self.channels.first() {
            Some((_, [w, c, f, d])) => (w.value(x), c.value(x), f.value(x), d.value(x)),
            None => (0.0, 0.0, 0.0, self.rest_seconds_beyond),
        }
    }

    /// The table's series at the geometric ratio of `channel`.
    pub(super) fn series(&self, channel: usize) -> Option<&[Series; 4]> {
        self.channels.iter().find(|(serving, _)| *serving == channel).map(|(_, series)| series)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueServiceRow {
    /// Point probability of the row in its review.
    pub probability: f64,
    pub elapsed_seconds: f64,
    /// The trade's aggressor: it serves resting orders of side −aggressor.
    pub aggressor: i8,
    /// The service measure (`LivePointRow::measure`).
    pub measure: usize,
    /// The touch changed with the trade.
    pub touch_changed: bool,
    /// `PointPrice::change_ticks` and `carried_ticks` of the row.
    pub price_change_ticks: f64,
    pub carried_ticks: f64,
}

impl QueueServiceLaw {
    pub fn validate(&self) -> Result<()> {
        let mass: f64 = self.rows.iter().map(|row| row.probability).sum();
        let event_mass: f64 = self.events.iter().map(|row| row.probability).sum();
        if !super::model::is_sha256(&self.market_parameters_sha256)
            || !(self.expected_seconds.is_finite() && self.expected_seconds > 0.0)
            || self.removal.validate().is_err()
            || !(mass <= 1.0 + self.rows.len() as f64 * f64::EPSILON)
            || self.rows.iter().any(|row| !matches!(row.aggressor, -1 | 1)
                || !(row.probability.is_finite() && row.probability >= 0.0)
                || !(row.elapsed_seconds.is_finite() && row.elapsed_seconds >= 0.0)
                || !row.price_change_ticks.is_finite() || !row.carried_ticks.is_finite())
            || !(event_mass <= 1.0 + self.events.len() as f64 * f64::EPSILON)
            || self.events.iter().any(|row| row.trade.is_some_and(|(aggressor, _)| !matches!(aggressor, -1 | 1))
                || !(row.probability.is_finite() && row.probability >= 0.0)
                || !(row.elapsed_seconds.is_finite() && row.elapsed_seconds >= 0.0)
                || !(row.support_upper_seconds.is_finite() && row.support_upper_seconds >= row.elapsed_seconds)
                || !row.price_change_ticks.is_finite() || !row.carried_ticks.is_finite())
        {
            return Err("invalid queue service law".into());
        }
        Ok(())
    }
}

fn hull_values(values: &[ValueVector]) -> Result<ValueVector> {
    let mut iter = values.iter();
    let first = iter.next().ok_or("resting row has no successor")?.clone();
    iter.try_fold(first, |hull, value| hull.hull(value))
}

/// Upper bound on margin for the orders and inventory exposed in a review.
pub(crate) fn gross_capital_money(
    contract: &crate::contracts::Contract, mark_support: Interval, quoted_price: i64, gross_lots: u64,
) -> Result<f64> {
    let units = contract.units();
    // The support encloses the exact Mark in ticks; its upper bound rounded
    // up to a tick bounds the margin price.
    let mark_ticks = mark_support.upper.ceil() as i128;
    let price_ticks = mark_ticks.max(i128::from(quoted_price));
    let price_atoms = price_ticks.checked_mul(i128::from(units.tick))
        .and_then(|price| i64::try_from(price).ok()).ok_or("capital price overflow")?;
    let quantity_atoms = i64::try_from(i128::from(gross_lots) * i128::from(units.lot))
        .map_err(|_| "capital quantity overflow")?;
    let margin = contract.required_margin(contract.notional(price_atoms, quantity_atoms)?)?;
    let scale = 10_i128.checked_pow(u32::from(contract.money_decimals))
        .ok_or("capital money scale overflow")?;
    Ok(Interval::from_integer(margin).div_positive(Interval::from_integer(scale))?.upper)
}

fn mix_command_forecast(
    branches: &[(Interval, [Interval; 3])], scratch: &mut MixtureScratch,
    work: &mut dyn SolverWork,
) -> Result<[Interval; 3]> {
    let count = branches.len();
    let levels = usize::BITS - count.saturating_sub(1).leading_zeros();
    let units = count.saturating_mul(2 * levels as usize + 10)
        .saturating_mul(3);
    work.charge(units)?;
    // Each column reuses the same endpoint and suffix buffers. Vec growth can
    // reserve up to twice the required length when a larger mixture arrives.
    let capacity = count.saturating_mul(2);
    reserve_solver_buffers(work, &[
        (capacity, std::mem::size_of::<(Interval, f64)>()),
        (capacity, std::mem::size_of::<f64>()),
    ])?;
    let moment = |index: usize, scratch: &mut MixtureScratch| {
        scratch.interval(branches.iter().map(|(mass, moments)| (*mass, moments[index])))
    };
    Ok([moment(0, scratch)?, moment(1, scratch)?, moment(2, scratch)?])
}

fn command_fill_moments(minimum: i64, maximum: i64) -> Result<[Interval; 3]> {
    let probability = Interval::new(f64::from(u8::from(minimum > 0)), f64::from(u8::from(maximum > 0)))?;
    let lots = Interval::from_integer(i128::from(minimum)).hull(Interval::from_integer(i128::from(maximum)));
    Ok([probability, lots, lots.mul(lots)?])
}

struct CommandForecastBranch {
    probability: Interval,
    minimum: i64,
    maximum: i64,
}

#[derive(Default)]
pub(super) struct CommandForecast {
    rows: Vec<(Interval, usize)>,
    branches: Vec<CommandForecastBranch>,
}

impl CommandForecast {
    pub(super) fn evaluate(&self, work: &mut dyn SolverWork) -> Result<Option<FillMoments>> {
        if self.rows.is_empty() {
            return Ok(None);
        }
        reserve_solver_items::<(Interval, [Interval; 3])>(work, self.rows.len())?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(self.rows.len()).map_err(|_| "command forecast row allocation failed")?;
        let mut outcomes = Vec::new();
        let mut scratch = MixtureScratch::default();
        let mut start = 0;
        for &(probability, end) in &self.rows {
            let branches = &self.branches[start..end];
            work.charge(branches.len())?;
            if outcomes.capacity() < branches.len() {
                reserve_solver_items::<(Interval, [Interval; 3])>(work, branches.len())?;
                outcomes.try_reserve_exact(branches.len()).map_err(|_| "command forecast outcome allocation failed")?;
            }
            for branch in branches {
                outcomes.push((branch.probability, command_fill_moments(branch.minimum, branch.maximum)?));
            }
            rows.push((probability, mix_command_forecast(&outcomes, &mut scratch, work)?));
            outcomes.clear();
            start = end;
        }
        let [probability, lots, lots_squared] = mix_command_forecast(&rows, &mut scratch, work)?;
        Ok(Some(FillMoments { probability, lots, lots_squared }))
    }

    fn reserve_row(&mut self, additional: usize, work: &mut dyn SolverWork) -> Result<()> {
        let needed = self.branches.len().saturating_add(additional);
        if needed > self.branches.capacity() {
            let capacity = needed.checked_next_power_of_two().ok_or("command forecast capacity overflow")?;
            reserve_solver_items::<CommandForecastBranch>(work, capacity)?;
            self.branches.try_reserve_exact(capacity - self.branches.len())
                .map_err(|_| "command forecast branch allocation failed")?;
        }
        Ok(())
    }
}

/// Build a common public-review cycle for one passive command and the
/// other executable orders. The optional forecast measures the command's
/// target order only, including both generations of an amendment.
/// The structural command law for one review row, without private command
/// cells. The row is one public event. A same-price aggregate on an order's
/// side reaches it only at or inside the external touch; its settled fill of
/// k lots has probability at most τ_k = P(S ≥ A + k) over the queue ahead A,
/// with the visible queue served by every same-price aggressor lot. One
/// aggregate has one aggressor and one price, so in this event at most one
/// order generation fills. The fill-conditional Mark direction is not
/// identified, so each direction keeps that whole bound.
///
/// The measured confirmation law bounds below the probability that the
/// command is effective at the venue by the row's earliest event time:
/// - Post: rejected with at most the pooled rejection share; the rest rests.
/// - Cancel: terminal by then with at least that probability, when the order
///   can no longer fill; otherwise it still rests and can fill.
/// - Amend: the old generation can fill only while the amendment is in
///   flight; the new generation fills at its price from the back of that
///   level (the venue requeues every modified order), and the venue may
///   terminate the order instead of amending it.
#[allow(clippy::too_many_arguments)]
fn structural_command_cell(
    quantity_laws: &[AggregateQuantityLaw], row: &StepRow,
    touch: &Touch, operation: super::model::CommandOperation, order: &KernelOrder,
    requested: Option<&KernelOrder>, rejection: Interval,
    latency: Option<&super::model::ConfirmationLatencyLaw>, maker_fee_millibp: i64, fee_rounding_scale: u8,
) -> Result<super::model::CommandEffectCell> {
    use super::model::{CommandEffectCell, CommandFillOutcome, CommandFillShape, CommandOperation};
    let effective_lower = latency.map_or(0.0, |law| {
        law.confirmed_by(operation, row.time_support_seconds.lower).lower
    });
    let still_live = Interval::point(1.0).sub(Interval::point(effective_lower))?.probability()?.upper;
    let mut settled_fills = Vec::new();
    // Upper bound on P(any fill in this event), summed over generations.
    let mut any_fill = Interval::point(0.0);
    let mut fills = |target: &KernelOrder, ahead: Interval, live_upper: f64, amended_generation: bool| -> Result<()> {
        let at_touch = if target.side > 0 { target.price_ticks >= touch.bid_ticks } else { target.price_ticks <= touch.ask_ticks };
        let channel = match (row.event, row.aggregate_channel) {
            (EventTag::AggregateTrade { aggressor }, Some(channel))
                if i64::from(aggressor) == -i64::from(target.side) && at_touch => channel,
            _ => return Ok(()),
        };
        let quantities = quantity_laws.get(channel).ok_or("structural command channel outside the market law")?;
        let service = ServiceTailKey::new(channel, ahead, Interval::point(1.0));
        for lots in 1..=target.remaining_lots {
            let tail = structural_service_tail(quantities, service, lots)?
                .clamp(0.0, quantities.tail(lots)?.upper)
                .map_err(|_| "Unknown: structural service contradicts physical quantity support")?;
            // The fill and the order still resting are events of the same
            // row with no established independence: their joint probability
            // is at most the smaller of the two (Fréchet), not the product.
            let upper = tail.upper.min(live_upper).clamp(0.0, 1.0);
            if lots == 1 { any_fill = any_fill.add(Interval::point(upper))?; }
            if upper <= 0.0 { break; }
            settled_fills.push(CommandFillOutcome {
                shape: CommandFillShape {
                    lots, terminal: lots == target.remaining_lots, amended_generation,
                    prior_generation_lots: None,
                },
                probability: Interval::new(0.0, upper)?,
                maker_fee_millibp, fee_rounding_scale,
            });
        }
        Ok(())
    };
    match operation {
        CommandOperation::Post => {
            let target = requested.ok_or("structural Post lacks its requested order")?;
            fills(target, target.ahead_lots, 1.0, false)?;
        }
        CommandOperation::Cancel => fills(order, order.ahead_lots, still_live, false)?,
        CommandOperation::Amend => {
            let new = requested.ok_or("structural Amend lacks its requested generation")?;
            fills(order, order.ahead_lots, still_live, false)?;
            // A successful Binance USDⓈ-M Modify Order requeues the order,
            // at a changed or an unchanged price: the new generation joins
            // the back of its level.
            fills(new, new.ahead_lots, 1.0, true)?;
        }
    }
    let zero = Interval::point(0.0);
    let resting_lower = |excluded: f64| -> Result<f64> { Ok(Interval::point(1.0).sub(any_fill)?.sub(Interval::point(excluded))?
        .lower.max(0.0)) };
    let probabilities = match operation {
        CommandOperation::Post => [
            zero,
            Interval::new(0.0, rejection.upper)?,
            zero,
            Interval::new(resting_lower(rejection.upper)?.min(1.0), 1.0)?,
            zero,
        ],
        CommandOperation::Cancel => [
            Interval::new(effective_lower, 1.0)?,
            zero,
            zero,
            Interval::new(0.0, still_live)?,
            zero,
        ],
        CommandOperation::Amend => {
            // Termination by this row is at most the measured termination
            // share; its timing, and so a positive lower bound, is not
            // identified. Without the share it keeps the whole interval.
            let terminated = latency.and_then(|law| law.amend_termination)
                .map_or(Interval::new(0.0, 1.0), |share| Interval::new(0.0, share.upper))?;
            [zero, zero, terminated, Interval::new(resting_lower(terminated.upper)?.min(1.0), 1.0)?, zero]
        }
    };
    Ok(CommandEffectCell { probabilities, settled_fills })
}

/// The point rejection share of a new Post (#407 K2): rejections over the
/// durable own attempts. None before the first attempt: the design gives no
/// public prior for it (§229: no p0 from a support midpoint).
pub(super) fn point_post_rejection(execution: &ExecutionLaw) -> Option<f64> {
    let evidence = &execution.evidence;
    (evidence.attempts > 0 && evidence.rejections <= evidence.attempts)
        .then(|| evidence.rejections as f64 / evidence.attempts as f64)
}

/// The channel of `row`'s aggregate trade when it serves `order`: a
/// same-price aggregate of the opposite aggressor while the order is at or
/// inside its touch.
fn serving_channel(row: &StepRow, touch: &Touch, order: &KernelOrder) -> Option<usize> {
    let at_touch = if order.side > 0 { order.price_ticks >= touch.bid_ticks } else { order.price_ticks <= touch.ask_ticks };
    match (row.event, row.aggregate_channel) {
        (EventTag::AggregateTrade { aggressor }, Some(channel))
            if i64::from(aggressor) == -i64::from(order.side) && at_touch => Some(channel),
        _ => None,
    }
}

/// The queue ahead of `order` when a trade arrives `seconds` after the cut
/// (final design §6: removals first, then the service of the event): with a
/// ahead among the L others of its level at the cut, every lot ahead has
/// left without a trade by then with probability 1 − e^{−r t}, r the
/// released rate of a lot ahead (`QueueRemovalLaw::ahead_rate`, constant
/// while the level's lots behind keep their rate), exactly: each atom a
/// becomes Binomial(a, e^{−r(a) t}). None (Unknown) when the queue, its
/// level or its removal has no released law.
fn queue_law(execution: &ExecutionLaw, order: &KernelOrder, seconds: f64) -> Option<QueueLaw> {
    let removal = execution.queue_removal.as_ref()?;
    let (queue, level) = (order.ahead_point.as_ref()?, order.level_lots?);
    if !(seconds.is_finite() && seconds >= 0.0) {
        return None;
    }
    let thinned = queue.thinned(|ahead| (-removal.ahead_rate(order.side, ahead, level) * seconds).exp());
    Some(QueueLaw::new(&thinned))
}

/// The law of the queue ahead at one event on whole lots, exact, with the
/// prefix sums the service tails read (`ServicePmf::expected_tails`).
pub(super) struct QueueLaw {
    lots: Vec<i64>,
    mass: Vec<f64>,
    /// Σ P and Σ yP over the atoms before each index.
    below: Vec<f64>,
    below_lots: Vec<f64>,
}

impl QueueLaw {
    pub(super) fn new(belief: &super::execution::QueueBelief) -> Self {
        let atoms = belief.atoms();
        let (mut below, mut below_lots) = (Vec::with_capacity(atoms.len() + 1), Vec::with_capacity(atoms.len() + 1));
        let (mut sum, mut weighted) = (0.0, 0.0);
        below.push(0.0);
        below_lots.push(0.0);
        for &(lots, mass) in atoms {
            sum += mass;
            weighted += mass * lots as f64;
            below.push(sum);
            below_lots.push(weighted);
        }
        Self { lots: atoms.iter().map(|atom| atom.0).collect(), mass: atoms.iter().map(|atom| atom.1).collect(), below, below_lots }
    }

    pub(super) fn atoms(&self) -> impl Iterator<Item = (i64, f64)> + '_ {
        self.lots.iter().copied().zip(self.mass.iter().copied())
    }

    pub(super) fn deepest(&self) -> i64 {
        self.lots.last().copied().unwrap_or(0)
    }

    pub(super) fn len(&self) -> usize {
        self.lots.len()
    }

    /// (P(A ≤ t), E[A; A ≤ t]).
    fn up_to(&self, t: i64) -> (f64, f64) {
        let index = self.lots.partition_point(|&lots| lots <= t);
        (self.below[index], self.below_lots[index])
    }
}

/// The same-price FIFO law of one order of `quantity` lots under one
/// aggregate trade (#407 K2/K4), its queue ahead A given by `queue` (exact
/// on whole lots): for k = 0..=Q, P(K = k) and, with the row's price law,
/// E[ΔM̃ | K = k]. Both come from the same joint law of the trade's service
/// quantity S and its marks, over the same atoms:
///   T_k = Σ_a P(A = a) P(S ≥ a + k),   C_k = Σ_a P(A = a) I(a + k) + carried·T_k,
/// I(x) = E[d(S) + ḡ(S)e; S ≥ x], so C_k = E[ΔM̃ · 1{K ≥ k}]. Then
/// P(K = k) = T_k − T_{k+1} and E[ΔM̃ | K = k] = (C_k − C_{k+1})/(T_k − T_{k+1}),
/// with T_0 = 1, C_0 the row's mean change (the class of no ordinary
/// quantity included) and T_{Q+1} = C_{Q+1} = 0. A count without mass keeps
/// the row mean; it weighs nothing.
fn service_branches(
    service: &ServicePmf, price: Option<(&ServicePmf, PointPrice)>, queue: &QueueLaw, quantity: i64,
) -> Result<Vec<(f64, Option<f64>)>> {
    let count = usize::try_from(quantity).map_err(|_| "point fill quantity overflow")?;
    let reached = service.expected_tails(queue, count);
    let impacts = price.map(|(marks, _)| marks.expected_tails(queue, count));
    let mut tails = Vec::with_capacity(count + 2);
    let mut changes = Vec::with_capacity(count + 2);
    tails.push(1.0);
    changes.push(price.map(|(_, price)| price.change_ticks));
    for lots in 1..=count {
        let tail = reached[lots].clamp(0.0, 1.0);
        tails.push(tail);
        changes.push(price.zip(impacts.as_ref()).map(|((_, price), impacts)| impacts[lots] + price.carried_ticks * tail));
    }
    tails.push(0.0);
    changes.push(price.map(|_| 0.0));
    Ok((0..=count).map(|k| {
        let mass = (tails[k] - tails[k + 1]).max(0.0);
        let change = changes[k].zip(changes[k + 1]).zip(price).map(|((here, next), (_, price))| {
            let change = (here - next) / mass;
            if mass > 0.0 && change.is_finite() { change } else { price.change_ticks }
        });
        (mass, change)
    }).collect())
}

/// The point structural command law of one review row (#407 K2), the point
/// counterpart of `structural_command_cell`. The command is effective at the
/// venue by the row's point conditional time t with the learned point
/// probability; the generation it leaves live fills by `point_fill_law`.
/// - Post: rejected with the measured share r (rejections over attempts);
///   otherwise the order joins the back of its level.
/// - Cancel: terminal by t with the point confirmation CDF F_C(t);
///   otherwise the order still rests and can fill.
/// - Amend: the venue has amended by t with F_A(t) (the new generation rests
///   from the back of its level) or terminated the order with the point
///   termination CDF F_X(t); otherwise the amendment is in flight or refused
///   and the old generation still rests. These are disjoint answers of the
///   same attempts.
///
/// A command answered later than the confirmation still counts as not yet
/// effective here: the venue applies it before the receipt returns, so the
/// confirmation CDF is the learned law of the effect time this evidence
/// identifies (final design §181: no one-way effect time from the RTT).
/// None (Unknown) when the evidence leaves a needed point Unknown.
struct PointCommandCell {
    applied: f64,
    rejected: f64,
    terminated: f64,
    outstanding: f64,
    /// P(F = k) of the old (or only) generation, k = 1..=Q.
    fills: Vec<f64>,
    /// P(F = k) of the amended generation.
    amended_fills: Vec<f64>,
    /// E[ΔM̃ | F = k] of each generation, k = 1..=Q, and E[ΔM̃ | the target
    /// rests unfilled through the row] (over both generations of an Amend
    /// by their masses): the branch's change by the quantity of the row's
    /// aggregate trade. Empty / None when the row serves no generation of
    /// the target or has no price law.
    fill_changes: Vec<f64>,
    amended_fill_changes: Vec<f64>,
    outstanding_change: Option<f64>,
}

impl PointCommandCell {
    #[allow(clippy::too_many_arguments)]
    fn new(
        row: &StepRow, touch: &Touch,
        operation: super::model::CommandOperation, order: &KernelOrder, requested: Option<&KernelOrder>,
        execution: &ExecutionLaw, prices: Option<&PointPrices>, work: &mut dyn SolverWork,
    ) -> Result<Option<Self>> {
        use super::model::CommandOperation;
        let Some(point) = row.point else { return Ok(None) };
        let elapsed = point.elapsed_seconds;
        // One generation of the target, live with probability `live`:
        // (P(F = k), k = 1..=Q; P(it rests unfilled); E[ΔM̃ | F = k]). The
        // unfilled mass and change accumulate over the generations of an
        // Amend; a generation the row does not serve has no quantity
        // condition and leaves the outcome's change to the row.
        let mut unfilled = (0.0, 0.0);
        let mut served = false;
        let mut law = |target: &KernelOrder, live: f64, work: &mut dyn SolverWork|
            -> Result<Option<(Vec<f64>, f64, Vec<f64>)>>
        {
            let quantity = usize::try_from(target.remaining_lots).map_err(|_| "point fill quantity overflow")?;
            work.charge(quantity.saturating_add(1))?;
            reserve_solver_items::<f64>(work, quantity.saturating_mul(2))?;
            let Some(channel) = serving_channel(row, touch, target) else {
                if let Some(price) = point.price {
                    unfilled.0 += live;
                    unfilled.1 += live * price.change_ticks;
                }
                return Ok(Some((vec![0.0; quantity], live, Vec::new())));
            };
            let Some(queue) = queue_law(execution, target, elapsed) else { return Ok(None) };
            // The service quantity and its marks are one joint law: without
            // it the row has no fill law either.
            // The row's own branch of the joint law (its touch outcome).
            let _ = channel;
            let Some(measure) = row.measure else { return Ok(None) };
            let Some(service) = prices.and_then(|prices| prices.branch_service.get(measure)) else { return Ok(None) };
            let price = prices.and_then(|prices| prices.branch_impact.get(measure)).zip(point.price);
            work.charge(quantity.saturating_add(queue.len()).saturating_mul(2))?;
            let branches = service_branches(service, price, &queue, target.remaining_lots)?;
            if let (mass, Some(change)) = branches[0] {
                served = true;
                unfilled.0 += live * mass;
                unfilled.1 += live * mass * change;
            }
            Ok(Some((
                branches[1..].iter().map(|&(mass, _)| live * mass).collect(),
                live * branches[0].0,
                branches[1..].iter().filter_map(|&(_, change)| change).collect(),
            )))
        };
        let latency = execution.confirmation_latency.as_ref();
        let cell = match operation {
            CommandOperation::Post => {
                let target = requested.ok_or("point Post lacks its requested order")?;
                // Before the first own attempt there is no rejection law:
                // the design gives no public prior for it (§229: no p0 from a
                // support midpoint), so the point stays Unknown.
                let Some(rejected) = point_post_rejection(execution) else { return Ok(None) };
                let Some((fills, outstanding, fill_changes)) = law(target, 1.0 - rejected, work)? else { return Ok(None) };
                Self { applied: 0.0, rejected, terminated: 0.0, outstanding, fills, amended_fills: Vec::new(),
                    fill_changes, amended_fill_changes: Vec::new(), outstanding_change: None }
            }
            CommandOperation::Cancel => {
                let Some(effective) = latency.and_then(|law| law.confirmed_point(operation, elapsed)) else { return Ok(None) };
                let Some((fills, outstanding, fill_changes)) = law(order, 1.0 - effective, work)? else { return Ok(None) };
                Self { applied: effective, rejected: 0.0, terminated: 0.0, outstanding, fills, amended_fills: Vec::new(),
                    fill_changes, amended_fill_changes: Vec::new(), outstanding_change: None }
            }
            CommandOperation::Amend => {
                let new = requested.ok_or("point Amend lacks its requested generation")?;
                let Some(latency) = latency else { return Ok(None) };
                let (Some(amended), Some(terminated)) =
                    (latency.confirmed_point(operation, elapsed), latency.terminated_point(elapsed)) else { return Ok(None) };
                let in_flight = (1.0 - amended - terminated).max(0.0);
                let Some((fills, old_outstanding, fill_changes)) = law(order, in_flight, work)? else { return Ok(None) };
                let Some((amended_fills, new_outstanding, amended_fill_changes)) = law(new, amended, work)? else { return Ok(None) };
                Self {
                    applied: 0.0, rejected: 0.0, terminated, outstanding: old_outstanding + new_outstanding,
                    fills, amended_fills, fill_changes, amended_fill_changes, outstanding_change: None,
                }
            }
        };
        let outstanding_change = (served && unfilled.0 > 0.0).then(|| unfilled.1 / unfilled.0)
            .filter(|change: &f64| change.is_finite());
        Ok(Some(Self { outstanding_change, ..cell }))
    }

    /// The point mass of one structural command outcome.
    fn probability(&self, effect: &super::model::CommandEffect<'_>) -> Option<f64> {
        use super::model::CommandEffect;
        Some(match effect {
            CommandEffect::Applied => self.applied,
            CommandEffect::Rejected => self.rejected,
            CommandEffect::OldGenerationTerminated => self.terminated,
            CommandEffect::Outstanding => self.outstanding,
            CommandEffect::Unresolved => 0.0,
            CommandEffect::SettledFill(fill) if fill.shape.prior_generation_lots.is_none() => {
                let fills = if fill.shape.amended_generation { &self.amended_fills } else { &self.fills };
                usize::try_from(fill.shape.lots).ok().and_then(|lots| lots.checked_sub(1))
                    .and_then(|index| fills.get(index)).copied()?
            }
            CommandEffect::SettledFill(_) => return None,
        })
    }

    /// E[ΔM̃ | this outcome] where the outcome fixes the target's fill in
    /// the row; None: the outcome carries no quantity condition from the
    /// target (the row's mean change, or the reached concurrent order's).
    fn change(&self, effect: &super::model::CommandEffect<'_>) -> Option<f64> {
        use super::model::CommandEffect;
        match effect {
            CommandEffect::Outstanding => self.outstanding_change,
            CommandEffect::SettledFill(fill) if fill.shape.prior_generation_lots.is_none() => {
                let changes = if fill.shape.amended_generation { &self.amended_fill_changes } else { &self.fill_changes };
                usize::try_from(fill.shape.lots).ok().and_then(|lots| lots.checked_sub(1))
                    .and_then(|index| changes.get(index)).copied()
            }
            _ => None,
        }
    }
}

/// Point margin money of the gross lots at the cut: the same margin as
/// `gross_capital_money` at the cut's Mark instead of its support bound.
/// `mark_atoms` is the cut's margin Mark (`Touch::margin_mark_atoms`).
pub(super) fn point_capital_money(
    contract: &crate::contracts::Contract, mark_atoms: i64, quoted_price: i64, gross_lots: u64,
) -> Result<f64> {
    let units = contract.units();
    let quoted_atoms = i128::from(quoted_price).checked_mul(i128::from(units.tick))
        .ok_or("capital price overflow")?;
    let price_atoms = i64::try_from(i128::from(mark_atoms).max(quoted_atoms))
        .map_err(|_| "capital price overflow")?;
    let quantity_atoms = i64::try_from(i128::from(gross_lots) * i128::from(units.lot))
        .map_err(|_| "capital quantity overflow")?;
    let margin = contract.required_margin(contract.notional(price_atoms, quantity_atoms)?)?;
    let scale = 10_f64.powi(i32::from(contract.money_decimals));
    Ok(margin as f64 / scale)
}

/// The point reward of one review row with the given own fills (#407 K4),
/// accumulated by `reward::StepReward` in the row's event order: the origin
/// position q is held from the cut to the row's event (its point time t),
/// then the row's own fills execute at that event, which ends the step:
///   D′ = u q ΔM̃ + u Σ s F (M̃ + ΔM̃ − p) − Σ F·fee(p)
///      = u[(q + ΣsF)ΔM̃ + ΣsF(M̃ − p)] − Σ F·fee(p),
///   R  = u² q² Var_M(t),
/// in the prediction coordinate of `PointPrice` (M̃ at the cut, ΔM̃ the
/// row's conditional change), with Var_M the Official Mark variance
/// accumulated over t, the per-lot fee of `reward::MakerFee`, the requests
/// sent at the cut and the capital held over t. No own fill precedes the
/// row's event, so within the row the risk is that of q alone; the Mark
/// moves that follow a fill are charged on q + ΣsF by the successor's own
/// rows (a row that held a fill before its end would add a `hold` after
/// it). Funding is settled by the finite-horizon values at its own time:
/// no review reaches a settlement (`funding_review_limit_ns`).
pub(super) struct PointRowReward {
    origin: i64,
    /// M̃ at the cut and the row's mean change of it (`PointPrice`), ticks.
    reference_ticks: f64,
    price_change: f64,
    variance: f64,
    elapsed: f64,
    money_per_lot_tick: f64,
    /// None for a review that cannot fill.
    fee: Option<super::reward::MakerFee>,
    requests: f64,
    capital_money: f64,
}

impl PointRowReward {
    #[allow(clippy::too_many_arguments)]
    fn with(
        row: &StepRow, origin: i64, reference_ticks: Option<f64>, variation: super::mark_risk::MarkVariation,
        money_per_lot_tick: f64, fee: Option<super::reward::MakerFee>, requests: f64, capital_money: f64,
    ) -> Option<Self> {
        let point = row.point?;
        let price = point.price?;
        Some(Self {
            origin, reference_ticks: reference_ticks?,
            price_change: price.change_ticks,
            variance: variation.point_variance(point.elapsed_seconds)?,
            elapsed: point.elapsed_seconds,
            money_per_lot_tick, fee, requests, capital_money,
        }).filter(|reward| capital_money.is_finite() && reward.price_change.is_finite() && reward.variance.is_finite())
    }

    fn new(
        input: &KernelInput<'_>, row: &StepRow, reference_ticks: Option<f64>, fee: super::reward::MakerFee,
        capital_money: f64,
    ) -> Option<Self> {
        Self::with(
            row, input.inventory_lots, reference_ticks, input.mark_variation,
            input.money_per_lot_tick, Some(fee), input.requests, capital_money,
        )
    }

    /// A waiting row of an inventory-only review: no request, no fill.
    fn of_review(review: &InventoryReview, row: &StepRow, origin: i64, capital_money: f64) -> Option<Self> {
        Self::with(
            row, origin, review.kernel.point_prices.as_ref().map(|prices| prices.reference_ticks), review.mark_variation,
            review.money_per_lot_tick, None, 0.0, capital_money,
        )
    }

    /// `fills`: (side, lots, price ticks) of each own execution in the row,
    /// at the row's mean change.
    fn reward(&self, fills: &[(i8, i64, i64)]) -> Option<ValueVector> {
        self.reward_given(fills, self.price_change)
    }

    /// The same reward in a branch whose fills fix the quantity range of the
    /// row's aggregate trade: `change` is E[ΔM̃ | that range], for the held
    /// position and the fills alike (#407 K4). None (Unknown) when a fill's
    /// fee has no exact value.
    fn reward_given(&self, fills: &[(i8, i64, i64)], change: f64) -> Option<ValueVector> {
        let mut step = super::reward::StepReward::at(
            self.origin, self.reference_ticks, self.money_per_lot_tick, self.requests,
        );
        step.hold(change, self.variance, self.capital_money, self.elapsed);
        for &(side, lots, price) in fills {
            step.fill(side, lots, price, self.fee?.per_lot(price)?);
        }
        Some(step.finish())
    }
}

pub(super) fn command_inventory_state(
    input: &KernelInput<'_>,
    review: &mut InventoryReview,
    command: &CommandTransition,
    continuation: &super::snapshot::LocalContinuation,
    source_remaining: Interval,
    terminal_paths: Option<&mut TerminalCommandPathProducer<'_>>,
    fee_rounding_scale: u8,
    lattice: &std::ops::RangeInclusive<i64>,
    disposal: ValueVector,
    constraints: Option<&super::reward::OperatingConstraints>,
    work: &mut dyn SolverWork,
    contract: &crate::contracts::Contract,
    values: Option<&super::inventory::InventoryValues>,
    forecast: Option<&mut CommandForecast>,
) -> Result<InventoryState> {
    use super::model::CommandEffect;

    // A new command spends one request at the cut.
    if !(input.requests.is_finite() && input.requests >= 1.0 && input.requests.fract() == 0.0)
        || fee_rounding_scale > 18
    {
        return Err("invalid reference command review economics".into());
    }
    let deadline = review.law.deadline_seconds();
    review.require_source(input, continuation.operating_end_ns, deadline)?;
    source_remaining.validate()?;
    let anchor = review.law.source_remaining();
    let variable_deadline = deadline.lower != deadline.upper;
    if source_remaining.upper > continuation.maximum_remaining_seconds
        || !review.law.covers_source_remaining(source_remaining)
    {
        return Err("Unknown: command source-time domain does not match its continuation and review deadline".into());
    }
    work.charge(review.rows.len().max(1))?;
    reserve_solver_items::<InventoryReviewRow>(work, review.rows.len())?;
    let previous = command.previous(&input.orders)?;
    let requested = command.requested.as_ref();
    command.requested_at_cut(&input.orders)?;
    let order = previous.or(requested).ok_or("missing reference command order")?;
    if !matches!(order.side, -1 | 1) {
        return Err("invalid reference command side".into());
    }
    let all_prices = previous.into_iter().chain(requested).map(|quote| Interval::from_integer(i128::from(quote.price_ticks)))
        .reduce(Interval::hull).ok_or("missing reference command price")?;
    let mark = input.touch.mark_ticks;
    let fee_quantum = 10_f64.powi(-i32::from(fee_rounding_scale)).next_up();
    let origin = Interval::from_integer(i128::from(input.inventory_lots));
    let mut other_bounds = (0i64, 0i64);
    let mut other_fee_lots = 0i64;
    work.charge(input.orders.len())?;
    reserve_solver_items::<&KernelOrder>(work, input.orders.len())?;
    let other_orders: Vec<_> = input.orders.iter()
        .filter(|quote| Some(&quote.key) != command.previous.as_ref()).collect();
    let gross_lots = input.inventory_lots.unsigned_abs()
        .saturating_add(order.remaining_lots.max(requested.map_or(0, |quote| quote.remaining_lots)).unsigned_abs());
    // Whole-path branches (terminal paths, unresolved commands) enclose every
    // execution of the concurrent orders; review rows use their per-row law.
    for quote in &other_orders {
        if !matches!(quote.side, -1 | 1) || quote.remaining_lots <= 0 || quote.price_ticks <= 0 {
            return Err("invalid concurrent reference order".into());
        }
        if quote.side > 0 {
            other_bounds.1 = other_bounds.1.saturating_add(quote.remaining_lots);
        } else {
            other_bounds.0 = other_bounds.0.checked_sub(quote.remaining_lots).ok_or("reference sell support overflow")?;
        }
        other_fee_lots = other_fee_lots.saturating_add(quote.remaining_lots);
    }
    let gross_lots = gross_lots.saturating_add(other_fee_lots.unsigned_abs());
    let portfolio_lots = gross_lots - input.inventory_lots.unsigned_abs();
    let covered = continuation.structural_covers_prices(
        previous.into_iter().chain(requested).chain(other_orders.iter().copied()).map(|quote| quote.price_ticks),
    ) && portfolio_lots <= u64::from(continuation.maximum_order_portfolio_lots);
    if !covered || gross_lots > u64::from(continuation.maximum_gross_lots) {
        return Err("Unknown: command review outside the certified gross domain".into());
    }
    if let Some(produce) = terminal_paths {
        let public_rows = review.rows.iter().filter(|row| row.probability.upper > 0.0);
        let count = public_rows.clone().count();
        let reference = continuation.resting_inventory_reference.as_ref()
            .ok_or("Unknown: terminal-truncated command lacks a certified inventory reference range")?;
        let maximum = order.remaining_lots.max(requested.map_or(0, |quote| quote.remaining_lots));
        let target = if order.side > 0 { (0, maximum) } else { (-maximum, 0) };
        let executable_fills = (
            target.0.saturating_add(other_bounds.0),
            target.1.saturating_add(other_bounds.1),
        );
        work.reserve(1 << 16)?;
        let context_sha256 = crate::joint::controller::fingerprint(&(
            &continuation.evidence_sha256,
            (input.now_ns, input.inventory_lots, source_remaining, deadline, review.review_end_ns()),
            (&input.touch, input.memory_h, input.memory_error_by_decay, input.features, input.mark_support_ticks),
            (input.money_per_lot_tick, input.maker_fee_rate, fee_rounding_scale),
            (command.operation, &command.previous, requested, &input.orders),
        ))?;
        reserve_solver_items::<TerminalCommandPublicBranch>(work, count)?;
        work.charge(review.rows.len())?;
        let branches = public_rows.map(|row| Ok(TerminalCommandPublicBranch {
            sha256: row.terminal_branch_sha256(&context_sha256)?,
            event: row.event,
            aggregate_channel: row.aggregate_channel,
            probability: row.probability,
            expected_seconds: row.elapsed_seconds,
            time_support_seconds: row.time_support_seconds,
            mark_change_ticks: row.mark_change_ticks,
            trade_lot_support: row.trade_lot_support,
            bid_after_ticks: row.bid_after_ticks,
            ask_after_ticks: row.ask_after_ticks,
        })).collect::<Result<Vec<_>>>()?;
        let bounds = produce(TerminalCommandReview {
            input, command, source_remaining_seconds: source_remaining, deadline_seconds: deadline,
            executable_fills, fee_rounding_scale, funding: &continuation.inventory_boundary.funding,
            branches: &branches,
        }, work)?;
        if bounds.len() != count {
            return Err("Unknown: terminal-truncated command does not cover every positive-mass review row".into());
        }
        let outcome_count = bounds.iter().map(|branch| branch.outcomes.len()).sum::<usize>();
        reserve_solver_buffers(work, &[
            (count, std::mem::size_of::<InventoryReviewRow>()),
            (outcome_count, std::mem::size_of::<InventoryReviewOutcome>()),
            (outcome_count, std::mem::size_of::<InventoryReviewPath>() + 2 * std::mem::size_of::<usize>() + 64),
        ])?;
        work.charge(count.saturating_add(outcome_count))?;
        let rows = branches.iter().zip(bounds).map(|(row, bounds)| {
            if row.sha256 != bounds.public_row_sha256 {
                return Err("Unknown: terminal command path differs from its public review row".into());
            }
            if !super::model::is_sha256(&bounds.conditional_path_evidence_sha256) {
                return Err("Unknown: terminal command path lacks conditional evidence".into());
            }
            let path_evidence_sha256 = crate::joint::controller::fingerprint(&(
                &row.sha256, &bounds.conditional_path_evidence_sha256,
            ))?;
            validate_mixture_mass_iter(bounds.outcomes.iter().map(|outcome| (outcome.probability, ())))?;
            let outcomes = bounds.outcomes.iter().filter(|outcome| outcome.probability.upper > 0.0)
                .map(|outcome| {
                    let (low, high) = outcome.signed_fill_lots;
                    if low > high || low < executable_fills.0 || high > executable_fills.1 {
                        return Err("Unknown: terminal command outcome exceeds executable fill support".into());
                    }
                    let mut path = continuation.terminal_truncated_command_path(
                        &outcome.path, other_fee_lots.unsigned_abs(), input.requests,
                    )?;
                    path.conditional_evidence_sha256 = Some(path_evidence_sha256.clone());
                    let value = path.evaluate(source_remaining)?;
                    Ok(InventoryReviewOutcome {
                        probability: outcome.probability,
                        signed_fill_lots: outcome.signed_fill_lots,
                        signed_fill_prefix_lots: None,
                        reward: value.sub(reference)?,
                        order_residual: None,
                        path_score: constraints.map(|weights| weights.score(&value)).transpose()?,
                        path_value: Some(std::sync::Arc::new(path)),
                        risk_per_lot: None,
                        point_probability: None,
                        point_branches: None,
                    })
                }).collect::<Result<Vec<_>>>()?;
            Ok(InventoryReviewRow {
                probability: row.probability,
                outcomes,
                fill_reward: None,
                fill_tails: None,
            })
        }).collect::<Result<Vec<_>>>()?;
        return InventoryState::from_review_scored(
            input.inventory_lots, lattice, &rows, &review.law, source_remaining, disposal, constraints, work,
        );
    }
    if variable_deadline {
        return Err("Unknown: variable-deadline command lacks branch-conditional whole-path evidence".into());
    }
    // Each review row gets the structural command law.
    let maker_fee_millibp = contract.fee_schedule.as_ref()
        .ok_or("reference command lacks a fee schedule")?.maker_fee_millibp;
    // Old and amended generations share the order's cumulative quantity.
    // The gross bound counts their maximum once and retains every other order.
    let quoted_price = previous.into_iter().chain(requested).chain(other_orders.iter().copied())
        .map(|quote| quote.price_ticks).max().ok_or("missing command capital quote")?;
    let capital = Interval::new(0.0, gross_capital_money(
        contract, input.mark_support_ticks, quoted_price, gross_lots,
    )?)?;
    let point_capital = point_capital_money(contract, input.touch.margin_mark_atoms, quoted_price, gross_lots)?;
    let point_fee = super::reward::MakerFee::new(contract, input.now_ns)?;
    let other_work = review.rows.len().saturating_mul(other_orders.len());
    work.charge(other_work)?;
    let mut forecast_data = forecast.as_ref().and_then(|_| {
        let mut data = CommandForecast::default();
        reserve_solver_items::<(Interval, usize)>(work, review.rows.len()).ok()?;
        data.rows.try_reserve_exact(review.rows.len()).ok()?;
        Some(data)
    });
    // Structural evidence values what still rests after each command row by
    // event-by-event propagation through the review (resting.rs).
    let mut valuation = super::resting::RestingValuation::new(
        input, values, contract, continuation.operating_end_ns, fee_rounding_scale,
        continuation.inventory_boundary.time_value_tolerance.profit.upper,
    )?;
    let rows = &review.rows;
    let law = &review.law;
    let quantity_laws = &review.kernel.quantity_laws;
    let point_prices = review.kernel.point_prices.as_ref();
    let rejection = input.execution.post_rejection
        .ok_or("Unknown: structural command law lacks a rejection enclosure")?;
    let reviews = rows.iter().filter(|row| row.probability.upper > 0.0).map(|row| {
        work.charge(order.remaining_lots.saturating_add(requested.map_or(0, |quote| quote.remaining_lots)).unsigned_abs() as usize * 3 + 5)?;
        let cell = structural_command_cell(
            quantity_laws, row, &input.touch, command.operation, order, requested,
            rejection, input.execution.confirmation_latency.as_ref(), maker_fee_millibp, fee_rounding_scale,
        )?;
        let point_cell = PointCommandCell::new(
            row, &input.touch, command.operation, order, requested, input.execution,
            point_prices, work,
        )?;
        let point_reward = PointRowReward::new(
            input, row, point_prices.map(|prices| prices.reference_ticks), point_fee, point_capital,
        );
        // Conditioning on a private outcome can change the review duration:
        // its successor time must stay inside the review law.
        let elapsed = row.time_support_seconds;
        if source_remaining == anchor {
            law.successor_remaining(row.review_timing())?;
        } else {
            law.regional_successor_remaining(row.review_timing(), source_remaining)?;
        }
        let capital_seconds = capital.mul(elapsed)?.max(Interval::point(0.0));
        let review_mark = mark.add(row.mark_change_ticks)?
            .clamp(input.mark_support_ticks.lower, input.mark_support_ticks.upper)
            .map_err(|_| "Unknown: command review Mark outside market support")?;
        // One aggregate has one aggressor and one price: in this row only the
        // concurrent order on the side it reaches, at or inside the touch,
        // can fill, through the same-price FIFO tails τ_k of its own queue
        // position (at most one order per side). Every other concurrent
        // order rests unfilled through the row. Its fill law multiplies the
        // command outcomes: the private command result and the public queue
        // service are different mechanisms.
        let reached_other = match (row.event, row.aggregate_channel) {
            (EventTag::AggregateTrade { aggressor }, Some(channel)) => other_orders.iter().copied()
                .find(|quote| i64::from(quote.side) == -i64::from(aggressor) && if quote.side > 0 {
                    quote.price_ticks >= input.touch.bid_ticks
                } else {
                    quote.price_ticks <= input.touch.ask_ticks
                }).map(|quote| (quote, channel)),
            _ => None,
        };
        let mut other_law = Vec::new();
        match reached_other {
            None => other_law.push((0i64, Interval::point(1.0))),
            Some((quote, channel)) => {
                if previous.into_iter().chain(requested).any(|target| target.side == quote.side) {
                    return Err("Unknown: two command targets share a side with a concurrent order".into());
                }
                let quantities = quantity_laws.get(channel).ok_or("concurrent order channel outside the market law")?;
                let service = ServiceTailKey::new(channel, quote.ahead_lots, Interval::point(1.0));
                work.charge(quote.remaining_lots.unsigned_abs() as usize * 2 + 1)?;
                reserve_solver_items::<(i64, Interval)>(work, quote.remaining_lots.unsigned_abs() as usize + 1)?;
                let mut above = Interval::point(1.0);
                for lots in 1..=quote.remaining_lots {
                    let tail = structural_service_tail(quantities, service, lots)?
                        .clamp(0.0, quantities.tail(lots)?.upper)
                        .map_err(|_| "Unknown: structural service contradicts physical quantity support")?;
                    other_law.push((lots - 1, above.sub(tail)?.probability()?));
                    above = tail;
                }
                other_law.push((quote.remaining_lots, above));
            }
        }
        // The same fill law at its point (#407 K2/K4), as for a point Post
        // at its queue position: P(K = j) and E[ΔM̃ | K = j], j = 0..=Q, from
        // one call. None without a released queue law or joint service law.
        let other_branches: Option<Vec<(f64, Option<f64>)>> = match reached_other {
            None => Some(vec![(1.0, None)]),
            Some((quote, _)) => match row.point.and_then(|point| queue_law(input.execution, quote, point.elapsed_seconds))
                .zip(row.measure.and_then(|measure| point_prices.and_then(|prices| prices.branch_service.get(measure))))
            {
                Some((queue, service)) => {
                    work.charge((quote.remaining_lots.unsigned_abs() as usize).saturating_add(queue.len()).saturating_mul(2) + 1)?;
                    let price = row.measure.and_then(|measure| point_prices.and_then(|prices| prices.branch_impact.get(measure)))
                        .zip(row.point.and_then(|point| point.price));
                    Some(service_branches(service, price, &queue, quote.remaining_lots)?)
                }
                None => None,
            },
        };
        let support_count = cell.probabilities.len().saturating_add(cell.settled_fills.len());
        // Counting and evaluating both scan zero-mass entries as well.
        work.charge(support_count.saturating_mul(2))?;
        // Each command outcome is split by the reached order's fill law.
        let outcome_count = cell.outcomes().count().saturating_mul(other_law.len());
        let outcome_capacity = outcome_count.saturating_mul(2);
        reserve_solver_items::<InventoryReviewOutcome>(work, outcome_capacity)?;
        if let Some(data) = &mut forecast_data
            && data.reserve_row(outcome_count, work).is_err()
        {
            forecast_data = None;
        }
        let mut outcome_of = |probability: Interval, effect: CommandEffect<'_>, other_lots: i64, other_point: Option<f64>|
            -> Result<InventoryReviewOutcome>
        {
            let point_probability = point_cell.as_ref().and_then(|point| point.probability(&effect))
                .zip(other_point).map(|(command, other)| command * other);
            // The reached concurrent order's exact fill in this row.
            let (other_bounds_row, other_notional_row, other_edge, other_fee_row, other_fill) = match reached_other {
                None => ((0, 0), Interval::point(0.0), Interval::point(0.0), 0i64, None),
                Some((quote, _)) => {
                    let signed = i64::from(quote.side) * other_lots;
                    let lots = Interval::from_integer(i128::from(other_lots));
                    let price = Interval::from_integer(i128::from(quote.price_ticks));
                    ((signed.min(0), signed.max(0)), lots.mul(price)?,
                        lots.scale(f64::from(quote.side))?.mul(review_mark.sub(price)?)?, other_lots, Some(other_lots))
                }
            };
            let mark_change = row.mark_change_ticks;
            // The target's own execution in this outcome, for its point reward.
            let point_target: Option<Option<(i8, i64, i64)>> = match &effect {
                CommandEffect::SettledFill(fill) if fill.shape.prior_generation_lots.is_none() => {
                    let fill_order = if fill.shape.amended_generation { requested } else { Some(order) };
                    fill_order.map(|target| Some((target.side, fill.shape.lots, target.price_ticks)))
                }
                CommandEffect::SettledFill(_) | CommandEffect::Unresolved => None,
                _ => Some(None),
            };
            // One branch: this outcome fixes the target's and the reached
            // concurrent order's fills (#587 splits by the latter's lots).
            let point_branches = point_reward.as_ref().zip(point_target).and_then(|(base, target)| {
                let other = reached_other.map(|(quote, _)| (quote.side, other_lots, quote.price_ticks))
                    .filter(|&(_, lots, _)| lots > 0);
                let fills: Vec<(i8, i64, i64)> = target.into_iter().chain(other).collect();
                // The branch's change given the quantity range of the row's
                // aggregate that its fills fix: the reached concurrent
                // order's when the row serves one (the target is then on
                // the other side and unserved), else the target's, else the
                // row's mean (the row serves no order of the branch).
                let change = other_branches.as_ref()
                    .and_then(|branches| usize::try_from(other_lots).ok().and_then(|lots| branches.get(lots)))
                    .and_then(|&(_, change)| change)
                    .or_else(|| point_cell.as_ref().and_then(|cell| cell.change(&effect)));
                Some(vec![InventoryPointBranch {
                    probability: 1.0,
                    signed_fill_lots: fills.iter().map(|&(side, lots, _)| i64::from(side) * lots).sum(),
                    reward: match change {
                        Some(change) => base.reward_given(&fills, change),
                        None => base.reward(&fills),
                    }?,
                    risk_per_lot: 0.0,
                }])
            });
            let (minimum, maximum, price, continuation_value) = match effect {
                CommandEffect::Applied => {
                    // This cell is reserved for a confirmed terminal Cancel.
                    (0, 0, all_prices, ValueVector::zero())
                }
                CommandEffect::Rejected => {
                    (0, 0, all_prices, ValueVector::zero())
                }
                CommandEffect::OldGenerationTerminated => (0, 0, all_prices, ValueVector::zero()),
                // Structurally, an outstanding result leaves the target resting
                // unfilled through this row: the requested order of a Post, the
                // order of an unconfirmed Cancel, and either generation of an
                // Amend in flight or refused.
                CommandEffect::Outstanding => {
                    let mut residual = None::<ValueVector>;
                    for target in previous.into_iter().chain(requested) {
                        let cancelling = command.operation == super::model::CommandOperation::Cancel;
                        let value = structural_command_residual(&mut valuation, input, row, target, 0, true, cancelling, other_fill, work)?;
                        residual = Some(match residual {
                            Some(prior) => prior.hull(&value)?,
                            None => value,
                        });
                    }
                    (0, 0, all_prices, residual.ok_or("outstanding command lacks a target order")?)
                }
                CommandEffect::Unresolved => {
                    // The old and requested generations share cumulative
                    // fills. Other executable orders may fill on either side.
                    let maximum = order.remaining_lots.max(requested.map_or(0, |quote| quote.remaining_lots));
                    let path = continuation.unresolved_command_path(other_fee_lots.unsigned_abs(), input.requests)?;
                    let path_at_cut = path.evaluate(source_remaining)?;
                    let reference = continuation.resting_inventory_reference.as_ref()
                        .ok_or("Unknown: unresolved command lacks a certified successor inventory value range")?;
                    let reward = path_at_cut.sub(reference)?;
                    let path_score = constraints.map(|weights| weights.score(&path_at_cut)).transpose()?;
                    let target = if order.side > 0 { (0, maximum) } else { (-maximum, 0) };
                    let signed_fill_lots = (
                        target.0.saturating_add(other_bounds.0),
                        target.1.saturating_add(other_bounds.1),
                    );
                    if let Some(data) = &mut forecast_data {
                        data.branches.push(CommandForecastBranch {
                            probability, minimum: 0, maximum,
                        });
                    }
                    work.reserve(std::mem::size_of::<InventoryReviewPath>() + 2 * std::mem::size_of::<usize>())?;
                    return Ok(InventoryReviewOutcome {
                        probability, signed_fill_lots, signed_fill_prefix_lots: None, reward, path_score,
                        order_residual: None,
                        path_value: Some(std::sync::Arc::new(path)),
                        risk_per_lot: None,
                        point_probability,
                        // A whole-path value has no point step reward.
                        point_branches: None,
                    });
                }
                CommandEffect::SettledFill(fill) => {
                    let fill_order = if fill.shape.amended_generation {
                        requested.ok_or("settled amendment lacks a requested order")?
                    } else {
                        order
                    };
                    let fee_rate = fill.maker_fee_millibp as f64 / crate::contracts::FEE_RATE_DENOMINATOR as f64;
                    if fee_rate != input.maker_fee_rate || fill.fee_rounding_scale != fee_rounding_scale {
                        return Err("Unknown: reference command fill fee differs from the current schedule".into());
                    }
                    if fill_order.side != order.side
                        || fill.shape.lots <= 0 || fill.shape.lots > fill_order.remaining_lots
                        || (!fill.shape.terminal && fill.shape.lots == fill_order.remaining_lots)
                    {
                        return Err("invalid settled reference command fill quantity".into());
                    }
                    let continuation_value = if fill.shape.terminal {
                        ValueVector::zero()
                    } else {
                        structural_command_residual(
                            &mut valuation, input, row, fill_order, fill.shape.lots, true,
                            command.operation == super::model::CommandOperation::Cancel, other_fill, work,
                        )?
                    };
                    let price = Interval::from_integer(i128::from(fill_order.price_ticks));
                    let price = if let Some(prior_lots) = fill.shape.prior_generation_lots {
                        let prior = previous.ok_or("mixed amendment lacks its prior order")?;
                        let amended_lots = fill.shape.lots.checked_sub(prior_lots)
                            .ok_or("mixed amendment quantity overflow")?;
                        if prior.side != fill_order.side || prior_lots <= 0 || amended_lots <= 0
                            || prior_lots >= prior.remaining_lots
                        {
                            return Err("invalid mixed amendment fill support".into());
                        }
                        Interval::from_integer(i128::from(prior.price_ticks))
                            .mul(Interval::from_integer(i128::from(prior_lots)))?
                            .add(price.mul(Interval::from_integer(i128::from(amended_lots)))?)?
                            .div_positive(Interval::from_integer(i128::from(fill.shape.lots)))?
                    } else {
                        price
                    };
                    (fill.shape.lots, fill.shape.lots, price, continuation_value)
                }
            };
            if minimum < 0 || minimum > maximum {
                return Err("invalid reference command fill support".into());
            }
            if let Some(data) = &mut forecast_data {
                data.branches.push(CommandForecastBranch {
                    probability, minimum, maximum,
                });
            }
            let target = if order.side > 0 { (minimum, maximum) } else { (-maximum, -minimum) };
            let bounds = (
                target.0.saturating_add(other_bounds_row.0),
                target.1.saturating_add(other_bounds_row.1),
            );
            let filled = Interval::from_integer(i128::from(minimum))
                .hull(Interval::from_integer(i128::from(maximum)));
            let signed = Interval::from_integer(i128::from(target.0))
                .hull(Interval::from_integer(i128::from(target.1)));
            let maker_notional = filled.mul(price)?.add(other_notional_row)?.scale(input.money_per_lot_tick)?
                .max(Interval::point(0.0));
            let fee_slack = filled.add(Interval::from_integer(i128::from(other_fee_row)))?.scale(fee_quantum)?.upper;
            let fees = maker_notional.scale(input.maker_fee_rate)?
                .add(Interval::new(-fee_slack, fee_slack)?)?;
            let fill_profit = signed.mul(mark.sub(price)?)?
                .add(other_edge)?.scale(input.money_per_lot_tick)?.sub(fees)?;
            let profit = origin.add(signed)?.mul(mark_change)?.scale(input.money_per_lot_tick)?.add(fill_profit)?;
            // Both target generations execute on the same side. Enclose
            // every ordering by adding the same-side target prefix to the
            // two-sided executable support of the rest of the portfolio.
            let fill_prefix = (
                target.0.min(0).saturating_add(other_bounds_row.0),
                target.1.max(0).saturating_add(other_bounds_row.1),
            );
            let prefix = Interval::from_integer(i128::from(fill_prefix.0))
                .hull(Interval::from_integer(i128::from(fill_prefix.1)));
            let exposure = origin.add(prefix)?.scale(input.money_per_lot_tick)?;
            let nearest = if exposure.contains(0.0) { 0.0 }
                else { exposure.lower.abs().min(exposure.upper.abs()) };
            let farthest = exposure.lower.abs().max(exposure.upper.abs());
            let variation = input.mark_variation.for_review(elapsed)?;
            let running_risk = Interval::new(nearest, farthest)?.mul(Interval::new(nearest, farthest)?)?
                .mul(variation)?.max(Interval::point(0.0));
            // The same envelope from origin q: (u(q + Y))² integrated against
            // d[M] is u²q²[M] + 2u²q∫Y d[M] + u²∫Y² d[M]. The q² part is the
            // holding risk of waiting at q; the cross part is linear in q with
            // coefficient 2u²E[∫Y_(s−) d[M]_s], Y the net fill prefix (#576).
            let risk_per_lot = prefix.scale(2.0 * input.money_per_lot_tick * input.money_per_lot_tick)?
                .mul(variation)?;
            let target_removed = match &effect {
                CommandEffect::Applied => command.operation == super::model::CommandOperation::Cancel,
                CommandEffect::Rejected => command.operation == super::model::CommandOperation::Post,
                CommandEffect::OldGenerationTerminated => true,
                CommandEffect::SettledFill(fill) => fill.shape.terminal,
                _ => false,
            };
            let residual = if target_removed && !other_orders.is_empty() {
                let target = match &effect {
                    CommandEffect::SettledFill(fill) if fill.shape.amended_generation =>
                        requested.ok_or("settled amendment lacks a requested order")?,
                    _ => order,
                };
                structural_command_residual(&mut valuation, input, row, target, minimum.min(target.remaining_lots), false, false, other_fill, work)?
            } else {
                continuation_value
            };
            let reward = ValueVector {
                maker_notional, profit, running_risk,
                resources: [Interval::point(input.requests), capital_seconds],
            };
            Ok(InventoryReviewOutcome {
                probability, signed_fill_lots: bounds,
                signed_fill_prefix_lots: Some(fill_prefix),
                reward, order_residual: Some(residual), path_score: None, path_value: None,
                risk_per_lot: Some(risk_per_lot),
                point_probability,
                point_branches,
            })
        };
        let mut outcomes = Vec::with_capacity(outcome_count);
        for (at, &(other_lots, other_probability)) in other_law.iter().enumerate() {
            if other_probability.upper <= 0.0 { continue; }
            let point = other_branches.as_ref().and_then(|branches| branches.get(at)).map(|&(mass, _)| mass);
            for (probability, effect) in cell.outcomes() {
                let probability = if reached_other.is_some() {
                    probability.mul(other_probability)?.probability()?
                } else {
                    probability
                };
                outcomes.push(outcome_of(probability, effect, other_lots, point)?);
            }
        }
        if let Some(data) = &mut forecast_data {
            data.rows.push((row.probability, data.branches.len()));
        }
        Ok(InventoryReviewRow { probability: row.probability, outcomes, fill_reward: None, fill_tails: None })
    }).collect::<Result<Vec<_>>>()?;
    let valuation = InventoryState::from_review_scored(
        input.inventory_lots, lattice, &reviews, &review.law, source_remaining, disposal, constraints, work,
    )?;
    if let Some((output, data)) = forecast.zip(forecast_data) {
        *output = data;
    }
    Ok(valuation)
}

/// The hazards of one market state, with the first-arrival integrals of
/// each time segment memoized across the live order configurations at a cut.
pub(super) struct InventoryReviewKernel {
    hazards: Hazards,
    features: Vec<f64>,
    baseline_parameters: Vec<(f64, Vec<f64>)>,
    memory_h: Vec<Vec<f64>>,
    memory_error_by_decay: Vec<f64>,
    excitation: Vec<Vec<Vec<f64>>>,
    channels: usize,
    cache: std::collections::HashMap<(u64, u64), Integrals>,
    boundaries: std::collections::HashMap<u64, HazardBoundary>,
    quantity_laws: Vec<AggregateQuantityLaw>,
    /// Point hazards of the same step, when the evidence identifies them.
    point: Option<PointHazards>,
    point_cache: std::collections::HashMap<(u64, u64), PointIntegrals>,
    /// Conditional price response at this cut's memory (K1), and the
    /// published response it was read from (None: none was supplied).
    point_prices: Option<PointPrices>,
    price_response: Option<crate::joint::response::PriceResponse>,
}

/// The published response read at one cut: cᵀΦ(L) once, Ψ(L; h_t), and
/// each channel's quantity law weighted by its class mark. No row forms a
/// response of its own.
struct PointPrices {
    /// cᵀΦ(L), by memory coordinate (channel·K + decay).
    response: Vec<f64>,
    beta: Vec<f64>,
    /// M̃ at the cut: mid + Ψ(L; h_t), ticks.
    reference_ticks: f64,
    /// Ψ(L; h_t), ticks.
    base_ticks: f64,
    /// Per channel, the law of the service quantity S of one aggregate
    /// trade weighted by d_i(S) + ḡ_i(S)·e_i, from the classes of the
    /// published response (`joint::response::ClassKey`, keyed on the trade's
    /// ordinary quantity with a class of none): the mean price change of a
    /// trade row before it is split by its touch outcome.
    impact: Vec<ServicePmf>,
    /// The same joint law split by the touch outcome of the trade, at
    /// measure 2·channel + changed: P(touch unchanged / changed | channel),
    /// and the service law and its mark weights conditional on each.
    branch_mass: Vec<f64>,
    branch_service: Vec<ServicePmf>,
    branch_impact: Vec<ServicePmf>,
}

impl PointPrices {
    /// None (Unknown) without a response published for this market law.
    fn new(input: &KernelInput<'_>) -> Option<Self> {
        let source = input.price_response?;
        if source.market_parameters_sha256 != input.law.parameters_sha256 {
            return None;
        }
        let operator = source.operator(&input.law.parameters).ok()?;
        let beta = input.law.parameters.beta.clone();
        // The row at L was formed with the operator, on the Learner thread.
        let response = operator.horizon_row().to_vec();
        let base_ticks = operator.decayed(&response, input.memory_h, &beta, 0.0).ok()?;
        let mid_ticks = (input.touch.bid_ticks as f64 + input.touch.ask_ticks as f64) / 2.0;
        // The trade rows of every review carry every channel's marks, so a
        // class with mass but no attributed mark or touch outcome leaves the
        // point rows without a price (Unknown). The published response
        // still serves what reads only the event marks (the operator Ψ).
        if source.classes.iter().flatten().any(|class| !class.marked()) {
            return None;
        }
        // The class law conditioned on the visible state at the cut.
        let service = input.law.parameters.channels.iter().zip(&source.classes).enumerate()
            .map(|(index, (channel, classes))| ServicePmf::joint(
                &channel.marks, classes, &source.class_probabilities(index, input.features)?,
            )).collect::<Option<Vec<_>>>()?;
        let impact = service.iter().enumerate().map(|(channel, law)| {
            let excitation = operator.excited(&response, channel, &beta).ok()?;
            // Every class with mass is a class of the response by construction.
            Some(law.weighted(|lots| source.class_of(channel, lots)
                .map_or(0.0, |class| class.jump_ticks + class.excitation_strength * excitation)))
        }).collect::<Option<Vec<_>>>()?;
        // P(touch changes | class) is a class mark like the price mark.
        let (mut branch_mass, mut branch_service, mut branch_impact) = (Vec::new(), Vec::new(), Vec::new());
        for (channel, law) in service.iter().enumerate() {
            let excitation = operator.excited(&response, channel, &beta).ok()?;
            for changed in [false, true] {
                let outcome = |lots: i64| source.class_of(channel, lots).and_then(|class| class.touch_change())
                    .map_or(0.0, |change| if changed { change } else { 1.0 - change });
                let conditional = law.weighted(outcome);
                let mass = conditional.tail(0);
                let scale = if mass > 0.0 { 1.0 / mass } else { 0.0 };
                branch_mass.push(mass);
                branch_impact.push(law.weighted(|lots| scale * outcome(lots) * source.class_of(channel, lots)
                    .map_or(0.0, |class| class.jump_ticks + class.excitation_strength * excitation)));
                branch_service.push(conditional.weighted(|_| scale));
            }
        }
        (base_ticks.is_finite() && service.len() == input.law.parameters.channels.len())
            .then(|| Self {
                response, beta, reference_ticks: mid_ticks + base_ticks, base_ticks, impact,
                branch_mass, branch_service, branch_impact,
            })
    }

    fn price(&self, memory_h: &[Vec<f64>], touch: &Touch, row: &StepRow, elapsed: f64) -> Result<PointPrice> {
        let decays = self.beta.len();
        let mut carried = -self.base_ticks;
        for (k, &decay) in self.beta.iter().enumerate() {
            let factor = (-decay * elapsed).exp();
            for (j, channel) in memory_h.iter().enumerate() {
                carried += self.response[j * decays + k] * factor * channel[k];
            }
        }
        let (carried_ticks, change_ticks) = match (row.event, row.aggregate_channel) {
            (EventTag::AggregateTrade { .. }, Some(channel)) => {
                let impact = self.impact.get(channel).ok_or("price response lacks the row's channel")?;
                // The mean over the whole joint law, the class of no
                // ordinary quantity included.
                (carried, impact.tail(0) + carried)
            }
            (EventTag::AggregateTrade { .. }, None) => return Err("aggregate trade row lacks its channel".into()),
            (EventTag::TouchShift { .. }, _) => {
                let shift = ((row.bid_after_ticks + row.ask_after_ticks) - (touch.bid_ticks + touch.ask_ticks)) as f64 / 2.0;
                (shift + carried, shift + carried)
            }
            (EventTag::Horizon, _) => (carried, carried),
        };
        if !(change_ticks.is_finite() && carried_ticks.is_finite()) {
            return Err("conditional price response overflow".into());
        }
        Ok(PointPrice { change_ticks, carried_ticks })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ServiceTailKey {
    channel: usize,
    front_bits: [u64; 2],
    service_bits: [u64; 2],
}

impl ServiceTailKey {
    fn new(channel: usize, ahead: Interval, service: Interval) -> Self {
        Self {
            channel,
            front_bits: [ahead.lower.to_bits(), ahead.upper.to_bits()],
            service_bits: [service.lower.to_bits(), service.upper.to_bits()],
        }
    }
}
impl InventoryReviewKernel {
    pub(super) fn new(input: &KernelInput<'_>, work: &mut dyn SolverWork) -> Result<Self> {
        let order_validation_work = input.orders.len()
            .saturating_mul(usize::BITS as usize);
        work.charge(order_validation_work)?;
        reserve_solver_items::<u64>(work, input.orders.len())?;
        input.validate()?;
        let p = &input.law.parameters;
        let n = p.channels.len();
        let beta_count = p.beta.len();
        let coefficient_count = n.saturating_mul(beta_count);
        let memory_values = input.memory_h.iter().map(|row| row.len()).sum::<usize>();
        let excitation_rows = p.excitation.iter().map(|channel| channel.len()).sum::<usize>();
        let excitation_values = p.excitation.iter().flat_map(|channel| channel.iter())
            .map(|row| row.len()).sum::<usize>();
        let weight_values = p.channels.iter().map(|channel| channel.weights.len()).sum::<usize>();
        let mark_bins = p.channels.iter().map(|channel| channel.marks.bins.len()).sum::<usize>();
        let work_units = n.saturating_mul(input.features.len())
            .saturating_add(excitation_values)
            .saturating_add(mark_bins)
            .saturating_add(input.orders.len());
        work.charge(work_units)?;
        reserve_solver_buffers(work, &[
            (n, std::mem::size_of::<Interval>()),
            (n, std::mem::size_of::<Vec<Interval>>()),
            (coefficient_count, std::mem::size_of::<Interval>()),
            (beta_count, std::mem::size_of::<f64>()),
            (input.features.len(), std::mem::size_of::<f64>()),
            (input.memory_h.len(), std::mem::size_of::<Vec<f64>>()),
            (memory_values, std::mem::size_of::<f64>()),
            (input.memory_error_by_decay.len(), std::mem::size_of::<f64>()),
            (n, std::mem::size_of::<(f64, Vec<f64>)>()),
            (weight_values, std::mem::size_of::<f64>()),
            (p.excitation.len(), std::mem::size_of::<Vec<Vec<f64>>>()),
            (excitation_rows, std::mem::size_of::<Vec<f64>>()),
            (excitation_values, std::mem::size_of::<f64>()),
            (n, std::mem::size_of::<AggregateQuantityLaw>()),
            (mark_bins, std::mem::size_of::<crate::joint::hawkes::MarkBin>()),
        ])?;
        let baseline = p.channels.iter().map(|channel| {
            let predictor = channel.weights.iter().zip(input.features).try_fold(
                Interval::point(0.0),
                |sum, (&weight, &feature)| sum.add(Interval::point(feature).scale(weight)?),
            )?;
            sigmoid_enclosure(predictor)?.scale(channel.cap)?.clamp(0.0, channel.cap)
        }).collect::<Result<Vec<_>>>()?;
        // The point baseline: the same logistic at the cut's covariates.
        let baseline_points = p.channels.iter().map(|channel| {
            let predictor: f64 = channel.weights.iter().zip(input.features).map(|(&weight, &feature)| weight * feature).sum();
            let logistic = if predictor >= 0.0 {
                1.0 / (1.0 + (-predictor).exp())
            } else {
                predictor.exp() / (1.0 + predictor.exp())
            };
            (logistic * channel.cap).clamp(0.0, channel.cap)
        }).collect::<Vec<_>>();
        // λ_i(u) = b_i + Σ_k c_ik e^{−β_k u}.
        let mut coefficients = vec![vec![Interval::point(0.0); p.beta.len()]; n];
        // The point memory is the filter's observed state; the decaying
        // formation residual stays in the enclosure only.
        let mut coefficient_points = vec![vec![0.0_f64; p.beta.len()]; n];
        for (i, row) in p.excitation.iter().enumerate() {
            for (j, a) in row.iter().enumerate() {
                for (k, v) in a.iter().enumerate() {
                    let observed = Interval::point(input.memory_h[j][k]);
                    let omitted = Interval::new(0.0, input.memory_error_by_decay[k])?;
                    coefficients[i][k] = coefficients[i][k].add(observed.add(omitted)?.scale(*v)?)?
                        .max(Interval::point(0.0));
                    coefficient_points[i][k] = (coefficient_points[i][k] + input.memory_h[j][k] * v).max(0.0);
                }
            }
        }
        let quantity_laws = p.channels.iter().map(|channel| AggregateQuantityLaw::new(&channel.marks))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            hazards: Hazards {
                baseline,
                coefficients,
                beta: p.beta.clone(),
                shift: [
                    input.execution.touch_shift_rates[0],
                    input.execution.touch_shift_rates[1],
                ],
            },
            features: input.features.to_vec(),
            baseline_parameters: p.channels.iter().map(|channel| (channel.cap, channel.weights.clone())).collect(),
            channels: n,
            memory_h: input.memory_h.to_vec(),
            memory_error_by_decay: input.memory_error_by_decay.to_vec(),
            excitation: p.excitation.clone(),
            cache: std::collections::HashMap::new(),
            boundaries: std::collections::HashMap::new(),
            point_prices: PointPrices::new(input),
            price_response: input.price_response.cloned(),
            quantity_laws,
            point: PointHazards::new(input, &baseline_points, &coefficient_points),
            point_cache: std::collections::HashMap::new(),
        })
    }
    /// Whether `input` shares this kernel's market state and laws.
    fn matches(&self, input: &KernelInput<'_>) -> bool {
        let p = &input.law.parameters;
        p.channels.len() == self.channels
            && p.beta == self.hazards.beta
            && input.execution.touch_shift_rates == self.hazards.shift
            && self.point.as_ref().map(|point| (point.shift, point.up_fraction))
                == PointHazards::shift_law(input.execution)
            && input.features == self.features.as_slice()
            && p.channels.iter().zip(&self.baseline_parameters)
                .all(|(channel, (cap, weights))| channel.cap == *cap && channel.weights.as_slice() == weights.as_slice())
            && input.memory_h == self.memory_h
            && input.memory_error_by_decay == self.memory_error_by_decay
            && p.excitation == self.excitation
            && p.channels.iter().map(|channel| &channel.marks)
                .eq(self.quantity_laws.iter().map(|law| &law.marks))
            && input.price_response == self.price_response.as_ref()
    }
    fn cache_integrals(
        &mut self, a: f64, b: f64, work: &mut dyn SolverWork,
    ) -> Result<()> {
        let key = (a.to_bits(), b.to_bits());
        if self.cache.contains_key(&key) {
            return Ok(());
        }
        let missing_boundaries = [a, b].into_iter()
            .filter(|time| !self.boundaries.contains_key(&time.to_bits()))
            .count();
        let channels = self.hazards.baseline.len();
        let decays = self.hazards.beta.len();
        let per_boundary = channels.saturating_mul(decays.saturating_mul(4).saturating_add(4))
            .saturating_add(decays.saturating_mul(3))
            .saturating_add(1);
        let work_units = per_boundary.saturating_mul(missing_boundaries)
            .saturating_add(channels.saturating_mul(decays.saturating_mul(2)));
        work.charge(work_units)?;
        if missing_boundaries > 0 {
            reserve_solver_items::<(u64, HazardBoundary)>(work, missing_boundaries)?;
        }
        reserve_solver_items::<((u64, u64), Integrals)>(work, 1)?;
        let boundary_values = decays.saturating_add(channels)
            .saturating_mul(missing_boundaries);
        let arrival_sources = channels.saturating_add(2);
        reserve_solver_buffers(work, &[
            (boundary_values, std::mem::size_of::<Interval>()),
            (arrival_sources, std::mem::size_of::<Interval>()),
            (arrival_sources, std::mem::size_of::<(Interval, Interval)>()),
            (channels, std::mem::size_of::<(Interval, Interval)>()),
        ])?;
        for time in [a, b] {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.boundaries.entry(time.to_bits()) {
                entry.insert(self.hazards.boundary(time)?);
            }
        }
        let integrals = self.hazards.first_arrival(a, b, &self.boundaries[&key.0], &self.boundaries[&key.1])?;
        self.cache.insert(key, integrals);
        Ok(())
    }

    /// Point first-arrival integrals of one segment, memoized like the
    /// enclosures; None when the evidence leaves the point hazards Unknown.
    fn point_integrals(&mut self, a: f64, b: f64, work: &mut dyn SolverWork) -> Result<Option<PointIntegrals>> {
        let Some(point) = &self.point else { return Ok(None) };
        let key = (a.to_bits(), b.to_bits());
        if let Some(integrals) = self.point_cache.get(&key) {
            return Ok(Some(integrals.clone()));
        }
        reserve_solver_items::<((u64, u64), PointIntegrals)>(work, 1)?;
        reserve_solver_items::<(f64, f64)>(work, self.channels.saturating_add(2))?;
        let integrals = point.integrals(a, b, work)?;
        self.point_cache.insert(key, integrals.clone());
        Ok(Some(integrals))
    }

    fn review_rows(
        &mut self, input: &KernelInput<'_>, earliest_deadline: f64, work: &mut dyn SolverWork,
    ) -> Result<Vec<StepRow>> {
        self.review_rows_at_service(input, earliest_deadline, true, work)
    }

    /// First-arrival rows whose deadline lies anywhere in
    /// [earliest, horizon]. Over a fixed market law an arrival bucket gains
    /// mass as the deadline moves right and the no-arrival branch loses it.
    pub(super) fn structural_rows(
        &mut self, input: &KernelInput<'_>, earliest: f64, work: &mut dyn SolverWork,
    ) -> Result<Vec<StepRow>> {
        let horizon = input.horizon_seconds;
        if !(earliest > 0.0 && earliest <= horizon) {
            return Err("invalid resting review deadline support".into());
        }
        let mut rows = self.review_rows_at_service(input, earliest, false, work)?;
        if earliest < horizon {
            work.charge(rows.len())?;
            let survival = match self.boundaries.get(&earliest.to_bits()) {
                Some(boundary) => boundary.survival,
                None => self.hazards.boundary(earliest)?.survival,
            };
            let deadline = Interval::new(earliest, horizon)?;
            for row in &mut rows {
                row.point = None;
                if row.event == EventTag::Horizon {
                    row.probability = Interval::new(row.probability.lower, survival.upper)?;
                    row.elapsed_seconds = deadline;
                    row.time_support_seconds = deadline;
                } else if row.time_support_seconds.upper > earliest {
                    row.probability = Interval::new(0.0, row.probability.upper)?;
                    row.elapsed_seconds = row.time_support_seconds;
                }
            }
        }
        Ok(rows)
    }

    /// The structural same-price FIFO tail P(S ≥ A + lots) on one aggregate
    /// channel, capped by the physical quantity tail.
    pub(super) fn structural_tail(&self, channel: usize, ahead: Interval, lots: i64) -> Result<Interval> {
        let quantities = self.quantity_laws.get(channel).ok_or("resting channel outside the market law")?;
        structural_service_tail(quantities, ServiceTailKey::new(channel, ahead, Interval::point(1.0)), lots)?
            .clamp(0.0, quantities.tail(lots)?.upper)
            .map_err(|_| "Unknown: structural service contradicts physical quantity support")?
            .probability()
    }

    fn review_rows_at_service(
        &mut self, input: &KernelInput<'_>, earliest_deadline: f64,
        include_structural_execution: bool, work: &mut dyn SolverWork,
    ) -> Result<Vec<StepRow>> {
        input.validate()?;
        if !self.matches(input) {
            return Err("kernel input does not share the review's market state".into());
        }
        let horizon = input.horizon_seconds;
        work.charge(ARRIVAL_BOUNDARIES_NS.len().saturating_add(3))?;
        reserve_solver_items::<f64>(work, ARRIVAL_BOUNDARIES_NS.len().saturating_add(3))?;
        let mut breaks: Vec<_> = ARRIVAL_BOUNDARIES_NS.into_iter()
            .map(|ns| ns as f64 / 1e9)
            .filter(|&seconds| seconds < horizon)
            .collect();
        breaks.push(0.0);
        if earliest_deadline < horizon {
            breaks.push(earliest_deadline);
        }
        breaks.push(horizon);
        let sort_work = breaks.len().saturating_mul(usize::BITS as usize);
        work.charge(sort_work)?;
        breaks.sort_by(|a, b| a.partial_cmp(b).expect("finite breakpoints"));
        breaks.dedup();

        let side_orders = input.orders.len();
        work.charge(side_orders.saturating_mul(4).saturating_add(1))?;
        let ladder_capacity = side_orders.saturating_mul(2);
        reserve_solver_items::<(usize, i64, Interval)>(work, ladder_capacity)?;
        reserve_solver_items::<Fill>(work, ladder_capacity)?;
        let bids = Ladder::build(input, 1)?;
        let asks = Ladder::build(input, -1)?;
        let bid_fills = bids.fill_support();
        let ask_fills = asks.fill_support();
        let rows_per_segment = self.quantity_laws.len().saturating_add(4);
        let row_capacity = breaks.windows(2).count().saturating_mul(rows_per_segment)
            .saturating_add(1);
        reserve_solver_items::<StepRow>(work, row_capacity)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(row_capacity)
            .map_err(|error| format!("review row allocation failed: {error}"))?;
        let reward_base = RewardContext::from_input(input);
        // The modeled arrivals do not identify the change in the official Mark.
        let mark_change = input.mark_support_ticks.sub(input.touch.mark_ticks)?;
        for segment in breaks.windows(2) {
            let (a, b) = (segment[0], segment[1]);
            if b <= a {
                continue;
            }
            let row_work = rows_per_segment.saturating_mul(
                input.orders.len().saturating_add(self.quantity_laws.len()).saturating_add(1),
            );
            work.charge(row_work)?;
            self.cache_integrals(a, b, work)?;
            let point_integrals = self.point_integrals(a, b, work)?;
            let integrals = &self.cache[&(a.to_bits(), b.to_bits())];
            // Same-price aggregate notifications on each channel.
            for channel in 0..self.quantity_laws.len() {
                let aggressor = input.law.aggressor_of_channel(channel)?;
                let (ladder, fills) = if aggressor < 0 { (&bids, &bid_fills) } else { (&asks, &ask_fills) };
                let (probability, elapsed) = integrals.channel(channel, a, b);
                if probability.upper <= 0.0 {
                    continue;
                }
                if rows.len() == rows.capacity() {
                    work.charge(1)?;
                    reserve_solver_items::<StepRow>(work, 1)?;
                    rows.try_reserve_exact(1)
                        .map_err(|error| format!("review row allocation failed: {error}"))?;
                }
                // No private evidence: the public same-price FIFO law values
                // a single order on this side directly (structural service).
                let execution = match ladder.own.as_slice() {
                    [(order, _, _)] if include_structural_execution
                        && fills.iter().any(|fill| fill.order == *order && fill.lots.upper >= 1.0) => Some(*order),
                    _ => None,
                };
                let mut reward = reward_base.row(
                    &input.orders,
                    &[],
                    mark_change,
                    elapsed,
                    Interval::new(a, b)?,
                )?;
                for at_price in fills.chunk_by(|a, b| {
                    input.orders[a.order].price_ticks == input.orders[b.order].price_ticks
                }) {
                    let (minimum, maximum) =
                        fill_total_bounds(&input.orders, at_price)?;
                    let aggregate = Fill {
                        order: at_price[0].order,
                        lots: Interval::from_integer(i128::from(minimum))
                            .hull(Interval::from_integer(i128::from(maximum))),
                    };
                    let conditional = reward_base.row(
                        &input.orders, &[aggregate], mark_change, elapsed, Interval::new(a, b)?,
                    )?;
                    reward = reward.hull(&conditional)?;
                }
                reserve_solver_items::<Fill>(work, fills.len())?;
                rows.push(StepRow {
                    event: EventTag::AggregateTrade { aggressor },
                    probability,
                    elapsed_seconds: elapsed,
                    time_support_seconds: Interval::new(a, b)?,
                    reward,
                    fills: fills.to_vec(),
                    execution,
                    shared_fill_moments: None,
                    aggregate_channel: Some(channel),
                    mark_change_ticks: mark_change,
                    trade_lot_support: Some((1, None)),
                    bid_after_ticks: input.touch.bid_ticks,
                    ask_after_ticks: input.touch.ask_ticks,
                    measure: None,
                    touch_changed: false,
                    point: point_integrals.as_ref()
                        .map(|point| PointIntegrals::row(&point.channels[channel], a, b)),
                });
            }
            // Touch shifts on each side.
            for side_index in 0..2 {
                let side: i8 = if side_index == 0 { 1 } else { -1 };
                let (probability, elapsed) = integrals.shift(side_index, a, b);
                if probability.upper <= 0.0 {
                    continue;
                }
                let spread = input.touch.spread_ticks();
                let up_fraction = if spread <= 1 {
                    Interval::point(0.0)
                } else {
                    input.execution.touch_shift_up_fraction[side_index]
                };
                let point_up = match &self.point {
                    _ if spread <= 1 => Some(0.0),
                    Some(point) => Some(point.up_fraction[side_index]),
                    None => None,
                };
                let point_shift = point_integrals.as_ref().zip(point_up)
                    .map(|(point, up)| (PointIntegrals::row(&point.shifts[side_index], a, b), up));
                for up in [true, false] {
                    let fraction = if up {
                        up_fraction
                    } else {
                        Interval::point(1.0).sub(up_fraction)?
                    };
                    let row_probability = probability.mul(fraction)?.probability()?;
                    if row_probability.upper <= 0.0 {
                        continue;
                    }
                    if rows.len() == rows.capacity() {
                        work.charge(1)?;
                        reserve_solver_items::<StepRow>(work, 1)?;
                        rows.try_reserve_exact(1)
                            .map_err(|error| format!("review row allocation failed: {error}"))?;
                    }
                    let gap = input.touch.next_gap_ticks[side_index];
                    let (bid_after, ask_after) = {
                        let mut bid = input.touch.bid_ticks;
                        let mut ask = input.touch.ask_ticks;
                        let delta = if up { 1 } else { -gap };
                        if side > 0 {
                            bid += delta;
                        } else {
                            ask -= delta;
                        }
                        (bid, ask)
                    };
                    let reward = reward_base.row(
                        &input.orders,
                        &[],
                        mark_change,
                        elapsed,
                        Interval::new(a, b)?,
                    )?;
                    rows.push(StepRow {
                        event: EventTag::TouchShift { side, up },
                        probability: row_probability,
                        elapsed_seconds: elapsed,
                        time_support_seconds: Interval::new(a, b)?,
                        reward,
                        fills: Vec::new(),
                        execution: None,
                        shared_fill_moments: None,
                        aggregate_channel: None,
                        mark_change_ticks: mark_change,
                        trade_lot_support: None,
                        bid_after_ticks: bid_after,
                        ask_after_ticks: ask_after,
                        measure: None,
                        touch_changed: false,
                        point: point_shift.map(|(row, up_share)| PointRow {
                            probability: row.probability * if up { up_share } else { 1.0 - up_share },
                            elapsed_seconds: row.elapsed_seconds,
                            price: None,
                        }),
                    });
                }
            }
        }
        // Nothing by the horizon.
        if rows.len() == rows.capacity() {
            work.charge(1)?;
            reserve_solver_items::<StepRow>(work, 1)?;
            rows.try_reserve_exact(1)
                .map_err(|error| format!("review row allocation failed: {error}"))?;
        }
        let survival = match self.boundaries.get(&horizon.to_bits()) {
            Some(boundary) => boundary.survival,
            None => self.hazards.boundary(horizon)?.survival,
        };
        let elapsed = Interval::point(horizon);
        let reward = reward_base.row(
            &input.orders,
            &[],
            mark_change,
            elapsed,
            elapsed,
        )?;
        let point_survival = self.point.as_ref()
            .map(|point| PointRow { probability: point.survival(horizon), elapsed_seconds: horizon, price: None });
        rows.push(StepRow {
            point: point_survival,
            event: EventTag::Horizon,
            probability: survival,
            elapsed_seconds: elapsed,
            time_support_seconds: elapsed,
            reward,
            fills: Vec::new(),
            execution: None,
            shared_fill_moments: None,
            aggregate_channel: None,
            mark_change_ticks: mark_change,
            trade_lot_support: None,
            bid_after_ticks: input.touch.bid_ticks,
            ask_after_ticks: input.touch.ask_ticks,
            measure: None,
            touch_changed: false,
        });
        // The conditional price of every point row at this cut's memory.
        if let Some(prices) = &self.point_prices {
            work.charge(rows.len().saturating_mul(prices.response.len()))?;
            for row in rows.iter_mut() {
                let Some(elapsed) = row.point.map(|point| point.elapsed_seconds) else { continue };
                let price = prices.price(&self.memory_h, &input.touch, row, elapsed)?;
                if let Some(point) = row.point.as_mut() {
                    point.price = Some(price);
                }
            }
            // A trade row is two event nodes (final design §5): the touch
            // unchanged after the trade, or changed with it, each with its
            // own service quantity law and price change, split here once for
            // every consumer. The enclosure keeps its bounds scaled by the
            // published branch mass.
            work.charge(rows.len().saturating_mul(2))?;
            reserve_solver_items::<StepRow>(work, rows.len())?;
            let mut split = Vec::with_capacity(rows.len().saturating_mul(2));
            for row in rows.drain(..) {
                let (EventTag::AggregateTrade { .. }, Some(channel)) = (row.event, row.aggregate_channel) else {
                    split.push(row);
                    continue;
                };
                for changed in [false, true] {
                    let measure = 2 * channel + usize::from(changed);
                    let mass = *prices.branch_mass.get(measure).ok_or("price response lacks the row's channel")?;
                    if mass <= 0.0 {
                        continue;
                    }
                    let mut branch = row.clone();
                    branch.probability = row.probability.scale(mass)?.probability()?;
                    branch.measure = Some(measure);
                    branch.touch_changed = changed;
                    if let Some(point) = branch.point.as_mut() {
                        point.probability *= mass;
                        if let Some(price) = point.price.as_mut() {
                            price.change_ticks = prices.branch_impact[measure].tail(0) + price.carried_ticks;
                        }
                    }
                    split.push(branch);
                }
            }
            rows = split;
        } else if rows.iter().any(|row| matches!(row.event, EventTag::AggregateTrade { .. }) && row.probability.upper > 0.0) {
            // Without the published joint law a trade row cannot be split by
            // its touch outcome, and the touch shifts leave out the changes
            // of trade milliseconds (they belong to the trade's node): an
            // unsplit row would keep every order past a change the law
            // counts nowhere. No path values such a review.
            return Err("Unknown: no published joint law splits the review's trade rows by their touch outcome".into());
        }
        // The rows enclose the law: their total mass must contain 1.
        validate_mixture_mass_iter(rows.iter().map(|row| (row.probability, ())))?;
        Ok(rows)
    }
}

impl KernelInput<'_> {
    fn validate(&self) -> Result<()> {
        self.mark_variation.validate()?;
        let p = &self.law.parameters;
        if self.memory_h.len() != p.channels.len()
            || self.memory_error_by_decay.len() != p.beta.len()
            || self.memory_error_by_decay.iter().any(|error| !error.is_finite() || *error < 0.0)
            || self
                .memory_h
                .iter()
                .any(|h| h.len() != p.beta.len() || h.iter().any(|v| !v.is_finite() || *v < 0.0))
            || self.features.len() != p.channels[0].weights.len()
            || self.features.iter().any(|f| !f.is_finite())
            || !self.horizon_seconds.is_finite()
            || self.horizon_seconds <= 0.0
            || !self.money_per_lot_tick.is_finite()
            || self.money_per_lot_tick <= 0.0
            || !self.maker_fee_rate.is_finite()
            || !self.capital_money.is_finite()
            || self.capital_money < 0.0
            || !self.requests.is_finite()
            || self.requests < 0.0
            || self.touch.bid_ticks >= self.touch.ask_ticks
            || self.touch.mark_ticks.validate().is_err()
            || self.touch.mark_ticks.lower <= 0.0
            || self.touch.mark_floor_ticks <= 0
            || self.touch.margin_mark_atoms <= 0
        {
            return Err("invalid kernel input".into());
        }
        let mut identities = std::collections::BTreeSet::new();
        for order in &self.orders {
            order.ahead_lots.validate()?;
            if !identities.insert(order.key.id) {
                return Err("multiple resting generations of an order in the same state".into());
            }
            if ![-1, 1].contains(&order.side)
                || order.price_ticks <= 0
                || order.remaining_lots < 0
                || order.ahead_lots.lower < 0.0
                || (order.side > 0 && order.price_ticks >= self.touch.ask_ticks)
                || (order.side < 0 && order.price_ticks <= self.touch.bid_ticks)
            {
                return Err("kernel order crosses the touch or is malformed".into());
            }
        }
        Ok(())
    }
}

/// The competing hazards of one step with frozen covariates.
struct Hazards {
    baseline: Vec<Interval>,
    coefficients: Vec<Vec<Interval>>,
    beta: Vec<f64>,
    shift: [Interval; 2],
}

struct HazardBoundary {
    decay: Vec<Interval>,
    rates: Vec<Interval>,
    survival: Interval,
}
/// First-arrival integrals of one segment, by source.
struct Integrals {
    /// (∫ λ_e S, ∫ u λ_e S) per channel, each an enclosure.
    channels: Vec<(Interval, Interval)>,
    shifts: [(Interval, Interval); 2],
}
impl Integrals {
    fn channel(&self, channel: usize, a: f64, b: f64) -> (Interval, Interval) {
        conditional_time(self.channels[channel], a, b)
    }
    fn shift(&self, side: usize, a: f64, b: f64) -> (Interval, Interval) {
        conditional_time(self.shifts[side], a, b)
    }
}
/// (probability, conditional elapsed time) from (∫λS, ∫uλS) over [a, b].
fn conditional_time((mass, moment): (Interval, Interval), a: f64, b: f64) -> (Interval, Interval) {
    let probability = Interval {
        lower: mass.lower.max(0.0),
        upper: mass.upper.max(0.0),
    };
    // Each source's hazard and the joint survival are nonincreasing.
    // A decreasing density on this interval has mean at most its midpoint.
    let midpoint_upper = a.midpoint(b).next_up().min(b);
    let elapsed = if probability.lower > 0.0 {
        let lower = (moment.lower / probability.upper).next_down().clamp(a, midpoint_upper);
        let upper = (moment.upper / probability.lower).next_up().clamp(a, midpoint_upper);
        Interval {
            lower: lower.min(upper),
            upper: lower.max(upper),
        }
    } else {
        Interval { lower: a, upper: midpoint_upper }
    };
    (probability, elapsed)
}

/// The point hazards of one step with frozen covariates (#407 K1): the
/// same analytic Hawkes intensities λ_i(u) = μ_i + Σ_k c_ik e^{−β_k u} at the
/// point baseline and the filter's memory state, and the touch-shift rates
/// and up shares at their evidence estimates (counts over covered exposure).
struct PointHazards {
    baseline: Vec<f64>,
    coefficients: Vec<Vec<f64>>,
    beta: Vec<f64>,
    shift: [f64; 2],
    up_fraction: [f64; 2],
}

/// Point first-arrival mass ∫ λ S and first time moment ∫ u λ S of one
/// segment, per aggregate channel and per touch-shift side.
#[derive(Clone)]
struct PointIntegrals {
    channels: Vec<(f64, f64)>,
    shifts: [(f64, f64); 2],
}

impl PointIntegrals {
    fn row(&(mass, moment): &(f64, f64), a: f64, b: f64) -> PointRow {
        let elapsed_seconds = if mass > 0.0 { (moment / mass).clamp(a, b) } else { a };
        PointRow { probability: mass, elapsed_seconds, price: None }
    }
}

impl PointHazards {
    /// The touch-shift rate and up share of each side at their counts over
    /// the covered touch exposure; Unknown (None) without exposure. A side
    /// without shifts has rate zero, so its up share carries no mass.
    fn shift_law(execution: &ExecutionLaw) -> Option<([f64; 2], [f64; 2])> {
        let evidence = &execution.evidence;
        let exposure = evidence.touch_exposure_seconds;
        if !exposure.is_finite() || exposure <= 0.0 {
            return None;
        }
        let rate = |side: usize| evidence.touch_shifts[side] as f64 / exposure;
        let up = |side: usize| match evidence.touch_shifts[side] {
            0 => 0.0,
            shifts => evidence.touch_shift_up[side] as f64 / shifts as f64,
        };
        Some(([rate(0), rate(1)], [up(0), up(1)]))
    }

    fn new(input: &KernelInput<'_>, baseline: &[f64], coefficients: &[Vec<f64>]) -> Option<Self> {
        let (shift, up_fraction) = Self::shift_law(input.execution)?;
        let beta = input.law.parameters.beta.clone();
        if baseline.iter().chain(coefficients.iter().flatten()).chain(&shift)
            .any(|value| !value.is_finite() || *value < 0.0)
            || beta.iter().any(|value| !value.is_finite() || *value <= 0.0)
        {
            // The enclosure path stands; only the point law is Unknown.
            return None;
        }
        Some(Self { baseline: baseline.to_vec(), coefficients: coefficients.to_vec(), beta, shift, up_fraction })
    }

    /// Λ(u) = (Σμ + Σν) u + Σ_k C_k (1 − e^{−β_k u}) / β_k from the cut.
    fn compensator(&self, time: f64) -> f64 {
        let rate: f64 = self.baseline.iter().sum::<f64>() + self.shift[0] + self.shift[1];
        let excitation: f64 = self.beta.iter().enumerate().map(|(k, &beta)| {
            let total: f64 = self.coefficients.iter().map(|row| row[k]).sum();
            total * (-(-beta * time).exp_m1()) / beta
        }).sum();
        rate * time + excitation
    }

    fn survival(&self, time: f64) -> f64 {
        (-self.compensator(time)).exp()
    }

    /// The basis integrals ∫ φ_m S and ∫ u φ_m S over [a, b] with φ_0 = 1,
    /// φ_k = e^{−β_k u}, combined into each source's mass and moment.
    fn integrals(&self, a: f64, b: f64, work: &mut dyn SolverWork) -> Result<PointIntegrals> {
        let decays = self.beta.len();
        // Every basis value is at most S(a), times u ≤ b for the moments.
        let start = self.survival(a);
        let mut scales = vec![start; decays + 1];
        scales.extend(std::iter::repeat_n(start * b, decays + 1));
        let basis = gauss_kronrod(a, b, &scales, work, &mut |time, values: &mut [f64]| {
            let survival = self.survival(time);
            values[0] = survival;
            values[decays + 1] = time * survival;
            for (k, &beta) in self.beta.iter().enumerate() {
                let weighted = (-beta * time).exp() * survival;
                values[k + 1] = weighted;
                values[decays + 2 + k] = time * weighted;
            }
        })?;
        let source = |baseline: f64, coefficients: &[f64]| -> (f64, f64) {
            let mut mass = baseline * basis[0];
            let mut moment = baseline * basis[decays + 1];
            for (k, &coefficient) in coefficients.iter().enumerate() {
                mass += coefficient * basis[k + 1];
                moment += coefficient * basis[decays + 2 + k];
            }
            (mass.max(0.0), moment.max(0.0))
        };
        let none = vec![0.0; decays];
        Ok(PointIntegrals {
            channels: self.baseline.iter().zip(&self.coefficients)
                .map(|(&baseline, row)| source(baseline, row)).collect(),
            shifts: [source(self.shift[0], &none), source(self.shift[1], &none)],
        })
    }
}

/// Kronrod 15-point nodes and weights on [−1, 1] with the embedded 7-point
/// Gauss weights (the standard QUADPACK qk15 rule).
const KRONROD_NODES: [f64; 8] = [
    0.991_455_371_120_812_639_206_854_697_526_329, 0.949_107_912_342_758_524_526_189_684_047_851,
    0.864_864_423_359_769_072_789_712_788_640_926, 0.741_531_185_599_394_439_863_864_773_280_788,
    0.586_087_235_467_691_130_294_144_845_693_013, 0.405_845_151_377_397_166_906_606_412_076_961,
    0.207_784_955_007_898_467_600_689_403_773_245, 0.0,
];
const KRONROD_WEIGHTS: [f64; 8] = [
    0.022_935_322_010_529_224_963_732_008_058_970, 0.063_092_092_629_978_553_290_700_663_189_204,
    0.104_790_010_322_250_183_839_876_322_541_518, 0.140_653_259_715_525_918_745_189_590_510_238,
    0.169_004_726_639_267_902_826_583_426_598_550, 0.190_350_578_064_785_409_913_256_402_421_014,
    0.204_432_940_075_298_892_414_161_999_234_649, 0.209_482_141_084_727_828_012_999_174_891_714,
];
const GAUSS_WEIGHTS: [f64; 4] = [
    0.129_484_966_168_869_693_270_611_432_679_082, 0.279_705_391_489_276_667_901_467_771_423_780,
    0.381_830_050_505_118_944_950_369_775_488_975, 0.417_959_183_673_469_387_755_102_040_816_327,
];

/// Adaptive Gauss–Kronrod integration of a nonnegative vector integrand
/// whose component c never exceeds scales[c] on [a, b]. A panel is accepted
/// when the Kronrod–Gauss difference of every component is within the
/// floating-point rounding bound of a 15-term sum of values of that size
/// (15·2ε times the larger of Σ w|f| and the component's scale), or the panel
/// can no longer be halved; otherwise it is split. Work is charged per
/// evaluation, so the solver budget bounds the effort.
fn gauss_kronrod(
    a: f64, b: f64, scales: &[f64], work: &mut dyn SolverWork,
    integrand: &mut dyn FnMut(f64, &mut [f64]),
) -> Result<Vec<f64>> {
    let dimension = scales.len();
    if !(a.is_finite() && b.is_finite() && a <= b) {
        return Err("invalid point quadrature segment".into());
    }
    let mut total = vec![0.0; dimension];
    if a == b {
        return Ok(total);
    }
    let rounding = KRONROD_NODES.len() as f64 * 2.0 * f64::EPSILON;
    let mut panels = vec![(a, b)];
    let mut values = vec![0.0; dimension];
    let mut kronrod = vec![0.0; dimension];
    let mut gauss = vec![0.0; dimension];
    let mut magnitude = vec![0.0; dimension];
    while let Some((left, right)) = panels.pop() {
        work.charge(2 * KRONROD_NODES.len() - 1)?;
        let center = left.midpoint(right);
        let half = (right - left) / 2.0;
        kronrod.fill(0.0);
        gauss.fill(0.0);
        magnitude.fill(0.0);
        for (index, (&node, &weight)) in KRONROD_NODES.iter().zip(&KRONROD_WEIGHTS).enumerate() {
            let gauss_weight = (index % 2 == 1).then(|| GAUSS_WEIGHTS[index / 2]);
            let points: &[f64] = if node == 0.0 { &[0.0] } else { &[-1.0, 1.0] };
            for &sign in points {
                integrand(center + sign * half * node, &mut values);
                for component in 0..dimension {
                    let value = values[component];
                    if !value.is_finite() {
                        return Err("Unknown: point first-arrival integrand is not finite".into());
                    }
                    kronrod[component] += weight * value;
                    magnitude[component] += weight * value.abs();
                    if let Some(gauss_weight) = gauss_weight {
                        gauss[component] += gauss_weight * value;
                    }
                }
            }
        }
        let converged = (0..dimension).all(|component| {
            (kronrod[component] - gauss[component]).abs()
                <= rounding * magnitude[component].max(scales[component])
        });
        if converged || center <= left || center >= right {
            for component in 0..dimension {
                total[component] += half * kronrod[component];
            }
        } else {
            panels.push((center, right));
            panels.push((left, center));
        }
    }
    Ok(total)
}

fn exponential_decay(seconds: Interval, beta: f64) -> Result<Interval> {
    if seconds == Interval::point(0.0) {
        return Ok(Interval::point(1.0));
    }
    seconds.scale(-beta)?.exp()?.probability()
}

fn sigmoid_enclosure(predictor: Interval) -> Result<Interval> {
    // Evaluate the monotone logistic at its endpoints. The exponential
    // argument stays nonpositive even for saturated fitted predictors.
    let endpoint = |value: f64| {
        let one = Interval::point(1.0);
        let exponential = Interval::point(-value.abs()).exp()?;
        let denominator = one.add(exponential)?;
        let numerator = if value < 0.0 { exponential } else { one };
        numerator.div_positive(denominator)?.probability()
    };
    let lower = endpoint(predictor.lower)?;
    if predictor.lower == predictor.upper {
        return Ok(lower);
    }
    Interval::new(lower.lower, endpoint(predictor.upper)?.upper)
}

impl Hazards {
    fn boundary(&self, time: f64) -> Result<HazardBoundary> {
        let decay = self.beta.iter().map(|&beta| exponential_decay(Interval::point(time), beta))
            .collect::<Result<Vec<_>>>()?;
        let rates = self.baseline.iter().zip(&self.coefficients).map(|(&baseline, row)| {
            row.iter().zip(&decay).try_fold(baseline, |rate, (&coefficient, &factor)| {
                rate.add(coefficient.mul(factor)?)
            }).map(|rate| rate.max(Interval::point(0.0)))
        }).collect::<Result<Vec<_>>>()?;
        let survival = if time == 0.0 {
            Interval::point(1.0)
        } else {
            let mean = self.compensator(Interval::point(time), std::iter::repeat_n(Interval::point(1.0), self.beta.len()))?;
            Interval::point(0.0).sub(mean)?.exp()?.probability()?
        };
        Ok(HazardBoundary { decay, rates, survival })
    }
    /// Integrated public and touch intensities over [a, b].
    fn compensator(&self, width: Interval, decay: impl Iterator<Item = Interval>) -> Result<Interval> {
        let baseline = Interval::sum(self.baseline.iter().copied())?;
        let mut total = baseline.add(self.shift[0])?.add(self.shift[1])?.mul(width)?;
        for (k, (&beta, decay_at_start)) in self.beta.iter().zip(decay).enumerate() {
            let loss = width.scale(beta)?.max(Interval::point(0.0)).event_probability()?;
            let exposure = decay_at_start.mul(loss)?
                .div_positive(Interval::point(beta))?.clamp(0.0, width.upper)?;
            for row in &self.coefficients {
                total = total.add(row[k].mul(exposure)?)?;
            }
        }
        Ok(total.max(Interval::point(0.0)))
    }
    /// Enclose the first-arrival mass and first time moment for each source.
    fn first_arrival(&self, a: f64, b: f64, start: &HazardBoundary, end: &HazardBoundary) -> Result<Integrals> {
        let before = start.survival;
        let after = end.survival;
        let width = Interval::point(b).sub(Interval::point(a))?.clamp(0.0, b)?;
        let occupancy = before.mul(self.compensator(width, start.decay.iter().copied())?.event_probability()?)?.probability()?;
        let survival = Interval::new(after.lower, before.upper)?;
        let n = start.rates.len();
        let mut rates = Vec::with_capacity(n + 2);
        for (left, right) in start.rates.iter().zip(&end.rates) {
            rates.push(Interval::new(right.lower, left.upper)?);
        }
        rates.extend(self.shift);
        let total_rate = Interval::sum(rates.iter().copied())?;
        let mut values = Vec::with_capacity(n + 2);
        for rate in rates {
            let density_mass = width.mul(rate)?.mul(survival)?.probability()?;
            // The first-arrival marginal must agree with the count model's
            // empty mass. Bracket each source's share throughout the cell.
            let mass = if total_rate.lower > 0.0 {
                let by_count = occupancy.mul(rate.div_positive(total_rate)?.probability()?)?.probability()?;
                density_mass.clamp(by_count.lower, by_count.upper)?
            } else {
                density_mass.clamp(0.0, occupancy.upper)?
            };
            let time_support = Interval::new(a, a.midpoint(b).next_up().min(b))?;
            values.push((mass, mass.mul(time_support)?));
        }
        Ok(Integrals {
            channels: values[..n].to_vec(),
            shifts: [values[n], values[n + 1]],
        })
    }
}

/// FIFO blocks at each possible aggregate trade price.
struct Ladder {
    /// Orders grouped by price. Each start encloses the possible FIFO
    /// positions at that price given the known external quantity.
    own: Vec<(usize, i64, Interval)>,
}

/// A public aggregate channel describes one notification with a positive
/// quantity. Normalize the fitted bin weights inside the quantity law.
struct AggregateQuantityLaw {
    marks: crate::joint::hawkes::MarkLaw,
    total_weight: Interval,
    geometric_survival: Interval,
}

impl AggregateQuantityLaw {
    fn new(marks: &crate::joint::hawkes::MarkLaw) -> Result<Self> {
        if marks.bins.iter().any(|bin| bin.offset != 0 && bin.probability > 0.0)
            || (marks.tail_offset != 0 && marks.tail_probability > 0.0)
        {
            return Err("Unknown: aggregate quantity law has unsupported price offsets".into());
        }
        let total_weight = Interval::sum(marks.bins.iter().map(|bin| Interval::point(bin.probability))
            .chain(std::iter::once(Interval::point(marks.tail_probability))))?;
        if total_weight.lower <= 0.0 {
            return Err("Unknown: aggregate quantity law lacks positive total weight".into());
        }
        let geometric_survival = Interval::point(1.0)
            .sub(Interval::point(marks.tail_success))?.probability()?;
        Ok(Self { marks: marks.clone(), total_weight, geometric_survival })
    }

    /// Enclose P(Q >= threshold) without rounding scalar libm results into
    /// bounds or dropping an underflowed positive tail.
    fn tail(&self, threshold: i64) -> Result<Interval> {
        if threshold <= 1 {
            return Ok(Interval::point(1.0));
        }
        let mut weight = Interval::point(0.0);
        for bin in &self.marks.bins {
            let first = threshold.max(bin.lower);
            if first <= bin.upper {
                let count = Interval::from_integer(i128::from(bin.upper) - i128::from(first) + 1);
                let size = Interval::from_integer(i128::from(bin.upper) - i128::from(bin.lower) + 1);
                weight = weight.add(count.div_positive(size)?.probability()?.scale(bin.probability)?)?;
            }
        }
        if self.marks.tail_probability > 0.0 {
            let mut exponent = threshold.saturating_sub(self.marks.tail_start).max(0);
            let mut factor = self.geometric_survival;
            let mut survival = Interval::point(1.0);
            while exponent != 0 {
                if exponent & 1 != 0 {
                    survival = survival.mul(factor)?.probability()?;
                }
                exponent >>= 1;
                if exponent != 0 {
                    factor = factor.mul(factor)?.probability()?;
                }
            }
            weight = weight.add(survival.scale(self.marks.tail_probability)?)?;
        }
        weight.div_positive(self.total_weight)?.probability()
    }
}

fn structural_service_tail(quantities: &AggregateQuantityLaw, key: ServiceTailKey, lots: i64) -> Result<Interval> {
    if key.front_bits == [0.0_f64.to_bits(); 2] && key.service_bits == [1.0_f64.to_bits(); 2] {
        return quantities.tail(lots);
    }
    let lot_bound = Interval::from_integer(i128::from(lots));
    let tail_at = |queue: f64, fraction: f64, lower: bool| -> Result<f64> {
        if fraction <= 0.0 {
            return Ok(0.0);
        }
        let needed = Interval::point(queue).add(lot_bound)?;
        if needed.upper / fraction >= f64::MAX {
            return Ok(if lower { 0.0 } else { 1.0 });
        }
        let required = needed.div_positive(Interval::point(fraction))?;
        let threshold = if lower { required.upper } else { required.lower }.ceil();
        if threshold >= i64::MAX as f64 {
            return Ok(if lower { 0.0 } else { 1.0 });
        }
        let tail = quantities.tail(threshold as i64)?;
        Ok(if lower { tail.lower } else { tail.upper })
    };
    let ahead = key.front_bits.map(f64::from_bits);
    let service = key.service_bits.map(f64::from_bits);
    Interval::new(tail_at(ahead[1], service[0], true)?, tail_at(ahead[0], service[1], false)?)
}

impl Ladder {
    /// The support of each order's fill in one same-price aggregate:
    /// nothing, up to all of it.
    fn fill_support(&self) -> Vec<Fill> {
        self.own.iter().map(|&(order, lots, _)| Fill {
            order, lots: Interval::point(0.0).hull(Interval::from_integer(i128::from(lots))),
        }).collect()
    }

    fn build(input: &KernelInput<'_>, passive: i8) -> Result<Self> {
        // A Binance aggregate trade is one price. In one review step it
        // reaches an own order only at or inside the external touch; a
        // deeper order is served after the touch moves to it, which the
        // touch-shift rows and the next review carry.
        let at_touch = |price: i64| if passive > 0 {
            price >= input.touch.bid_ticks
        } else {
            price <= input.touch.ask_ticks
        };
        let mut orders: Vec<_> = input.orders.iter().enumerate()
            .filter(|(_, order)| order.side == passive && order.remaining_lots > 0 && at_touch(order.price_ticks))
            .map(|(index, _)| index)
            .collect();
        orders.sort_by_key(|index| {
            let order = &input.orders[*index];
            let price_priority = if passive > 0 { -order.price_ticks } else { order.price_ticks };
            (price_priority, order.key.id, order.key.generation)
        });
        let mut own = Vec::with_capacity(orders.len());
        for at_price in orders.chunk_by(|a, b| input.orders[*a].price_ticks == input.orders[*b].price_ticks) {
            let total = at_price.iter().try_fold(0i64, |total, &index| {
                total.checked_add(input.orders[index].remaining_lots).ok_or("own queue quantity overflow")
            })?;
            let ahead_upper = at_price.iter().map(|&index| input.orders[index].ahead_lots.upper)
                .fold(0.0, f64::max);
            for &index in at_price {
                let order = &input.orders[index];
                let start = Interval::new(
                    order.ahead_lots.lower,
                    Interval::point(ahead_upper)
                        .add(Interval::from_integer(i128::from(total - order.remaining_lots)))?.upper,
                )?;
                own.push((index, order.remaining_lots, start));
            }
        }
        Ok(Self { own })
    }
}

/// Reward assembly shared by every row of a step (final design §8.1):
/// ΔΠ = q(M′−M) + Σ F_k(M′−p_k) − fees + funding, ΔV^M = Σ |F_k| p_k,
/// Risk uses the inventory prefix and the branch's Mark variation enclosure.
struct RewardContext {
    inventory_lots: i64,
    mark_ticks: Interval,
    money_per_lot_tick: f64,
    maker_fee_rate: f64,
    mark_variation: super::mark_risk::MarkVariation,
    capital_money: f64,
    requests: f64,
}
impl RewardContext {
    fn from_input(input: &KernelInput<'_>) -> Self {
        Self {
            inventory_lots: input.inventory_lots,
            mark_ticks: input.touch.mark_ticks,
            money_per_lot_tick: input.money_per_lot_tick,
            maker_fee_rate: input.maker_fee_rate,
            mark_variation: input.mark_variation,
            capital_money: input.capital_money,
            requests: input.requests,
        }
    }

    fn row(
        &self,
        orders: &[KernelOrder],
        fills: &[Fill],
        mark_change: Interval,
        elapsed: Interval,
        time_support: Interval,
    ) -> Result<ValueVector> {
        let money = self.money_per_lot_tick;
        let q0 = Interval::from_integer(i128::from(self.inventory_lots));
        let mut notional = Interval::point(0.0);
        let mut trade_cash_ticks = Interval::point(0.0);
        let mut inventory_after = q0;
        let mut inventory_prefix = q0;
        for fill in fills {
            let order = &orders[fill.order];
            let price = Interval::from_integer(i128::from(order.price_ticks));
            notional = notional.add(fill.lots.mul(price)?)?;
            let signed = fill.lots.scale(f64::from(order.side))?;
            inventory_after = inventory_after.add(signed)?;
            inventory_prefix = inventory_prefix.add(signed.hull(Interval::point(0.0)))?;
            trade_cash_ticks = trade_cash_ticks.add(signed.mul(
                self.mark_ticks.sub(Interval::from_integer(i128::from(order.price_ticks)))?,
            )?)?;
        }
        let notional_money = notional.scale(money)?;
        let fees = notional_money.scale(self.maker_fee_rate)?;
        let profit = inventory_after.mul(mark_change)?.add(trade_cash_ticks)?
            .scale(money)?.sub(fees)?;
        let exposure = inventory_prefix.scale(money)?;
        let nearest = if exposure.contains(0.0) { 0.0 } else { exposure.lower.abs().min(exposure.upper.abs()) };
        let farthest = exposure.lower.abs().max(exposure.upper.abs());
        let absolute = Interval::new(nearest, farthest)?;
        let running_risk = absolute.mul(absolute)?.mul(self.mark_variation.for_review(time_support)?)?
            .max(Interval::point(0.0));
        let mut resources = [Interval::point(0.0); super::reward::RESOURCE_COUNT];
        resources[REQUESTS] = Interval::point(self.requests);
        resources[CAPITAL_SECONDS] = elapsed.scale(self.capital_money)?;
        let reward = ValueVector {
            maker_notional: notional_money,
            profit,
            running_risk,
            resources,
        };
        reward.validate()?;
        Ok(reward)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_memory_encloses_fill_probability_and_can_remove_a_value_advantage() -> Result<()> {
        let mut hazards = Hazards {
            baseline: vec![Interval::point(0.1)],
            coefficients: vec![vec![Interval::point(0.0)]],
            beta: vec![1.0],
            shift: [Interval::point(0.0); 2],
        };
        let value = |hazards: &Hazards| -> Result<Interval> {
            let start = hazards.boundary(0.0)?;
            let end = hazards.boundary(1.0)?;
            let fill = hazards.first_arrival(0.0, 1.0, &start, &end)?.channel(0, 0.0, 1.0).0;
            super::super::reward::conditional_interval_mixture(&[
                (fill, Interval::point(-1.0)),
                (end.survival, Interval::point(1.0)),
            ])
        };
        assert!(value(&hazards)?.lower > 0.0);
        hazards.coefficients[0][0] = Interval::new(0.0, 2.0)?;
        let start = hazards.boundary(0.0)?;
        let end = hazards.boundary(1.0)?;
        let fill = hazards.first_arrival(0.0, 1.0, &start, &end)?.channel(0, 0.0, 1.0).0;
        let score = value(&hazards)?;
        for coefficient in [0.0, 1.0, 2.0] {
            let survival = (-0.1 - coefficient * (1.0 - (-1.0_f64).exp())).exp();
            assert!(end.survival.contains(survival));
            assert!(fill.contains(1.0 - survival));
            assert!(score.contains(2.0 * survival - 1.0));
        }
        assert!(score.lower < 0.0 && score.upper > 0.0);
        Ok(())
    }

    #[test]
    fn fill_bounds_preserve_same_price_total() -> Result<()> {
        let orders = [99, 99].map(|price_ticks| KernelOrder {
            key: OrderKey { id: 1, generation: 0 },
            side: 1,
            price_ticks,
            remaining_lots: 2, total_lots: 2,
            ahead_lots: Interval::point(0.0),
            ahead_point: None,
            level_lots: None,
            resting_age: RestingAge::Entry,
        });
        let fills = vec![
            Fill { order: 0, lots: Interval::new(0.0, 2.0)? },
            Fill { order: 1, lots: Interval::new(0.0, 2.0)? },
        ];
        assert_eq!(fill_total_bounds(&orders, &fills)?, (0, 4));
        Ok(())
    }
}
