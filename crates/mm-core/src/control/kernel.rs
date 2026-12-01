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
use super::inventory::{SolverWork, reserve_solver_buffers, reserve_solver_items, InventoryFillExecutionBand, InventoryFillReward, InventoryFillTails, InventoryReviewLaw, InventoryReviewOutcome, InventoryReviewPath, InventoryReviewRow, InventoryReviewTiming, InventoryState};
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
    pub mark_variation: super::mark_risk::MarkVariation,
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
    pub aggregate_channel: Option<usize>,
    /// Mark change over the step, ticks.
    pub mark_change_ticks: Interval,

    /// Inclusive lot bounds, with an open upper tail represented by None.
    pub trade_lot_support: Option<(i64, Option<i64>)>,
    /// External touch after the step, ticks.
    pub bid_after_ticks: i64,
    pub ask_after_ticks: i64,
}

impl StepRow {
    fn review_timing(&self) -> InventoryReviewTiming {
        InventoryReviewTiming {
            expected_seconds: self.elapsed_seconds,
            support_seconds: self.time_support_seconds,
            at_deadline: self.event == EventTag::Horizon,
        }
    }

    fn terminal_branch_sha256(&self, context_sha256: &str) -> Result<String> {
        crate::joint::controller::fingerprint(&(
            "terminal-command-public-row-v2", context_sha256, self.event, self.aggregate_channel,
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

// Each surviving order retains at least one lot. A removed order has filled
// its remaining quantity unless the command outcome specifies its fill.
fn resting_successor_inventory(
    inventory: i64,
    orders: &[(usize, &KernelOrder)],
    remaining: &[(i64, i64)],
    mask: usize,
    command_fill: Option<(usize, i64)>,
) -> Result<std::ops::RangeInclusive<i64>> {
    let mut bounds = (inventory, inventory);
    for (index, ((_, order), &(minimum, maximum))) in orders.iter().zip(remaining).enumerate() {
        let (low, high) = if let Some((_, filled)) = command_fill.filter(|(target, _)| *target == index) {
            (filled, filled)
        } else if mask & (1usize << index) != 0 {
            (order.remaining_lots - maximum, order.remaining_lots - minimum.max(1))
        } else {
            (order.remaining_lots, order.remaining_lots)
        };
        let delta = if order.side > 0 { (low, high) } else { (-high, -low) };
        bounds.0 = bounds.0.saturating_add(delta.0);
        bounds.1 = bounds.1.saturating_add(delta.1);
    }
    Ok(bounds.0..=bounds.1)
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
    work: &mut dyn SolverWork,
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
    let mut portfolios: Vec<(i64, Vec<KernelOrder>)> = vec![(inventory, base)];
    for order in others {
        work.charge(portfolios.len())?;
        let maximum = if reached(order) { order.remaining_lots } else { 0 };
        let mut next = Vec::with_capacity(portfolios.len().saturating_mul(maximum as usize + 1));
        for (inventory, orders) in &portfolios {
            for lots in 0..=maximum {
                let mut orders = orders.clone();
                if lots < order.remaining_lots {
                    let mut survivor = order.clone();
                    survivor.remaining_lots -= lots;
                    if lots > 0 {
                        survivor.ahead_lots = Interval::point(0.0);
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
    // An unconfirmed Cancel of the surviving target is in flight since the cut.
    let cancelled: Vec<_> = (cancel_in_flight && target_survives).then(|| target.key.clone()).into_iter().collect();
    let roots = portfolios.into_iter()
        .map(|(inventory, orders)| valuation.successor(row, inventory, orders, &cancelled))
        .collect::<Result<Vec<_>>>()?;
    hull_values(&valuation.residuals(&roots, work)?)
}

fn source_resting_age(order: &KernelOrder) -> Option<u64> {
    match order.resting_age {
        RestingAge::Entry => Some(0),
        RestingAge::Confirmed(age) => Some(age),
        RestingAge::Unknown => None,
    }
}

fn command_joint_resting_value(
    continuation: &super::snapshot::LocalContinuation,
    input: &KernelInput<'_>,
    target: &KernelOrder,
    target_fill_lots: i64,
    target_survives: bool,
    source_age_ns: std::ops::RangeInclusive<u64>,
    work: &mut dyn SolverWork,
) -> Result<ValueVector> {
    let order_count = input.orders.len().saturating_add(1);
    reserve_solver_items::<(usize, &KernelOrder)>(work, order_count)?;
    let mut ordered = Vec::new();
    ordered.try_reserve_exact(order_count)
        .map_err(|_| "command portfolio order allocation failed")?;
    ordered.extend(input.orders.iter().enumerate().filter(|(_, order)| order.key.id != target.key.id));
    ordered.push((input.orders.len(), target));
    ordered.sort_by_key(|(_, order)| (
        order.side, order.price_ticks, order.total_lots, order.remaining_lots,
        order.ahead_lots.lower.to_bits(), order.ahead_lots.upper.to_bits(),
        match order.resting_age { RestingAge::Confirmed(age) => age, _ => u64::MAX },
    ));
    if ordered.len() >= usize::BITS as usize {
        return Err("Unknown: command portfolio exceeds subset mask capacity".into());
    }
    let mask_capacity = 1usize.checked_shl(ordered.len() as u32)
        .ok_or("Unknown: command subset mask capacity overflow")?;
    reserve_solver_items::<usize>(work, mask_capacity)?;
    work.charge(mask_capacity)?;
    if ordered.windows(2).any(|pair| {
        let left = pair[0].1;
        let right = pair[1].1;
        left.side == right.side && left.price_ticks == right.price_ticks
            && left.total_lots == right.total_lots && left.remaining_lots == right.remaining_lots
            && left.ahead_lots == right.ahead_lots && left.resting_age == right.resting_age
    }) {
        return Err("Unknown: command source portfolio contains indistinguishable orders".into());
    }
    let target_index = ordered.iter().position(|(_, order)| order.key == target.key)
        .ok_or("Unknown: command target is outside the source portfolio")?;
    let ages_at_review = |order: &KernelOrder| match order.resting_age {
        RestingAge::Entry => Some((0, *source_age_ns.end())),
        RestingAge::Confirmed(age) => Some((
            age.checked_add(*source_age_ns.start())?,
            age.checked_add(*source_age_ns.end())?,
        )),
        RestingAge::Unknown => None,
    };
    let portfolio_match_work = continuation.joint_resting_portfolios.len()
        .saturating_mul(ordered.len());
    work.charge(portfolio_match_work)?;
    let mut portfolios = continuation.joint_resting_portfolios.iter().filter(|portfolio| {
        portfolio.inventory_lots == input.inventory_lots
            && portfolio.spread_ticks == input.touch.spread_ticks()
            && portfolio.orders.len() == ordered.len()
            && ordered.iter().enumerate().all(|(index, (_, order))| {
                let descriptor = &portfolio.orders[index];
                descriptor.side == order.side && descriptor.price_ticks == order.price_ticks
                    && descriptor.total_lots == order.total_lots
                    && descriptor.minimum_remaining_lots <= order.remaining_lots
                    && descriptor.maximum_remaining_lots >= order.remaining_lots
                    && descriptor.ahead_lots.lower <= order.ahead_lots.lower
                    && descriptor.ahead_lots.upper >= order.ahead_lots.upper
                    && source_resting_age(order).is_some_and(|age| {
                        (descriptor.minimum_resting_age_ns..=descriptor.maximum_resting_age_ns).contains(&age)
                    })
            })
    });
    let mut possible_masks = Vec::new();
    possible_masks.try_reserve_exact(mask_capacity)
        .map_err(|_| "command successor mask allocation failed")?;
    possible_masks.push(0usize);
    reserve_solver_items::<(i64, i64)>(work, ordered.len())?;
    work.charge(ordered.len())?;
    let mut survivor_remaining = Vec::new();
    survivor_remaining.try_reserve_exact(ordered.len())
        .map_err(|_| "command successor quantity allocation failed")?;
    for (index, (_, order)) in ordered.iter().enumerate() {
        let (minimum_remaining, maximum_remaining) = if index == target_index {
            if !(0..=order.remaining_lots).contains(&target_fill_lots)
                || target_survives && target_fill_lots == order.remaining_lots
            {
                return Err("Unknown: command target fill is incompatible with its successor".into());
            }
            let remaining = if target_survives { order.remaining_lots - target_fill_lots } else { 0 };
            (remaining, remaining)
        } else {
            // The common public review does not identify private concurrent fills.
            (0, order.remaining_lots)
        };
        survivor_remaining.push((minimum_remaining, maximum_remaining));

        reserve_solver_items::<usize>(work, mask_capacity)?;
        work.charge(mask_capacity)?;
        let mut next_masks = Vec::new();
        next_masks.try_reserve_exact(mask_capacity)
            .map_err(|_| "command successor mask allocation failed")?;
        for mask in possible_masks {
            if maximum_remaining > 0 {
                next_masks.push(mask | (1usize << index));
            }
            if minimum_remaining == 0 {
                next_masks.push(mask & !(1usize << index));
            }
        }
        next_masks.sort_unstable();
        next_masks.dedup();
        possible_masks = next_masks;
    }
    let mut residual = None::<ValueVector>;
    let mut joint_portfolio = None;
    for mask in possible_masks {
        if mask == 0 {
            let value = ValueVector::zero();
            residual = Some(match residual {
                Some(prior) => prior.hull(&value)?,
                None => value,
            });
            continue;
        }
        let portfolio = match joint_portfolio {
            Some(portfolio) => portfolio,
            None => {
                let portfolio = portfolios.next().ok_or("Unknown: command lacks an exact joint resting portfolio")?;
                if portfolios.next().is_some() {
                    return Err("Unknown: command joint resting portfolio match is ambiguous".into());
                }
                joint_portfolio = Some(portfolio);
                portfolio
            }
        };
        let subset_search_levels = usize::BITS - portfolio.subsets.len().leading_zeros();
        let subset_search_work = (subset_search_levels as usize + 1)
            .saturating_mul(ordered.len());
        work.charge(ordered.len())?;
        for inventory in resting_successor_inventory(
            input.inventory_lots, &ordered, &survivor_remaining, mask, Some((target_index, target_fill_lots)),
        )? {
            work.charge(subset_search_work)?;
            let subset_index = portfolio.subsets.binary_search_by_key(
                &(inventory, mask), super::snapshot::RestingPortfolioSubsetBounds::key,
            ).map_err(|_| "Unknown: command joint evidence lacks a reachable survivor subset")?;
            let subset = &portfolio.subsets[subset_index];
            work.charge(subset.members.len())?;
            for member in &subset.members {
                let source_index = member.source_order_index as usize;
                let descriptor = portfolio.orders.get(source_index)
                    .ok_or("Unknown: command subset member is outside the source portfolio")?;
                let source_order = ordered.get(source_index)
                    .ok_or("Unknown: command subset member is outside the current portfolio")?.1;
                let remaining = survivor_remaining.get(source_index)
                    .ok_or("Unknown: command survivor is outside the source portfolio")?;
                if member.side != descriptor.side || member.price_ticks != descriptor.price_ticks
                    || member.total_lots != descriptor.total_lots
                    || member.minimum_remaining_lots > remaining.0.max(1)
                    || member.maximum_remaining_lots < remaining.1
                    || member.ahead_lots.lower > 0.0
                    || member.ahead_lots.upper < source_order.ahead_lots.upper
                {
                    return Err("Unknown: command joint subset does not cover its survivor quantity".into());
                }
                if !ages_at_review(source_order).is_some_and(|(youngest, oldest)| {
                    member.minimum_resting_age_ns <= youngest
                        && member.maximum_resting_age_ns >= oldest
                }) {
                    return Err("Unknown: command joint subset does not cover successor resting age".into());
                }
            }
            residual = Some(match residual {
                Some(value) => value.hull(&subset.residual)?,
                None => subset.residual.clone(),
            });
        }
    }
    residual.ok_or_else(|| "Unknown: command lacks joint resting successor evidence".into())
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

    fn fill_probability(&self, order: usize, scratch: &mut MixtureScratch) -> Result<Interval> {
        if let Some((target, moments)) = self.shared_fill_moments
            && target == order
        {
            return Ok(moments.probability);
        }
        if matches!(self.execution.as_ref(), Some(CalibratedFill::SharedService { order: target }) if *target == order) {
            return Err("shared FIFO execution lacks its moment prefix".into());
        }
        if let Some(CalibratedFill::Projected { order: target, outcomes }) = &self.execution
            && *target == order
        {
            return scratch.interval(outcomes.iter().map(|fill| {
                let indicator = Interval {
                    lower: if fill.lots.lower >= 1.0 { 1.0 } else { 0.0 },
                    upper: if fill.lots.upper >= 1.0 { 1.0 } else { 0.0 },
                };
                (fill.outcome.probability, indicator)
            })).and_then(|moments| moments.probability());
        }
        Ok(if self.fills.iter().any(|fill| fill.order == order) {
            Interval { lower: 0.0, upper: 1.0 }
        } else {
            Interval::point(0.0)
        })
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
    command_cells: std::collections::BTreeMap<super::model::CommandEffectKey, usize>,
    market_parameters_sha256: String,
    touch: Touch,
    mark_support_ticks: Interval,
    touch_shift_up_fraction: [Interval; 2],
    reviews_per_second: Interval,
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
        if deadline_seconds.lower != deadline_seconds.upper {
            work.charge(rows.len())?;
            // Over a fixed market law, an arrival bucket gains mass as the
            // deadline moves right. The no-arrival branch loses mass.
            let earliest_survival = kernel.boundaries.get(&deadline_seconds.lower.to_bits())
                .ok_or("inventory review lacks the earliest deadline boundary")?.survival;
            let reward_base = RewardContext::from_input(input);
            for row in &mut rows {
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
        let reviews_per_second = Interval::point(1.0).div_positive(duration)?;
        reserve_solver_items::<Interval>(work, rows.len())?;
        work.charge(rows.len())?;
        let mark_variation_by_row = rows.iter().map(|row| input.mark_variation.for_review(row.time_support_seconds))
            .collect::<Result<Vec<_>>>()?;
        let mark_variation_per_second = scratch.interval(rows.iter().map(|row| row.probability)
            .zip(mark_variation_by_row.iter().copied()))?.mul(reviews_per_second)?;
        let law = InventoryReviewLaw::new(
            rows.iter().filter(|row| row.probability.upper > 0.0)
                .map(|row| (row.probability, row.review_timing())),
            reviews_per_second, input.now_ns, operating_end_ns, review_end_ns, deadline_seconds, work,
        )?;
        Ok(Self {
            rows,
            kernel,
            law,
            command_cells: std::collections::BTreeMap::new(),
            market_parameters_sha256: input.law.parameters_sha256.clone(),
            touch: input.touch.clone(),
            mark_support_ticks: input.mark_support_ticks,
            touch_shift_up_fraction: input.execution.touch_shift_up_fraction,
            reviews_per_second,
            mark_ticks_per_second: mark_move.div_positive(duration)?,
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
        for (row, &variation) in self.rows.iter().zip(&self.mark_variation_by_row)
            .filter(|(row, _)| row.probability.upper > 0.0)
        {
            let mut reward = ValueVector::zero();
            reward.profit = exposure.mul(row.mark_change_ticks)?;
            reward.running_risk = exposure_squared.mul(variation)?.max(Interval::point(0.0));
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

    pub(super) fn resting_forecast_rows(
        &mut self, input: &KernelInput<'_>, work: &mut dyn SolverWork,
    ) -> Result<Vec<StepRow>> {
        self.kernel.fill_forecast_rows(input, work)
    }

    /// Keep all confirmed orders through the same public review used
    /// to value a command on one of them.
    pub(super) fn keeping_state(
        &mut self, input: &KernelInput<'_>, continuation: &super::snapshot::LocalContinuation,
        fee_rounding_scale: u8, lattice: &std::ops::RangeInclusive<i64>,
        disposal: ValueVector, constraints: &super::reward::OperatingConstraints,
        values: Option<&super::inventory::InventoryValues>, contract: &crate::contracts::Contract,
        levels: Option<&super::resting::DisplayedLevels>, work: &mut dyn SolverWork,
    ) -> Result<InventoryState> {
        self.require_source(input, continuation.operating_end_ns, Interval::point(input.horizon_seconds))?;
        if fee_rounding_scale > 18 || input.requests != 0.0 {
            return Err("invalid Keep review economics".into());
        }
        let gross = input.orders.iter().try_fold(input.inventory_lots.unsigned_abs(), |gross, order| {
            gross.checked_add(order.remaining_lots.unsigned_abs()).ok_or("Keep review gross exposure overflow")
        })?;
        if input.orders.iter().any(|order| !continuation.covers_order_price(order))
            || gross > u64::from(continuation.maximum_gross_lots)
            || gross - input.inventory_lots.unsigned_abs() > u64::from(continuation.maximum_order_portfolio_lots)
            || input.orders.iter().filter(|order| order.remaining_lots > 0).count() >= usize::BITS as usize {
            return Err("Unknown: Keep review outside the certified gross domain".into());
        }
        let seconds_to_end = continuation.operating_end_ns.checked_sub(input.now_ns)
            .ok_or("Unknown: Keep review is past the operating endpoint")? as f64 / 1e9;
        let fee_quantum = 10_f64.powi(-i32::from(fee_rounding_scale)).next_up();
        let rows = self.resting_forecast_rows(input, work)?;
        let row_work = rows.len().saturating_mul(input.orders.len().max(1));
        work.charge(row_work)?;
        // Share probability dependencies only after matching the entire ordered
        // public partition. Own fills and rewards belong to the conditional law.
        let public_row = |row: &StepRow| (
            row.event, row.probability, row.elapsed_seconds, row.time_support_seconds,
            row.mark_change_ticks, row.trade_lot_support, row.bid_after_ticks, row.ask_after_ticks,
        );
        work.charge(self.rows.len().saturating_add(rows.len()))?;
        let same_public_law = self.rows.iter().filter(|row| row.probability.upper > 0.0).map(public_row)
            .eq(rows.iter().filter(|row| row.probability.upper > 0.0).map(public_row));
        let law = if same_public_law {
            std::sync::Arc::clone(&self.law)
        } else {
            InventoryReviewLaw::new(
                rows.iter().filter(|row| row.probability.upper > 0.0)
                    .map(|row| (row.probability, row.review_timing())),
                self.reviews_per_second, input.now_ns, continuation.operating_end_ns, self.review_end_ns(),
                Interval::point(input.horizon_seconds), work,
            )?
        };
        // Structural evidence: the orders that still rest after each row are
        // propagated event by event through the review (resting.rs).
        let structural_residuals = if continuation.structural_orders.is_some() {
            let mut valuation = super::resting::RestingValuation::new(
                input, values, contract, levels, continuation.operating_end_ns, fee_rounding_scale,
                continuation.inventory_boundary.time_value_tolerance.profit.upper,
            )?;
            let mut roots = Vec::new();
            let mut spans = Vec::new();
            for row in rows.iter().filter(|row| row.probability.upper > 0.0) {
                let start = roots.len();
                resting_row_successors(&valuation, input, row, &mut roots)?;
                spans.push(start..roots.len());
            }
            let residuals = valuation.residuals(&roots, work)?;
            Some(spans.into_iter().map(|span| hull_values(&residuals[span]))
                .collect::<Result<Vec<_>>>()?)
        } else {
            None
        };
        reserve_solver_items::<InventoryReviewRow>(work, rows.len())?;
        reserve_solver_items::<InventoryReviewOutcome>(work, rows.len())?;
        work.charge(rows.len())?;
        let rows = rows.into_iter().filter(|row| row.probability.upper > 0.0).enumerate().map(|(row_index, row)| {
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
                let (_, upper) = fill_total_bounds(&input.orders, block)?;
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
            work.charge(execution_bands.len().saturating_mul(levels as usize + 1))?;
            execution_bands.sort_unstable_by_key(|band| band.maximum_lots);
            for index in (0..execution_bands.len().saturating_sub(1)).rev() {
                execution_bands[index].net_per_lot = execution_bands[index].net_per_lot
                    .hull(execution_bands[index + 1].net_per_lot);
            }
            let signed_fill_lots = match row.fills.first() {
                Some(fill) if input.orders[fill.order].side < 0 => (-maximum_filled, 0),
                _ => (0, maximum_filled),
            };
            // One public aggregate serves one price on one resting side.
            // The same-side envelope includes zero before it is processed.
            let fill_prefix = (signed_fill_lots.0.min(0), signed_fill_lots.1.max(0));
            if seconds_to_end > continuation.maximum_remaining_seconds
                || row.time_support_seconds.lower < 0.0
                || row.time_support_seconds.upper > seconds_to_end
            {
                return Err("Unknown: Keep successor time outside continuation evidence".into());
            }
            let remaining = law.successor_remaining(row.review_timing())?;
            let elapsed_ns = row.time_support_seconds.scale(1e9)?;
            let ages = elapsed_ns.lower.floor() as u64..=elapsed_ns.upper.ceil() as u64;
            let residual = if let Some(residuals) = &structural_residuals {
                residuals.get(row_index).cloned().ok_or("Keep row lacks its resting residual")?
            } else { match input.orders.as_slice() {
                [] => ValueVector::zero(),
                [order] => {
                    let maximum = maximum_filled.min(order.remaining_lots);
                    continuation.resting_residual_after_review(
                        order, order.remaining_lots - maximum, order.remaining_lots, remaining, ages,
                    )?
                }
                _ => {
                    reserve_solver_items::<(usize, &KernelOrder)>(work, input.orders.len())?;
                    let mut ordered = Vec::new();
                    ordered.try_reserve_exact(input.orders.len())
                        .map_err(|_| "Keep portfolio order allocation failed")?;
                    ordered.extend(input.orders.iter().enumerate());
                    ordered.sort_by(|(_, left), (_, right)| (
                        left.side, left.price_ticks, left.total_lots, left.remaining_lots,
                        left.ahead_lots.lower.to_bits(), left.ahead_lots.upper.to_bits(),
                        match left.resting_age { RestingAge::Confirmed(age) => age, _ => u64::MAX },
                    ).cmp(&(
                        right.side, right.price_ticks, right.total_lots, right.remaining_lots,
                        right.ahead_lots.lower.to_bits(), right.ahead_lots.upper.to_bits(),
                        match right.resting_age { RestingAge::Confirmed(age) => age, _ => u64::MAX },
                    )));
                    work.charge(ordered.len())?;
                    if ordered.windows(2).any(|pair| {
                        let left = pair[0].1;
                        let right = pair[1].1;
                        left.side == right.side && left.price_ticks == right.price_ticks
                            && left.total_lots == right.total_lots && left.remaining_lots == right.remaining_lots
                            && left.ahead_lots == right.ahead_lots && left.resting_age == right.resting_age
                    }) {
                        return Err("Unknown: Keep source portfolio contains indistinguishable orders".into());
                    }
                    let age_bounds = |order: &KernelOrder| -> Result<(u64, u64)> {
                        let age = match order.resting_age {
                            RestingAge::Entry => 0,
                            RestingAge::Confirmed(age) => age,
                            RestingAge::Unknown => return Err("Unknown: Keep order lacks a confirmed resting clock".into()),
                        };
                        let minimum_elapsed = elapsed_ns.lower.floor();
                        let maximum_elapsed = elapsed_ns.upper.ceil();
                        if minimum_elapsed < 0.0 || maximum_elapsed > u64::MAX as f64 {
                            return Err("Unknown: Keep successor age exceeds the certified time domain".into());
                        }
                        Ok((
                            age.saturating_add(minimum_elapsed as u64),
                            age.saturating_add(maximum_elapsed as u64),
                        ))
                    };
                    let portfolio_match_work = continuation.joint_resting_portfolios.len()
                        .saturating_mul(ordered.len());
                    work.charge(portfolio_match_work)?;
                    let mut matching = continuation.joint_resting_portfolios.iter().filter(|portfolio| {
                        portfolio.inventory_lots == input.inventory_lots
                            && portfolio.spread_ticks == input.touch.spread_ticks()
                            && portfolio.orders.len() == ordered.len()
                            && ordered.iter().enumerate().all(|(index, (_, order))| {
                                let descriptor = &portfolio.orders[index];
                                descriptor.side == order.side && descriptor.price_ticks == order.price_ticks
                                    && descriptor.total_lots == order.total_lots
                                    && descriptor.minimum_remaining_lots <= order.remaining_lots
                                    && descriptor.maximum_remaining_lots >= order.remaining_lots
                                    && descriptor.ahead_lots.lower <= order.ahead_lots.lower
                                    && descriptor.ahead_lots.upper >= order.ahead_lots.upper
                                    && source_resting_age(order).is_some_and(|age| {
                                        (descriptor.minimum_resting_age_ns..=descriptor.maximum_resting_age_ns).contains(&age)
                                    })
                            })
                    });
                    let portfolio = matching.next().ok_or("Unknown: Keep lacks an exact joint portfolio residual")?;
                    if matching.next().is_some() {
                        return Err("Unknown: Keep joint portfolio match is ambiguous".into());
                    }
                    let mask_capacity = 1usize.checked_shl(ordered.len() as u32)
                        .ok_or("Keep successor subset count overflow")?;
                    reserve_solver_items::<usize>(work, mask_capacity)?;
                    work.charge(mask_capacity)?;
                    let mut possible_masks = Vec::new();
                    possible_masks.try_reserve_exact(mask_capacity)
                        .map_err(|_| "Keep successor subset allocation failed")?;
                    possible_masks.push(0usize);
                    reserve_solver_items::<(i64, i64)>(work, ordered.len())?;
                    let mut survivor_remaining = Vec::new();
                    survivor_remaining.try_reserve_exact(ordered.len())
                        .map_err(|_| "Keep successor quantity allocation failed")?;
                    work.charge(row.fills.len())?;
                    let single_price = row.fills.first().is_none_or(|first| row.fills.iter().all(|fill| {
                        input.orders[fill.order].price_ticks == input.orders[first.order].price_ticks
                    }));
                    for (source_index, (input_index, order)) in ordered.iter().enumerate() {
                        let fill = row.fills.iter().find(|fill| fill.order == *input_index);
                        let (minimum_fill, maximum_fill) = fill.map_or((0i64, 0i64), |fill| (
                            if single_price { fill.lots.lower.floor().max(0.0) as i64 } else { 0 },
                            fill.lots.upper.ceil().min(order.remaining_lots as f64).max(0.0) as i64,
                        ));
                        survivor_remaining.push((order.remaining_lots - maximum_fill, order.remaining_lots - minimum_fill));
                        let mut next_masks = Vec::new();
                        reserve_solver_items::<usize>(work, mask_capacity)?;
                        work.charge(mask_capacity)?;
                        next_masks.try_reserve_exact(mask_capacity)
                            .map_err(|_| "Keep successor subset allocation failed")?;
                        for mask in possible_masks {
                            if minimum_fill < order.remaining_lots {
                                // The order may remain in the successor subset.
                                next_masks.push(mask | (1usize << source_index));
                            }
                            if maximum_fill >= order.remaining_lots {
                                next_masks.push(mask & !(1usize << source_index));
                            }
                        }
                        next_masks.sort_unstable();
                        next_masks.dedup();
                        possible_masks = next_masks;
                    }
                    let mut combined = None::<ValueVector>;
                    let subset_search_levels = usize::BITS - portfolio.subsets.len().leading_zeros();
                    let subset_search_work = (subset_search_levels as usize + 1)
                        .saturating_mul(ordered.len());
                    for mask in possible_masks {
                        if mask == 0 {
                            combined = Some(combined.map_or(Ok(ValueVector::zero()), |value| value.hull(&ValueVector::zero()))?);
                            continue;
                        }
                        work.charge(ordered.len())?;
                        for inventory in resting_successor_inventory(
                            input.inventory_lots, &ordered, &survivor_remaining, mask, None,
                        )? {
                            work.charge(subset_search_work)?;
                            let subset_index = portfolio.subsets.binary_search_by_key(
                                &(inventory, mask), super::snapshot::RestingPortfolioSubsetBounds::key,
                            ).map_err(|_| "Unknown: Keep joint residual does not cover every reachable successor")?;
                            let subset = &portfolio.subsets[subset_index];
                            work.charge(subset.members.len())?;
                            for member in &subset.members {
                                let source_index = member.source_order_index as usize;
                                let (_, order) = ordered.get(source_index)
                                    .ok_or("Unknown: Keep successor member is outside its source portfolio")?;
                                let (minimum_remaining, maximum_remaining) = survivor_remaining[source_index];
                                let (minimum_age, maximum_age) = age_bounds(order)?;
                                if member.minimum_remaining_lots > minimum_remaining.max(1)
                                    || member.maximum_remaining_lots < maximum_remaining
                                    || member.minimum_resting_age_ns > minimum_age
                                    || member.maximum_resting_age_ns < maximum_age
                                    || member.ahead_lots.lower > 0.0
                                    || member.ahead_lots.upper < order.ahead_lots.upper
                                {
                                    return Err("Unknown: Keep successor order state escapes joint residual support".into());
                                }
                            }
                            combined = Some(match combined {
                                Some(prior) => prior.hull(&subset.residual)?,
                                None => subset.residual.clone(),
                            });
                        }
                    }
                    let combined = combined.ok_or("Unknown: Keep joint residual lacks a reachable successor subset")?;
                    combined
                }
            } };
            let mut reward = row.reward;
            reward.resources[CAPITAL_SECONDS] = Interval::new(0.0, input.capital_money)?
                .mul(row.time_support_seconds)?.max(Interval::point(0.0));
            let prefix = Interval::from_integer(i128::from(fill_prefix.0))
                .hull(Interval::from_integer(i128::from(fill_prefix.1)));
            let exposure = Interval::from_integer(i128::from(input.inventory_lots)).add(prefix)?
                .scale(input.money_per_lot_tick)?;
            let minimum = if exposure.contains(0.0) { 0.0 } else { exposure.lower.abs().min(exposure.upper.abs()) };
            let absolute_exposure = Interval::new(minimum, exposure.lower.abs().max(exposure.upper.abs()))?;
            reward.running_risk = absolute_exposure.mul(absolute_exposure)?
                .mul(input.mark_variation.for_review(row.time_support_seconds)?)?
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
                reward = reward.intersect(&ValueVector {
                    maker_notional: notional, profit,
                    running_risk: reward.running_risk,
                    resources: reward.resources,
                })?;
            }
            let fill_reward = {
                // Conditional on the realized signed fill, wealth and H use
                // exactly the same successor. Mark is multiplied by the net
                // final inventory before any quantity envelope is formed.
                let mut fixed = residual.clone();
                // The Mark variation bound applies to the whole public row.
                // Integrate risk over that row before refining its fill value.
                fixed.running_risk = fixed.running_risk.add(reward.running_risk)?;
                fixed.resources[CAPITAL_SECONDS] = fixed.resources[CAPITAL_SECONDS]
                    .add(reward.resources[CAPITAL_SECONDS])?;
                Some(InventoryFillReward {
                    inventory_lots: input.inventory_lots,
                    mark_change_money: row.mark_change_ticks.scale(input.money_per_lot_tick)?,
                    execution_bands: std::sync::Arc::new(execution_bands),
                    fee_slack_per_lot: Interval::new(0.0, fee_quantum)?,
                    fixed,
                })
            };
            Ok(InventoryReviewRow {
                probability: row.probability,
                outcomes: vec![InventoryReviewOutcome {
                    probability: Interval::point(1.0),
                    signed_fill_lots,
                    signed_fill_prefix_lots: Some(fill_prefix),
                    reward, order_residual: Some(residual),
                    path_score: None, path_value: None,
                }],
                fill_reward,
                fill_tails,
            })
        }).collect::<Result<Vec<_>>>()?;
        InventoryState::from_review_scored(
            input.inventory_lots, lattice, &rows, &law, law.source_remaining(), disposal, Some(constraints), work,
        )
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

    /// Both action kernels have total review mass one at the same frequency.
    /// A branch ending without an inventory successor contributes zero.
    pub(super) fn replacement_advantage_error_per_second(
        &self, successor_score_change: Interval,
    ) -> Result<f64> {
        let oscillation = Interval::point(successor_score_change.upper)
            .sub(Interval::point(successor_score_change.lower))?;
        Ok(oscillation.mul(self.reviews_per_second)?.upper)
    }
}

/// The cut-level successors of one review row for the resting propagation:
/// the order its event reaches fills each integer quantity of the row's
/// support, every other order keeps its generation and remaining quantity.
fn resting_row_successors(
    valuation: &super::resting::RestingValuation<'_, '_>, input: &KernelInput<'_>, row: &StepRow,
    roots: &mut Vec<super::resting::RestingState>,
) -> Result<()> {
    match row.fills.as_slice() {
        [] => roots.push(valuation.successor(row, input.inventory_lots, input.orders.clone(), &[])?),
        [fill] => {
            let order = input.orders.get(fill.order).ok_or("resting fill outside the portfolio")?;
            let low = (fill.lots.lower.ceil().max(0.0) as i64).min(order.remaining_lots);
            let high = (fill.lots.upper.floor().max(0.0) as i64).min(order.remaining_lots);
            for lots in low..=high {
                let mut orders = input.orders.clone();
                orders[fill.order].remaining_lots -= lots;
                if lots > 0 {
                    orders[fill.order].ahead_lots = Interval::point(0.0);
                }
                orders.retain(|order| order.remaining_lots > 0);
                let inventory = input.inventory_lots.checked_add(i64::from(order.side) * lots)
                    .ok_or("resting successor inventory overflow")?;
                roots.push(valuation.successor(row, inventory, orders, &[])?);
            }
        }
        _ => return Err("Unknown: resting propagation supports one order on each side".into()),
    }
    Ok(())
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
    // The control Mark is floored to ticks. Include the remainder of
    // the upper tick when bounding margin in exchange price atoms.
    let mark_ticks = (mark_support.upper.ceil() as i128).saturating_add(1);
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
    let units = count.saturating_mul(2 * levels as usize + 10)
        .saturating_mul(4);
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
    Ok([moment(0, scratch)?, moment(1, scratch)?, moment(2, scratch)?, moment(3, scratch)?])
}

fn command_fill_moments(minimum: i64, maximum: i64, mark_change: Interval) -> Result<[Interval; 4]> {
    let probability = Interval::new(f64::from(u8::from(minimum > 0)), f64::from(u8::from(maximum > 0)))?;
    let lots = Interval::from_integer(i128::from(minimum)).hull(Interval::from_integer(i128::from(maximum)));
    Ok([probability, lots, lots.mul(lots)?, lots.mul(mark_change)?])
}

struct CommandForecastBranch {
    probability: Interval,
    minimum: i64,
    maximum: i64,
    mark_change: Interval,
    exact_zero_mark_change: bool,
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
        reserve_solver_items::<(Interval, [Interval; 4])>(work, self.rows.len())?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(self.rows.len()).map_err(|_| "command forecast row allocation failed")?;
        let mut outcomes = Vec::new();
        let mut scratch = MixtureScratch::default();
        let mut start = 0;
        for &(probability, end) in &self.rows {
            let branches = &self.branches[start..end];
            work.charge(branches.len())?;
            if outcomes.capacity() < branches.len() {
                reserve_solver_items::<(Interval, [Interval; 4])>(work, branches.len())?;
                outcomes.try_reserve_exact(branches.len()).map_err(|_| "command forecast outcome allocation failed")?;
            }
            for branch in branches {
                let mark_change = if branch.maximum == 0 || branch.exact_zero_mark_change {
                    Interval::point(0.0)
                } else {
                    // The exchange Mark can differ from its floored value by one tick.
                    branch.mark_change.add(Interval::new(-1.0, 1.0)?)?
                };
                outcomes.push((branch.probability, command_fill_moments(branch.minimum, branch.maximum, mark_change)?));
            }
            rows.push((probability, mix_command_forecast(&outcomes, &mut scratch, work)?));
            outcomes.clear();
            start = end;
        }
        let [probability, lots, lots_squared, lot_mark_ticks] = mix_command_forecast(&rows, &mut scratch, work)?;
        Ok(Some(FillMoments { probability, lots, lots_squared, lot_mark_ticks: Some(lot_mark_ticks) }))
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
///   flight; the new generation fills at its new price from the back of that
///   level (keeping the old queue only for an unchanged price), and the venue
///   may terminate the order instead of amending it.
#[allow(clippy::too_many_arguments)]
fn structural_command_cell(
    quantity_laws: &[AggregateQuantityLaw], row: &StepRow, key: super::model::CommandEffectKey,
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
            let upper = Interval::point(tail.upper).mul(Interval::point(live_upper))?.probability()?.upper;
            if lots == 1 { any_fill = any_fill.add(Interval::point(upper))?; }
            if upper <= 0.0 { break; }
            for mark_direction in [-1, 0, 1] {
                settled_fills.push(CommandFillOutcome {
                    shape: CommandFillShape {
                        lots, terminal: lots == target.remaining_lots, amended_generation,
                        mark_direction, prior_generation_lots: None,
                    },
                    probability: Interval::new(0.0, upper)?,
                    maker_fee_millibp, fee_rounding_scale,
                });
            }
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
            // A changed price loses priority. An unchanged price may keep it.
            let ahead = if new.price_ticks == order.price_ticks {
                new.ahead_lots.hull(order.ahead_lots)
            } else {
                new.ahead_lots
            };
            fills(new, ahead, 1.0, true)?;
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
    Ok(CommandEffectCell { key, valid_until_ns: u64::MAX, probabilities, settled_fills })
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
    levels: Option<&super::resting::DisplayedLevels>,
    forecast: Option<&mut CommandForecast>,
) -> Result<InventoryState> {
    use super::model::{CommandEffect, CommandGeometry, CommandQuote};

    if input.requests != 1.0 || fee_rounding_scale > 18 {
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
        .saturating_add(order.remaining_lots.max(requested.map_or(0, |quote| quote.remaining_lots)).unsigned_abs());
    // No private joint law identifies these fills conditional on a command
    // result. Enclose all executions without multiplying marginal laws.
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
        let quantity = Interval::point(0.0).hull(Interval::from_integer(i128::from(quote.remaining_lots)));
        let price = Interval::from_integer(i128::from(quote.price_ticks));
        other_notional = other_notional.add(quantity.mul(price)?)?;
    }
    let gross_lots = gross_lots.saturating_add(other_fee_lots.unsigned_abs());
    let scope = super::snapshot::ClearanceScope {
        portfolio_lots: u32::try_from(gross_lots - input.inventory_lots.unsigned_abs())
            .map_err(|_| "command portfolio exceeds lot capacity")?,
        bid_ticks: input.touch.bid_ticks, inventory_lots: input.inventory_lots, operation: command.operation, geometry, concurrent_orders_sha256,
    };
    let covered = match continuation.structural_covers_prices(
        previous.into_iter().chain(requested).chain(other_orders.iter().copied()).map(|quote| quote.price_ticks),
    ) {
        Some(prices) => prices && scope.portfolio_lots <= continuation.maximum_order_portfolio_lots,
        None => continuation.clearance_scopes.binary_search(&scope).is_ok()
            && other_orders.iter().all(|order| continuation.covers_order_price(order))
            && (!other_orders.is_empty() || continuation.scored_order_lots.binary_search(&scope.portfolio_lots).is_ok()),
    };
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
    // Scored private command cells, where current, are used as observed.
    // Without them each review row gets the structural command law.
    let proof = input.execution.qualification.as_ref().filter(|proof| {
        (proof.qualified_at_ns..proof.valid_until_ns).contains(&input.now_ns)
    });
    let maker_fee_millibp = contract.fee_schedule.as_ref()
        .ok_or("reference command lacks a fee schedule")?.maker_fee_millibp;
    // Old and amended generations share the order's cumulative quantity.
    // The gross bound counts their maximum once and retains every other order.
    let quoted_price = previous.into_iter().chain(requested).chain(other_orders.iter().copied())
        .map(|quote| quote.price_ticks).max().ok_or("missing command capital quote")?;
    let capital = Interval::new(0.0, gross_capital_money(
        contract, input.mark_support_ticks, quoted_price, gross_lots,
    )?)?;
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
    let mut valuation = if continuation.structural_orders.is_some() {
        Some(super::resting::RestingValuation::new(
            input, values, contract, levels, continuation.operating_end_ns, fee_rounding_scale,
            continuation.inventory_boundary.time_value_tolerance.profit.upper,
        )?)
    } else {
        None
    };
    let review_end_ns = review.review_end_ns();
    let rows = &review.rows;
    let law = &review.law;
    let command_cells = &mut review.command_cells;
    let quantity_laws = &review.kernel.quantity_laws;
    let reviews = rows.iter().filter(|row| row.probability.upper > 0.0).map(|row| {
        let key = row.command_effect_key(command.operation, geometry, concurrent_orders_sha256);
        let structural;
        let cell = if let Some(proof) = proof {
            // One immutable execution law backs this review. Retain only indices
            // into actual evidence, so missing quote geometry cannot grow the cache.
            let cache_levels = usize::BITS - command_cells.len().leading_zeros();
            work.charge(cache_levels as usize + 1)?;
            let index = if let Some(&index) = command_cells.get(&key) {
                index
            } else {
                let evidence_levels = usize::BITS - proof.command_effects.len().leading_zeros();
                work.charge(evidence_levels as usize + 1)?;
                let index = proof.command_effects.binary_search_by_key(&key, |cell| cell.key)
                    .map_err(|_| "Unknown: reference command lacks applicable private execution evidence")?;
                reserve_solver_items::<(super::model::CommandEffectKey, usize)>(work, 4)?;
                work.charge(cache_levels as usize + 1)?;
                command_cells.insert(key, index);
                index
            };
            proof.command_effects.get(index)
                .filter(|cell| cell.key == key)
                .ok_or("Unknown: reference command lacks applicable private execution evidence")?
        } else {
            work.charge(order.remaining_lots.saturating_add(requested.map_or(0, |quote| quote.remaining_lots)).unsigned_abs() as usize * 3 + 5)?;
            structural = structural_command_cell(
                quantity_laws, row, key, &input.touch, command.operation, order, requested,
                input.execution.post_rejection.ok_or("Unknown: structural command law lacks a rejection enclosure")?,
                input.execution.confirmation_latency.as_ref(), maker_fee_millibp, fee_rounding_scale,
            )?;
            &structural
        };
        let covered = if source_remaining == anchor {
            review_end_ns < cell.valid_until_ns
        } else if cell.valid_until_ns > continuation.operating_end_ns {
            true
        } else {
            let expiry_remaining = (continuation.operating_end_ns - cell.valid_until_ns) as f64 / 1e9;
            source_remaining.lower > expiry_remaining + deadline.upper
        };
        if !covered {
            return Err("Unknown: conditional command evidence expires before review completes".into());
        }
        // Conditioning on a private outcome can change the review duration.
        let elapsed = row.time_support_seconds;
        let remaining = if source_remaining == anchor {
            law.successor_remaining(row.review_timing())?
        } else {
            law.regional_successor_remaining(row.review_timing(), source_remaining)?
        };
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
        let support_count = cell.probabilities.len().saturating_add(cell.settled_fills.len());
        // Counting and evaluating both scan zero-mass entries as well.
        work.charge(support_count.saturating_mul(2))?;
        let outcome_count = cell.outcomes().count();
        let outcome_capacity = outcome_count.saturating_mul(2);
        reserve_solver_items::<InventoryReviewOutcome>(work, outcome_capacity)?;
        if let Some(data) = &mut forecast_data
            && data.reserve_row(outcome_count, work).is_err()
        {
            forecast_data = None;
        }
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
                CommandEffect::Outstanding if let Some(valuation) = valuation.as_mut() => {
                    let mut residual = None::<ValueVector>;
                    for target in previous.into_iter().chain(requested) {
                        let cancelling = command.operation == super::model::CommandOperation::Cancel;
                        let value = structural_command_residual(valuation, input, row, target, 0, true, cancelling, work)?;
                        residual = Some(match residual {
                            Some(prior) => prior.hull(&value)?,
                            None => value,
                        });
                    }
                    (0, 0, all_prices, residual.ok_or("outstanding command lacks a target order")?)
                }
                CommandEffect::Outstanding | CommandEffect::Unresolved => {
                    // The old and requested generations share cumulative
                    // fills. Other executable orders may fill on either side.
                    let maximum = order.remaining_lots.max(requested.map_or(0, |quote| quote.remaining_lots));
                    let path = continuation.unresolved_command_path(
                        scope, key, matches!(effect, CommandEffect::Outstanding), other_fee_lots.unsigned_abs(), input.requests,
                    )?;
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
                            mark_change: row.mark_change_ticks, exact_zero_mark_change: false,
                        });
                    }
                    work.reserve(std::mem::size_of::<InventoryReviewPath>() + 2 * std::mem::size_of::<usize>())?;
                    return Ok(InventoryReviewOutcome {
                        probability, signed_fill_lots, signed_fill_prefix_lots: None, reward, path_score,
                        order_residual: None,
                        path_value: Some(std::sync::Arc::new(path)),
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
                    } else if let Some(valuation) = valuation.as_mut() {
                        structural_command_residual(
                            valuation, input, row, fill_order, fill.shape.lots, true,
                            command.operation == super::model::CommandOperation::Cancel, work,
                        )?
                    } else if !other_orders.is_empty() {
                        command_joint_resting_value(
                            continuation, input, fill_order, fill.shape.lots, true,
                            key.start_ns..=key.end_ns, work,
                        )?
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
            if let Some(data) = &mut forecast_data {
                data.branches.push(CommandForecastBranch {
                    probability, minimum, maximum, mark_change, exact_zero_mark_change,
                });
            }
            let target = if order.side > 0 { (minimum, maximum) } else { (-maximum, -minimum) };
            let bounds = (
                target.0.saturating_add(other_bounds.0),
                target.1.saturating_add(other_bounds.1),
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
            // Both target generations execute on the same side. Enclose
            // every ordering by adding the same-side target prefix to the
            // two-sided executable support of the rest of the portfolio.
            let fill_prefix = (
                target.0.min(0).saturating_add(other_bounds.0),
                target.1.max(0).saturating_add(other_bounds.1),
            );
            let prefix = Interval::from_integer(i128::from(fill_prefix.0))
                .hull(Interval::from_integer(i128::from(fill_prefix.1)));
            let exposure = origin.add(prefix)?.scale(input.money_per_lot_tick)?;
            let nearest = if exposure.contains(0.0) { 0.0 }
                else { exposure.lower.abs().min(exposure.upper.abs()) };
            let farthest = exposure.lower.abs().max(exposure.upper.abs());
            let running_risk = Interval::new(nearest, farthest)?.mul(Interval::new(nearest, farthest)?)?
                .mul(input.mark_variation.for_review(elapsed)?)?.max(Interval::point(0.0));
            let target_removed = match &effect {
                CommandEffect::Applied => command.operation == super::model::CommandOperation::Cancel,
                CommandEffect::Rejected => command.operation == super::model::CommandOperation::Post,
                CommandEffect::OldGenerationTerminated => true,
                CommandEffect::SettledFill(fill) => fill.shape.terminal,
                _ => false,
            };
            let residual = if target_removed && !other_orders.is_empty()
                && let Some(valuation) = valuation.as_mut()
            {
                let target = match &effect {
                    CommandEffect::SettledFill(fill) if fill.shape.amended_generation =>
                        requested.ok_or("settled amendment lacks a requested order")?,
                    _ => order,
                };
                structural_command_residual(valuation, input, row, target, minimum.min(target.remaining_lots), false, false, work)?
            } else if target_removed && !other_orders.is_empty() {
                // The survivor still comes from a concurrent state. Match its
                // post-review queue and inventory in that state's portfolio.
                let target = match &effect {
                    CommandEffect::SettledFill(fill) if fill.shape.amended_generation =>
                        requested.ok_or("settled amendment lacks a requested order")?,
                    _ => order,
                };
                command_joint_resting_value(
                    continuation, input, target, minimum, false,
                    key.start_ns..=key.end_ns, work,
                )?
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
            })
        }).collect::<Result<Vec<_>>>()?;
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
    service_tails: std::collections::HashMap<ServiceTailKey, std::collections::HashMap<i64, Interval>>,
    fill_prefixes: std::collections::BTreeMap<SharedFillPrefixKey, SharedFillPrefix>,
    quantity_bands: std::collections::BTreeMap<i64, Vec<(i64, i64)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ServiceTailKey {
    channel: usize,
    front_bits: [u64; 2],
    service_bits: [u64; 2],
}

/// Eligibility is checked separately for each requested quantity. This key
/// retains the common conditional FIFO law and every operand of its sums.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SharedFillPrefixKey {
    service: ServiceTailKey,
    evidence: Option<FillCellKey>,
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
    fn new(channel: usize, ahead: Interval, service: Interval) -> Self {
        Self {
            channel,
            front_bits: [ahead.lower.to_bits(), ahead.upper.to_bits()],
            service_bits: [service.lower.to_bits(), service.upper.to_bits()],
        }
    }

    /// The calibrated FIFO service family is one hazard multiplier applied to
    /// a point reference tail: the order behind its whole displayed queue
    /// with every same-price aggressor lot serving that queue. Cancellations
    /// ahead and a partial service fraction are what the learned multiplier
    /// measures; enclosing them in the reference instead leaves [0, 1] for
    /// every order and the multiplier unidentifiable.
    fn reference(channel: usize, ahead: Interval) -> Self {
        Self::new(channel, Interval::point(ahead.upper), Interval::point(1.0))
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
            features: input.features.to_vec(),
            baseline_parameters: p.channels.iter().map(|channel| (channel.cap, channel.weights.clone())).collect(),
            channels: n,
            memory_h: input.memory_h.to_vec(),
            memory_error_by_decay: input.memory_error_by_decay.to_vec(),
            excitation: p.excitation.clone(),
            cache: std::collections::HashMap::new(),
            boundaries: std::collections::HashMap::new(),
            quantity_laws: p.channels.iter().map(|channel| AggregateQuantityLaw::new(&channel.marks))
                .collect::<Result<Vec<_>>>()?,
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
            && input.features == self.features.as_slice()
            && p.channels.iter().zip(&self.baseline_parameters)
                .all(|(channel, (cap, weights))| channel.cap == *cap && channel.weights.as_slice() == weights.as_slice())
            && input.memory_h == self.memory_h
            && input.memory_error_by_decay == self.memory_error_by_decay
            && p.excitation == self.excitation
            && p.channels.iter().map(|channel| &channel.marks)
                .eq(self.quantity_laws.iter().map(|law| &law.marks))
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

    pub(super) fn fill_forecast_rows(
        &mut self, input: &KernelInput<'_>, work: &mut dyn SolverWork,
    ) -> Result<Vec<StepRow>> {
        let mut rows = self.review_rows(input, input.horizon_seconds, work)?;
        for row in &mut rows {
            let Some(CalibratedFill::SharedService { order }) = row.execution.as_ref() else { continue };
            let order = *order;
            let fill_key = row.fill_key(input, order)?.ok_or("calibrated fill has no conditional key")?;
            let evidence = input.execution.fill_cell(fill_key, input.fill_evidence_through_ns())
                .filter(|evidence| evidence.shared_service);
            let channel = row.aggregate_channel.ok_or("calibrated fill has no aggregate channel")?;
            // With shared evidence the learned multiplier scales the point
            // reference tail. Without it the structural law stands alone: the
            // visible FIFO queue receives every same-price aggressor lot, and
            // the queue ahead keeps its unidentified enclosure [0, A].
            let (service, rate) = match evidence {
                Some(evidence) => (
                    ServiceTailKey::reference(channel, input.orders[order].ahead_lots),
                    input.execution.fill_service_rate(fill_key, input.fill_evidence_through_ns())
                        .or(evidence.fill_rate_log_multiplier),
                ),
                None => (
                    ServiceTailKey::new(channel, input.orders[order].ahead_lots, Interval::point(1.0)),
                    None,
                ),
            };
            let key = SharedFillPrefixKey {
                service, evidence: evidence.map(|evidence| evidence.key),
                rate_bits: rate.map(|rate| [rate.lower.to_bits(), rate.upper.to_bits()]),
                mark_bits: [row.mark_change_ticks.lower.to_bits(), row.mark_change_ticks.upper.to_bits()],
                time_bits: [row.time_support_seconds.lower.to_bits(), row.time_support_seconds.upper.to_bits()],
            };
            let maximum = usize::try_from(input.orders[order].remaining_lots)
                .map_err(|_| "shared fill prefix quantity overflow")?;
            let retained = self.fill_prefixes.get(&key).map_or(0, |prefix| prefix.points.len());
            let additional = maximum.saturating_sub(retained);
            // Two endpoints for the structural tail and one physical cap.
            let per_lot = self.quantity_laws[channel].tail_work()?
                .saturating_mul(3)
                .saturating_add(16);
            work.charge(additional.saturating_mul(per_lot).saturating_add(1))?;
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
            let quantities = &self.quantity_laws[channel];
            while prefix.points.len() < maximum {
                let lots = i64::try_from(prefix.points.len() + 1).map_err(|_| "shared fill prefix quantity overflow")?;
                let structural = structural_service_tail(quantities, service, lots)?;
                let tail = match rate {
                    Some(rate) => calibrate_hazard_tail(structural, rate)?,
                    None => structural,
                };
                let cap = quantities.tail(lots)?.upper;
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

    /// P(the order fills at least one lot by the horizon), using the same
    /// conditional execution evidence without materializing full fill moments.
    pub(super) fn matched_fill_probability(
        &mut self, input: &KernelInput<'_>, order: usize, service_fraction: Interval,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let rows = self.review_rows_at_service(
            input, input.horizon_seconds, service_fraction, false, work,
        )?;
        let mut scratch = MixtureScratch::default();
        work.charge(rows.len())?;
        reserve_solver_items::<(Interval, Interval)>(work, rows.len())?;
        let mut probabilities = Vec::with_capacity(rows.len());
        for row in rows.iter().filter(|row| row.probability.upper > 0.0) {
            let probability = match row.execution.as_ref() {
                Some(CalibratedFill::SharedService { order: target }) if *target == order => {
                    let fill_key = row.fill_key(input, order)?
                        .ok_or("shared FIFO execution lacks its conditional key")?;
                    let evidence = input.execution.fill_cell(fill_key, input.fill_evidence_through_ns())
                        .filter(|evidence| evidence.shared_service)
                        .ok_or("shared FIFO execution lacks current service evidence")?;
                    let rate = input.execution.fill_service_rate(fill_key, input.fill_evidence_through_ns())
                        .or(evidence.fill_rate_log_multiplier);
                    let channel = row.aggregate_channel
                        .ok_or("shared FIFO execution lacks its aggregate channel")?;
                    let service = ServiceTailKey::new(
                        channel, input.orders[order].ahead_lots, service_fraction,
                    );
                    let structural = structural_service_tail(&self.quantity_laws[channel], service, 1)?;
                    let tail = match rate {
                        Some(rate) => calibrate_hazard_tail(structural, rate)?,
                        None => structural,
                    };
                    let physical_cap = self.quantity_laws[channel].tail(1)?.upper;
                    tail.clamp(0.0, physical_cap)
                        .map_err(|_| "Unknown: shared service contradicts physical quantity support")?
                        .probability()?
                }
                // Before calibrated evidence the same-price service law still
                // separates the queue positions: S must exceed the displayed
                // depth ahead before the first lot of this order trades.
                _ if let Some(channel) = row.aggregate_channel
                    && row.fills.iter().any(|fill| fill.order == order) =>
                {
                    let service = ServiceTailKey::new(
                        channel, input.orders[order].ahead_lots, service_fraction,
                    );
                    let physical_cap = self.quantity_laws[channel].tail(1)?.upper;
                    structural_service_tail(&self.quantity_laws[channel], service, 1)?
                        .clamp(0.0, physical_cap)
                        .map_err(|_| "Unknown: structural service contradicts physical quantity support")?
                        .probability()?
                }
                _ => row.fill_probability(order, &mut scratch)?,
            };
            probabilities.push((row.probability, probability));
        }
        scratch.interval(probabilities.iter().copied())?.probability()
    }

    fn review_rows(
        &mut self, input: &KernelInput<'_>, earliest_deadline: f64, work: &mut dyn SolverWork,
    ) -> Result<Vec<StepRow>> {
        self.review_rows_at_service(
            input, earliest_deadline, input.execution.service_fraction, true, work,
        )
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
        let mut rows = self.review_rows_at_service(input, earliest, input.execution.service_fraction, false, work)?;
        if earliest < horizon {
            work.charge(rows.len())?;
            let survival = match self.boundaries.get(&earliest.to_bits()) {
                Some(boundary) => boundary.survival,
                None => self.hazards.boundary(earliest)?.survival,
            };
            let deadline = Interval::new(earliest, horizon)?;
            for row in &mut rows {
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
        service_fraction: Interval, include_structural_execution: bool,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<StepRow>> {
        input.validate()?;
        if !self.matches(input) {
            return Err("kernel input does not share the review's market state".into());
        }
        let horizon = input.horizon_seconds;
        let fill_evidence_through = input.fill_evidence_through_ns();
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
        let bid_fills = bids.fill_support(service_fraction)?;
        let ask_fills = asks.fill_support(service_fraction)?;
        let rows_per_segment = self.quantity_laws.len().saturating_add(4);
        let row_capacity = breaks.windows(2).count().saturating_mul(rows_per_segment)
            .saturating_add(1);
        reserve_solver_items::<StepRow>(work, row_capacity)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(row_capacity)
            .map_err(|error| format!("review row allocation failed: {error}"))?;
        let reward_base = RewardContext::from_input(input);
        // The modeled arrivals do not identify the change in the official Mark.
        let mark_change = input.mark_support_ticks.sub(Interval::from_integer(i128::from(input.touch.mark_ticks)))?;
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
            let integrals = &self.cache[&(a.to_bits(), b.to_bits())];
            // Same-price aggregate notifications on each channel.
            for (channel, quantities) in self.quantity_laws.iter().enumerate() {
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
                let execution = if let [(order, _, ahead)] = ladder.own.as_slice()
                {
                    let context = FillContext::new(&input.touch, &input.orders[*order], &input.law.features, input.features)?;
                    let key = FillCellKey::for_trade(context, Interval::new(a, b)?)?;
                    let maximum = fills.iter().find(|fill| fill.order == *order)
                        .map_or(0, |fill| fill.lots.upper as i64);
                    if let Some(evidence) = input.execution.fill_cell(key, fill_evidence_through)
                        && evidence.shared_service
                    {
                        Some(CalibratedFill::SharedService { order: *order })
                    } else if let Some(evidence) = input.execution.fill_cell(key, fill_evidence_through) {
                        let service_rate = input.execution.fill_service_rate(key, fill_evidence_through);
                        let key = ServiceTailKey::new(channel, *ahead, service_fraction);
                        ensure_quantity_bands(&mut self.quantity_bands, maximum, work)?;
                        let bands = self.quantity_bands.get(&maximum)
                            .ok_or("review quantity bands were not cached")?;
                        let tails = shared_service_tails(&mut self.service_tails, key, quantities, bands, work)?;
                        // Ahead volume can disappear through cancellation.
                        // Total traded volume remains a necessary condition
                        // for filling the quote, irrespective of that motion.
                        let physical_key = ServiceTailKey::new(channel, Interval::point(0.0), Interval::point(1.0));
                        let physical_tails = shared_service_tails(
                            &mut self.service_tails, physical_key, quantities, bands, work,
                        )?;
                        work.charge(bands.len())?;
                        reserve_solver_buffers(work, &[
                            (bands.len().saturating_add(1), std::mem::size_of::<Interval>()),
                            (bands.len(), std::mem::size_of::<ProjectedFill>()),
                            (bands.len(), std::mem::size_of::<(i64, i64)>()),
                        ])?;
                        evidence.outcomes_with_service_for_bands(
                            &tails, &physical_tails, service_rate,
                            maximum, mark_change, bands,
                        )
                            .map(|outcomes| CalibratedFill::Projected { order: *order, outcomes })
                    } else if include_structural_execution && maximum > 0 {
                        // No private evidence: the public same-price FIFO law
                        // values the order directly (structural service).
                        Some(CalibratedFill::SharedService { order: *order })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let structural_execution = if include_structural_execution
                    && let [(order, _, ahead)] = ladder.own.as_slice()
                {
                    let key = ServiceTailKey::reference(channel, *ahead);
                    let maximum = input.orders[*order].remaining_lots;
                    ensure_quantity_bands(&mut self.quantity_bands, maximum, work)?;
                    let bands = self.quantity_bands.get(&maximum)
                        .ok_or("review quantity bands were not cached")?;
                    Some((*order, shared_service_tails(&mut self.service_tails, key, quantities, bands, work)?))
                } else {
                    None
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
                    shared_fill_prefix: None,
                    structural_execution,
                    aggregate_channel: Some(channel),
                    mark_change_ticks: mark_change,
                    trade_lot_support: Some((1, None)),
                    bid_after_ticks: input.touch.bid_ticks,
                    ask_after_ticks: input.touch.ask_ticks,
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
                        shared_fill_prefix: None,
                        structural_execution: None,
                        aggregate_channel: None,
                        mark_change_ticks: mark_change,
                        trade_lot_support: None,
                        bid_after_ticks: bid_after,
                        ask_after_ticks: ask_after,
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
            aggregate_channel: None,
            mark_change_ticks: mark_change,
            trade_lot_support: None,
            bid_after_ticks: input.touch.bid_ticks,
            ask_after_ticks: input.touch.ask_ticks,
        });
        // The rows enclose the law: their total mass must contain 1.
        validate_mixture_mass_iter(rows.iter().map(|row| (row.probability, ())))?;
        Ok(rows)
    }
}

impl KernelInput<'_> {
    pub(super) fn fill_evidence_through_ns(&self) -> u64 {
        self.now_ns.saturating_add((self.horizon_seconds * 1e9).ceil() as u64)
    }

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

fn shared_service_tails(
    cache: &mut std::collections::HashMap<ServiceTailKey, std::collections::HashMap<i64, Interval>>,
    key: ServiceTailKey,
    quantities: &AggregateQuantityLaw,
    bands: &[(i64, i64)],
    work: &mut dyn SolverWork,
) -> Result<Vec<Interval>> {
    use std::collections::hash_map::Entry;

    work.charge(bands.len())?;
    reserve_solver_items::<Interval>(work, bands.len().saturating_sub(1))?;
    if !cache.contains_key(&key) {
        reserve_solver_items::<(ServiceTailKey, std::collections::HashMap<i64, Interval>)>(work, 2)?;
    }
    let tails = cache.entry(key).or_default();
    let missing = bands.iter().skip(1).filter(|(lots, _)| !tails.contains_key(lots)).count();
    let tail_work = quantities.tail_work()?.saturating_mul(2)
        .saturating_mul(missing);
    work.charge(tail_work)?;
    if missing > 0 {
        reserve_solver_items::<(i64, Interval)>(work, missing.saturating_mul(2))?;
        tails.try_reserve(missing).map_err(|error| format!("FIFO tail allocation failed: {error}"))?;
    }
    bands.iter().skip(1).map(|&(lots, _)| {
        let tail = match tails.entry(lots) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => *entry.insert(structural_service_tail(quantities, key, lots)?),
        };
        Ok(tail)
    }).collect()
}

fn ensure_quantity_bands(
    cache: &mut std::collections::BTreeMap<i64, Vec<(i64, i64)>>,
    maximum: i64,
    work: &mut dyn SolverWork,
) -> Result<()> {
    if cache.contains_key(&maximum) {
        return Ok(());
    }
    let count = FillCellKey::quantity_band_count(maximum);
    work.charge(count)?;
    reserve_solver_items::<(i64, i64)>(work, count)?;
    reserve_solver_items::<(i64, Vec<(i64, i64)>)>(work, 1)?;
    cache.insert(maximum, FillCellKey::quantity_bands_through(maximum));
    Ok(())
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

    fn tail_work(&self) -> Result<usize> {
        self.marks.bins.len().checked_add(2 * i64::BITS as usize)
            .ok_or_else(|| "aggregate quantity tail work overflow".into())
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
    fn fill_support(&self, service_fraction: Interval) -> Result<Vec<Fill>> {
        if service_fraction.upper == 0.0 {
            return Ok(Vec::new());
        }
        self.own.iter().map(|&(order, lots, start)| {
            let minimum = Interval::point(service_fraction.lower)
                .sub(Interval::point(start.upper))?.lower.floor().max(0.0);
            let maximum = Interval::from_integer(i128::from(lots)).upper;
            Ok(Fill { order, lots: Interval::new(minimum.min(maximum), maximum)? })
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
    mark_ticks: i64,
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
                Interval::from_integer(i128::from(self.mark_ticks) - i128::from(order.price_ticks)),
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
