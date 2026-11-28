//! `LocalKernel::evaluate` (final design §6, §8.1, §14.2): the transition
//! rows of one random step from the current cut under one legal action.
//!
//! The step ends at the first of: a public aggregate trade on either side
//! (the marked QR-Hawkes channels, with the analytic memory decaying over
//! the step), a change of the external touch without a trade (the
//! identified touch-shift hazards), or the review horizon. Each row carries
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
use crate::joint::hawkes::Parameters;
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
}

/// A funding settlement inside the step horizon: the step is cut there.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingTerm {
    /// The settlement rate as a fraction of mark notional; positive is paid
    /// by longs.
    pub rate: f64,
}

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
    /// An aggregate trade with the given aggressor; `levels` external
    /// price levels of the passive side were exhausted (0, 1 or 2 = two or
    /// more, beyond the displayed coverage).
    Sweep { aggressor: i8, levels: u8 },
    /// The external touch of `side` changed without a trade: improved
    /// (`up`, a better-priced arrival) or receded (a cancellation).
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
    pub reward: ValueVector,
    pub fills: Vec<Fill>,
    /// Mark change over the step, ticks.
    pub mark_change_ticks: Interval,
    pub inventory_after_lots: i64,
    pub memory_after: Vec<Vec<f64>>,
    /// External touch after the step, ticks.
    pub bid_after_ticks: i64,
    pub ask_after_ticks: i64,
    /// Lots of the triggering aggregate trade, conditional mean (sweeps).
    pub trade_lots: Option<f64>,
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
            && p.baseline(input.features).is_ok_and(|b| b == self.hazards.baseline)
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
        .map(|o| o.active_after_seconds)
        .filter(|l| *l > 0.0 && *l < horizon)
        .collect();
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
            .filter(|(_, o)| o.active_after_seconds <= a && o.remaining_lots > 0)
            .map(|(i, _)| i)
            .collect();
        // Sweeps on each channel.
        for channel in 0..n {
            let aggressor = input.law.aggressor_of_channel(channel)?;
            let passive: i8 = -aggressor;
            let (probability, elapsed) = integrals.channel(channel, a, b);
            if probability.upper <= 0.0 {
                continue;
            }
            let ladder = Ladder::build(input, passive, &active)?;
            let mut cells = ladder.cells(&p.channels[channel].marks)?;
            tilt_fill_cells(&mut cells, input.execution.fill_log_correction)?;
            for cell in cells {
                let row_probability = probability.mul(cell.probability)?.probability()?;
                if row_probability.upper <= 0.0 {
                    continue;
                }
                let fills: Vec<Fill> = cell
                    .fills
                    .iter()
                    .map(|(order, lots)| Fill { order: *order, lots: *lots })
                    .collect();
                let mark_change = sweep_mark_change(aggressor, cell.levels, &input.touch);
                let (bid_after, ask_after) = touch_after_sweep(&input.touch, aggressor, cell.levels);
                let memory_after = memory_after(
                    p,
                    input.memory_h,
                    elapsed.midpoint(),
                    Some((channel, cell.mean_lots)),
                )?;
                let reward = reward_base.row(&input.orders, &fills, mark_change, elapsed, None)?;
                let inventory_after = reward_base.inventory_after(&input.orders, &fills);
                rows.push(StepRow {
                    event: EventTag::Sweep {
                        aggressor,
                        levels: cell.levels,
                    },
                    probability: row_probability,
                    elapsed_seconds: elapsed,
                    reward,
                    fills,
                    mark_change_ticks: mark_change,
                    inventory_after_lots: inventory_after,
                    memory_after,
                    bid_after_ticks: bid_after,
                    ask_after_ticks: ask_after,
                    trade_lots: Some(cell.mean_lots),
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
                let memory_after = memory_after(p, input.memory_h, elapsed.midpoint(), None)?;
                let reward = reward_base.row(&input.orders, &[], mark_change, elapsed, None)?;
                rows.push(StepRow {
                    event: EventTag::TouchShift { side, up },
                    probability: row_probability,
                    elapsed_seconds: elapsed,
                    reward,
                    fills: Vec::new(),
                    mark_change_ticks: mark_change,
                    inventory_after_lots: q0,
                    memory_after,
                    bid_after_ticks: bid_after,
                    ask_after_ticks: ask_after,
                    trade_lots: None,
                });
            }
        }
    }
    // Nothing by the horizon.
    let survival = self.hazards.survival(horizon, n)?;
    let elapsed = Interval::point(horizon);
    let funding = input.funding_at_horizon.map(|term| {
        -(q0 as f64) * input.touch.mark_ticks as f64 * money * term.rate
    });
    let reward = reward_base.row(&input.orders, &[], Interval::point(0.0), elapsed, funding)?;
    rows.push(StepRow {
        event: EventTag::Horizon,
        probability: survival,
        elapsed_seconds: elapsed,
        reward,
        fills: Vec::new(),
        mark_change_ticks: Interval::point(0.0),
        inventory_after_lots: q0,
        memory_after: memory_after(p, input.memory_h, horizon, None)?,
        bid_after_ticks: input.touch.bid_ticks,
        ask_after_ticks: input.touch.ask_ticks,
        trade_lots: None,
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
    /// enclosures over the shift-rate scenarios and the quadrature error.
    fn first_arrival(&self, a: f64, b: f64, n: usize) -> Result<Integrals> {
        let scenarios = [
            [self.shift[0].lower, self.shift[1].lower],
            [self.shift[0].upper, self.shift[1].upper],
        ];
        let sources = n + 2;
        let mut result: Vec<Option<(Interval, Interval)>> = vec![None; sources];
        for shift in scenarios {
            let shift_total = shift[0] + shift[1];
            for source in 0..sources {
                let integrand = |u: f64| -> (f64, f64) {
                    let rate = if source < n {
                        self.rate(source, u)
                    } else {
                        shift[source - n]
                    };
                    let value = rate * self.survival_at(u, n, shift_total);
                    (value, u * value)
                };
                let fine = gauss_legendre_pair(a, b, 24, integrand);
                let coarse = gauss_legendre_pair(a, b, 12, integrand);
                let error = ((fine.0 - coarse.0).abs(), (fine.1 - coarse.1).abs());
                let mass = Interval::new(fine.0 - error.0, fine.0 + error.0)?;
                let moment = Interval::new(fine.1 - error.1, fine.1 + error.1)?;
                result[source] = Some(match result[source] {
                    None => (mass, moment),
                    Some((m, t)) => (m.hull(mass), t.hull(moment)),
                });
            }
        }
        let mut channels = Vec::with_capacity(n);
        for source in 0..n {
            channels.push(result[source].expect("evaluated"));
        }
        Ok(Integrals {
            channels,
            shifts: [result[n].expect("evaluated"), result[n + 1].expect("evaluated")],
        })
    }
}

/// Gauss–Legendre quadrature of a pair of integrands over [a, b].
fn gauss_legendre_pair(a: f64, b: f64, nodes: usize, f: impl Fn(f64) -> (f64, f64)) -> (f64, f64) {
    let half = 0.5 * (b - a);
    let mid = 0.5 * (a + b);
    let mut sum = (0.0, 0.0);
    for (x, w) in gauss_legendre(nodes) {
        let (v0, v1) = f(mid + half * x);
        sum.0 += w * v0;
        sum.1 += w * v1;
    }
    (sum.0 * half, sum.1 * half)
}

/// Nodes and weights of the n-point Gauss–Legendre rule on [−1, 1], by
/// Newton iteration on P_n with the asymptotic initial guess.
fn gauss_legendre(n: usize) -> Vec<(f64, f64)> {
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::BTreeMap<usize, Vec<(f64, f64)>>> =
            const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
    }
    CACHE.with_borrow_mut(|cache| {
        cache
            .entry(n)
            .or_insert_with(|| {
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let mut x = (std::f64::consts::PI * (i as f64 + 0.75) / (n as f64 + 0.5)).cos();
                    let mut derivative = 1.0;
                    for _ in 0..100 {
                        let (mut p0, mut p1) = (1.0, x);
                        for k in 2..=n {
                            let p2 = ((2 * k - 1) as f64 * x * p1 - (k - 1) as f64 * p0) / k as f64;
                            p0 = p1;
                            p1 = p2;
                        }
                        derivative = n as f64 * (x * p1 - p0) / (x * x - 1.0);
                        let step = p1 / derivative;
                        x -= step;
                        if step.abs() < 1e-15 {
                            break;
                        }
                    }
                    let weight = 2.0 / ((1.0 - x * x) * derivative * derivative);
                    out.push((x, weight));
                }
                out
            })
            .clone()
    })
}

