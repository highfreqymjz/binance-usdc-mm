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
use super::inventory::{SolverWork, reserve_solver_buffers, reserve_solver_items, InventoryFillExecutionBand, InventoryFillReward, InventoryFillTails, InventoryReviewLaw, InventoryReviewOutcome, InventoryReviewRow, InventoryReviewTiming, InventoryState};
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
    reward: Option<ValueVector>,
    pub fills: Vec<Fill>,
    /// The single own order this row's aggregate can serve, valued by the
    /// structural same-price FIFO law.
    execution: Option<usize>,
    shared_fill_moments: Option<(usize, FillMoments)>,
    shared_fill_prefix: Option<SharedFillPrefixKey>,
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
    fn reaches_order(&self, order: &KernelOrder, touch: &Touch) -> bool {
        matches!(self.event, EventTag::AggregateTrade { aggressor } if aggressor == -order.side)
            && if order.side > 0 { order.price_ticks >= touch.bid_ticks }
                else { order.price_ticks <= touch.ask_ticks }
    }

    pub(super) fn executable_lots(&self, order: &KernelOrder, touch: &Touch) -> i64 {
        if !self.reaches_order(order, touch) {
            return 0;
        }
        self.cap_aggregate_lots(order.remaining_lots)
    }

    fn cap_aggregate_lots(&self, lots: i64) -> i64 {
        self.trade_lot_support.and_then(|(_, maximum)| maximum)
            .map_or(lots, |maximum| lots.min(maximum))
    }

    fn review_timing(&self) -> InventoryReviewTiming {
        InventoryReviewTiming {
            expected_seconds: self.elapsed_seconds,
            support_seconds: self.time_support_seconds,
            at_deadline: self.event == EventTag::Horizon,
        }
    }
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
    // Successor portfolios: one entry per joint fill of the reached orders.
    let mut portfolios: Vec<(i64, Vec<KernelOrder>)> = vec![(inventory, base)];
    for order in others {
        work.charge(portfolios.len())?;
        let maximum = if target_fill_lots == 0 { row.executable_lots(order, &input.touch) } else { 0 };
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
    reviews_per_second: Interval,
    mark_ticks_per_second: Interval,
    money_per_lot_tick: f64,
    mark_variation: super::mark_risk::MarkVariation,
    mark_variation_by_row: Vec<Interval>,
    mark_variation_per_second: Interval,
}

