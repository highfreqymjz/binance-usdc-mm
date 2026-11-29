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
use super::fill::{FillCellKey, FillContext, FillMoments, ProjectedFill, calibrate_hazard_tail};
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_buffers, reserve_solver_items, InventoryFillExecutionBand, InventoryFillReward, InventoryFillTails, InventoryReviewLaw, InventoryReviewOutcome, InventoryReviewRow, InventoryState};
use super::market::Touch;
use super::model::{CommandOperation, ExecutionLaw, MarketLaw};
use crate::joint::control::OrderKey;
use super::reward::{CAPITAL_SECONDS, MixtureScratch, REQUESTS, ValueVector};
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
    /// External lots ahead at its price.
    pub ahead_lots: Interval,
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
    pub mark_variance_ticks2_per_second: Interval,
    /// Margin the position and orders occupy during the step (money).
    pub capital_money: f64,
    /// Venue requests the action spends at the cut.
    pub requests: f64,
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
    execution: Option<CalibratedFill>,
    shared_fill_moments: Option<(usize, FillMoments)>,
    shared_fill_prefix: Option<SharedFillPrefixKey>,
    structural_execution: Option<(usize, Vec<Interval>)>,
    trade_channel_mass: Option<(usize, f64)>,
    service_lots_upper: Option<i64>,
    /// Mark change over the step, ticks.
    pub mark_change_ticks: Interval,

    /// Inclusive lot bounds, with an open upper tail represented by None.
    pub trade_lot_support: Option<(i64, Option<i64>)>,
    /// External touch after the step, ticks.
    pub bid_after_ticks: i64,
    pub ask_after_ticks: i64,
}

#[derive(Debug, Clone, PartialEq)]
enum CalibratedFill {
    SharedService { order: usize },
    Projected { order: usize, outcomes: Vec<ProjectedFill> },
}

impl CalibratedFill {
    fn order(&self) -> usize {
        match self {
            Self::SharedService { order } | Self::Projected { order, .. } => *order,
        }
    }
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

impl StepRow {
    pub(super) fn command_effect_key(
        &self, operation: CommandOperation, geometry: super::model::CommandGeometry,
        concurrent_orders_sha256: [u8; 32],
    ) -> super::model::CommandEffectKey {
        super::model::CommandEffectKey {
            operation,
            geometry,
            concurrent_orders_sha256,
            event: self.event,
            start_ns: (self.time_support_seconds.lower * 1e9).round() as u64,
            end_ns: (self.time_support_seconds.upper * 1e9).round() as u64,
        }
    }

    pub fn fill_key(&self, input: &KernelInput<'_>, order: usize) -> Result<Option<FillCellKey>> {
        let target = &input.orders[order];
        if !matches!(self.event, EventTag::AggregateTrade { aggressor } if aggressor == -target.side) {
            return Ok(None);
        }
        let Some((_lower, _)) = self.trade_lot_support else { return Ok(None) };
        let context = FillContext::new(&input.touch, target, &input.law.features, input.features)?;
        Ok(Some(FillCellKey::for_trade(context, self.time_support_seconds)?))
    }

    /// The public mass is unchanged. Subdivide only the conditional execution
    /// branch, keeping its realized quantity and Mark moment with its reward.
    pub fn has_calibrated_execution_for(&self, order: usize) -> bool {
        self.execution.as_ref().is_some_and(|execution| execution.order() == order)
    }

    pub fn structural_fill_tails(&self, order: usize) -> Option<&[Interval]> {
        self.structural_execution.as_ref()
            .filter(|(target, _)| *target == order)
            .map(|(_, tails)| tails.as_slice())
    }

    pub fn fill_moments(&self, order: usize, maximum_lots: i64, scratch: &mut MixtureScratch) -> Result<FillMoments> {
        if let Some((target, moments)) = self.shared_fill_moments
            && target == order
        {
            return Ok(moments);
        }
        if matches!(self.execution.as_ref(), Some(CalibratedFill::SharedService { order: target }) if *target == order) {
            return Err("shared FIFO execution lacks its moment prefix".into());
        }
        if let Some(CalibratedFill::Projected { order: target, outcomes }) = &self.execution
            && *target == order
        {
            let positive = outcomes.iter().map(|fill| {
                let indicator = Interval {
                    lower: if fill.lots.lower >= 1.0 { 1.0 } else { 0.0 },
                    upper: if fill.lots.upper >= 1.0 { 1.0 } else { 0.0 },
                };
                (fill.outcome.probability, indicator)
            });
            let probability = scratch.interval(positive)?.probability()?;
            let lots = scratch.interval(outcomes.iter().map(|fill| (fill.outcome.probability, fill.lots)))?
                .clamp(0.0, Interval::from_integer(i128::from(maximum_lots)).upper)?;
            let squares = outcomes.iter().map(|fill| {
                Ok((fill.outcome.probability, fill.lots.mul(fill.lots)?))
            }).collect::<Result<Vec<_>>>()?;
            let lots_squared = scratch.interval(squares.iter().copied())?;
            let markout = outcomes.iter().map(|fill| {
                Ok((fill.outcome.probability, fill.outcome.mark_move_ticks.mul(fill.lots)?))
            }).collect::<Result<Vec<_>>>()?;
            return Ok(FillMoments { probability, lots, lots_squared, lot_mark_ticks: Some(scratch.interval(markout.iter().copied())?) });
        }
        match self.fills.iter().find(|fill| fill.order == order) {
            Some(fill) => Ok(FillMoments {
                probability: Interval { lower: 0.0, upper: 1.0 },
                lots: Interval { lower: 0.0, upper: fill.lots.upper },
                lots_squared: Interval { lower: 0.0, upper: fill.lots.upper }
                    .mul(Interval { lower: 0.0, upper: fill.lots.upper })?,
                lot_mark_ticks: None,
            }),
            None => Ok(FillMoments::zero()),
        }
    }
}

fn fill_total_bounds(
    orders: &[KernelOrder],
    fills: &[Fill],
    service_lots_upper: Option<i64>,
) -> Result<(i64, i64)> {
    let (mut low, mut high) = (0i64, 0i64);
    for fill in fills {
        let minimum = (fill.lots.lower.ceil() as i64).max(0);
        let maximum = (fill.lots.upper.floor() as i64).min(orders[fill.order].remaining_lots);
        if minimum > maximum {
            return Err("fill interval has no legal integer quantity".into());
        }
        low = low.checked_add(minimum).ok_or("shared fill quantity overflow")?;
        high = high.checked_add(maximum).ok_or("shared fill quantity overflow")?;
    }
    high = high.min(service_lots_upper.unwrap_or(i64::MAX));
    if low > high {
        return Err("fill support is inconsistent with shared service".into());
    }
    Ok((low, high))
}

/// The public first-arrival law for one inventory-only publication cut.
/// With no own orders, it is independent of inventory and occupied margin.
pub(crate) struct InventoryReview {
    rows: Vec<StepRow>,
    kernel: InventoryReviewKernel,
    law: std::sync::Arc<InventoryReviewLaw>,
    command_cells: std::collections::BTreeMap<super::model::CommandEffectKey, usize>,
    reviews_per_second: Interval,
    mark_ticks_per_second: Interval,
    money_per_lot_tick: f64,
    mark_variance_ticks2_per_second: Interval,
}

impl InventoryReview {
    pub(crate) fn new(input: &KernelInput<'_>, work: &mut dyn SolverWork) -> Result<Self> {
        if !input.orders.is_empty() || input.requests != 0.0 {
            return Err("inventory-only review must exclude working orders and requests".into());
        }
        work.reserve(0)?;
        let mut kernel = InventoryReviewKernel::new(input)?;
        let rows = kernel.review_rows(input, false)?;
        let cost = rows.len().checked_mul(2).ok_or("inventory review work overflow")?;
        work.charge(cost)?;
        let mut scratch = MixtureScratch::default();
        let duration = scratch.interval(rows.iter().map(|row| (row.probability, row.elapsed_seconds)))?;
        if duration.lower <= 0.0 {
            return Err("Unknown: reference review has no positive expected duration bound".into());
        }
        let mark_move = scratch.interval(rows.iter().map(|row| (row.probability, row.mark_change_ticks)))?;
        let reviews_per_second = Interval::point(1.0).div_positive(duration)?;
        let law = InventoryReviewLaw::new(
            rows.iter().filter(|row| row.probability.upper > 0.0)
                .map(|row| (row.probability, row.elapsed_seconds, row.time_support_seconds)),
            reviews_per_second, work,
        )?;
        Ok(Self {
            rows,
            kernel,
            law,
            command_cells: std::collections::BTreeMap::new(),
            reviews_per_second,
            mark_ticks_per_second: mark_move.div_positive(duration)?,
            money_per_lot_tick: input.money_per_lot_tick,
            mark_variance_ticks2_per_second: input.mark_variance_ticks2_per_second,
        })
    }