/// The memory after decaying `elapsed` seconds and, for a sweep, exciting
/// `channel` by a trade of the conditional mean quantity.
fn memory_after(
    p: &Parameters,
    h: &[Vec<f64>],
    elapsed: f64,
    excite: Option<(usize, f64)>,
) -> Result<Vec<Vec<f64>>> {
    let mut after: Vec<Vec<f64>> = h
        .iter()
        .map(|row| {
            row.iter()
                .zip(&p.beta)
                .map(|(v, beta)| v * (-beta * elapsed.max(0.0)).exp())
                .collect()
        })
        .collect();
    if let Some((channel, lots)) = excite {
        let quantity = lots.round().max(1.0) as i64;
        let gain = p.channels[channel].excitation_strength(quantity)?;
        for (slot, beta) in after[channel].iter_mut().zip(&p.beta) {
            *slot += beta * gain;
        }
    }
    Ok(after)
}

fn sweep_mark_change(aggressor: i8, levels: u8, touch: &Touch) -> Interval {
    if levels == 0 {
        return Interval::point(0.0);
    }
    // The passive side's touch recedes: one level moves the mid by half the
    // gap; a sweep beyond the displayed coverage at least that much and at
    // most a full gap more (the undisplayed depth beyond is unknown).
    let side_index = if aggressor > 0 { 1 } else { 0 };
    let gap = touch.next_gap_ticks[side_index] as f64;
    let (lower, upper) = if levels == 1 {
        (0.5 * gap, 0.5 * gap)
    } else {
        (0.5 * gap, 1.5 * gap)
    };
    let sign = f64::from(aggressor);
    Interval {
        lower: (sign * lower).min(sign * upper),
        upper: (sign * lower).max(sign * upper),
    }
}

