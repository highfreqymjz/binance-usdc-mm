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
use super::interval::Interval;
use super::market::Touch;
use super::model::{ExecutionLaw, MarketLaw};
use super::reward::{CAPITAL_SECONDS, REQUESTS, ValueVector};
use crate::Result;
use serde::{Deserialize, Serialize};

/// An own order as the kernel sees it under the evaluated action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelOrder {
    pub order_id: Option<u64>,
    /// +1 bid, −1 ask.
    pub side: i8,
    pub price_ticks: i64,
    pub remaining_lots: i64,
    /// External lots ahead at its price.
    pub ahead_lots: Interval,
    /// Seconds from the cut until the order rests at the venue: 0 for a
    /// resting order, the activation latency for one the action posts.
    pub active_after_seconds: f64,
    pub inactive_from_seconds: Option<f64>,
}

impl KernelOrder {
    pub fn active_at(&self, seconds: f64) -> bool {
        self.remaining_lots > 0
            && self.active_after_seconds <= seconds
            && self.inactive_from_seconds.is_none_or(|end| seconds < end)
    }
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
    pub law: &'a MarketLaw,
    pub execution: &'a ExecutionLaw,
    /// Hawkes memory coordinates at the cut, h[channel][basis].
    pub memory_h: &'a [Vec<f64>],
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Mark change over the step, ticks.
    pub mark_change_ticks: Interval,

    /// Inclusive lot bounds, with an open upper tail represented by None.
    pub trade_lot_support: Option<(i64, Option<i64>)>,
    /// External touch after the step, ticks.
    pub bid_after_ticks: i64,
    pub ask_after_ticks: i64,
}

impl StepRow {
    pub fn successor_rates(&self, input: &KernelInput<'_>) -> Result<Vec<Interval>> {
        let p = &input.law.parameters;
        let time = self.time_support_seconds;
        let trade = match (&self.event, self.trade_lot_support) {
            (EventTag::AggregateTrade { aggressor }, Some((first, last))) => {
                let channel = input.law.channel_for_aggressor(*aggressor)?;
                let mark = &p.channels[channel];
                let lo = mark.excitation_strength(first)?;
                let hi = last.map(|lots| mark.excitation_strength(lots)).transpose()?.unwrap_or(1.0);
                Some((channel, Interval::new(lo.next_down().max(0.0), hi.next_up().min(1.0))?))
            }
            _ => None,
        };
        let mut memory = Vec::with_capacity(input.memory_h.len());
        for (channel, row) in input.memory_h.iter().enumerate() {
            let mut coordinates = Vec::with_capacity(p.beta.len());
            for (&value, &beta) in row.iter().zip(&p.beta) {
                let mut coordinate = time.scale(-beta)?.exp()?.scale(value)?;
                if let Some((traded, gain)) = trade
                    && traded == channel
                {
                    coordinate = coordinate.add(gain.scale(beta)?)?;
                }
                coordinates.push(coordinate);
            }
            memory.push(coordinates);
        }
        let mut result = Vec::with_capacity(p.channels.len());
        for (baseline, excitation) in p.baseline(input.features)?.into_iter().zip(&p.excitation) {
            let mut rate = Interval::point(baseline);
            for (weights, coordinates) in excitation.iter().zip(&memory) {
                for (&weight, coordinate) in weights.iter().zip(coordinates) {
                    rate = rate.add(coordinate.scale(weight)?)?;
                }
            }
            result.push(rate);
        }
        Ok(result)
    }