    pub(crate) fn waiting_state(
        &self, lots: i64, capital_money: f64, disposal: ValueVector,
        constraints: Option<&super::reward::OperatingConstraints>, work: &mut dyn SolverWork,
    ) -> Result<InventoryState> {
        work.charge(1)?;
        let exposure = Interval::from_integer(i128::from(lots)).scale(self.money_per_lot_tick)?;
        // Risk and capital accumulate at constant rates until this review
        // ends, so the same expected holding time cancels exactly.
        let mut rate = ValueVector::zero();
        rate.profit = exposure.mul(self.mark_ticks_per_second)?;
        rate.running_risk = exposure.mul(exposure)?.mul(self.mark_variance_ticks2_per_second)?;
        rate.resources[CAPITAL_SECONDS] = Interval::point(capital_money);
        rate.validate()?;
        let mut waiting = InventoryState::waiting(lots, rate.clone(), disposal);
        work.charge(self.rows.len())?;
        reserve_solver_items::<ValueVector>(work, self.rows.len())?;
        let mut rewards = Vec::with_capacity(self.rows.len());
        for row in self.rows.iter().filter(|row| row.probability.upper > 0.0) {
            let mut reward = ValueVector::zero();
            reward.profit = exposure.mul(row.mark_change_ticks)?;
            reward.running_risk = rate.running_risk.mul(row.elapsed_seconds)?;
            reward.resources[CAPITAL_SECONDS] = rate.resources[CAPITAL_SECONDS].mul(row.elapsed_seconds)?;
            rewards.push(reward);
        }
        if let Some(constraints) = constraints {
            reserve_solver_items::<Interval>(work, rewards.len())?;
            work.charge(rewards.len())?;
            let row_scores = rewards.iter().map(|reward| constraints.score(reward)).collect::<Result<Vec<_>>>()?;
            waiting.bind_waiting_review(&self.law, row_scores, constraints, work)?;
        }
        waiting.bind_original_waiting_review(&self.law, rewards, work)?;
        Ok(waiting)
    }

