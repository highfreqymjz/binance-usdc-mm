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
use super::inventory::{SolverWork, reserve_solver_buffers, reserve_solver_items};
use super::market::Touch;
use super::model::{CommandOperation, ExecutionLaw, MarketLaw};
use crate::joint::control::OrderKey;
use super::reward::{CAPITAL_SECONDS, REQUESTS, ValueVector, validate_mixture_mass_iter};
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
    /// Conditional price response of the market law (K1), when published.
    /// Every row of the step is valued to the step's own deadline, the
    /// common endpoint H = cut + `horizon_seconds`.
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
/// M̃ = BBO mid + Ψ(W; h) (design K1, K4 potential transformation with
/// α = M̃ − Official Mark), ticks. h is the Hawkes memory and W the review
/// horizon `KernelInput::horizon_seconds`: the rows of one step share the
/// endpoint H = t + W, the step's deadline, by which every row has stopped
/// (design K3: a common H, every stopping time ≤ H). The response is not
/// extrapolated past the review that consumes it; what follows H belongs
/// to the successor's own review.
///
/// `reference_ticks` is M̃ at the cut: mid_t + Ψ(W; h_t).
/// `change_ticks` is E[mid_H | row] less M̃ at the cut:
///   aggregate trade of channel i at v:  d_i + Ψ(W−v; e^{−Bv}h_t + βḡ_i e_i) − Ψ(W; h_t),
///   touch shift at v:                   Δmid + Ψ(W−v; e^{−Bv}h_t) − Ψ(W; h_t),
///   nothing by the horizon v:           Ψ(W−v; e^{−Bv}h_t) − Ψ(W; h_t),
/// with d_i, ḡ_i the learned event marks (`joint::response::EventImpact`)
/// and v the row's point (conditional mean) time.
/// A position q held through the row earns u·q·change; a fill of side s at
/// p earns u·s·(reference + change − p): the transformed step reward
/// D′ = D + Φ(s′) − Φ(s), Φ = u·q·α, whose position term is a martingale
/// increment under the model up to the baseline-driven drift
/// Σ_i μ_i(d_i + ḡ_i e_i), which the rows carry once through their own
/// probabilities. The next cut's potential is Ψ(W′; h′) at its own review
/// horizon W′, not the Ψ(W−v; h′) credited here.
///
/// Quantity of the aggregate trade (design K1 joint marks, K4 C_k). The
/// trade's own jump d_i(S) and memory strength ḡ_i(S) depend on its quantity
/// S through its mark category, so given S the change of a trade row is
///   d_i(S) + ḡ_i(S)·`excitation_ticks` + `carried_ticks`,
/// with `excitation_ticks` = Σ_k β_k [cᵀΦ(W−v)]_(i,k) the response to a unit
/// of excitation strength and `carried_ticks` = Ψ(W−v; e^{−Bv}h_t) − Ψ(W; h_t)
/// the part no quantity changes. `change_ticks` of a trade row is its mean
/// over the quantity law. E[change · 1{S ≥ x}] is then
///   D_i(x) + `excitation_ticks`·G_i(x) + `carried_ticks`·T_i(x),
/// D_i(x) = E[d_i(S); S ≥ x], G_i(x) = E[ḡ_i(S); S ≥ x], T_i(x) = P(S ≥ x)
/// (`InventoryReview::point_service_marks`, `point_service_tail`): the two
/// row scalars and three functions of the channel that every row shares.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PointPrice {
    pub change_ticks: f64,
    pub reference_ticks: f64,
    /// Zero for a row that is not an aggregate trade.
    pub excitation_ticks: f64,
    /// For a row that is not an aggregate trade: its whole change.
    pub carried_ticks: f64,
}

impl StepRow {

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
    market_parameters_sha256: String,
    touch: Touch,
    money_per_lot_tick: f64,
    mark_variation: super::mark_risk::MarkVariation,
    /// The queue service law of this review and its solved continuation,
    /// built once: the reference cycles are valued with it and the same law
    /// is published for the live decision (#407 K5/K6).
    queue_law: Option<std::sync::Arc<QueueServiceLaw>>,
}

impl InventoryReview {
    pub(crate) fn new(
        input: &KernelInput<'_>, operating_end_ns: u64, review_end_ns: u64, work: &mut dyn SolverWork,
    ) -> Result<Self> {
        if !input.orders.is_empty() || input.requests != 0.0 {
            return Err("inventory-only review must exclude working orders and requests".into());
        }
        if review_end_ns > operating_end_ns || review_end_ns.checked_sub(input.now_ns)
            .is_none_or(|duration| duration == 0 || duration as f64 / 1e9 != input.horizon_seconds)
        {
            return Err("inventory review deadline differs from its kernel horizon".into());
        }
        work.reserve(0)?;
        let mut kernel = InventoryReviewKernel::new(input, work)?;
        let rows = kernel.review_rows(input, input.horizon_seconds, work)?;
        Ok(Self {
            rows,
            kernel,
            market_parameters_sha256: input.law.parameters_sha256.clone(),
            touch: input.touch.clone(),
            money_per_lot_tick: input.money_per_lot_tick,
            mark_variation: input.mark_variation,
            queue_law: None,
        })
    }

    /// The point law of waiting one review at `lots` of inventory with no
    /// order (#407 K4/K5): the expected scored reward and the expected
    /// seconds of the review's point rows. A row's reward is its point
    /// reward without fills (`PointRowReward`): the position's price change,
    /// its path risk u²q²·Var over the row and its margin over the row's
    /// time. Unknown where a row lacks its point law or point price: never
    /// an enclosure center.
    pub(crate) fn wait_law(
        &self, lots: i64, capital_money: f64, constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<(f64, f64)> {
        work.charge(self.rows.len())?;
        if !(capital_money.is_finite() && capital_money >= 0.0) {
            return Err("invalid capital of an inventory waiting review".into());
        }
        let (mut mass, mut reward, mut seconds) = (0.0, 0.0, 0.0);
        for row in self.rows.iter().filter(|row| row.probability.upper > 0.0) {
            let point = row.point.ok_or("Unknown: the waiting review lacks its point law")?;
            let value = PointRowReward::of_review(self, row, lots, capital_money)
                .ok_or("Unknown: the waiting review lacks its point reward")?.reward(&[]);
            let score = super::inventory::point_score(constraints, &value)
                .ok_or("Unknown: the waiting review's point reward is not a point")?;
            mass += point.probability;
            reward += point.probability * score;
            seconds += point.probability * point.elapsed_seconds;
        }
        if !(mass > 0.0 && seconds > 0.0 && reward.is_finite()) {
            return Err("Unknown: the waiting review has no point mass or duration".into());
        }
        Ok((reward / mass, seconds / mass))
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
            rows.push(self.live_row(row, point)?);
        }
        Self::normalized(rows)
    }

    /// The same law cut at `seconds` after the cut, at most the review
    /// horizon (final design §7/§10): the rows whose event precedes
    /// `seconds`, and the truncated branch, on which nothing has happened
    /// by `seconds` (`LivePointRow::at_deadline`). These are the
    /// conditional expectations at a calendar boundary v that
    ///   V(v, z) = E[r_(0, min(τ, v)) + 1{τ < v} V(v − τ, z′) + 1{τ ≥ v} G(z_v)]
    /// reads: P(τ < v, row) with E[τ | row, τ < v], and P(τ ≥ v) with the
    /// state held to v, where the rewards of every row accrue over its own
    /// time and of the truncated branch over v. The masses are the point
    /// first-arrival integrals themselves: the time bucket that holds v is
    /// integrated again on its part before v, never split in proportion.
    /// The price response keeps the review's own endpoint H (a row's change
    /// is to H), so truncated rows and whole rows share one coordinate.
    pub(super) fn live_point_rows_until(&mut self, seconds: f64, work: &mut dyn SolverWork) -> Result<Vec<LivePointRow>> {
        let horizon = self.rows.iter().map(|row| row.time_support_seconds.upper).fold(0.0, f64::max);
        if !(seconds > 0.0 && seconds <= horizon) {
            return Err("review truncation lies outside the review".into());
        }
        if seconds == horizon {
            return self.live_point_rows(work);
        }
        work.charge(self.rows.len().saturating_mul(2))?;
        reserve_solver_items::<LivePointRow>(work, self.rows.len())?;
        let survival = self.kernel.point.as_ref().map(|point| point.survival(seconds))
            .ok_or("Unknown: live review has no point hazards")?;
        let spread = self.touch.spread_ticks();
        let mut scratch = Vec::new();
        let mut rows = Vec::with_capacity(self.rows.len());
        for index in 0..self.rows.len() {
            let row = &self.rows[index];
            if row.probability.upper <= 0.0 {
                continue;
            }
            let support = row.time_support_seconds;
            let point = match row.event {
                // Nothing by `seconds`: the truncated branch.
                EventTag::Horizon => PointRow { probability: survival, elapsed_seconds: seconds, price: None },
                _ if support.upper <= seconds => {
                    let point = row.point.ok_or("Unknown: live review row lacks its point law")?;
                    rows.push(self.live_row(row, point)?);
                    continue;
                }
                _ if support.lower >= seconds => continue,
                event => {
                    let (event, channel) = (event, row.aggregate_channel);
                    let integrals = self.kernel.point_integrals(support.lower, seconds, work)?
                        .ok_or("Unknown: live review has no point hazards")?;
                    match (event, channel) {
                        (EventTag::AggregateTrade { .. }, Some(channel)) => PointIntegrals::row(
                            integrals.channels.get(channel).ok_or("review row channel outside the market law")?,
                            support.lower, seconds,
                        ),
                        (EventTag::TouchShift { side, up }, _) => {
                            let side_index = usize::from(side < 0);
                            let up_share = if spread <= 1 { 0.0 } else {
                                self.kernel.point.as_ref().map(|point| point.up_fraction[side_index])
                                    .ok_or("Unknown: live review has no point hazards")?
                            };
                            let whole = PointIntegrals::row(&integrals.shifts[side_index], support.lower, seconds);
                            PointRow { probability: whole.probability * if up { up_share } else { 1.0 - up_share }, ..whole }
                        }
                        _ => return Err("review row lacks its event source".into()),
                    }
                }
            };
            if !(point.probability > 0.0) {
                continue;
            }
            let row = &self.rows[index];
            let prices = self.kernel.point_prices.as_ref()
                .ok_or("Unknown: live review row lacks its conditional price response")?;
            work.charge(prices.operator.work())?;
            let price = prices.price(&self.kernel.memory_h, &self.touch, row, point.elapsed_seconds, &mut scratch)?;
            let mut live = self.live_row(row, PointRow { price: Some(price), ..point })?;
            live.support_upper_seconds = seconds;
            if live.at_deadline {
                live.support_lower_seconds = seconds;
            }
            rows.push(live);
        }
        Self::normalized(rows)
    }