fn touch_after_sweep(touch: &Touch, aggressor: i8, levels: u8) -> (i64, i64) {
    if levels == 0 {
        return (touch.bid_ticks, touch.ask_ticks);
    }
    let moved = touch.next_gap_ticks[if aggressor > 0 { 1 } else { 0 }] * i64::from(levels);
    if aggressor > 0 {
        (touch.bid_ticks, touch.ask_ticks + moved)
    } else {
        (touch.bid_ticks - moved, touch.ask_ticks)
    }
}

/// Everything a sweep of the passive side consumes, in FIFO order: the
/// external quantity ahead of each own order, the own orders themselves,
/// the external quantity behind them at each displayed level.
struct Ladder {
    /// Own orders in consumption order: (order index, remaining lots, start of
    /// its block in cumulative lots).
    own: Vec<(usize, i64, Interval)>,
    /// Cumulative lots at which the first and second displayed external
    /// levels of the passive side are exhausted.
    exhaust: [Interval; 2],
}
struct LadderCell {
    probability: Interval,
    fills: Vec<(usize, Interval)>,
    levels: u8,
    mean_lots: f64,
}
impl Ladder {
    fn build(input: &KernelInput<'_>, passive: i8, active: &[usize]) -> Result<Self> {
        let touch = &input.touch;
        let side_index = if passive > 0 { 0 } else { 1 };
        let touch_price = if passive > 0 { touch.bid_ticks } else { touch.ask_ticks };
        let gap = touch.next_gap_ticks[side_index];
        let next_price = if passive > 0 { touch_price - gap } else { touch_price + gap };
        let depth = [touch.depth_lots[side_index], touch.next_depth_lots[side_index]];
        // Own orders on the passive side by price priority, then given order.
        let mut orders: Vec<usize> = active
            .iter()
            .copied()
            .filter(|i| input.orders[*i].side == passive)
            .collect();
        orders.sort_by_key(|i| {
            let o = &input.orders[*i];
            if passive > 0 { -o.price_ticks } else { o.price_ticks }
        });
        let mut own = Vec::new();
        let mut cumulative = Interval::point(0.0);
        let mut exhaust = [Interval::point(0.0); 2];
        // Own orders priced better than the external touch are consumed first.
        let better = |price: i64| (passive > 0 && price > touch_price) || (passive < 0 && price < touch_price);
        for &i in orders.iter().filter(|i| better(input.orders[**i].price_ticks)) {
            let o = &input.orders[i];
            let start = cumulative.max(o.ahead_lots);
            own.push((i, o.remaining_lots, start));
            cumulative = start.add(Interval::point(o.remaining_lots as f64))?;
        }
        let level_start = cumulative;
        for (level, price) in [(0usize, touch_price), (1usize, next_price)] {
            let base = if level == 0 { level_start } else { exhaust[0] };
            let mut consumed = base;
            let mut own_lots = 0i64;
            for &i in orders.iter().filter(|i| input.orders[**i].price_ticks == price) {
                let o = &input.orders[i];
                // The external quantity ahead is at most the displayed depth.
                let ahead = o.ahead_lots.clamp(0.0, depth[level] as f64).unwrap_or(Interval::point(depth[level] as f64));
                let start = consumed.max(base.add(ahead)?);
                own.push((i, o.remaining_lots, start));
                consumed = start.add(Interval::point(o.remaining_lots as f64))?;
                own_lots += o.remaining_lots;
            }
            exhaust[level] = base.add(Interval::point((depth[level] + own_lots) as f64))?;
        }
        // Own orders deeper than the two displayed levels: beyond coverage.
        for &i in orders.iter().filter(|i| {
            let p = input.orders[**i].price_ticks;
            !better(p) && p != touch_price && p != next_price
        }) {
            let o = &input.orders[i];
            own.push((i, o.remaining_lots, Interval { lower: exhaust[1].lower, upper: f64::INFINITY }));
        }
        Ok(Self { own, exhaust })
    }
    /// Rows over the sweep quantity: between consecutive thresholds the set
    /// of filled orders and exhausted levels is constant.
    fn cells(&self, marks: &crate::joint::hawkes::MarkLaw) -> Result<Vec<LadderCell>> {
        let mut thresholds: Vec<Interval> = vec![Interval::point(0.0)];
        for (_, lots, start) in &self.own {
            if start.upper.is_finite() {
                thresholds.push(*start);
                thresholds.push(start.add(Interval::point(*lots as f64))?);
            }
        }
        thresholds.push(self.exhaust[0]);
        thresholds.push(self.exhaust[1]);
        thresholds.sort_by(|a, b| a.midpoint().partial_cmp(&b.midpoint()).expect("finite"));
        thresholds.dedup_by(|a, b| a.midpoint() == b.midpoint());
        let survival = |x: f64| -> Result<f64> {
            if x.is_infinite() {
                return Ok(0.0);
            }
            let from = x.ceil().max(1.0) as i64;
            marks.quantity_interval_mass_below_range(0, from, None)
        };
        let mut cells = Vec::new();
        let infinite = Interval { lower: f64::INFINITY, upper: f64::INFINITY };
        for w in 0..thresholds.len() {
            let lo = thresholds[w];
            let hi = thresholds.get(w + 1).copied().unwrap_or(infinite);
            // P(lo ≤ Q < hi) over the enclosures of both thresholds.
            let lower = (survival(lo.upper)? - survival(hi.lower)?).max(0.0);
            let upper = (survival(lo.lower)? - survival(hi.upper)?).max(0.0);
            let probability = Interval::new(lower.min(upper), lower.max(upper))?.probability()?;
            if probability.upper <= 0.0 {
                continue;
            }
            let mid_lo = lo.midpoint();
            let mid_hi = hi.midpoint();
            let levels = u8::from(mid_lo >= self.exhaust[0].midpoint())
                + u8::from(mid_lo >= self.exhaust[1].midpoint());
            let mean_lots = conditional_mean(marks, lo, hi)?;
            let mut fills = Vec::new();
            for (order, lots, start) in &self.own {
                let end = start.midpoint() + *lots as f64;
                if start.upper.is_infinite() {
                    // Beyond displayed coverage: anything up to full.
                    if levels >= 2 {
                        fills.push((*order, Interval::new(0.0, *lots as f64)?));
                    }
                    continue;
                }
                if mid_hi <= start.midpoint() + 1e-9 {
                    continue;
                }
                if mid_lo >= end - 1e-9 {
                    fills.push((*order, Interval::point(*lots as f64)));
                    continue;
                }
                // Partial: E[min(Q − start, lots) | lo ≤ Q < hi].
                let mut partial = None;
                for s in [start.lower, start.upper] {
                    let from = lo.midpoint().max(s).ceil().max(1.0) as i64;
                    let to = (mid_hi.min(s + *lots as f64).ceil() as i64 - 1).max(from);
                    let mass = marks.quantity_interval_mass_below_range(0, from, Some(to))?;
                    let value = if mass > 0.0 {
                        ((marks.expected_quantity_in(0, from, to)? - s * mass) / mass)
                            .clamp(0.0, *lots as f64)
                    } else {
                        0.0
                    };
                    partial = Some(match partial {
                        None => Interval::point(value),
                        Some(p) => Interval::point(value).hull(p),
                    });
                }
                let partial: Interval = partial.expect("two endpoints");
                if partial.upper > 0.0 {
                    fills.push((*order, partial));
                }
            }
            cells.push(LadderCell {
                probability,
                fills,
                levels,
                mean_lots,
            });
        }
        Ok(cells)
    }
}