    /// Enumerate reachable inventory and order states without assigning
    /// probabilities to unidentifiable queue positions within a mark cell.
    pub fn successors(
        &self,
        inventory: i64,
        orders: &[KernelOrder],
    ) -> Result<Vec<(i64, Vec<KernelOrder>)>> {
        let mut states = if matches!(self.event, EventTag::AggregateTrade { .. }) {
            // The released quantity law has no conditional trade price. Include
            // an unmatched price and each reachable own price as alternatives.
            let mut states = vec![(inventory, orders.to_vec())];
            for fills in self.fills.chunk_by(|a, b| {
                orders[a.order].price_ticks == orders[b.order].price_ticks
            }) {
                states.extend(
                    Self::fifo_successors(inventory, orders, fills)?
                        .into_iter()
                        .filter(|(position, _)| *position != inventory),
                );
                if states.len() > 128 {
                    return Err("joint fill support exceeds the local state budget".into());
                }
            }
            states
        } else {
            vec![(inventory, orders.to_vec())]
        };
        for (_, orders) in &mut states {
            orders.retain(|order| order.active_at(self.time_support_seconds.lower));
        }
        Ok(states)
    }

    fn fifo_successors(
        inventory: i64,
        orders: &[KernelOrder],
        fills: &[Fill],
    ) -> Result<Vec<(i64, Vec<KernelOrder>)>> {
        const MAX_OUTCOMES: usize = 128;
        let mut states = vec![(inventory, orders.to_vec())];
        let mut previous_order = None;
        for fill in fills {
            let low = fill.lots.lower.floor() as i64;
            let high = fill.lots.upper.ceil() as i64;
            let count = high.saturating_sub(low).saturating_add(1);
            if count as usize > MAX_OUTCOMES / states.len() {
                return Err("joint fill support exceeds the local state budget".into());
            }
            let mut next = Vec::with_capacity(states.len() * count as usize);
            for (inventory, orders) in &states {
                let available = if previous_order
                    .is_some_and(|index: usize| orders[index].remaining_lots > 0)
                {
                    0
                } else {
                    high
                };
                for lots in low..=available {
                    let mut orders = orders.clone();
                    let order = &mut orders[fill.order];
                    order.remaining_lots -= lots;
                    let after = inventory
                        .checked_add(lots * i64::from(order.side))
                        .ok_or("successor inventory overflow")?;
                    next.push((after, orders));
                }
            }
            if next.is_empty() {
                return Err("fill support is inconsistent with shared FIFO service".into());
            }
            states = next;
            previous_order = Some(fill.order);
        }
        Ok(states)
    }
}

pub(super) fn paired_reward_delta(
    keep: &StepRow,
    keep_input: &KernelInput<'_>,
    action: &StepRow,
    action_input: &KernelInput<'_>,
) -> Result<ValueVector> {
    let same_active_orders = keep_input
        .orders
        .iter()
        .filter(|order| order.active_at(keep.time_support_seconds.lower))
        .map(|order| {
            (
                order.side,
                order.price_ticks,
                order.remaining_lots,
                order.ahead_lots,
            )
        })
        .eq(action_input
            .orders
            .iter()
            .filter(|order| order.active_at(action.time_support_seconds.lower))
            .map(|order| {
                (
                    order.side,
                    order.price_ticks,
                    order.remaining_lots,
                    order.ahead_lots,
                )
            }));
    if same_active_orders {
        let mut delta = ValueVector::zero();
        delta.resources[REQUESTS] = Interval::point(action_input.requests - keep_input.requests);
        return Ok(delta);
    }
    action.reward.sub(&keep.reward)
}

/// Evaluate the step rows. The rows enclose the whole probability law: their
/// probabilities sum to an interval containing 1.
pub fn evaluate(input: &KernelInput<'_>) -> Result<Vec<StepRow>> {
    Evaluator::new(input)?.evaluate(input)
}