    /// Keep all confirmed orders through the same public review used
    /// to value a command on one of them.
    pub(crate) fn keeping_state(
        &mut self, input: &KernelInput<'_>, continuation: &super::snapshot::LocalContinuation,
        fee_rounding_scale: u8, lattice: &std::ops::RangeInclusive<i64>,
        disposal: ValueVector, constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<InventoryState> {
        if fee_rounding_scale > 18 || input.requests != 0.0 {
            return Err("invalid Keep review economics".into());
        }
        let gross = input.orders.iter().try_fold(input.inventory_lots.unsigned_abs(), |gross, order| {
            gross.checked_add(order.remaining_lots.unsigned_abs()).ok_or("Keep review gross exposure overflow")
        })?;
        if gross > u64::from(continuation.maximum_gross_lots) {
            return Err("Unknown: Keep review outside the certified gross domain".into());
        }
        let seconds_to_end = continuation.operating_end_ns.checked_sub(input.now_ns)
            .ok_or("Unknown: Keep review is past the operating endpoint")? as f64 / 1e9;
        let fee_quantum = 10_f64.powi(-i32::from(fee_rounding_scale)).next_up();
        let rows = self.kernel.fill_forecast_rows(input, work)?;
        let row_work = rows.len().checked_mul(input.orders.len().max(1))
            .ok_or("Keep review work overflow")?;
        work.charge(row_work)?;
        // Share probability dependencies only after matching the entire ordered
        // public partition. Own fills and rewards belong to the conditional law.
        let public_row = |row: &StepRow| (
            row.event, row.probability, row.elapsed_seconds, row.time_support_seconds,
            row.mark_change_ticks, row.trade_lot_support, row.bid_after_ticks, row.ask_after_ticks,
        );
        work.charge(self.rows.len().checked_add(rows.len()).ok_or("Keep public partition work overflow")?)?;
        let same_public_law = self.rows.iter().filter(|row| row.probability.upper > 0.0).map(public_row)
            .eq(rows.iter().filter(|row| row.probability.upper > 0.0).map(public_row));
        let law = if same_public_law {
            std::sync::Arc::clone(&self.law)
        } else {
            InventoryReviewLaw::new(
                rows.iter().filter(|row| row.probability.upper > 0.0)
                .map(|row| (row.probability, row.elapsed_seconds, row.time_support_seconds)),
                self.reviews_per_second, work,
            )?
        };
        reserve_solver_items::<InventoryReviewRow>(work, rows.len())?;
        reserve_solver_items::<InventoryReviewOutcome>(work, rows.len())?;
        work.charge(rows.len())?;
        let rows = rows.into_iter().filter(|row| row.probability.upper > 0.0).map(|row| {
            // A public aggregate describes one price on one resting side.
            // Its price is hidden, so take the union of the price blocks.
            let mut price_blocks = row.fills.chunk_by(|a, b| {
                input.orders[a.order].price_ticks == input.orders[b.order].price_ticks
            });
            reserve_solver_items::<InventoryFillExecutionBand>(work, row.fills.len())?;
            reserve_solver_items::<Vec<InventoryFillExecutionBand>>(work, 1)?;
            reserve_solver_items::<usize>(work, 2)?;
            work.charge(row.fills.len())?;
            let mut execution_bands = Vec::with_capacity(row.fills.len());
            let mut maximum_filled = 0;
            for block in &mut price_blocks {
                let (_, upper) = fill_total_bounds(&input.orders, block, row.service_lots_upper)?;
                maximum_filled = maximum_filled.max(upper);
                if upper > 0 {
                    let order = &input.orders[block[0].order];
                    let edge = Interval::from_integer(i128::from(input.touch.mark_ticks)
                        - i128::from(order.price_ticks)).scale(f64::from(order.side))?;
                    let fee = Interval::from_integer(i128::from(order.price_ticks)).scale(input.maker_fee_rate)?;
                    execution_bands.push(InventoryFillExecutionBand {
                        maximum_lots: upper,
                        net_per_lot: edge.sub(fee)?.scale(input.money_per_lot_tick)?,
                    });
                }
            }
            // A quantity excludes every price block unable to supply it.
            // Suffix envelopes let each leaf find the remaining price union
            // by binary search without enumerating allocations across orders.
            let levels = usize::BITS - execution_bands.len().leading_zeros();
            work.charge(execution_bands.len().checked_mul(levels as usize + 1)
                .ok_or("Keep execution envelope work overflow")?)?;
            execution_bands.sort_unstable_by_key(|band| band.maximum_lots);
            for index in (0..execution_bands.len().saturating_sub(1)).rev() {
                execution_bands[index].net_per_lot = execution_bands[index].net_per_lot
                    .hull(execution_bands[index + 1].net_per_lot);
            }
            let signed_fill_lots = match row.fills.first() {
                Some(fill) if input.orders[fill.order].side < 0 => (-maximum_filled, 0),
                _ => (0, maximum_filled),
            };
            if seconds_to_end > continuation.maximum_remaining_seconds
                || row.time_support_seconds.lower < 0.0
                || row.time_support_seconds.upper > seconds_to_end
            {
                return Err("Unknown: Keep successor time outside continuation evidence".into());
            }
            let remaining = Interval::point(seconds_to_end).sub(row.time_support_seconds)?
                .clamp(0.0, seconds_to_end)?;
            let elapsed_ns = row.time_support_seconds.scale(1e9)?;
            let ages = elapsed_ns.lower.floor() as u64..=elapsed_ns.upper.ceil() as u64;
            let residual = match input.orders.as_slice() {
                [] => ValueVector::zero(),
                [order] => {
                    let maximum = maximum_filled.min(order.remaining_lots);
                    continuation.resting_residual_after_review(
                        order, order.remaining_lots - maximum, order.remaining_lots, remaining, ages,
                    )?
                }
                _ => continuation.joint_resting_residual.clone()
                    .ok_or("Unknown: Keep lacks a joint residual for concurrent orders")?,
            };
            let mut reward = row.reward;
            reward.resources[CAPITAL_SECONDS] = Interval::new(0.0, input.capital_money)?
                .mul(row.time_support_seconds)?.max(Interval::point(0.0));
            let prefix = Interval::from_integer(i128::from(signed_fill_lots.0.min(0)))
                .hull(Interval::from_integer(i128::from(signed_fill_lots.1.max(0))));
            let exposure = Interval::from_integer(i128::from(input.inventory_lots)).add(prefix)?
                .scale(input.money_per_lot_tick)?;
            let minimum = if exposure.contains(0.0) { 0.0 } else { exposure.lower.abs().min(exposure.upper.abs()) };
            let absolute_exposure = Interval::new(minimum, exposure.lower.abs().max(exposure.upper.abs()))?;
            reward.running_risk = absolute_exposure.mul(absolute_exposure)?
                .mul(input.mark_variance_ticks2_per_second)?.mul(row.time_support_seconds)?
                .max(Interval::point(0.0));
            let fee_slack = Interval::from_integer(i128::from(maximum_filled)).scale(fee_quantum)?.upper;
            reward.profit = reward.profit.add(Interval::new(-fee_slack, fee_slack)?)?;
            let mut fill_tails = None;
            if let [order] = input.orders.as_slice()
                && let Some((0, moments)) = row.shared_fill_moments
            {
                let key = row.shared_fill_prefix.ok_or("shared fill moments lack a FIFO prefix")?;
                let maximum = usize::try_from(maximum_filled).map_err(|_| "Keep fill quantity overflow")?;
                work.charge(1)?;
                let prefix = self.kernel.fill_prefixes.get(&key)
                    .filter(|prefix| prefix.points.len() >= maximum).ok_or("Keep lacks its shared fill prefix")?;
                if maximum > 0 {
                    fill_tails = Some(InventoryFillTails {
                        side: order.side,
                        maximum_lots: maximum,
                        tails: std::sync::Arc::clone(&prefix.tails),
                    });
                }
                let price = Interval::from_integer(i128::from(order.price_ticks));
                let notional = moments.lots.mul(price)?.scale(input.money_per_lot_tick)?;
                let edge = Interval::from_integer(i128::from(input.touch.mark_ticks)
                    - i128::from(order.price_ticks)).scale(f64::from(order.side))?;
                let mark = Interval::from_integer(i128::from(input.inventory_lots)).mul(row.mark_change_ticks)?;
                let joint = moments.lot_mark_ticks.ok_or("shared fill prefix lacks joint Mark moment")?
                    .scale(f64::from(order.side))?;
                let slack = moments.lots.scale(fee_quantum)?.upper;
                let profit = mark.add(moments.lots.mul(edge)?)?.add(joint)?
                    .scale(input.money_per_lot_tick)?.sub(notional.scale(input.maker_fee_rate)?)?
                    .add(Interval::new(-slack, slack)?)?;
                // At every pre-fill time, q(u) lies between q and q+dF.
                // This polynomial bounds their maximum squared exposure and
                // preserves the conditional first and second fill moments.
                let origin = i128::from(input.inventory_lots);
                let square = Interval::from_integer(origin * origin)
                    .add(moments.lots.mul(Interval::from_integer(
                        (2 * origin * i128::from(order.side)).max(0),
                    ))?)?.add(moments.lots_squared)?;
                let risk = square.mul(input.mark_variance_ticks2_per_second)?
                    .mul(row.time_support_seconds)?.scale(input.money_per_lot_tick)?
                    .scale(input.money_per_lot_tick)?;
                reward = reward.intersect(&ValueVector {
                    maker_notional: notional, profit,
                    running_risk: Interval::new(0.0, risk.upper)?,
                    resources: reward.resources,
                })?;
            }
            let fill_reward = {
                // Conditional on the realized signed fill, wealth and H use
                // exactly the same successor. Mark is multiplied by the net
                // final inventory before any quantity envelope is formed.
                let mut fixed = residual.clone();
                fixed.resources[CAPITAL_SECONDS] = fixed.resources[CAPITAL_SECONDS]
                    .add(reward.resources[CAPITAL_SECONDS])?;
                Some(InventoryFillReward {
                    inventory_lots: input.inventory_lots,
                    mark_change_money: row.mark_change_ticks.scale(input.money_per_lot_tick)?,
                    execution_bands: std::sync::Arc::new(execution_bands),
                    fee_slack_per_lot: Interval::new(0.0, fee_quantum)?,
                    risk_per_square_lot: input.mark_variance_ticks2_per_second
                        .mul(row.time_support_seconds)?.scale(input.money_per_lot_tick)?
                        .scale(input.money_per_lot_tick)?.max(Interval::point(0.0)),
                    fixed,
                })
            };
            Ok(InventoryReviewRow {
                probability: row.probability,
                outcomes: vec![InventoryReviewOutcome {
                    probability: Interval::point(1.0),
                    signed_fill_lots,
                    reward: reward.add(&residual)?,
                    path_score: None, path_value: None,
                }],
                fill_reward,
                fill_tails,
            })
        }).collect::<Result<Vec<_>>>()?;
        InventoryState::from_review_scored(
            input.inventory_lots, lattice, &rows, &law, disposal, Some(constraints), work,
        )
    }
}

/// Upper bound on margin for the orders and inventory exposed in a review.
pub(super) fn gross_capital_money(
    contract: &crate::contracts::Contract, mark_support: Interval, quoted_price: i64, gross_lots: u64,
) -> Result<f64> {
    let units = contract.units();
    // The control Mark is floored to ticks. Include the remainder of
    // the upper tick when bounding margin in exchange price atoms.
    let mark_ticks = (mark_support.upper.ceil() as i128).checked_add(1)
        .ok_or("capital Mark price overflow")?;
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
    branches: &[(Interval, [Interval; 4])], scratch: &mut MixtureScratch,
    work: &mut dyn SolverWork,
) -> Result<[Interval; 4]> {
    let count = branches.len();
    let levels = usize::BITS - count.saturating_sub(1).leading_zeros();
    let units = count.checked_mul(2 * levels as usize + 10)
        .and_then(|units| units.checked_mul(4)).ok_or("command forecast work overflow")?;
    work.charge(units)?;
    // Each column reuses the same endpoint and suffix buffers. Vec growth can
    // reserve up to twice the required length when a larger mixture arrives.
    let capacity = count.checked_mul(2).ok_or("command forecast allocation overflow")?;
    reserve_solver_buffers(work, &[
        (capacity, std::mem::size_of::<(Interval, f64)>()),
        (capacity, std::mem::size_of::<f64>()),
    ])?;
    let moment = |index: usize, scratch: &mut MixtureScratch| {
        scratch.interval(branches.iter().map(|(mass, moments)| (*mass, moments[index])))
    };
    Ok([moment(0, scratch)?, moment(1, scratch)?, moment(2, scratch)?, moment(3, scratch)?])
}

fn command_fill_moments(minimum: i64, maximum: i64, mark_change: Interval) -> Result<[Interval; 4]> {
    let probability = Interval::new(f64::from(u8::from(minimum > 0)), f64::from(u8::from(maximum > 0)))?;
    let lots = Interval::from_integer(i128::from(minimum)).hull(Interval::from_integer(i128::from(maximum)));
    Ok([probability, lots, lots.mul(lots)?, lots.mul(mark_change)?])
}

/// Build a common public-review cycle for one passive command and the
/// other executable orders. The optional forecast measures the command's
/// target order only, including both generations of an amendment.
pub(crate) fn command_inventory_state(
    input: &KernelInput<'_>,
    review: &mut InventoryReview,
    command: &CommandTransition,
    continuation: &super::snapshot::LocalContinuation,
    fee_rounding_scale: u8,
    lattice: &std::ops::RangeInclusive<i64>,
    disposal: ValueVector,
    constraints: Option<&super::reward::OperatingConstraints>,
    work: &mut dyn SolverWork,
    contract: &crate::contracts::Contract,
    forecast: Option<&mut Option<FillMoments>>,
) -> Result<InventoryState> {
    use super::model::{CommandEffect, CommandGeometry, CommandQuote};

    if input.requests != 1.0 || fee_rounding_scale > 18 {
        return Err("invalid reference command review economics".into());
    }
    work.charge(review.rows.len().max(1))?;
    reserve_solver_items::<InventoryReviewRow>(work, review.rows.len())?;
    let proof = input.execution.qualification.as_ref().filter(|proof| {
        (proof.qualified_at_ns..proof.valid_until_ns).contains(&input.now_ns)
    }).ok_or("Unknown: reference command lacks applicable private execution evidence")?;
    let previous = command.previous(&input.orders)?;
    let requested = command.requested.as_ref();
    command.requested_at_cut(&input.orders)?;
    let order = previous.or(requested).ok_or("missing reference command order")?;
    if !matches!(order.side, -1 | 1) {
        return Err("invalid reference command side".into());
    }
    let geometry = CommandGeometry::at_touch(&input.touch, previous, requested)?;
    let all_prices = previous.into_iter().chain(requested).map(|quote| Interval::from_integer(i128::from(quote.price_ticks)))
        .reduce(Interval::hull).ok_or("missing reference command price")?;
    let mark = Interval::from_integer(i128::from(input.touch.mark_ticks));
    let fee_quantum = 10_f64.powi(-i32::from(fee_rounding_scale)).next_up();
    let origin = Interval::from_integer(i128::from(input.inventory_lots));
    let mut other_bounds = (0i64, 0i64);
    let mut other_notional = Interval::point(0.0);
    let mut other_fee_lots = 0i64;
    work.charge(input.orders.len())?;
    reserve_solver_items::<&KernelOrder>(work, input.orders.len())?;
    reserve_solver_items::<CommandQuote>(work, input.orders.len())?;
    let other_orders: Vec<_> = input.orders.iter()
        .filter(|quote| Some(&quote.key) != command.previous.as_ref()).collect();
    let concurrent_orders_sha256 = CommandQuote::concurrent_order_geometry(
        other_orders.iter().map(|order| CommandQuote::at_touch(order, &input.touch))
            .collect::<Result<Vec<_>>>()?,
    );
    let gross_lots = input.inventory_lots.unsigned_abs()
        .checked_add(order.remaining_lots.max(requested.map_or(0, |quote| quote.remaining_lots)).unsigned_abs())
        .ok_or("reference gross exposure overflow")?;
    // No private joint law identifies these fills conditional on a command
    // result. Enclose all executions without multiplying marginal laws.
    for quote in &other_orders {
        if !matches!(quote.side, -1 | 1) || quote.remaining_lots <= 0 || quote.price_ticks <= 0 {
            return Err("invalid concurrent reference order".into());
        }
        if quote.side > 0 {
            other_bounds.1 = other_bounds.1.checked_add(quote.remaining_lots).ok_or("reference buy support overflow")?;
        } else {
            other_bounds.0 = other_bounds.0.checked_sub(quote.remaining_lots).ok_or("reference sell support overflow")?;
        }
        other_fee_lots = other_fee_lots.checked_add(quote.remaining_lots).ok_or("reference fee support overflow")?;
        let quantity = Interval::point(0.0).hull(Interval::from_integer(i128::from(quote.remaining_lots)));
        let price = Interval::from_integer(i128::from(quote.price_ticks));
        other_notional = other_notional.add(quantity.mul(price)?)?;
    }
    let gross_lots = gross_lots.checked_add(other_fee_lots.unsigned_abs())
        .ok_or("reference gross exposure overflow")?;
    if gross_lots > u64::from(continuation.maximum_gross_lots) {
        return Err("Unknown: command review outside the certified gross domain".into());
    }
    // Old and amended generations share the order's cumulative quantity.
    // The gross bound counts their maximum once and retains every other order.
    let quoted_price = previous.into_iter().chain(requested).chain(other_orders.iter().copied())
        .map(|quote| quote.price_ticks).max().ok_or("missing command capital quote")?;
    let capital = Interval::new(0.0, gross_capital_money(
        contract, input.mark_support_ticks, quoted_price, gross_lots,
    )?)?;
    let other_work = review.rows.len().checked_mul(other_orders.len()).ok_or("command review work overflow")?;
    work.charge(other_work)?;
    if forecast.is_some() {
        reserve_solver_items::<(Interval, [Interval; 4])>(work, review.rows.len())?;
    }
    let mut row_forecasts = forecast.as_ref().map(|_| Vec::with_capacity(review.rows.len()));
    let mut outcome_forecasts = Vec::new();
    let mut forecast_scratch = MixtureScratch::default();
    let reviews = review.rows.iter().filter(|row| row.probability.upper > 0.0).map(|row| {
        let key = row.command_effect_key(command.operation, geometry, concurrent_orders_sha256);
        // One immutable execution law backs this review. Retain only indices
        // into actual evidence, so missing quote geometry cannot grow the cache.
        let cache_levels = usize::BITS - review.command_cells.len().leading_zeros();
        work.charge(cache_levels as usize + 1)?;
        let index = if let Some(&index) = review.command_cells.get(&key) {
            index
        } else {
            let evidence_levels = usize::BITS - proof.command_effects.len().leading_zeros();
            work.charge(evidence_levels as usize + 1)?;
            let index = proof.command_effects.binary_search_by_key(&key, |cell| cell.key)
                .map_err(|_| "Unknown: reference command lacks applicable private execution evidence")?;
            reserve_solver_items::<(super::model::CommandEffectKey, usize)>(work, 4)?;
            work.charge(cache_levels as usize + 1)?;
            review.command_cells.insert(key, index);
            index
        };
        let cell = proof.command_effects.get(index)
            .filter(|cell| cell.key == key)
            .ok_or("Unknown: reference command lacks applicable private execution evidence")?;
        // Conditioning on a private outcome can change the review duration.
        let elapsed = row.time_support_seconds;
        let operating_remaining = continuation.operating_end_ns.checked_sub(input.now_ns)
            .ok_or("Unknown: reference command is past the operating endpoint")? as f64 / 1e9;
        if operating_remaining > continuation.maximum_remaining_seconds
            || row.time_support_seconds.lower < 0.0
            || row.time_support_seconds.upper > operating_remaining
        {
            return Err("Unknown: command successor time outside continuation evidence".into());
        }
        // Both operands are covered before intersecting the outward-rounded
        // subtraction with the physical remaining-time domain.
        let remaining = Interval::point(operating_remaining).sub(row.time_support_seconds)?
            .clamp(0.0, operating_remaining)?;
        let capital_seconds = capital.mul(elapsed)?.max(Interval::point(0.0));
        let review_mark = mark.add(row.mark_change_ticks)?
            .clamp(input.mark_support_ticks.lower, input.mark_support_ticks.upper)
            .map_err(|_| "Unknown: command review Mark outside market support")?;
        let mut other_edge = Interval::point(0.0);
        for quote in &other_orders {
            let quantity = Interval::from_integer(i128::from(quote.remaining_lots))
                .hull(Interval::point(0.0)).scale(f64::from(quote.side))?;
            let price = Interval::from_integer(i128::from(quote.price_ticks));
            other_edge = other_edge.add(quantity.mul(review_mark.sub(price)?)?)?;
        }
        let support_count = cell.probabilities.len().checked_add(cell.settled_fills.len())
            .ok_or("command outcome support overflow")?;
        // Counting and evaluating both scan zero-mass entries as well.
        work.charge(support_count.checked_mul(2).ok_or("command outcome work overflow")?)?;
        let outcome_count = cell.outcomes().count();
        let outcome_capacity = outcome_count.checked_mul(2).ok_or("command outcome allocation overflow")?;
        reserve_solver_buffers(work, &[
            (outcome_capacity, std::mem::size_of::<InventoryReviewOutcome>()),
            (if row_forecasts.is_some() { outcome_capacity } else { 0 },
                std::mem::size_of::<(Interval, [Interval; 4])>()),
        ])?;
        outcome_forecasts.clear();
        let outcomes = cell.outcomes().map(|(probability, effect)| {
            let exact_zero_mark_change = matches!(&effect, CommandEffect::SettledFill(fill)
                if fill.shape.mark_direction == 0);
            let mark_change = if let CommandEffect::SettledFill(fill) = &effect {
                let support = row.mark_change_ticks;
                match fill.shape.mark_direction {
                    -1 => Interval::new(support.lower, support.upper.min(0.0)),
                    0 => support.clamp(0.0, 0.0),
                    1 => Interval::new(support.lower.max(0.0), support.upper),
                    _ => return Err("invalid command fill Mark direction".into()),
                }.map_err(|_| "Unknown: command fill Mark direction outside the market row support")?
            } else {
                row.mark_change_ticks
            };
            let (minimum, maximum, price, continuation_value) = match effect {
                CommandEffect::Applied if command.operation == super::model::CommandOperation::Cancel => {
                    // A confirmed Cancel has removed the referenced generation.
                    // Its later execution mass is zero. Any fill ordered before
                    // the cancellation is represented by the separate settled
                    // fill outcomes, so no residual-order continuation applies.
                    (0, 0, all_prices, ValueVector::zero())
                }
                CommandEffect::Applied | CommandEffect::PostEffectiveBeforeCut => {
                    let successor = requested.ok_or("Unknown: applied command lacks successor order")?;
                    let minimum_age = if matches!(effect, CommandEffect::PostEffectiveBeforeCut) {
                        super::model::TIMED_POST_MINIMUM_AGE_NS
                    } else {
                        0
                    };
                    let value = if other_orders.is_empty() { continuation.resting_order_value_at_ages(
                        successor, successor.remaining_lots, successor.remaining_lots, remaining,
                        minimum_age..=key.end_ns,
                    )?.0 } else { continuation.joint_resting_residual.clone()
                        .ok_or("Unknown: concurrent successor orders lack joint continuation")? };
                    (0, 0, all_prices, value)
                }
                CommandEffect::Rejected if command.operation == super::model::CommandOperation::Post => {
                    (0, 0, all_prices, ValueVector::zero())
                }
                CommandEffect::Rejected => {
                    let successor = previous.ok_or("Unknown: rejected command lacks prior order")?;
                    let value = if other_orders.is_empty() { continuation.existing_order_review_value(
                        successor, remaining, key.start_ns..=key.end_ns,
                    )? } else { continuation.joint_resting_residual.clone()
                        .ok_or("Unknown: concurrent successor orders lack joint continuation")? };
                    (0, 0, all_prices, value)
                }
                CommandEffect::OldGenerationTerminated => (0, 0, all_prices, ValueVector::zero()),
                CommandEffect::Outstanding | CommandEffect::Unresolved => {
                    // The old and requested generations share cumulative
                    // fills. Other executable orders may fill on either side.
                    let maximum = order.remaining_lots.max(requested.map_or(0, |quote| quote.remaining_lots));
                    let mut path = continuation.unresolved_command_path(
                        matches!(effect, CommandEffect::Outstanding), Interval::point(operating_remaining),
                        other_fee_lots.unsigned_abs(),
                    )?;
                    path.resources[REQUESTS] = path.resources[REQUESTS].add(Interval::point(input.requests))?;
                    let reference = continuation.resting_inventory_reference.as_ref()
                        .ok_or("Unknown: unresolved command lacks a certified successor inventory value range")?;
                    let reward = path.sub(reference)?;
                    let path_score = constraints.map(|weights| weights.score(&path)).transpose()?;
                    let target = if order.side > 0 { (0, maximum) } else { (-maximum, 0) };
                    let signed_fill_lots = (
                        target.0.checked_add(other_bounds.0).ok_or("reference minimum fill overflow")?,
                        target.1.checked_add(other_bounds.1).ok_or("reference maximum fill overflow")?,
                    );
                    if row_forecasts.is_some() {
                        // Both Marks are floored in the review law. Their
                        // difference in exchange atoms can differ by one tick.
                        let mark = row.mark_change_ticks.add(Interval::new(-1.0, 1.0)?)?;
                        outcome_forecasts.push((probability, command_fill_moments(0, maximum, mark)?));
                    }
                    return Ok(InventoryReviewOutcome { probability, signed_fill_lots, reward, path_score, path_value: Some(path) });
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
                    } else if !other_orders.is_empty() {
                        continuation.joint_resting_residual.clone()
                            .ok_or("Unknown: concurrent successor orders lack joint continuation")?
                    } else {
                        let mut residual = fill_order.clone();
                        residual.remaining_lots = residual.remaining_lots
                            .checked_sub(fill.shape.lots)
                            .ok_or("settled reference fill exceeds order quantity")?;
                        if command.operation == super::model::CommandOperation::Post
                            || fill.shape.amended_generation
                        {
                            continuation.resting_order_value_at_ages(
                                &residual, residual.remaining_lots, residual.remaining_lots, remaining,
                                0..=key.end_ns,
                            )?.0
                        } else {
                            continuation.existing_order_review_value(
                                &residual, remaining, key.start_ns..=key.end_ns,
                            )?
                        }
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
            if row_forecasts.is_some() {
                let mark = if maximum == 0 || exact_zero_mark_change {
                    Interval::point(0.0)
                } else {
                    // The quantity is observed against the exact official Mark.
                    mark_change.add(Interval::new(-1.0, 1.0)?)?
                };
                outcome_forecasts.push((probability, command_fill_moments(minimum, maximum, mark)?));
            }
            let target = if order.side > 0 { (minimum, maximum) } else { (-maximum, -minimum) };
            let bounds = (
                target.0.checked_add(other_bounds.0).ok_or("reference minimum fill overflow")?,
                target.1.checked_add(other_bounds.1).ok_or("reference maximum fill overflow")?,
            );
            let filled = Interval::from_integer(i128::from(minimum))
                .hull(Interval::from_integer(i128::from(maximum)));
            let signed = Interval::from_integer(i128::from(target.0))
                .hull(Interval::from_integer(i128::from(target.1)));
            let maker_notional = filled.mul(price)?.add(other_notional)?.scale(input.money_per_lot_tick)?
                .max(Interval::point(0.0));
            let fee_slack = filled.add(Interval::from_integer(i128::from(other_fee_lots)))?.scale(fee_quantum)?.upper;
            let fees = maker_notional.scale(input.maker_fee_rate)?
                .add(Interval::new(-fee_slack, fee_slack)?)?;
            let fill_profit = signed.mul(mark.sub(price)?)?
                .add(other_edge)?.scale(input.money_per_lot_tick)?.sub(fees)?;
            let profit = origin.add(signed)?.mul(mark_change)?.scale(input.money_per_lot_tick)?.add(fill_profit)?;
            // With one other order and a known target fill, wealth is affine in
            // the other fill for each fixed Mark, price and fee. Its endpoints
            // enclose every partial fill, including a fill that flattens inventory.
            let profit = if let [other] = other_orders.as_slice() && minimum == maximum {
                work.charge(2)?;
                let target_position = i128::from(input.inventory_lots) + i128::from(target.0);
                let target_edge = signed.mul(mark.sub(price)?)?;
                let target_notional = filled.mul(price)?;
                let other_price = Interval::from_integer(i128::from(other.price_ticks));
                let edge_per_lot = Interval::from_integer(i128::from(input.touch.mark_ticks)
                    - i128::from(other.price_ticks)).scale(f64::from(other.side))?;
                let endpoint = |lots: i64| -> Result<Interval> {
                    let quantity = Interval::from_integer(i128::from(lots));
                    let position = target_position + i128::from(other.side) * i128::from(lots);
                    let notional = target_notional.add(quantity.mul(other_price)?)?;
                    let net = Interval::from_integer(position).mul(mark_change)?
                        .add(target_edge)?.add(quantity.mul(edge_per_lot)?)?
                        .sub(notional.scale(input.maker_fee_rate)?)?.scale(input.money_per_lot_tick)?;
                    let slack = Interval::from_integer(i128::from(maximum) + i128::from(lots))
                        .scale(fee_quantum)?.upper;
                    net.add(Interval::new(-slack, slack)?)
                };
                let joint = endpoint(0)?.hull(endpoint(other.remaining_lots)?);
                profit.clamp(joint.lower, joint.upper)?
            } else {
                profit
            };
            let prefix = Interval::from_integer(i128::from(target.0.min(0)) + i128::from(other_bounds.0))
                .hull(Interval::from_integer(i128::from(target.1.max(0)) + i128::from(other_bounds.1)));
            let exposure = origin.add(prefix)?.scale(input.money_per_lot_tick)?;
            let nearest = if exposure.contains(0.0) { 0.0 }
                else { exposure.lower.abs().min(exposure.upper.abs()) };
            let farthest = exposure.lower.abs().max(exposure.upper.abs());
            let running_risk = Interval::new(nearest, farthest)?.mul(Interval::new(nearest, farthest)?)?
                .mul(input.mark_variance_ticks2_per_second)?.mul(elapsed)?.max(Interval::point(0.0));
            let target_removed = match &effect {
                CommandEffect::Applied => command.operation == super::model::CommandOperation::Cancel,
                CommandEffect::Rejected => command.operation == super::model::CommandOperation::Post,
                CommandEffect::OldGenerationTerminated => true,
                CommandEffect::SettledFill(fill) => fill.shape.terminal,
                _ => false,
            };
            let residual = match (target_removed, other_orders.as_slice()) {
                (true, [order]) => continuation.resting_residual_after_review(
                    order, 0, order.remaining_lots, remaining, key.start_ns..=key.end_ns,
                )?,
                (true, [_, _, ..]) => continuation.joint_resting_residual.clone()
                    .ok_or("Unknown: concurrent successor orders lack joint continuation")?,
                _ => continuation_value,
            };
            let reward = ValueVector {
                maker_notional, profit, running_risk,
                resources: [Interval::point(input.requests), capital_seconds],
            }.add(&residual)?;
            Ok(InventoryReviewOutcome { probability, signed_fill_lots: bounds, reward, path_score: None, path_value: None })
        }).collect::<Result<Vec<_>>>()?;
        if let Some(rows) = &mut row_forecasts {
            rows.push((row.probability, mix_command_forecast(&outcome_forecasts, &mut forecast_scratch, work)?));
        }
        Ok(InventoryReviewRow { probability: row.probability, outcomes, fill_reward: None, fill_tails: None })
    }).collect::<Result<Vec<_>>>()?;
    if let Some((output, rows)) = forecast.zip(row_forecasts) {
        let [probability, lots, lots_squared, lot_mark_ticks] = mix_command_forecast(&rows, &mut forecast_scratch, work)?;
        *output = Some(FillMoments { probability, lots, lots_squared, lot_mark_ticks: Some(lot_mark_ticks) });
    }
    InventoryState::from_review_scored(
        input.inventory_lots, lattice, &reviews, &review.law, disposal, constraints, work,
    )
}

/// The hazards of one market state, with the first-arrival integrals of
/// each time segment memoized across the live order configurations at a cut.
pub(super) struct InventoryReviewKernel {
    hazards: Hazards,
    memory_h: Vec<Vec<f64>>,
    memory_error_by_decay: Vec<f64>,
    excitation: Vec<Vec<Vec<f64>>>,
    channels: usize,
    cache: std::collections::HashMap<(u64, u64), Integrals>,
    boundaries: std::collections::HashMap<u64, HazardBoundary>,
    mark_laws: Vec<crate::joint::hawkes::MarkLaw>,
    service_tails: std::collections::HashMap<ServiceTailKey, std::collections::HashMap<i64, Interval>>,
    fill_prefixes: std::collections::BTreeMap<SharedFillPrefixKey, SharedFillPrefix>,
    quantity_bands: std::collections::BTreeMap<i64, Vec<(i64, i64)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ServiceTailKey {
    channel: usize,
    quantity_support: (i64, Option<i64>),
    mass_bits: u64,
    front_bits: [u64; 2],
    service_bits: [u64; 2],
}

/// Eligibility is checked separately for each requested quantity. This key
/// retains the common conditional FIFO law and every operand of its sums.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SharedFillPrefixKey {
    service: ServiceTailKey,
    evidence: FillCellKey,
    rate_bits: Option<[u64; 2]>,
    mark_bits: [u64; 2],
    time_bits: [u64; 2],
}

#[derive(Default)]
struct SharedFillPrefix {
    points: Vec<FillMoments>,
    tails: std::sync::Arc<std::sync::RwLock<Vec<Interval>>>,
}
impl ServiceTailKey {
    fn new(channel: usize, quantity_support: (i64, Option<i64>), mass: f64, ahead: Interval, service: Interval) -> Self {
        Self {
            channel,
            quantity_support,
            mass_bits: mass.to_bits(),
            front_bits: [ahead.lower.to_bits(), ahead.upper.to_bits()],
            service_bits: [service.lower.to_bits(), service.upper.to_bits()],
        }
    }
}
impl InventoryReviewKernel {
    pub(super) fn new(input: &KernelInput<'_>) -> Result<Self> {
        input.validate()?;
        let p = &input.law.parameters;
        let n = p.channels.len();
        let baseline = p.baseline(input.features)?;
        // λ_i(u) = b_i + Σ_k c_ik e^{−β_k u}.
        let mut coefficients = vec![vec![Interval::point(0.0); p.beta.len()]; n];
        for (i, row) in p.excitation.iter().enumerate() {
            for (j, a) in row.iter().enumerate() {
                for (k, v) in a.iter().enumerate() {
                    let observed = Interval::point(input.memory_h[j][k]);
                    let omitted = Interval::new(0.0, input.memory_error_by_decay[k])?;
                    coefficients[i][k] = coefficients[i][k].add(observed.add(omitted)?.scale(*v)?)?
                        .max(Interval::point(0.0));
                }
            }
        }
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
            channels: n,
            memory_h: input.memory_h.to_vec(),
            memory_error_by_decay: input.memory_error_by_decay.to_vec(),
            excitation: p.excitation.clone(),
            cache: std::collections::HashMap::new(),
            boundaries: std::collections::HashMap::new(),
            mark_laws: p.channels.iter().map(|channel| channel.marks.clone()).collect(),
            service_tails: std::collections::HashMap::new(),
            fill_prefixes: std::collections::BTreeMap::new(),
            quantity_bands: std::collections::BTreeMap::new(),
        })
    }
    /// Whether `input` shares this kernel's market state and laws.
    fn matches(&self, input: &KernelInput<'_>) -> bool {
        let p = &input.law.parameters;
        p.channels.len() == self.channels
            && p.beta == self.hazards.beta
            && input.execution.touch_shift_rates == self.hazards.shift
            && p.baseline(input.features)
                .is_ok_and(|b| b == self.hazards.baseline)
            && input.memory_h == self.memory_h
            && input.memory_error_by_decay == self.memory_error_by_decay
            && p.excitation == self.excitation
            && p.channels.iter().map(|channel| &channel.marks).eq(self.mark_laws.iter())
    }
    fn cache_integrals(&mut self, a: f64, b: f64) -> Result<()> {
        let key = (a.to_bits(), b.to_bits());
        if self.cache.contains_key(&key) {
            return Ok(());
        }
        for time in [a, b] {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.boundaries.entry(time.to_bits()) {
                entry.insert(self.hazards.boundary(time)?);
            }
        }
        let integrals = self.hazards.first_arrival(a, b, &self.boundaries[&key.0], &self.boundaries[&key.1])?;
        self.cache.insert(key, integrals);
        Ok(())
    }

    pub(super) fn fill_forecast_rows(
        &mut self, input: &KernelInput<'_>, work: &mut dyn SolverWork,
    ) -> Result<Vec<StepRow>> {
        let mut rows = self.review_rows(input, true)?;
        for row in &mut rows {
            let Some(CalibratedFill::SharedService { order }) = row.execution.as_ref() else { continue };
            let order = *order;
            let fill_key = row.fill_key(input, order)?.ok_or("calibrated fill has no conditional key")?;
            let evidence = input.execution.fill_cell(fill_key, input.now_ns)
                .filter(|evidence| evidence.shared_service)
                .ok_or("shared FIFO execution lacks current service evidence")?;
            let (channel, mass) = row.trade_channel_mass.ok_or("calibrated fill has no public quantity mass")?;
            let support = row.trade_lot_support.ok_or("calibrated fill has no quantity support")?;
            let service = ServiceTailKey::new(channel, support, mass,
                input.orders[order].ahead_lots, input.execution.service_fraction);
            let rate = input.execution.fill_service_rate(fill_key, input.now_ns)
                .or(evidence.fill_rate_log_multiplier);
            let key = SharedFillPrefixKey {
                service, evidence: evidence.key,
                rate_bits: rate.map(|rate| [rate.lower.to_bits(), rate.upper.to_bits()]),
                mark_bits: [row.mark_change_ticks.lower.to_bits(), row.mark_change_ticks.upper.to_bits()],
                time_bits: [row.time_support_seconds.lower.to_bits(), row.time_support_seconds.upper.to_bits()],
            };
            let maximum = usize::try_from(input.orders[order].remaining_lots)
                .map_err(|_| "shared fill prefix quantity overflow")?;
            let retained = self.fill_prefixes.get(&key).map_or(0, |prefix| prefix.points.len());
            let additional = maximum.saturating_sub(retained);
            // Each of the two tails evaluates both interval endpoints, and
            // each endpoint can scan every empirical quantity bin.
            let per_lot = self.mark_laws[channel].bins.len().checked_add(1)
                .and_then(|count| count.checked_mul(4))
                .and_then(|count| count.checked_add(16))
                .ok_or("shared fill prefix work overflow")?;
            work.charge(additional.checked_mul(per_lot).and_then(|count| count.checked_add(1))
                .ok_or("shared fill prefix work overflow")?)?;
            reserve_solver_items::<FillMoments>(work, additional)?;
            reserve_solver_items::<Interval>(work, additional)?;
            if !self.fill_prefixes.contains_key(&key) {
                reserve_solver_items::<(SharedFillPrefixKey, SharedFillPrefix)>(work, 2)?;
                reserve_solver_items::<std::sync::RwLock<Vec<Interval>>>(work, 1)?;
                reserve_solver_items::<usize>(work, 2)?;
            }
            let prefix = self.fill_prefixes.entry(key).or_default();
            prefix.points.try_reserve_exact(additional)
                .map_err(|error| format!("shared fill prefix allocation failed: {error}"))?;
            let mut tails = prefix.tails.write().map_err(|_| "FIFO tail cache is poisoned")?;
            if tails.len() != prefix.points.len() {
                return Err("shared FIFO moment and tail prefixes disagree".into());
            }
            tails.try_reserve_exact(additional)
                .map_err(|error| format!("shared FIFO tail allocation failed: {error}"))?;
            let physical = ServiceTailKey {
                front_bits: [0.0_f64.to_bits(); 2],
                service_bits: [1.0_f64.to_bits(); 2],
                ..service
            };
            let marks = &self.mark_laws[channel];
            while prefix.points.len() < maximum {
                let lots = i64::try_from(prefix.points.len() + 1).map_err(|_| "shared fill prefix quantity overflow")?;
                let structural = structural_service_tail(marks, service, lots)?;
                let tail = match rate {
                    Some(rate) => calibrate_hazard_tail(structural, rate)?,
                    None => structural,
                };
                let cap = structural_service_tail(marks, physical, lots)?.upper;
                let cap = tails.last().map_or(cap, |previous| cap.min(previous.upper));
                let tail = tail.clamp(0.0, cap)
                    .map_err(|_| "Unknown: shared service contradicts physical quantity support")?
                    .probability()?;
                let prior = prefix.points.last().copied().unwrap_or_else(FillMoments::zero);
                let weight = Interval::from_integer(2 * i128::from(lots) - 1);
                // This is a support enclosure of the joint moment. Each
                // C_k retains the conditional Mark support on its fill event.
                let joint = tail.mul(row.mark_change_ticks)?;
                let moments = FillMoments {
                    probability: tails.first().copied().unwrap_or(tail),
                    lots: prior.lots.add(tail)?,
                    lots_squared: prior.lots_squared.add(weight.mul(tail)?)?,
                    lot_mark_ticks: Some(prior.lot_mark_ticks.ok_or("shared fill prefix lacks joint moment")?.add(joint)?),
                };
                prefix.points.push(moments);
                tails.push(tail);
            }
            let moments = maximum.checked_sub(1).map_or(FillMoments::zero(), |index| prefix.points[index]);
            row.shared_fill_moments = Some((order, moments));
            row.shared_fill_prefix = Some(key);
        }
        Ok(rows)
    }

    pub(super) fn matched_fill_probability(&mut self, input: &KernelInput<'_>, order: usize) -> Result<Interval> {
        let mut total = Interval::point(0.0);
        for row in self.review_rows(input, false)? {
            if let Some(fill) = row.fills.iter().find(|fill| fill.order == order && fill.lots.upper > 0.0) {
                let lower = if fill.lots.lower > 0.0 { row.probability.lower } else { 0.0 };
                total = total.add(Interval::new(lower, row.probability.upper)?)?;
            }
        }
        total.probability()
    }

    fn review_rows(&mut self, input: &KernelInput<'_>, project_fill_moments: bool) -> Result<Vec<StepRow>> {
        input.validate()?;
        if !self.matches(input) {
            return Err("kernel input does not share the review's market state".into());
        }
        let horizon = input.horizon_seconds;
        let mut breaks: Vec<_> = ARRIVAL_BOUNDARIES_NS.into_iter()
            .map(|ns| ns as f64 / 1e9)
            .filter(|&seconds| seconds < horizon)
            .collect();
        breaks.push(0.0);
        breaks.push(horizon);
        breaks.sort_by(|a, b| a.partial_cmp(b).expect("finite breakpoints"));
        breaks.dedup();

        let bids = Ladder::build(input, 1)?;
        let asks = Ladder::build(input, -1)?;
        let trade_channels = self.mark_laws.iter().enumerate().map(|(channel, marks)| {
            let aggressor = input.law.aggressor_of_channel(channel)?;
            let ladder = if aggressor < 0 { &bids } else { &asks };
            let cells = ladder.quantity_cells(marks, input.execution.service_fraction)?;
            Ok((aggressor, ladder, cells))
        }).collect::<Result<Vec<_>>>()?;
        let mut rows = Vec::new();
        let reward_base = RewardContext::from_input(input);
        // The modeled arrivals do not identify the change in the official Mark.
        let mark_change = input.mark_support_ticks.sub(Interval::from_integer(i128::from(input.touch.mark_ticks)))?;
        for segment in breaks.windows(2) {
            let (a, b) = (segment[0], segment[1]);
            if b <= a {
                continue;
            }
            self.cache_integrals(a, b)?;
            let integrals = &self.cache[&(a.to_bits(), b.to_bits())];
            // Same-price aggregate notifications on each channel.
            for (channel, (aggressor, ladder, cells)) in trade_channels.iter().enumerate() {
                let aggressor = *aggressor;
                let (probability, elapsed) = integrals.channel(channel, a, b);
                if probability.upper <= 0.0 {
                    continue;
                }
                let marks = &self.mark_laws[channel];
                for cell in cells {
                    let row_probability = probability.mul(cell.probability)?.probability()?;
                    if row_probability.upper <= 0.0 {
                        continue;
                    }
                    let fills: Vec<Fill> = cell
                        .fills
                        .iter()
                        .map(|(order, lots)| Fill {
                            order: *order,
                            lots: *lots,
                        })
                        .collect();
                    let execution = if project_fill_moments
                        && let [(order, _, ahead)] = ladder.own.as_slice()
                    {
                        let context = FillContext::new(&input.touch, &input.orders[*order], &input.law.features, input.features)?;
                        let key = FillCellKey::for_trade(context, Interval::new(a, b)?)?;
                        let maximum = fills.iter().find(|fill| fill.order == *order)
                            .map_or(0, |fill| fill.lots.upper as i64);
                        if let Some(evidence) = input.execution.fill_cell(key, input.now_ns)
                            && evidence.shared_service
                        {
                            Some(CalibratedFill::SharedService { order: *order })
                        } else if let Some(evidence) = input.execution.fill_cell(key, input.now_ns) {
                            let service_rate = input.execution.fill_service_rate(key, input.now_ns);
                            let key = ServiceTailKey::new(channel, cell.quantity_support,
                                cell.probability.lower, *ahead, input.execution.service_fraction);
                            let bands = self.quantity_bands.entry(maximum)
                                .or_insert_with(|| FillCellKey::quantity_bands_through(maximum));
                            let tails = shared_service_tails(
                                &mut self.service_tails, key, marks, bands,
                            )?;
                            // Ahead volume can disappear through cancellation.
                            // Total traded volume remains a necessary condition
                            // for filling the quote, irrespective of that motion.
                            let physical_key = ServiceTailKey::new(channel, cell.quantity_support,
                                cell.probability.lower, Interval::point(0.0), Interval::point(1.0));
                            let physical_tails = shared_service_tails(
                                &mut self.service_tails, physical_key, marks, bands,
                            )?;
                            evidence.outcomes_with_service_for_bands(
                                &tails, &physical_tails, service_rate, cell.probability.lower,
                                maximum, mark_change, bands,
                            )
                                .map(|outcomes| CalibratedFill::Projected { order: *order, outcomes })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let structural_execution = if project_fill_moments
                        && let [(order, _, ahead)] = ladder.own.as_slice()
                    {
                        let key = ServiceTailKey::new(channel, cell.quantity_support, cell.probability.lower,
                            *ahead, input.execution.service_fraction);
                        let maximum = input.orders[*order].remaining_lots;
                        let bands = self.quantity_bands.entry(maximum)
                            .or_insert_with(|| FillCellKey::quantity_bands_through(maximum));
                        Some((*order, shared_service_tails(&mut self.service_tails, key, marks, bands)?))
                    } else {
                        None
                    };
                    let mut reward = reward_base.row(
                        &input.orders,
                        &[],
                        mark_change,
                        elapsed,
                    )?;
                    for at_price in fills.chunk_by(|a, b| {
                        input.orders[a.order].price_ticks == input.orders[b.order].price_ticks
                    }) {
                        let (minimum, maximum) =
                            fill_total_bounds(&input.orders, at_price, cell.service_lots_upper)?;
                        let aggregate = Fill {
                            order: at_price[0].order,
                            lots: Interval::from_integer(i128::from(minimum))
                                .hull(Interval::from_integer(i128::from(maximum))),
                        };
                        let conditional = reward_base.row(
                            &input.orders, &[aggregate], mark_change, elapsed,
                        )?;
                        reward = reward.hull(&conditional)?;
                    }
                    rows.push(StepRow {
                        event: EventTag::AggregateTrade { aggressor },
                        probability: row_probability,
                        elapsed_seconds: elapsed,
                        time_support_seconds: Interval::new(a, b)?,
                        reward,
                        fills,
                        execution,
                        shared_fill_moments: None,
                        shared_fill_prefix: None,
                        structural_execution,
                        trade_channel_mass: Some((channel, cell.probability.lower)),
                        service_lots_upper: cell.service_lots_upper,
                        mark_change_ticks: mark_change,
                        trade_lot_support: Some(cell.quantity_support),
                        bid_after_ticks: input.touch.bid_ticks,
                        ask_after_ticks: input.touch.ask_ticks,
                    });
                }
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
                        shared_fill_prefix: None,
                        structural_execution: None,
                        trade_channel_mass: None,
                        service_lots_upper: None,
                        mark_change_ticks: mark_change,
                        trade_lot_support: None,
                        bid_after_ticks: bid_after,
                        ask_after_ticks: ask_after,
                    });
                }
            }
        }
        // Nothing by the horizon.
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
        )?;
        rows.push(StepRow {
            event: EventTag::Horizon,
            probability: survival,
            elapsed_seconds: elapsed,
            time_support_seconds: elapsed,
            reward,
            fills: Vec::new(),
            execution: None,
            shared_fill_moments: None,
            shared_fill_prefix: None,
            structural_execution: None,
            trade_channel_mass: None,
            service_lots_upper: None,
            mark_change_ticks: mark_change,
            trade_lot_support: None,
            bid_after_ticks: input.touch.bid_ticks,
            ask_after_ticks: input.touch.ask_ticks,
        });
        // The rows enclose the law: their total mass must contain 1.
        let total = Interval::sum(rows.iter().map(|row| row.probability))?;
        if total.lower > 1.0 + 1e-9 || total.upper < 1.0 - 1e-9 {
            return Err(format!(
                "step rows do not enclose unit probability: [{}, {}]",
                total.lower, total.upper
            ));
        }
        Ok(rows)
    }
}