    /// The command nodes of `rows` (those of `live_point_rows` or
    /// `live_point_rows_until`) under `clock` (final design §6: the delay
    /// integral on the nodes of the actual law, computed once and shared).
    pub(super) fn command_nodes(
        &mut self, clock: &super::fill::CommandClock<'_>, rows: &[LivePointRow], work: &mut dyn SolverWork,
    ) -> Result<CommandNodes> {
        reserve_solver_items::<(RowSource, f64, f64)>(work, rows.len())?;
        let frames: Vec<_> = rows.iter().map(|row| (row.source, row.support_lower_seconds, row.support_upper_seconds)).collect();
        self.command_nodes_of(clock, &frames, work)
    }

    /// `frames`: (source, start, end) of each row's time bucket. A command
    /// law F steps at its retained answer times s_i; over a row whose event
    /// time τ lies in [a, b) with first-arrival mass m(a, x) on [a, x),
    ///   E[F(τ) | row] = Σ_i ΔF_i P(τ ≥ s_i | row),
    ///   P(τ ≥ s | row) = 1 for s ≤ a, 0 for s ≥ b, 1 − m(a, s)/m(a, b) between:
    /// the point integrals of the row's own hazard at the law's steps, so
    /// the command competes with the public event inside the bucket by the
    /// model's density there, not at the bucket's mean time. The integrals
    /// of one bucket serve all its rows and every command.
    fn command_nodes_of(
        &mut self, clock: &super::fill::CommandClock<'_>, frames: &[(RowSource, f64, f64)], work: &mut dyn SolverWork,
    ) -> Result<CommandNodes> {
        use super::fill::Life;
        let steps = clock.step_seconds();
        work.charge(frames.len().saturating_mul(steps.len().saturating_add(4)))?;
        reserve_solver_items::<f64>(work, frames.len().saturating_mul(steps.len()))?;
        let mass = |integrals: &PointIntegrals, source: RowSource| -> Result<f64> {
            Ok(match source {
                RowSource::Channel(channel) => integrals.channels.get(channel)
                    .ok_or("review row channel outside the market law")?.0,
                RowSource::Shift(side) => integrals.shifts.get(side).ok_or("review row shift outside the market law")?.0,
                RowSource::Deadline => return Err("the deadline has no arrival mass".into()),
            })
        };
        // P(τ ≥ step | row) per row, aligned with `steps`.
        let mut reached: Vec<Vec<f64>> = Vec::with_capacity(frames.len());
        for &(source, start, end) in frames {
            let mut row = Vec::with_capacity(steps.len());
            let mut whole = None;
            for &step in &steps {
                row.push(if step <= start {
                    1.0
                } else if step >= end || source == RowSource::Deadline {
                    0.0
                } else {
                    let whole = match whole {
                        Some(whole) => whole,
                        None => {
                            let integrals = self.kernel.point_integrals(start, end, work)?
                                .ok_or("Unknown: live review has no point hazards")?;
                            *whole.insert(mass(&integrals, source)?)
                        }
                    };
                    let integrals = self.kernel.point_integrals(start, step, work)?
                        .ok_or("Unknown: live review has no point hazards")?;
                    if whole > 0.0 { (1.0 - mass(&integrals, source)? / whole).clamp(0.0, 1.0) } else { 0.0 }
                });
            }
            reached.push(row);
        }
        let nodes = |life: Life| -> Result<Vec<super::fill::Standing>> {
            reached.iter().map(|row| clock.standing_over(life, 0.0, &|step| {
                steps.binary_search_by(|held| held.total_cmp(&step)).map_or(0.0, |index| row[index])
            })).collect()
        };
        Ok(CommandNodes { lives: [nodes(Life::Posted), nodes(Life::Cancelling), nodes(Life::Amended), nodes(Life::AmendInFlight)] })
    }

    fn live_row(&self, row: &StepRow, point: PointRow) -> Result<LivePointRow> {
        let aggressor = match row.event {
            EventTag::AggregateTrade { aggressor } => Some(aggressor),
            _ => None,
        };
        let price = point.price
            .ok_or("Unknown: live review row lacks its conditional price response")?;
        let variance = self.mark_variation.point_variance(point.elapsed_seconds)
            .filter(|variance| variance.is_finite())
            .ok_or("Unknown: live review row lacks a point Official Mark variance")?;
        Ok(LivePointRow {
            probability: point.probability,
            elapsed_seconds: point.elapsed_seconds,
            support_lower_seconds: row.time_support_seconds.lower,
            support_upper_seconds: row.time_support_seconds.upper,
            source: RowSource::of(row)?,
            at_deadline: row.event == EventTag::Horizon,
            aggressor,
            channel: row.aggregate_channel.filter(|_| aggressor.is_some()),
            mark_change_ticks: price.change_ticks,
            fill_reference_ticks: price.reference_ticks,
            excitation_ticks: price.excitation_ticks,
            carried_ticks: price.carried_ticks,
            mark_variance_ticks: variance,
            bid_after_ticks: row.bid_after_ticks,
            ask_after_ticks: row.ask_after_ticks,
        })
    }

    /// The rows' point masses are the first-arrival integrals of one
    /// normalized law, so they sum to one up to quadrature rounding; the
    /// division removes that rounding only.
    fn normalized(mut rows: Vec<LivePointRow>) -> Result<Vec<LivePointRow>> {
        let total: f64 = rows.iter().map(|row| row.probability).sum();
        if !(total.is_finite() && total > 0.0) {
            return Err("Unknown: live review has no point probability mass".into());
        }
        for row in &mut rows {
            row.probability /= total;
        }
        Ok(rows)
    }

    /// P(S ≥ ⌈threshold⌉) of one aggregate trade's quantity on `channel`
    /// under the point quantity law: the same-price FIFO tail of an order
    /// whose point queue ahead plus own lots is `threshold` (#407 K2).
    pub(super) fn point_service_tail(&self, channel: usize, threshold: f64) -> Result<f64> {
        let quantities = self.kernel.quantity_laws.get(channel).ok_or("point service channel outside the market law")?;
        let threshold = threshold.ceil();
        if !(threshold.is_finite() && threshold < i64::MAX as f64) {
            return Err("Unknown: point service threshold outside the quantity law".into());
        }
        Ok(quantities.point_tail(threshold as i64))
    }

    /// [D(x), G(x)] at x = ⌈threshold⌉ on `channel`: E[d(S); S ≥ x] (ticks)
    /// and E[ḡ(S); S ≥ x] of one aggregate trade's quantity, the class marks
    /// of the published response over the point quantity law (#407 K1/K4).
    /// With a row's two scalars they give its E[ΔM̃ · 1{S ≥ x}].
    pub(super) fn point_service_marks(&self, channel: usize, threshold: f64) -> Result<[f64; 2]> {
        let [jump, strength] = self.impact_pmfs(channel)?;
        let threshold = threshold.ceil();
        if !(threshold.is_finite() && threshold < i64::MAX as f64) {
            return Err("Unknown: point service threshold outside the quantity law".into());
        }
        Ok([jump.tail((threshold as i64).max(1)), strength.tail((threshold as i64).max(1))])
    }

    /// The quantity law of `channel` weighted by the class jump and by the
    /// class strength, for convolutions over the trade's quantity.
    pub(super) fn impact_pmfs(&self, channel: usize) -> Result<&[ServicePmf; 2]> {
        self.kernel.point_prices.as_ref().and_then(|prices| prices.quantity.get(channel))
            .ok_or_else(|| "Unknown: no conditional price response by quantity for this channel".into())
    }

    pub(super) fn market_parameters_sha256(&self) -> &str {
        &self.market_parameters_sha256
    }

    /// The point queue service law of this review (#407 K6), published with
    /// the reference so the live decision only reads it: every positive-mass
    /// row as the queue continuation reads it, the longest command flight
    /// the continuation has to cover (`in_flight_seconds`, the support of
    /// the Cancel and Amend answer laws), and that continuation solved here
    /// (on the Learner thread) and carried in memory only. Built once per
    /// review: the reference cycles and the publication share it.
    pub(crate) fn queue_service_law(
        &mut self, in_flight_seconds: f64, work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueServiceLaw>> {
        if let Some(law) = self.queue_law.as_ref().filter(|law| law.in_flight_seconds == in_flight_seconds) {
            return Ok(std::sync::Arc::clone(law));
        }
        let rows = self.live_point_rows(work)?;
        let expected_seconds = rows.iter().map(|row| row.probability * row.elapsed_seconds).sum();
        let events = rows.iter().map(|row| QueueEventRow {
            probability: row.probability,
            elapsed_seconds: row.elapsed_seconds,
            support_upper_seconds: row.support_upper_seconds,
            mark_change_ticks: row.mark_change_ticks,
            excitation_ticks: row.excitation_ticks,
            carried_ticks: row.carried_ticks,
            trade: row.aggressor.zip(row.channel),
            shift: if row.bid_after_ticks != self.touch.bid_ticks {
                Some((1, row.bid_after_ticks > self.touch.bid_ticks))
            } else if row.ask_after_ticks != self.touch.ask_ticks {
                Some((-1, row.ask_after_ticks < self.touch.ask_ticks))
            } else {
                None
            },
        }).collect();
        let law = QueueServiceLaw {
            market_parameters_sha256: self.market_parameters_sha256.clone(),
            expected_seconds,
            events,
            in_flight_seconds,
            continuation: SolvedContinuation::default(),
        };
        law.validate()?;
        self.queue_continuation(&law, work)?;
        let law = std::sync::Arc::new(law);
        self.queue_law = Some(std::sync::Arc::clone(&law));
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
        if let Some(solved) = law.continuation.get() {
            return Ok(solved);
        }
        if law.market_parameters_sha256 != self.market_parameters_sha256 {
            return Err("Unknown: queue service law belongs to another market law".into());
        }
        if law.events.is_empty() {
            return Err("Unknown: the published queue service law lacks the rows of its queue continuation".into());
        }
        let started = std::time::Instant::now();
        let budget = work.remaining();
        let impacts = &self.kernel.point_prices.as_ref()
            .ok_or("Unknown: the queue continuation has no conditional price response by quantity")?.quantity;
        let solved = queue_continuation(&law.events, law.in_flight_seconds, &self.kernel.quantity_laws, impacts, work)?;
        let charged = budget.saturating_sub(work.remaining());
        static LAST_LOG_SECONDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now_seconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs());
        if now_seconds.saturating_sub(LAST_LOG_SECONDS.load(std::sync::atomic::Ordering::Relaxed)) >= 60 {
            LAST_LOG_SECONDS.store(now_seconds, std::sync::atomic::Ordering::Relaxed);
            eprintln!("queue continuation: positions ask {} bid {}, duration {:.3} s, own-touch change per event ask {:?} bid {:?} (improve, recede), {} in-flight windows to {:.4} s, solve {:.2} ms, work {charged}",
                solved.sides[0].positions, solved.sides[1].positions, solved.duration_seconds,
                solved.sides[0].ends, solved.sides[1].ends, solved.windows.len() - 1, law.in_flight_seconds,
                started.elapsed().as_secs_f64() * 1e3);
        }
        Ok(law.continuation.install(std::sync::Arc::new(solved)))
    }