impl InventoryReview {
    pub(super) fn service_tails(&self) -> std::sync::Arc<ServiceTails> {
        std::sync::Arc::clone(&self.kernel.service)
    }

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
            for row in &mut rows {
                if row.event == EventTag::Horizon {
                    row.probability = Interval::new(row.probability.lower, earliest_survival.upper)?;
                    row.elapsed_seconds = deadline_seconds;
                    row.time_support_seconds = deadline_seconds;
                } else if row.time_support_seconds.upper > deadline_seconds.lower {
                    row.probability = Interval::new(0.0, row.probability.upper)?;
                    // The full bucket's conditional mean need not enclose
                    // the mean of a prefix left by an earlier deadline.
                    row.elapsed_seconds = row.time_support_seconds;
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
                .map(|row| (row.probability, row.review_timing())),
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
            reviews_per_second,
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

    /// Keep all confirmed orders through the same public review used
    /// to value a command on one of them.
    pub(super) fn keeping_state(
        &mut self, input: &KernelInput<'_>, continuation: &super::snapshot::LocalContinuation,
        fee_rounding_scale: u8, lattice: &std::ops::RangeInclusive<i64>,
        disposal: ValueVector, constraints: &super::reward::OperatingConstraints,
        valuation: &mut super::resting::RestingValuation<'_, '_>, work: &mut dyn SolverWork,
    ) -> Result<InventoryState> {
        self.require_source(input, continuation.operating_end_ns, Interval::point(input.horizon_seconds))?;
        input.validate()?;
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
        reserve_solver_items::<StepRow>(work, self.rows.len())?;
        work.charge(self.rows.len())?;
        let mut rows = self.rows.clone();
        self.kernel.attach_order_support(input, &mut rows, true, work)?;
        self.kernel.attach_fill_moments(input, &mut rows, work)?;
        let law = std::sync::Arc::clone(&self.law);
        // Structural evidence: the orders that still rest after each row are
        // propagated event by event through the review (resting.rs).
        if continuation.structural_orders.is_none() {
            return Err("Unknown: Keep review lacks a structural order domain".into());
        }
        let mut roots = Vec::new();
        reserve_solver_items::<(i64, std::ops::Range<usize>)>(work, rows.len())?;
        let mut spans = Vec::with_capacity(rows.len());
        for row in rows.iter().filter(|row| row.probability.upper > 0.0) {
            let start = roots.len();
            let minimum_fill = resting_row_successors(valuation, input, row, &mut roots, work)?;
            spans.push((minimum_fill, start..roots.len()));
        }
        let residuals = valuation.residuals(&roots, work)?;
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
                let upper = row.cap_aggregate_lots(upper);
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
            law.successor_remaining(row.review_timing())?;
            let (minimum_fill, span) = &spans[row_index];
            let conditional_residuals = &residuals[span.clone()];
            let residual = hull_values(conditional_residuals)?;
            let mut reward = row.reward.ok_or("Keep row lacks its reward")?;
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
                if maximum > 0 {
                    let tails = self.kernel.service.prefix(key.service, maximum, work)?;
                    fill_tails = Some(InventoryFillTails {
                        side: order.side,
                        maximum_lots: maximum,
                        tails,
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
                let mut fixed = ValueVector::zero();
                fixed.running_risk = reward.running_risk;
                fixed.resources[CAPITAL_SECONDS] = reward.resources[CAPITAL_SECONDS];
                work.charge(conditional_residuals.len())?;
                reserve_solver_items::<ValueVector>(work, conditional_residuals.len())?;
                Some(InventoryFillReward {
                    inventory_lots: input.inventory_lots,
                    mark_change_money: row.mark_change_ticks.scale(input.money_per_lot_tick)?,
                    execution_bands: std::sync::Arc::new(execution_bands),
                    fee_slack_per_lot: Interval::new(0.0, fee_quantum)?,
                    fixed,
                    minimum_fill: *minimum_fill,
                    residuals: conditional_residuals.to_vec(),
                })
            };
            Ok(InventoryReviewRow {
                probability: row.probability,
                outcomes: vec![InventoryReviewOutcome {
                    probability: Interval::point(1.0),
                    signed_fill_lots,
                    signed_fill_prefix_lots: Some(fill_prefix),
                    reward, order_residual: Some(residual),
                    command_fill_lots: 0,
                    path_score: (), path_value: (),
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
    roots: &mut Vec<super::resting::RestingState>, work: &mut dyn SolverWork,
) -> Result<i64> {
    let (minimum, maximum, order_index) = match row.fills.as_slice() {
        [] => (0, 0, None),
        [fill] => {
            let order = input.orders.get(fill.order).ok_or("resting fill outside the portfolio")?;
            let low = (fill.lots.lower.ceil().max(0.0) as i64).min(order.remaining_lots);
            let high = (fill.lots.upper.floor().max(0.0) as i64).min(order.remaining_lots);
            let (minimum, maximum) = if order.side > 0 { (low, high) } else { (-high, -low) };
            (minimum, maximum, Some(fill.order))
        }
        _ => return Err("Unknown: resting propagation supports one order on each side".into()),
    };
    let count = usize::try_from(i128::from(maximum) - i128::from(minimum) + 1)
        .map_err(|_| "resting successor quantity span overflow")?;
    work.charge(count)?;
    reserve_solver_items::<super::resting::RestingState>(work, count)?;
    roots.try_reserve_exact(count).map_err(|error| format!("resting successor allocation failed: {error}"))?;
    for fill in minimum..=maximum {
        let mut orders = input.orders.clone();
        if let Some(index) = order_index.filter(|_| fill != 0) {
            orders[index].remaining_lots -= fill.abs();
            orders[index].ahead_lots = Interval::point(0.0);
            orders.retain(|order| order.remaining_lots > 0);
        }
        let inventory = input.inventory_lots.checked_add(fill).ok_or("resting successor inventory overflow")?;
        roots.push(valuation.successor(row, inventory, orders, &[])?);
    }
    Ok(minimum)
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
    branches: impl ExactSizeIterator<Item = (Interval, [Interval; 4])> + Clone, scratch: &mut MixtureScratch,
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
        scratch.interval(branches.clone().map(|(mass, moments)| (mass, moments[index])))
    };
    Ok([moment(0, scratch)?, moment(1, scratch)?, moment(2, scratch)?, moment(3, scratch)?])
}

impl InventoryReview {
    /// Report the winner's target-order moments from the scored branches
    /// already built for this public first-arrival review.
    pub(super) fn command_forecast(
        &self, action: &InventoryState, work: &mut dyn SolverWork,
    ) -> Result<FillMoments> {
        reserve_solver_items::<(Interval, [Interval; 4])>(work, self.rows.len())?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(self.rows.len()).map_err(|_| "command forecast row allocation failed")?;
        let mut outcomes = Vec::new();
        let mut scratch = MixtureScratch::default();
        for (index, row) in self.rows.iter().filter(|row| row.probability.upper > 0.0).enumerate() {
            let branches = action.command_outcomes(&self.law, index)?;
            work.charge(branches.len())?;
            if outcomes.capacity() < branches.len() {
                reserve_solver_items::<(usize, Interval, [Interval; 4])>(work, branches.len())?;
                outcomes.try_reserve_exact(branches.len())
                    .map_err(|_| "command forecast outcome allocation failed")?;
            }
            // Both Official Mark endpoints are floored to control ticks.
            let mark_change = row.mark_change_ticks.add(Interval::new(-1.0, 1.0)?)?;
            let mut maximum = 0;
            for (lots, probability) in branches {
                maximum = maximum.max(lots);
                let filled = Interval::point(f64::from(u8::from(lots != 0)));
                let quantity = Interval::from_integer(lots as i128);
                let joint = if lots == 0 { quantity } else { quantity.mul(mark_change)? };
                outcomes.push((lots, probability, [filled, quantity, quantity.mul(quantity)?, joint]));
            }
            let mut moments = mix_command_forecast(
                outcomes.iter().map(|&(_, mass, values)| (mass, values)), &mut scratch, work,
            )?;
            for (index, moment) in moments.iter_mut().enumerate() {
                *moment = scratch.constrain_command_fills(
                    *moment, maximum, outcomes.iter().map(|&(lots, mass, values)| (lots, mass, values[index])),
                    work,
                )?;
            }
            rows.push((row.probability, moments));
            outcomes.clear();
        }
        let [probability, lots, lots_squared, lot_mark_ticks] =
            mix_command_forecast(rows.into_iter(), &mut scratch, work)?;
        Ok(FillMoments { probability, lots, lots_squared, lot_mark_ticks: Some(lot_mark_ticks) })
    }
}

struct CommandEffectCell {
    probabilities: [Interval; 4],
    settled_fills: Vec<CommandFillOutcome>,
}

enum CommandEffect<'a> {
    Applied,
    Rejected,
    OldGenerationTerminated,
    Outstanding,
    SettledFill(&'a CommandFillOutcome),
}

impl CommandEffectCell {
    fn outcomes(&self) -> impl Iterator<Item = (Interval, CommandEffect<'_>)> {
        self.probabilities.into_iter().zip([
            CommandEffect::Applied,
            CommandEffect::Rejected,
            CommandEffect::OldGenerationTerminated,
            CommandEffect::Outstanding,
        ]).chain(self.settled_fills.iter().map(|fill| {
            (fill.probability, CommandEffect::SettledFill(fill))
        })).filter(|(probability, _)| probability.upper > 0.0)
    }
}

struct CommandFillOutcome {
    lots: i64,
    amended_generation: bool,
    probability: Interval,
}

/// Enclose a command-population marginal inside a row of the same review.
fn command_probability_in_row(marginal: Interval, row_probability: Interval) -> Interval {
    if row_probability.lower == 0.0 {
        return Interval {
            lower: if marginal.lower == 1.0 { 1.0 } else { 0.0 },
            upper: if marginal.upper == 0.0 { 0.0 } else { 1.0 },
        };
    }
    // Fréchet conditioning. Both endpoints are weakest at the minimum row mass.
    let complement = (1.0 - marginal.lower).next_up();
    let lower = (1.0 - (complement / row_probability.lower).next_up()).next_down();
    let upper = (marginal.upper / row_probability.lower).next_up();
    Interval {
        lower: if marginal.lower == 1.0 { 1.0 } else { lower.max(0.0) },
        upper: if marginal.upper == 0.0 { 0.0 } else { upper.min(1.0) },
    }
}

/// Build a common public-review cycle for one passive command and the
/// other executable orders. The optional forecast measures the command's
/// target order only, including both generations of an amendment.
/// The structural command law for one review row, without private command
/// cells. The row is one public event. A same-price aggregate on an order's
/// side reaches it only at or inside the external touch; its settled fill of
/// k lots has probability at most τ_k = P(S ≥ A + k) over the queue ahead A,
/// where S is eligible same-price service under the active model. One
/// aggregate has one aggressor and one price, so in this event at most one
/// order generation fills. Price dependence stays inside that quantity
/// branch unless a joint conditional law resolves it.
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
    service_tails: &ServiceTails, row: &StepRow,
    touch: &Touch, operation: super::model::CommandOperation, order: &KernelOrder,
    requested: Option<&KernelOrder>, rejection: Interval,
    latency: Option<&super::model::ConfirmationLatencyLaw>, work: &mut dyn SolverWork,
) -> Result<CommandEffectCell> {
    use super::model::CommandOperation;
    let confirmed_lower = latency.map_or(0.0, |law| {
        law.confirmed_by(operation, row.time_support_seconds.lower).lower
    });
    let effective_lower = command_probability_in_row(
        Interval::new(confirmed_lower, 1.0)?, row.probability,
    ).lower;
    let still_live = Interval::point(1.0).sub(Interval::point(effective_lower))?.probability()?.upper;
    let mut settled_fills = Vec::new();
    // Upper bound on P(any fill in this event), summed over generations.
    let mut any_fill = Interval::point(0.0);
    let mut fills = |target: &KernelOrder, ahead: Interval, live_upper: f64, amended_generation: bool| -> Result<()> {
        let channel = match row.aggregate_channel {
            Some(channel) if row.reaches_order(target, touch) => channel,
            _ => return Ok(()),
        };
        let service = ServiceTailKey::new(channel, target.price_ticks, ahead);
        let maximum = usize::try_from(row.executable_lots(target, touch))
            .map_err(|_| "structural command quantity overflow")?;
        let shared = service_tails.prefix(service, maximum, work)?;
        let tails = shared.read().map_err(|_| "FIFO tail cache is poisoned")?;
        for (index, tail) in tails[..maximum].iter().enumerate() {
            let lots = i64::try_from(index + 1).map_err(|_| "structural command quantity overflow")?;
            // The fill and the order still resting are events of the same
            // row with no established independence: their joint probability
            // is at most the smaller of the two (Fréchet), not the product.
            let upper = tail.upper.min(live_upper).clamp(0.0, 1.0);
            if lots == 1 { any_fill = any_fill.add(Interval::point(upper))?; }
            if upper <= 0.0 { break; }
            settled_fills.push(CommandFillOutcome {
                lots, amended_generation, probability: Interval::new(0.0, upper)?,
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
        CommandOperation::Post => {
            let rejected = command_probability_in_row(Interval::new(0.0, rejection.upper)?, row.probability);
            [zero, rejected, zero, Interval::new(resting_lower(rejected.upper)?, 1.0)?]
        }
        CommandOperation::Cancel => [
            Interval::new(effective_lower, 1.0)?,
            zero,
            zero,
            Interval::new(0.0, still_live)?,
        ],
        CommandOperation::Amend => {
            // Termination by this row is at most the measured termination
            // share; its timing, and so a positive lower bound, is not
            // identified. Without the share it keeps the whole interval.
            let terminated = latency.and_then(|law| law.amend_termination)
                .map_or(Interval::new(0.0, 1.0), |share| Interval::new(0.0, share.upper))?;
            let terminated = command_probability_in_row(terminated, row.probability);
            [zero, zero, terminated, Interval::new(resting_lower(terminated.upper)?, 1.0)?]
        }
    };
    Ok(CommandEffectCell { probabilities, settled_fills })
}

pub(super) fn command_inventory_state(
    input: &KernelInput<'_>,
    review: &mut InventoryReview,
    command: &CommandTransition,
    continuation: &super::snapshot::LocalContinuation,
    source_remaining: Interval,
    fee_rounding_scale: u8,
    lattice: &std::ops::RangeInclusive<i64>,
    disposal: ValueVector,
    constraints: Option<&super::reward::OperatingConstraints>,
    work: &mut dyn SolverWork,
    contract: &crate::contracts::Contract,
    valuation: &mut super::resting::RestingValuation<'_, '_>,
) -> Result<InventoryState> {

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
    let all_prices = previous.into_iter().chain(requested).map(|quote| Interval::from_integer(i128::from(quote.price_ticks)))
        .reduce(Interval::hull).ok_or("missing reference command price")?;
    let mark = Interval::from_integer(i128::from(input.touch.mark_ticks));
    let fee_quantum = 10_f64.powi(-i32::from(fee_rounding_scale)).next_up();
    let origin = Interval::from_integer(i128::from(input.inventory_lots));
    let mut other_fee_lots = 0i64;
    work.charge(input.orders.len())?;
    reserve_solver_items::<&KernelOrder>(work, input.orders.len())?;
    let other_orders: Vec<_> = input.orders.iter()
        .filter(|quote| Some(&quote.key) != command.previous.as_ref()).collect();
    let gross_lots = input.inventory_lots.unsigned_abs()
        .saturating_add(order.remaining_lots.max(requested.map_or(0, |quote| quote.remaining_lots)).unsigned_abs());
    for quote in &other_orders {
        if !matches!(quote.side, -1 | 1) || quote.remaining_lots <= 0 || quote.price_ticks <= 0 {
            return Err("invalid concurrent reference order".into());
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
    if variable_deadline {
        return Err("Unknown: command review requires a fixed deadline".into());
    }
    // Each review row gets the structural command law.
    let fees = contract.fee_schedule.as_ref().ok_or("reference command lacks a fee schedule")?;
    let fee_rate = fees.maker_fee_millibp as f64 / crate::contracts::FEE_RATE_DENOMINATOR as f64;
    if fee_rate != input.maker_fee_rate || fees.rounding_scale != fee_rounding_scale {
        return Err("Unknown: reference command fill fee differs from the current schedule".into());
    }
    // Old and amended generations share the order's cumulative quantity.
    // The gross bound counts their maximum once and retains every other order.
    let quoted_price = previous.into_iter().chain(requested).chain(other_orders.iter().copied())
        .map(|quote| quote.price_ticks).max().ok_or("missing command capital quote")?;
    let capital = Interval::new(0.0, gross_capital_money(
        contract, input.mark_support_ticks, quoted_price, gross_lots,
    )?)?;
    let other_work = review.rows.len().saturating_mul(other_orders.len());
    work.charge(other_work)?;
    // Structural evidence values what still rests after each command row by
    // event-by-event propagation through the review (resting.rs).
    valuation.begin_action();
    let rows = &review.rows;
    let law = &review.law;
    let service_tails = &review.kernel.service;
    let rejection = input.execution.post_rejection
        .ok_or("Unknown: structural command law lacks a rejection enclosure")?;
    let reviews = rows.iter().filter(|row| row.probability.upper > 0.0).map(|row| {
        work.charge(order.remaining_lots.saturating_add(requested.map_or(0, |quote| quote.remaining_lots)).unsigned_abs() as usize + 4)?;
        let cell = structural_command_cell(
            service_tails, row, &input.touch, command.operation, order, requested,
            rejection, input.execution.confirmation_latency.as_ref(), work,
        )?;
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
        // Use the same public-row service support for reward, inventory and
        // resting-order valuation. A target fill consumes this row's one
        // aggregate, so the concurrent support is used only at zero target fill.
        let mut row_other_bounds = (0i64, 0i64);
        let mut row_other_lots = 0i64;
        let mut row_other_notional = Interval::point(0.0);
        let mut row_other_edge = Interval::point(0.0);
        for quote in &other_orders {
            let maximum = row.executable_lots(quote, &input.touch);
            if maximum == 0 {
                continue;
            }
            row_other_lots = row_other_lots.saturating_add(maximum);
            if quote.side > 0 {
                row_other_bounds.1 = row_other_bounds.1.saturating_add(maximum);
            } else {
                row_other_bounds.0 = row_other_bounds.0.saturating_sub(maximum);
            }
            let quantity = Interval::from_integer(i128::from(maximum)).hull(Interval::point(0.0));
            let price = Interval::from_integer(i128::from(quote.price_ticks));
            row_other_notional = row_other_notional.add(quantity.mul(price)?)?;
            row_other_edge = row_other_edge.add(
                quantity.scale(f64::from(quote.side))?.mul(review_mark.sub(price)?)?,
            )?;
        }
        let support_count = cell.probabilities.len().saturating_add(cell.settled_fills.len());
        // Counting and evaluating both scan zero-mass entries as well.
        work.charge(support_count.saturating_mul(2))?;
        let outcome_count = cell.outcomes().count();
        let outcome_capacity = outcome_count.saturating_mul(2);
        reserve_solver_items::<InventoryReviewOutcome>(work, outcome_capacity)?;
        let outcomes = cell.outcomes().map(|(probability, effect)| {
            let mark_change = row.mark_change_ticks;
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
                        let value = structural_command_residual(valuation, input, row, target, 0, true, cancelling, work)?;
                        residual = Some(match residual {
                            Some(prior) => prior.hull(&value)?,
                            None => value,
                        });
                    }
                    (0, 0, all_prices, residual.ok_or("outstanding command lacks a target order")?)
                }
                CommandEffect::SettledFill(fill) => {
                    let fill_order = if fill.amended_generation {
                        requested.ok_or("settled amendment lacks a requested order")?
                    } else {
                        order
                    };
                    if fill_order.side != order.side || !(1..=fill_order.remaining_lots).contains(&fill.lots) {
                        return Err("invalid settled reference command fill quantity".into());
                    }
                    let continuation_value = if fill.lots == fill_order.remaining_lots {
                        ValueVector::zero()
                    } else {
                        structural_command_residual(
                            valuation, input, row, fill_order, fill.lots, true,
                            command.operation == super::model::CommandOperation::Cancel, work,
                        )?
                    };
                    let price = Interval::from_integer(i128::from(fill_order.price_ticks));
                    (fill.lots, fill.lots, price, continuation_value)
                }
            };
            if minimum < 0 || minimum > maximum {
                return Err("invalid reference command fill support".into());
            }
            let target = if order.side > 0 { (minimum, maximum) } else { (-maximum, -minimum) };
            let (other_bounds, other_fee_lots, other_notional, other_edge) = if minimum == 0 {
                (row_other_bounds, row_other_lots, row_other_notional, row_other_edge)
            } else {
                ((0, 0), 0, Interval::point(0.0), Interval::point(0.0))
            };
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
            let profit = if let [other] = other_orders.as_slice() && other_fee_lots > 0 && minimum == maximum {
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
                let joint = endpoint(0)?.hull(endpoint(other_fee_lots)?);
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
            let filled_order = match &effect {
                CommandEffect::SettledFill(fill) if fill.amended_generation =>
                    requested.ok_or("settled amendment lacks a requested order")?,
                _ => order,
            };
            let target_removed = match &effect {
                CommandEffect::Applied => command.operation == super::model::CommandOperation::Cancel,
                CommandEffect::Rejected => command.operation == super::model::CommandOperation::Post,
                CommandEffect::OldGenerationTerminated => true,
                CommandEffect::SettledFill(fill) => fill.lots == filled_order.remaining_lots,
                _ => false,
            };
            let residual = if target_removed && !other_orders.is_empty() {
                structural_command_residual(
                    valuation, input, row, filled_order, minimum.min(filled_order.remaining_lots), false, false, work,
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
                reward, order_residual: Some(residual), path_score: (), path_value: (),
                command_fill_lots: usize::try_from(minimum).map_err(|_| "command fill lots overflow")?,
            })
        }).collect::<Result<Vec<_>>>()?;
        Ok(InventoryReviewRow { probability: row.probability, outcomes, fill_reward: None, fill_tails: None })
    }).collect::<Result<Vec<_>>>()?;
    InventoryState::from_review_scored(
        input.inventory_lots, lattice, &reviews, &review.law, source_remaining, disposal, constraints, work,
    )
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
    service: std::sync::Arc<ServiceTails>,
    fill_prefixes: std::collections::BTreeMap<SharedFillPrefixKey, Vec<FillMoments>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ServiceTailKey {
    channel: usize,
    price_ticks: i64,
    ahead_lower_bits: u64,
}

/// Eligibility is checked separately for each requested quantity. This key
/// retains the common conditional FIFO law and every operand of its sums.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SharedFillPrefixKey {
    service: ServiceTailKey,
    mark_bits: [u64; 2],
    time_bits: [u64; 2],
}

pub(super) type ServiceTailPrefix = std::sync::Arc<std::sync::RwLock<Vec<Interval>>>;

/// Model-scoped quantity support and FIFO prefixes, shared by the review
/// and its resting successors. Current tail bounds depend on the marks
/// and queue geometry, while arrival time and memory stay in each kernel.
pub(super) struct ServiceTails {
    quantity_laws: Vec<AggregateQuantityLaw>,
    prefixes: std::sync::Mutex<std::collections::BTreeMap<ServiceTailKey, ServiceTailPrefix>>,
}

impl ServiceTails {
    fn new(law: &MarketLaw, work: &mut dyn SolverWork) -> Result<Self> {
        let channels = &law.parameters.channels;
        let mark_bins = channels.iter().map(|channel| channel.marks.bins.len()).sum::<usize>();
        work.charge(channels.len().saturating_add(mark_bins))?;
        reserve_solver_buffers(work, &[
            (channels.len(), std::mem::size_of::<AggregateQuantityLaw>()),
            (mark_bins, std::mem::size_of::<crate::joint::hawkes::MarkBin>()),
        ])?;
        Ok(Self {
            quantity_laws: channels.iter().map(|channel| AggregateQuantityLaw::new(&channel.marks))
                .collect::<Result<Vec<_>>>()?,
            prefixes: Default::default(),
        })
    }

    fn matches(&self, law: &MarketLaw) -> bool {
        law.parameters.channels.iter().map(|channel| &channel.marks)
            .eq(self.quantity_laws.iter().map(|quantity| &quantity.marks))
    }
}

impl ServiceTailKey {
    fn new(channel: usize, price_ticks: i64, ahead: Interval) -> Self {
        Self { channel, price_ticks, ahead_lower_bits: ahead.lower.to_bits() }
    }
}
impl InventoryReviewKernel {
    fn new(input: &KernelInput<'_>, work: &mut dyn SolverWork) -> Result<Self> {
        let service = std::sync::Arc::new(ServiceTails::new(input.law, work)?);
        Self::with_service_tails(input, service, work)
    }

    pub(super) fn with_service_tails(
        input: &KernelInput<'_>, service: std::sync::Arc<ServiceTails>, work: &mut dyn SolverWork,
    ) -> Result<Self> {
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
        let work_units = n.saturating_mul(input.features.len())
            .saturating_add(excitation_values)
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
            service,
            fill_prefixes: std::collections::BTreeMap::new(),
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
            && self.service.matches(input.law)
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

}

impl ServiceTails {
    fn prefix(
        &self, key: ServiceTailKey, maximum: usize, work: &mut dyn SolverWork,
    ) -> Result<ServiceTailPrefix> {
        let quantities = self.quantity_laws.get(key.channel)
            .ok_or("structural service channel outside the market law")?;
        let shared = {
            let mut prefixes = self.prefixes.lock().map_err(|_| "FIFO tail cache is poisoned")?;
            match prefixes.entry(key) {
                std::collections::btree_map::Entry::Occupied(entry) => std::sync::Arc::clone(entry.get()),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    reserve_solver_items::<(ServiceTailKey, ServiceTailPrefix)>(work, 2)?;
                    reserve_solver_items::<std::sync::RwLock<Vec<Interval>>>(work, 1)?;
                    std::sync::Arc::clone(entry.insert(ServiceTailPrefix::default()))
                }
            }
        };
        let mut tails = shared.write().map_err(|_| "FIFO tail cache is poisoned")?;
        let additional = maximum.saturating_sub(tails.len());
        if additional > 0 {
            let per_lot = quantities.tail_work()?.saturating_add(1);
            work.charge(additional.saturating_mul(per_lot))?;
            reserve_solver_items::<Interval>(work, additional)?;
            tails.try_reserve_exact(additional)
                .map_err(|error| format!("shared FIFO tail allocation failed: {error}"))?;
            while tails.len() < maximum {
                let lots = i64::try_from(tails.len() + 1).map_err(|_| "shared FIFO tail quantity overflow")?;
                let upper = structural_service_upper(quantities, key, lots)?;
                let upper = tails.last().map_or(upper, |previous| upper.min(previous.upper));
                tails.push(Interval::new(0.0, upper)?);
            }
        }
        drop(tails);
        Ok(shared)
    }
}

impl InventoryReviewKernel {
    fn attach_fill_moments(
        &mut self, input: &KernelInput<'_>, rows: &mut [StepRow], work: &mut dyn SolverWork,
    ) -> Result<()> {
        for row in rows {
            let Some(order) = row.execution else { continue };
            let channel = row.aggregate_channel.ok_or("structural fill has no aggregate channel")?;
            // The Hawkes quantity mark is the aggregate q. The amount of
            // that mark that can serve our queue has its own support.
            let service = ServiceTailKey::new(channel, input.orders[order].price_ticks, input.orders[order].ahead_lots);
            let key = SharedFillPrefixKey {
                service,
                mark_bits: [row.mark_change_ticks.lower.to_bits(), row.mark_change_ticks.upper.to_bits()],
                time_bits: [row.time_support_seconds.lower.to_bits(), row.time_support_seconds.upper.to_bits()],
            };
            let maximum = usize::try_from(row.executable_lots(&input.orders[order], &input.touch))
                .map_err(|_| "shared fill prefix quantity overflow")?;
            let shared = self.service.prefix(service, maximum, work)?;
            let tails = shared.read().map_err(|_| "FIFO tail cache is poisoned")?;
            let retained = self.fill_prefixes.get(&key).map_or(0, Vec::len);
            let additional = maximum.saturating_sub(retained);
            work.charge(additional.saturating_mul(16).saturating_add(1))?;
            reserve_solver_items::<FillMoments>(work, additional)?;
            if !self.fill_prefixes.contains_key(&key) {
                reserve_solver_items::<(SharedFillPrefixKey, Vec<FillMoments>)>(work, 2)?;
            }
            let prefix = self.fill_prefixes.entry(key).or_default();
            prefix.try_reserve_exact(additional)
                .map_err(|error| format!("shared fill prefix allocation failed: {error}"))?;
            for (index, &tail) in tails[..maximum].iter().enumerate().skip(retained) {
                let lots = i64::try_from(index + 1).map_err(|_| "shared fill prefix quantity overflow")?;
                let prior = prefix.last().copied().unwrap_or_else(FillMoments::zero);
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
                prefix.push(moments);
            }
            let moments = maximum.checked_sub(1).map_or(FillMoments::zero(), |index| prefix[index]);
            row.shared_fill_moments = Some((order, moments));
            row.shared_fill_prefix = Some(key);
        }
        Ok(())
    }

    fn attach_order_support(
        &self, input: &KernelInput<'_>, rows: &mut [StepRow],
        with_economics: bool, work: &mut dyn SolverWork,
    ) -> Result<()> {
        let side_orders = input.orders.len();
        work.charge(side_orders.saturating_mul(4).saturating_add(1))?;
        reserve_solver_items::<usize>(work, side_orders.saturating_mul(2))?;
        let bids = price_priority_orders(input, 1);
        let asks = price_priority_orders(input, -1);
        let reward_base = RewardContext::from_input(input);
        work.charge(rows.len().saturating_mul(side_orders.saturating_add(1)))?;
        for row in rows {
            if let EventTag::AggregateTrade { aggressor } = row.event {
                let orders = if aggressor < 0 { &bids } else { &asks };
                reserve_solver_items::<Fill>(work, orders.len())?;
                row.fills.try_reserve_exact(orders.len())
                    .map_err(|error| format!("row fill support allocation failed: {error}"))?;
                for &index in orders {
                    let maximum = row.executable_lots(&input.orders[index], &input.touch);
                    if maximum > 0 {
                        row.fills.push(Fill {
                            order: index,
                            lots: Interval::new(0.0, Interval::from_integer(i128::from(maximum)).upper)?,
                        });
                    }
                }
            }
            if !with_economics {
                continue;
            }
            if let [fill] = row.fills.as_slice() {
                row.execution = Some(fill.order);
            }
            let mut reward = reward_base.row(
                &input.orders, &[], row.mark_change_ticks, row.elapsed_seconds,
                row.time_support_seconds,
            )?;
            for at_price in row.fills.chunk_by(|a, b| {
                input.orders[a.order].price_ticks == input.orders[b.order].price_ticks
            }) {
                let (_, maximum) = fill_total_bounds(&input.orders, at_price)?;
                let maximum = row.cap_aggregate_lots(maximum);
                let aggregate = Fill {
                    order: at_price[0].order,
                    lots: Interval::new(0.0, Interval::from_integer(i128::from(maximum)).upper)?,
                };
                let conditional = reward_base.row(
                    &input.orders, &[aggregate], row.mark_change_ticks, row.elapsed_seconds,
                    row.time_support_seconds,
                )?;
                reward = reward.hull(&conditional)?;
            }
            row.reward = Some(reward);
        }
        Ok(())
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
        let mut rows = self.review_rows(input, earliest, work)?;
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
        self.attach_order_support(input, &mut rows, false, work)?;
        Ok(rows)
    }

    /// The same prefix used by command and Keep reviews, with the queue at
    /// this successor and the active model's eligible service support.
    pub(super) fn structural_tails(
        &mut self, channel: usize, order: &KernelOrder, maximum: usize, work: &mut dyn SolverWork,
    ) -> Result<ServiceTailPrefix> {
        self.service.prefix(ServiceTailKey::new(channel, order.price_ticks, order.ahead_lots), maximum, work)
    }

    fn review_rows(
        &mut self, input: &KernelInput<'_>, earliest_deadline: f64, work: &mut dyn SolverWork,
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

        let rows_per_segment = self.channels.saturating_add(4);
        let row_capacity = breaks.windows(2).count().saturating_mul(rows_per_segment)
            .saturating_add(1);
        reserve_solver_items::<StepRow>(work, row_capacity)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(row_capacity)
            .map_err(|error| format!("review row allocation failed: {error}"))?;
        // The modeled arrivals do not identify the change in the official Mark.
        let mark_change = input.mark_support_ticks.sub(Interval::from_integer(i128::from(input.touch.mark_ticks)))?;
        for segment in breaks.windows(2) {
            let (a, b) = (segment[0], segment[1]);
            if b <= a {
                continue;
            }
            let row_work = rows_per_segment.saturating_mul(
                self.channels.saturating_add(1),
            );
            work.charge(row_work)?;
            self.cache_integrals(a, b, work)?;
            let integrals = &self.cache[&(a.to_bits(), b.to_bits())];
            // Same-price aggregate notifications on each channel.
            for channel in 0..self.channels {
                let aggressor = input.law.aggressor_of_channel(channel)?;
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
                rows.push(StepRow {
                    event: EventTag::AggregateTrade { aggressor },
                    probability,
                    elapsed_seconds: elapsed,
                    time_support_seconds: Interval::new(a, b)?,
                    reward: None,
                    fills: Vec::new(),
                    execution: None,
                    shared_fill_moments: None,
                    shared_fill_prefix: None,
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
                    rows.push(StepRow {
                        event: EventTag::TouchShift { side, up },
                        probability: row_probability,
                        elapsed_seconds: elapsed,
                        time_support_seconds: Interval::new(a, b)?,
                        reward: None,
                        fills: Vec::new(),
                        execution: None,
                        shared_fill_moments: None,
                        shared_fill_prefix: None,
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
        rows.push(StepRow {
            event: EventTag::Horizon,
            probability: survival,
            elapsed_seconds: elapsed,
            time_support_seconds: elapsed,
            reward: None,
            fills: Vec::new(),
            execution: None,
            shared_fill_moments: None,
            shared_fill_prefix: None,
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

/// Until the conditional same-price ordinary service law is identified,
/// P(F ≥ lots) is bounded above by the aggregate total-quantity tail.
/// The price is part of the cache key even when this fallback is identical
/// across prices.
fn structural_service_upper(quantities: &AggregateQuantityLaw, key: ServiceTailKey, lots: i64) -> Result<f64> {
    let lot_bound = Interval::from_integer(i128::from(lots));
    let ahead = f64::from_bits(key.ahead_lower_bits);
    let needed = Interval::point(ahead).add(lot_bound)?;
    let threshold = needed.lower.ceil();
    // Round the minimum queue requirement down. Beyond representable
    // lot thresholds the fill-size-only bound is still valid.
    let minimum = if threshold < i64::MAX as f64 { lots.max(threshold as i64) } else { lots };
    Ok(quantities.tail(minimum)?.upper)
}

/// Keep each price block contiguous so one aggregate can serve one block.
fn price_priority_orders(input: &KernelInput<'_>, passive: i8) -> Vec<usize> {
    let mut orders: Vec<_> = input.orders.iter().enumerate()
        .filter(|(_, order)| order.side == passive && order.remaining_lots > 0)
        .map(|(index, _)| index)
        .collect();
    orders.sort_by_key(|index| {
        let order = &input.orders[*index];
        let price_priority = if passive > 0 { -order.price_ticks } else { order.price_ticks };
        (price_priority, order.key.id, order.key.generation)
    });
    orders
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