/// λ_F = λ_F^struct · e^δ (final design §6, first version): within one
/// public sweep, the cells that fill an own order are tilted by e^δ and the
/// no-fill cells are rescaled so the sweep's conditional mass is unchanged.
/// The public law and the served quantity are untouched; only the own
/// share of the sweep moves, so probability and service are conserved.
fn tilt_fill_cells(cells: &mut [LadderCell], correction: Interval) -> Result<()> {
    if correction == Interval::point(0.0) {
        return Ok(());
    }
    let factor = correction.exp()?;
    let fill_mass = Interval::sum(cells.iter().filter(|c| !c.fills.is_empty()).map(|c| c.probability))?;
    let other_mass = Interval::sum(cells.iter().filter(|c| c.fills.is_empty()).map(|c| c.probability))?;
    if fill_mass.upper <= 0.0 || other_mass.lower <= 0.0 {
        // Nothing to move: no own order is reachable, or every cell fills.
        return Ok(());
    }
    let tilted = fill_mass.mul(factor)?.probability()?;
    let scale = Interval::point(1.0).sub(tilted)?.probability()?.div_positive(other_mass)?;
    for cell in cells.iter_mut() {
        cell.probability = if cell.fills.is_empty() {
            cell.probability.mul(scale)?.probability()?
        } else {
            cell.probability.mul(factor)?.probability()?
        };
    }
    Ok(())
}