    /// The price at the cut that a fill is valued from in the prediction
    /// coordinate (`PointPrice::reference_ticks`), the same for every row.
    pub(super) fn fill_reference_ticks(&self) -> Result<f64> {
        self.rows.iter().find_map(|row| row.point.and_then(|point| point.price)).map(|price| price.reference_ticks)
            .ok_or_else(|| "Unknown: the review has no conditional price response".into())
    }

    /// The point quantity law of each aggregate-trade channel of this
    /// review's market law, as probability mass (#407 K2/K6).
    pub(super) fn service_pmfs(&self) -> Vec<ServicePmf> {
        self.kernel.quantity_laws.iter().map(AggregateQuantityLaw::point_pmf).collect()
    }
}

/// Index of each table of a `QueueContinuation` (`queue_continuation`):
/// W, C, F, D, C_R, then (K, K_C) of each in-flight window.
pub(super) const FILL: usize = 0;
pub(super) const MARK: usize = 1;
pub(super) const FILL_SECONDS: usize = 2;
pub(super) const REST_SECONDS: usize = 3;
pub(super) const RECEDE_MARK: usize = 4;
pub(super) const WINDOWS: usize = 5;

/// The queue continuation of a resting order on each side (#407 K6, final
/// design §6/§10), solved once per published reference on the rows of its
/// point review law, so the live decision only reads it.
///
/// The rows are the law of one public event at the reference cut; the
/// continuation takes every later event from the same law (the reference's
/// representative market, final design §9). It follows one fixed published
/// continuation policy from a resting order to the true no-order state:
/// - Keep while the order's own side's touch is where it was. A same-price
///   aggregate trade against the order serves the queue: its quantity S,
///   from the channel's point quantity law, first consumes the queue ahead
///   and then fills the order, a' = max(a − S, 0). The other side's trades,
///   a touch change of the other side and an event-free review leave the
///   order where it is; none of them cancels it.
/// - Cancel when the order's own side's touch changes, since the order no
///   longer rests at the level the reference quotes: one request (charged
///   by the reader), and the order stays exposed while the Cancel is in
///   flight. After an improving change it rests behind the touch, which a
///   same-price aggregate does not reach. After a receding change the
///   other orders of its level are gone and the order is the best quote:
///   lot j of the order then rests at position j and fills by the in-flight
///   window law below. (If the level had already been consumed and part of
///   the order filled, lot j is nearer than j; that case is read at j.)
/// Lot j of an order whose ⌈queue ahead⌉ is a fills at the first event that
/// brings the served volume to x = a + j, and lots fill in queue order, so
/// the continuation decomposes over these positions x. With π the row
/// masses, p₀ the mass of rows that leave the order where it is (mark
/// change M₀ and time E₀ summed over them), ω the mass of own-side changes
/// (ω_R of them receding, with mark change M_R summed over those), and per
/// serving channel c its mass π_c, tail T_c(x) = P(S ≥ x) and convolution
/// (p_c ∗ f)(x) = Σ_{k<x} P(S = k) f(x − k):
///   W(x)(1 − p₀) = Σ_c π_c [T_c(x) + (p_c ∗ W)(x)]                 fill probability
///   C(x)(1 − p₀) = M₀ W(x) + Σ_c [π_c (D_c + d_c ∗ W)(x) + ε_c (G_c + g_c ∗ W)(x)
///                                  + κ_c (T_c + p_c ∗ W)(x) + π_c (p_c ∗ C)(x)]
///   F(x)(1 − p₀) = E₀ W(x) + Σ_c [e_c (T_c + p_c ∗ W)(x) + π_c (p_c ∗ F)(x)]
///   D(x)(1 − p₀) = Σ_r π_r τ_r + Σ_c π_c (p_c ∗ D)(x)
///   C_R(x)(1 − p₀) = M₀ R(x) + M_R + Σ_c [π_c (d_c ∗ R)(x) + ε_c (g_c ∗ R)(x)
///                                  + κ_c (p_c ∗ R)(x) + π_c (p_c ∗ C_R)(x)]
/// where the change of a serving row r given its quantity S is
/// d_c(S) + ḡ_c(S) e_r + k_r (`PointPrice`), ε_c = Σ_r π_r e_r, κ_c = Σ_r π_r k_r,
/// d_c and g_c are the quantity law weighted by the class marks and
/// D_c, G_c their tails. W, C, F, D are the lot's law up to the own-side
/// change: C is E[price change from the start to the filling event; filled]
/// in ticks, F is E[time of the fill; filled], D the expected seconds the
/// lot rests. R(x) = (ω_R/ω)(1 − W(x)) is the probability that the lot is
/// unfilled when the policy ends on a receding change, and C_R is
/// E[price change from the start through that change; that end].
///
/// In flight. A command in flight leaves the order exposed for a random
/// time whose law is the step function of the command's answer law, so its
/// exposure is a mixture of fixed windows. K_τ(x) is the probability that
/// the lot at x fills within τ seconds, and K^C_τ(x) is E[price change to
/// that fill; filled], by the renewal recursion on the same rows with their
/// own times (the joint law of event and time, never a mean rate):
///   K_τ(x) = Σ_{r: τ_r < τ} π_r [serving: T(x) + (p ∗ K_{τ−τ_r})(x);  leaving: K_{τ−τ_r}(x)],
/// an improving own-side change ends the exposure, and K^C follows C's
/// pattern. τ runs over the arrival boundaries below `in_flight_seconds`
/// and that bound itself, and K_{τ−τ_r} is linear between adjacent windows
/// (the window itself enters its own equation, solved in increasing x like
/// p₀ above). A receding change inside a window leaves the lot at x.
///
/// Positions are solved in increasing x until every table is below
/// binary64 precision of its scale; past the last position W, C, F, K, K^C
/// are 0, D is Σ π_r τ_r / ω and C_R its closed-form limit.
///
/// Termination. Each equation above is a contraction in exact arithmetic:
/// with ρ = Σ_c π_c P_c(S < x) / (1 − p₀) < 1 − ω/(1 − p₀), W(x) is at most
/// its inhomogeneous term plus ρ times the largest earlier value in reach,
/// and the inhomogeneous terms (tails of the quantity laws) fall to zero,
/// so W, C, F, K, K^C fall to zero geometrically in the number of trades a
/// lot still needs. The computed values follow them with a relative error
/// of a few ulps per position and an absolute error of the bin sums'
/// resolution r = n·2⁻¹⁰⁵·|Σf| (`Series`), which the equation amplifies to
/// at most r (1 − p₀)/ω. That stays some thirty binary orders below ε for
/// any table that fits in memory, and is checked against ε at every
/// position, so each computed table falls below ε once its exact value is
/// below ε/2, with one or with several serving channels (each channel's
/// copy of a table holds the same values and the same two-word prefix). An
/// in-flight window's tables end where they fall below that precision
/// (K is nonincreasing in x), each at its own length. The law's
/// duration bounds the Keep policy: after N events the order still rests
/// with probability (1 − ω)^N ≤ ε (binary64), and no event lasts longer
/// than its row's time support.
fn queue_continuation(
    rows: &[QueueEventRow], in_flight_seconds: f64, quantity_laws: &[AggregateQuantityLaw],
    impacts: &[[ServicePmf; 2]], work: &mut dyn SolverWork,
) -> Result<QueueContinuationLaw> {
    if impacts.len() != quantity_laws.len() {
        return Err("queue continuation price marks do not match the market law".into());
    }
    if !(in_flight_seconds.is_finite() && in_flight_seconds >= 0.0) {
        return Err("invalid queue continuation in-flight bound".into());
    }
    work.charge(rows.len().saturating_mul(3))?;
    let resting_seconds: f64 = rows.iter().map(|row| row.probability * row.elapsed_seconds).sum();
    let longest_event = rows.iter().map(|row| row.support_upper_seconds).fold(0.0, f64::max);
    let mut windows = vec![0.0];
    if in_flight_seconds > 0.0 {
        windows.extend(ARRIVAL_BOUNDARIES_NS.iter().map(|&ns| ns as f64 / 1e9).filter(|&seconds| seconds < in_flight_seconds));
        windows.push(in_flight_seconds);
    }
    let nodes = windows.len() - 1;
    let tables = WINDOWS + 2 * nodes;
    work.charge(rows.len().saturating_mul(2 * nodes))?;
    let pmfs: Vec<ServicePmf> = quantity_laws.iter().map(AggregateQuantityLaw::point_pmf).collect();
    let (mut longest_fill, mut duration_seconds) = (0.0_f64, 0.0_f64);
    let mut sides = Vec::with_capacity(2);
    for side in [-1_i8, 1] {
        let serves = |row: &QueueEventRow| match row.trade {
            Some((aggressor, channel)) if aggressor == -side && row.shift.is_none() => Some(channel),
            _ => None,
        };
        // An own-side change: Some(true) receding, Some(false) improving.
        let ends = |row: &QueueEventRow| match row.shift {
            Some((shifted, up)) if shifted == side => Some(!up),
            _ => None,
        };
        // (channel, mass, mass × e, mass × k, mass × time) of the serving rows.
        let mut channels: Vec<(usize, f64, f64, f64, f64)> = Vec::new();
        let (mut idle_mark, mut idle_seconds) = (0.0, 0.0);
        let (mut improve, mut recede, mut recede_mark) = (0.0, 0.0, 0.0);
        for row in rows {
            if let Some(receding) = ends(row) {
                if receding {
                    recede += row.probability;
                    recede_mark += row.probability * row.mark_change_ticks;
                } else {
                    improve += row.probability;
                }
            } else if let Some(channel) = serves(row) {
                if channel >= quantity_laws.len() {
                    return Err("queue service channel outside the market law".into());
                }
                let add = (row.probability, row.probability * row.excitation_ticks,
                    row.probability * row.carried_ticks, row.probability * row.elapsed_seconds);
                match channels.iter_mut().find(|entry| entry.0 == channel) {
                    Some(entry) => {
                        entry.1 += add.0;
                        entry.2 += add.1;
                        entry.3 += add.2;
                        entry.4 += add.3;
                    }
                    None => channels.push((channel, add.0, add.1, add.2, add.3)),
                }
            } else {
                idle_mark += row.probability * row.mark_change_ticks;
                idle_seconds += row.probability * row.elapsed_seconds;
            }
        }
        let terminal = improve + recede;
        if !(terminal.is_finite() && terminal > 0.0) {
            return Err("Unknown: the queue service law has no own-side touch change that ends a resting order".into());
        }
        let share = recede / terminal;
        let beyond_rest = resting_seconds / terminal;
        let events = if terminal >= 1.0 { 1.0 } else { (f64::EPSILON.ln() / (-terminal).ln_1p()).ceil().max(1.0) };
        duration_seconds = duration_seconds.max(events * longest_event);
        // 1 − p₀: the own side's touch changes or the order's side is served.
        let stay = terminal + channels.iter().map(|entry| entry.1).sum::<f64>();
        // Mean price change of one event that is not an own-side change.
        let totals: Vec<[f64; 2]> = channels.iter()
            .map(|&(channel, ..)| [impacts[channel][0].tail(1), impacts[channel][1].tail(1)]).collect();
        let passing_mark = idle_mark + channels.iter().zip(&totals)
            .map(|(&(_, mass, excitation, carried, _), [jump, strength])| mass * jump + excitation * strength + carried).sum::<f64>();
        let mut beyond = vec![0.0; tables];
        beyond[REST_SECONDS] = beyond_rest;
        beyond[RECEDE_MARK] = (recede_mark + share * passing_mark) / terminal;
        // In-flight windows: per window g, the rows inside it by the window
        // their remaining time falls to. `leave[g][h]`: (mass, mass × change)
        // of the rows that leave the order where it is; `serve[g][channel]`:
        // their (mass, mass × e, mass × k) in total and by remaining window.
        let mut leave = vec![vec![(0.0_f64, 0.0_f64); nodes + 1]; nodes + 1];
        let mut serve = vec![vec![([0.0_f64; 3], vec![[0.0_f64; 3]; nodes + 1]); channels.len()]; nodes + 1];
        for g in 1..=nodes {
            for row in rows.iter().filter(|row| row.elapsed_seconds < windows[g] || row.elapsed_seconds == 0.0) {
                if ends(row) == Some(false) {
                    continue;
                }
                let remaining = windows[g] - row.elapsed_seconds;
                let low = windows[..=g].partition_point(|&window| window <= remaining) - 1;
                let split = if low == g {
                    [(g, 1.0), (g, 0.0)]
                } else {
                    let upper = (remaining - windows[low]) / (windows[low + 1] - windows[low]);
                    [(low, 1.0 - upper), (low + 1, upper)]
                };
                match serves(row).filter(|_| ends(row).is_none()) {
                    Some(channel) => {
                        let at = channels.iter().position(|entry| entry.0 == channel).ok_or("queue window lost its serving channel")?;
                        let masses = [row.probability, row.probability * row.excitation_ticks, row.probability * row.carried_ticks];
                        for (total, mass) in serve[g][at].0.iter_mut().zip(masses) {
                            *total += mass;
                        }
                        for (node, weight) in split {
                            for (total, mass) in serve[g][at].1[node].iter_mut().zip(masses) {
                                *total += weight * mass;
                            }
                        }
                    }
                    None => for (node, weight) in split {
                        leave[g][node].0 += weight * row.probability;
                        leave[g][node].1 += weight * row.probability * row.mark_change_ticks;
                    },
                }
            }
            if !(leave[g][g].0 < 1.0) {
                return Err("Unknown: a queue in-flight window has no event that moves it".into());
            }
        }
        let mut series: Vec<Vec<Series>> = channels.iter().map(|&(channel, ..)| {
            let ratio = pmfs[channel].ratio();
            beyond.iter().map(|&value| Series::new(ratio, value)).collect()
        }).collect();
        let per_position = channels.iter().map(|&(channel, ..)| pmfs[channel].work()).sum::<usize>()
            .saturating_mul(8 + 2 * nodes * (nodes + 1)).saturating_add(tables);
        let (mut mark_scale, mut time_scale) = (0.0_f64, 0.0_f64);
        let mut values = vec![0.0; tables];
        // An in-flight window whose tables have fallen below precision: it
        // is zero from there on and holds no further position.
        let mut closed = vec![false; nodes + 1];
        // (T, D, G) of each serving channel at the current position.
        let mut tails = vec![[0.0_f64; 3]; channels.len()];
        let mut x: i64 = 0;
        loop {
            x = x.checked_add(1).ok_or("queue continuation position overflow")?;
            work.charge(per_position)?;
            reserve_solver_items::<f64>(work, series.len().saturating_mul(3 * tables))?;
            let (mut fill, mut mark, mut seconds, mut rest, mut receded) = (0.0, 0.0, 0.0, resting_seconds, 0.0);
            for (at, (&(channel, mass, mass_excitation, mass_carried, mass_seconds), tables)) in channels.iter().zip(&series).enumerate() {
                let pmf = &pmfs[channel];
                let [jump, strength] = &impacts[channel];
                let tail = [quantity_laws[channel].point_tail(x), jump.tail(x), strength.tail(x)];
                tails[at] = tail;
                let w = &tables[FILL];
                let passed = [pmf.convolve(w, x, x - 1)?, jump.convolve(w, x, x - 1)?, strength.convolve(w, x, x - 1)?];
                let reached = tail[0] + passed[0];
                fill += mass * reached;
                mark += mass * (tail[1] + passed[1]) + mass_excitation * (tail[2] + passed[2])
                    + mass_carried * reached + mass * pmf.convolve(&tables[MARK], x, x - 1)?;
                seconds += mass_seconds * reached + mass * pmf.convolve(&tables[FILL_SECONDS], x, x - 1)?;
                rest += mass * pmf.convolve(&tables[REST_SECONDS], x, x - 1)?;
                // (· ∗ R)(x) with R = share (1 − W): the measure below x less its convolution with W.
                receded += share * (mass * (totals[at][0] - tail[1] - passed[1])
                    + mass_excitation * (totals[at][1] - tail[2] - passed[2])
                    + mass_carried * (1.0 - tail[0] - passed[0]))
                    + mass * pmf.convolve(&tables[RECEDE_MARK], x, x - 1)?;
            }
            let fill = (fill / stay).clamp(0.0, 1.0);
            values[FILL] = fill;
            values[MARK] = (idle_mark * fill + mark) / stay;
            values[FILL_SECONDS] = (idle_seconds * fill + seconds) / stay;
            values[REST_SECONDS] = rest / stay;
            values[RECEDE_MARK] = (idle_mark * share * (1.0 - fill) + recede_mark + receded) / stay;
            for g in 1..=nodes {
                if closed[g] {
                    (values[WINDOWS + 2 * (g - 1)], values[WINDOWS + 2 * (g - 1) + 1]) = (0.0, 0.0);
                    continue;
                }
                let (mut within, mut within_mark) = (0.0, 0.0);
                for (at, (&(channel, ..), tables)) in channels.iter().zip(&series).enumerate() {
                    let pmf = &pmfs[channel];
                    let [jump, strength] = &impacts[channel];
                    let (direct, by_node) = &serve[g][at];
                    within += direct[0] * tails[at][0];
                    within_mark += direct[0] * tails[at][1] + direct[1] * tails[at][2] + direct[2] * tails[at][0];
                    for (node, masses) in by_node.iter().enumerate().skip(1).take(g) {
                        if masses.iter().all(|&mass| mass == 0.0) {
                            continue;
                        }
                        let (k, k_mark) = (&tables[WINDOWS + 2 * (node - 1)], &tables[WINDOWS + 2 * (node - 1) + 1]);
                        let passed = pmf.convolve(k, x, x - 1)?;
                        within += masses[0] * passed;
                        within_mark += masses[0] * jump.convolve(k, x, x - 1)? + masses[1] * strength.convolve(k, x, x - 1)?
                            + masses[2] * passed + masses[0] * pmf.convolve(k_mark, x, x - 1)?;
                    }
                }
                for node in 1..g {
                    let (mass, mass_mark) = leave[g][node];
                    let (k, k_mark) = (values[WINDOWS + 2 * (node - 1)], values[WINDOWS + 2 * (node - 1) + 1]);
                    within += mass * k;
                    within_mark += mass_mark * k + mass * k_mark;
                }
                let own = 1.0 - leave[g][g].0;
                let within = (within / own).clamp(0.0, 1.0);
                values[WINDOWS + 2 * (g - 1)] = within;
                values[WINDOWS + 2 * (g - 1) + 1] = (within_mark + leave[g][g].1 * within) / own;
            }
            if values.iter().any(|value| !value.is_finite()) {
                return Err("Unknown: queue continuation is not finite".into());
            }
            for tables in &mut series {
                for (index, (table, &value)) in tables.iter_mut().zip(&values).enumerate() {
                    if index < WINDOWS || !closed[(index - WINDOWS) / 2 + 1] {
                        table.push(value);
                    }
                }
            }
            mark_scale = (0..tables).filter(|table| ![FILL, FILL_SECONDS, REST_SECONDS].contains(table) && (*table < WINDOWS || (*table - WINDOWS) % 2 == 1))
                .map(|table| (values[table] - beyond[table]).abs()).fold(mark_scale, f64::max);
            time_scale = time_scale.max(values[FILL_SECONDS]);
            if fill > 0.0 {
                longest_fill = longest_fill.max(values[FILL_SECONDS] / fill);
            }
            // D(∞) − D(x) = W(x) D(∞) and C_R(∞) − C_R(x) is of the order of
            // W(x) times the mark scale: once every probability is below
            // precision, every table is its limit to the same precision.
            let settled = (0..tables).all(|table| match table {
                REST_SECONDS | RECEDE_MARK => true,
                FILL => fill <= f64::EPSILON,
                FILL_SECONDS => values[table] <= f64::EPSILON * time_scale,
                table if table >= WINDOWS && (table - WINDOWS) % 2 == 0 => values[table] <= f64::EPSILON,
                table => (values[table] - beyond[table]).abs() <= f64::EPSILON * mark_scale.max(beyond[table].abs()),
            });
            if settled || channels.is_empty() {
                break;
            }
            for g in 1..=nodes {
                closed[g] = closed[g] || (values[WINDOWS + 2 * (g - 1)] <= f64::EPSILON
                    && values[WINDOWS + 2 * (g - 1) + 1].abs() <= f64::EPSILON * mark_scale);
            }
            // The stopping rule is reachable only while a bin sum resolves
            // finer than what it waits for (`Series::resolution`). Past that
            // the table cannot be completed in binary64: reported, not run
            // until the work budget ends.
            // A rounding r of the bin sums holds a table at about
            // r (1 − p₀)/ω, the equation's own amplification.
            let unresolved = series.first().is_some_and(|tables| (0..tables.len()).any(|table| {
                let waits_for = match table {
                    REST_SECONDS | RECEDE_MARK => return false,
                    FILL_SECONDS => f64::EPSILON * time_scale,
                    FILL => f64::EPSILON,
                    table if (table - WINDOWS) % 2 == 0 => f64::EPSILON,
                    _ => f64::EPSILON * mark_scale,
                };
                waits_for > 0.0 && !(tables[table].resolution() * stay / terminal < waits_for)
            }));
            if unresolved {
                return Err("Unknown: queue continuation sums no longer resolve its stopping precision".into());
            }
        }
        let positions = usize::try_from(x).map_err(|_| "queue continuation position overflow")?;
        // Held with the snapshot: release the growth slack.
        for table in series.iter_mut().flatten() {
            table.shrink();
        }
        sides.push(QueueContinuation {
            channels: channels.iter().map(|entry| entry.0).zip(series).collect(),
            positions,
            beyond,
            ends: [improve, recede],
        });
    }
    let [ask, bid]: [QueueContinuation; 2] = sides.try_into().map_err(|_| "queue continuation lost a side")?;
    let duration_seconds = duration_seconds.max(longest_fill);
    if !(duration_seconds.is_finite() && duration_seconds > 0.0) {
        return Err("Unknown: queue continuation duration is not finite".into());
    }
    Ok(QueueContinuationLaw { sides: [ask, bid], duration_seconds, windows })
}

