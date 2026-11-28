//! `LocalKernel::evaluate` (final design §6, §8.1, §14.2): the transition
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
use super::fill::{FillCellKey, FillContext, FillMoments, FillOutcome};
use super::interval::Interval;
use super::market::Touch;
use super::model::{CommandOperation, ExecutionLaw, MarketLaw};
use crate::joint::control::OrderKey;
use super::reward::{CAPITAL_SECONDS, REQUESTS, ValueVector};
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
}

/// A funding settlement inside the step horizon: the step is cut there.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingTerm {
    /// The settlement rate as a fraction of mark notional; positive is paid
    /// by longs.
    pub rate: f64,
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
    /// The review horizon of this step (s): the next review, the next
    /// funding settlement or the authorization end, whichever is first.
    pub horizon_seconds: f64,
    /// A funding settlement exactly at the horizon.
    pub funding_at_horizon: Option<FundingTerm>,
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
pub const TRADE_LOT_BOUNDARIES: [i64; 4] = [1, 5, 17, 65];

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepRow {
    pub event: EventTag,
    pub probability: Interval,
    pub elapsed_seconds: Interval,
    /// Support of arrival times, distinct from the conditional mean.
    pub time_support_seconds: Interval,
    pub reward: ValueVector,
    pub fills: Vec<Fill>,
    execution: Option<(usize, Vec<FillOutcome>)>,
    exact_execution: bool,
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
        &self, input: &KernelInput<'_>, command: &CommandTransition,
    ) -> Result<super::model::CommandEffectKey> {
        use super::model::{CommandEffectKey, CommandGeometry};
        Ok(CommandEffectKey {
            operation: command.operation,
            geometry: CommandGeometry::at_touch(
                &input.touch, command.previous(&input.orders)?, command.requested.as_ref(),
            )?,
            event: self.event,
            start_ns: (self.time_support_seconds.lower * 1e9).round() as u64,
            end_ns: (self.time_support_seconds.upper * 1e9).round() as u64,
            trade_lots: self.trade_lot_support,
        })
    }

    pub fn fill_key(&self, input: &KernelInput<'_>, order: usize) -> Result<Option<FillCellKey>> {
        let target = &input.orders[order];
        if !matches!(self.event, EventTag::AggregateTrade { aggressor } if aggressor == -target.side) {
            return Ok(None);
        }
        let Some((lower, _)) = self.trade_lot_support else { return Ok(None) };
        let context = FillContext::new(&input.touch, target, &input.law.features, input.features)?;
        Ok(Some(FillCellKey::for_trade(context, lower, self.time_support_seconds)?))
    }

    /// The public mass is unchanged. Subdivide only the conditional execution
    /// branch, keeping its realized quantity and Mark moment with its reward.
    pub fn has_calibrated_execution_for(&self, order: usize) -> bool {
        self.execution.as_ref().is_some_and(|(target, _)| *target == order)
    }

    pub fn realizations(&self, input: &KernelInput<'_>) -> Result<Vec<(Interval, Self)>> {
        let Some((order, outcomes)) = &self.execution else {
            return Ok(vec![(Interval::point(1.0), self.clone())]);
        };
        let mut branches = Vec::new();
        for (lots, outcome) in outcomes.iter().enumerate().filter(|(_, outcome)| outcome.probability.upper > 0.0) {
            let mut row = self.clone();
            row.execution = None;
            row.exact_execution = true;
            row.fills = if lots == 0 { Vec::new() } else {
                vec![Fill { order: *order, lots: Interval::point(lots as f64) }]
            };
            let origin = input.touch.mark_ticks as f64;
            let fill_mark = outcome.mark_move_ticks.clamp(
                input.mark_support_ticks.lower - origin,
                input.mark_support_ticks.upper - origin,
            )?;
            row.mark_change_ticks = fill_mark;
            row.reward = RewardContext::from_input(input).row(
                &input.orders, &row.fills, fill_mark, self.elapsed_seconds, None,
            )?;
            branches.push((outcome.probability, row));
        }
        Ok(branches)
    }

    pub fn fill_moments(&self, order: usize, maximum_lots: i64) -> Result<FillMoments> {
        if let Some((target, outcomes)) = &self.execution
            && *target == order
        {
            use super::reward::conditional_interval_mixture;
            let quantities: Vec<_> = outcomes.iter().enumerate().map(|(lots, outcome)| {
                (outcome.probability, Interval::point(lots as f64))
            }).collect();
            let markout = outcomes.iter().enumerate().map(|(lots, outcome)| {
                Ok((outcome.probability, outcome.mark_move_ticks.scale(lots as f64)?))
            }).collect::<Result<Vec<_>>>()?;
            return Ok(FillMoments {
                probability: Interval::point(1.0).sub(outcomes[0].probability)?.probability()?,
                lots: conditional_interval_mixture(&quantities)?.clamp(0.0, maximum_lots as f64)?,
                lot_mark_ticks: Some(conditional_interval_mixture(&markout)?),
            });
        }
        Ok(self.fills.iter().find(|fill| fill.order == order).map_or(FillMoments::zero(), |fill| {
            FillMoments {
                probability: Interval { lower: 0.0, upper: 1.0 },
                lots: Interval { lower: 0.0, upper: fill.lots.upper },
                lot_mark_ticks: None,
            }
        }))
    }

    /// Project the same-price FIFO allocations onto aggregate signed fill lots.
    /// Order priority is unobserved. At one price, total own fill is bounded
    /// by the shared service and member support, regardless of its allocation.
    pub(super) fn signed_fill_bounds(&self, orders: &[KernelOrder]) -> Result<(i64, i64)> {
        if self.fills.is_empty() {
            return Ok((0, 0));
        }
        let mut bounds = (0i64, 0i64);
        for at_price in self.fills.chunk_by(|a, b| {
            orders[a.order].price_ticks == orders[b.order].price_ticks
        }) {
            let side = orders[at_price[0].order].side;
            let (low, high) = fill_total_bounds(orders, at_price, self.service_lots_upper)?;
            let signed = match side {
                1 => (low, high),
                -1 => (-high, -low),
                _ => return Err("invalid fill side".into()),
            };
            if self.exact_execution {
                // A calibrated realization conditions on one exact order outcome.
                return Ok(signed);
            }
            // An aggregate notification can match one own price or miss all.
            bounds = (bounds.0.min(signed.0), bounds.1.max(signed.1));
        }
        Ok(bounds)
    }
}