/// The hazards of one market state, with the first-arrival integrals of
/// each segment partition memoized: the Learner evaluates many actions and
/// own-order configurations on the same market representative.
pub struct Evaluator {
    hazards: Hazards,
    channels: usize,
    cache: std::collections::HashMap<Vec<u64>, Integrals>,
}
impl Evaluator {
    pub fn new(input: &KernelInput<'_>) -> Result<Self> {
        input.validate()?;
        let p = &input.law.parameters;
        let n = p.channels.len();
        let baseline = p.baseline(input.features)?;
        // λ_i(u) = b_i + Σ_k c_ik e^{−β_k u}.
        let mut coefficients = vec![vec![0.0; p.beta.len()]; n];
        for (i, row) in p.excitation.iter().enumerate() {
            for (j, a) in row.iter().enumerate() {
                for (k, v) in a.iter().enumerate() {
                    coefficients[i][k] += v * input.memory_h[j][k];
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
            cache: std::collections::HashMap::new(),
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
            && {
                let mut coefficients = vec![vec![0.0; p.beta.len()]; self.channels];
                for (i, row) in p.excitation.iter().enumerate() {
                    for (j, a) in row.iter().enumerate() {
                        for (k, v) in a.iter().enumerate() {
                            coefficients[i][k] += v * input.memory_h[j][k];
                        }
                    }
                }
                coefficients == self.hazards.coefficients
            }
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
    pub fn evaluate(&mut self, input: &KernelInput<'_>) -> Result<Vec<StepRow>> {
        self.evaluate_on(input, &[], false)
    }

    /// Evaluate command outcomes on identical first-arrival and quantity cells.
    pub fn evaluate_alternatives(
        &mut self,
        inputs: &[KernelInput<'_>],
        paired: bool,
    ) -> Result<Vec<Vec<StepRow>>> {
        let peers: Vec<_> = inputs.iter().collect();
        inputs.iter().map(|input| self.evaluate_on(input, &peers, paired)).collect()
    }

    fn evaluate_on(
        &mut self,
        input: &KernelInput<'_>,
        peers: &[&KernelInput<'_>],
        paired: bool,
    ) -> Result<Vec<StepRow>> {
        input.validate()?;
        if !self.matches(input) {
            return Err("kernel input does not share the evaluator's market state".into());
        }
        let p = &input.law.parameters;
        let n = self.channels;
        let horizon = input.horizon_seconds;
        // Segments of the horizon between order activations.
        let mut breaks: Vec<f64> = input
            .orders
            .iter()
            .chain(peers.iter().flat_map(|other| &other.orders))
            .flat_map(|o| [Some(o.active_after_seconds), o.inactive_from_seconds])
            .flatten()
            .filter(|l| *l > 0.0 && *l < horizon)
            .collect();
        breaks.extend((1..8).map(|i| horizon * f64::from(i) / 8.0));
        breaks.push(0.0);
        breaks.push(horizon);
        breaks.sort_by(|a, b| a.partial_cmp(b).expect("finite breakpoints"));
        breaks.dedup();

        let mut rows = Vec::new();
        let money = input.money_per_lot_tick;
        let q0 = input.inventory_lots;
        let reward_base = RewardContext {
            inventory_lots: q0,
            mark_ticks: input.touch.mark_ticks,
            money_per_lot_tick: money,
            maker_fee_rate: input.maker_fee_rate,
            variance: input.mark_variance_ticks2_per_second,
            capital_money: input.capital_money,
            requests: input.requests,
        };
        for segment in breaks.windows(2) {
            let (a, b) = (segment[0], segment[1]);
            if b <= a {
                continue;
            }
            let integrals = self.integrals(a, b)?;
            let active: Vec<usize> = input
                .orders
                .iter()
                .enumerate()
                .filter(|(_, order)| order.active_at(a))
                .map(|(i, _)| i)
                .collect();
            // Same-price aggregate notifications on each channel.
            for channel in 0..n {
                let aggressor = input.law.aggressor_of_channel(channel)?;
                let passive: i8 = -aggressor;
                let (probability, elapsed) = integrals.channel(channel, a, b);
                if probability.upper <= 0.0 {
                    continue;
                }
                let ladder = Ladder::build(input, passive, &active)?;
                let marks = &p.channels[channel].marks;
                let mut other_ladders = Vec::with_capacity(peers.len());
                for other in peers {
                    let other_active = other
                        .orders
                        .iter()
                        .enumerate()
                        .filter_map(|(index, order)| order.active_at(a).then_some(index))
                        .collect::<Vec<_>>();
                    other_ladders.push(Ladder::build(other, passive, &other_active)?);
                }
                let cells = ladder.quantity_cells(
                    &other_ladders,
                    marks,
                    input.execution.service_fraction,
                )?;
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
                    // The quantity mark updates the trade memory. The touch
                    // changes when its own notification arrives.
                    let mark_change = Interval::point(0.0);
                    let mut reward = reward_base.row(
                        &input.orders,
                        &[],
                        mark_change,
                        elapsed,
                        None,
                        paired,
                    )?;
                    for at_price in fills.chunk_by(|a, b| {
                        input.orders[a.order].price_ticks == input.orders[b.order].price_ticks
                    }) {
                        let conditional = reward_base.row(
                            &input.orders,
                            at_price,
                            mark_change,
                            elapsed,
                            None,
                            paired,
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
                        paired,
                    )?;
                    rows.push(StepRow {
                        event: EventTag::TouchShift { side, up },
                        probability: row_probability,
                        elapsed_seconds: elapsed,
                        time_support_seconds: Interval::new(a, b)?,
                        reward,
                        fills: Vec::new(),
                        mark_change_ticks: mark_change,
                        trade_lot_support: None,
                        bid_after_ticks: bid_after,
                        ask_after_ticks: ask_after,
                    });
                }
            }
        }
        // Nothing by the horizon.
        let survival = self.hazards.survival(horizon, n)?;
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
            paired,
        )?;
        rows.push(StepRow {
            event: EventTag::Horizon,
            probability: survival,
            elapsed_seconds: elapsed,
            time_support_seconds: elapsed,
            reward,
            fills: Vec::new(),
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
        self.mark_variance_ticks2_per_second.validate()?;
        if self.mark_variance_ticks2_per_second.lower < 0.0 {
            return Err("negative mark variance".into());
        }
        for order in &self.orders {
            order.ahead_lots.validate()?;
            if ![-1, 1].contains(&order.side)
                || order.price_ticks <= 0
                || order.remaining_lots < 0
                || order.ahead_lots.lower < 0.0
                || !order.active_after_seconds.is_finite()
                || order.active_after_seconds < 0.0
                || order
                    .inactive_from_seconds
                    .is_some_and(|end| !end.is_finite() || end < order.active_after_seconds)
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
    coefficients: Vec<Vec<f64>>,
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
    let elapsed = if probability.lower > 0.0 {
        let lower = (moment.lower / probability.upper).clamp(a, b);
        let upper = (moment.upper / probability.lower).clamp(a, b);
        Interval {
            lower: lower.min(upper),
            upper: lower.max(upper),
        }
    } else {
        Interval { lower: a, upper: b }
    };
    (probability, elapsed)
}

impl Hazards {
    fn rate(&self, channel: usize, u: f64) -> f64 {
        let mut rate = self.baseline[channel];
        for (k, c) in self.coefficients[channel].iter().enumerate() {
            rate += c * (-self.beta[k] * u).exp();
        }
        rate
    }
    /// Integrated public intensity over [0, u].
    fn compensator(&self, u: f64, n: usize) -> f64 {
        let mut total = 0.0;
        for channel in 0..n {
            total += self.baseline[channel] * u;
            for (k, c) in self.coefficients[channel].iter().enumerate() {
                total += c * (1.0 - (-self.beta[k] * u).exp()) / self.beta[k];
            }
        }
        total
    }
    fn survival_at(&self, u: f64, n: usize, shift_total: f64) -> f64 {
        (-(self.compensator(u, n) + shift_total * u)).exp()
    }
    fn survival(&self, u: f64, n: usize) -> Result<Interval> {
        let lo = self.survival_at(u, n, self.shift[0].upper + self.shift[1].upper);
        let hi = self.survival_at(u, n, self.shift[0].lower + self.shift[1].lower);
        Interval::new(lo.min(hi), lo.max(hi))?.probability()
    }
    /// ∫_a^b f(u) S(u) du and ∫_a^b u f(u) S(u) du for every source, as
    /// using monotone endpoint envelopes on each time segment.
    fn first_arrival(&self, a: f64, b: f64, n: usize) -> Result<Integrals> {
        let lower_shift = self.shift[0].lower + self.shift[1].lower;
        let upper_shift = self.shift[0].upper + self.shift[1].upper;
        let mut values = Vec::with_capacity(n + 2);
        let width = b - a;
        for source in 0..n + 2 {
            let (rate_lo, rate_hi) = if source < n {
                (self.rate(source, b), self.rate(source, a))
            } else {
                let rate = self.shift[source - n];
                (rate.lower, rate.upper)
            };
            let density_lo = rate_lo * self.survival_at(b, n, upper_shift);
            let density_hi = rate_hi * self.survival_at(a, n, lower_shift);
            let mass = Interval::new(
                (width * density_lo).next_down().max(0.0),
                (width * density_hi).next_up(),
            )?;
            values.push((mass, mass.mul(Interval::new(a, b)?)?));
        }
        Ok(Integrals {
            channels: values[..n].to_vec(),
            shifts: [values[n], values[n + 1]],
        })
    }
}

/// FIFO blocks at each possible aggregate trade price.
struct Ladder {
    /// Own orders in consumption order: (order index, remaining lots, start of
    /// its block in cumulative lots).
    own: Vec<(usize, i64, Interval)>,
}
struct LadderCell {
    probability: Interval,
    fills: Vec<(usize, Interval)>,
    quantity_support: (i64, Option<i64>),
}
impl Ladder {
    fn quantity_cells(
        &self,
        others: &[Self],
        marks: &crate::joint::hawkes::MarkLaw,
        service_fraction: Interval,
    ) -> Result<Vec<LadderCell>> {
        let mut boundaries = vec![1];
        for (_, lots, start) in self.own.iter().chain(others.iter().flat_map(|ladder| &ladder.own)) {
            for (ahead, fraction) in [
                (start.lower, service_fraction.upper),
                (start.upper, service_fraction.lower),
            ] {
                if !ahead.is_finite() || fraction == 0.0 {
                    continue;
                }
                let quantity = |fill| ((ahead + fill as f64) / fraction).ceil().max(1.0) as i64;
                boundaries.push(quantity(1));
                boundaries.push(quantity(*lots));
                if *lots <= 32 {
                    boundaries.extend((2..*lots).map(quantity));
                }
            }
        }
        boundaries.sort_unstable();
        boundaries.dedup();
        let mut cells = Vec::with_capacity(boundaries.len());
        for (index, &lower) in boundaries.iter().enumerate() {
            let upper = boundaries.get(index + 1).copied();
            let probability =
                marks.quantity_interval_mass_below_range(0, lower, upper.map(|v| v - 1))?;
            if probability <= 0.0 {
                continue;
            }
            let last = upper.map_or(f64::INFINITY, |v| (v - 1) as f64);
            let mut fills = Vec::new();
            for (order, lots, start) in &self.own {
                let minimum = (lower as f64 * service_fraction.lower - start.upper)
                    .floor()
                    .clamp(0.0, *lots as f64);
                let upper_service = if service_fraction.upper == 0.0 { 0.0 } else { last * service_fraction.upper };
                let maximum = (upper_service - start.lower).floor().clamp(minimum, *lots as f64);
                if maximum > 0.0 {
                    fills.push((*order, Interval::new(minimum, maximum)?));
                }
            }
            cells.push(LadderCell {
                probability: Interval::point(probability),
                fills,
                quantity_support: (lower, upper.map(|value| value - 1)),
            });
        }
        Ok(cells)
    }

    fn build(input: &KernelInput<'_>, passive: i8, active: &[usize]) -> Result<Self> {
        let mut orders: Vec<_> = active.iter().copied()
            .filter(|index| input.orders[*index].side == passive)
            .collect();
        orders.sort_by_key(|index| input.orders[*index].price_ticks);
        let mut own = Vec::with_capacity(orders.len());
        let mut previous_price = None;
        let mut consumed = Interval::point(0.0);
        for index in orders {
            let order = &input.orders[index];
            if previous_price != Some(order.price_ticks) {
                previous_price = Some(order.price_ticks);
                consumed = Interval::point(0.0);
            }
            let start = consumed.max(order.ahead_lots);
            own.push((index, order.remaining_lots, start));
            consumed = start.add(Interval::point(order.remaining_lots as f64))?;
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
    fn row(
        &self,
        orders: &[KernelOrder],
        fills: &[Fill],
        mark_change: Interval,
        elapsed: Interval,
        funding_money: Option<f64>,
        execution_only: bool,
    ) -> Result<ValueVector> {
        let money = self.money_per_lot_tick;
        let q0 = Interval::point(if execution_only {
            0.0
        } else {
            self.inventory_lots as f64
        });
        let mark_after = Interval::point(self.mark_ticks as f64).add(mark_change)?;
        let mut notional = Interval::point(0.0);
        let mut edge = Interval::point(0.0);
        for fill in fills {
            let order = &orders[fill.order];
            let price = Interval::point(order.price_ticks as f64);
            notional = notional.add(fill.lots.mul(price)?)?;
            let signed = fill.lots.scale(f64::from(order.side))?;
            edge = edge.add(signed.mul(mark_after.sub(price)?)?)?;
        }
        let notional_money = notional.scale(money)?;
        let fees = notional_money.scale(self.maker_fee_rate)?;
        let mut profit = q0.mul(mark_change)?.add(edge)?.scale(money)?.sub(fees)?;
        if let Some(funding) = funding_money.filter(|_| !execution_only) {
            profit = profit.add(Interval::point(funding))?;
        }
        let exposure_money = q0.scale(money)?;
        let running_risk = exposure_money
            .mul(exposure_money)?
            .mul(self.variance)?
            .mul(elapsed)?;
        let mut resources = vec![Interval::point(0.0); super::reward::RESOURCE_DIMENSIONS.len()];
        resources[REQUESTS] = Interval::point(self.requests);
        if !execution_only {
            resources[CAPITAL_SECONDS] = elapsed.scale(self.capital_money)?;
        }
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
        let keep_cells = keep.quantity_cells(std::slice::from_ref(&post), &law, service)?;
        let post_cells = post.quantity_cells(std::slice::from_ref(&keep), &law, service)?;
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
    fn successors_exclude_later_fills_until_earlier_order_is_full() -> Result<()> {
        let orders = [99, 99].map(|price_ticks| KernelOrder {
            order_id: None,
            side: 1,
            price_ticks,
            remaining_lots: 2,
            ahead_lots: Interval::point(0.0),
            active_after_seconds: 0.0,
            inactive_from_seconds: None,
        });
        let row = StepRow {
            event: EventTag::AggregateTrade { aggressor: -1 },
            probability: Interval::point(1.0),
            elapsed_seconds: Interval::point(0.1),
            time_support_seconds: Interval::point(0.1),
            reward: ValueVector::zero(),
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
        let mut positions = row
            .successors(0, &orders)?
            .into_iter()
            .map(|(inventory, _)| inventory)
            .collect::<Vec<_>>();
        positions.sort_unstable();
        positions.dedup();
        assert_eq!(positions, vec![0, 1, 2, 3, 4]);
        Ok(())
    }
}