/// The point probability mass of one aggregate trade's quantity S ≥ 1 in
/// lots (#407 K2/K6): the mass behind `AggregateQuantityLaw::point_tail`,
/// uniform within each bin and geometric past the tail start.
#[derive(Debug, Clone)]
pub(super) struct ServicePmf {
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
            bins: self.bins.iter().map(|&(lower, upper, mass)| (lower, upper, mass * weight(lower))).collect(),
            tail: self.tail.map(|(start, mass, ratio)| (start, mass * weight(start), ratio)),
        }
    }

    /// Σ_{k ≥ x} of the measure.
    pub(super) fn tail(&self, x: i64) -> f64 {
        let mut total = 0.0;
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
///
/// A sum over a bin is a difference of two prefix sums, so it resolves no
/// finer than the prefix sums do. A binary64 prefix resolves ulp(Σf): once
/// f falls to that size every later entry rounds the prefix by a whole ulp,
/// the bin sums stay whole ulps, and a table solved through them stops
/// decaying at a value above f64::EPSILON (the recursion then never meets
/// its stopping rule). The prefix is therefore held as an unevaluated sum
/// of two binary64 numbers (`prefix` + `prefix_low`, |low| ≤ ulp(prefix)/2),
/// each entry added without error (Knuth's two-sum, then renormalized). The
/// only rounding left is in the low word: at most ulp(low) ≤ 2⁻¹⁰⁵·|Σf| per
/// entry, so after n entries a bin sum is exact to n·2⁻¹⁰⁵·|Σf|, and a
/// difference of the high words within a factor of two of each other is
/// exact (Sterbenz).
#[derive(Debug, Clone)]
pub(super) struct Series {
    ratio: f64,
    beyond: f64,
    values: Vec<f64>,
    prefix: Vec<f64>,
    prefix_low: Vec<f64>,
    geometric: Vec<f64>,
}

impl Series {
    pub(super) fn new(ratio: f64, beyond: f64) -> Self {
        Self { ratio, beyond, values: Vec::new(), prefix: vec![0.0], prefix_low: vec![0.0], geometric: vec![0.0] }
    }

    pub(super) fn push(&mut self, value: f64) {
        let last = self.values.len();
        // high + value = sum + error exactly.
        let high = self.prefix[last];
        let sum = high + value;
        let shadow = sum - high;
        let error = (high - (sum - shadow)) + (value - shadow);
        let low = self.prefix_low[last] + error;
        // Renormalize: |low| ≤ ulp(sum), so sum + low = high' + low' exactly.
        let renormalized = sum + low;
        self.prefix.push(renormalized);
        self.prefix_low.push(low - (renormalized - sum));
        self.geometric.push(self.ratio * self.geometric[last] + value);
        self.values.push(value);
    }

    /// Bound on the rounding of a bin sum of this series (`range`): the
    /// low-word roundings of its entries, n·2⁻¹⁰⁵·|Σf|.
    pub(super) fn resolution(&self) -> f64 {
        let held = self.values.len();
        held as f64 * self.prefix[held].abs() * f64::EPSILON * f64::EPSILON / 2.0
    }

    pub(super) fn len(&self) -> i64 {
        self.values.len() as i64
    }

    pub(super) fn shrink(&mut self) {
        self.values.shrink_to_fit();
        self.prefix.shrink_to_fit();
        self.prefix_low.shrink_to_fit();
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

    /// (high, low) of Σ_{i≤y} f(i); past the held entries the constant
    /// `beyond` is added to the low word's side.
    fn prefix_at(&self, y: i64) -> (f64, f64) {
        let held = self.len();
        if y <= 0 {
            (0.0, 0.0)
        } else if y <= held {
            (self.prefix[y as usize], self.prefix_low[y as usize])
        } else {
            (self.prefix[held as usize], self.prefix_low[held as usize] + self.beyond * (y - held) as f64)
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
        if b < a {
            return 0.0;
        }
        let (upper, lower) = (self.prefix_at(b), self.prefix_at(a - 1));
        (upper.0 - lower.0) + (upper.1 - lower.1)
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

/// The first-arrival source of a review row: its mass on any part of its
/// time bucket is that source's point integral there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowSource {
    /// An aggregate-trade channel of the market law.
    Channel(usize),
    /// A touch shift of the bid (0) or the ask (1); its up and down rows
    /// share one time law.
    Shift(usize),
    /// Nothing by the deadline.
    Deadline,
}

impl RowSource {
    fn of(row: &StepRow) -> Result<Self> {
        Ok(match (row.event, row.aggregate_channel) {
            (EventTag::AggregateTrade { .. }, Some(channel)) => Self::Channel(channel),
            (EventTag::AggregateTrade { .. }, None) => return Err("aggregate trade row lacks its channel".into()),
            (EventTag::TouchShift { side, .. }, _) => Self::Shift(usize::from(side < 0)),
            (EventTag::Horizon, _) => Self::Deadline,
        })
    }
}

/// The command node of every row of one review, for each command an own
/// order generation can be under (`fill::Life`): the answer laws integrated
/// against the row's own time law (final design §6/§7). Built once per cut
/// and shared by every action; a command whose law is Unknown keeps its
/// reason and leaves the others valued.
pub(super) struct CommandNodes {
    /// Posted, Cancelling, Amended, AmendInFlight.
    lives: [Result<Vec<super::fill::Standing>>; 4],
}

impl CommandNodes {
    pub(super) fn standing(&self, life: super::fill::Life, row: usize) -> Result<super::fill::Standing> {
        use super::fill::{Life, Standing};
        let index = match life {
            Life::Resting => return Ok(Standing { live: 1.0, pending: 0.0, gone: 0.0 }),
            Life::Posted => 0,
            Life::Cancelling => 1,
            Life::Amended => 2,
            Life::AmendInFlight => 3,
        };
        match &self.lives[index] {
            Ok(rows) => rows.get(row).copied().ok_or_else(|| "command node outside its review".into()),
            Err(reason) => Err(reason.clone()),
        }
    }
}

/// One public review row under the point conditional law, as the live
/// price × quantity scan reads it (#407 K7). Probabilities are normalized
/// over the review's positive-mass rows.
#[derive(Debug, Clone, Copy)]
pub(super) struct LivePointRow {
    pub probability: f64,
    pub elapsed_seconds: f64,
    /// The row's event falls in [`support_lower_seconds`,
    /// `support_upper_seconds`) after the cut; the truncated branch is at
    /// its deadline exactly.
    pub support_lower_seconds: f64,
    pub support_upper_seconds: f64,
    /// The hazard whose first arrival is this row: with the support, the
    /// row's own time law (`InventoryReview::command_nodes`).
    pub source: RowSource,
    /// The truncated branch: nothing happened by the review's deadline (or
    /// by the boundary of `live_point_rows_until`), the state is held to it.
    pub at_deadline: bool,
    /// The aggressor of a same-price aggregate trade row.
    pub aggressor: Option<i8>,
    pub channel: Option<usize>,
    /// Point conditional change of the prediction price over the row
    /// (`PointPrice::change_ticks`).
    pub mark_change_ticks: f64,
    /// The prediction price at the cut, which a fill in the row is valued
    /// from: reference + change − price (`PointPrice::reference_ticks`).
    pub fill_reference_ticks: f64,
    /// `PointPrice::excitation_ticks` and `PointPrice::carried_ticks`: with
    /// the channel's D, G and T, E[change · 1{S ≥ x}] of a trade row.
    pub excitation_ticks: f64,
    pub carried_ticks: f64,
    /// Point Official Mark variance over the row, ticks².
    pub mark_variance_ticks: f64,
    pub bid_after_ticks: i64,
    pub ask_after_ticks: i64,
}

/// The point queue service law of the published reference review (#407
/// K6): the law of one public event as a resting order meets it. The live
/// decision values every order remainder with the continuation solved on
/// it (`queue_continuation`), the queue value U of `select.rs`; the
/// reference values its quotes with the same continuation, so b, V and U
/// come from one kernel.
///
/// The continuation is a function of `events`, `in_flight_seconds` and the
/// quantity laws of the market law `market_parameters_sha256`, all
/// published, so it is never serialized: the reference solves it where it
/// builds the law (the Learner thread) and carries it in memory with the
/// snapshot; a law read back from the WAL or a checkpoint solves it again,
/// deterministically, on the decision worker
/// (`InventoryReview::queue_continuation`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueServiceLaw {
    /// The market law whose quantity laws serve the rows.
    pub market_parameters_sha256: String,
    /// Point expected duration of one event, seconds.
    pub expected_seconds: f64,
    /// Every positive-mass row of the review, as the queue continuation
    /// reads it.
    pub events: Vec<QueueEventRow>,
    /// The longest time a Cancel or Amend stays in flight under the command
    /// answer law of the publication: the in-flight windows reach it. Zero
    /// without retained Cancel or Amend evidence: such a law values no
    /// order in flight.
    pub in_flight_seconds: f64,
    #[serde(skip)]
    pub continuation: SolvedContinuation,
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
    pub mark_change_ticks: f64,
    /// `PointPrice::excitation_ticks` and `carried_ticks` of the row.
    pub excitation_ticks: f64,
    pub carried_ticks: f64,
    /// (aggressor, channel) of a same-price aggregate trade row.
    #[serde(deserialize_with = "Option::deserialize")]
    pub trade: Option<(i8, usize)>,
    /// The side whose touch changed (1 the bid, −1 the ask) and whether it
    /// improved (the bid up, the ask down). None on a row without a touch
    /// change.
    #[serde(deserialize_with = "Option::deserialize")]
    pub shift: Option<(i8, bool)>,
}

/// The queue continuation solved on a `QueueServiceLaw`, held in memory
/// only. It is derived from the law's serialized fields, so two laws equal
/// in those fields are equal: it takes no part in equality, serialization
/// or fingerprints.
#[derive(Clone, Default)]
pub struct SolvedContinuation(std::sync::OnceLock<std::sync::Arc<QueueContinuationLaw>>);

impl SolvedContinuation {
    pub(super) fn get(&self) -> Option<std::sync::Arc<QueueContinuationLaw>> {
        self.0.get().cloned()
    }

    /// Keep the first solution: every solution of one law is the same.
    pub(super) fn install(&self, law: std::sync::Arc<QueueContinuationLaw>) -> std::sync::Arc<QueueContinuationLaw> {
        match self.0.set(std::sync::Arc::clone(&law)) {
            Ok(()) => law,
            Err(_) => self.0.get().cloned().unwrap_or(law),
        }
    }
}

impl PartialEq for SolvedContinuation {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for SolvedContinuation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.get() {
            Some(law) => write!(formatter, "SolvedContinuation({}, {} positions, {} windows)",
                law.sides[0].positions, law.sides[1].positions, law.windows.len() - 1),
            None => formatter.write_str("SolvedContinuation(absent)"),
        }
    }
}

/// The queue continuation of a resting order on each side
/// (`queue_continuation`): per queue position x = ⌈a⌉ + j of its lot j.
#[derive(Debug)]
pub struct QueueContinuationLaw {
    /// Index 0: an ask (served by buy aggressors); 1: a bid.
    pub(super) sides: [QueueContinuation; 2],
    /// Bound on the Keep policy's length from its start, seconds: it covers
    /// every conditional mean fill time and, but for binary64 precision,
    /// the time at which the order is cancelled.
    pub duration_seconds: f64,
    /// The in-flight windows, seconds, increasing from 0 (no window).
    pub(super) windows: Vec<f64>,
}

/// The exposure of an order whose command is in flight, as a mixture of the
/// published windows: `weights[g]` of the window g ≥ 1, `unanswered` the
/// share of the command law that never answers (the order then follows the
/// Keep policy), and the mean remaining flight of the answered share.
pub(super) struct InFlight {
    pub weights: Vec<f64>,
    pub unanswered: f64,
    pub seconds: f64,
}

impl QueueContinuationLaw {
    /// The exposure of an order that is still live `elapsed` seconds after
    /// its command, whose survival `alive` is a nonincreasing step function
    /// with steps at `knots` (increasing): each step of size w at θ is a
    /// window of θ − elapsed seconds with weight w / alive(elapsed), read
    /// linearly between the adjacent published windows. Unknown when a step
    /// lies past the published windows.
    pub(super) fn in_flight(
        &self, knots: &[f64], alive: &dyn Fn(f64) -> Result<f64>, elapsed: f64,
    ) -> Result<InFlight> {
        let nodes = self.windows.len() - 1;
        let mut flight = InFlight { weights: vec![0.0; nodes + 1], unanswered: 0.0, seconds: 0.0 };
        let start = alive(elapsed)?;
        if !(start > 0.0) {
            return Ok(flight);
        }
        let mut previous = start;
        for &knot in knots.iter().filter(|&&knot| knot > elapsed) {
            let current = alive(knot)?.min(previous);
            let weight = (previous - current) / start;
            previous = current;
            if weight <= 0.0 {
                continue;
            }
            let remaining = knot - elapsed;
            if !(remaining <= self.windows[nodes]) {
                return Err("Unknown: the command answer law outlasts the published in-flight windows".into());
            }
            let low = self.windows.partition_point(|&window| window <= remaining) - 1;
            if low == nodes {
                flight.weights[nodes] += weight;
            } else {
                let upper = (remaining - self.windows[low]) / (self.windows[low + 1] - self.windows[low]);
                flight.weights[low] += weight * (1.0 - upper);
                flight.weights[low + 1] += weight * upper;
            }
            flight.seconds += weight * remaining;
        }
        flight.unanswered = (previous / start).clamp(0.0, 1.0);
        Ok(flight)
    }
}

/// One lot of a resting order as the published continuation holds it:
/// `fill` W, `mark` C (ticks), `fill_seconds` F, `rest_seconds` D, `recede`
/// R and `recede_mark` C_R of `queue_continuation`.
#[derive(Debug, Clone, Copy)]
pub(super) struct ContinuationLot {
    pub fill: f64,
    pub mark: f64,
    pub fill_seconds: f64,
    pub rest_seconds: f64,
    pub recede: f64,
    pub recede_mark: f64,
}

/// One side of a `QueueContinuationLaw`: its tables (`FILL` …) at positions
/// x = 1..=`positions`, as `Series` carrying the geometric ratio of each
/// channel that serves the side, so a convolution with that channel's
/// quantity law costs one term per bin. Past the last position a table is
/// its limit `beyond`, to binary64 precision.
#[derive(Debug)]
pub(super) struct QueueContinuation {
    channels: Vec<(usize, Vec<Series>)>,
    pub(super) positions: usize,
    beyond: Vec<f64>,
    /// Mass per event of an own-side touch change: [improving, receding].
    pub(super) ends: [f64; 2],
}

impl QueueContinuation {
    fn value(&self, table: usize, x: i64) -> f64 {
        match self.channels.first() {
            Some((_, tables)) => tables[table].value(x),
            None if x >= 1 => self.beyond[table],
            None => 0.0,
        }
    }

    fn recede_share(&self) -> f64 {
        self.ends[1] / (self.ends[0] + self.ends[1])
    }

    /// The lot at position x ≥ 1 from now.
    pub(super) fn lot(&self, x: i64) -> ContinuationLot {
        let fill = self.value(FILL, x);
        ContinuationLot {
            fill,
            mark: self.value(MARK, x),
            fill_seconds: self.value(FILL_SECONDS, x),
            rest_seconds: self.value(REST_SECONDS, x),
            recede: self.recede_share() * (1.0 - fill),
            recede_mark: self.value(RECEDE_MARK, x),
        }
    }

    /// (K, K_C) of in-flight window `node` ≥ 1 for the lot at position x.
    pub(super) fn window(&self, node: usize, x: i64) -> (f64, f64) {
        (self.value(WINDOWS + 2 * (node - 1), x), self.value(WINDOWS + 2 * (node - 1) + 1, x))
    }

    fn tables(&self, channel: usize) -> Result<&[Series]> {
        self.channels.iter().find(|(serving, _)| *serving == channel).map(|(_, tables)| tables.as_slice())
            .ok_or_else(|| "Unknown: the queue continuation lacks the serving channel of this row".into())
    }

    /// The lot at position x after an aggregate trade on `channel` that did
    /// not fill it: every table's expectation over the trade's quantity
    /// S < x, the lot left at x − S, with the trade's own price change by
    /// that quantity (d(S) + ḡ(S)·`excitation` + `carried`, ticks) carried
    /// into the later fill or receding end. `pmf` and `impacts` are the
    /// channel's quantity law and its class marks.
    pub(super) fn lot_after(
        &self, channel: usize, pmf: &ServicePmf, impacts: &[ServicePmf; 2], excitation: f64, carried: f64, x: i64,
    ) -> Result<ContinuationLot> {
        let tables = self.tables(channel)?;
        let [jump, strength] = impacts;
        let w = &tables[FILL];
        let passed = [pmf.convolve(w, x, x - 1)?, jump.convolve(w, x, x - 1)?, strength.convolve(w, x, x - 1)?];
        let share = self.recede_share();
        // The measure of S < x, by the trade's price change.
        let below = (jump.tail(1) - jump.tail(x)) + excitation * (strength.tail(1) - strength.tail(x))
            + carried * (pmf.tail(1) - pmf.tail(x));
        let change = passed[1] + excitation * passed[2] + carried * passed[0];
        Ok(ContinuationLot {
            fill: passed[0],
            mark: pmf.convolve(&tables[MARK], x, x - 1)? + change,
            fill_seconds: pmf.convolve(&tables[FILL_SECONDS], x, x - 1)?,
            rest_seconds: pmf.convolve(&tables[REST_SECONDS], x, x - 1)?,
            recede: share * (pmf.tail(1) - pmf.tail(x) - passed[0]),
            recede_mark: pmf.convolve(&tables[RECEDE_MARK], x, x - 1)? + share * (below - change),
        })
    }

    /// `window` after an aggregate trade on `channel` that did not fill the
    /// lot, as `lot_after`.
    pub(super) fn window_after(
        &self, node: usize, channel: usize, pmf: &ServicePmf, impacts: &[ServicePmf; 2], excitation: f64, carried: f64, x: i64,
    ) -> Result<(f64, f64)> {
        let tables = self.tables(channel)?;
        let [jump, strength] = impacts;
        let (k, k_mark) = (&tables[WINDOWS + 2 * (node - 1)], &tables[WINDOWS + 2 * (node - 1) + 1]);
        let passed = pmf.convolve(k, x, x - 1)?;
        Ok((passed, pmf.convolve(k_mark, x, x - 1)? + jump.convolve(k, x, x - 1)?
            + excitation * strength.convolve(k, x, x - 1)? + carried * passed))
    }

    /// Work of one `lot_after` or `window_after` with this quantity law.
    pub(super) fn work(pmf: &ServicePmf) -> usize {
        pmf.work().saturating_mul(8)
    }
}

impl QueueServiceLaw {
    pub fn validate(&self) -> Result<()> {
        let event_mass: f64 = self.events.iter().map(|row| row.probability).sum();
        if !super::model::is_sha256(&self.market_parameters_sha256)
            || !(self.expected_seconds.is_finite() && self.expected_seconds > 0.0)
            || !(self.in_flight_seconds.is_finite() && self.in_flight_seconds >= 0.0)
            || !(event_mass <= 1.0 + self.events.len() as f64 * f64::EPSILON)
            || self.events.iter().any(|row| row.trade.is_some_and(|(aggressor, _)| !matches!(aggressor, -1 | 1))
                || row.shift.is_some_and(|(side, _)| !matches!(side, -1 | 1))
                || !(row.probability.is_finite() && row.probability >= 0.0)
                || !(row.elapsed_seconds.is_finite() && row.elapsed_seconds >= 0.0)
                || !(row.support_upper_seconds.is_finite() && row.support_upper_seconds >= row.elapsed_seconds)
                || !row.mark_change_ticks.is_finite()
                || !row.excitation_ticks.is_finite() || !row.carried_ticks.is_finite())
        {
            return Err("invalid queue service law".into());
        }
        Ok(())
    }
}

/// The point rejection share of a new Post (#407 K2): rejections over the
/// durable own attempts. None before the first attempt: the design gives no
/// public prior for it (§229: no p0 from a support midpoint).
pub(super) fn point_post_rejection(execution: &ExecutionLaw) -> Option<f64> {
    let evidence = &execution.evidence;
    (evidence.attempts > 0 && evidence.rejections <= evidence.attempts)
        .then(|| evidence.rejections as f64 / evidence.attempts as f64)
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

/// The regenerative cycle of one reference quote (#407 K5, final design
/// §9): from the no-order state, Post, then the published continuation
/// policy of `queue_continuation` (Keep at the own touch, Cancel on an
/// own-side touch change, the Cancel's flight included) until the order is
/// gone and no command is pending. Every quantity is from the one kernel
/// that also gives the live queue value U: the rows of the reference
/// review, the point Post rejection share ρ and the Cancel answer law.
///
/// Lot j of the order enters at position x_j = ⌈a⌉ + j. With (W, C, D, R,
/// C_R) the continuation at x_j and (K, K_C) the Cancel flight's fill law at
/// the front position j (the mixture of in-flight windows, and W, C at j
/// for the share of Cancels the law never answers):
///   `reach[j−1]` = (1 − ρ)[W + R K]          P(lot j fills in the cycle),
///   price change to the fill, filled: C + R K_C + C_R K,
///   `rest[j−1]`  = (1 − ρ)[D + (1 − W) m]     seconds lot j is unfilled while
///                                             the cycle lasts, m the mean
///                                             answered Cancel flight.
/// The cycle lasts `rest` of its last lot. The inventory is the origin plus
/// the lots filled so far, so the time at origin + s·k is rest[k] − rest[k−1]
/// (`InventoryPolicy` adds the holding reward of each from the Wait law of
/// that inventory: the same rows, by Wald's identity on the stopped sum).
/// `profit` is the fills' edge at the cut's prediction price, less fees,
/// plus the price change to each fill; `requests` the Post and the policy's
/// Cancel when an own-side change finds the order unfilled; `capital_seconds`
/// the margin of each unfilled lot over its `rest`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReferenceCycle {
    pub side: i8,
    pub reach: Vec<f64>,
    pub rest: Vec<f64>,
    pub profit: f64,
    pub requests: f64,
    pub capital_seconds: f64,
    pub seconds: f64,
    /// Bound on the time from the Post to any fill the cycle values.
    pub window_seconds: f64,
}

impl InventoryReview {
    /// The cycle of a quote of `lots` at `price` posted at this review's cut
    /// behind `ahead` lots, from `origin` lots of inventory (which sets the
    /// margin of each added lot). Unknown without a point Post rejection
    /// share, a point queue share, the Cancel answer law, or for a price
    /// behind its own touch (the published policy rests no order there).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reference_cycle(
        &mut self, execution: &ExecutionLaw, contract: &crate::contracts::Contract, side: i8, price: i64, lots: i64,
        ahead: Interval, origin: i64, maker_fee_rate: f64, work: &mut dyn SolverWork,
    ) -> Result<ReferenceCycle> {
        let count = usize::try_from(lots).ok().filter(|&count| count > 0).ok_or("reference cycle has no quantity")?;
        if if side > 0 { price < self.touch.bid_ticks } else { price > self.touch.ask_ticks } {
            return Err("Unknown: the published continuation policy rests no order behind its own touch".into());
        }
        // The policy's Cancel flight needs the Cancel answer law
        // (`ExecutionLaw::confirmation_latency`, the Cancel points). Only
        // the mass of the receding end and the flight's seconds depend on
        // it; W, C, F, D do not.
        // One source for every command law (`fill::CommandClock`), the
        // same the live scan reads.
        let clock = super::fill::CommandClock::of(execution);
        let accepted = clock.accepted()?;
        let share = execution.service_fraction_point.ok_or("Unknown: no point queue service share")?;
        let queue = ((share * ahead.upper).max(ahead.lower)).ceil();
        if !(queue.is_finite() && queue >= 0.0 && queue < (i64::MAX / 4) as f64) {
            return Err("Unknown: queue position outside the queue service law".into());
        }
        let law = self.queue_service_law(clock.in_flight_seconds()?, work)?;
        let solved = self.queue_continuation(&law, work)?;
        let table = &solved.sides[usize::from(side > 0)];
        let alive = |seconds: f64| clock.standing(super::fill::Life::Cancelling, 0.0, seconds).map(|node| node.live);
        let flight = solved.in_flight(&clock.in_flight_knots()?, &alive, 0.0)?;
        work.charge(count.saturating_mul(flight.weights.len() + 4))?;
        reserve_solver_items::<f64>(work, count.saturating_mul(2))?;
        let u = self.money_per_lot_tick;
        let s = f64::from(side);
        let edge = s * u * (self.fill_reference_ticks()? - price as f64) - maker_fee_rate * u * price as f64;
        // Over the whole cycle an accepted Post rests: its answer time only
        // delays the cycle's start, which the cycle does not carry.
        let live = accepted;
        let mut cycle = ReferenceCycle {
            side, reach: Vec::with_capacity(count), rest: Vec::with_capacity(count),
            profit: 0.0, requests: 1.0, capital_seconds: 0.0, seconds: 0.0,
            window_seconds: solved.duration_seconds + law.in_flight_seconds,
        };
        let mut previous_capital = point_capital_money(contract, self.touch.margin_mark_atoms, price, origin.unsigned_abs())?;
        let mut unfilled = 1.0;
        for j in 1..=lots {
            let lot = table.lot(queue as i64 + j);
            // The Cancel flight at the front position j.
            let front = table.lot(j);
            let (mut flown, mut flown_mark) = (flight.unanswered * front.fill, flight.unanswered * front.mark);
            for (node, &weight) in flight.weights.iter().enumerate().skip(1) {
                let (fill, mark) = table.window(node, j);
                flown += weight * fill;
                flown_mark += weight * mark;
            }
            let reach = (live * (lot.fill + lot.recede * flown)).clamp(0.0, cycle.reach.last().copied().unwrap_or(1.0));
            let rest = live * (lot.rest_seconds + (1.0 - lot.fill) * flight.seconds);
            cycle.profit += reach * edge + live * s * u * (lot.mark + lot.recede * flown_mark + lot.recede_mark * flown);
            let capital = point_capital_money(contract, self.touch.margin_mark_atoms, price, origin.unsigned_abs() + j as u64)?;
            cycle.capital_seconds += (capital - previous_capital) * rest;
            previous_capital = capital;
            cycle.reach.push(reach);
            cycle.rest.push(rest.max(cycle.rest.last().copied().unwrap_or(0.0)));
            unfilled = 1.0 - lot.fill;
        }
        // The policy's Cancel: an own-side change finds the order unfilled.
        cycle.requests += live * unfilled;
        cycle.seconds = *cycle.rest.last().ok_or("reference cycle has no quantity")?;
        if !(cycle.seconds.is_finite() && cycle.seconds > 0.0 && cycle.profit.is_finite() && cycle.capital_seconds.is_finite()) {
            return Err("Unknown: reference cycle is not finite or has no duration".into());
        }
        Ok(cycle)
    }
}

/// The point reward of one review row with the given own fills (#407 K4):
/// fills execute at the row's event, which ends the step, so the position
/// through the step is the origin q and the fills are marked with the rest
/// of the position in the prediction coordinate of `PointPrice`: its value
/// M̃ at the cut plus the row's conditional change ΔM̃:
///   profit = u[(q + ΣsF)ΔM̃ + ΣsF(M̃ − p)] − f·uΣFp,
///   path risk = u²q²·Var(t),
/// requests at the cut and capital over the row's point time. The path-risk
/// cross term 2u²E[∫Y_(s−) d[M]_s] of the fills Y is zero over the step:
/// Y_(s−) = 0 before the event (#576's `risk_per_lot`, point). Funding is
/// settled by the finite-horizon values at its own time, not in a row.
pub(super) struct PointRowReward {
    origin: i64,
    mark_ticks: f64,
    mark_change: f64,
    variance: f64,
    elapsed: f64,
    money_per_lot_tick: f64,
    maker_fee_rate: f64,
    requests: f64,
    capital_money: f64,
}

impl PointRowReward {
    #[allow(clippy::too_many_arguments)]
    fn with(
        row: &StepRow, origin: i64, variation: super::mark_risk::MarkVariation,
        money_per_lot_tick: f64, maker_fee_rate: f64, requests: f64, capital_money: f64,
    ) -> Option<Self> {
        let point = row.point?;
        let price = point.price?;
        Some(Self {
            origin, mark_ticks: price.reference_ticks,
            mark_change: price.change_ticks,
            variance: variation.point_variance(point.elapsed_seconds)?,
            elapsed: point.elapsed_seconds,
            money_per_lot_tick, maker_fee_rate, requests, capital_money,
        }).filter(|reward| capital_money.is_finite() && reward.mark_change.is_finite() && reward.variance.is_finite())
    }

    /// A waiting row of an inventory-only review: no request, no fees.
    fn of_review(review: &InventoryReview, row: &StepRow, origin: i64, capital_money: f64) -> Option<Self> {
        Self::with(
            row, origin, review.mark_variation,
            review.money_per_lot_tick, 0.0, 0.0, capital_money,
        )
    }

    /// `fills`: (side, lots, price ticks) of each own execution in the row,
    /// at the row's mean change.
    fn reward(&self, fills: &[(i8, i64, i64)]) -> ValueVector {
        self.reward_given(fills, self.mark_change)
    }

    /// The same reward in a branch whose fills fix the quantity range of the
    /// row's aggregate trade: `change` is E[ΔM̃ | that range], for the held
    /// position and the fills alike (#407 K4).
    fn reward_given(&self, fills: &[(i8, i64, i64)], change: f64) -> ValueVector {
        let u = self.money_per_lot_tick;
        let (mut net, mut edge, mut notional) = (0.0, 0.0, 0.0);
        for &(side, lots, price) in fills {
            let signed = f64::from(side) * lots as f64;
            net += signed;
            edge += signed * (self.mark_ticks - price as f64);
            notional += lots as f64 * price as f64;
        }
        let origin = self.origin as f64;
        let mut reward = ValueVector::zero();
        reward.maker_notional = Interval::point(u * notional);
        reward.profit = Interval::point(u * ((origin + net) * change + edge) - self.maker_fee_rate * u * notional);
        reward.running_risk = Interval::point(u * u * origin * origin * self.variance);
        reward.resources = [Interval::point(self.requests), Interval::point(self.capital_money * self.elapsed)];
        reward
    }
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
    /// Conditional price response at this cut's memory (K1).
    point_prices: Option<PointPrices>,
}

/// The cached response operator read at one cut: Ψ(W; h_t) and the pieces
/// each row combines. No matrix exponential is formed here: `price` composes
/// one response row from the operator's cached nodes per review row.
struct PointPrices {
    source: crate::joint::response::PriceResponse,
    operator: std::sync::Arc<crate::joint::response::ResponseOperator>,
    beta: Vec<f64>,
    /// W, seconds.
    seconds: f64,
    mid_ticks: f64,
    /// Ψ(W; h_t), ticks.
    base_ticks: f64,
    /// Per channel, the quantity law weighted by the class jump d_i(S) and
    /// by the class strength ḡ_i(S).
    quantity: Vec<[ServicePmf; 2]>,
}

impl PointPrices {
    /// None (Unknown) without a response published for this market law
    /// whose cached nodes cover the review horizon.
    fn new(input: &KernelInput<'_>) -> Option<Self> {
        let source = input.price_response?;
        if source.market_parameters_sha256 != input.law.parameters_sha256 {
            return None;
        }
        let seconds = input.horizon_seconds;
        let operator = source.operator(&input.law.parameters).ok()?;
        let beta = input.law.parameters.beta.clone();
        let mut row = vec![0.0; operator.dimension()];
        operator.response_row(seconds, &mut row).ok()?;
        let base_ticks = operator.decayed(&row, input.memory_h, &beta, 0.0).ok()?;
        let mid_ticks = (input.touch.bid_ticks as f64 + input.touch.ask_ticks as f64) / 2.0;
        let quantity = input.law.parameters.channels.iter().enumerate().map(|(channel, law)| {
            let pmf = AggregateQuantityLaw::new(&law.marks).ok()?.point_pmf();
            source.class_of(channel, 1)?;
            let class = |lots: i64| source.class_of(channel, lots).copied();
            Some([
                pmf.weighted(|lots| class(lots).map_or(0.0, |class| class.jump_ticks)),
                pmf.weighted(|lots| class(lots).map_or(0.0, |class| class.excitation_strength)),
            ])
        }).collect::<Option<Vec<_>>>()?;
        base_ticks.is_finite().then(|| Self {
            source: source.clone(), operator, beta, seconds, mid_ticks, base_ticks, quantity,
        })
    }

    fn matches(&self, input: &KernelInput<'_>) -> bool {
        input.price_response == Some(&self.source) && input.horizon_seconds == self.seconds
    }

    fn price(
        &self, memory_h: &[Vec<f64>], touch: &Touch, row: &StepRow, elapsed: f64, scratch: &mut Vec<f64>,
    ) -> Result<PointPrice> {
        scratch.resize(self.operator.dimension(), 0.0);
        self.operator.response_row((self.seconds - elapsed).max(0.0), scratch)?;
        let memory = self.operator.decayed(scratch, memory_h, &self.beta, elapsed)? - self.base_ticks;
        let (excitation_ticks, carried_ticks, change_ticks) = match (row.event, row.aggregate_channel) {
            (EventTag::AggregateTrade { .. }, Some(channel)) => {
                let [jump, strength] = self.quantity.get(channel).ok_or("price response lacks the row's channel")?;
                let excitation = self.operator.excited(scratch, channel, &self.beta)?;
                // The mean over the quantity law: the measures at S ≥ 1.
                (excitation, memory, jump.tail(1) + strength.tail(1) * excitation + memory)
            }
            (EventTag::AggregateTrade { .. }, None) => return Err("aggregate trade row lacks its channel".into()),
            (EventTag::TouchShift { .. }, _) => {
                let shift = ((row.bid_after_ticks + row.ask_after_ticks) - (touch.bid_ticks + touch.ask_ticks)) as f64 / 2.0;
                (0.0, shift + memory, shift + memory)
            }
            (EventTag::Horizon, _) => (0.0, memory, memory),
        };
        if !(change_ticks.is_finite() && excitation_ticks.is_finite() && carried_ticks.is_finite()) {
            return Err("conditional price response overflow".into());
        }
        Ok(PointPrice { change_ticks, reference_ticks: self.mid_ticks + self.base_ticks, excitation_ticks, carried_ticks })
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
            point: PointHazards::new(input, &baseline_points, &coefficient_points),
            point_cache: std::collections::HashMap::new(),
            point_prices: PointPrices::new(input),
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
            && match &self.point_prices {
                Some(prices) => prices.matches(input),
                None => PointPrices::new(input).is_none(),
            }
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

    fn review_rows_at_service(
        &mut self, input: &KernelInput<'_>, earliest_deadline: f64,
        include_structural_execution: bool, work: &mut dyn SolverWork,
    ) -> Result<Vec<StepRow>> {
        input.validate()?;
        if !self.matches(input) {
            return Err("kernel input does not share the review's market state".into());
        }
        let horizon = input.horizon_seconds;
        let service_fraction = input.execution.service_fraction;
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
        });
        // The conditional price of every point row at this cut's memory.
        if let Some(prices) = &self.point_prices {
            work.charge(rows.len().saturating_mul(prices.operator.work()))?;
            let mut scratch = Vec::new();
            for index in 0..rows.len() {
                let Some(elapsed) = rows[index].point.map(|point| point.elapsed_seconds) else { continue };
                let price = prices.price(&self.memory_h, &input.touch, &rows[index], elapsed, &mut scratch)?;
                if let Some(point) = rows[index].point.as_mut() {
                    point.price = Some(price);
                }
            }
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
        Ok(Self { marks: marks.clone() })
    }

}

impl AggregateQuantityLaw {
    /// P(Q ≥ threshold) of the same fitted quantity law, evaluated as a
    /// point: uniform mass within each bin and the geometric tail.
    fn point_tail(&self, threshold: i64) -> f64 {
        if threshold <= 1 {
            return 1.0;
        }
        let mut weight = 0.0;
        let mut total = self.marks.tail_probability;
        for bin in &self.marks.bins {
            total += bin.probability;
            let first = threshold.max(bin.lower);
            if first <= bin.upper {
                let count = (i128::from(bin.upper) - i128::from(first) + 1) as f64;
                let size = (i128::from(bin.upper) - i128::from(bin.lower) + 1) as f64;
                weight += bin.probability * count / size;
            }
        }
        if self.marks.tail_probability > 0.0 {
            let exponent = threshold.saturating_sub(self.marks.tail_start).max(0);
            weight += self.marks.tail_probability * (1.0 - self.marks.tail_success).powf(exponent as f64);
        }
        if total > 0.0 { (weight / total).clamp(0.0, 1.0) } else { 0.0 }
    }

    /// The probability mass behind `point_tail`: P(S ≥ t) = Σ_{k≥t} P(S = k)
    /// for t ≥ 2, and S ≥ 1 (bins start at 1 or later, the tail past them).
    fn point_pmf(&self) -> ServicePmf {
        let total = self.marks.tail_probability + self.marks.bins.iter().map(|bin| bin.probability).sum::<f64>();
        if !(total > 0.0) {
            // `point_tail` is then 0 from 2 on: S = 1.
            return ServicePmf { bins: vec![(1, 1, 1.0)], tail: None };
        }
        let bins = self.marks.bins.iter().filter(|bin| bin.probability > 0.0).map(|bin| {
            let size = (i128::from(bin.upper) - i128::from(bin.lower) + 1) as f64;
            (bin.lower, bin.upper, bin.probability / size / total)
        }).collect();
        let tail = (self.marks.tail_probability > 0.0).then(|| (
            self.marks.tail_start,
            self.marks.tail_probability * self.marks.tail_success / total,
            1.0 - self.marks.tail_success,
        ));
        ServicePmf { bins, tail }
    }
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