pub(super) fn clean_command_reward(input: &KernelInput<'_>, elapsed: Interval) -> Result<ValueVector> {
    RewardContext::from_input(input).row(&input.orders, &[], Interval::point(0.0), elapsed, None)
}

pub(super) fn settled_command_fill_reward(
    input: &KernelInput<'_>, order: &KernelOrder, lots: i64, elapsed: Interval,
    fee_rate: f64, fee_rounding_scale: u8,
) -> Result<ValueVector> {
    let mut reward = RewardContext::from_input(input);
    reward.maker_fee_rate = fee_rate;
    let mut value = reward.row(
        std::slice::from_ref(order),
        &[Fill { order: 0, lots: Interval::point(lots as f64) }],
        Interval::point(0.0), elapsed, None,
    )?;
    let rounding = 10_f64.powi(-i32::from(fee_rounding_scale)).next_up();
    value.profit = value.profit.add(Interval::new(-rounding, rounding)?)?;
    Ok(value)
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

/// Evaluate the step rows. The rows enclose the whole probability law: their
/// probabilities sum to an interval containing 1.
pub fn evaluate(input: &KernelInput<'_>) -> Result<Vec<StepRow>> {
    Evaluator::new(input)?.evaluate(input)
}

/// The hazards of one market state, with the first-arrival integrals of
/// each time segment memoized across the live order configurations at a cut.
pub struct Evaluator {
    hazards: Hazards,
    memory_h: Vec<Vec<f64>>,
    memory_error_by_decay: Vec<f64>,
    excitation: Vec<Vec<Vec<f64>>>,
    channels: usize,
    cache: std::collections::HashMap<Vec<u64>, Integrals>,
    mark_laws: Vec<crate::joint::hawkes::MarkLaw>,
    service_tails: std::collections::HashMap<ServiceTailKey, Vec<f64>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ServiceTailKey {
    channel: usize,
    quantity_support: (i64, Option<i64>),
    front_bits: u64,
    service_bits: u64,
}
impl Evaluator {
    pub fn new(input: &KernelInput<'_>) -> Result<Self> {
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
            mark_laws: p.channels.iter().map(|channel| channel.marks.clone()).collect(),
            service_tails: std::collections::HashMap::new(),
        })
    }
    /// Whether `input` shares this evaluator's market state and laws.
    pub fn matches(&self, input: &KernelInput<'_>) -> bool {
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
    fn integrals(&mut self, a: f64, b: f64) -> Result<Integrals> {
        let key = vec![a.to_bits(), b.to_bits()];
        if let Some(cached) = self.cache.get(&key) {
            return Ok(cached.clone());
        }
        let integrals = self.hazards.first_arrival(a, b, self.channels)?;
        self.cache.insert(key, integrals.clone());
        Ok(integrals)
    }

    /// Check the post-activation fill law on the already computed public rows.
    /// An individual fill cell qualifies only when the joint service allocation
    /// reduces to one own order on the passive side.
    pub(super) fn requested_fill_valid_until(
        &mut self,
        input: &KernelInput<'_>,
        rows: &[StepRow],
        target: &KernelOrder,
        orders: &[KernelOrder],
    ) -> Result<Option<u64>> {
        if orders.iter().filter(|order| order.side == target.side && order.remaining_lots > 0).count() != 1 {
            return Ok(None);
        }
        let context = FillContext::new(&input.touch, target, &input.law.features, input.features)?;
        let service = input.execution.service_fraction.upper;
        let mut valid_until = None::<u64>;
        for row in rows {
            if !matches!(row.event, EventTag::AggregateTrade { aggressor } if aggressor == -target.side)
                || row.probability.upper <= 0.0
            {
                continue;
            }
            let (Some((channel, mass)), Some(support)) = (row.trade_channel_mass, row.trade_lot_support) else {
                continue;
            };
            let key = FillCellKey::for_trade(context, support.0, row.time_support_seconds)?;
            let Some(evidence) = input.execution.fill_cell(key, input.now_ns) else {
                continue;
            };
            let upper_service = if service == 0.0 {
                0.0
            } else {
                support.1.map_or(f64::INFINITY, |last| last as f64 * service)
            };
            let maximum = ((upper_service - target.ahead_lots.lower).floor()
                .clamp(0.0, target.remaining_lots as f64) as usize)
                .min(evidence.outcomes.len().saturating_sub(1));
            let marks = &self.mark_laws[channel];
            let key = ServiceTailKey {
                channel,
                quantity_support: support,
                front_bits: target.ahead_lots.lower.to_bits(),
                service_bits: service.to_bits(),
            };
            let caps = self.service_tails.entry(key).or_insert_with(|| vec![1.0]);
            extend_fill_tail_caps(support, mass, marks, target.ahead_lots.lower, service, maximum, caps)?;
            if evidence.outcomes_with_service(&caps[..=maximum]).is_some() {
                valid_until = Some(valid_until.map_or(evidence.valid_until_ns, |until| until.min(evidence.valid_until_ns)));
            }
        }
        Ok(valid_until)
    }
    pub fn evaluate(&mut self, input: &KernelInput<'_>) -> Result<Vec<StepRow>> {
        input.validate()?;
        if !self.matches(input) {
            return Err("kernel input does not share the evaluator's market state".into());
        }
        let p = &input.law.parameters;
        let n = self.channels;
        let horizon = input.horizon_seconds;
        let mut breaks: Vec<_> = ARRIVAL_BOUNDARIES_NS.into_iter()
            .map(|ns| ns as f64 / 1e9)
            .filter(|&seconds| seconds < horizon)
            .collect();
        breaks.push(0.0);
        breaks.push(horizon);
        breaks.sort_by(|a, b| a.partial_cmp(b).expect("finite breakpoints"));
        breaks.dedup();

        let mut rows = Vec::new();
        let money = input.money_per_lot_tick;
        let q0 = input.inventory_lots;
        let reward_base = RewardContext::from_input(input);
        for segment in breaks.windows(2) {
            let (a, b) = (segment[0], segment[1]);
            if b <= a {
                continue;
            }
            let integrals = self.integrals(a, b)?;
            // Same-price aggregate notifications on each channel.
            for channel in 0..n {
                let aggressor = input.law.aggressor_of_channel(channel)?;
                let passive: i8 = -aggressor;
                let (probability, elapsed) = integrals.channel(channel, a, b);
                if probability.upper <= 0.0 {
                    continue;
                }
                let ladder = Ladder::build(input, passive)?;
                let marks = &p.channels[channel].marks;
                let cells = ladder.quantity_cells(marks, input.execution.service_fraction)?;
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
                    let execution = if let [(order, _, ahead)] = ladder.own.as_slice() {
                        let context = FillContext::new(&input.touch, &input.orders[*order], &input.law.features, input.features)?;
                        let key = FillCellKey::for_trade(
                            context, cell.quantity_support.0, Interval::new(a, b)?,
                        )?;
                        let maximum = fills.iter().find(|fill| fill.order == *order)
                            .map_or(0, |fill| fill.lots.upper as usize);
                        if let Some(evidence) = input.execution.fill_cell(key, input.now_ns) {
                            let maximum = maximum.min(evidence.outcomes.len().saturating_sub(1));
                            let service_upper = input.execution.service_fraction.upper;
                            let key = ServiceTailKey {
                                channel,
                                quantity_support: cell.quantity_support,
                                front_bits: ahead.lower.to_bits(),
                                service_bits: service_upper.to_bits(),
                            };
                            let caps = self.service_tails.entry(key).or_insert_with(|| vec![1.0]);
                            extend_fill_tail_caps(
                                cell.quantity_support, cell.probability.lower, marks,
                                ahead.lower, service_upper, maximum, caps,
                            )?;
                            evidence.outcomes_with_service(&caps[..=maximum]).map(|outcomes| (*order, outcomes))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    // The public aggregate supplies no official Mark update.
                    let origin = input.touch.mark_ticks as f64;
                    let mark_change = Interval::new(
                        input.mark_support_ticks.lower - origin,
                        input.mark_support_ticks.upper - origin,
                    )?;
                    let mut reward = reward_base.row(
                        &input.orders,
                        &[],
                        mark_change,
                        elapsed,
                        None,
                    )?;
                    for at_price in fills.chunk_by(|a, b| {
                        input.orders[a.order].price_ticks == input.orders[b.order].price_ticks
                    }) {
                        let (minimum, maximum) =
                            fill_total_bounds(&input.orders, at_price, cell.service_lots_upper)?;
                        let aggregate = Fill {
                            order: at_price[0].order,
                            lots: Interval::new(minimum as f64, maximum as f64)?,
                        };
                        let conditional = reward_base.row(
                            &input.orders, &[aggregate], mark_change, elapsed, None,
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
                        exact_execution: false,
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
                    let gap = input.touch.next_gap_ticks[side_index] as f64;
                    // A better-priced arrival moves the mid half a tick toward
                    // that side; a receding touch moves it half the gap away.
                    let mark_change = if up {
                        Interval::point(0.5 * f64::from(side))
                    } else {
                        Interval::point(-0.5 * gap * f64::from(side))
                    };
                    let (bid_after, ask_after) = {
                        let mut bid = input.touch.bid_ticks;
                        let mut ask = input.touch.ask_ticks;
                        let delta = if up { 1 } else { -(gap as i64) };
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
                        None,
                    )?;
                    rows.push(StepRow {
                        event: EventTag::TouchShift { side, up },
                        probability: row_probability,
                        elapsed_seconds: elapsed,
                        time_support_seconds: Interval::new(a, b)?,
                        reward,
                        fills: Vec::new(),
                        execution: None,
                        exact_execution: false,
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
        let survival = self.hazards.survival(horizon)?;
        let elapsed = Interval::point(horizon);
        let funding = input
            .funding_at_horizon
            .map(|term| -(q0 as f64) * input.touch.mark_ticks as f64 * money * term.rate);
        let reward = reward_base.row(
            &input.orders,
            &[],
            Interval::point(0.0),
            elapsed,
            funding,
        )?;
        rows.push(StepRow {
            event: EventTag::Horizon,
            probability: survival,
            elapsed_seconds: elapsed,
            time_support_seconds: elapsed,
            reward,
            fills: Vec::new(),
            execution: None,
            exact_execution: false,
            trade_channel_mass: None,
            service_lots_upper: None,
            mark_change_ticks: Interval::point(0.0),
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
        if let Some(term) = self.funding_at_horizon
            && !term.rate.is_finite()
        {
            return Err("invalid funding term".into());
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
/// First-arrival integrals of one segment, by source.
#[derive(Clone)]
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
    fn rate(&self, channel: usize, u: f64) -> Result<Interval> {
        let mut rate = Interval::point(self.baseline[channel]);
        for (&coefficient, &beta) in self.coefficients[channel].iter().zip(&self.beta) {
            rate = rate.add(coefficient.mul(exponential_decay(Interval::point(u), beta)?)?)?;
        }
        Ok(rate.max(Interval::point(0.0)))
    }
    /// Integrated public and touch intensities over [a, b].
    fn compensator(&self, a: f64, b: f64) -> Result<Interval> {
        let width = Interval::point(b).sub(Interval::point(a))?.clamp(0.0, b)?;
        let baseline = Interval::sum(self.baseline.iter().copied().map(Interval::point))?;
        let mut total = baseline.add(self.shift[0])?.add(self.shift[1])?.mul(width)?;
        for (k, &beta) in self.beta.iter().enumerate() {
            let decay_at_start = exponential_decay(Interval::point(a), beta)?;
            let loss = event_probability(width.scale(beta)?.max(Interval::point(0.0)))?;
            let exposure = decay_at_start.mul(loss)?
                .div_positive(Interval::point(beta))?.clamp(0.0, width.upper)?;
            for row in &self.coefficients {
                total = total.add(row[k].mul(exposure)?)?;
            }
        }
        Ok(total.max(Interval::point(0.0)))
    }
    fn survival(&self, u: f64) -> Result<Interval> {
        if u == 0.0 {
            return Ok(Interval::point(1.0));
        }
        let mean = self.compensator(0.0, u)?;
        let empty = crate::joint::hawkes::batch::empty_probability;
        Interval::new(empty(mean.upper).next_down(), empty(mean.lower).next_up())?.probability()
    }
    /// Enclose the first-arrival mass and first time moment for each source.
    fn first_arrival(&self, a: f64, b: f64, n: usize) -> Result<Integrals> {
        let before = self.survival(a)?;
        let after = self.survival(b)?;
        let occupancy = before.mul(event_probability(self.compensator(a, b)?)?)?.probability()?;
        let survival = Interval::new(after.lower, before.upper)?;
        let mut rates = Vec::with_capacity(n + 2);
        for channel in 0..n {
            rates.push(Interval::new(self.rate(channel, b)?.lower, self.rate(channel, a)?.upper)?);
        }
        rates.extend(self.shift);
        let width = Interval::point(b).sub(Interval::point(a))?;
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

fn extend_fill_tail_caps(
    (first, last): (i64, Option<i64>),
    cell_mass: f64,
    marks: &crate::joint::hawkes::MarkLaw,
    ahead: f64,
    service_upper: f64,
    maximum: usize,
    caps: &mut Vec<f64>,
) -> Result<()> {
    for lots in caps.len()..=maximum {
        let required = ((ahead + lots as f64).next_down() / service_upper)
            .next_down().ceil();
        let cap = if service_upper <= 0.0 || last.is_some_and(|last| required > last as f64) {
            0.0
        } else if required <= first as f64 || !required.is_finite() || required >= i64::MAX as f64
            || cell_mass.next_down() <= 0.0
        {
            1.0
        } else {
            let mass = marks.quantity_interval_mass_below_range(0, required as i64, last)?;
            (mass.next_up() / cell_mass.next_down()).next_up().min(1.0)
        };
        caps.push(cap);
    }
    Ok(())
}

impl Ladder {
    fn quantity_cells(
        &self,
        marks: &crate::joint::hawkes::MarkLaw,
        service_fraction: Interval,
    ) -> Result<Vec<LadderCell>> {
        let boundaries = TRADE_LOT_BOUNDARIES;
        let mut cells = Vec::with_capacity(boundaries.len());
        for (index, &lower) in boundaries.iter().enumerate() {
            let upper = boundaries.get(index + 1).copied();
            let probability =
                marks.quantity_interval_mass_below_range(0, lower, upper.map(|v| v - 1))?;
            if probability <= 0.0 {
                continue;
            }
            let last = upper.map_or(f64::INFINITY, |v| (v - 1) as f64);
            let upper_service = if service_fraction.upper == 0.0 { 0.0 } else { last * service_fraction.upper };
            let mut fills = Vec::new();
            for (order, lots, start) in &self.own {
                let minimum = (lower as f64 * service_fraction.lower - start.upper)
                    .floor()
                    .clamp(0.0, *lots as f64);
                let maximum = (upper_service - start.lower).floor().clamp(minimum, *lots as f64);
                if maximum > 0.0 {
                    fills.push((*order, Interval::new(minimum, maximum)?));
                }
            }
            cells.push(LadderCell {
                probability: Interval::point(probability),
                fills,
                quantity_support: (lower, upper.map(|value| value - 1)),
                service_lots_upper: upper_service.is_finite().then_some(upper_service.floor() as i64),
            });
        }
        Ok(cells)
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
        funding_money: Option<f64>,
    ) -> Result<ValueVector> {
        let money = self.money_per_lot_tick;
        let q0 = Interval::point(self.inventory_lots as f64);
        let mut notional = Interval::point(0.0);
        let mut trade_cash_ticks = Interval::point(0.0);
        let mut inventory_after = q0;
        for fill in fills {
            let order = &orders[fill.order];
            let price = Interval::point(order.price_ticks as f64);
            notional = notional.add(fill.lots.mul(price)?)?;
            let signed = fill.lots.scale(f64::from(order.side))?;
            inventory_after = inventory_after.add(signed)?;
            trade_cash_ticks = trade_cash_ticks.add(signed.mul(
                Interval::point(self.mark_ticks as f64).sub(price)?,
            )?)?;
        }
        let notional_money = notional.scale(money)?;
        let fees = notional_money.scale(self.maker_fee_rate)?;
        let mut profit = inventory_after.mul(mark_change)?.add(trade_cash_ticks)?
            .scale(money)?.sub(fees)?;
        if let Some(funding) = funding_money {
            profit = profit.add(Interval::point(funding))?;
        }
        let exposure_money = q0.scale(money)?;
        let running_risk = exposure_money
            .mul(exposure_money)?
            .mul(self.variance)?
            .mul(elapsed)?;
        let mut resources = vec![Interval::point(0.0); super::reward::RESOURCE_DIMENSIONS.len()];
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
    use crate::joint::hawkes::{MarkBin, MarkLaw};

    #[test]
    fn omitted_memory_encloses_fill_probability_and_can_remove_a_value_advantage() -> Result<()> {
        let mut hazards = Hazards {
            baseline: vec![0.1],
            coefficients: vec![vec![Interval::point(0.0)]],
            beta: vec![1.0],
            shift: [Interval::point(0.0); 2],
        };
        let value = |hazards: &Hazards| -> Result<Interval> {
            let fill = hazards.first_arrival(0.0, 1.0, 1)?.channel(0, 0.0, 1.0).0;
            super::super::reward::conditional_interval_mixture(&[
                (fill, Interval::point(-1.0)),
                (hazards.survival(1.0)?, Interval::point(1.0)),
            ])
        };
        assert!(value(&hazards)?.lower > 0.0);
        hazards.coefficients[0][0] = Interval::new(0.0, 2.0)?;
        let fill = hazards.first_arrival(0.0, 1.0, 1)?.channel(0, 0.0, 1.0).0;
        let score = value(&hazards)?;
        for coefficient in [0.0, 1.0, 2.0] {
            let survival = (-0.1 - coefficient * (1.0 - (-1.0_f64).exp())).exp();
            assert!(hazards.survival(1.0)?.contains(survival));
            assert!(fill.contains(1.0 - survival));
            assert!(score.contains(2.0 * survival - 1.0));
        }
        assert!(score.lower < 0.0 && score.upper > 0.0);
        Ok(())
    }

    #[test]
    fn paired_quantity_cells_have_identical_public_mass() -> Result<()> {
        let law = MarkLaw {
            bins: vec![MarkBin {
                lower: 1,
                upper: 8,
                offset: 0,
                probability: 1.0,
            }],
            tail_start: 9,
            tail_probability: 0.0,
            tail_success: 0.5,
            tail_offset: 0,
        };
        let keep = Ladder {
            own: vec![],
        };
        let post = Ladder {
            own: vec![(0, 2, Interval::point(0.0)), (1, 2, Interval::point(2.0))],
        };
        let service = Interval::point(1.0);
        let keep_cells = keep.quantity_cells(&law, service)?;
        let post_cells = post.quantity_cells(&law, service)?;
        assert_eq!(keep_cells.len(), post_cells.len());
        let mut mass = 0.0;
        let mut second_moment = 0.0;
        for (keep, post) in keep_cells.iter().zip(&post_cells) {
            assert_eq!(keep.probability, post.probability);
            assert_eq!(keep.quantity_support, post.quantity_support);
            assert!(keep.fills.is_empty());
            mass += post.probability.lower;
            let mut fill = 0.0;
            for (_, lots) in &post.fills {
                assert_eq!(lots.lower, lots.upper);
                fill += lots.lower;
            }
            second_moment += post.probability.lower * fill * fill;
        }
        assert_eq!(mass, 1.0);
        assert_eq!(second_moment, 94.0 / 8.0);
        Ok(())
    }

    #[test]
    fn successor_projection_preserves_same_price_total() -> Result<()> {
        let orders = [99, 99].map(|price_ticks| KernelOrder {
            key: OrderKey { id: 1, generation: 0 },
            side: 1,
            price_ticks,
            remaining_lots: 2,
            ahead_lots: Interval::point(0.0),
        });
        let row = StepRow {
            event: EventTag::AggregateTrade { aggressor: -1 },
            probability: Interval::point(1.0),
            elapsed_seconds: Interval::point(0.1),
            time_support_seconds: Interval::point(0.1),
            reward: ValueVector::zero(),
            execution: None,
            exact_execution: false,
            trade_channel_mass: Some((0, 1.0)),
            service_lots_upper: None,
            fills: vec![
                Fill {
                    order: 0,
                    lots: Interval::new(0.0, 2.0)?,
                },
                Fill {
                    order: 1,
                    lots: Interval::new(0.0, 2.0)?,
                },
            ],
            mark_change_ticks: Interval::point(0.0),
            trade_lot_support: Some((1, None)),
            bid_after_ticks: 99,
            ask_after_ticks: 101,
        };
        assert_eq!(row.signed_fill_bounds(&orders)?, (0, 4));
        Ok(())
    }
}