impl KernelInput<'_> {
    fn validate(&self) -> Result<()> {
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
            || self.touch.mark_ticks <= 0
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
    baseline: Vec<f64>,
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

fn exponential_decay(seconds: Interval, beta: f64) -> Result<Interval> {
    if seconds == Interval::point(0.0) {
        return Ok(Interval::point(1.0));
    }
    seconds.scale(-beta)?.exp()?.probability()
}

fn event_probability(mean: Interval) -> Result<Interval> {
    if mean == Interval::point(0.0) {
        return Ok(Interval::point(0.0));
    }
    Interval::new(
        (-(-mean.lower).exp_m1()).next_down().max(0.0),
        (-(-mean.upper).exp_m1()).next_up().min(1.0),
    )
}

impl Hazards {
    fn boundary(&self, time: f64) -> Result<HazardBoundary> {
        let decay = self.beta.iter().map(|&beta| exponential_decay(Interval::point(time), beta))
            .collect::<Result<Vec<_>>>()?;
        let rates = self.baseline.iter().zip(&self.coefficients).map(|(&baseline, row)| {
            row.iter().zip(&decay).try_fold(Interval::point(baseline), |rate, (&coefficient, &factor)| {
                rate.add(coefficient.mul(factor)?)
            }).map(|rate| rate.max(Interval::point(0.0)))
        }).collect::<Result<Vec<_>>>()?;
        let survival = if time == 0.0 {
            Interval::point(1.0)
        } else {
            let mean = self.compensator(Interval::point(time), std::iter::repeat_n(Interval::point(1.0), self.beta.len()))?;
            let empty = crate::joint::hawkes::batch::empty_probability;
            Interval::new(empty(mean.upper).next_down(), empty(mean.lower).next_up())?.probability()?
        };
        Ok(HazardBoundary { decay, rates, survival })
    }
    /// Integrated public and touch intensities over [a, b].
    fn compensator(&self, width: Interval, decay: impl Iterator<Item = Interval>) -> Result<Interval> {
        let baseline = Interval::sum(self.baseline.iter().copied().map(Interval::point))?;
        let mut total = baseline.add(self.shift[0])?.add(self.shift[1])?.mul(width)?;
        for (k, (&beta, decay_at_start)) in self.beta.iter().zip(decay).enumerate() {
            let loss = event_probability(width.scale(beta)?.max(Interval::point(0.0)))?;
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
        let occupancy = before.mul(event_probability(self.compensator(width, start.decay.iter().copied())?)?)?.probability()?;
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
struct LadderCell {
    probability: Interval,
    fills: Vec<(usize, Interval)>,
    quantity_support: (i64, Option<i64>),
    service_lots_upper: Option<i64>,
}

fn shared_service_tails(
    cache: &mut std::collections::HashMap<ServiceTailKey, std::collections::HashMap<i64, Interval>>,
    key: ServiceTailKey,
    marks: &crate::joint::hawkes::MarkLaw,
    bands: &[(i64, i64)],
) -> Result<Vec<Interval>> {
    use std::collections::hash_map::Entry;

    let tails = cache.entry(key).or_default();
    bands.iter().skip(1).map(|&(lots, _)| {
        let tail = match tails.entry(lots) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => *entry.insert(structural_service_tail(marks, key, lots)?),
        };
        Ok(tail)
    }).collect()
}

fn structural_service_tail(marks: &crate::joint::hawkes::MarkLaw, key: ServiceTailKey, lots: i64) -> Result<Interval> {
    let (first, last) = key.quantity_support;
    let cell_mass = f64::from_bits(key.mass_bits);
    let rounded_lots = lots as f64;
    let lot_bound = match (rounded_lots as i128).cmp(&i128::from(lots)) {
        std::cmp::Ordering::Less => Interval::new(rounded_lots, rounded_lots.next_up())?,
        std::cmp::Ordering::Equal => Interval::point(rounded_lots),
        std::cmp::Ordering::Greater => Interval::new(rounded_lots.next_down(), rounded_lots)?,
    };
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
        let threshold = threshold as i64;
        if threshold <= first {
            return Ok(1.0);
        }
        if last.is_some_and(|upper| threshold > upper) {
            return Ok(0.0);
        }
        let numerator = marks.quantity_interval_mass_below_range(0, threshold, last)?;
        if lower {
            Ok((numerator.next_down() / cell_mass.next_up()).next_down().clamp(0.0, 1.0))
        } else if cell_mass.next_down() <= 0.0 {
            Ok(1.0)
        } else {
            Ok((numerator.next_up() / cell_mass.next_down()).next_up().clamp(0.0, 1.0))
        }
    };
    let ahead = key.front_bits.map(f64::from_bits);
    let service = key.service_bits.map(f64::from_bits);
    Interval::new(tail_at(ahead[1], service[0], true)?, tail_at(ahead[0], service[1], false)?)
}

impl Ladder {
    fn quantity_cells(
        &self,
        marks: &crate::joint::hawkes::MarkLaw,
        service_fraction: Interval,
    ) -> Result<Vec<LadderCell>> {
        let probability = marks.quantity_interval_mass_below_range(0, 1, None)?;
        if probability <= 0.0 {
            return Ok(Vec::new());
        }
        let upper_service = if service_fraction.upper == 0.0 { 0.0 } else { f64::INFINITY };
        let mut fills = Vec::new();
        for (order, lots, start) in &self.own {
            let minimum = (service_fraction.lower - start.upper).floor().clamp(0.0, *lots as f64);
            let maximum = (upper_service - start.lower).floor().clamp(minimum, *lots as f64);
            if maximum > 0.0 {
                fills.push((*order, Interval::new(minimum, maximum)?));
            }
        }
        Ok(vec![LadderCell {
            probability: Interval::point(probability),
            fills,
            quantity_support: (1, None),
            service_lots_upper: None,
        }])
    }

    fn build(input: &KernelInput<'_>, passive: i8) -> Result<Self> {
        let mut orders: Vec<_> = input.orders.iter().enumerate()
            .filter(|(_, order)| order.side == passive && order.remaining_lots > 0)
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
                    ahead_upper + (total - order.remaining_lots) as f64,
                )?;
                own.push((index, order.remaining_lots, start));
            }
        }
        Ok(Self { own })
    }
}