/// E[Q | lo ≤ Q < hi] at the thresholds' midpoints, in lots.
fn conditional_mean(marks: &crate::joint::hawkes::MarkLaw, lo: Interval, hi: Interval) -> Result<f64> {
    let from = lo.midpoint().ceil().max(1.0) as i64;
    if hi.midpoint().is_infinite() {
        // Mean of the law above `from`: finite bins plus the geometric tail
        // mean, through a large finite cap that exhausts double precision.
        let cap = from.max(marks.tail_start) + 4096;
        let mass = marks.quantity_interval_mass_below_range(0, from, Some(cap))?;
        if mass <= 0.0 {
            return Ok(from as f64);
        }
        let tail_mean = marks.expected_quantity_in(0, from, cap)? / mass;
        return Ok(tail_mean.max(from as f64));
    }
    let to = (hi.midpoint().ceil() as i64 - 1).max(from);
    let mass = marks.quantity_interval_mass_below_range(0, from, Some(to))?;
    if mass <= 0.0 {
        return Ok(from as f64);
    }
    Ok(marks.expected_quantity_in(0, from, to)? / mass)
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
    ) -> Result<ValueVector> {
        let money = self.money_per_lot_tick;
        let q0 = Interval::point(self.inventory_lots as f64);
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
        let mut profit = q0
            .mul(mark_change)?
            .add(edge)?
            .scale(money)?
            .sub(fees)?;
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
    fn inventory_after(&self, orders: &[KernelOrder], fills: &[Fill]) -> i64 {
        let signed: f64 = fills
            .iter()
            .map(|fill| fill.lots.midpoint() * f64::from(orders[fill.order].side))
            .sum();
        self.inventory_lots + signed.round() as i64
    }
}