/// Reward assembly shared by every row of a step (final design §8.1):
/// ΔΠ = q(M′−M) + Σ F_k(M′−p_k) − fees + funding, ΔV^M = Σ |F_k| p_k,
/// ΔR = q² v τ, Δc = (requests, capital × τ).
struct RewardContext {
    inventory_lots: i64,
    mark_ticks: i64,
    money_per_lot_tick: f64,
    maker_fee_rate: f64,
    variance: Interval,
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
            variance: input.mark_variance_ticks2_per_second,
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
    ) -> Result<ValueVector> {
        let money = self.money_per_lot_tick;
        let q0 = Interval::from_integer(i128::from(self.inventory_lots));
        let mut notional = Interval::point(0.0);
        let mut trade_cash_ticks = Interval::point(0.0);
        let mut inventory_after = q0;
        for fill in fills {
            let order = &orders[fill.order];
            let price = Interval::from_integer(i128::from(order.price_ticks));
            notional = notional.add(fill.lots.mul(price)?)?;
            let signed = fill.lots.scale(f64::from(order.side))?;
            inventory_after = inventory_after.add(signed)?;
            trade_cash_ticks = trade_cash_ticks.add(signed.mul(
                Interval::from_integer(i128::from(self.mark_ticks) - i128::from(order.price_ticks)),
            )?)?;
        }
        let notional_money = notional.scale(money)?;
        let fees = notional_money.scale(self.maker_fee_rate)?;
        let profit = inventory_after.mul(mark_change)?.add(trade_cash_ticks)?
            .scale(money)?.sub(fees)?;
        let exposure_money = q0.scale(money)?;
        let running_risk = exposure_money
            .mul(exposure_money)?
            .mul(self.variance)?
            .mul(elapsed)?;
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
            baseline: vec![0.1],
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
            remaining_lots: 2,
            ahead_lots: Interval::point(0.0),
            resting_age: RestingAge::Entry,
        });
        let fills = vec![
            Fill { order: 0, lots: Interval::new(0.0, 2.0)? },
            Fill { order: 1, lots: Interval::new(0.0, 2.0)? },
        ];
        assert_eq!(fill_total_bounds(&orders, &fills, None)?, (0, 4));
        assert_eq!(fill_total_bounds(&orders, &fills, Some(3))?, (0, 3));
        Ok(())
    }
}
