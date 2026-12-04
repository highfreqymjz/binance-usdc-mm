//! The review kernel (final design §7, K3): the joint law of one review
//! step from a committed cut.
//!
//! The step ends at the first of: a public aggregate trade on either side
//! (the marked QR-Hawkes channels, with the analytic memory decaying over
//! the step), an observable change of the external touch, or the review
//! horizon. Each row is one of those events in one time bucket, with its
//! probability and conditional time from the point first-arrival integrals
//! of its own hazard, the touch it leaves and its conditional price change.
//! The rows are one normalized law: nothing here is an enclosure, and a cut
//! whose hazards the evidence does not identify has no rows (Unknown).
//! Commands stand on the rows by `fill::CommandClock`; own fills follow
//! from the queue tails of the row's trade; what an order is worth after
//! the row is the queue continuation solved on the same rows.
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_buffers, reserve_solver_items};
use super::market::Touch;
use super::model::{ExecutionLaw, MarketLaw};
use super::reward::ValueVector;
use crate::Result;
use serde::{Deserialize, Serialize};

/// The cut a review is formed at: the committed market state and the laws
/// in force (final design §4).
#[derive(Clone)]
pub struct KernelInput<'a> {
    pub now_ns: u64,
    pub law: &'a MarketLaw,
    pub execution: &'a ExecutionLaw,
    /// Hawkes memory coordinates at the cut, h[channel][basis].
    pub memory_h: &'a [Vec<f64>],
    /// Baseline covariates at the cut.
    pub features: &'a [f64],
    pub touch: Touch,
    /// Review horizon of the local event law, in seconds.
    pub horizon_seconds: f64,
    /// Money of one lot moving one tick.
    pub money_per_lot_tick: f64,
    /// Maker fee as a fraction of notional; negative is a rebate.
    /// Conditional mark variance rate, ticks²/s.
    pub mark_variation: super::mark_risk::MarkVariation,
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

/// One row of a review: one public event in one time bucket of the step, or
/// nothing by the horizon, under the point conditional law (#407 K1/K3).
/// Its probability and conditional elapsed time are the point first-arrival
/// integrals of its own hazard over the bucket.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct StepRow {
    pub event: EventTag,
    /// The bucket [start, end) of the event's time after the cut, seconds;
    /// the horizon itself for the row on which nothing happened.
    pub time_support_seconds: Interval,
    pub aggregate_channel: Option<usize>,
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
    pub point: PointRow,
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
    /// Rejection support of a new Post at the frozen execution and market cut.
    post_rejection: Option<super::fill::PostRejectionSupport>,
    /// `first_touch` by (side, time), shared by the cycles.
    touches: std::collections::HashMap<(i8, u64), f64>,
}

impl InventoryReview {
    pub(crate) fn new(
        input: &KernelInput<'_>, operating_end_ns: u64, review_end_ns: u64, work: &mut dyn SolverWork,
    ) -> Result<Self> {
        if review_end_ns > operating_end_ns || review_end_ns.checked_sub(input.now_ns)
            .is_none_or(|duration| duration == 0 || duration as f64 / 1e9 != input.horizon_seconds)
        {
            return Err("inventory review deadline differs from its kernel horizon".into());
        }
        work.reserve(0)?;
        let mut kernel = InventoryReviewKernel::new(input, work)?;
        let rows = kernel.review_rows(input, work)?;
        Ok(Self {
            rows,
            kernel,
            market_parameters_sha256: input.law.parameters_sha256.clone(),
            touch: input.touch.clone(),
            money_per_lot_tick: input.money_per_lot_tick,
            mark_variation: input.mark_variation,
            queue_law: None,
            post_rejection: None,
            touches: std::collections::HashMap::new(),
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
        for row in &self.rows {
            let point = row.point;
            let value = PointRowReward::of_review(self, row, lots, capital_money)
                .ok_or("Unknown: the waiting review lacks its point reward")?.reward();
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
        for row in &self.rows {
            rows.push(self.live_row(row, row.point)?);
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
        let mut rows = Vec::with_capacity(self.rows.len());
        for index in 0..self.rows.len() {
            let row = &self.rows[index];
            let support = row.time_support_seconds;
            let point = match row.event {
                // Nothing by `seconds`: the truncated branch.
                EventTag::Horizon => PointRow { probability: survival, elapsed_seconds: seconds, price: None },
                _ if support.upper <= seconds => {
                    rows.push(self.live_row(row, row.point)?);
                    continue;
                }
                _ if support.lower >= seconds => continue,
                _ => self.row_piece(index, support.lower, seconds, work)?,
            };
            if !(point.probability > 0.0) {
                continue;
            }
            let price = self.row_price(index, point.elapsed_seconds, work)?;
            let row = &self.rows[index];
            let mut live = self.live_row(row, PointRow { price: Some(price), ..point })?;
            live.support_upper_seconds = seconds;
            if live.at_deadline {
                live.support_lower_seconds = seconds;
            }
            rows.push(live);
        }
        Self::normalized(rows)
    }

    /// Row `index` with its event in [a, b) ⊂ its bucket: the point
    /// first-arrival mass of its own hazard there (with the row's published
    /// touch-outcome share of a trade, or up share of a shift) and the
    /// conditional mean time, without its price. The rows of a bucket share
    /// the integral (`InventoryReviewKernel::point_integrals`).
    fn row_piece(&mut self, index: usize, a: f64, b: f64, work: &mut dyn SolverWork) -> Result<PointRow> {
        let row = self.rows.get(index).ok_or("review row outside the review")?;
        let (event, channel, measure) = (row.event, row.aggregate_channel, row.measure);
        let spread = self.touch.spread_ticks();
        let integrals = self.kernel.point_integrals(a, b, work)?
            .ok_or("Unknown: live review has no point hazards")?;
        Ok(match (event, channel) {
            (EventTag::AggregateTrade { .. }, Some(channel)) => {
                let whole = PointIntegrals::row(
                    integrals.channels.get(channel).ok_or("review row channel outside the market law")?, a, b,
                );
                // The row's touch outcome keeps its published share.
                let share = measure.and_then(|measure| self.kernel.point_prices.as_ref()
                    .and_then(|prices| prices.branch_mass.get(measure).copied()))
                    .ok_or("Unknown: no joint law of the service quantity and its marks")?;
                PointRow { probability: whole.probability * share, ..whole }
            }
            (EventTag::TouchShift { side, up }, _) => {
                let side_index = usize::from(side < 0);
                let up_share = if spread <= 1 { 0.0 } else {
                    self.kernel.point.as_ref().map(|point| point.up_fraction[side_index])
                        .ok_or("Unknown: live review has no point hazards")?
                };
                let whole = PointIntegrals::row(&integrals.shifts[side_index], a, b);
                PointRow { probability: whole.probability * if up { up_share } else { 1.0 - up_share }, ..whole }
            }
            _ => return Err("review row lacks its event source".into()),
        })
    }

    /// An upper bound on the probability that a review event touches a
    /// resting order of `side` within `seconds` of the cut: a same-price
    /// trade on its side or a change of its own touch. The step's first
    /// event is a touching one with F_t(s) = P(τ ≤ s, touching) and an other
    /// one with F_o(s); after an other event the next step starts afresh, so
    /// P(touched by s) ≤ F_t(s) + F_o(s)·P(touched by s) gives
    /// F_t(s)/(1 − F_o(s)) (infinite when F_o(s) = 1). The masses are the
    /// point integrals of each row up to s (`row_piece`). A removal of a lot
    /// ahead, the order's own, is added by the caller (λs).
    fn first_touch(&mut self, side: i8, seconds: f64, work: &mut dyn SolverWork) -> Result<f64> {
        let key = (side, seconds.to_bits());
        if let Some(&bound) = self.touches.get(&key) {
            return Ok(bound);
        }
        let total: f64 = self.rows.iter().map(|row| row.point.probability).sum();
        if !(total.is_finite() && total > 0.0) {
            return Err("Unknown: live review has no point probability mass".into());
        }
        work.charge(self.rows.len())?;
        let (mut touching, mut other) = (0.0_f64, 0.0_f64);
        for index in 0..self.rows.len() {
            let (event, support, whole) = (self.rows[index].event, self.rows[index].time_support_seconds, self.rows[index].point);
            let mass = if support.upper <= seconds {
                whole.probability
            } else if event == EventTag::Horizon || support.lower >= seconds {
                0.0
            } else {
                self.row_piece(index, support.lower, seconds, work)?.probability
            };
            let touches = match event {
                EventTag::AggregateTrade { aggressor } => aggressor == -side,
                EventTag::TouchShift { side: shifted, .. } => shifted == side,
                EventTag::Horizon => false,
            };
            if touches { touching += mass } else { other += mass }
        }
        let (touching, other) = (touching / total, other / total);
        let bound = if other < 1.0 { touching / (1.0 - other) } else { f64::INFINITY };
        if bound.is_nan() {
            return Err("Unknown: the first-touch bound is not a number".into());
        }
        reserve_solver_items::<((i8, u64), f64)>(work, 1)?;
        self.touches.insert(key, bound);
        Ok(bound)
    }

    /// The review's step law as pieces for `keep_tail_bound`: each row's
    /// time bucket cut at the calendar nodes, each piece its exact point
    /// mass (normalized, `row_piece`), its upper end, the row's side of a
    /// touch change (bid 1, ask −1) and whether it is a trade.
    fn step_pieces(&mut self, calendar: &[f64], work: &mut dyn SolverWork) -> Result<Vec<StepPiece>> {
        let total: f64 = self.rows.iter().map(|row| row.point.probability).sum();
        if !(total.is_finite() && total > 0.0) {
            return Err("Unknown: live review has no point probability mass".into());
        }
        let mut steps = Vec::new();
        for index in 0..self.rows.len() {
            let row = &self.rows[index];
            let (event, support, whole, touch_changed) = (row.event, row.time_support_seconds, row.point, row.touch_changed);
            let ends = |side: i8| match event {
                EventTag::TouchShift { side: shifted, .. } => shifted == side,
                EventTag::AggregateTrade { aggressor } => aggressor == -side && touch_changed,
                EventTag::Horizon => false,
            };
            let ends = [ends(-1), ends(1)];
            let mut points: Vec<f64> = calendar.iter().copied().filter(|&node| node > support.lower && node < support.upper).collect();
            if event == EventTag::Horizon || points.is_empty() {
                steps.push(StepPiece { mass: whole.probability / total, upper: support.upper, ends });
                continue;
            }
            reserve_solver_items::<StepPiece>(work, points.len() + 1)?;
            points.push(support.lower);
            points.push(support.upper);
            points.sort_by(f64::total_cmp);
            points.dedup();
            for pair in points.windows(2) {
                let piece = self.row_piece(index, pair[0], pair[1], work)?;
                steps.push(StepPiece { mass: piece.probability / total, upper: pair[1], ends });
            }
        }
        Ok(steps)
    }

    /// The conditional price of row `index` at an event `elapsed` seconds
    /// after the cut (`PointPrices::price`, with the row's touch outcome).
    fn row_price(&self, index: usize, elapsed: f64, work: &mut dyn SolverWork) -> Result<PointPrice> {
        let row = self.rows.get(index).ok_or("review row outside the review")?;
        let prices = self.kernel.point_prices.as_ref()
            .ok_or("Unknown: live review row lacks its conditional price response")?;
        work.charge(prices.response.len())?;
        let mut price = prices.price(&self.kernel.memory_h, &self.touch, row, elapsed)?;
        if let Some(measure) = row.measure {
            price.change_ticks = prices.branch_impact.get(measure)
                .ok_or("price response lacks the row's channel")?.tail(0) + price.carried_ticks;
        }
        Ok(price)
    }

    /// The step's time law as the calendar collocation reads it
    /// (`StepTimeLaw`), handed to `run`: each row's first-arrival density
    /// λ_r(t)S(t) at any time t of its bucket (its own hazard at t, with
    /// the row's published touch-outcome share of a trade, or up share of a
    /// shift, as `row_piece` integrates it) with the row's price at t
    /// (`row_price`), normalized as `live_point_rows` normalizes the rows;
    /// the row on which nothing happens by the horizon as its atom. The
    /// rows of every bucket of one source share its density, so the law is
    /// smooth across the buckets.
    fn with_time_law<R>(&self, scale: f64, run: impl FnOnce(&StepTimeLaw<'_>) -> Result<R>) -> Result<R> {
        let point = self.kernel.point.as_ref().ok_or("Unknown: live review has no point hazards")?;
        let prices = self.kernel.point_prices.as_ref()
            .ok_or("Unknown: live review row lacks its conditional price response")?;
        let total: f64 = self.rows.iter().map(|row| row.point.probability).sum();
        if !(total.is_finite() && total > 0.0) {
            return Err("Unknown: live review has no point probability mass".into());
        }
        let spread = self.touch.spread_ticks();
        let horizon = self.rows.iter().map(|row| row.time_support_seconds.upper).fold(0.0, f64::max);
        let price_at = |row: &StepRow, seconds: f64| -> Result<PointPrice> {
            let mut price = prices.price(&self.kernel.memory_h, &self.touch, row, seconds)?;
            if let Some(measure) = row.measure {
                price.change_ticks = prices.branch_impact.get(measure)
                    .ok_or("price response lacks the row's channel")?.tail(0) + price.carried_ticks;
            }
            Ok(price)
        };
        let density = |seconds: f64, out: &mut Vec<CalendarPiece>| -> Result<()> {
            let survival = point.survival(seconds) / total;
            for (index, row) in self.rows.iter().enumerate() {
                let support = row.time_support_seconds;
                if row.event == EventTag::Horizon || !(support.lower <= seconds && seconds < support.upper) {
                    continue;
                }
                let rate = match (row.event, row.aggregate_channel) {
                    (EventTag::AggregateTrade { .. }, Some(channel)) if channel < point.baseline.len() => {
                        let share = row.measure.and_then(|measure| prices.branch_mass.get(measure).copied())
                            .ok_or("Unknown: no joint law of the service quantity and its marks")?;
                        point.rate(channel, seconds) * share
                    }
                    (EventTag::TouchShift { side, up }, _) => {
                        let side_index = usize::from(side < 0);
                        let up_share = if spread <= 1 { 0.0 } else { point.up_fraction[side_index] };
                        point.shift[side_index] * if up { up_share } else { 1.0 - up_share }
                    }
                    _ => return Err("review row lacks its event source".into()),
                };
                if rate > 0.0 {
                    let price = price_at(row, seconds)?;
                    out.push(CalendarPiece {
                        row: index, mass: rate * survival, seconds,
                        change_ticks: price.change_ticks, carried_ticks: price.carried_ticks,
                    });
                }
            }
            Ok(())
        };
        let survival = |seconds: f64| point.survival(seconds) / total;
        let mut atoms = Vec::new();
        // |carried| ≤ |Ψ(L; h_t)| + Σ |cᵀΦ(L)·h|, and a row's change is its
        // carried part plus a constant of the row.
        let decays = prices.beta.len();
        let carried_bound = prices.base_ticks.abs() + self.kernel.memory_h.iter().enumerate()
            .map(|(j, channel)| channel.iter().enumerate().map(|(k, held)| (prices.response[j * decays + k] * held).abs()).sum::<f64>())
            .sum::<f64>();
        let mut constant = 0.0_f64;
        for (index, row) in self.rows.iter().enumerate() {
            let price = row.point.price.ok_or("Unknown: live review row lacks its conditional price response")?;
            constant = constant.max((price.change_ticks - price.carried_ticks).abs());
            if row.event == EventTag::Horizon && row.point.probability > 0.0 {
                atoms.push(CalendarPiece {
                    row: index, mass: row.point.probability / total, seconds: row.time_support_seconds.upper,
                    change_ticks: price.change_ticks, carried_ticks: price.carried_ticks,
                });
            }
        }
        let rate_bound = (point.baseline.iter().sum::<f64>() + point.coefficients.iter().flatten().map(|value| value.abs()).sum::<f64>()
            + point.shift[0] + point.shift[1]) / total;
        run(&StepTimeLaw {
            scale, horizon, rate_bound, change_bound: carried_bound + constant,
            survival: &survival, density: &density, atoms,
        })
    }

    /// Stage-1 comparison of the calendar collocation with the node
    /// brackets of `law`'s calendar (removed with the brackets): the
    /// collocation on [0, last node] at doubling orders, against the
    /// brackets at their own nodes over the positions the cycles read.
    fn compare_collocation(
        &self, law: &QueueServiceLaw, request: &CalendarRequest<'_>, work: &mut dyn SolverWork,
    ) -> Result<()> {
        let Some(bracketed) = law.calendar.0.as_ref().and_then(|held| held.solved.get()) else { return Ok(()) };
        let nodes = law.calendar.seconds().to_vec();
        let Some(&last) = nodes.last() else { return Ok(()) };
        let prices = self.kernel.point_prices.as_ref()
            .ok_or("Unknown: the queue continuation has no joint law of the service quantity and its marks")?;
        let target = request.refine.unwrap_or(request.stop_target);
        let mut removal = law.removal;
        removal.position_limits = request.need;
        for order in [8_usize, 16, 32, 64] {
            let started = std::time::Instant::now();
            let before = work.remaining();
            let tables = self.with_time_law(law.expected_seconds, |time| {
                let grid = CalendarGrid::new(time.scale, vec![0.0, last], order, 0)?;
                [-1_i8, 1].iter().zip(request.need).map(|(&side, need)| calendar_collocation(
                    side, &law.events, time, &grid, &prices.branch_service, &prices.branch_impact, &prices.branch_abs_impact,
                    &removal, need, None, work,
                )).collect::<Result<Vec<_>>>()
            })?;
            let took = started.elapsed();
            let (mut reached, mut limit_error, mut outside, mut half_width, mut off_middle) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
            let mut all_kinds = [0.0_f64; CAL_KINDS];
            let mut uncut = 0.0_f64;
            for (index, table) in tables.iter().enumerate() {
                for &(first, upper) in request.reads[index] {
                    for x in first..=upper.min(table.positions as i64) {
                        let (error, whole) = table.error(x)?;
                        for kind in [CAL_FILL, CAL_IMPROVE, CAL_RECEDE] {
                            reached = reached.max(error[kind]);
                            limit_error = limit_error.max(whole[kind]);
                        }
                        for kind in 0..CAL_KINDS {
                            all_kinds[kind] = all_kinds[kind].max(error[kind]);
                        }
                        let lot = bracketed.sides[index].lot(x)?;
                        let whole_law = table.limit(x)?;
                        uncut = uncut.max((whole_law[CAL_FILL] - lot.fill).abs()).max((whole_law[CAL_RECEDE] - lot.recede).abs());
                        for (g, &v) in nodes.iter().enumerate() {
                            let [low, high] = bracketed.sides[index].calendar_bracket(g + 1, x)?;
                            let value = table.at(v, x)?;
                            for kind in [CAL_FILL, CAL_REST, CAL_IMPROVE, CAL_RECEDE] {
                                let size = if kind == CAL_REST { v } else { 1.0 };
                                outside = outside.max((low[kind] - value[kind]) / size).max((value[kind] - high[kind]) / size);
                                half_width = half_width.max((high[kind] - low[kind]) / 2.0 / size);
                                off_middle = off_middle.max(((high[kind] + low[kind]) / 2.0 - value[kind]).abs() / size);
                            }
                        }
                    }
                }
            }
            eprintln!("calendar collocation: order {order}, {} nodes to {last:.3} s, positions ask {} bid {}, error bound over the read positions {reached:.3e} (limit {limit_error:.3e}; kinds {:?}), parts: defect {:.3e} quadrature {:.3e} left out {:.3e}; against the {}-node brackets: outside by {outside:.3e}, bracket half width {half_width:.3e}, bracket middle off by {off_middle:.3e}; limit against the uncut tables {uncut:.3e}; {:.2} s, work {}",
                tables[0].seconds().len(), tables[0].positions, tables[1].positions,
                all_kinds.map(|error| format!("{error:.2e}")),
                tables.iter().map(|table| table.defect).fold(0.0, f64::max), tables.iter().map(|table| table.quadrature).fold(0.0, f64::max),
                tables.iter().map(|table| table.left_out).fold(0.0, f64::max), nodes.len(), took.as_secs_f64(), before.saturating_sub(work.remaining()));
            if reached <= target {
                break;
            }
        }
        Ok(())
    }

    /// The pieces of every row's event time at each calendar node v_g
    /// (`QueueCalendar`): the row's bucket within [0, v_g] cut at the points
    /// v_g − v_h (h = 0..g, v_0 = 0), each piece with its exact point mass
    /// and conditional mean time (`row_piece`), normalized as
    /// `live_point_rows` normalizes the rows. A piece's remaining time
    /// v_g − t then lies in one cell between adjacent nodes, where the
    /// tables are linear, so reading them at the piece's mean time is exact.
    /// Work: one quadrature per piece (shared through the integral cache).
    /// The pieces of each calendar node, in node order, until `deadline` or
    /// the solver's resources stop them: then the nodes computed so far and
    /// `true` (the cycles carry their truncation only up to the last of
    /// them, and the calendar values count every later end at the largest
    /// value range, `calendar::calendar_values`).
    ///
    /// A row's pieces are taken in time order; once what is left of the row
    /// before v_g is below the resolution of its mass (ε times it, or
    /// MIN_POSITIVE/ε), the rest is one piece at its own mean time, and its
    /// mass, which the reading of that piece may misplace, is the node's
    /// resolution (the second vector, normalized; with the mass the
    /// quadratures left out, `InventoryReviewKernel::omitted`).
    fn calendar_pieces(&mut self, calendar: &[f64], work: &mut dyn SolverWork) -> Result<(Vec<Vec<CalendarPiece>>, Vec<f64>)> {
        let total: f64 = self.rows.iter().map(|row| row.point.probability).sum();
        if !(total.is_finite() && total > 0.0) {
            return Err("Unknown: live review has no point probability mass".into());
        }
        work.charge(calendar.len().saturating_mul(self.rows.len() + calendar.len()))?;
        let mut nodes = Vec::with_capacity(calendar.len());
        let mut resolution = vec![0.0_f64; calendar.len()];
        for (g, &v) in calendar.iter().enumerate() {
            let cuts: Vec<f64> = std::iter::once(0.0).chain(calendar[..=g].iter().copied()).map(|node| v - node).collect();
            reserve_solver_items::<CalendarPiece>(work, self.rows.len().saturating_add(cuts.len().saturating_mul(16)))?;
            let mut pieces = Vec::new();
            for index in 0..self.rows.len() {
                let (event, support, whole) = (self.rows[index].event, self.rows[index].time_support_seconds, self.rows[index].point);
                if event == EventTag::Horizon {
                    // Nothing by the review's horizon: one time, counted once v reaches it.
                    if support.upper <= v && whole.probability > 0.0 {
                        let price = whole.price.ok_or("Unknown: live review row lacks its conditional price response")?;
                        pieces.push(CalendarPiece {
                            row: index, mass: whole.probability / total, seconds: support.upper,
                            change_ticks: price.change_ticks, carried_ticks: price.carried_ticks,
                        });
                    }
                    continue;
                }
                if support.lower >= v {
                    continue;
                }
                let end = support.upper.min(v);
                let mut points: Vec<f64> = cuts.iter().copied().filter(|&cut| cut > support.lower && cut < end).collect();
                if points.is_empty() && end == support.upper {
                    if whole.probability > 0.0 {
                        let price = whole.price.ok_or("Unknown: live review row lacks its conditional price response")?;
                        pieces.push(CalendarPiece {
                            row: index, mass: whole.probability / total, seconds: whole.elapsed_seconds,
                            change_ticks: price.change_ticks, carried_ticks: price.carried_ticks,
                        });
                    }
                    continue;
                }
                points.push(support.lower);
                points.push(end);
                points.sort_by(f64::total_cmp);
                points.dedup();
                // The row before v: its mass and first moment, to tell what
                // the pieces taken so far leave of it.
                let span = self.row_piece(index, support.lower, end, work)?;
                let (span_mass, span_moment) = (span.probability, span.probability * span.elapsed_seconds);
                let floor = (f64::EPSILON * span_mass).max(f64::MIN_POSITIVE / f64::EPSILON);
                let (mut taken, mut taken_moment) = (0.0_f64, 0.0_f64);
                for (at, pair) in points.windows(2).enumerate() {
                    let left = span_mass - taken;
                    if at > 0 && left <= floor {
                        // The rest of the row, below its resolution: one piece.
                        if left > 0.0 {
                            let seconds = ((span_moment - taken_moment) / left).clamp(pair[0], end);
                            let price = self.row_price(index, seconds, work)?;
                            pieces.push(CalendarPiece {
                                row: index, mass: left / total, seconds,
                                change_ticks: price.change_ticks, carried_ticks: price.carried_ticks,
                            });
                        }
                        resolution[g] += floor / total;
                        break;
                    }
                    let piece = self.row_piece(index, pair[0], pair[1], work)?;
                    if piece.probability > 0.0 {
                        taken += piece.probability;
                        taken_moment += piece.probability * piece.elapsed_seconds;
                        let price = self.row_price(index, piece.elapsed_seconds, work)?;
                        pieces.push(CalendarPiece {
                            row: index, mass: piece.probability / total, seconds: piece.elapsed_seconds,
                            change_ticks: price.change_ticks, carried_ticks: price.carried_ticks,
                        });
                    }
                }
            }
            nodes.push(pieces);
        }
        // Every row mass and piece is within what the quadratures left out.
        let omitted = self.kernel.omitted / total;
        for value in &mut resolution {
            *value += omitted;
        }
        Ok((nodes, resolution))
    }

    /// The command nodes of `rows` (those of `live_point_rows` or
    /// `live_point_rows_until`) under `clock` (final design §6: the delay
    /// integral on the nodes of the actual law, computed once and shared).
    pub(super) fn command_nodes(
        &mut self, clock: &super::fill::CommandClock<'_>, rows: &[LivePointRow], work: &mut dyn SolverWork,
    ) -> Result<CommandNodes> {
        reserve_solver_items::<(RowSource, f64, f64)>(work, rows.len())?;
        let frames: Vec<_> = rows.iter().map(|row| (row.source, row.support_lower_seconds, row.support_upper_seconds)).collect();
        self.command_nodes_of(clock, &frames, 0.0, work)
    }

    /// Upper bound on E[(receipt - review).max(0); rejected]. At time t,
    /// unacknowledged rejection and an already completed review can share
    /// at most min(P(rejected, receipt > t), P(review <= t)) mass. The row
    /// lower endpoints bound the latter CDF from above. Integrate the
    /// envelope over the merged knots without multiplying the marginals.
    /// Past the last published receipt the outstanding rejections are the
    /// settlement clock's unrolled remainder (#409 M4): their receipts come
    /// at most `post_answer_tail_seconds` after the cut on average, so they
    /// add at most their mass times that less the last receipt.
    pub(super) fn post_refusal_tail_seconds(
        clock: &super::fill::CommandClock<'_>, rows: &[LivePointRow], work: &mut dyn SolverWork,
    ) -> Result<f64> {
        let receipts = clock.closed_post_refusals()?;
        let rejection = clock.post_rejection().share.upper;
        if rejection == 0.0 {
            return Ok(0.0);
        }
        let count = rows.len().saturating_add(receipts.len());
        work.charge(count.saturating_mul(1 + count.max(1).ilog2() as usize))?;
        reserve_solver_items::<(f64, f64)>(work, rows.len())?;
        let mut starts: Vec<_> = rows.iter().map(|row| (row.support_lower_seconds, row.probability)).collect();
        starts.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
        let mut starts = starts.into_iter().peekable();
        let (mut from, mut review_mass, mut answered, mut bound) = (0.0, 0.0_f64, 0.0, 0.0_f64);
        for receipt in receipts {
            let outstanding = (rejection - answered).next_up().max(0.0);
            while let Some((seconds, probability)) = starts.next_if(|(seconds, _)| *seconds <= receipt.seconds) {
                let duration = (seconds - from).next_up();
                bound = (bound + (duration * outstanding.min(review_mass)).next_up()).next_up();
                review_mass = (review_mass + probability).next_up().min(1.0);
                from = seconds;
            }
            let duration = (receipt.seconds - from).next_up();
            bound = (bound + (duration * outstanding.min(review_mass)).next_up()).next_up();
            from = receipt.seconds;
            answered = receipt.point;
        }
        let outstanding = (rejection - answered).max(0.0);
        if outstanding > 0.0 {
            let tail = (clock.post_answer_tail_seconds()? - from).max(0.0);
            bound = (bound + (outstanding * tail).next_up()).next_up();
        }
        if !bound.is_finite() {
            return Err("Unknown: Post rejection reservation tail is not finite".into());
        }
        Ok(bound)
    }

    /// `command_nodes` of a command sent `age` seconds before this review's
    /// cut and still unanswered at it (#407 K7: an order in flight at the
    /// cut): each node conditioned on no answer by `age`, against the row's
    /// own time law shifted by the age.
    pub(super) fn command_nodes_at_age(
        &mut self, clock: &super::fill::CommandClock<'_>, rows: &[LivePointRow], age: f64, work: &mut dyn SolverWork,
    ) -> Result<CommandNodes> {
        if !(age.is_finite() && age >= 0.0) {
            return Err("command age is not a time".into());
        }
        reserve_solver_items::<(RowSource, f64, f64)>(work, rows.len())?;
        let frames: Vec<_> = rows.iter().map(|row| (row.source, row.support_lower_seconds, row.support_upper_seconds)).collect();
        self.command_nodes_of(clock, &frames, age, work)
    }

    /// `frames`: (source, start, end) of each row's time bucket, `age` the
    /// time the command was sent before the cut. A command
    /// law F steps at its retained answer times s_i; over a row whose event
    /// time τ lies in [a, b) with first-arrival mass m(a, x) on [a, x),
    ///   E[F(age + τ) | row] = Σ_i ΔF_i P(τ ≥ s_i − age | row),
    ///   P(τ ≥ s | row) = 1 for s ≤ a, 0 for s ≥ b, 1 − m(a, s)/m(a, b) between:
    /// the point integrals of the row's own hazard at the law's steps, so
    /// the command competes with the public event inside the bucket by the
    /// model's density there, not at the bucket's mean time. Inside a bucket
    /// m(a, s) accumulates over the pieces between consecutive steps, each
    /// piece integrated once and shared by every row of the bucket (exact to
    /// the quadrature's tolerance, no interpolation). Work: one quadrature
    /// per step inside a bucket, and per row and command life one pass over
    /// the answer law (`CommandClock::points`).
    fn command_nodes_of(
        &mut self, clock: &super::fill::CommandClock<'_>, frames: &[(RowSource, f64, f64)], age: f64, work: &mut dyn SolverWork,
    ) -> Result<CommandNodes> {
        use super::fill::Life;
        let steps = clock.step_seconds();
        // The row time at which each step is reached: s_i − age.
        let points: Vec<f64> = steps.iter().map(|&step| step - age).collect();
        work.charge(frames.len().saturating_mul(steps.len().saturating_add(4)))?;
        // The four lives below: per row, at most four passes over an answer
        // law (`CommandClock::node`), each walking the steps once.
        work.charge(frames.len().saturating_mul(16).saturating_mul(clock.points().saturating_add(steps.len()).saturating_add(1)))?;
        let mass = |integrals: &PointIntegrals, source: RowSource| -> Result<f64> {
            Ok(match source {
                RowSource::Channel(channel) => integrals.channels.get(channel)
                    .ok_or("review row channel outside the market law")?.0,
                RowSource::Shift(side) => integrals.shifts.get(side).ok_or("review row shift outside the market law")?.0,
                RowSource::Deadline => return Err("the deadline has no arrival mass".into()),
            })
        };
        // Per bucket (start, end): the cumulative integrals at each step
        // strictly inside it, and over the whole bucket.
        let mut buckets: Vec<(f64, f64, Vec<(f64, PointIntegrals)>, PointIntegrals)> = Vec::new();
        for &(source, start, end) in frames {
            if source == RowSource::Deadline || buckets.iter().any(|bucket| bucket.0 == start && bucket.1 == end) {
                continue;
            }
            let inside: Vec<f64> = points.iter().copied().filter(|&point| point > start && point < end).collect();
            reserve_solver_items::<f64>(work, inside.len().saturating_mul(self.kernel.channels + 2))?;
            let mut cumulative: Vec<(f64, PointIntegrals)> = Vec::with_capacity(inside.len());
            let mut running: Option<PointIntegrals> = None;
            let mut from = start;
            for &step in &inside {
                let piece = self.kernel.point_integrals(from, step, work)?
                    .ok_or("Unknown: live review has no point hazards")?;
                let total = match running.take() { Some(sum) => sum.plus(&piece), None => piece };
                cumulative.push((step, total.clone()));
                running = Some(total);
                from = step;
            }
            let whole = self.kernel.point_integrals(start, end, work)?
                .ok_or("Unknown: live review has no point hazards")?;
            buckets.push((start, end, cumulative, whole));
        }
        // P(τ ≥ s_i − age | row) per row, aligned with `steps`.
        reserve_solver_items::<f64>(work, frames.len().saturating_mul(steps.len()))?;
        let mut reached: Vec<Vec<f64>> = Vec::with_capacity(frames.len());
        for &(source, start, end) in frames {
            let bucket = buckets.iter().find(|bucket| bucket.0 == start && bucket.1 == end);
            let whole = match bucket {
                Some(bucket) if source != RowSource::Deadline => mass(&bucket.3, source)?,
                _ => 0.0,
            };
            let mut row = Vec::with_capacity(steps.len());
            for &step in &points {
                row.push(if step <= start {
                    1.0
                } else if step >= end || source == RowSource::Deadline || !(whole > 0.0) {
                    0.0
                } else {
                    let cumulative = &bucket.ok_or("command node lost its bucket")?.2;
                    let at = cumulative.partition_point(|(held, _)| *held < step);
                    let (_, integrals) = cumulative.get(at).ok_or("command node lost its step")?;
                    (1.0 - mass(integrals, source)? / whole).clamp(0.0, 1.0)
                });
            }
            reached.push(row);
        }
        // Each law's retained times are among `steps`, read in increasing
        // order within one pass over a law: a cursor walks `steps` along a
        // pass and starts again at the next pass (an earlier time).
        let nodes = |life: Life| -> Result<Vec<super::fill::Standing>> {
            reached.iter().map(|row| {
                let cursor = std::cell::Cell::new(0usize);
                clock.standing_over(life, age, &|step| {
                    let mut at = cursor.get();
                    if at >= steps.len() || steps[at] > step {
                        at = 0;
                    }
                    while at < steps.len() && steps[at] < step {
                        at += 1;
                    }
                    cursor.set(at);
                    if at < steps.len() && steps[at] == step { row[at] } else { 0.0 }
                })
            }).collect()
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
        if aggressor.is_some() && row.measure.is_none() {
            return Err("Unknown: no joint law of the service quantity and its marks".into());
        }
        Ok(LivePointRow {
            probability: point.probability,
            elapsed_seconds: point.elapsed_seconds,
            support_lower_seconds: row.time_support_seconds.lower,
            support_upper_seconds: row.time_support_seconds.upper,
            source: RowSource::of(row)?,
            at_deadline: row.event == EventTag::Horizon,
            aggressor,
            measure: row.measure.filter(|_| aggressor.is_some()),
            touch_changed: row.touch_changed,
            price_change_ticks: price.change_ticks,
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
    /// the reference so the live decision only reads it: every positive-mass
    /// row as the queue continuation reads it, the longest command flight
    /// the continuation has to cover (`in_flight_seconds`, the support of
    /// the Cancel and Amend answer laws), and that continuation solved here
    /// (on the Learner thread) and carried in memory only. Built once per
    /// review: the reference cycles and the publication share it.
    ///
    /// `removal` is the released law of the queue ahead leaving without a
    /// trade, `own_lots` the largest own order (its lots never cancel),
    /// `level_lots` the others' displayed lots at the touch and
    /// `position_limits` the deepest queue position, per ask (0) and bid
    /// (1), that the continuation has to cover: the displayed depth.
    ///
    /// The continuation ends at `deadline` (the reference solve's stage for
    /// it) where it has reached: deeper positions are incomplete, never a
    /// failed law.
    ///
    /// With `calendar`, the law also carries the calendar the reference's
    /// cycles are cut at (`CalendarRequest`), its nodes chosen here from the
    /// truncation law itself. The first nodes are the previous calendar's,
    /// then the review's expected row time doubling to the horizon (from it
    /// without a previous one); they stop at the first node at which every
    /// cycle's running mass is within the stop target
    /// (`model_cycle_running_bound`: the Keep phase by v less the flights'
    /// settling time, plus the Cancels never answered). Without a
    /// refinement target that one solve is the calendar. With one, the
    /// previous calendar's cells are first merged where together they moved
    /// no more than it (when that calendar met its own), and every cell over
    /// which some lot's law (filled, ended by an own-side change, resting)
    /// moves by more is halved and the calendar solved again, until no cell
    /// does, a cell is too narrow to halve in binary64 (a jump of the time
    /// law, kept whole), or the next solve does not fit: its memory
    /// (`calendar_solve_bytes`, admitted before it runs) or its work and
    /// time (the last measured solve scaled by the estimates' ratio). The
    /// last finished one is kept, its cells' changes published
    /// (`QueueCalendar::cells`); a first calendar that does not fit has its
    /// cells merged in pairs until it does.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn queue_service_law(
        &mut self, in_flight_seconds: f64, removal: &super::model::QueueRemovalLaw, own_lots: i64,
        level_lots: [i64; 2], position_limits: [i64; 2], calendar: Option<CalendarRequest<'_>>, execution: &ExecutionLaw,
        deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueServiceLaw>> {
        let released = removal;
        let removal = QueueContinuationRemoval {
            // `per_lot_second` is by bid (0), ask (1).
            per_lot_rates: [removal.per_lot_second[1], removal.per_lot_second[0]],
            ahead_odds: removal.ahead_odds,
            level_lots,
            own_lots,
            position_limits,
        };
        if let Some(law) = self.queue_law.as_ref().filter(|law| law.in_flight_seconds == in_flight_seconds
            && law.removal == removal && law.calendar.answers(calendar.as_ref()))
        {
            return Ok(std::sync::Arc::clone(law));
        }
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
            removal,
            calendar: QueueCalendar::default(),
            continuation: SolvedContinuation::default(),
        };
        let mut law = law;
        law.validate()?;
        // The tables without the calendar's, to the displayed depth.
        self.solve_queue_continuation(&law, law.removal.position_limits, deadline, false, work)?;
        if let Some(request) = calendar {
            if !(request.horizon.is_finite() && request.horizon > 0.0)
                || !(request.stop_target.is_finite() && request.stop_target > 0.0)
                || request.refine.is_some_and(|target| !(target.is_finite() && target > 0.0))
            {
                return Err("invalid calendar request".into());
            }
            // The first nodes: the previous calendar's (`CalendarRequest::
            // previous`) within the horizon, two cells merged where together
            // they moved no more than the target there, and the horizon;
            // without one, the review's expected row time doubling to the
            // horizon. Its cells too narrow to halve (a jump of the time law:
            // a step at a fixed time) stay whole.
            // The positions whose nodes are solved: each read range reaching
            // down by the most lots removal takes ahead of its first by the
            // last node (the binomial window's largest count; the cycles have
            // ended there but for the target), merged.
            let ranges_by = |last_node: f64, work: &mut dyn SolverWork| -> Result<[Vec<(i64, i64)>; 2]> {
            let mut solved_ranges: [Vec<(i64, i64)>; 2] = [Vec::new(), Vec::new()];
            for (index, side) in [-1_i8, 1].into_iter().enumerate() {
                let mut ranges: Vec<(i64, i64)> = Vec::with_capacity(request.reads[index].len());
                for &(first, last) in request.reads[index] {
                    if !(1 <= first && first <= last) {
                        return Err("invalid calendar read range".into());
                    }
                    let ahead = (first - 1 - own_lots).max(0);
                    let rate = released.ahead_rate(side, ahead, level_lots[index]);
                    let (window, _, steps) = binomial_window(ahead.unsigned_abs(), -(-rate * last_node).exp_m1(), f64::EPSILON);
                    work.charge(steps)?;
                    let reach = window.iter().map(|&(removed, _)| removed).max().unwrap_or(0);
                    ranges.push(((first - i64::try_from(reach).unwrap_or(i64::MAX)).max(1), last));
                }
                ranges.sort_unstable();
                let mut merged: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
                for (first, last) in ranges {
                    match merged.last_mut() {
                        Some(held) if first <= held.1 + 1 => held.1 = held.1.max(last),
                        _ => merged.push((first, last)),
                    }
                }
                solved_ranges[index] = merged;
            }
            Ok(solved_ranges)
            };
            let reads = [request.reads[0].to_vec(), request.reads[1].to_vec()];
            let mut irreducible: std::collections::HashSet<u64> = std::collections::HashSet::new();
            let mut nodes: Vec<f64> = Vec::new();
            if let Some(previous) = request.previous.and_then(|calendar| calendar.0.as_ref()) {
                // Cells are merged only when refining, and only from a
                // calendar that met its own refinement target (its changes
                // then bound the merged cells'); otherwise it is renewed as
                // it stands.
                let met = request.refine.is_some() && request.previous.and_then(QueueCalendar::reached)
                    .zip(previous.refine).is_some_and(|(reached, target)| reached <= target);
                let changes = if met { previous.cells.get().map_or(&[][..], Vec::as_slice) } else { &[][..] };
                let merge_target = request.refine.unwrap_or(0.0);
                let mut held = 0.0_f64;
                for (index, &v) in previous.seconds.iter().enumerate().filter(|&(_, &v)| v < request.horizon) {
                    let here = changes.get(index).copied().unwrap_or(f64::INFINITY);
                    let next = changes.get(index + 1).copied().unwrap_or(f64::INFINITY);
                    let jumps = previous.irreducible.get().is_some_and(|cells| cells.contains(&v.to_bits()));
                    if held + here + next <= merge_target && !jumps {
                        held += here;
                        continue;
                    }
                    held = 0.0;
                    nodes.push(v);
                    if jumps {
                        irreducible.insert(v.to_bits());
                    }
                }
            }
            // Past the previous calendar's last node (or from the review's
            // expected row time e without one), doubling below the horizon:
            // each cell then holds about as many of the step's events as all
            // those below it, and the stop test finds its node wherever this
            // cut's cycles end.
            let mut node = nodes.last().map_or(law.expected_seconds, |&last| 2.0 * last);
            while node.is_finite() && node > 0.0 && node < request.horizon {
                nodes.push(node);
                node *= 2.0;
            }
            nodes.push(request.horizon);
            reserve_solver_items::<f64>(work, nodes.len().saturating_mul(4))?;
            let mut kept: Option<std::sync::Arc<CalendarLaw>> = None;
            let (mut rounds, mut stopped) = (0_usize, "every cell within the target");
            // The last solve's measured cost against its estimate.
            let mut measured: Option<(f64, f64, std::time::Duration)> = request.previous
                .and_then(|calendar| calendar.0.as_ref()).and_then(|previous| previous.cost.get().copied());
            loop {
                // Per node, the bound on a model cycle still running
                // (`model_cycle_running_bound`), and on the Keep phase itself by v,
                // per side.
                let running = self.model_cycle_running_bound(execution, in_flight_seconds, &nodes, work)?;
                let stop = running.iter().position(|&left| left <= request.stop_target);
                nodes.truncate(stop.map_or(nodes.len(), |at| at + 1));
                let steps = self.step_pieces(&nodes, work)?;
                work.charge(nodes.len().saturating_mul(steps.len()).saturating_mul(8 * f64::MANTISSA_DIGITS as usize))?;
                let solved_ranges = ranges_by(*nodes.last().ok_or("calendar lost its nodes")?, work)?;
                // The solve's memory, admitted before it runs: its tables
                // and histories to the positions asked for, beside the last
                // finished calendar still held (`calendar_solve_bytes`).
                let held = kept.as_ref().map_or(0, |kept| self.calendar_solve_bytes(in_flight_seconds, kept.seconds.len(), request.need));
                let bytes = self.calendar_solve_bytes(in_flight_seconds, nodes.len(), request.need).saturating_add(held);
                // Its work and time, from the last solve's measured cost
                // scaled by the estimates' ratio (`queue_continuation_work`).
                let estimate = self.queue_continuation_work(in_flight_seconds, nodes.len(), request.need, released, own_lots, level_lots)
                    .unwrap_or(f64::INFINITY);
                let affordable = measured.is_none_or(|(charged, estimated, took)| {
                    let scale = estimate / estimated;
                    charged * scale <= work.remaining() as f64
                        && deadline.is_none_or(|end| took.mul_f64(scale.min(f64::from(u32::MAX))) <= end.saturating_duration_since(std::time::Instant::now()))
                });
                if !affordable {
                    // Past the first calendar, keep the last finished one;
                    // before it, merge the cells in pairs (the jumps kept)
                    // until the solve fits.
                    if kept.is_some() || nodes.len() <= 1 {
                        stopped = "the next solve's work or time";
                        break;
                    }
                    let mut coarser = Vec::with_capacity(nodes.len() / 2 + 1);
                    for (index, &v) in nodes.iter().enumerate() {
                        if index % 2 == 1 || index + 1 == nodes.len() || irreducible.contains(&v.to_bits()) {
                            coarser.push(v);
                        }
                    }
                    if coarser.len() == nodes.len() {
                        stopped = "the first solve's work or time, its cells merged as far as they go";
                        break;
                    }
                    nodes = coarser;
                    continue;
                }
                match reserve_solver_buffers(work, &[(bytes, 1)]) {
                    Ok(()) => {}
                    Err(reason) if super::inventory::solver_resource_exhausted(&reason) => {
                        stopped = "the next solve's memory";
                        break;
                    }
                    Err(reason) => return Err(reason),
                }
                let keep_tails: Vec<[f64; 2]> = nodes.iter()
                    .map(|&v| [keep_tail_bound(&steps, -1, v), keep_tail_bound(&steps, 1, v)]).collect();
                let running = running[..nodes.len()].to_vec();
                let (pieces, resolution) = self.calendar_pieces(&nodes, work)?;
                let attempt = std::sync::Arc::new(CalendarLaw {
                    horizon: request.horizon, need: request.need, stop_target: request.stop_target, refine: request.refine,
                    reads: reads.clone(), solved_ranges: solved_ranges.clone(), seconds: nodes.clone(), pieces, resolution, keep_tails, running, cells: std::sync::OnceLock::new(),
                    irreducible: std::sync::OnceLock::new(), cost: std::sync::OnceLock::new(), solved: SolvedContinuation::default(),
                });
                law.calendar = QueueCalendar(Some(std::sync::Arc::clone(&attempt)));
                let (before, started) = (work.remaining(), std::time::Instant::now());
                rounds += 1;
                let solved = match self.solve_queue_continuation(&law, request.need, deadline, true, work) {
                    Ok(solved) => solved,
                    Err(reason) if super::inventory::solver_resource_exhausted(&reason) => {
                        stopped = "the solver's resources inside a solve";
                        break;
                    }
                    Err(reason) => return Err(reason),
                };
                if solved.ended_by_budget || !(0..2).all(|side| solved.sides[side].covers(request.need[side])) {
                    stopped = "a solve that ended short of its positions";
                    break;
                }
                measured = Some((before.saturating_sub(work.remaining()) as f64, estimate, started.elapsed()));
                let _ = attempt.cost.set(measured.unwrap_or_default());
                let cells = calendar_cell_changes(&solved, request.need, request.reads, work)?;
                // Without a refinement target the one solve is the calendar.
                let split: Vec<bool> = cells.iter().zip(&nodes)
                    .map(|(&change, v)| request.refine.is_some_and(|target| change > target) && !irreducible.contains(&v.to_bits()))
                    .collect();
                let _ = attempt.cells.set(cells.clone());
                let _ = attempt.irreducible.set(irreducible.clone());
                kept = Some(attempt);
                if !split.contains(&true) {
                    break;
                }
                // Halve each such cell (the first from 0); one too narrow to
                // halve in binary64 is a jump of the time law, kept whole.
                let mut refined = Vec::with_capacity(nodes.len() * 2);
                let mut below = 0.0_f64;
                for (&v, &halve) in nodes.iter().zip(&split) {
                    let middle = below + (v - below) / 2.0;
                    if halve {
                        if middle > below && middle < v {
                            refined.push(middle);
                        } else {
                            irreducible.insert(v.to_bits());
                        }
                    }
                    refined.push(v);
                    below = v;
                }
                if refined.len() == nodes.len() {
                    stopped = "cells too narrow to halve (jumps)";
                    break;
                }
                reserve_solver_items::<f64>(work, refined.len())?;
                nodes = refined;
            }
            // The last finished calendar; without one, the first attempt
            // (its tables end where the budget did: Unknown past them).
            if let Some(kept) = kept {
                law.calendar = QueueCalendar(Some(kept));
            }
            self.compare_collocation(&law, &request, work)?;
            if request.refine.is_none() && rounds == 1 && stopped == "every cell within the target" {
                stopped = "its one solve (no refinement asked)";
            }
            let solved_positions = law.calendar.solved_ranges()
                .map(|ranges| ranges.iter().map(|&(first, last)| last - first + 1).sum::<i64>());
            eprintln!("queue calendar: {} nodes to {:.3} s, nodes solved at positions ask {} bid {}, reached {:?} for the refinement target {:.3e}, {rounds} solves, stopped by {stopped}",
                law.calendar.seconds().len(), law.calendar.seconds().last().copied().unwrap_or(0.0),
                solved_positions[0], solved_positions[1], law.calendar.reached(), request.refine.unwrap_or(f64::NAN));
        }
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
        self.solve_queue_continuation(law, law.removal.position_limits, None, false, work)
    }

    /// The queue continuation of `law` covering at least the queue positions
    /// `need` (ask, bid) the current cut needs: the one held with the law
    /// when it covers them, or solved again to the deeper of its limits and
    /// `need` and kept with the law in its place (#407 K2/K6). The table is
    /// a function of the law, so a deeper one agrees with the shallower one
    /// on every position both hold. The live decision's tables carry no
    /// calendar (it reads none).
    pub(crate) fn queue_continuation_covering(
        &self, law: &QueueServiceLaw, need: [i64; 2], work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueContinuationLaw>> {
        self.solve_queue_continuation(law, need, None, false, work)
    }

    /// `queue_continuation_covering` with the calendar tables of the law's
    /// calendar (`QueueCalendar`), for the reference's cycles: held in the
    /// calendar's own slot, to the positions `need` only (a node at x reads
    /// the positions up to x, never deeper ones). Without a calendar it is
    /// the plain one.
    pub(crate) fn queue_continuation_calendar(
        &self, law: &QueueServiceLaw, need: [i64; 2], work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueContinuationLaw>> {
        self.solve_queue_continuation(law, need, None, law.calendar.0.is_some(), work)
    }

    fn solve_queue_continuation(
        &self, law: &QueueServiceLaw, need: [i64; 2], deadline: Option<std::time::Instant>, calendar: bool,
        work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueContinuationLaw>> {
        let slot = match &law.calendar.0 {
            Some(held) if calendar => &held.solved,
            _ => &law.continuation,
        };
        let (held, attempted) = slot.state();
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
            // The calendar's tables run to the positions asked for; the
            // others to the displayed depth at least.
            let floor = if calendar { 0 } else { removal.position_limits[side] };
            removal.position_limits[side] = floor.max(need[side])
                .max(held.as_ref().map_or(0, |solved| solved.sides[side].positions as i64));
        }
        let started = std::time::Instant::now();
        let budget = work.remaining();
        let prices = self.kernel.point_prices.as_ref()
            .ok_or("Unknown: the queue continuation has no joint law of the service quantity and its marks")?;
        // The rows carry the live measures (channel and touch outcome).
        slot.attempt(removal.position_limits);
        let (seconds, pieces, resolution, keep_tails, ranges) = if calendar {
            (law.calendar.seconds(), law.calendar.pieces(), law.calendar.resolution(), law.calendar.keep_tails(), law.calendar.solved_ranges())
        } else {
            (&[][..], &[][..], &[][..], &[][..], [&[][..], &[][..]])
        };
        let solved = queue_continuation(
            &law.events, law.in_flight_seconds, seconds, pieces, resolution, keep_tails, ranges,
            &prices.branch_service, &prices.branch_impact, &prices.branch_abs_impact,
            &removal, deadline, work,
        )?;
        let charged = budget.saturating_sub(work.remaining());
        static LAST_LOG_SECONDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now_seconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs());
        if calendar || now_seconds.saturating_sub(LAST_LOG_SECONDS.load(std::sync::atomic::Ordering::Relaxed)) >= 60 {
            LAST_LOG_SECONDS.store(now_seconds, std::sync::atomic::Ordering::Relaxed);
            eprintln!("queue continuation: positions ask {} bid {}, longest mean fill time {:.3} s, own-touch change per event ask {:?} bid {:?} (improve, recede), {} in-flight windows to {:.4} s, {} calendar nodes, solve {:.2} ms, work {charged} (positions' convolutions {}, uncut and window reads {}, calendar gathering {}, calendar reads {})",
                solved.sides[0].positions, solved.sides[1].positions, solved.fill_seconds,
                solved.sides[0].ends, solved.sides[1].ends, solved.windows.len() - 1, law.in_flight_seconds,
                seconds.len(), started.elapsed().as_secs_f64() * 1e3,
                solved.work_parts[0], solved.work_parts[1], solved.work_parts[2], solved.work_parts[3]);
        }
        Ok(slot.install(std::sync::Arc::new(solved)))
    }

    /// Per elapsed time v of `seconds` (increasing, positive), an upper
    /// bound on the probability that a reference order (either side, any
    /// position, from its Post at the cut) has not regenerated by v.
    ///
    /// The real order differs from the model cycle, which starts at the
    /// Post (`TruncationError` (5), #659): it is settled at its answer s_P,
    /// rejected (the cycle has ended) or accepted (it rests from s_P on at
    /// the queue it then finds). The model cycle's tail bound
    /// (`model_cycle_running_bound`: the Keep phase over this review's
    /// step law, the Cancel flights' settling and the Cancels never
    /// answered) holds from any queue position and any start time under the
    /// review, so for every a < v
    ///   P(running at v) ≤ P(s_P > a) + model(v − a),
    /// with P(s_P > a) = 1 − R(a) read from the Post settlement clock R
    /// (`CommandClock::post_answer_clock`, every outcome) within its
    /// published discretization, and past R's last point by Markov's
    /// inequality on the unsettled remainder's mean settlement time. The
    /// bound takes the least over a ∈ {0}, R's points and, past them, v
    /// less the asked time below it, all below v. In [0, 1] and
    /// nonincreasing in v. Work: the model bound at every shifted time.
    pub(crate) fn cycle_running_bound(
        &mut self, execution: &ExecutionLaw, in_flight_seconds: f64, seconds: &[f64], work: &mut dyn SolverWork,
    ) -> Result<Vec<f64>> {
        if seconds.iter().any(|v| !(v.is_finite() && *v > 0.0)) || seconds.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err("cycle running bound times are not increasing positive seconds".into());
        }
        if seconds.is_empty() {
            return Ok(Vec::new());
        }
        let clock = super::fill::CommandClock::of(execution);
        let (settled, tail_seconds) = clock.post_answer_clock()?;
        let discretization = clock.discretization()?[0];
        // The splits a: the cut (nothing settled) and the clock's points,
        // each with its bound on P(s_P > a).
        let mut splits: Vec<(f64, f64)> = std::iter::once((0.0, 1.0))
            .chain(settled.iter().map(|point| (point.seconds, (1.0 - point.point + discretization).clamp(0.0, 1.0)))).collect();
        // Past the clock's last point a_L the mass m left unsettled has a
        // mean settlement time within `tail_seconds` from the cut
        // (`ConfirmationLatencyLaw::answered_tail_seconds`), so by Markov's
        // inequality P(s_P > a) ≤ m · tail / a for a > a_L. The split there
        // is v − u for u the asked time below v, whose model bound is
        // computed anyway.
        if let (Some(tail), Some(&(last, remainder))) = (tail_seconds, splits.last()) {
            let beyond: Vec<f64> = seconds.windows(2).map(|pair| pair[1] - pair[0]).filter(|&a| a > last).collect();
            work.charge(beyond.len())?;
            reserve_solver_items::<(f64, f64)>(work, beyond.len())?;
            splits.extend(beyond.into_iter().map(|a| (a, remainder * (tail / a).min(1.0))));
        }
        // The model bound at every shifted time v − a > 0, once each.
        let count = seconds.len().saturating_mul(splits.len());
        work.charge(count)?;
        reserve_solver_items::<(f64, f64)>(work, count)?;
        let mut shifted: Vec<f64> = seconds.iter()
            .flat_map(|&v| splits.iter().map(move |&(a, _)| v - a)).filter(|&time| time > 0.0).collect();
        shifted.sort_unstable_by(f64::total_cmp);
        shifted.dedup();
        let model = self.model_cycle_running_bound(execution, in_flight_seconds, &shifted, work)?;
        let model_at = |time: f64| -> f64 {
            if time <= 0.0 { 1.0 } else { shifted.binary_search_by(|probe| probe.total_cmp(&time)).map_or(1.0, |at| model[at]) }
        };
        let mut least = 1.0_f64;
        Ok(seconds.iter().map(|&v| {
            let bound = splits.iter().filter(|&&(a, _)| a < v)
                .map(|&(a, unsettled)| unsettled + model_at(v - a))
                .fold(1.0_f64, f64::min);
            least = least.min(bound.clamp(0.0, 1.0));
            least
        }).collect())
    }

    /// The model cycle's part of `cycle_running_bound`: from its Post, its
    /// Keep phase not over by v less the flights' settling time, or its
    /// Cancel never answered. The calendar's stop node reads it: the
    /// truncation's own error carries the real order's difference
    /// (`TruncationError` (5)).
    fn model_cycle_running_bound(
        &mut self, execution: &ExecutionLaw, in_flight_seconds: f64, seconds: &[f64], work: &mut dyn SolverWork,
    ) -> Result<Vec<f64>> {
        if seconds.iter().any(|v| !(v.is_finite() && *v > 0.0)) || seconds.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err("cycle running bound times are not increasing positive seconds".into());
        }
        if seconds.is_empty() {
            return Ok(Vec::new());
        }
        let (settling, unanswered) = cycle_settling(execution, in_flight_seconds)?;
        let steps = self.step_pieces(seconds, work)?;
        work.charge(seconds.len().saturating_mul(steps.len()).saturating_mul(8 * f64::MANTISSA_DIGITS as usize))?;
        reserve_solver_items::<f64>(work, seconds.len())?;
        Ok(running_bounds(&steps, seconds, settling, unanswered))
    }

    /// The bytes a calendar solve holds (`queue_continuation`): per position
    /// asked for (`need`, both sides) and serving measure, every table's
    /// series (four words an entry, allocated once) and, with removal, the
    /// convolutions kept for the later positions' reads (the uncut 12, each
    /// window 5, each node 12 per bracket).
    fn calendar_solve_bytes(&self, in_flight_seconds: f64, months: usize, need: [i64; 2]) -> usize {
        let measures = self.kernel.point_prices.as_ref().map_or(0, |prices| prices.branch_service.len());
        let windows = if in_flight_seconds > 0.0 {
            1 + ARRIVAL_BOUNDARIES_NS.iter().filter(|&&ns| (ns as f64 / 1e9) < in_flight_seconds).count()
        } else {
            0
        };
        let tables = WINDOWS + WINDOW_TABLES * windows + CALENDAR * months;
        let history = 12 + 5 * (windows + 1) + 2 * CAL_CONVOLVED * (months + 1);
        let positions: usize = need.iter().map(|&deepest| deepest.max(0) as usize).sum();
        positions.saturating_mul(measures).saturating_mul(4 * tables + history).saturating_mul(std::mem::size_of::<f64>())
    }

    /// The work `reference_cycle` charges for a quote of `lots` behind
    /// `ahead` lots, with the Cancel flight of `in_flight_seconds` and the
    /// calendar nodes `calendar` (those a queue service law chose:
    /// `QueueCalendar::seconds`), as its own charges: the flight and front reads, the Post's touch
    /// bounds (each a pass over the rows, the first cycle of a side),
    /// and `truncated_cycle` (its double loop over nodes and cells, a
    /// flight per distinct unsettled time since a change, the Keep reads
    /// and the terminal flights). Not the calendar solve
    /// (`queue_continuation_work`).
    pub(crate) fn reference_cycle_work(
        &self, execution: &ExecutionLaw, in_flight_seconds: f64, calendar: &[f64], lots: i64, ahead: i64,
    ) -> Result<f64> {
        let clock = super::fill::CommandClock::of(execution);
        let knots = clock.in_flight_knots()?;
        let search = (usize::BITS - clock.points().leading_zeros()) as usize + 1;
        let windows = if in_flight_seconds > 0.0 {
            2 + ARRIVAL_BOUNDARIES_NS.iter().filter(|&&ns| (ns as f64 / 1e9) < in_flight_seconds).count()
        } else {
            1
        };
        let count = usize::try_from(lots.max(0)).map_err(|_| "reference cycle quantity overflow")?;
        let mut total = knots.len().saturating_mul(search * 3).saturating_add(count.saturating_mul(windows + 4)) as f64;
        // The cycle per first row of the review (`reference_cycle`): each
        // lot through the row (`QueueContinuation::row_step`) over the
        // removal ahead until the row's time, at the deepest lot and the
        // faster side, a serving row's reads of its quantity law; the
        // branch itself.
        if let Some(law) = &self.queue_law {
            let removable = (ahead + lots - law.removal.own_lots).max(0);
            let rate = (0..2).map(|side| law.removal.per_lot_rate(side, removable)).fold(0.0_f64, f64::max);
            let n = u64::try_from(removable).unwrap_or(0);
            let service = self.kernel.point_prices.as_ref()
                .map_or(1, |prices| prices.branch_service.iter().map(QueueContinuation::work).max().unwrap_or(1));
            for row in law.events.iter().filter(|row| row.probability > 0.0) {
                let removed = -(-rate * row.elapsed_seconds).exp_m1();
                let (weights, _, steps) = binomial_window(n, removed, f64::EPSILON / row.probability.max(f64::EPSILON));
                let reads = if row.trade.is_some() { service } else { 1 };
                total += (count * (weights.len() * reads + steps + 2) + 4 * (count + 1)) as f64;
            }
        }
        let months = calendar.len();
        if months == 0 {
            return Ok(total);
        }
        let rows = self.rows.len();
        let posts = clock.post_answers(1.0)?.0.len();
        total += ((posts + months) * rows * (2 * KRONROD_NODES.len())) as f64;
        total += (months * (months + 1)) as f64 * ((count + 2) * (count + 2) * 4) as f64;
        let flight_work = ((knots.len() + windows + 2) * 3 * ((count + 2) * 8 + search)) as f64;
        let settled_at = knots.last().copied().unwrap_or(0.0).max(in_flight_seconds);
        let nodes: Vec<f64> = std::iter::once(0.0).chain(calendar.iter().copied()).collect();
        let mut unsettled: Vec<u64> = Vec::new();
        let mut settled = 0_usize;
        for g in 1..=months {
            for h in 0..=g {
                let theta = nodes[g] - nodes[h];
                if theta > settled_at { settled += 1 } else { unsettled.push(theta.to_bits()) }
            }
        }
        unsettled.sort_unstable();
        unsettled.dedup();
        total += (unsettled.len() + 1) as f64 * flight_work + (settled * (count + 2) * 16) as f64;
        let answers = knots.len();
        total += ((months + 1) * (count + 1) * (CALENDAR + 6) + months * (answers + 1) * (count + 1) * 4) as f64;
        total += (ahead.max(0) as f64 + lots as f64) * 2.0;
        Ok(total)
    }

    /// Rows of the review: the work of one Wait law, and of reading the
    /// review once for a quote's cycle.
    pub(crate) fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// The work a queue continuation charges (`queue_continuation`), as an
    /// estimate of its own charges: with `months` = 0 the tables without a
    /// calendar of `queue_service_law` to `position_limits`; with `months`
    /// calendar nodes the calendar's tables of `queue_continuation_calendar`
    /// to the positions a cycle reads (`position_limits` = its `need`).
    /// Per position its convolutions, the whole and window groups' reads
    /// over their removal mixtures (`binomial_window`, each row at its own
    /// time), and per calendar node its pieces' gathering and each
    /// bracket's reads; the positions in doubling ranges, each at its
    /// deepest. None without the joint law.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn queue_continuation_work(
        &self, in_flight_seconds: f64, months: usize, position_limits: [i64; 2], removal: &super::model::QueueRemovalLaw,
        own_lots: i64, level_lots: [i64; 2],
    ) -> Option<f64> {
        let prices = self.kernel.point_prices.as_ref()?;
        let nodes = if in_flight_seconds > 0.0 {
            1 + ARRIVAL_BOUNDARIES_NS.iter().filter(|&&ns| (ns as f64 / 1e9) < in_flight_seconds).count()
        } else {
            0
        };
        let measures: usize = prices.branch_service.iter().map(ServicePmf::work).sum();
        let convolutions = if months > 0 { 12 + 5 * nodes + 2 * CAL_CONVOLVED * months } else { 8 + 3 * nodes };
        let longest = self.rows.iter().map(|row| row.time_support_seconds.upper).fold(0.0, f64::max);
        let m = prices.branch_service.len();
        let per_read = 8 * m + 16;
        let tables = WINDOWS + WINDOW_TABLES * nodes + CALENDAR * months;
        let mut total = 0.0;
        for (index, (&limit, side)) in position_limits.iter().zip([-1_i8, 1]).enumerate() {
            // As `queue_continuation` charges a position: its convolutions,
            // the whole and window groups' reads over their removal
            // mixtures (each row at its own time), and per calendar node g
            // the pieces' gathering (each row cut in at most g cells) and the
            // reads of each bracket's g nodes over the widest mixture. The
            // positions in doubling ranges, each at its deepest.
            let limit = limit.max(1);
            let mut first = 1_i64;
            while first <= limit {
                let deepest = first.saturating_mul(2).saturating_sub(1).min(limit);
                let ahead = (deepest - own_lots).max(0);
                let rate = removal.ahead_rate(side, ahead, level_lots[index]);
                let width = |seconds: f64| binomial_window(ahead.unsigned_abs(), -(-rate * seconds).exp_m1(), f64::EPSILON).0.len();
                let rows: usize = self.rows.iter().map(|row| width(row.point.elapsed_seconds)).sum();
                let widest = width(longest);
                let calendar: usize = (1..=months).map(|g| {
                    let gathered = self.rows.len().saturating_mul(g).saturating_mul(widest).saturating_mul(12 * m + 6);
                    let ends = widest.saturating_mul(12 * m);
                    let reads = (2 * g).saturating_mul(widest).saturating_mul(12 * m + 12);
                    gathered.saturating_add(ends).saturating_add(reads)
                }).sum();
                let per_position = measures.saturating_mul(convolutions).saturating_add(tables)
                    .saturating_add(rows.saturating_mul(1 + nodes).saturating_mul(per_read))
                    .saturating_add(calendar);
                total += (deepest - first + 1) as f64 * per_position as f64;
                first = deepest + 1;
            }
        }
        Some(total)
    }

    /// The service quantity law of each live row measure
    /// (`LivePointRow::measure`), as probability mass (#407 K2/K6). Unknown
    /// without a released law.
    pub(super) fn service_pmfs(&self) -> Result<Vec<ServicePmf>> {
        self.kernel.point_prices.as_ref().map(|prices| prices.branch_service.clone())
            .ok_or_else(|| "Unknown: no joint law of the service quantity and its marks at this cut".into())
    }
}

/// Index of each table of a `QueueContinuation` (`queue_continuation`):
/// W, C, F, D, C_R, then (K, K_C) of each in-flight window.
pub(super) const FILL: usize = 0;
pub(super) const MARK: usize = 1;
pub(super) const FILL_SECONDS: usize = 2;
pub(super) const REST_SECONDS: usize = 3;
pub(super) const RECEDE: usize = 4;
pub(super) const RECEDE_MARK: usize = 5;
/// |C|⁺ and |C_R|⁺: C and C_R with every price change along the path taken
/// absolute (`queue_continuation`), the bounds of their reading errors.
pub(super) const ABS_MARK: usize = 6;
pub(super) const ABS_RECEDE_MARK: usize = 7;
pub(super) const WINDOWS: usize = 8;
/// Tables of each in-flight window: K, K^C, |K^C|⁺.
pub(super) const WINDOW_TABLES: usize = 3;
/// The kinds of a calendar node's tables, after the in-flight windows: the
/// lot's Keep law truncated at the node (`queue_continuation`), every one
/// nondecreasing in the node's time: A, D, E^I, E^R, and the price changes
/// split by sign, C = C⁺ − C⁻ and C^R = C^R⁺ − C^R⁻ (|C|⁺ = C⁺ + C⁻, and
/// the same for C^R).
const CAL_FILL: usize = 0;
const CAL_REST: usize = 1;
const CAL_IMPROVE: usize = 2;
const CAL_RECEDE: usize = 3;
const CAL_RISE: usize = 4;
const CAL_FALL: usize = 5;
const CAL_RECEDE_RISE: usize = 6;
const CAL_RECEDE_FALL: usize = 7;
const CAL_KINDS: usize = 8;
/// Each kind is held as a bracket of the true table: a lower table, read
/// at the node below every remaining time, then an upper one, read at the
/// node above it (`calendar_bracket`).
const CALENDAR: usize = 2 * CAL_KINDS;
/// The convolutions of each calendar node and bracket (`queue_continuation`).
const CAL_CONVOLVED: usize = 12;

/// The pieces of one calendar node of `queue_continuation` at one mean
/// time t: their masses by row class, and the nodes the remaining time
/// v − t falls between (`calendar_split`).
struct CalendarGroup {
    time: f64,
    /// Index of `time` in the side's sorted piece (or row) times.
    time_index: usize,
    split: [(usize, f64); 2],
    mass: f64,
    improve: f64,
    recede: f64,
    recede_mark: f64,
    recede_abs: f64,
    /// (mass, mass × change, mass × |change|) of the rows that leave the lot
    /// where it is, the serving trades of no ordinary quantity included.
    leave: (f64, f64, f64),
    /// Per serving measure, (mass, mass × carried, mass × |carried|) of the
    /// trades that keep the touch, and of the trades that move it (they end
    /// the order).
    serve: Vec<[f64; 3]>,
    ending: Vec<[f64; 3]>,
}

/// One piece of a review row's event time at a calendar node
/// (`InventoryReview::calendar_pieces`): the row (index into
/// `QueueServiceLaw::events`), its normalized mass on the piece, its
/// conditional mean time, and the row's price change and carried part at
/// that time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct CalendarPiece {
    pub row: usize,
    pub mass: f64,
    pub seconds: f64,
    pub change_ticks: f64,
    pub carried_ticks: f64,
}

/// The calendar nodes of a queue service law and the pieces of its rows at
/// each (`InventoryReview::calendar_pieces`). Derived from the review's
/// hazards where the reference builds the law, and used only by the
/// reference's own cycles (`ReferenceCycle::truncated`): it is not
/// serialized, so a law read back from the WAL or a checkpoint has none,
/// and the decision worker's continuation (which reads no calendar table)
/// solves without it. It takes no part in equality.
#[derive(Clone, Default)]
pub struct QueueCalendar(Option<std::sync::Arc<CalendarLaw>>);

pub(super) struct CalendarLaw {
    /// The request (`CalendarRequest`): its horizon, positions and the
    /// total variation a cell may carry.
    horizon: f64,
    need: [i64; 2],
    stop_target: f64,
    refine: Option<f64>,
    /// The nodes chosen (`InventoryReview::queue_service_law`).
    seconds: Vec<f64>,
    /// Per side, the positions the cycles read (`CalendarRequest::reads`),
    /// and those whose nodes are solved: each read reaches down by at most
    /// the lots removal takes ahead of it within the horizon
    /// (`binomial_window`), below which a node is its bracket from the
    /// uncut tables.
    reads: [Vec<(i64, i64)>; 2],
    solved_ranges: [Vec<(i64, i64)>; 2],
    pieces: Vec<Vec<CalendarPiece>>,
    /// Per node, the mass its pieces may misplace (`calendar_pieces`).
    resolution: Vec<f64>,
    /// Per node and side (ask, bid), `keep_tail_bound` at the node: the
    /// Keep phase of any lot not ended by it (`queue_continuation` clamps
    /// each node's brackets with it).
    keep_tails: Vec<[f64; 2]>,
    /// Per node, the bound on a cycle still running at it
    /// (`QueueCalendar::running`).
    running: Vec<f64>,
    /// Per cell between adjacent nodes (from 0), the largest change of a
    /// lot's law over it at the positions solved (`calendar_cell_changes`).
    cells: std::sync::OnceLock<Vec<f64>>,
    /// The cells (by their upper node's bits) too narrow to halve in
    /// binary64 while still moving more than the target: a jump of the time
    /// law, kept whole.
    irreducible: std::sync::OnceLock<std::collections::HashSet<u64>>,
    /// The solve's measured cost: (work charged, its estimate by
    /// `queue_continuation_work`, time taken).
    cost: std::sync::OnceLock<(f64, f64, std::time::Duration)>,
    /// The continuation with the calendar tables.
    solved: SolvedContinuation,
}

/// What the reference's cycles read of the calendar
/// (`InventoryReview::queue_service_law`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct CalendarRequest<'a> {
    /// The horizon, seconds after a Post: the last node.
    pub horizon: f64,
    /// The deepest queue position a reference cycle reads, per ask (0) and
    /// bid (1): the lots ahead at its Post plus its lots.
    pub need: [i64; 2],
    /// The running mass the last node may leave: the nodes stop at the
    /// first whose `model_cycle_running_bound` is within it.
    pub stop_target: f64,
    /// The total variation a cell between adjacent nodes may carry (the
    /// change over it of a lot's law: filled, ended by an improving or a
    /// receding own-side change, resting, at any position read): the cells
    /// above it are halved and the calendar solved again. None: one solve
    /// on the first nodes, no halving and no merging.
    pub refine: Option<f64>,
    /// The calendar of the reference this one renews, if any: its nodes,
    /// cells' changes and jumps start this choice, so successive choices
    /// move from one another instead of starting again.
    pub previous: Option<&'a QueueCalendar>,
    /// Per ask (0) and bid (1), the queue positions each reference cycle
    /// reads, (first, last): the lots ahead at its Post plus one, to that
    /// plus its lots less one. Empty: every position to `need`.
    pub reads: [&'a [(i64, i64)]; 2],
}

/// Per cell between adjacent calendar nodes of `solved` (from node 0, the
/// start, where every lot rests), the largest total variation between a
/// lot's law at its two nodes (filled, ended by an improving or a receding
/// own-side change, resting: the middles, `calendar_lot`) over the
/// positions the cycles read (`CalendarRequest::reads`; without them,
/// 1..=`need`) of each side.
fn calendar_cell_changes(
    solved: &QueueContinuationLaw, need: [i64; 2], reads: [&[(i64, i64)]; 2], work: &mut dyn SolverWork,
) -> Result<Vec<f64>> {
    let months = solved.calendar.len() - 1;
    // The positions read: the ranges, or every one to `need`.
    let positions: Vec<Vec<i64>> = (0..2).map(|index| if reads[index].is_empty() {
        (1..=need[index]).collect()
    } else {
        let mut held: Vec<i64> = reads[index].iter().flat_map(|&(first, last)| first..=last).collect();
        held.sort_unstable();
        held.dedup();
        held
    }).collect();
    let count: usize = positions.iter().map(Vec::len).sum();
    work.charge(count.saturating_mul(months + 1).saturating_mul(CALENDAR + 8))?;
    reserve_solver_items::<i64>(work, count)?;
    reserve_solver_items::<f64>(work, months)?;
    let mut changes = vec![0.0_f64; months];
    for (side, read) in solved.sides.iter().zip(&positions) {
        for &x in read {
            let mut below = [0.0_f64; 3];
            for (cell, change) in changes.iter_mut().enumerate() {
                let (lot, _) = calendar_lot(&side.calendar_bracket(cell + 1, x)?);
                let here = [lot.fill, lot.improve, lot.recede];
                let moved: f64 = here.iter().zip(&below).map(|(a, b)| (a - b).abs()).sum::<f64>()
                    + (here.iter().sum::<f64>() - below.iter().sum::<f64>()).abs();
                *change = change.max(moved / 2.0);
                below = here;
            }
        }
    }
    Ok(changes)
}

impl QueueCalendar {
    /// Whether this calendar was built for `request` (none for none).
    fn answers(&self, request: Option<&CalendarRequest<'_>>) -> bool {
        match (self.0.as_ref(), request) {
            (None, None) => true,
            (Some(law), Some(request)) => law.horizon == request.horizon && law.need == request.need
                && law.stop_target == request.stop_target && law.refine == request.refine && law.reads[0] == request.reads[0] && law.reads[1] == request.reads[1],
            _ => false,
        }
    }

    /// Per node v, an upper bound on the probability that a cycle (of any
    /// quote, either side, from its Post) has not regenerated by v: its
    /// order still in its Keep phase at v less the flights' settling time
    /// (`keep_tail_bound`, a Chernoff bound of the review's own step law,
    /// e^{−θ(v − s)} M_T(θ)/(1 − M_N(θ)) at its best θ: exponential in v),
    /// or its Cancel never answered (that share does not decay). It bounds
    /// the cycle's own length (every cycle has ended by v but for it) and
    /// the mass a last node leaves running; it is not a coupling of two
    /// inventories (each cycle ends at its own inventory), so it does not
    /// bound the inventory chain's mixing.
    pub fn running(&self) -> &[f64] {
        self.0.as_ref().map_or(&[], |law| law.running.as_slice())
    }

    pub(super) fn solved_ranges(&self) -> [&[(i64, i64)]; 2] {
        match self.0.as_ref() {
            Some(law) => [law.solved_ranges[0].as_slice(), law.solved_ranges[1].as_slice()],
            None => [&[], &[]],
        }
    }

    pub(super) fn keep_tails(&self) -> &[[f64; 2]] {
        self.0.as_ref().map_or(&[], |law| law.keep_tails.as_slice())
    }

    /// Per cell between adjacent nodes (from 0), the largest change of a
    /// lot's law over it (`CalendarRequest::refine`), as solved; empty
    /// where no calendar solve finished.
    pub fn cells(&self) -> &[f64] {
        self.0.as_ref().and_then(|law| law.cells.get()).map_or(&[], Vec::as_slice)
    }

    /// The precision reached: the largest change of a cell that halving
    /// can still shrink (the jumps of the time law left out). None where
    /// no calendar solve finished.
    pub fn reached(&self) -> Option<f64> {
        let law = self.0.as_ref()?;
        let cells = law.cells.get()?;
        let jumps = law.irreducible.get();
        Some(cells.iter().zip(&law.seconds)
            .filter(|(_, v)| !jumps.is_some_and(|jumps| jumps.contains(&v.to_bits())))
            .map(|(&change, _)| change).fold(0.0, f64::max))
    }

    /// The request's stop and refinement targets (`CalendarRequest`); None
    /// without a calendar.
    pub fn targets(&self) -> Option<(f64, Option<f64>)> {
        self.0.as_ref().map(|law| (law.stop_target, law.refine))
    }

    /// The calendar nodes, seconds after a quote's Post; empty without.
    pub fn seconds(&self) -> &[f64] {
        self.0.as_ref().map_or(&[], |law| law.seconds.as_slice())
    }

    pub(super) fn resolution(&self) -> &[f64] {
        self.0.as_ref().map_or(&[], |law| law.resolution.as_slice())
    }

    pub(super) fn pieces(&self) -> &[Vec<CalendarPiece>] {
        self.0.as_ref().map_or(&[], |law| law.pieces.as_slice())
    }
}

impl PartialEq for QueueCalendar {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for QueueCalendar {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "QueueCalendar({} nodes)", self.seconds().len())
    }
}

/// One calendar node v of `queue_continuation`: its pieces by time, and
/// the mass of the events after v.
struct CalendarNode {
    groups: Vec<CalendarGroup>,
    later: f64,
}

/// One piece of a review step's time law (`InventoryReview::step_pieces`).
struct StepPiece {
    mass: f64,
    upper: f64,
    /// Whether it ends the Keep phase of an ask (0) or a bid (1) order: a
    /// change of its own touch, with a trade or without.
    ends: [bool; 2],
}

/// An upper bound on the probability that a resting order of `side` has
/// not met its first own-side touch change (with a trade or without) by
/// `seconds`: the Keep phase of a cycle ends at that change if no fill
/// ends it first, and the queue ahead does not enter. The time to it is a
/// sum of review steps, a step's time at most its piece's upper end u,
/// ending (with mass M_T) or going on (M_N); so by Chernoff
///   P(T > v) ≤ inf_θ e^{−θv} M_T(θ)/(1 − M_N(θ)),  M(θ) = Σ w e^{θu},
/// over 0 ≤ θ with M_N(θ) < 1, a convex exponent searched by thirds to
/// binary64 resolution. Pieces cut at the calendar nodes (u ≤ 2t on a
/// doubling grid) keep the bound within a factor 2 of the time's scale.
fn keep_tail_bound(steps: &[StepPiece], side: i8, seconds: f64) -> f64 {
    if !(seconds > 0.0) {
        return 1.0;
    }
    let index = usize::from(side > 0);
    if !steps.iter().any(|step| step.ends[index] && step.mass > 0.0) {
        return 1.0;
    }
    let moment = |theta: f64, ends: bool| -> f64 {
        steps.iter().filter(|step| step.ends[index] == ends).map(|step| step.mass * (theta * step.upper).exp()).sum()
    };
    let exponent = |theta: f64| -> f64 {
        let going = moment(theta, false);
        if !(going < 1.0) {
            return f64::INFINITY;
        }
        -theta * seconds + moment(theta, true).ln() - (-going).ln_1p()
    };
    // An upper end of the θ with M_N(θ) < 1.
    let longest = steps.iter().map(|step| step.upper).fold(0.0, f64::max).max(f64::MIN_POSITIVE);
    let mut high = 1.0 / longest;
    while high.is_finite() && exponent(high).is_finite() {
        high *= 2.0;
    }
    let mut high = high.min(f64::MAX);
    let mut low = 0.0_f64;
    loop {
        let (left, right) = (low + (high - low) / 3.0, high - (high - low) / 3.0);
        if !(left > low && right < high) {
            break;
        }
        if exponent(left) <= exponent(right) { high = right } else { low = left }
    }
    exponent(low).min(exponent(high)).min(0.0).exp()
}

/// The flights' settling time (every Cancel answer step and in-flight
/// window past) and the Cancels never answered, whose order rests on
/// (`truncated_cycle`). Without the Cancel answer law no cycle has an end:
/// every one may still run.
fn cycle_settling(execution: &ExecutionLaw, in_flight_seconds: f64) -> Result<(f64, f64)> {
    let clock = super::fill::CommandClock::of(execution);
    Ok(match clock.in_flight_knots() {
        Ok(knots) => match knots.last() {
            Some(&last) => (last.max(in_flight_seconds), clock.standing(super::fill::Life::Cancelling, 0.0, last)?.live),
            None => (in_flight_seconds, 0.0),
        },
        Err(_) => (in_flight_seconds, 1.0),
    })
}

/// Per time of `seconds`, the bound on a cycle still running
/// (`InventoryReview::model_cycle_running_bound`): the Keep tail at v less the
/// settling time, the larger side's, plus the never-answered share, at
/// most one, and never above an earlier time's (the true share does not
/// grow).
fn running_bounds(steps: &[StepPiece], seconds: &[f64], settling: f64, unanswered: f64) -> Vec<f64> {
    let mut least = 1.0_f64;
    seconds.iter().map(|&v| {
        let bound = ([-1_i8, 1].iter().map(|&side| keep_tail_bound(steps, side, v - settling)).fold(0.0, f64::max) + unanswered)
            .clamp(0.0, 1.0);
        least = least.min(bound);
        least
    }).collect()
}

/// The nodes that bracket a read at the remaining time `split` places
/// (`calendar_split`): every calendar table is nondecreasing in its time,
/// so the read lies between the node below and the node above; at a node's
/// own time both are that node.
fn calendar_bracket(split: [(usize, f64); 2]) -> [usize; 2] {
    let [(low, _), (high, upper)] = split;
    if upper > 0.0 { [low, high] } else { [low, low] }
}

/// A calendar node's bracket at one position (`queue_continuation`), from
/// the sums of its reads but those of itself (`sum`, lower then upper),
/// its reads of itself (mass, mass × change⁺, mass × change⁻ of the rows
/// that leave the lot where it is, per bracket) and each upper table's cap
/// (a bound every true value meets). Each equation T = S + Σ w T(read) has
/// nonnegative weights and every read nondecreasing in its time, so reading
/// the node below a read's time gives a lower bound, the node above it an
/// upper one, by induction over the nodes and positions:
/// - lower: no read is of the node itself but at the node's own time (an
///   event at the cut); T ≥ S + m T with m that mass, so T ≥ S/(1 − m), and
///   T ≥ S where m ≥ 1 (dropping a nonnegative term);
/// - upper: T ≤ S + m T with m the mass of the reads above which the node
///   itself lies, so T ≤ S/(1 − m) where m < 1, and the cap regardless.
/// C⁺ and C⁻ (C^R⁺, C^R⁻) read A (E^R) through the change: their own reads
/// add the change times the bracket's A (E^R). Returns the bracket and the
/// share the upper equation keeps of itself (zero where it keeps none).
fn calendar_solve(sum: &[[f64; CAL_KINDS]; 2], own: &[[f64; 3]; 2], cap: &[f64; CAL_KINDS]) -> ([[f64; CAL_KINDS]; 2], f64) {
    let mut solved = [[0.0_f64; CAL_KINDS]; 2];
    for (bracket, (sum, &[mass, rise, fall])) in sum.iter().zip(own).enumerate() {
        let kept = 1.0 - mass;
        let solve = |value: f64, kind: usize| -> f64 {
            if bracket == 0 {
                (if kept > 0.0 { value / kept } else { value }).max(0.0)
            } else if kept > 0.0 {
                (value / kept).clamp(0.0, cap[kind])
            } else {
                cap[kind]
            }
        };
        let out = &mut solved[bracket];
        for kind in [CAL_FILL, CAL_REST, CAL_IMPROVE, CAL_RECEDE] {
            out[kind] = solve(sum[kind], kind);
        }
        out[CAL_RISE] = solve(sum[CAL_RISE] + rise * out[CAL_FILL], CAL_RISE);
        out[CAL_FALL] = solve(sum[CAL_FALL] + fall * out[CAL_FILL], CAL_FALL);
        out[CAL_RECEDE_RISE] = solve(sum[CAL_RECEDE_RISE] + rise * out[CAL_RECEDE], CAL_RECEDE_RISE);
        out[CAL_RECEDE_FALL] = solve(sum[CAL_RECEDE_FALL] + fall * out[CAL_RECEDE], CAL_RECEDE_FALL);
    }
    let kept = 1.0 - own[1][0];
    (solved, if kept > 0.0 { kept } else { 0.0 })
}

/// The nodes of `calendar` (from 0) that `remaining` ∈ [0, calendar[g]]
/// falls between, with the linear shares of each.
fn calendar_split(calendar: &[f64], g: usize, remaining: f64) -> [(usize, f64); 2] {
    let at = calendar[..=g].partition_point(|&node| node <= remaining).saturating_sub(1);
    if at >= g {
        [(g, 1.0), (g, 0.0)]
    } else {
        let upper = ((remaining - calendar[at]) / (calendar[at + 1] - calendar[at])).clamp(0.0, 1.0);
        [(at, 1.0 - upper), (at + 1, upper)]
    }
}

/// The kinds of a calendar table as the collocation holds them
/// (`calendar_collocation`): the lot's Keep law truncated at a time v, A,
/// D, E^I, E^R, the signed price changes C and C^R, and |C|⁺, |C^R|⁺ (the
/// same expectations with every price change along the path absolute).
const CAL_MARK: usize = 4;
const CAL_RECEDE_MARK: usize = 5;
const CAL_ABS_MARK: usize = 6;
const CAL_ABS_RECEDE_MARK: usize = 7;

/// The time law of one review step as the calendar collocation reads it:
/// the review's own first-arrival densities, not its rows' buckets
/// (`InventoryReview::with_time_law`).
pub(super) struct StepTimeLaw<'a> {
    /// v₀: the law's own time scale, the expected time of one event.
    pub scale: f64,
    /// The end of the densities' support: the review horizon.
    pub horizon: f64,
    /// Upper bounds on the total density (1/s) and on any row's |price
    /// change| (ticks), for the quadratures' scales.
    pub rate_bound: f64,
    pub change_bound: f64,
    /// P(no event by t), of the normalized law.
    pub survival: &'a dyn Fn(f64) -> f64,
    /// The rows with density at t: each row's density per second (as
    /// `mass`, normalized as the rows' masses are) and its price at t.
    pub density: &'a dyn Fn(f64, &mut Vec<CalendarPiece>) -> Result<()>,
    /// The law's atoms: the row on which nothing happens by the horizon.
    pub atoms: Vec<CalendarPiece>,
}

/// The masses of one instant of the step by what its event does to a
/// resting lot of one side (`queue_continuation`'s row classes), each as
/// (mass, mass × change, mass × |change|) where the class carries a price
/// change into the lot's later reads:
/// - `LEAVE`: the lot stays where it is (the other side's events, a
///   serving trade of no ordinary quantity);
/// - `serve(at)`: a same-price trade of serving measure `at` that keeps
///   the touch (with the part of the change no quantity sets, `carried`);
/// - `ending(at)`: such a trade that moves the touch (fills the lot or
///   ends the order);
/// - `improve`, `recede`: an own-side change without a trade;
/// - `mass`, `moment`: every event, and its time.
struct SideClasses<'a> {
    side: i8,
    rows: &'a [QueueEventRow],
    pmfs: &'a [ServicePmf],
    impacts: &'a [ServicePmf],
    abs_impacts: &'a [ServicePmf],
    /// The measures that serve the side, increasing.
    serving: Vec<usize>,
}

impl<'a> SideClasses<'a> {
    const LEAVE: usize = 0;

    fn new(side: i8, rows: &'a [QueueEventRow], pmfs: &'a [ServicePmf], impacts: &'a [ServicePmf], abs_impacts: &'a [ServicePmf]) -> Result<Self> {
        let mut serving: Vec<usize> = rows.iter()
            .filter_map(|row| row.trade.filter(|&(aggressor, _)| aggressor == -side).map(|(_, measure)| measure)).collect();
        serving.sort_unstable();
        serving.dedup();
        if serving.iter().any(|&measure| measure >= pmfs.len()) || impacts.len() != pmfs.len() || abs_impacts.len() != pmfs.len() {
            return Err("queue service measure outside the market law".into());
        }
        Ok(Self { side, rows, pmfs, impacts, abs_impacts, serving })
    }

    fn serve(&self, at: usize) -> usize { 3 + 3 * at }
    fn ending(&self, at: usize) -> usize { 3 + 3 * self.serving.len() + 3 * at }
    fn improve(&self) -> usize { 3 + 6 * self.serving.len() }
    fn recede(&self) -> usize { 4 + 6 * self.serving.len() }
    fn mass(&self) -> usize { 7 + 6 * self.serving.len() }
    fn moment(&self) -> usize { 8 + 6 * self.serving.len() }
    /// Entries of a class vector, and of its part the tables are read
    /// through (`LEAVE` and every `serve`).
    fn width(&self) -> usize { 9 + 6 * self.serving.len() }
    fn reads(&self) -> usize { 3 + 3 * self.serving.len() }

    /// `weight` times the mass of `piece` at its time, into its row's class.
    fn add(&self, out: &mut [f64], piece: &CalendarPiece, weight: f64) -> Result<()> {
        let row = self.rows.get(piece.row).ok_or("queue calendar piece outside the law's rows")?;
        let weight = weight * piece.mass;
        let (change, carried) = (piece.change_ticks, piece.carried_ticks);
        out[self.mass()] += weight;
        out[self.moment()] += weight * piece.seconds;
        let triple = |out: &mut [f64], at: usize, mark: f64, abs: f64| {
            out[at] += weight;
            out[at + 1] += weight * mark;
            out[at + 2] += weight * abs;
        };
        let shifted = match row.shift {
            Some((shifted, up)) if shifted == self.side && row.trade.is_none() => Some(!up),
            _ => None,
        };
        let serves = match row.trade {
            Some((aggressor, measure)) if aggressor == -self.side => Some((measure, row.touch_changed)),
            _ => None,
        };
        match (shifted, serves) {
            (Some(true), _) => triple(out, self.recede(), change, change.abs()),
            (Some(false), _) => out[self.improve()] += weight,
            (_, Some((measure, ends))) => {
                let at = self.serving.iter().position(|&entry| entry == measure)
                    .ok_or("queue continuation lost its serving measure")?;
                triple(out, if ends { self.ending(at) } else { self.serve(at) }, carried, carried.abs());
                if !ends {
                    // S = 0 leaves the lot where it is, with its marks.
                    let zero = self.pmfs[measure].zero();
                    out[Self::LEAVE] += weight * zero;
                    out[Self::LEAVE + 1] += weight * (self.impacts[measure].zero() + carried * zero);
                    out[Self::LEAVE + 2] += weight * (self.abs_impacts[measure].zero() + carried.abs() * zero);
                }
            }
            _ => triple(out, Self::LEAVE, change, change.abs()),
        }
        Ok(())
    }

    /// The direct terms of the eight kinds, and the mass, of one instant's
    /// classes `c` with the lot's position mixed over the removals before
    /// it: `tails[at]` = E[(T, I, |I|)(x − K)] of each serving measure.
    /// A serving or an ending trade of S ≥ x fills the lot; an ending one
    /// of S < x ends the order unfilled, a receding end; D takes the
    /// event's time.
    fn direct(&self, c: &[f64], tails: &[[f64; 3]], out: &mut [f64; CAL_KINDS + 1]) {
        out[CAL_IMPROVE] += c[self.improve()];
        let recede = self.recede();
        out[CAL_RECEDE] += c[recede];
        out[CAL_RECEDE_MARK] += c[recede + 1];
        out[CAL_ABS_RECEDE_MARK] += c[recede + 2];
        out[CAL_REST] += c[self.moment()];
        out[CAL_KINDS] += c[self.mass()];
        for (at, &measure) in self.serving.iter().enumerate() {
            let [tail, tail_mark, tail_abs] = tails[at];
            let (serve, end) = (&c[self.serve(at)..self.serve(at) + 3], &c[self.ending(at)..self.ending(at) + 3]);
            let both = [serve[0] + end[0], serve[1] + end[1], serve[2] + end[2]];
            out[CAL_FILL] += both[0] * tail;
            out[CAL_MARK] += both[0] * tail_mark + both[1] * tail;
            out[CAL_ABS_MARK] += both[0] * tail_abs + both[2] * tail;
            out[CAL_RECEDE] += end[0] * (1.0 - tail);
            out[CAL_RECEDE_MARK] += end[0] * (self.impacts[measure].tail(0) - tail_mark) + end[1] * (1.0 - tail);
            out[CAL_ABS_RECEDE_MARK] += end[0] * (self.abs_impacts[measure].tail(0) - tail_abs) + end[2] * (1.0 - tail);
        }
    }
}

/// Chebyshev–Lobatto points of degree n on [0, 1]: sin²(πj/2n), j = 0..=n.
fn lobatto_points(n: usize) -> Vec<f64> {
    (0..=n).map(|j| (std::f64::consts::FRAC_PI_2 * j as f64 / n as f64).sin().powi(2)).collect()
}

/// The Lagrange basis of `points` at `z`, by the barycentric formula with
/// the weights `weights` (`lagrange_weights`): out[j] = ℓ_j(z).
fn lagrange_basis(points: &[f64], weights: &[f64], z: f64, out: &mut [f64]) {
    if let Some(hit) = points.iter().position(|&point| point == z) {
        out.fill(0.0);
        out[hit] = 1.0;
        return;
    }
    let mut total = 0.0;
    for ((value, &point), &weight) in out.iter_mut().zip(points).zip(weights) {
        *value = weight / (z - point);
        total += *value;
    }
    for value in out.iter_mut() {
        *value /= total;
    }
}

/// Barycentric weights of `points`: 1/Π_{k≠j}(x_j − x_k), scaled by the
/// largest so none under- or overflows.
fn lagrange_weights(points: &[f64]) -> Vec<f64> {
    let mut weights: Vec<f64> = (0..points.len()).map(|j| {
        let log: f64 = points.iter().enumerate().filter(|&(k, _)| k != j).map(|(_, &point)| (points[j] - point).abs().ln()).sum();
        let negative = points.iter().enumerate().filter(|&(k, &point)| k != j && points[j] < point).count();
        (if negative % 2 == 1 { -1.0 } else { 1.0 }, -log)
    }).map(|(sign, log): (f64, f64)| sign * log.exp()).collect();
    // exp of the logs can overflow only for degenerate points; rescale by the largest finite weight.
    let largest = weights.iter().map(|weight| weight.abs()).fold(0.0, f64::max);
    if largest > 0.0 && largest.is_finite() {
        for weight in &mut weights {
            *weight /= largest;
        }
    }
    weights
}

/// LU factorization of the n × n matrix `a` (row-major) in place with
/// partial pivoting; `pivots[k]` is the row swapped into k.
fn lu_factor(a: &mut [f64], n: usize, pivots: &mut Vec<usize>) -> Result<()> {
    pivots.clear();
    for k in 0..n {
        let pivot = (k..n).max_by(|&i, &j| a[i * n + k].abs().total_cmp(&a[j * n + k].abs())).unwrap_or(k);
        if !(a[pivot * n + k].abs() > 0.0) || !a[pivot * n + k].is_finite() {
            return Err("Unknown: the calendar collocation's equations are singular".into());
        }
        pivots.push(pivot);
        if pivot != k {
            for column in 0..n {
                a.swap(k * n + column, pivot * n + column);
            }
        }
        let diagonal = a[k * n + k];
        for i in k + 1..n {
            let factor = a[i * n + k] / diagonal;
            a[i * n + k] = factor;
            if factor != 0.0 {
                let (upper, lower) = a.split_at_mut(i * n);
                let (pivot_row, row) = (&upper[k * n + k + 1..k * n + n], &mut lower[k + 1..n]);
                for (value, &above) in row.iter_mut().zip(pivot_row) {
                    *value -= factor * above;
                }
            }
        }
    }
    Ok(())
}

/// Solves the system factored by `lu_factor` for the right side `b`.
fn lu_solve(a: &[f64], n: usize, pivots: &[usize], b: &mut [f64]) {
    for k in 0..n {
        b.swap(k, pivots[k]);
        let value = b[k];
        if value != 0.0 {
            for i in k + 1..n {
                b[i] -= a[i * n + k] * value;
            }
        }
    }
    for k in (0..n).rev() {
        let mut value = b[k];
        for column in k + 1..n {
            value -= a[k * n + column] * b[column];
        }
        b[k] = value / a[k * n + k];
    }
}

/// The time nodes of a calendar collocation (`calendar_collocation`): the
/// segments [c_i, c_{i+1}] between `breaks` (from 0 to the last time V),
/// each with the Chebyshev–Lobatto points of degree `order` in
/// s = ln(1 + (v − c_i)/v₀); a segment's last point is the next one's
/// first, and v = 0 holds no unknown (every table is 0 there).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CalendarGrid {
    pub scale: f64,
    pub breaks: Vec<f64>,
    pub order: usize,
    /// How often each panel of the step's time quadrature is halved.
    pub halvings: u32,
    lobatto: Vec<f64>,
    /// (−1)^j, halved at both ends: the barycentric weights of `lobatto`.
    weights: Vec<f64>,
}

impl CalendarGrid {
    pub(super) fn new(scale: f64, breaks: Vec<f64>, order: usize, halvings: u32) -> Result<Self> {
        if !(scale.is_finite() && scale > 0.0) || order < 2 || breaks.len() < 2 || breaks[0] != 0.0
            || breaks.iter().any(|point| !point.is_finite()) || breaks.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("invalid calendar collocation grid".into());
        }
        let weights = (0..=order).map(|j| (if j % 2 == 0 { 1.0 } else { -1.0 }) * if j == 0 || j == order { 0.5 } else { 1.0 }).collect();
        Ok(Self { scale, breaks, order, halvings, lobatto: lobatto_points(order), weights })
    }

    fn segments(&self) -> usize { self.breaks.len() - 1 }

    /// Unknown nodes: `order` per segment.
    pub(super) fn nodes(&self) -> usize { self.segments() * self.order }

    fn span(&self, segment: usize) -> f64 {
        ((self.breaks[segment + 1] - self.breaks[segment]) / self.scale).ln_1p()
    }

    /// The time of unit point `z` of `segment`.
    fn time(&self, segment: usize, z: f64) -> f64 {
        if z >= 1.0 { self.breaks[segment + 1] } else { self.breaks[segment] + self.scale * (self.span(segment) * z).exp_m1() }
    }

    /// The node times, increasing: node g (from 1) is point g − i·order of
    /// segment i = ⌈g/order⌉ − 1.
    pub(super) fn seconds(&self) -> Vec<f64> {
        (0..self.segments()).flat_map(|segment| (1..=self.order).map(move |j| (segment, j)))
            .map(|(segment, j)| self.time(segment, self.lobatto[j])).collect()
    }

    /// The check times: the points of twice the degree between the nodes.
    fn checks(&self) -> Vec<f64> {
        let finer = lobatto_points(2 * self.order);
        (0..self.segments()).flat_map(|segment| (0..self.order).map(move |c| (segment, c)))
            .map(|(segment, c)| self.time(segment, finer[2 * c + 1])).collect()
    }

    /// The segment that holds the time `u` ∈ [0, V].
    fn segment_of(&self, u: f64) -> usize {
        (self.breaks.partition_point(|&point| point <= u).saturating_sub(1)).min(self.segments() - 1)
    }

    /// ℓ_j of `segment` at the time `u` within it, j = 0..=order: the
    /// table at u is Σ_j out[j]·(the node `segment`·order + j, node 0 zero).
    fn basis(&self, segment: usize, u: f64, out: &mut [f64]) {
        let z = (((u - self.breaks[segment]) / self.scale).ln_1p() / self.span(segment)).clamp(0.0, 1.0);
        lagrange_basis(&self.lobatto, &self.weights, if u >= self.breaks[segment + 1] { 1.0 } else { z }, out);
    }
}

/// What one time (a node or a check point) reads of the step's time
/// quadrature (`calendar_collocation`).
struct CalendarTarget {
    seconds: f64,
    /// The quadrature points whose panel lies before `seconds` with every
    /// remaining time in one segment: (point, segment, ℓ_j of the remaining
    /// time), the weight of the point's own rule times the basis.
    products: Vec<(usize, usize, Vec<f64>)>,
    /// The points of the other panels (cut at `seconds`, or holding a
    /// segment's boundary): the integrals of density × class × ℓ_j × (the
    /// panel's interpolation basis of the point), by (point, segment), per
    /// j the read classes; and of density × class × that basis, per class.
    /// Each with the Kronrod points' basis and with the Gauss points'.
    explicit: [Vec<(usize, usize, Vec<f64>)>; 2],
    direct: [Vec<(usize, Vec<f64>)>; 2],
}

/// One side's calendar tables (`calendar_collocation`): per queue position
/// x ≥ 1 and node, the eight kinds; the limit v = ∞ of each; and per
/// position the most a kind errs by at any time.
#[derive(Debug)]
pub(super) struct CalendarTables {
    pub grid: CalendarGrid,
    seconds: Vec<f64>,
    pub positions: usize,
    /// (x − 1)·(nodes + 1)·8 + g·8 + kind, g = nodes the limit.
    values: Vec<f64>,
    /// (x − 1)·16 + kind, then + 8 + kind of the limit.
    errors: Vec<f64>,
    /// The largest parts of the errors over the positions: the defect
    /// between the nodes, the time quadratures' embedded differences, and
    /// what the quadratures and the removal mixtures leave out.
    pub defect: f64,
    pub quadrature: f64,
    pub left_out: f64,
}

impl CalendarTables {
    fn require(&self, x: i64) -> Result<usize> {
        usize::try_from(x).ok().filter(|&x| x >= 1 && x <= self.positions)
            .ok_or_else(|| "Unknown: queue position past the solved calendar tables (their position limit or budget)".into())
    }

    /// The kinds of the lot at position x ≥ 1 truncated at node g ≥ 1;
    /// node 0 (the start) and position 0 (a lot already filled) are zero.
    pub(super) fn node(&self, node: usize, x: i64) -> Result<[f64; CAL_KINDS]> {
        let mut kinds = [0.0; CAL_KINDS];
        if node == 0 || x <= 0 {
            return Ok(kinds);
        }
        let at = (self.require(x)? - 1) * (self.seconds.len() + 1) * CAL_KINDS + (node - 1) * CAL_KINDS;
        kinds.copy_from_slice(&self.values[at..at + CAL_KINDS]);
        Ok(kinds)
    }

    /// The kinds of the whole Keep law (v = ∞) at position x ≥ 1.
    pub(super) fn limit(&self, x: i64) -> Result<[f64; CAL_KINDS]> {
        if x <= 0 {
            return Ok([0.0; CAL_KINDS]);
        }
        self.node(self.seconds.len() + 1, x)
    }

    /// The most each kind at position x errs by at any time in [0, V], and
    /// the most its limit errs by.
    pub(super) fn error(&self, x: i64) -> Result<([f64; CAL_KINDS], [f64; CAL_KINDS])> {
        let mut errors = ([0.0; CAL_KINDS], [0.0; CAL_KINDS]);
        if x <= 0 {
            return Ok(errors);
        }
        let at = (self.require(x)? - 1) * 2 * CAL_KINDS;
        errors.0.copy_from_slice(&self.errors[at..at + CAL_KINDS]);
        errors.1.copy_from_slice(&self.errors[at + CAL_KINDS..at + 2 * CAL_KINDS]);
        Ok(errors)
    }

    /// The kinds at any time: the interpolant in [0, V], the last node past it.
    pub(super) fn at(&self, seconds: f64, x: i64) -> Result<[f64; CAL_KINDS]> {
        let mut kinds = [0.0; CAL_KINDS];
        if x <= 0 || !(seconds > 0.0) {
            return Ok(kinds);
        }
        let nodes = self.seconds.len();
        if seconds >= self.seconds[nodes - 1] {
            return self.node(nodes, x);
        }
        let segment = self.grid.segment_of(seconds);
        let mut basis = vec![0.0; self.grid.order + 1];
        self.grid.basis(segment, seconds, &mut basis);
        for (j, &weight) in basis.iter().enumerate() {
            let node = segment * self.grid.order + j;
            if node == 0 || weight == 0.0 {
                continue;
            }
            for (kind, value) in self.node(node, x)?.iter().enumerate() {
                kinds[kind] += weight * value;
            }
        }
        Ok(kinds)
    }

    pub(super) fn seconds(&self) -> &[f64] { &self.seconds }
}

/// The calendar tables of one side by collocation in logarithmic time with
/// an a-posteriori bound (final design §10, the time method; #407 P0 A).
///
/// The law. With the step's time law f (densities by class, `SideClasses`,
/// and its atoms) and K_t ~ Binomial(n(x), 1 − e^{−r(x)t}) the lots ahead
/// removed before an event at t (`queue_continuation`), each kind T of the
/// lot at x truncated at v satisfies the renewal equation
///   T(v, x) = S_T(v, x) + ∫_{[0, v]} E_K[ ℓ(dt) T(v − t, x − K)
///             + Σ_m σ_m(dt) Σ_{1 ≤ k < x − K} p_m(k) T(v − t, x − K − k) ],
/// T(0, ·) = 0, ℓ the events that leave the lot and σ_m the serving trades
/// that keep the touch; S_T the direct terms (`SideClasses::direct`, and
/// for D the events after v, v each). C and C^R (|C|⁺, |C^R|⁺) also read A
/// and E^R through the (absolute) price change of the event. The kernel is
/// nonnegative and reads positions y ≤ x only.
///
/// The representation. On each segment of `grid` a kind is the polynomial
/// of degree `order` in s = ln(1 + (v − c_i)/v₀) through its values at the
/// segment's Chebyshev–Lobatto points. The node equations are the law's
/// own at the node times, the reads between nodes being the interpolant's;
/// per position they are one linear system (I − M_x) T = b_x for every
/// kind, M_x the lot's own reads at x.
///
/// The time quadrature. The integral over t runs on panels of the step's
/// own time: [0, v₀], then doubling to where the law's survival is below
/// binary64 (or the horizon), each halved `halvings` times, with the
/// 15-point Kronrod rule. The removal mixture is taken at every point. A
/// panel that lies before v with every remaining time in one segment is
/// summed pointwise; one cut at v or holding a segment's boundary has the
/// mixed tables interpolated through its points and the rest of the
/// integrand integrated to rounding (`gauss_kronrod`) on its pieces. The
/// same sums with the embedded 7-point Gauss rule give the quadrature's
/// own error estimate (as `PointIntegrals::omitted`).
///
/// The bound. With R the right side above and D = T̂ − R[T̂] the defect of
/// the computed T̂, the error e = T̂ − T satisfies e = D + 𝒦e with the same
/// nonnegative kernel, so with ‖·‖ the largest absolute value over
/// v ∈ [0, V], π_x the mass of the lot's own reads and q_x the mass of the
/// reads of lower positions (π_x + q_x < 1: the order's own touch changes),
///   ‖e_x‖ ≤ (‖D_x‖ + q_x max_{y<x} ‖e_y‖ [+ c̄ max_{y≤x} ‖e^A_y‖]) / (1 − π_x),
/// the bracketed term for a kind that reads A (or E^R) through the price
/// change, c̄ the mass of |change| per step of the reads. D vanishes at the
/// nodes. It is evaluated at the Lobatto points of twice the degree that
/// lie between them; the polynomial of that degree through those values
/// is bounded over the whole segment by the sum of the absolute values of
/// its Chebyshev coefficients, a theorem. What that polynomial misses of D
/// (R[T̂] is analytic on a segment, not a polynomial) is taken as at most
/// as much again: the saturation assumption of hierarchical estimators,
/// that interpolation at twice the degree errs by at most half of what the
/// degree itself does. The quadrature's embedded differences, the mass the
/// panels leave past their end, the integrals' own left-out bounds and the
/// removal mixtures' tails are added to ‖D_x‖. A first-order (Lipschitz)
/// bound between check points is not used: D is a difference of terms of
/// slope O(1) in s, so it would need some 10⁵ check points to certify 10⁻⁵.
///
/// The limit v = ∞ (the whole Keep law under the same time law and the
/// same removal) is solved beside the nodes, with its own error.
///
/// Ends at `deadline` or the solver's resources where it has reached: the
/// tables then hold fewer positions.
#[allow(clippy::too_many_arguments)]
fn calendar_collocation(
    side: i8, rows: &[QueueEventRow], time: &StepTimeLaw<'_>, grid: &CalendarGrid,
    pmfs: &[ServicePmf], impacts: &[ServicePmf], abs_impacts: &[ServicePmf], removal: &QueueContinuationRemoval,
    positions: i64, deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
) -> Result<CalendarTables> {
    removal.validate()?;
    let classes = SideClasses::new(side, rows, pmfs, impacts, abs_impacts)?;
    let (m, width, reads) = (classes.serving.len(), classes.width(), classes.reads());
    let (order, segments, nodes) = (grid.order, grid.segments(), grid.nodes());
    let last = *grid.breaks.last().ok_or("calendar collocation lost its grid")?;
    let seconds = grid.seconds();
    let checks = grid.checks();
    // The panels of the step's time: [0, v₀], doubling to the horizon or
    // to where the survival is below binary64, each halved `halvings` times.
    let mut edges = vec![0.0_f64];
    let mut edge = time.scale;
    loop {
        if !(edge < time.horizon) {
            edges.push(time.horizon);
            break;
        }
        edges.push(edge);
        if !((time.survival)(edge) > f64::EPSILON) {
            break;
        }
        edge *= 2.0;
    }
    for _ in 0..grid.halvings {
        let mut finer = Vec::with_capacity(2 * edges.len());
        for pair in edges.windows(2) {
            finer.push(pair[0]);
            finer.push(pair[0].midpoint(pair[1]));
        }
        finer.push(*edges.last().ok_or("calendar collocation lost its panels")?);
        edges = finer;
    }
    let end = *edges.last().ok_or("calendar collocation lost its panels")?;
    let whole = end >= time.horizon;
    // Past the panels' end nothing is read: that mass, atoms included.
    let beyond = if whole { 0.0 } else { (time.survival)(end).max(0.0) };
    let panels = edges.len() - 1;
    // The 15 Kronrod points on [−1, 1], increasing; the odd ones are the
    // 7 Gauss points.
    let mut rule = [(0.0_f64, 0.0_f64, 0.0_f64); 15];
    for (index, (&node, &weight)) in KRONROD_NODES.iter().zip(&KRONROD_WEIGHTS).enumerate() {
        let gauss = if index % 2 == 1 { GAUSS_WEIGHTS[index / 2] } else { 0.0 };
        rule[index] = (-node, weight, gauss);
        rule[14 - index] = (node, weight, gauss);
    }
    let kronrod_points: Vec<f64> = rule.iter().map(|point| point.0).collect();
    let gauss_points: Vec<f64> = rule.iter().skip(1).step_by(2).map(|point| point.0).collect();
    let (kronrod_weights, gauss_weights) = (lagrange_weights(&kronrod_points), lagrange_weights(&gauss_points));
    // The quadrature points: each panel's 15, then the atoms (kept only
    // when the panels reach the horizon). Per point its time, its classes
    // times the Kronrod weight, and the Gauss weight over the Kronrod one.
    let atoms: Vec<&CalendarPiece> = if whole { time.atoms.iter().filter(|atom| atom.mass > 0.0 && atom.seconds <= last.max(end)).collect() } else { Vec::new() };
    let points = 15 * panels + atoms.len();
    work.charge(points.saturating_mul(width + rows.len()))?;
    reserve_solver_items::<f64>(work, points.saturating_mul(width + 2))?;
    let mut point_seconds = Vec::with_capacity(points);
    let mut point_classes = vec![0.0_f64; points * width];
    let mut gauss_ratio = vec![0.0_f64; points];
    let mut pieces: Vec<CalendarPiece> = Vec::new();
    for panel in 0..panels {
        let (center, half) = (edges[panel].midpoint(edges[panel + 1]), (edges[panel + 1] - edges[panel]) / 2.0);
        for (index, &(node, weight, gauss)) in rule.iter().enumerate() {
            let (point, t) = (15 * panel + index, center + half * node);
            point_seconds.push(t);
            gauss_ratio[point] = gauss / weight;
            pieces.clear();
            (time.density)(t, &mut pieces)?;
            for piece in &pieces {
                classes.add(&mut point_classes[point * width..(point + 1) * width], piece, half * weight)?;
            }
        }
    }
    for (index, atom) in atoms.iter().enumerate() {
        let point = 15 * panels + index;
        point_seconds.push(atom.seconds);
        gauss_ratio[point] = 1.0;
        classes.add(&mut point_classes[point * width..(point + 1) * width], atom, 1.0)?;
    }
    if point_classes.iter().any(|value| !value.is_finite()) {
        return Err("Unknown: the step's time law is not finite".into());
    }
    // What each node and check point reads of them.
    let block = (order + 1) * reads + width;
    let dimension = 22 * block;
    let scales = vec![time.rate_bound * (1.0 + time.change_bound); dimension];
    let mut integrals_left_out = 0.0_f64;
    let mut targets: Vec<CalendarTarget> = Vec::with_capacity(2 * nodes);
    let mut basis = vec![0.0_f64; order + 1];
    for &v in seconds.iter().chain(&checks) {
        let mut target = CalendarTarget { seconds: v, products: Vec::new(), explicit: [Vec::new(), Vec::new()], direct: [Vec::new(), Vec::new()] };
        let mut left_out = 0.0_f64;
        for panel in 0..panels {
            let (a, b) = (edges[panel], edges[panel + 1]);
            if a >= v {
                break;
            }
            let mut cuts: Vec<f64> = grid.breaks[1..segments].iter().map(|&point| v - point).filter(|&cut| cut > a && cut < b).collect();
            if b <= v && cuts.is_empty() {
                reserve_solver_items::<f64>(work, 15 * (order + 4))?;
                for index in 0..15 {
                    let point = 15 * panel + index;
                    let u = v - point_seconds[point];
                    let segment = grid.segment_of(u);
                    grid.basis(segment, u, &mut basis);
                    target.products.push((point, segment, basis.clone()));
                }
                continue;
            }
            cuts.push(a);
            cuts.push(b.min(v));
            cuts.sort_by(f64::total_cmp);
            cuts.dedup();
            let (center, half) = (a.midpoint(b), (b - a) / 2.0);
            for pair in cuts.windows(2) {
                let segment = grid.segment_of(v - pair[0].midpoint(pair[1]));
                let mut failure: Option<String> = None;
                let mut evaluations = 0_usize;
                let mut cls = vec![0.0_f64; width];
                let mut phi = vec![0.0_f64; order + 1];
                let (mut kronrod, mut gauss) = ([0.0_f64; 15], [0.0_f64; 7]);
                let (total, omitted) = gauss_kronrod(pair[0], pair[1], &scales, work, &mut |t, values: &mut [f64]| {
                    evaluations += 1;
                    pieces.clear();
                    cls.fill(0.0);
                    let filled = (time.density)(t, &mut pieces)
                        .and_then(|()| pieces.iter().try_for_each(|piece| classes.add(&mut cls, piece, 1.0)));
                    if let Err(reason) = filled {
                        failure.get_or_insert(reason);
                        values.fill(f64::NAN);
                        return;
                    }
                    grid.basis(segment, (v - t).max(0.0), &mut phi);
                    let x = (t - center) / half;
                    lagrange_basis(&kronrod_points, &kronrod_weights, x, &mut kronrod);
                    lagrange_basis(&gauss_points, &gauss_weights, x, &mut gauss);
                    for (slot, &carry) in kronrod.iter().chain(gauss.iter()).enumerate() {
                        let out = &mut values[slot * block..(slot + 1) * block];
                        for (j, &ell) in phi.iter().enumerate() {
                            let weight = carry * ell;
                            for (value, &class) in out[j * reads..(j + 1) * reads].iter_mut().zip(&cls[..reads]) {
                                *value = weight * class;
                            }
                        }
                        for (value, &class) in out[(order + 1) * reads..].iter_mut().zip(&cls) {
                            *value = carry * class;
                        }
                    }
                })?;
                if let Some(reason) = failure {
                    return Err(reason);
                }
                work.charge(evaluations.saturating_mul(dimension) / 8)?;
                reserve_solver_items::<f64>(work, dimension)?;
                left_out += omitted.iter().sum::<f64>();
                for slot in 0..22 {
                    let (rule_index, point) = if slot < 15 { (0, 15 * panel + slot) } else { (1, 15 * panel + 2 * (slot - 15) + 1) };
                    let part = &total[slot * block..(slot + 1) * block];
                    let (through, own) = part.split_at((order + 1) * reads);
                    match target.explicit[rule_index].iter_mut().find(|entry| entry.0 == point && entry.1 == segment) {
                        Some(entry) => entry.2.iter_mut().zip(through).for_each(|(held, &add)| *held += add),
                        None => target.explicit[rule_index].push((point, segment, through.to_vec())),
                    }
                    match target.direct[rule_index].iter_mut().find(|entry| entry.0 == point) {
                        Some(entry) => entry.1.iter_mut().zip(own).for_each(|(held, &add)| *held += add),
                        None => target.direct[rule_index].push((point, own.to_vec())),
                    }
                }
            }
        }
        for index in 0..atoms.len() {
            let point = 15 * panels + index;
            if point_seconds[point] <= v {
                let u = v - point_seconds[point];
                let segment = grid.segment_of(u);
                grid.basis(segment, u, &mut basis);
                target.products.push((point, segment, basis.clone()));
            }
        }
        integrals_left_out = integrals_left_out.max(left_out);
        targets.push(target);
    }
    // Each check point's ℓ_j in its own segment, and the Chebyshev
    // coefficients of the polynomial of degree 2·order that is zero at
    // the nodes, from its values at a segment's check points.
    let mut interpolation = vec![0.0_f64; nodes * (order + 1)];
    for (index, &v) in checks.iter().enumerate() {
        grid.basis(index / order, v, &mut interpolation[index * (order + 1)..(index + 1) * (order + 1)]);
    }
    let finer = 2 * order;
    let mut coefficients = vec![0.0_f64; (finer + 1) * order];
    for k in 0..=finer {
        let ends = if k == 0 || k == finer { 0.5 } else { 1.0 };
        for c in 0..order {
            coefficients[k * order + c] = ends * 2.0 / finer as f64
                * (std::f64::consts::PI * ((2 * c + 1) * k) as f64 / finer as f64).cos();
        }
    }
    // The tables, per position: the node 0 (zero), the nodes, the limit;
    // per node the eight kinds and, per serving measure, the kinds read
    // through its quantity law (a trade that keeps the touch and does not
    // fill the lot leaves it at x − S with the trade's price change).
    let limit = nodes + 1;
    let per_node = CAL_KINDS * (1 + m);
    let stride = (nodes + 2) * per_node;
    let count = usize::try_from(positions.max(0)).map_err(|_| "queue continuation position overflow")?;
    let side_index = usize::from(side > 0);
    let keeps: Vec<bool> = (0..m).map(|at| (0..points).any(|point| point_classes[point * width + classes.serve(at)] != 0.0)).collect();
    reserve_solver_buffers(work, &[
        (count.saturating_mul(stride), 8), (count.saturating_mul((nodes + 1) * CAL_KINDS + 2 * CAL_KINDS + 3 * m), 8),
        (points.saturating_mul(stride + 3 * m + CAL_KINDS + 16), 8),
        (count.saturating_mul(keeps.iter().filter(|&&keep| keep).count()).saturating_mul((nodes + 1) * CAL_KINDS * 4), 8),
        (4 * nodes * nodes + 2 * nodes * (finer + 1), 8),
    ])?;
    let mut history = vec![0.0_f64; count * stride];
    let mut tails_history = vec![[0.0_f64; 3]; count * m];
    let mut values = vec![0.0_f64; count * (nodes + 1) * CAL_KINDS];
    let mut errors = vec![0.0_f64; count * 2 * CAL_KINDS];
    let mut series: Vec<Vec<Series>> = (0..m).map(|at| if keeps[at] {
        let ratio = pmfs[classes.serving[at]].ratio();
        (0..(nodes + 1) * CAL_KINDS).map(|_| {
            let mut table = Series::new(ratio, 0.0);
            table.reserve(count);
            table
        }).collect()
    } else {
        Vec::new()
    }).collect();
    let mut mixed = vec![0.0_f64; points * stride];
    let mut mixed_tails = vec![[0.0_f64; 3]; points * m.max(1)];
    let mut kept = vec![0.0_f64; points];
    let mut own = vec![[0.0_f64; 3]; points];
    let mut combined = vec![0.0_f64; points * (nodes + 2) * CAL_KINDS];
    let mut direct = vec![[0.0_f64; CAL_KINDS + 1]; points];
    let mut matrix = vec![0.0_f64; nodes * nodes];
    let mut change_matrix = vec![0.0_f64; 2 * nodes * nodes];
    let mut right = vec![0.0_f64; nodes * CAL_KINDS];
    let mut solved = vec![0.0_f64; (nodes + 2) * CAL_KINDS];
    let mut column = vec![0.0_f64; nodes];
    let mut pivots = Vec::with_capacity(nodes);
    let mut defects = vec![0.0_f64; nodes * CAL_KINDS];
    let mut running = [[0.0_f64; CAL_KINDS]; 2];
    let (mut worst_defect, mut worst_quadrature, mut worst_left_out) = (0.0_f64, 0.0_f64, 0.0_f64);
    // The kind a price-change kind reads through the change, and whether
    // through its absolute value.
    let through = [(CAL_MARK, CAL_FILL, 1), (CAL_RECEDE_MARK, CAL_RECEDE, 1), (CAL_ABS_MARK, CAL_FILL, 2), (CAL_ABS_RECEDE_MARK, CAL_RECEDE, 2)];
    let mut mark_scale = 0.0_f64;
    let mut reached = 0_usize;
    for x in 1..=count {
        if deadline.is_some_and(|end| std::time::Instant::now() >= end) {
            break;
        }
        let position = x as i64;
        // The lot's tails at x, and its reads through each quantity law.
        let here = (x - 1) * stride;
        for (at, &measure) in classes.serving.iter().enumerate() {
            tails_history[(x - 1) * m + at] = [pmfs[measure].tail(position), impacts[measure].tail(position), abs_impacts[measure].tail(position)];
            if !keeps[at] {
                continue;
            }
            let (pmf, impact, abs_impact) = (&pmfs[measure], &impacts[measure], &abs_impacts[measure]);
            for node in 1..=limit {
                let table = |kind: usize| &series[at][(node - 1) * CAL_KINDS + kind];
                let into = here + node * per_node + CAL_KINDS * (1 + at);
                for kind in 0..CAL_KINDS {
                    history[into + kind] = pmf.convolve(table(kind), position, position - 1)?;
                }
                for (kind, read, absolute) in through {
                    history[into + kind] += (if absolute == 2 { abs_impact } else { impact }).convolve(table(read), position, position - 1)?;
                }
            }
        }
        // The removals before each point: K ~ Binomial(n, 1 − e^{−rt}),
        // the tables and tails mixed over x − K (the lot's own tables at
        // x, K = 0, are the unknowns: `kept` their weight).
        let ahead = (position - removal.own_lots).max(0);
        let per_lot = if ahead > 0 { removal.per_lot_rate(side_index, ahead) } else { 0.0 };
        let uniform = !(ahead > 0 && per_lot > 0.0);
        let mut mixture_tail = 0.0_f64;
        let mut terms = 0_usize;
        let mut admitted = Ok(());
        for point in 0..if uniform { 1 } else { points } {
            let (weights, tail) = if uniform { (vec![(0_u64, 1.0)], 0.0) } else {
                match removal_mixture(ahead.unsigned_abs(), -(-per_lot * point_seconds[point]).exp_m1(), f64::EPSILON, work) {
                    Ok(mixture) => mixture,
                    Err(reason) => {
                        admitted = Err(reason);
                        break;
                    }
                }
            };
            mixture_tail += point_classes[point * width + classes.mass()] * tail;
            terms += weights.len();
            let into = &mut mixed[point * stride..(point + 1) * stride];
            into.fill(0.0);
            let tails = &mut mixed_tails[point * m.max(1)..(point + 1) * m.max(1)];
            tails.fill([0.0; 3]);
            kept[point] = 0.0;
            for (removed, weight) in weights {
                let y = x - removed as usize;
                if removed == 0 {
                    kept[point] = weight;
                }
                for (value, &held) in into.iter_mut().zip(&history[(y - 1) * stride..y * stride]) {
                    *value += weight * held;
                }
                for at in 0..m {
                    for (value, &held) in tails[at].iter_mut().zip(&tails_history[(y - 1) * m + at]) {
                        *value += weight * held;
                    }
                }
            }
        }
        let charged = admitted.and_then(|()| work.charge(
            terms.saturating_mul(nodes + 2).saturating_add(points.saturating_mul(2 * nodes).saturating_mul(order + nodes + 2))
                .saturating_add(nodes * nodes * nodes / 3),
        ));
        match charged {
            Ok(()) => {}
            Err(reason) if super::inventory::solver_resource_exhausted(&reason) => break,
            Err(reason) => return Err(reason),
        }
        let at_point = |point: usize| if uniform { 0 } else { point };
        // Per point: every node's kinds as the point's classes read them
        // (the leaving events the table itself, the serving trades the
        // table through the quantity law; the price change through A and
        // E^R), the lot's own reads' weights, and the direct terms.
        let mut own_mass = 0.0_f64;
        let (mut lower_mass, mut change_mass) = (0.0_f64, 0.0_f64);
        let mut limit_sums = [[0.0_f64; CAL_KINDS + 3]; 2];
        for point in 0..points {
            let c = &point_classes[point * width..(point + 1) * width];
            let from = &mixed[at_point(point) * stride..(at_point(point) + 1) * stride];
            let into = &mut combined[point * (nodes + 2) * CAL_KINDS..(point + 1) * (nodes + 2) * CAL_KINDS];
            for node in 1..=limit {
                let held = &from[node * per_node..(node + 1) * per_node];
                let out = &mut into[node * CAL_KINDS..(node + 1) * CAL_KINDS];
                for kind in 0..CAL_KINDS {
                    out[kind] = c[SideClasses::LEAVE] * held[kind];
                }
                for (kind, read, absolute) in through {
                    out[kind] += c[SideClasses::LEAVE + absolute] * held[read];
                }
                for at in 0..m {
                    let (serve, read_through) = (&c[classes.serve(at)..classes.serve(at) + 3], &held[CAL_KINDS * (1 + at)..CAL_KINDS * (2 + at)]);
                    if serve[0] == 0.0 {
                        continue;
                    }
                    for kind in 0..CAL_KINDS {
                        out[kind] += serve[0] * read_through[kind];
                    }
                    for (kind, read, absolute) in through {
                        out[kind] += serve[absolute] * read_through[read];
                    }
                }
            }
            let stays = kept[at_point(point)];
            own[point] = [c[SideClasses::LEAVE] * stays, c[SideClasses::LEAVE + 1] * stays, c[SideClasses::LEAVE + 2] * stays];
            direct[point] = [0.0; CAL_KINDS + 1];
            let tails = &mixed_tails[at_point(point) * m.max(1)..at_point(point) * m.max(1) + m];
            classes.direct(c, tails, &mut direct[point]);
            own_mass += own[point][0];
            lower_mass += c[SideClasses::LEAVE] - own[point][0];
            change_mass += c[SideClasses::LEAVE + 2];
            for (at, &measure) in classes.serving.iter().enumerate() {
                let serve = &c[classes.serve(at)..classes.serve(at) + 3];
                let passing = 1.0 - pmfs[measure].zero();
                lower_mass += serve[0] * passing;
                change_mass += serve[0] * abs_impacts[measure].tail(1) + serve[2] * passing;
            }
            // The limit's sums, with each rule.
            for (rule_index, sums) in limit_sums.iter_mut().enumerate() {
                let scale = if rule_index == 0 { 1.0 } else { gauss_ratio[point] };
                if scale == 0.0 {
                    continue;
                }
                for kind in 0..CAL_KINDS {
                    sums[kind] += scale * (direct[point][kind] + into[limit * CAL_KINDS + kind]);
                }
                for part in 0..3 {
                    sums[CAL_KINDS + part] += scale * own[point][part];
                }
            }
        }
        let denominator = 1.0 - own_mass;
        if !(denominator > 0.0) {
            return Err("Unknown: the queue service law has no event that moves a resting lot".into());
        }
        // One time's sums over its points with one rule: the known right
        // side of each kind, the mass by the time, and per node the lot's
        // own reads (mass, change, |change|).
        let gather = |target: &CalendarTarget, rule_index: usize, known: &mut [f64; CAL_KINDS + 1], rows: &mut [Vec<f64>; 3]| {
            *known = [0.0; CAL_KINDS + 1];
            for row in rows.iter_mut() {
                row.fill(0.0);
            }
            for (point, segment, ell) in &target.products {
                let scale = if rule_index == 0 { 1.0 } else { gauss_ratio[*point] };
                if scale == 0.0 {
                    continue;
                }
                for (value, &add) in known.iter_mut().zip(&direct[*point]) {
                    *value += scale * add;
                }
                let from = &combined[point * (nodes + 2) * CAL_KINDS..(point + 1) * (nodes + 2) * CAL_KINDS];
                for (j, &weight) in ell.iter().enumerate() {
                    let node = segment * order + j;
                    if node == 0 || weight == 0.0 {
                        continue;
                    }
                    let weight = scale * weight;
                    for (value, &add) in known[..CAL_KINDS].iter_mut().zip(&from[node * CAL_KINDS..(node + 1) * CAL_KINDS]) {
                        *value += weight * add;
                    }
                    for (row, &part) in rows.iter_mut().zip(&own[*point]) {
                        row[node - 1] += weight * part;
                    }
                }
            }
            for (point, weights) in &target.direct[rule_index] {
                let tails = &mixed_tails[at_point(*point) * m.max(1)..at_point(*point) * m.max(1) + m];
                classes.direct(weights, tails, known);
            }
            for (point, segment, weights) in &target.explicit[rule_index] {
                let from = &mixed[at_point(*point) * stride..(at_point(*point) + 1) * stride];
                let stays = kept[at_point(*point)];
                for j in 0..=order {
                    let node = segment * order + j;
                    if node == 0 {
                        continue;
                    }
                    let (w, held) = (&weights[j * reads..(j + 1) * reads], &from[node * per_node..(node + 1) * per_node]);
                    for kind in 0..CAL_KINDS {
                        known[kind] += w[SideClasses::LEAVE] * held[kind];
                    }
                    for (kind, read, absolute) in through {
                        known[kind] += w[SideClasses::LEAVE + absolute] * held[read];
                    }
                    for at in 0..m {
                        let (serve, read_through) = (&w[classes.serve(at)..classes.serve(at) + 3], &held[CAL_KINDS * (1 + at)..CAL_KINDS * (2 + at)]);
                        for kind in 0..CAL_KINDS {
                            known[kind] += serve[0] * read_through[kind];
                        }
                        for (kind, read, absolute) in through {
                            known[kind] += serve[absolute] * read_through[read];
                        }
                    }
                    for (row, part) in rows.iter_mut().zip(0..3) {
                        row[node - 1] += w[SideClasses::LEAVE + part] * stays;
                    }
                }
            }
            // The events after the time leave the lot resting to it.
            known[CAL_REST] += target.seconds * (1.0 - known[CAL_KINDS]).max(0.0);
        };
        // The node equations.
        let mut known = [0.0_f64; CAL_KINDS + 1];
        let mut rows = [vec![0.0_f64; nodes], vec![0.0_f64; nodes], vec![0.0_f64; nodes]];
        for g in 0..nodes {
            gather(&targets[g], 0, &mut known, &mut rows);
            right[g * CAL_KINDS..(g + 1) * CAL_KINDS].copy_from_slice(&known[..CAL_KINDS]);
            for h in 0..nodes {
                matrix[g * nodes + h] = if g == h { 1.0 } else { 0.0 } - rows[0][h];
                change_matrix[g * nodes + h] = rows[1][h];
                change_matrix[nodes * nodes + g * nodes + h] = rows[2][h];
            }
        }
        lu_factor(&mut matrix, nodes, &mut pivots)?;
        solved.fill(0.0);
        for kind in [CAL_FILL, CAL_REST, CAL_IMPROVE, CAL_RECEDE] {
            for g in 0..nodes {
                column[g] = right[g * CAL_KINDS + kind];
            }
            lu_solve(&matrix, nodes, &pivots, &mut column);
            for g in 0..nodes {
                solved[(g + 1) * CAL_KINDS + kind] = column[g];
            }
        }
        for (kind, read, absolute) in through {
            let changes = &change_matrix[(absolute - 1) * nodes * nodes..absolute * nodes * nodes];
            for g in 0..nodes {
                column[g] = right[g * CAL_KINDS + kind]
                    + (0..nodes).map(|h| changes[g * nodes + h] * solved[(h + 1) * CAL_KINDS + read]).sum::<f64>();
            }
            lu_solve(&matrix, nodes, &pivots, &mut column);
            for g in 0..nodes {
                solved[(g + 1) * CAL_KINDS + kind] = column[g];
            }
        }
        // The limit, and its Gauss rule's difference.
        let limit_of = |sums: &[f64; CAL_KINDS + 3], held: Option<&[f64]>| -> [f64; CAL_KINDS] {
            let mut out = [0.0_f64; CAL_KINDS];
            let keep = 1.0 - sums[CAL_KINDS];
            for kind in [CAL_FILL, CAL_REST, CAL_IMPROVE, CAL_RECEDE] {
                out[kind] = match held {
                    None => sums[kind] / keep,
                    Some(held) => sums[kind] + sums[CAL_KINDS] * held[kind],
                };
            }
            for (kind, read, absolute) in through {
                out[kind] = match held {
                    None => (sums[kind] + sums[CAL_KINDS + absolute] * out[read]) / keep,
                    Some(held) => sums[kind] + sums[CAL_KINDS + absolute] * held[read] + sums[CAL_KINDS] * held[kind],
                };
            }
            out
        };
        let whole_law = limit_of(&limit_sums[0], None);
        solved[limit * CAL_KINDS..(limit + 1) * CAL_KINDS].copy_from_slice(&whole_law);
        let by_gauss = limit_of(&limit_sums[1], Some(&whole_law));
        if solved.iter().any(|value| !value.is_finite()) {
            return Err("Unknown: the calendar tables are not finite".into());
        }
        // The defect at the check points, and the rules' difference there.
        let mut quadrature = [0.0_f64; CAL_KINDS];
        let mut limit_quadrature = [0.0_f64; CAL_KINDS];
        for kind in 0..CAL_KINDS {
            limit_quadrature[kind] = (whole_law[kind] - by_gauss[kind]).abs();
        }
        for c in 0..nodes {
            let target = &targets[nodes + c];
            let mut read = [[0.0_f64; CAL_KINDS]; 2];
            for (rule_index, out) in read.iter_mut().enumerate() {
                gather(target, rule_index, &mut known, &mut rows);
                out.copy_from_slice(&known[..CAL_KINDS]);
                for h in 0..nodes {
                    let held = &solved[(h + 1) * CAL_KINDS..(h + 2) * CAL_KINDS];
                    for kind in 0..CAL_KINDS {
                        out[kind] += rows[0][h] * held[kind];
                    }
                    for (kind, from, absolute) in through {
                        out[kind] += rows[absolute][h] * held[from];
                    }
                }
            }
            let segment = c / order;
            let ell = &interpolation[c * (order + 1)..(c + 1) * (order + 1)];
            for kind in 0..CAL_KINDS {
                let value: f64 = ell.iter().enumerate().filter(|&(j, _)| segment * order + j > 0)
                    .map(|(j, &weight)| weight * solved[(segment * order + j) * CAL_KINDS + kind]).sum();
                defects[c * CAL_KINDS + kind] = value - read[0][kind];
                quadrature[kind] = quadrature[kind].max((read[0][kind] - read[1][kind]).abs());
            }
        }
        // ‖D_x‖ of each kind: over the segments, the coefficient sum of
        // the polynomial through the check values, twice (see above).
        let mut defect = [0.0_f64; CAL_KINDS];
        for segment in 0..segments {
            for kind in 0..CAL_KINDS {
                let bound: f64 = (0..=finer).map(|k| (0..order)
                    .map(|c| coefficients[k * order + c] * defects[(segment * order + c) * CAL_KINDS + kind]).sum::<f64>().abs()).sum();
                defect[kind] = defect[kind].max(2.0 * bound);
            }
        }
        // What the quadratures leave out, per unit of a table's size: the
        // mass past the panels, the integrals' own bounds, the mixtures'
        // tails. A probability is at most 1, D at most the time, a price
        // change at most the whole law's |C|⁺ + |C^R|⁺.
        let share = beyond + integrals_left_out + mixture_tail;
        mark_scale = mark_scale.max(whole_law[CAL_ABS_MARK].abs() + whole_law[CAL_ABS_RECEDE_MARK].abs());
        let size = |kind: usize, time: f64| match kind {
            CAL_FILL | CAL_IMPROVE | CAL_RECEDE => 1.0,
            CAL_REST => time,
            _ => mark_scale,
        };
        let mut error = [[0.0_f64; CAL_KINDS]; 2];
        for (which, (parts, time)) in [(&defect, last), (&[0.0; CAL_KINDS], whole_law[CAL_REST].abs())].into_iter().enumerate() {
            let rules = if which == 0 { &quadrature } else { &limit_quadrature };
            for kind in [CAL_FILL, CAL_REST, CAL_IMPROVE, CAL_RECEDE] {
                error[which][kind] = (parts[kind] + rules[kind] + share * size(kind, time) + lower_mass * running[which][kind]) / denominator;
            }
            for (kind, read, _) in through {
                error[which][kind] = (parts[kind] + rules[kind] + share * size(kind, time)
                    + change_mass * running[which][read].max(error[which][read]) + lower_mass * running[which][kind]) / denominator;
            }
        }
        for which in 0..2 {
            for kind in 0..CAL_KINDS {
                running[which][kind] = running[which][kind].max(error[which][kind]);
            }
        }
        for kind in [CAL_FILL, CAL_IMPROVE, CAL_RECEDE] {
            worst_defect = worst_defect.max(defect[kind]);
            worst_quadrature = worst_quadrature.max(quadrature[kind]).max(limit_quadrature[kind]);
        }
        worst_left_out = worst_left_out.max(share);
        if error.iter().flatten().any(|value| !value.is_finite()) {
            return Err("Unknown: the calendar tables have no finite error".into());
        }
        // Held for the later positions' reads and for the readers.
        for node in 1..=limit {
            history[here + node * per_node..here + node * per_node + CAL_KINDS].copy_from_slice(&solved[node * CAL_KINDS..(node + 1) * CAL_KINDS]);
            for (at, tables) in series.iter_mut().enumerate() {
                if keeps[at] {
                    for kind in 0..CAL_KINDS {
                        tables[(node - 1) * CAL_KINDS + kind].push(solved[node * CAL_KINDS + kind]);
                    }
                }
            }
        }
        values[(x - 1) * (nodes + 1) * CAL_KINDS..x * (nodes + 1) * CAL_KINDS].copy_from_slice(&solved[CAL_KINDS..(nodes + 2) * CAL_KINDS]);
        errors[(x - 1) * 2 * CAL_KINDS..(x - 1) * 2 * CAL_KINDS + CAL_KINDS].copy_from_slice(&error[0]);
        errors[(x - 1) * 2 * CAL_KINDS + CAL_KINDS..x * 2 * CAL_KINDS].copy_from_slice(&error[1]);
        reached = x;
    }
    values.truncate(reached * (nodes + 1) * CAL_KINDS);
    errors.truncate(reached * 2 * CAL_KINDS);
    Ok(CalendarTables {
        grid: grid.clone(), seconds, positions: reached, values, errors,
        defect: worst_defect, quadrature: worst_quadrature, left_out: worst_left_out,
    })
}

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
/// lot by a removal of own lots. A removal is no review event: the step's
/// event clock runs on through it. Over a step that starts at x the n(x)
/// lots ahead leave independently at the per-lot rate r(n(x)) frozen at
/// its start, so before a row's event at t the lot has moved up by
/// K ~ Binomial(n, 1 − e^{−rt}) lots: every table below reads its row as
/// the expectation over K (`removal_mixture`: all of the law but a tail
/// below binary64 on each side; the earlier positions' values and
/// convolutions are held). A removal carries no price change of its own:
/// the change accrues on the review rows. The in-flight windows and the
/// calendar tables read removal the same way, so the whole law, the
/// flights and the truncated law are one kernel (#407 K3).
///
/// With C and C_R the tables carry |C|⁺ and |C_R|⁺: the same expectations
/// with every price change along the path taken absolute (the class mark's
/// |d + ḡe| by `abs_impacts`, |k|, the rows' |change|), and the windows
/// |K^C|⁺ beside K^C. They are nondecreasing in the time, so they bound how
/// far C, C_R and K^C can move between two times (`TruncationError`).
///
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
///
/// Truncated at calendar nodes (final design §7/§10: K3 gives the joint law
/// at a boundary v, not only the whole step). For each node v_g of
/// `calendar` and position x, the Keep policy of the lot is cut at v_g:
///   A_g(x)  P(the lot fills by v_g before the order ends),
///   C_g(x)  E[price change from the start to that fill; it],
///   D_g(x)  E[min(time the lot rests, v_g)],
///   E^I_g(x), E^R_g(x)  P(the order ends unfilled by v_g on an improving /
///           receding own-side change; a trade that moves the touch and
///           does not fill the lot is a receding end, as for R),
///   C^R_g(x) E[price change from the start through that receding end; it].
/// The lot still rests at v_g with 1 − A − E^I − E^R. The event times form
/// the renewal process of the same rows, each with its own time law: the
/// tables are known at the nodes (v_0 = 0, where every table is 0), so at
/// node g a row is cut at the points v_g − v_h into pieces whose remaining
/// time v_g − t stays in one cell, and each piece enters with its exact
/// point mass, its conditional mean time and its price at that time
/// (`QueueCalendar`, `InventoryReview::calendar_pieces`). Every table, with
/// C and C^R split by sign (C = C⁺ − C⁻), is nondecreasing in its time, and
/// every equation below has nonnegative weights, so each node is solved as
/// a bracket (`calendar_solve`): a lower table that reads every cell at its
/// lower node, and an upper one that reads it at its upper node (a read of
/// the node itself, its own equation solved as p₀ is). The true table lies
/// between them at every node and position, and the published value is
/// their middle (`calendar_lot`). With, for node g, the pieces (t, w) by
/// row class and by the cell their remaining time falls in, and no removal:
///   A_g(x) = Σ_serving w [T(x) + (p ∗ A_{v−t})(x)] + Σ_ending w T(x) + Σ_leaving w A_{v−t}(x),
///   E^I_g(x) = Σ_improving w + Σ_serving w (p ∗ E^I_{v−t})(x) + Σ_leaving w E^I_{v−t}(x),
///   E^R_g(x) = Σ_receding w + Σ_ending w (1 − T(x)) + Σ_serving w (p ∗ E^R_{v−t})(x) + Σ_leaving w E^R_{v−t}(x),
///   D_g(x) = Σ_counted w t + Σ_later w v_g + Σ_serving w (p ∗ D_{v−t})(x) + Σ_leaving w D_{v−t}(x),
/// and C⁺, C⁻, C^R⁺, C^R⁻ carry the positive and negative parts of the
/// row's change as C and C_R do above (a serving trade of no ordinary
/// quantity leaves the lot, with its marks), A_{v−t} read at a bracket's
/// node.
///
/// Removal at the calendar nodes. The step's event clock runs on through
/// removals (a removal is no review event). Over an interval that starts at
/// x the n(x) lots ahead leave independently at the per-lot rate r(n(x))
/// frozen at its start (as the live scan's queue law), so before a piece's
/// event at t the lot has moved up by Binomial(n, 1 − e^{−rt}) lots; the
/// tables read the expectation over K, as the uncut tables (above), each
/// piece at its own mean time. The events after v leave the lot resting to
/// v wherever removals moved it. The per-lot rate frozen over an interval is
/// the law's own statement (the live scan's queue law). Each time's
/// binomial mixture leaves out at most ε over the largest mass of a group
/// read at that time on each side (`binomial_window`: a piece of small mass
/// reads fewer positions, each group's read within binary64 of its sum);
/// at x the reads then leave out at most tail(x) = Σ_t M_t·tail_t, and
/// through the equations, each keeping at least `least_own` of itself, the
/// reads of a table of magnitude S err by at most Σ_x tail(x)·S/least_own
/// (`QueueContinuation::removal_bound`).
///
/// Without removal, as x → ∞ (a lot no trade reaches) A and C are 0 and E,
/// D, C^R are the limits of the same recursion with every trade leaving the
/// lot where it is, or ending it when it moves the touch; each node's tables
/// end where they are their limits to the precision of the other tables.
/// With removal they run to the position limit like the others. The node
/// bracket is the time law's one approximation (its half width bounds it,
/// `TruncationError` 2); the first event's law is exact at every node: a
/// deterministic step of 1 s has no mass by any v < 1 s, an Exp(1) step has
/// 1 − e^{−v} by v.
fn queue_continuation(
    rows: &[QueueEventRow], in_flight_seconds: f64, calendar: &[f64], pieces: &[Vec<CalendarPiece>], resolution: &[f64],
    keep_tails: &[[f64; 2]], calendar_ranges: [&[(i64, i64)]; 2],
    pmfs: &[ServicePmf],
    impacts: &[ServicePmf], abs_impacts: &[ServicePmf], removal: &QueueContinuationRemoval,
    deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
) -> Result<QueueContinuationLaw> {
    if calendar.iter().any(|seconds| !(seconds.is_finite() && *seconds > 0.0))
        || calendar.windows(2).any(|pair| pair[0] >= pair[1]) || pieces.len() != calendar.len() || resolution.len() != calendar.len()
        || keep_tails.len() != calendar.len() || keep_tails.iter().flatten().any(|tail| !(0.0..=1.0).contains(tail))
        || pieces.iter().flatten().any(|piece| piece.row >= rows.len())
    {
        return Err("invalid queue continuation calendar".into());
    }
    let months = calendar.len();
    let cal: Vec<f64> = std::iter::once(0.0).chain(calendar.iter().copied()).collect();
    if impacts.len() != pmfs.len() || abs_impacts.len() != pmfs.len() {
        return Err("queue continuation price marks do not match the service quantity laws".into());
    }
    if !(in_flight_seconds.is_finite() && in_flight_seconds >= 0.0) {
        return Err("invalid queue continuation in-flight bound".into());
    }
    removal.validate()?;
    work.charge(rows.len().saturating_mul(3))?;
    let resting_seconds: f64 = rows.iter().map(|row| row.probability * row.elapsed_seconds).sum();
    let mut windows = vec![0.0];
    if in_flight_seconds > 0.0 {
        windows.extend(ARRIVAL_BOUNDARIES_NS.iter().map(|&ns| ns as f64 / 1e9).filter(|&seconds| seconds < in_flight_seconds));
        windows.push(in_flight_seconds);
    }
    let nodes = windows.len() - 1;
    let base = WINDOWS + WINDOW_TABLES * nodes;
    let tables = base + CALENDAR * months;
    work.charge(rows.len().saturating_mul(2 * nodes + 2 * months))?;
    let mut longest_fill = 0.0_f64;
    let mut sides = Vec::with_capacity(2);
    let mut work_parts = [0_usize; 4];
    // The sides are solved one after the other: each ends by `deadline` in
    // proportion to the positions it has to cover (a position costs the
    // same on either side), the ask by its share, the bid at `deadline`.
    let solve_started = std::time::Instant::now();
    let mut ended_by_budget = false;
    let limits = removal.position_limits.map(|limit| limit.max(1) as f64);
    let side_end = |side: i8| deadline.map(|deadline| {
        let share = if side < 0 { limits[0] / (limits[0] + limits[1]) } else { 1.0 };
        solve_started + deadline.saturating_duration_since(solve_started).mul_f64(share)
    });
    for side in [-1_i8, 1] {
        let side_end = side_end(side);
        // A same-price trade against the order (by its service measure),
        // and whether it also moved the order's own touch (it then ends the
        // order unless it fills the lot).
        let serves = |row: &QueueEventRow| match row.trade {
            Some((aggressor, measure)) if aggressor == -side => Some((measure, row.touch_changed)),
            _ => None,
        };
        // An own-side touch change without a trade: Some(true) receding,
        // Some(false) improving.
        let shifts = |row: &QueueEventRow| match row.shift {
            Some((shifted, up)) if shifted == side && row.trade.is_none() => Some(!up),
            _ => None,
        };
        // (measure, mass, mass × k, mass × |k|) of the serving trades that
        // keep the touch, and of those that end the order.
        let mut channels: Vec<(usize, f64, f64, f64)> = Vec::new();
        let mut ending: Vec<(usize, f64, f64, f64)> = Vec::new();
        let (mut idle_mark, mut idle_abs) = (0.0, 0.0);
        let (mut improve, mut recede, mut recede_mark, mut recede_abs) = (0.0, 0.0, 0.0, 0.0);
        for row in rows {
            if let Some(receding) = shifts(row) {
                if receding {
                    recede += row.probability;
                    recede_mark += row.probability * row.price_change_ticks;
                    recede_abs += row.probability * row.price_change_ticks.abs();
                } else {
                    improve += row.probability;
                }
            } else if let Some((measure, ends)) = serves(row) {
                if measure >= pmfs.len() {
                    return Err("queue service measure outside the market law".into());
                }
                let list = if ends { &mut ending } else { &mut channels };
                let add = (row.probability, row.probability * row.carried_ticks, row.probability * row.carried_ticks.abs());
                match list.iter_mut().find(|entry| entry.0 == measure) {
                    Some(entry) => {
                        entry.1 += add.0;
                        entry.2 += add.1;
                        entry.3 += add.2;
                    }
                    None => list.push((measure, add.0, add.1, add.2)),
                }
            } else {
                idle_mark += row.probability * row.price_change_ticks;
                idle_abs += row.probability * row.price_change_ticks.abs();
            }
        }
        // A serving trade of no ordinary quantity (S = 0) leaves the lot
        // where it is: it counts with the rows that leave it, with its marks.
        let (mut empty, mut empty_mark, mut empty_abs) = (0.0, 0.0, 0.0);
        for &(measure, mass, carried, carried_abs) in &channels {
            let zero = pmfs[measure].zero();
            empty += mass * zero;
            empty_mark += mass * impacts[measure].zero() + carried * zero;
            empty_abs += mass * abs_impacts[measure].zero() + carried_abs * zero;
        }
        let (idle_mark, idle_abs) = (idle_mark + empty_mark, idle_abs + empty_abs);
        let ended: f64 = ending.iter().map(|entry| entry.1).sum();
        // ω: the order's own touch changes, with a trade or without.
        let terminal = improve + recede + ended;
        if !(terminal.is_finite() && terminal > 0.0) {
            return Err("Unknown: the queue service law has no own-side touch change that ends a resting order".into());
        }
        let beyond_rest = resting_seconds / terminal;
        // 1 − p₀: the own touch changes or the order's side is served by an
        // ordinary quantity.
        let stay = terminal + channels.iter().map(|entry| entry.1).sum::<f64>() - empty;
        // Limits past the positions any serving trade reaches (no removal):
        // R(∞) ω = ω_R + Σ_e π_e, and C_R(∞) ω = R(∞)(M₀ + Σ_c [π_c I_c(1) + κ_c(1 − z_c)])
        // + M_R + Σ_e [π_e I_e(0) + κ_e]; |C_R|⁺ the same with every change
        // taken absolute.
        let receded_limit = (recede + ended) / terminal;
        let passing_mark = idle_mark + channels.iter()
            .map(|&(measure, mass, carried, _)| mass * impacts[measure].tail(1) + carried * (1.0 - pmfs[measure].zero())).sum::<f64>();
        let passing_abs = idle_abs + channels.iter()
            .map(|&(measure, mass, _, carried)| mass * abs_impacts[measure].tail(1) + carried * (1.0 - pmfs[measure].zero())).sum::<f64>();
        let ending_mark: f64 = ending.iter().map(|&(measure, mass, carried, _)| mass * impacts[measure].tail(0) + carried).sum();
        let ending_abs: f64 = ending.iter().map(|&(measure, mass, _, carried)| mass * abs_impacts[measure].tail(0) + carried).sum();
        let mut beyond = vec![0.0; tables];
        beyond[REST_SECONDS] = beyond_rest;
        beyond[RECEDE] = receded_limit;
        beyond[RECEDE_MARK] = (receded_limit * passing_mark + recede_mark + ending_mark) / terminal;
        // The |·|⁺ tables serve only the calendar's error bounds: without
        // calendar nodes they are neither solved nor held.
        let absolute = months > 0;
        if absolute {
            beyond[ABS_RECEDE_MARK] = (receded_limit * passing_abs + recede_abs + ending_abs) / terminal;
        }
        let mut serving: Vec<usize> = channels.iter().chain(&ending).map(|entry| entry.0).collect();
        serving.sort_unstable();
        serving.dedup();
        // A row's mass at one time into its group, by the row's class: an
        // own-side change, a serving trade (keeping the touch, or ending
        // the order), or a row that leaves the lot (a serving trade's S = 0
        // included). In flight (a Cancel sent) the order stays exposed
        // whatever the touch does: every serving trade serves it and a
        // receding change leaves it where it is.
        let serving_index = |measure: usize| serving.iter().position(|&entry| entry == measure)
            .ok_or_else(|| -> String { "queue continuation lost its serving measure".into() });
        let classify = |group: &mut CalendarGroup, row: &QueueEventRow, weight: f64, change: f64, carried: f64, in_flight: bool| -> Result<()> {
            group.mass += weight;
            match (shifts(row), serves(row)) {
                (Some(true), _) if !in_flight => {
                    group.recede += weight;
                    group.recede_mark += weight * change;
                    group.recede_abs += weight * change.abs();
                }
                (Some(false), _) => group.improve += weight,
                (_, Some((measure, ends))) => {
                    let at = serving_index(measure)?;
                    let ends = ends && !in_flight;
                    let entry = if ends { &mut group.ending[at] } else { &mut group.serve[at] };
                    entry[0] += weight;
                    entry[1] += weight * carried;
                    entry[2] += weight * carried.abs();
                    if !ends {
                        // S = 0 leaves the lot where it is.
                        let zero = pmfs[measure].zero();
                        group.leave.0 += weight * zero;
                        group.leave.1 += weight * (impacts[measure].zero() + carried * zero);
                        group.leave.2 += weight * (abs_impacts[measure].zero() + carried.abs() * zero);
                    }
                }
                _ => {
                    group.leave.0 += weight;
                    group.leave.1 += weight * change;
                    group.leave.2 += weight * change.abs();
                }
            }
            Ok(())
        };
        let empty_group = |time: f64, split: [(usize, f64); 2]| CalendarGroup {
            time, time_index: 0, split,
            mass: 0.0, improve: 0.0, recede: 0.0, recede_mark: 0.0, recede_abs: 0.0, leave: (0.0, 0.0, 0.0),
            serve: vec![[0.0; 3]; serving.len()], ending: vec![[0.0; 3]; serving.len()],
        };
        let add_group = |groups: &mut Vec<CalendarGroup>, time: f64, split: [(usize, f64); 2]| -> usize {
            match groups.iter().position(|group| group.time == time) {
                Some(index) => index,
                None => {
                    groups.push(empty_group(time, split));
                    groups.len() - 1
                }
            }
        };
        // The whole step: each row at its own conditional time (the tables
        // W … |C_R|⁺ read a row's event at that time).
        let mut whole_groups: Vec<CalendarGroup> = Vec::new();
        for row in rows.iter().filter(|row| row.probability > 0.0) {
            let index = add_group(&mut whole_groups, row.elapsed_seconds, [(0, 1.0), (0, 0.0)]);
            classify(&mut whole_groups[index], row, row.probability, row.price_change_ticks, row.carried_ticks, false)?;
        }
        // In-flight windows: per window g, the rows inside it at their own
        // times, by the window their remaining time falls to. An improving
        // own-side change puts the order behind the touch, which a
        // same-price trade does not reach: it ends the exposure.
        let mut window_groups: Vec<Vec<CalendarGroup>> = Vec::with_capacity(nodes);
        for g in 1..=nodes {
            let mut groups = Vec::new();
            for row in rows.iter().filter(|row| row.probability > 0.0 && (row.elapsed_seconds < windows[g] || row.elapsed_seconds == 0.0)) {
                if shifts(row) == Some(false) {
                    continue;
                }
                let index = add_group(&mut groups, row.elapsed_seconds, calendar_split(&windows, g, windows[g] - row.elapsed_seconds));
                classify(&mut groups[index], row, row.probability, row.price_change_ticks, row.carried_ticks, true)?;
            }
            let own: f64 = groups.iter().map(|group| group.split.iter().filter(|(h, _)| *h == g).map(|(_, share)| share).sum::<f64>()
                * group.leave.0).sum();
            if !(own < 1.0) {
                return Err("Unknown: a queue in-flight window has no event that moves it".into());
            }
            window_groups.push(groups);
        }
        // Calendar nodes: each row's pieces (`QueueCalendar`), by the piece's
        // mean time, row class and the node its remaining time falls to.
        let event_mass: f64 = rows.iter().map(|row| row.probability).sum();
        let mut calendar_nodes: Vec<CalendarNode> = Vec::with_capacity(months);
        for g in 1..=months {
            let v = cal[g];
            let mut node = CalendarNode { groups: Vec::new(), later: event_mass };
            for piece in &pieces[g - 1] {
                let (row, time, weight) = (&rows[piece.row], piece.seconds, piece.mass);
                if !(weight > 0.0) {
                    continue;
                }
                if !(time.is_finite() && time >= 0.0 && time <= v) {
                    return Err("queue calendar piece outside its node".into());
                }
                node.later -= weight;
                let index = add_group(&mut node.groups, time, calendar_split(&cal, g, v - time));
                classify(&mut node.groups[index], row, weight, piece.change_ticks, piece.carried_ticks, false)?;
            }
            // Rounding of the pieces against the rows' sum only.
            node.later = node.later.max(0.0);
            calendar_nodes.push(node);
        }
        // Every group's time, sorted: removal reads the position at each of
        // them once per x.
        let mut times: Vec<f64> = whole_groups.iter().chain(window_groups.iter().flatten())
            .chain(calendar_nodes.iter().flat_map(|node| node.groups.iter())).map(|group| group.time).collect();
        times.sort_by(f64::total_cmp);
        times.dedup();
        // Per time, the largest mass of a group read there: a mixture may
        // leave out ε over that mass on each side (`binomial_window`), so no
        // group's read moves by more than binary64 of its own sum.
        let mut time_mass = vec![0.0_f64; times.len()];
        for group in whole_groups.iter_mut().chain(window_groups.iter_mut().flatten())
            .chain(calendar_nodes.iter_mut().flat_map(|node| node.groups.iter_mut()))
        {
            group.time_index = times.partition_point(|&time| time < group.time);
            time_mass[group.time_index] = time_mass[group.time_index].max(group.mass);
        }
        // The calendar limits as x → ∞ without removal: no trade reaches the
        // lot, and a trade that moves the touch ends the order unfilled.
        // The least share a family's equation keeps of itself (1 − its own
        // reads): the removal tails' error is carried through it.
        let mut least_own = 1.0_f64;
        // Per node, the lower and upper limits (`calendar_solve`): A, C⁺ and
        // C⁻ are zero there.
        let mut limits = vec![[[0.0_f64; CAL_KINDS]; 2]; months + 1];
        let positive = |signed: f64, absolute: f64| (absolute + signed) / 2.0;
        let negative = |signed: f64, absolute: f64| (absolute - signed) / 2.0;
        for g in 1..=months {
            let node = &calendar_nodes[g - 1];
            let mut common = [0.0_f64; CAL_KINDS];
            common[CAL_REST] = node.later * cal[g];
            let mut sum = [[0.0_f64; CAL_KINDS]; 2];
            let mut own = [[0.0_f64; 3]; 2];
            for group in &node.groups {
                common[CAL_IMPROVE] += group.improve;
                common[CAL_RECEDE] += group.recede;
                common[CAL_RECEDE_RISE] += positive(group.recede_mark, group.recede_abs);
                common[CAL_RECEDE_FALL] += negative(group.recede_mark, group.recede_abs);
                common[CAL_REST] += group.mass * group.time;
                let (mut mass, mut change, mut change_abs) = group.leave;
                for (at, &measure) in serving.iter().enumerate() {
                    let [served, carried, carried_abs] = group.serve[at];
                    let passing = 1.0 - pmfs[measure].zero();
                    mass += served * passing;
                    change += served * impacts[measure].tail(1) + carried * passing;
                    change_abs += served * abs_impacts[measure].tail(1) + carried_abs * passing;
                    let [ended_mass, ended_carried, ended_abs] = group.ending[at];
                    common[CAL_RECEDE] += ended_mass;
                    let (mark, mark_abs) = (ended_mass * impacts[measure].tail(0) + ended_carried,
                        ended_mass * abs_impacts[measure].tail(0) + ended_abs);
                    common[CAL_RECEDE_RISE] += positive(mark, mark_abs);
                    common[CAL_RECEDE_FALL] += negative(mark, mark_abs);
                }
                let (rise, fall) = (positive(change, change_abs), negative(change, change_abs));
                for (bracket, &h) in calendar_bracket(group.split).iter().enumerate() {
                    if h == g {
                        own[bracket][0] += mass;
                        own[bracket][1] += rise;
                        own[bracket][2] += fall;
                    } else if h >= 1 {
                        let read = &limits[h][bracket];
                        let into = &mut sum[bracket];
                        into[CAL_IMPROVE] += mass * read[CAL_IMPROVE];
                        into[CAL_RECEDE] += mass * read[CAL_RECEDE];
                        into[CAL_REST] += mass * read[CAL_REST];
                        into[CAL_RECEDE_RISE] += mass * read[CAL_RECEDE_RISE] + rise * read[CAL_RECEDE];
                        into[CAL_RECEDE_FALL] += mass * read[CAL_RECEDE_FALL] + fall * read[CAL_RECEDE];
                    }
                }
            }
            for bracket in &mut sum {
                for (into, add) in bracket.iter_mut().zip(common) {
                    *into += add;
                }
            }
            let cap = [0.0, cal[g], 1.0, 1.0, 0.0, 0.0, beyond[ABS_RECEDE_MARK], beyond[ABS_RECEDE_MARK]];
            let (solved, kept) = calendar_solve(&sum, &own, &cap);
            if kept > 0.0 {
                least_own = least_own.min(kept);
            }
            limits[g] = solved;
            for (bracket, tables) in solved.iter().enumerate() {
                for (kind, &value) in tables.iter().enumerate() {
                    beyond[base + CALENDAR * (g - 1) + CAL_KINDS * bracket + kind] = value;
                }
            }
        }
        // The serving measures each family convolves.
        let calendar_served: Vec<bool> = (0..serving.len())
            .map(|at| calendar_nodes.iter().flat_map(|node| node.groups.iter()).any(|group| group.serve[at][0] != 0.0)).collect();
        let window_served: Vec<bool> = (0..serving.len())
            .map(|at| window_groups.iter().flatten().any(|group| group.serve[at][0] != 0.0)).collect();
        // One copy of every table per serving measure, carrying its ratio.
        let mut series: Vec<Vec<Series>> = serving.iter().map(|&measure| {
            let ratio = pmfs[measure].ratio();
            beyond.iter().map(|&value| Series::new(ratio, value)).collect()
        }).collect();
        let side_index = usize::from(side > 0);
        let removal_rate = removal.per_lot_rates[side_index];
        let position_limit = removal.position_limits[side_index].max(1);
        // The positions whose calendar nodes are solved (all without
        // ranges); elsewhere each node is its bracket from the uncut tables
        // alone (`calendar_solve`'s caps and the Keep tail's floor).
        let ranges = calendar_ranges[side_index];
        let solving = |x: i64| ranges.is_empty() || ranges.iter().any(|&(first, last)| first <= x && x <= last);
        // A calendar's tables run to their positions (the solve's memory
        // admitted for them, `calendar_solve_bytes`): allocated once.
        if months > 0 {
            for table in series.iter_mut().flatten() {
                table.reserve(usize::try_from(position_limit).unwrap_or(0));
            }
        }
        // Convolutions per measure and position: the whole tables 12, each
        // window 5, each calendar node 12 per bracket.
        let convolutions = if months > 0 { 12 + 5 * nodes + 2 * CAL_CONVOLVED * months } else { 8 + 3 * nodes };
        // The reads themselves are charged per position once their removal
        // mixtures are known (each group reads every position of its own).
        let per_position = serving.iter().map(|&measure| pmfs[measure].work()).sum::<usize>()
            .saturating_mul(convolutions).saturating_add(tables);
        let per_read = 8 * serving.len() + 16;
        let (mut mark_scale, mut time_scale) = (0.0_f64, 0.0_f64);
        let mut values = vec![0.0; tables];
        // With removal a read reaches earlier positions: their convolutions
        // (whole 12, windows 5, calendar 12 per measure, node and bracket).
        let mut whole_history: Vec<Vec<[f64; 12]>> = Vec::new();
        let mut window_history: Vec<Vec<Vec<[f64; 5]>>> = Vec::new();
        let mut calendar_history: Vec<Vec<Vec<[[f64; CAL_CONVOLVED]; 2]>>> = Vec::new();
        // A calendar node whose tables are their limits to precision.
        let mut calendar_closed = vec![false; months + 1];
        // Σ over the positions of the largest removal tail left out of a read.
        let mut removal_tails = 0.0_f64;
        let mut complete = true;
        // An in-flight window whose tables have fallen below precision: it
        // is zero from there on and holds no further position.
        let mut closed = vec![false; nodes + 1];
        // (T, I, |I|) of each serving measure at the current position.
        let mut tails = vec![[0.0_f64; 3]; serving.len()];
        // The calendar nodes' gathered weights (reused at every node and x).
        let (mut direct, mut ending_at, mut through, mut leaving): (Vec<[f64; 3]>, Vec<[f64; 3]>, Vec<[f64; 3]>, Vec<[f64; 3]>) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let amplification = stay / terminal;
        let mut x: i64 = 0;
        loop {
            // Past its time or the solve's resources the table ends where it
            // has reached: deeper positions are incomplete (Unknown to an
            // order that needs one), the law itself stands.
            if side_end.is_some_and(|end| std::time::Instant::now() >= end) {
                (complete, ended_by_budget) = (false, true);
                break;
            }
            let admitted = work.charge(per_position)
                .and_then(|()| reserve_solver_items::<f64>(work, series.len().saturating_mul(3 * tables)))
                .and_then(|()| if removal_rate > 0.0 {
                    reserve_solver_items::<f64>(work, serving.len().saturating_mul(convolutions))
                } else {
                    Ok(())
                });
            match admitted {
                Ok(()) => {}
                Err(reason) if super::inventory::solver_resource_exhausted(&reason) => {
                    (complete, ended_by_budget) = (false, true);
                    break;
                }
                Err(reason) => return Err(reason),
            }
            x = x.checked_add(1).ok_or("queue continuation position overflow")?;
            for (at, &measure) in serving.iter().enumerate() {
                tails[at] = [pmfs[measure].tail(x), impacts[measure].tail(x), abs_impacts[measure].tail(x)];
            }
            // Removal (see above): the n lots ahead thinned at the per-lot rate
            // r(n) = ωκL/(ωn + L − n), L = max(level, n), frozen at x
            // (`QueueRemovalLaw::ahead_rate`; n = max(x − Q̄, 0), zero at
            // x = 1): at an event t seconds later the lot is at x − K,
            // K ~ Binomial(n, 1 − e^{−rt}), read exactly over K but for a
            // tail below binary64 (`removal_mixture`).
            let ahead = (x - removal.own_lots).max(0);
            let per_lot = if ahead > 0 { removal.per_lot_rate(side_index, ahead) } else { 0.0 };
            let mut mixes: Vec<Vec<(i64, f64)>> = Vec::with_capacity(times.len());
            // Σ over the times of a group's mass times its mixture's tail: at
            // most what a family's reads leave out at this position.
            let mut largest_tail = 0.0_f64;
            let mut mixed = Ok(());
            for (&time, &mass) in times.iter().zip(&time_mass) {
                let tolerance = if mass > f64::EPSILON { f64::EPSILON / mass } else { 1.0 };
                match removal_mixture(ahead.unsigned_abs(), -(-per_lot * time).exp_m1(), tolerance, work) {
                    Ok((weights, tail)) => {
                        largest_tail += mass * tail;
                        mixes.push(weights.into_iter().map(|(removed, weight)| (x - removed as i64, weight)).collect());
                    }
                    Err(reason) => {
                        mixed = Err(reason);
                        break;
                    }
                }
            }
            // Every group reads every position of its time's mixture, for
            // each serving measure: charged here at that width, with the
            // mixtures' own storage.
            let reads: usize = whole_groups.iter().chain(window_groups.iter().flatten())
                .map(|group| mixes.get(group.time_index).map_or(0, Vec::len)).sum();
            // A calendar node gathers its groups' weights by position, bracket
            // and node first (each weight a few additions), then reads each
            // of them once: per bracket and node, from the lowest position a
            // group reads there to x; the trades' own ends over the node's
            // whole span.
            let lowest = |group: &CalendarGroup| mixes.get(group.time_index)
                .and_then(|mix| mix.iter().map(|&(y, _)| y).min()).unwrap_or(x);
            let solve_here = solving(x);
            let solved_nodes = if solve_here { calendar_nodes.as_slice() } else { &[] };
            let node_low: Vec<i64> = solved_nodes.iter().map(|node| node.groups.iter().map(lowest).min().unwrap_or(x)).collect();
            let mut node_reach: Vec<Vec<[i64; 2]>> = Vec::with_capacity(solved_nodes.len());
            for (index, node) in solved_nodes.iter().enumerate() {
                let mut reach = vec![[x + 1; 2]; index + 2];
                for group in &node.groups {
                    let low = lowest(group);
                    for (bracket, &h) in calendar_bracket(group.split).iter().enumerate() {
                        reach[h][bracket] = reach[h][bracket].min(low);
                    }
                }
                node_reach.push(reach);
            }
            let gathered: usize = solved_nodes.iter().flat_map(|node| node.groups.iter())
                .map(|group| mixes.get(group.time_index).map_or(0, Vec::len)).sum::<usize>()
                .saturating_mul(12 * serving.len() + 6);
            let evaluated: usize = node_low.iter().zip(&node_reach).map(|(&low, reach)| {
                let ends = ((x - low + 1) as usize).saturating_mul(12 * serving.len());
                let reads: usize = reach.iter().skip(1).flatten().map(|&from| (x + 1 - from).max(0) as usize).sum();
                ends.saturating_add(reads.saturating_mul(12 * serving.len() + 12))
            }).sum();
            let admitted = mixed
                .and_then(|()| work.charge(reads.saturating_mul(per_read).saturating_add(gathered).saturating_add(evaluated)))
                .and_then(|()| reserve_solver_items::<(i64, f64)>(work, mixes.iter().map(Vec::len).sum()))
                .and_then(|()| reserve_solver_items::<[f64; 3]>(work, node_low.iter().map(|&low| (x - low + 1) as usize).max().unwrap_or(0)
                    .saturating_mul((months + 1).saturating_mul(2 * serving.len() + 2).saturating_add(2 * serving.len()))));
            match admitted {
                Ok(()) => {}
                Err(reason) if super::inventory::solver_resource_exhausted(&reason) => {
                    // The position is not solved: the tables end before it.
                    x -= 1;
                    (complete, ended_by_budget) = (false, true);
                    break;
                }
                Err(reason) => return Err(reason),
            }
            for (part, amount) in work_parts.iter_mut().zip([per_position, reads.saturating_mul(per_read), gathered, evaluated]) {
                *part = part.saturating_add(amount);
            }
            removal_tails += largest_tail;
            let held = |values: &[f64], table: usize, y: i64| -> Result<f64> {
                if y == x { Ok(values[table]) } else {
                    series.first().map(|tables| tables[table].value(y)).ok_or_else(|| "queue continuation lost its tables".into())
                }
            };
            let tails_at = |at: usize, measure: usize, y: i64| -> [f64; 3] {
                if y == x { tails[at] } else { [pmfs[measure].tail(y), impacts[measure].tail(y), abs_impacts[measure].tail(y)] }
            };
            // The whole tables: W, C, F, D, R, C_R, |C|⁺, |C_R|⁺, from the
            // convolutions [W, I∗W, C, F, D, R, I∗R, C_R, |I|∗W, |C|⁺, |I|∗R, |C_R|⁺].
            let mut convolved_whole = vec![[0.0_f64; 12]; serving.len()];
            for (at, &measure) in serving.iter().enumerate() {
                let (pmf, impact, abs_impact, held) = (&pmfs[measure], &impacts[measure], &abs_impacts[measure], &series[at]);
                convolved_whole[at] = [
                    pmf.convolve(&held[FILL], x, x - 1)?, impact.convolve(&held[FILL], x, x - 1)?,
                    pmf.convolve(&held[MARK], x, x - 1)?, pmf.convolve(&held[FILL_SECONDS], x, x - 1)?,
                    pmf.convolve(&held[REST_SECONDS], x, x - 1)?, pmf.convolve(&held[RECEDE], x, x - 1)?,
                    impact.convolve(&held[RECEDE], x, x - 1)?, pmf.convolve(&held[RECEDE_MARK], x, x - 1)?,
                    0.0, 0.0, 0.0, 0.0,
                ];
                if absolute {
                    convolved_whole[at][8..].copy_from_slice(&[
                        abs_impact.convolve(&held[FILL], x, x - 1)?, pmf.convolve(&held[ABS_MARK], x, x - 1)?,
                        abs_impact.convolve(&held[RECEDE], x, x - 1)?, pmf.convolve(&held[ABS_RECEDE_MARK], x, x - 1)?,
                    ]);
                }
            }
            let whole_at = |at: usize, y: i64| -> [f64; 12] {
                if y == x { convolved_whole[at] } else { whole_history[(y - 1) as usize][at] }
            };
            let mut sum = [0.0_f64; WINDOWS];
            let (mut own_mass, mut own_change, mut own_abs, mut own_time) = (0.0, 0.0, 0.0, 0.0);
            for group in &whole_groups {
                let t = group.time;
                sum[REST_SECONDS] += group.mass * t;
                sum[RECEDE] += group.recede;
                sum[RECEDE_MARK] += group.recede_mark;
                sum[ABS_RECEDE_MARK] += group.recede_abs;
                for &(y, weight) in &mixes[group.time_index] {
                    for (at, &measure) in serving.iter().enumerate() {
                        let [tail, tail_mark, tail_abs] = tails_at(at, measure, y);
                        let [ended_mass, ended_carried, ended_abs] = group.ending[at];
                        if ended_mass != 0.0 {
                            // Filled by the trade, or ended unfilled by its touch change.
                            let (mass, carried, carried_abs) = (weight * ended_mass, weight * ended_carried, weight * ended_abs);
                            sum[FILL] += mass * tail;
                            sum[MARK] += mass * tail_mark + carried * tail;
                            sum[ABS_MARK] += mass * tail_abs + carried_abs * tail;
                            sum[FILL_SECONDS] += mass * t * tail;
                            sum[RECEDE] += mass * (1.0 - tail);
                            sum[RECEDE_MARK] += mass * (impacts[measure].tail(0) - tail_mark) + carried * (1.0 - tail);
                            sum[ABS_RECEDE_MARK] += mass * (abs_impacts[measure].tail(0) - tail_abs) + carried_abs * (1.0 - tail);
                        }
                        let [served, carried, carried_abs] = group.serve[at];
                        if served == 0.0 {
                            continue;
                        }
                        let (mass, carried, carried_abs) = (weight * served, weight * carried, weight * carried_abs);
                        let c = whole_at(at, y);
                        let reached = tail + c[0];
                        sum[FILL] += mass * reached;
                        sum[MARK] += mass * (tail_mark + c[1] + c[2]) + carried * reached;
                        sum[ABS_MARK] += mass * (tail_abs + c[8] + c[9]) + carried_abs * reached;
                        sum[FILL_SECONDS] += mass * (t * reached + c[3]);
                        sum[REST_SECONDS] += mass * c[4];
                        sum[RECEDE] += mass * c[5];
                        sum[RECEDE_MARK] += mass * (c[6] + c[7]) + carried * c[5];
                        sum[ABS_RECEDE_MARK] += mass * (c[10] + c[11]) + carried_abs * c[5];
                    }
                    let (mass, change, change_abs) = (weight * group.leave.0, weight * group.leave.1, weight * group.leave.2);
                    if mass == 0.0 {
                        continue;
                    }
                    if y == x {
                        own_mass += mass;
                        own_change += change;
                        own_abs += change_abs;
                        own_time += mass * t;
                        continue;
                    }
                    let [w, c, f, d, r, c_r, a, a_r] = [FILL, MARK, FILL_SECONDS, REST_SECONDS, RECEDE, RECEDE_MARK, ABS_MARK, ABS_RECEDE_MARK]
                        .map(|table| held(&values, table, y));
                    let (w, c, f, d, r, c_r, a, a_r) = (w?, c?, f?, d?, r?, c_r?, a?, a_r?);
                    sum[FILL] += mass * w;
                    sum[MARK] += mass * c + change * w;
                    sum[ABS_MARK] += mass * a + change_abs * w;
                    sum[FILL_SECONDS] += mass * (f + t * w);
                    sum[REST_SECONDS] += mass * d;
                    sum[RECEDE] += mass * r;
                    sum[RECEDE_MARK] += mass * c_r + change * r;
                    sum[ABS_RECEDE_MARK] += mass * a_r + change_abs * r;
                }
            }
            let own = 1.0 - own_mass;
            if !(own > 0.0) {
                return Err("Unknown: the queue service law has no event that moves a resting lot".into());
            }
            least_own = least_own.min(own);
            let fill = (sum[FILL] / own).clamp(0.0, 1.0);
            let r_value = (sum[RECEDE] / own).clamp(0.0, 1.0);
            values[FILL] = fill;
            values[MARK] = (sum[MARK] + own_change * fill) / own;
            values[ABS_MARK] = if absolute { (sum[ABS_MARK] + own_abs * fill) / own } else { 0.0 };
            values[FILL_SECONDS] = (sum[FILL_SECONDS] + own_time * fill) / own;
            values[REST_SECONDS] = sum[REST_SECONDS] / own;
            values[RECEDE] = r_value;
            values[RECEDE_MARK] = (sum[RECEDE_MARK] + own_change * r_value) / own;
            values[ABS_RECEDE_MARK] = if absolute { (sum[ABS_RECEDE_MARK] + own_abs * r_value) / own } else { 0.0 };
            // The in-flight windows: K, K^C, |K^C|⁺ of each, from the
            // convolutions [K, I∗K, K^C, |I|∗K, |K^C|⁺].
            let mut convolved_window = vec![vec![[0.0_f64; 5]; nodes + 1]; serving.len()];
            for (at, &measure) in serving.iter().enumerate() {
                if !window_served[at] {
                    continue;
                }
                let (pmf, impact, abs_impact, held) = (&pmfs[measure], &impacts[measure], &abs_impacts[measure], &series[at]);
                for h in 1..=nodes {
                    let table = |kind: usize| &held[WINDOWS + WINDOW_TABLES * (h - 1) + kind];
                    convolved_window[at][h] = [
                        pmf.convolve(table(0), x, x - 1)?, impact.convolve(table(0), x, x - 1)?, pmf.convolve(table(1), x, x - 1)?,
                        0.0, 0.0,
                    ];
                    if absolute {
                        convolved_window[at][h][3] = abs_impact.convolve(table(0), x, x - 1)?;
                        convolved_window[at][h][4] = pmf.convolve(table(2), x, x - 1)?;
                    }
                }
            }
            let window_at = |at: usize, h: usize, y: i64| -> [f64; 5] {
                if y == x { convolved_window[at][h] } else { window_history[(y - 1) as usize][at][h] }
            };
            for g in 1..=nodes {
                let index = |kind: usize| WINDOWS + WINDOW_TABLES * (g - 1) + kind;
                if closed[g] {
                    for kind in 0..WINDOW_TABLES {
                        values[index(kind)] = 0.0;
                    }
                    continue;
                }
                let mut sum = [0.0_f64; WINDOW_TABLES];
                let (mut own_mass, mut own_change, mut own_abs) = (0.0, 0.0, 0.0);
                for group in &window_groups[g - 1] {
                    for &(y, weight) in &mixes[group.time_index] {
                        for (at, &measure) in serving.iter().enumerate() {
                            let [served, carried, carried_abs] = group.serve[at];
                            if served == 0.0 {
                                continue;
                            }
                            let [tail, tail_mark, tail_abs] = tails_at(at, measure, y);
                            let (mass, carried, carried_abs) = (weight * served, weight * carried, weight * carried_abs);
                            sum[0] += mass * tail;
                            sum[1] += mass * tail_mark + carried * tail;
                            sum[2] += mass * tail_abs + carried_abs * tail;
                            for (h, share) in group.split {
                                if h == 0 || share == 0.0 {
                                    continue;
                                }
                                let c = window_at(at, h, y);
                                let (mass, carried, carried_abs) = (share * mass, share * carried, share * carried_abs);
                                sum[0] += mass * c[0];
                                sum[1] += mass * (c[1] + c[2]) + carried * c[0];
                                sum[2] += mass * (c[3] + c[4]) + carried_abs * c[0];
                            }
                        }
                        for (h, share) in group.split {
                            let (mass, change, change_abs) = (weight * share * group.leave.0, weight * share * group.leave.1, weight * share * group.leave.2);
                            if h == 0 || mass == 0.0 {
                                continue;
                            }
                            if h == g && y == x {
                                own_mass += mass;
                                own_change += change;
                                own_abs += change_abs;
                                continue;
                            }
                            let table = |kind: usize| WINDOWS + WINDOW_TABLES * (h - 1) + kind;
                            let (k, k_mark, k_abs) = (held(&values, table(0), y)?, held(&values, table(1), y)?, held(&values, table(2), y)?);
                            sum[0] += mass * k;
                            sum[1] += mass * k_mark + change * k;
                            sum[2] += mass * k_abs + change_abs * k;
                        }
                    }
                }
                let own = 1.0 - own_mass;
                if !(own > 0.0) {
                    return Err("Unknown: a queue in-flight window has no event that moves it".into());
                }
                least_own = least_own.min(own);
                let within = (sum[0] / own).clamp(0.0, 1.0);
                values[index(0)] = within;
                values[index(1)] = (sum[1] + own_change * within) / own;
                values[index(2)] = if absolute { (sum[2] + own_abs * within) / own } else { 0.0 };
            }
            // The calendar nodes (see above): per serving measure, node and
            // bracket the convolutions [A, I∗A, |I|∗A, C⁺, C⁻, D, E^I, E^R,
            // I∗E^R, |I|∗E^R, C^R⁺, C^R⁻] (index `CAL_CONVOLVED`), then each
            // node in increasing v, a node reading the earlier ones at x.
            let mut convolved_calendar = vec![vec![[[0.0_f64; CAL_CONVOLVED]; 2]; months + 1]; serving.len()];
            for (at, &measure) in serving.iter().enumerate() {
                if !calendar_served[at] {
                    continue;
                }
                let (pmf, impact, abs_impact, held) = (&pmfs[measure], &impacts[measure], &abs_impacts[measure], &series[at]);
                for h in 1..=months {
                    for bracket in 0..2 {
                        let table = |kind: usize| &held[base + CALENDAR * (h - 1) + CAL_KINDS * bracket + kind];
                        convolved_calendar[at][h][bracket] = [
                            pmf.convolve(table(CAL_FILL), x, x - 1)?, impact.convolve(table(CAL_FILL), x, x - 1)?,
                            abs_impact.convolve(table(CAL_FILL), x, x - 1)?,
                            pmf.convolve(table(CAL_RISE), x, x - 1)?, pmf.convolve(table(CAL_FALL), x, x - 1)?,
                            pmf.convolve(table(CAL_REST), x, x - 1)?, pmf.convolve(table(CAL_IMPROVE), x, x - 1)?,
                            pmf.convolve(table(CAL_RECEDE), x, x - 1)?, impact.convolve(table(CAL_RECEDE), x, x - 1)?,
                            abs_impact.convolve(table(CAL_RECEDE), x, x - 1)?,
                            pmf.convolve(table(CAL_RECEDE_RISE), x, x - 1)?, pmf.convolve(table(CAL_RECEDE_FALL), x, x - 1)?,
                        ];
                    }
                }
            }
            let calendar_at = |at: usize, h: usize, bracket: usize, y: i64| -> [f64; CAL_CONVOLVED] {
                if y == x { convolved_calendar[at][h][bracket] } else { calendar_history[(y - 1) as usize][at][h][bracket] }
            };
            let m = serving.len();
            // The caps of the upper tables at x (`calendar_solve`): the
            // probabilities 1, D the node's time, the price changes of each
            // sign the uncut |C|⁺ and |C_R|⁺ (each nondecreasing in time).
            let (rise_cap, recede_cap) = (values[ABS_MARK], values[ABS_RECEDE_MARK]);
            for g in 1..=months {
                let index = |bracket: usize, kind: usize| base + CALENDAR * (g - 1) + CAL_KINDS * bracket + kind;
                if calendar_closed[g] {
                    for table in index(0, 0)..index(0, 0) + CALENDAR {
                        values[table] = beyond[table];
                    }
                    continue;
                }
                if !solve_here {
                    // Outside the ranges: 0 below (the Keep tail's floor for
                    // the ends' probabilities), the caps above, every table
                    // within them whatever the node reads.
                    let kappa = keep_tails[g - 1][side_index];
                    let improving = (1.0 - values[FILL] - values[RECEDE]).max(0.0);
                    let high = [values[FILL], cal[g].min(values[REST_SECONDS]), improving, values[RECEDE],
                        rise_cap, rise_cap, recede_cap, recede_cap];
                    let mut low = [0.0_f64; CAL_KINDS];
                    for kind in [CAL_FILL, CAL_IMPROVE, CAL_RECEDE] {
                        low[kind] = (high[kind] - kappa).max(0.0);
                    }
                    for kind in 0..CAL_KINDS {
                        values[index(0, kind)] = low[kind];
                        values[index(1, kind)] = high[kind];
                    }
                    continue;
                }
                let v = cal[g];
                let node = &calendar_nodes[g - 1];
                let mut common = [0.0_f64; CAL_KINDS];
                common[CAL_REST] = node.later * v;
                let mut sum = [[0.0_f64; CAL_KINDS]; 2];
                let mut own = [[0.0_f64; 3]; 2];
                // The node's weights by position y ∈ [low, x] (index i), and
                // by bracket, node h and position: the serving trades' direct
                // reach and their reads of node h's convolutions, the ending
                // trades, and the rows that leave the lot read at node h. An
                // exact regrouping of the node's sums over its groups and
                // their removal mixtures.
                let low = node_low[g - 1];
                let reach = &node_reach[g - 1];
                let span = (x - low + 1) as usize;
                let cells = (g + 1) * span;
                direct.clear();
                direct.resize(span * m, [0.0; 3]);
                ending_at.clear();
                ending_at.resize(span * m, [0.0; 3]);
                through.clear();
                through.resize(2 * cells * m, [0.0; 3]);
                leaving.clear();
                leaving.resize(2 * cells, [0.0; 3]);
                let add = |into: &mut [f64; 3], weight: f64, from: [f64; 3]| {
                    for (to, value) in into.iter_mut().zip(from) {
                        *to += weight * value;
                    }
                };
                for group in &node.groups {
                    common[CAL_IMPROVE] += group.improve;
                    common[CAL_RECEDE] += group.recede;
                    common[CAL_RECEDE_RISE] += positive(group.recede_mark, group.recede_abs);
                    common[CAL_RECEDE_FALL] += negative(group.recede_mark, group.recede_abs);
                    common[CAL_REST] += group.mass * group.time;
                    let leave = [group.leave.0, group.leave.1, group.leave.2];
                    let nodes_read = calendar_bracket(group.split);
                    for &(y, weight) in &mixes[group.time_index] {
                        let i = (y - low) as usize;
                        for at in 0..m {
                            add(&mut direct[i * m + at], weight, group.serve[at]);
                            add(&mut ending_at[i * m + at], weight, group.ending[at]);
                        }
                        for (bracket, &h) in nodes_read.iter().enumerate() {
                            if h == 0 {
                                continue;
                            }
                            let cell = bracket * cells + h * span + i;
                            for at in 0..m {
                                add(&mut through[cell * m + at], weight, group.serve[at]);
                            }
                            add(&mut leaving[cell], weight, leave);
                        }
                    }
                }
                for i in 0..span {
                    let y = low + i as i64;
                    for (at, &measure) in serving.iter().enumerate() {
                        let [mass, carried, carried_abs] = ending_at[i * m + at];
                        let [served, served_carried, served_abs] = direct[i * m + at];
                        if mass == 0.0 && served == 0.0 {
                            continue;
                        }
                        let [tail, tail_mark, tail_abs] = tails_at(at, measure, y);
                        // Filled by the trade, or ended unfilled by its touch change.
                        let (both, both_carried, both_abs) = (mass + served, carried + served_carried, carried_abs + served_abs);
                        common[CAL_FILL] += both * tail;
                        common[CAL_RISE] += both * positive(tail_mark, tail_abs) + positive(both_carried, both_abs) * tail;
                        common[CAL_FALL] += both * negative(tail_mark, tail_abs) + negative(both_carried, both_abs) * tail;
                        common[CAL_RECEDE] += mass * (1.0 - tail);
                        let (unfilled, unfilled_abs) = (impacts[measure].tail(0) - tail_mark, abs_impacts[measure].tail(0) - tail_abs);
                        common[CAL_RECEDE_RISE] += mass * positive(unfilled, unfilled_abs) + positive(carried, carried_abs) * (1.0 - tail);
                        common[CAL_RECEDE_FALL] += mass * negative(unfilled, unfilled_abs) + negative(carried, carried_abs) * (1.0 - tail);
                    }
                }
                for (bracket, into) in sum.iter_mut().enumerate() {
                    for h in 1..=g {
                        let from = reach[h][bracket].max(low);
                        for y in from..=x {
                            let i = (y - low) as usize;
                            let cell = bracket * cells + h * span + i;
                            for at in 0..m {
                                let [mass, carried, carried_abs] = through[cell * m + at];
                                if mass == 0.0 {
                                    continue;
                                }
                                let c = calendar_at(at, h, bracket, y);
                                let (rise, fall) = (positive(carried, carried_abs), negative(carried, carried_abs));
                                into[CAL_FILL] += mass * c[0];
                                into[CAL_RISE] += mass * (positive(c[1], c[2]) + c[3]) + rise * c[0];
                                into[CAL_FALL] += mass * (negative(c[1], c[2]) + c[4]) + fall * c[0];
                                into[CAL_REST] += mass * c[5];
                                into[CAL_IMPROVE] += mass * c[6];
                                into[CAL_RECEDE] += mass * c[7];
                                into[CAL_RECEDE_RISE] += mass * (positive(c[8], c[9]) + c[10]) + rise * c[7];
                                into[CAL_RECEDE_FALL] += mass * (negative(c[8], c[9]) + c[11]) + fall * c[7];
                            }
                            let [mass, change, change_abs] = leaving[cell];
                            if mass == 0.0 {
                                continue;
                            }
                            let (rise, fall) = (positive(change, change_abs), negative(change, change_abs));
                            if h == g && y == x {
                                own[bracket][0] += mass;
                                own[bracket][1] += rise;
                                own[bracket][2] += fall;
                                continue;
                            }
                            let mut read = [0.0_f64; CAL_KINDS];
                            for (kind, value) in read.iter_mut().enumerate() {
                                *value = held(&values, base + CALENDAR * (h - 1) + CAL_KINDS * bracket + kind, y)?;
                            }
                            into[CAL_FILL] += mass * read[CAL_FILL];
                            into[CAL_RISE] += mass * read[CAL_RISE] + rise * read[CAL_FILL];
                            into[CAL_FALL] += mass * read[CAL_FALL] + fall * read[CAL_FILL];
                            into[CAL_REST] += mass * read[CAL_REST];
                            into[CAL_IMPROVE] += mass * read[CAL_IMPROVE];
                            into[CAL_RECEDE] += mass * read[CAL_RECEDE];
                            into[CAL_RECEDE_RISE] += mass * read[CAL_RECEDE_RISE] + rise * read[CAL_RECEDE];
                            into[CAL_RECEDE_FALL] += mass * read[CAL_RECEDE_FALL] + fall * read[CAL_RECEDE];
                        }
                    }
                    for (into, add) in into.iter_mut().zip(common) {
                        *into += add;
                    }
                }
                let cap = [1.0, v, 1.0, 1.0, rise_cap, rise_cap, recede_cap, recede_cap];
                let (mut solved, kept) = calendar_solve(&sum, &own, &cap);
                // The lot's Keep phase is not over by v with at most κ
                // (`keep_tail_bound`): each end's probability by v lies
                // within κ below its uncut value (W, R, and the improving
                // end 1 − W − R, at x), whatever the cell reads.
                let kappa = keep_tails[g - 1][side_index];
                let ends = [(CAL_FILL, values[FILL]), (CAL_RECEDE, values[RECEDE]),
                    (CAL_IMPROVE, (1.0 - values[FILL] - values[RECEDE]).max(0.0))];
                for (kind, uncut) in ends {
                    solved[1][kind] = solved[1][kind].min(uncut);
                    solved[0][kind] = solved[0][kind].max(uncut - kappa).min(solved[1][kind]);
                }
                if kept > 0.0 {
                    least_own = least_own.min(kept);
                }
                for (bracket, tables) in solved.iter().enumerate() {
                    for (kind, &value) in tables.iter().enumerate() {
                        values[index(bracket, kind)] = value;
                    }
                }
            }
            // Removal reads the convolutions of earlier positions.
            if removal_rate > 0.0 {
                whole_history.push(convolved_whole);
                window_history.push(convolved_window);
                calendar_history.push(convolved_calendar);
            }
            if values.iter().any(|value| !value.is_finite()) {
                return Err("Unknown: queue continuation is not finite".into());
            }
            for tables in &mut series {
                for (index, (table, &value)) in tables.iter_mut().zip(&values).enumerate() {
                    let open = if index == ABS_MARK || index == ABS_RECEDE_MARK {
                        absolute
                    } else if index < WINDOWS {
                        true
                    } else if index < base {
                        !closed[(index - WINDOWS) / WINDOW_TABLES + 1] && (absolute || (index - WINDOWS) % WINDOW_TABLES != 2)
                    } else {
                        !calendar_closed[(index - base) / CALENDAR + 1]
                    };
                    if open {
                        table.push(value);
                    }
                }
            }
            // The kind of a calendar table, and of a window table (None: not one).
            let calendar_kind = |table: usize| (table >= base).then(|| (table - base) % CAL_KINDS);
            let window_kind = |table: usize| (WINDOWS..base).contains(&table).then(|| (table - WINDOWS) % WINDOW_TABLES);
            let is_mark = |table: usize| match (calendar_kind(table), window_kind(table)) {
                (Some(kind), _) => [CAL_RISE, CAL_FALL, CAL_RECEDE_RISE, CAL_RECEDE_FALL].contains(&kind),
                (_, Some(kind)) => kind != 0,
                _ => [MARK, RECEDE_MARK, ABS_MARK, ABS_RECEDE_MARK].contains(&table),
            };
            mark_scale = (0..tables).filter(|&table| is_mark(table))
                .map(|table| (values[table] - beyond[table]).abs()).fold(mark_scale, f64::max);
            time_scale = time_scale.max(values[FILL_SECONDS]);
            if fill > 0.0 {
                longest_fill = longest_fill.max(values[FILL_SECONDS] / fill);
            }
            // A probability table (W, R, a window's K) is settled when all it
            // can still add, at most its value times the equation's own
            // amplification (1 − p₀)/ω (the geometric bound of its tail), is
            // below the rounding of its own sum, ε·Σ: past that no read of
            // the table can change. The other tables are settled at the
            // rounding of their own scale. R and the receding marks are
            // settled when they are their limits to that precision, as are a
            // calendar node's E^I, E^R and receding marks.
            let totals: Option<&Vec<Series>> = series.first();
            let settled_probability = |table: usize| totals.is_none_or(|tables|
                values[table] * amplification <= f64::EPSILON * tables[table].total());
            let near = |table: usize, scale: f64| (values[table] - beyond[table]).abs() * amplification <= f64::EPSILON * scale;
            let settles = |table: usize| match (table, calendar_kind(table), window_kind(table)) {
                (REST_SECONDS, None, None) | (_, Some(CAL_REST), _) => true,
                (FILL, None, None) | (_, Some(CAL_FILL), _) | (_, _, Some(0)) => settled_probability(table),
                (FILL_SECONDS, None, None) => values[table] * amplification <= f64::EPSILON * time_scale,
                (RECEDE, None, None) | (_, Some(CAL_IMPROVE | CAL_RECEDE), _) => near(table, beyond[table].max(f64::MIN_POSITIVE)),
                (table, _, _) => near(table, mark_scale.max(beyond[table].abs())),
            };
            let settled = removal_rate == 0.0 && (0..tables).all(settles);
            if settled || serving.is_empty() {
                break;
            }
            for g in 1..=nodes {
                let first = WINDOWS + WINDOW_TABLES * (g - 1);
                closed[g] = closed[g] || (settled_probability(first)
                    && (first + 1..first + WINDOW_TABLES).all(|table| values[table].abs() * amplification <= f64::EPSILON * mark_scale));
            }
            // Without removals a calendar node whose tables are their limits
            // to precision holds no further position (with removals a deep
            // lot still advances, and the tables run to the position limit).
            if removal_rate == 0.0 {
                for g in 1..=months {
                    let first = base + CALENDAR * (g - 1);
                    calendar_closed[g] = calendar_closed[g] || (first..first + CALENDAR).all(|table| match (table - first) % CAL_KINDS {
                        CAL_REST => near(table, time_scale.max(beyond[table])),
                        _ => settles(table),
                    });
                }
            }
            // With removals a deep lot still advances, so the tables end
            // where the published law has to reach, or where the solver
            // budget does: past that they have no value (incomplete), not a
            // failed publication.
            // A calendar's tables run to the positions asked for alone.
            if (removal_rate > 0.0 || months > 0) && (x >= position_limit || work.remaining() < per_position.saturating_mul(2)) {
                complete = false;
                break;
            }
            // The stopping rule is reachable only while a bin sum resolves
            // finer than what it waits for (`Series::resolution`): a
            // rounding r of the bin sums holds a table at about
            // r (1 − p₀)/ω. Past that the deeper positions are not resolved:
            // only an order that needs one lacks its continuation.
            let unresolved = series.first().is_some_and(|tables| (0..tables.len()).any(|table| {
                let waits_for = match (table, calendar_kind(table), window_kind(table)) {
                    (REST_SECONDS | RECEDE | RECEDE_MARK | ABS_RECEDE_MARK, None, None)
                    | (_, Some(CAL_REST | CAL_IMPROVE | CAL_RECEDE | CAL_RECEDE_RISE | CAL_RECEDE_FALL), _) => return false,
                    (FILL_SECONDS, None, None) => f64::EPSILON * time_scale,
                    (FILL, None, None) | (_, Some(CAL_FILL), _) | (_, _, Some(0)) => f64::EPSILON * tables[table].total(),
                    _ => f64::EPSILON * mark_scale,
                };
                waits_for > 0.0 && !(tables[table].resolution() * amplification < waits_for)
            }));
            if unresolved {
                complete = false;
                break;
            }
        }
        let positions = usize::try_from(x).map_err(|_| "queue continuation position overflow")?;
        // Held with the snapshot: release the growth slack.
        for table in series.iter_mut().flatten() {
            table.shrink();
        }
        // The removal tails left out of the reads: a read of a table of
        // magnitude at most S errs by at most its tail times S, and through
        // the equations, each keeping at least `least_own` of itself, by
        // Σ_x tail(x)·S/least_own over the positions (`removal_bound`). A
        // calendar node's lower table only leaves out nonnegative reads and
        // stays a lower bound; its upper table may fall short by that much.
        // The bin sums of each measure's tables, admitted as memory and work
        // after the tables; without them a read convolves the tables.
        let reads = serving.iter().zip(&series)
            .filter_map(|(&measure, tables)| Some((measure, BinReads::new(tables, &pmfs[measure], nodes, positions, work)?)))
            .collect();
        sides.push(QueueContinuation {
            reads,
            channels: serving.into_iter().zip(series).collect(),
            positions,
            complete,
            beyond,
            ends: [improve, recede + ended],
            calendar_base: base,
            removal_bound: removal_tails / least_own,
            // A node's misplaced mass, read at every position through the
            // same equations.
            resolution_bound: resolution.iter().map(|mass| mass / least_own).collect(),
        });
    }
    let [ask, bid]: [QueueContinuation; 2] = sides.try_into().map_err(|_| "queue continuation lost a side")?;
    if !(longest_fill.is_finite() && longest_fill >= 0.0) {
        return Err("Unknown: queue continuation duration is not finite".into());
    }
    Ok(QueueContinuationLaw { sides: [ask, bid], fill_seconds: longest_fill, windows, ended_by_budget, calendar: cal, work_parts })
}

/// The law of K ~ Binomial(n, p), the lots ahead removed before an event
/// (`queue_continuation`): (k, P(K = k)) over the k that hold all of it but
/// the returned tail, at most `tolerance` on each side, and the steps it
/// took. From the mode outward by the pmf's ratios; on each side the ratio
/// falls monotonically, so once P(k)·r/(1 − r) is below the tolerance, with
/// r the next ratio, it bounds all the mass left beyond k. The tail also holds
/// the pmf's own rounding: ln C(n, m) summed over `short` logarithms and
/// each step's ratio, at most (short + width) ulps of the peak, and the
/// kept mass's distance from one.
fn binomial_window(n: u64, p: f64, tolerance: f64) -> (Vec<(u64, f64)>, f64, usize) {
    if n == 0 || !(p > 0.0) {
        return (vec![(0, 1.0)], 0.0, 1);
    }
    if !(p < 1.0) {
        return (vec![(n, 1.0)], 0.0, 1);
    }
    let q = 1.0 - p;
    let mode = (((n + 1) as f64 * p).floor() as u64).min(n);
    // ln C(n, m) over the shorter of its two products.
    let short = mode.min(n - mode);
    let mut log_choose = 0.0_f64;
    for i in 1..=short {
        log_choose += ((n - short + i) as f64 / i as f64).ln();
    }
    let peak = (log_choose + mode as f64 * p.ln() + (n - mode) as f64 * q.ln()).exp();
    let mut weights = vec![(mode, peak)];
    let mut tail = 0.0_f64;
    // Above the mode.
    let (mut k, mut pmf) = (mode, peak);
    while k < n {
        let ratio = (n - k) as f64 * p / ((k + 1) as f64 * q);
        if ratio < 1.0 && pmf * ratio / (1.0 - ratio) <= tolerance {
            tail += pmf * ratio / (1.0 - ratio);
            break;
        }
        pmf *= ratio;
        k += 1;
        weights.push((k, pmf));
    }
    // Below the mode.
    let (mut k, mut pmf) = (mode, peak);
    while k > 0 {
        let ratio = k as f64 * q / ((n - k + 1) as f64 * p);
        if ratio < 1.0 && pmf * ratio / (1.0 - ratio) <= tolerance {
            tail += pmf * ratio / (1.0 - ratio);
            break;
        }
        pmf *= ratio;
        k -= 1;
        weights.push((k, pmf));
    }
    let held: f64 = weights.iter().map(|(_, weight)| weight).sum();
    let steps = usize::try_from(short).unwrap_or(usize::MAX).saturating_add(weights.len());
    let rounding = steps as f64 * f64::EPSILON * peak;
    (weights, tail + rounding + (1.0 - held).abs(), steps)
}

/// `binomial_window`, charged to `work`.
fn removal_mixture(n: u64, p: f64, tolerance: f64, work: &mut dyn SolverWork) -> Result<(Vec<(u64, f64)>, f64)> {
    let short = n.min(n.saturating_sub(((n + 1) as f64 * p.clamp(0.0, 1.0)).floor() as u64));
    work.charge(usize::try_from(short).unwrap_or(usize::MAX).saturating_add(1))?;
    let (weights, tail, steps) = binomial_window(n, p, tolerance);
    work.charge(steps)?;
    reserve_solver_items::<(u64, f64)>(work, weights.len())?;
    Ok((weights, tail))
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

    pub(super) fn len(&self) -> usize {
        self.lots.len()
    }

    /// (P(A ≤ t), E[A; A ≤ t]).
    fn up_to(&self, t: i64) -> (f64, f64) {
        let index = self.lots.partition_point(|&lots| lots <= t);
        (self.below[index], self.below_lots[index])
    }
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

    /// Room for `count` more entries, allocated once.
    pub(super) fn reserve(&mut self, count: usize) {
        self.values.reserve_exact(count);
        self.prefix.reserve_exact(count);
        self.prefix_low.reserve_exact(count);
        self.geometric.reserve_exact(count);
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

    /// Σf over the held entries (the prefix's high word).
    pub(super) fn total(&self) -> f64 {
        self.prefix[self.values.len()]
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
            Life::Resting => return Ok(Standing { live: 1.0, pending: 0.0, gone: 0.0, rejection_pending: 0.0 }),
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
    /// How the queue ahead leaves without a trade in the continuation.
    pub removal: QueueContinuationRemoval,
    /// The calendar nodes of the reference's finite-horizon values and
    /// the pieces of the rows at each: the continuation then also holds
    /// each lot's law truncated at every node (`queue_continuation`,
    /// `ReferenceCycle::truncated`). Not serialized (`QueueCalendar`).
    #[serde(skip)]
    pub calendar: QueueCalendar,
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
    /// The rate at which each of `ahead` external lots ahead leaves without
    /// a trade on side `side_index` (0 the ask, 1 the bid), 1/s:
    /// r(n) = ωκL/(ωn + L − n) with L = max(level, n), the formula of
    /// `QueueRemovalLaw::ahead_rate` on the continuation's published inputs.
    pub(super) fn per_lot_rate(&self, side_index: usize, ahead: i64) -> f64 {
        let ahead = ahead.max(0) as f64;
        let level = (self.level_lots[side_index].max(0) as f64).max(ahead);
        let (rate, odds) = (self.per_lot_rates[side_index], self.ahead_odds);
        if level <= 0.0 {
            return rate * odds;
        }
        rate * odds * level / (odds * ahead + level - ahead)
    }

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
    /// The touch after the row differs from the reference touch, by a
    /// shift or with the row's trade (its measure's touch outcome).
    pub touch_changed: bool,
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
            Some(law) => write!(formatter, "SolvedContinuation({}, {} positions, {} windows)",
                law.sides[0].positions, law.sides[1].positions, law.windows.len() - 1),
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
    /// The largest conditional mean fill time E[τ | lot fills] the tables
    /// hold, over every position and side, seconds: a remainder's lot reads
    /// V at its own conditional mean fill time (a ratio of mixtures of these
    /// positions' sums), so no read of the Keep policy lies further from the
    /// step's end than this.
    pub fill_seconds: f64,
    /// The in-flight windows, seconds, increasing from 0 (no window).
    pub(super) windows: Vec<f64>,
    /// Whether a side ended where its time or the solver's resources did
    /// (its deeper positions are incomplete for that reason).
    pub ended_by_budget: bool,
    /// The calendar nodes, seconds, increasing from 0 (no node).
    pub(super) calendar: Vec<f64>,
    /// The work it charged, by part: the convolutions and tables of each
    /// position, the uncut and window groups' reads over their removal
    /// mixtures, the calendar groups' gathering, and the calendar nodes'
    /// reads (`queue_continuation`).
    pub work_parts: [usize; 4],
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
#[derive(Debug, Clone, Copy, Default)]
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
    /// Per serving measure, its tables' bin sums at every position
    /// (`BinReads`): a convolution with a quantity law of the same bins is
    /// then one product per bin. Empty where memory was not admitted.
    reads: Vec<(usize, BinReads)>,
    pub(super) positions: usize,
    /// The tables reached their settled limit. Otherwise their sums stopped
    /// resolving the precision the stopping rule waits for at `positions`,
    /// and no position past it has a value.
    complete: bool,
    beyond: Vec<f64>,
    /// Mass per event of an own-side touch change: [improving, receding
    /// (the trades that move it included)].
    pub(super) ends: [f64; 2],
    /// Index of the first calendar table.
    calendar_base: usize,
    /// The error of a table read through the removal law's left-out tails,
    /// per unit of the table's magnitude (`queue_continuation`).
    pub(super) removal_bound: f64,
    /// Per calendar node, the error per unit of a table's magnitude from the
    /// mass its pieces may misplace (`InventoryReview::calendar_pieces`).
    pub(super) resolution_bound: Vec<f64>,
}

/// One lot's Keep law truncated at a calendar node (`queue_continuation`):
/// A, C, D, E^I, E^R, C^R, |C|⁺, |C^R|⁺ (or the most each errs by).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CalendarLot {
    pub fill: f64,
    pub mark: f64,
    pub rest_seconds: f64,
    pub improve: f64,
    pub recede: f64,
    pub recede_mark: f64,
    pub abs_mark: f64,
    pub abs_recede_mark: f64,
}

/// A lot truncated at a calendar node from its bracket
/// (`QueueContinuation::calendar_bracket`): the middle of the bracket, and
/// the half width of each field's bracket (the most the middle errs by,
/// but for the removal tails and the pieces' resolution:
/// `QueueContinuation::removal_bound`, `resolution_bound`).
fn calendar_lot([low, high]: &[[f64; CAL_KINDS]; 2]) -> (CalendarLot, CalendarLot) {
    let middle = |kind: usize| (low[kind] + high[kind]) / 2.0;
    let half = |kind: usize| (high[kind] - low[kind]).abs() / 2.0;
    let lot = CalendarLot {
        fill: middle(CAL_FILL),
        mark: middle(CAL_RISE) - middle(CAL_FALL),
        rest_seconds: middle(CAL_REST),
        improve: middle(CAL_IMPROVE),
        recede: middle(CAL_RECEDE),
        recede_mark: middle(CAL_RECEDE_RISE) - middle(CAL_RECEDE_FALL),
        abs_mark: middle(CAL_RISE) + middle(CAL_FALL),
        abs_recede_mark: middle(CAL_RECEDE_RISE) + middle(CAL_RECEDE_FALL),
    };
    let marks = half(CAL_RISE) + half(CAL_FALL);
    let recede_marks = half(CAL_RECEDE_RISE) + half(CAL_RECEDE_FALL);
    let error = CalendarLot {
        fill: half(CAL_FILL),
        mark: marks,
        rest_seconds: half(CAL_REST),
        improve: half(CAL_IMPROVE),
        recede: half(CAL_RECEDE),
        recede_mark: recede_marks,
        abs_mark: marks,
        abs_recede_mark: recede_marks,
    };
    (lot, error)
}


impl ContinuationLot {
    /// Accumulate `weight` times `other`: the expectation over a law of
    /// positions (every field is an expectation).
    pub(super) fn add(&mut self, other: &Self, weight: f64) {
        self.fill += weight * other.fill;
        self.mark += weight * other.mark;
        self.fill_seconds += weight * other.fill_seconds;
        self.rest_seconds += weight * other.rest_seconds;
        self.recede += weight * other.recede;
        self.recede_mark += weight * other.recede_mark;
    }
}

/// The bin sums of a serving measure's tables that `ServicePmf::convolve`
/// reads at position x with last = x − 1 (`QueueContinuation::lot_after`
/// and `window_after`): for each read table and each bin [lower, upper]
/// with lower ≤ x − 1, Σ_{i=x−min(upper, x−1)}^{x−lower} f(i), and for the
/// geometric tail from `tail_start` ≤ x − 1, Σ_{i=1}^{x−start} r^{x−start−i}
/// f(i). They depend only on the published tables and the bins, which the
/// quantity law of every cut shares; a cut's law brings only the masses,
/// so each convolution becomes the same products in the same order.
#[derive(Debug)]
pub(super) struct BinReads {
    bins: Vec<(i64, i64)>,
    tail_start: Option<i64>,
    ratio: f64,
    positions: usize,
    /// Read tables per position; per table its bins and then the tail.
    tables: usize,
    values: Vec<f64>,
}

impl BinReads {
    /// The tables read through a quantity law: W, C, F, D, R, C_R and
    /// (K, K^C) of each in-flight window.
    fn table_count(nodes: usize) -> usize {
        ABS_MARK + 2 * nodes
    }

    /// The read slot of `table`, if it is read through a quantity law.
    fn slot(table: usize, nodes: usize) -> Option<usize> {
        if table < ABS_MARK {
            return Some(table);
        }
        let window = table.checked_sub(WINDOWS)?;
        let (node, kind) = (window / WINDOW_TABLES, window % WINDOW_TABLES);
        (node < nodes && kind < 2).then_some(ABS_MARK + 2 * node + kind)
    }

    /// The bin sums of `series` at x = 1..=`positions` for the bins of
    /// `pmf`; None when the work or memory is not admitted (the reads then
    /// convolve the tables directly).
    fn new(series: &[Series], pmf: &ServicePmf, nodes: usize, positions: usize, work: &mut dyn SolverWork) -> Option<Self> {
        let tables = Self::table_count(nodes);
        let width = pmf.bins.len() + 1;
        let count = positions.checked_mul(tables)?.checked_mul(width)?;
        if super::inventory::reserve_solver_items::<f64>(work, count).is_err() || work.charge(count).is_err() {
            return None;
        }
        let tail_start = pmf.tail.map(|(start, ..)| start);
        let mut values = Vec::with_capacity(count);
        for x in 1..=positions as i64 {
            let last = x - 1;
            for table in (0..series.len()).filter(|&table| Self::slot(table, nodes).is_some()) {
                let f = &series[table];
                for &(lower, upper, _) in &pmf.bins {
                    let high = upper.min(last);
                    values.push(if last >= 1 && lower <= high { f.range(x - high, x - lower) } else { 0.0 });
                }
                values.push(match tail_start {
                    Some(start) if last >= 1 && start <= last => f.geometric_range(x - last, x - start),
                    _ => 0.0,
                });
            }
        }
        (values.len() == count).then(|| Self {
            bins: pmf.bins.iter().map(|&(lower, upper, _)| (lower, upper)).collect(),
            tail_start, ratio: pmf.ratio(), positions, tables, values,
        })
    }

    /// Whether `pmf` has these bins, tail and ratio.
    fn serves(&self, pmf: &ServicePmf) -> bool {
        pmf.ratio() == self.ratio && pmf.tail.map(|(start, ..)| start) == self.tail_start
            && pmf.bins.len() == self.bins.len()
            && pmf.bins.iter().zip(&self.bins).all(|(&(lower, upper, _), &bin)| (lower, upper) == bin)
    }

    /// `pmf.convolve(table, x, x − 1)` from the bin sums: the same terms,
    /// in the same order, as `ServicePmf::convolve`.
    fn convolve(&self, pmf: &ServicePmf, slot: usize, x: i64) -> f64 {
        let last = x - 1;
        if last < 1 {
            return 0.0;
        }
        let width = self.bins.len() + 1;
        let at = ((x as usize - 1) * self.tables + slot) * width;
        let sums = &self.values[at..at + width];
        let mut total = 0.0;
        for (&(lower, upper, mass), &sum) in pmf.bins.iter().zip(sums) {
            if lower <= upper.min(last) {
                total += mass * sum;
            }
        }
        if let Some((_, mass, _)) = pmf.tail.filter(|&(start, ..)| start <= last) {
            total += mass * sums[width - 1];
        }
        total
    }
}

impl QueueContinuation {
    /// `pmf.convolve(tables[table], x, x − 1)`, from the bin sums where they
    /// hold this position and these bins.
    fn convolve(&self, measure: usize, tables: &[Series], pmf: &ServicePmf, table: usize, x: i64) -> Result<f64> {
        let nodes = (self.calendar_base - WINDOWS) / WINDOW_TABLES;
        if let Some((_, reads)) = self.reads.iter().find(|(serving, _)| *serving == measure)
            && let Some(slot) = BinReads::slot(table, nodes)
            && x >= 1 && x as usize <= reads.positions && reads.serves(pmf)
        {
            return Ok(reads.convolve(pmf, slot, x));
        }
        pmf.convolve(&tables[table], x, x - 1)
    }

    fn value(&self, table: usize, x: i64) -> Result<f64> {
        self.require(x)?;
        Ok(match self.channels.first() {
            Some((_, tables)) => tables[table].value(x),
            None if x >= 1 => self.beyond[table],
            None => 0.0,
        })
    }

    /// Position x (and every convolution that reads up to it) has a value:
    /// the table is complete, or x lies within its resolved positions.
    pub(super) fn covers(&self, x: i64) -> bool {
        self.complete || usize::try_from(x).is_ok_and(|x| x <= self.positions)
    }

    fn require(&self, x: i64) -> Result<()> {
        if self.covers(x) {
            Ok(())
        } else {
            Err("Unknown: queue position past the solved continuation (its position limit, budget or the resolution of its sums)".into())
        }
    }

    /// The bracket of the lot at position x ≥ 1 truncated at calendar node
    /// `node`, by kind (`CAL_FILL` …): the lower tables, then the upper ones
    /// (`calendar_solve`). Node 0, the start, and position 0, a lot already
    /// filled, are all zero.
    pub(super) fn calendar_bracket(&self, node: usize, x: i64) -> Result<[[f64; CAL_KINDS]; 2]> {
        let mut bracket = [[0.0_f64; CAL_KINDS]; 2];
        if node == 0 || x <= 0 {
            return Ok(bracket);
        }
        for (index, tables) in bracket.iter_mut().enumerate() {
            for (kind, value) in tables.iter_mut().enumerate() {
                *value = self.value(self.calendar_base + CALENDAR * (node - 1) + CAL_KINDS * index + kind, x)?;
            }
        }
        Ok(bracket)
    }

    /// The lot at position x ≥ 1 from now.
    pub(super) fn lot(&self, x: i64) -> Result<ContinuationLot> {
        let fill = self.value(FILL, x)?;
        Ok(ContinuationLot {
            fill,
            mark: self.value(MARK, x)?,
            fill_seconds: self.value(FILL_SECONDS, x)?,
            rest_seconds: self.value(REST_SECONDS, x)?,
            recede: self.value(RECEDE, x)?,
            recede_mark: self.value(RECEDE_MARK, x)?,
        })
    }

    /// (K, K_C) of in-flight window `node` ≥ 1 for the lot at position x.
    pub(super) fn window(&self, node: usize, x: i64) -> Result<(f64, f64)> {
        let first = WINDOWS + WINDOW_TABLES * (node - 1);
        Ok((self.value(first, x)?, self.value(first + 1, x)?))
    }

    /// |K^C|⁺ of in-flight window `node` ≥ 1 for the lot at position x.
    pub(super) fn window_abs(&self, node: usize, x: i64) -> Result<f64> {
        self.value(WINDOWS + WINDOW_TABLES * (node - 1) + 2, x)
    }

    /// (|C|⁺, |C_R|⁺) of the lot at position x ≥ 1.
    pub(super) fn lot_abs(&self, x: i64) -> Result<(f64, f64)> {
        Ok((self.value(ABS_MARK, x)?, self.value(ABS_RECEDE_MARK, x)?))
    }

    fn tables(&self, measure: usize) -> Result<&[Series]> {
        self.channels.iter().find(|(serving, _)| *serving == measure).map(|(_, tables)| tables.as_slice())
            .ok_or_else(|| "Unknown: the queue continuation lacks the service measure of this row".into())
    }

    /// The lot at position x after an aggregate trade of measure `measure`
    /// that did not fill it: every table's expectation over the trade's
    /// quantity S < x, the lot left at x − S (at x for S = 0), with the
    /// trade's own price change by that quantity (the class mark of `impact`
    /// plus `carried`, ticks) carried into the later fill or receding end.
    pub(super) fn lot_after(
        &self, measure: usize, pmf: &ServicePmf, impact: &ServicePmf, carried: f64, x: i64,
    ) -> Result<ContinuationLot> {
        self.require(x)?;
        let tables = self.tables(measure)?;
        let after = |table: usize| -> Result<f64> {
            Ok(self.convolve(measure, tables, pmf, table, x)? + pmf.zero() * tables[table].value(x))
        };
        let marked = |table: usize| -> Result<f64> {
            Ok(self.convolve(measure, tables, impact, table, x)? + impact.zero() * tables[table].value(x))
        };
        let (fill, recede) = (after(FILL)?, after(RECEDE)?);
        Ok(ContinuationLot {
            fill,
            mark: after(MARK)? + marked(FILL)? + carried * fill,
            fill_seconds: after(FILL_SECONDS)?,
            rest_seconds: after(REST_SECONDS)?,
            recede,
            recede_mark: after(RECEDE_MARK)? + marked(RECEDE)? + carried * recede,
        })
    }

    /// `window` after an aggregate trade of measure `measure` that did not
    /// fill the lot, as `lot_after`.
    pub(super) fn window_after(
        &self, node: usize, measure: usize, pmf: &ServicePmf, impact: &ServicePmf, carried: f64, x: i64,
    ) -> Result<(f64, f64)> {
        self.require(x)?;
        let tables = self.tables(measure)?;
        let first = WINDOWS + WINDOW_TABLES * (node - 1);
        let (k, k_mark) = (&tables[first], &tables[first + 1]);
        let passed = self.convolve(measure, tables, pmf, first, x)? + pmf.zero() * k.value(x);
        Ok((passed, self.convolve(measure, tables, pmf, first + 1, x)? + pmf.zero() * k_mark.value(x)
            + self.convolve(measure, tables, impact, first, x)? + impact.zero() * k.value(x) + carried * passed))
    }

    /// Work of one `lot_after` or `window_after` with this quantity law.
    pub(super) fn work(pmf: &ServicePmf) -> usize {
        pmf.work().saturating_mul(10)
    }

    /// The lot at position x ≥ 1 through one row of the review (side
    /// `side`'s table): the removal ahead until the row's own time, the
    /// row's event there, then these tables from where it leaves the lot,
    /// with the terms `queue_continuation` sums for its whole tables, so
    /// Σ_r π_r `row_step`(r, x) = `lot`(x) (a lot the row leaves at x reads
    /// `lot`(x) itself). An own-side change ends the lot: receding (the
    /// trades that move the touch unfilled included) in R with its price
    /// change in C_R, improving in neither.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn row_step(
        &self, row: &QueueEventRow, side: i8, x: i64, removal: &QueueContinuationRemoval,
        pmfs: &[ServicePmf], impacts: &[ServicePmf], work: &mut dyn SolverWork,
    ) -> Result<ContinuationLot> {
        let t = row.elapsed_seconds;
        let mut lot = ContinuationLot { rest_seconds: t, ..ContinuationLot::default() };
        let serves = match row.trade {
            Some((aggressor, measure)) if aggressor == -side => Some((measure, row.touch_changed)),
            _ => None,
        };
        match row.shift {
            Some((shifted, up)) if shifted == side && row.trade.is_none() => {
                if !up {
                    lot.recede = 1.0;
                    lot.recede_mark = row.price_change_ticks;
                }
                return Ok(lot);
            }
            _ => {}
        }
        let side_index = usize::from(side > 0);
        let ahead = (x - removal.own_lots).max(0);
        let per_lot = if ahead > 0 { removal.per_lot_rate(side_index, ahead) } else { 0.0 };
        let tolerance = if row.probability > f64::EPSILON { f64::EPSILON / row.probability } else { 1.0 };
        let (mix, _) = removal_mixture(ahead.unsigned_abs(), -(-per_lot * t).exp_m1(), tolerance, work)?;
        let carried = row.carried_ticks;
        let service = match serves {
            Some((measure, ends)) => {
                let pmf = pmfs.get(measure).ok_or("queue service measure outside the market law")?;
                let impact = impacts.get(measure).ok_or("queue service measure outside the market law")?;
                work.charge(mix.len().saturating_mul(Self::work(pmf)))?;
                Some((measure, ends, pmf, impact))
            }
            None => {
                work.charge(mix.len())?;
                None
            }
        };
        for (removed, weight) in mix {
            let y = x - removed as i64;
            match service {
                // Filled by the trade, or ended unfilled by its touch change.
                Some((_, true, pmf, impact)) => {
                    let (tail, tail_mark) = (pmf.tail(y), impact.tail(y));
                    lot.fill += weight * tail;
                    lot.mark += weight * (tail_mark + carried * tail);
                    lot.fill_seconds += weight * t * tail;
                    lot.recede += weight * (1.0 - tail);
                    lot.recede_mark += weight * (impact.tail(0) - tail_mark + carried * (1.0 - tail));
                }
                // Filled by the trade, or on from x − S (x for S = 0).
                Some((measure, false, pmf, impact)) => {
                    let (tail, tail_mark) = (pmf.tail(y), impact.tail(y));
                    let after = self.lot_after(measure, pmf, impact, carried, y)?;
                    let reached = tail + after.fill;
                    lot.fill += weight * reached;
                    lot.mark += weight * (tail_mark + carried * tail + after.mark);
                    lot.fill_seconds += weight * (t * reached + after.fill_seconds);
                    lot.rest_seconds += weight * after.rest_seconds;
                    lot.recede += weight * after.recede;
                    lot.recede_mark += weight * after.recede_mark;
                }
                // The lot left where it is, with the row's price change.
                None => {
                    let after = self.lot(y)?;
                    let change = row.price_change_ticks;
                    lot.fill += weight * after.fill;
                    lot.mark += weight * (after.mark + change * after.fill);
                    lot.fill_seconds += weight * (after.fill_seconds + t * after.fill);
                    lot.rest_seconds += weight * after.rest_seconds;
                    lot.recede += weight * after.recede;
                    lot.recede_mark += weight * (after.recede_mark + change * after.recede);
                }
            }
        }
        Ok(lot)
    }
}

impl QueueServiceLaw {
    /// The live decision's reads of V below its clock under this law: its
    /// review, at most `review_seconds` long (the authorized review every
    /// live decision is cut to, and at least this review's longest row),
    /// then a remainder's mean fill time
    /// (`QueueContinuationLaw::fill_seconds`) or a command's flight. None
    /// before the continuation is solved.
    pub fn read_window_seconds(&self, review_seconds: f64) -> Option<f64> {
        let longest = self.events.iter().map(|row| row.support_upper_seconds).fold(review_seconds, f64::max);
        self.after_review_seconds().map(|after| longest + after)
    }

    /// The reads of V after the review: a remainder's longest mean fill
    /// time or a command's flight. None before the continuation is solved.
    pub fn after_review_seconds(&self) -> Option<f64> {
        self.continuation.state().0.map(|solved| solved.fill_seconds.max(self.in_flight_seconds))
    }

    /// The share of the positions to its limits the continuation held with
    /// the law solved (the smaller side's): 1 when complete or unsolved.
    pub fn solved_share(&self) -> f64 {
        self.continuation.state().0.map_or(1.0, |solved| (0..2).map(|side| {
            let limit = self.removal.position_limits[side].max(1) as f64;
            if solved.sides[side].complete { 1.0 } else { (solved.sides[side].positions as f64 / limit).min(1.0) }
        }).fold(1.0, f64::min))
    }

    /// Whether the continuation held with the law ended where its time or
    /// the solver's resources did.
    pub fn continuation_ended_by_budget(&self) -> bool {
        self.continuation.state().0.is_some_and(|solved| solved.ended_by_budget)
    }

    pub fn validate(&self) -> Result<()> {
        let event_mass: f64 = self.events.iter().map(|row| row.probability).sum();
        if !super::model::is_sha256(&self.market_parameters_sha256)
            || !(self.expected_seconds.is_finite() && self.expected_seconds > 0.0)
            || !(self.in_flight_seconds.is_finite() && self.in_flight_seconds >= 0.0)
            || self.removal.validate().is_err()
            || self.calendar.seconds().iter().any(|seconds| !(seconds.is_finite() && *seconds > 0.0))
            || self.calendar.seconds().windows(2).any(|pair| pair[0] >= pair[1])
            || self.calendar.pieces().iter().flatten().any(|piece| piece.row >= self.events.len()
                || !(piece.mass.is_finite() && piece.mass >= 0.0) || !(piece.seconds.is_finite() && piece.seconds >= 0.0)
                || !piece.change_ticks.is_finite() || !piece.carried_ticks.is_finite())
            || !(event_mass <= 1.0 + self.events.len() as f64 * f64::EPSILON)
            || self.events.iter().any(|row| row.trade.is_some_and(|(aggressor, _)| !matches!(aggressor, -1 | 1))
                || row.shift.is_some_and(|(side, _)| !matches!(side, -1 | 1)) || (row.shift.is_some() && !row.touch_changed)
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
/// review, the Post rejection support and the Cancel answer law.
///
/// The venue's acceptance of the Post and the cycle's events are not
/// independent (final design §6: no product of acceptance and service
/// marginals). The cycle is kept per first row r of the cut's review, its
/// Post accepted (`rows`), and a rejection as its own branch: back at the
/// origin inventory with nothing filled, one request, its margin held until
/// the rejection's receipt (`rejection`). A law of the cycle is an
/// allocation (`CycleAllocation`): accepted mass α_r ∈ [0, π_r] per row with
/// Σ π_r − α_r = ρ in the rejection support, and the rejections' receipt
/// times a part of mass ρ of `rejection.clock` (Fréchet: any such pair of
/// parts can be coupled). The reference ranks a quote at the allocation
/// that is worst under its own values (`ReferenceCycle::worst`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReferenceCycle {
    pub side: i8,
    /// The cycle given each first row of the cut's review, the Post
    /// accepted.
    pub rows: Vec<CycleRow>,
    pub rejection: RejectionLaw,
    /// The live decision's reads of V below its clock (review, then a remainder's mean fill time or a command's flight), seconds.
    pub window_seconds: f64,
    /// The cycle truncated at each calendar node of its queue service law
    /// (`QueueServiceLaw::calendar_seconds`), in node order. Solved only
    /// for a point rejection share, with acceptance and service multiplied
    /// (`truncated_cycle`): not yet the joint law of `rows`.
    pub truncated: Vec<CycleTruncation>,
}

/// The cycle of an accepted Post whose cut's review begins with row r
/// (`LivePointRow`), conditional on that row. Lot j enters at x_j = a_τ +
/// j, a_τ the queue ahead thinned by the removals to the row's time τ; a
/// trade of the row that reaches the order fills lot j with T_j =
/// P(S ≥ a_τ + j). After the row, with (W, C, D, R, C_R) the continuation at
/// lot j's position (`lot`, or `lot_after` the trade) and (K, K_C) the
/// Cancel flight's fill law:
///   Keep (own touch unchanged, the price still at or inside it):
///     `reach[j−1]` = T_j + W + R K,
///     `rest[j−1]`  = τ + D + (1 − T_j − W) m,
///   Cancel now (the own touch changed): the order stays exposed through the
///     flight, at the front position j of a receded touch, else at x_j:
///     `reach[j−1]` = T_j + K,  `rest[j−1]` = τ + (1 − T_j) m,
/// m the mean answered Cancel flight. `profit` is the fills' edge at the
/// cut's prediction price, less fees, plus the price change to each fill;
/// `requests` the Post and the Cancel that finds the order unfilled;
/// `capital_seconds` each lot's margin over its `rest`. The time at origin
/// + s·k is rest[k] − rest[k−1] (`InventoryPolicy` adds the holding reward
/// of each inventory from its Wait law).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CycleRow {
    pub probability: f64,
    pub reach: Vec<f64>,
    pub rest: Vec<f64>,
    pub profit: f64,
    pub requests: f64,
    pub capital_seconds: f64,
}

/// One branch of a reference cycle of probability `probability` from its
/// lots' laws `steps` (lot j at j − 1: `QueueContinuation::row_step` of
/// the branch's first row, or `lot` for the whole cycle), the Cancel
/// flight's (K, K_C) at the front positions j (`flown`), its mean seconds,
/// and the margin each lot adds (`margins`, from index 1): lot j reached
/// with W + R K, resting D + (1 − W) for the flight, its profit edge per
/// fill and the price change C + R K_C + C_R K; the Cancel when the last
/// lot is unfilled. Linear in `steps`: the rows' branches mix into the
/// whole cycle's.
fn cycle_branch(
    probability: f64, steps: &[ContinuationLot], flown: &[(f64, f64)], flight_seconds: f64, edge: f64,
    money_per_tick: f64, margins: &[f64],
) -> CycleRow {
    let mut row = CycleRow {
        probability, reach: Vec::with_capacity(steps.len()), rest: Vec::with_capacity(steps.len()),
        profit: 0.0, requests: 1.0, capital_seconds: 0.0,
    };
    for (index, (lot, &(k, k_mark))) in steps.iter().zip(flown).enumerate() {
        let reach = (lot.fill + lot.recede * k).clamp(0.0, row.reach.last().copied().unwrap_or(1.0));
        let rest = lot.rest_seconds + (1.0 - lot.fill) * flight_seconds;
        row.profit += reach * edge + money_per_tick * (lot.mark + lot.recede * k_mark + lot.recede_mark * k);
        row.capital_seconds += margins[index + 1] * rest;
        row.reach.push(reach);
        row.rest.push(rest.max(row.rest.last().copied().unwrap_or(0.0)));
    }
    // The policy's Cancel: an own-side change finds the order unfilled.
    row.requests += steps.last().map_or(0.0, |lot| 1.0 - lot.fill);
    row
}

/// The rejection branch of a reference cycle: the support of its share
/// and the clock its receipts lie on. Each atom (lo, hi, mass) holds mass
/// of receipts in (lo, hi]; `tail` is (mass, from, mean) of the receipts
/// past the clock's last point `from`, `mean` a bound on their
/// conditional mean time (None: no bound). With a point share the clock is
/// the rejections' own receipts, of total mass ρ (`fixed`); otherwise it is
/// the settlement clock of every Post, and the rejections' receipts are
/// any part of it of mass ρ. `margin` is the quote's whole margin, held while a rejected Post
/// is unanswered.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RejectionLaw {
    pub share: Interval,
    pub clock: Vec<(f64, f64, f64)>,
    pub tail: (f64, f64, Option<f64>),
    pub fixed: bool,
    pub margin: f64,
}

/// One law of a `ReferenceCycle`: the accepted mass of each row, the
/// rejected mass, and E[receipt time; rejected], seconds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CycleAllocation {
    pub accepted: Vec<f64>,
    pub rejected: f64,
    pub rejected_seconds: f64,
}

/// The cycle under one allocation: `CycleRow`'s fields, unconditional,
/// with the rejected branch's request, holding time at the origin
/// (`rejected_seconds`) and margin over it included.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CycleLaw {
    pub reach: Vec<f64>,
    pub rest: Vec<f64>,
    pub rejected_seconds: f64,
    pub profit: f64,
    pub requests: f64,
    pub capital_seconds: f64,
    pub seconds: f64,
}

/// (gain, score) of a law at a state, compared gain first (`smdp`'s
/// improvement order), gain differences within `tolerance` equal.
fn lexicographic_negative((gain, score): (f64, f64), tolerance: f64) -> bool {
    gain < -tolerance || (gain.abs() <= tolerance && score < 0.0)
}

impl ReferenceCycle {
    /// The cycle under `allocation`.
    pub(crate) fn law(&self, allocation: &CycleAllocation) -> Result<CycleLaw> {
        let lots = self.rows.first().map_or(0, |row| row.reach.len());
        if allocation.accepted.len() != self.rows.len() || lots == 0 {
            return Err("reference cycle allocation does not match its rows".into());
        }
        let mut law = CycleLaw {
            reach: vec![0.0; lots], rest: vec![0.0; lots], rejected_seconds: allocation.rejected_seconds,
            profit: 0.0, requests: allocation.rejected,
            capital_seconds: self.rejection.margin * allocation.rejected_seconds, seconds: 0.0,
        };
        for (row, &mass) in self.rows.iter().zip(&allocation.accepted) {
            if mass == 0.0 {
                continue;
            }
            for j in 0..lots {
                law.reach[j] += mass * row.reach[j];
                law.rest[j] += mass * row.rest[j];
            }
            law.profit += mass * row.profit;
            law.requests += mass * row.requests;
            law.capital_seconds += mass * row.capital_seconds;
        }
        law.seconds = law.rest[lots - 1] + allocation.rejected_seconds;
        if !(law.seconds.is_finite() && law.seconds > 0.0 && law.profit.is_finite() && law.capital_seconds.is_finite()) {
            return Err("Unknown: reference cycle law is not finite or has no duration".into());
        }
        Ok(law)
    }

    /// The allocation that is least by (gain, score) at a state: `accepted`
    /// the (gain, score) per unit of each row's accepted law there,
    /// `rejected` that of a rejection answered at once (one request, back
    /// at the state), `per_second` the score of each second a rejection
    /// waits for its receipt (its holding reward and margin less the
    /// state's gain; the gain part is the state's own). The objective is
    /// linear in the allocation: Σ_r α_r accepted_r + Σ_r (π_r − α_r)
    /// rejected + per_second · E[receipt; rejected]. Rejecting row r's
    /// mass and placing it at a receipt time t changes it by
    /// (rejected − accepted_r) + per_second·t; both parts are greedy over
    /// costs sorted ascending, the support's lower end taken in full and
    /// the rest only while the sum of the next costs is negative (each
    /// part's total is convex in the mass, so is their sum). A receipt
    /// inside a clock atom (lo, hi] is at its worst end. A part of the
    /// tail past the clock's last point waits at most the whole tail's
    /// mass × its mean bound in expectation: with waiting costly the
    /// rejections are charged that much on top of the timed atoms they take
    /// (no mass of theirs consumed, a superset of the true parts), without
    /// a bound Unknown; with waiting not costly the tail is an atom at the
    /// last point.
    pub(crate) fn worst(
        &self, accepted: &[(f64, f64)], rejected: (f64, f64), per_second: f64, tolerance: f64, work: &mut dyn SolverWork,
    ) -> Result<CycleAllocation> {
        if accepted.len() != self.rows.len() || !per_second.is_finite() {
            return Err("reference cycle allocation needs one value per row".into());
        }
        let rejection = &self.rejection;
        work.charge(self.rows.len().saturating_add(rejection.clock.len()).saturating_mul(2 + self.rows.len().max(rejection.clock.len()).ilog2() as usize))?;
        reserve_solver_items::<(f64, f64, f64, usize)>(work, self.rows.len().saturating_add(rejection.clock.len()))?;
        // Per row: (cost of rejecting a unit, capacity, row).
        let mut rows: Vec<((f64, f64), f64, usize)> = self.rows.iter().zip(accepted).enumerate()
            .map(|(at, (row, value))| ((rejected.0 - value.0, rejected.1 - value.1), row.probability, at)).collect();
        rows.sort_by(|left, right| left.0.0.total_cmp(&right.0.0).then(left.0.1.total_cmp(&right.0.1)));
        // Per receipt atom: (seconds at its worst end, capacity).
        let (tail_mass, tail_from, tail_mean) = rejection.tail;
        let mut times: Vec<(f64, f64)> = rejection.clock.iter()
            .map(|&(lo, hi, mass)| (if per_second < 0.0 { hi } else { lo }, mass)).collect();
        // The tail's whole expected wait, charged once (waiting costly).
        let mut tail_seconds = 0.0;
        if tail_mass > 0.0 && rejection.share.upper > 0.0 {
            if per_second < 0.0 {
                tail_seconds = tail_mass * tail_mean.ok_or("Unknown: a rejected Post's receipt has no bound past the settlement clock")?;
            } else {
                times.push((tail_from, tail_mass));
            }
        }
        times.sort_by(|left, right| (per_second * left.0).total_cmp(&(per_second * right.0)));
        let (least, most) = (rejection.share.lower, rejection.share.upper);
        let mut allocation = CycleAllocation {
            accepted: self.rows.iter().map(|row| row.probability).collect(), rejected: 0.0, rejected_seconds: 0.0,
        };
        if rejection.fixed {
            // The receipts are the rejections' own: their time is known.
            allocation.rejected_seconds = times.iter().map(|&(seconds, mass)| seconds * mass).sum::<f64>() + tail_seconds;
        }
        let (mut row, mut row_left) = (0usize, rows.first().map_or(0.0, |row| row.1));
        let (mut time, mut time_left) = (0usize, times.first().map_or(0.0, |time| time.1));
        while allocation.rejected < most {
            while row < rows.len() && row_left <= 0.0 {
                row += 1;
                row_left = rows.get(row).map_or(0.0, |row| row.1);
            }
            if row == rows.len() {
                break;
            }
            let mut take = row_left.min(most - allocation.rejected);
            let mut cost = rows[row].0;
            let mut seconds = None;
            if !rejection.fixed {
                while time < times.len() && time_left <= 0.0 {
                    time += 1;
                    time_left = times.get(time).map_or(0.0, |time| time.1);
                }
                if time == times.len() {
                    return Err("Unknown: the rejection support exceeds the Post settlement clock".into());
                }
                take = take.min(time_left);
                cost.1 += per_second * times[time].0;
                seconds = Some(times[time].0);
            }
            if !(allocation.rejected < least || lexicographic_negative(cost, tolerance)) {
                break;
            }
            // The support's lower end is taken in full; past it only while
            // the next unit lowers the total.
            if allocation.rejected < least {
                take = take.min(least - allocation.rejected);
            }
            allocation.accepted[rows[row].2] -= take;
            allocation.rejected += take;
            row_left -= take;
            if let Some(seconds) = seconds {
                allocation.rejected_seconds += take * seconds;
                time_left -= take;
            }
        }
        if !rejection.fixed && allocation.rejected > 0.0 {
            allocation.rejected_seconds += tail_seconds;
        }
        if allocation.rejected < least * (1.0 - f64::EPSILON) - f64::EPSILON {
            return Err("Unknown: the rows cannot hold the least rejection share".into());
        }
        for mass in &mut allocation.accepted {
            *mass = mass.max(0.0);
        }
        Ok(allocation)
    }
}

/// The cycle of a `ReferenceCycle` cut at a calendar node v seconds after
/// the Post, σ the time the cycle ends (the order filled, or its Cancel or
/// a rejection answered: the true no-order state), F the lots filled (final
/// design §7/§10). Every entry is a mass of the one normalized cycle law:
/// Σ `running` + Σ `ended` = 1. The finite-horizon values read it as
///   V(v, q) = E[r_{0, min(σ, v)} + 1{σ ≤ v} V(v − σ, q + sF) + 1{σ > v} G(z_v)],
/// with the reward to min(σ, v) = `profit` − ν_r `requests` − ν_c
/// `capital_seconds` + Σ_k h(q + s k) `holding[k]` (h the holding reward
/// rate of each inventory, from its Wait law), and the law of σ over
/// (v_{h−1}, v_h] from `ended` at adjacent nodes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CycleTruncation {
    /// v, seconds after the Post.
    pub seconds: f64,
    /// P(σ > v, F_v = k), k = 0..=L: the order rests, or its Cancel is in
    /// flight, at v with k lots filled.
    pub running: Vec<f64>,
    /// The part of running[0] on the modeled rejection branch that has
    /// no rejection receipt yet. It owns no fills and cannot be canceled
    /// as a resting order. Its unresolved command survives the cutoff.
    pub unanswered_rejection: f64,
    /// P(σ ≤ v, F = k), k = 0..=L.
    pub ended: Vec<f64>,
    /// E[the fills by min(σ, v): edge at the cut's prediction price less
    /// the fee, plus the price change to each fill], money.
    pub profit: f64,
    /// E[requests by min(σ, v)]: the Post and the policy's Cancel.
    pub requests: f64,
    /// E[margin of each unfilled lot × its time unfilled within min(σ, v)],
    /// money × seconds.
    pub capital_seconds: f64,
    /// E[seconds within [0, min(σ, v)] at inventory origin + s·k], k = 0..=L.
    pub holding: Vec<f64>,
    /// The order still out at v closed at v (the authorization end: Cancel
    /// sent at v when none is in flight, then the flight to its answer):
    /// P(σ > v, F = k after that flight), k = 0..=L, Σ = Σ `running`. The
    /// terminal disposal G applies to origin + s·k after it.
    pub terminal: Vec<f64>,
    /// The fills of that flight (as `profit`), its Cancel requests, its
    /// margin-seconds, and its seconds at each inventory.
    pub terminal_profit: f64,
    pub terminal_requests: f64,
    pub terminal_capital_seconds: f64,
    pub terminal_holding: Vec<f64>,
    /// E[lots filled by min(σ, v)] = Σ_k k (running_k + ended_k).
    pub filled_lots: f64,
    /// E[Σ over the lots filled by min(σ, v) of the |price changes| along
    /// the path to each fill], money (ticks × the money of a lot-tick): the
    /// fills' part of profit moves by at most this between two times.
    pub price_moves: f64,
    /// E[Σ over the lots of the |price changes| along the path to a receding
    /// end by min(σ, v)], money (`recede_moves` bounds how far the price
    /// change carried into the fills after a receding end can move).
    pub recede_moves: f64,
    /// The same as `filled_lots` and `price_moves` for the terminal flight:
    /// E[lots filled in it] and the |price changes| to those fills. Not
    /// monotone in v: the flight's fills are the Keep law's A(v + s) − A(v),
    /// which shrink as v grows, so their change between two nodes does not
    /// bound their change inside the cell. (`filled_lots`, `price_moves` and
    /// `recede_moves` are nondecreasing in v.)
    pub terminal_filled_lots: f64,
    pub terminal_price_moves: f64,
    /// Upper bounds, per order still out (running), on its terminal
    /// flight at any authorization end from this node to the next, each a
    /// conditional expectation from the order's state: |money| of its fills
    /// (every remaining lot's edge and the |price changes| to it, the
    /// largest over the states the cycle reads: `TruncationError`'s state
    /// money), seconds in flight (the Cancel answer law's last step, and a
    /// never-answered Cancel the longest whole Keep holding), and margin ×
    /// time (all its lots' margin over those seconds). Its Cancel requests
    /// are at most one.
    pub terminal_order_money: f64,
    pub terminal_order_seconds: f64,
    pub terminal_order_capital_seconds: f64,
    /// Upper bounds on this node's errors, each over the node's entries
    /// together, the terminal ones included (`TruncationError`).
    pub error: TruncationError,
}

/// Errors of one `CycleTruncation`, each an upper bound on the sum of
/// absolute errors of its kind of entries: `mass` over `running`, `ended`
/// and `terminal` (probability), `seconds` over `holding` and
/// `terminal_holding`, `money` over `profit` and `terminal_profit`,
/// `capital_seconds` over `capital_seconds` and `terminal_capital_seconds`,
/// and `requests` over `requests` and `terminal_requests`.
/// A value read from the node errs by at most
///   money + ν_r·requests + ν_c·capital_seconds + max_k |h(q + s k)|·seconds + (max V − min V)·mass
/// (h the holding reward rates, V the values the masses weight), the part
/// of the published V error (`InventoryValues`) that the sojourn law held.
/// It is the sum of (`truncated_cycle`):
/// 1. the booking of a change at its cell's right end, against its left
///    end (masses, seconds and lots filled are monotone in that time);
/// 2. the tables' reads: every calendar table is held as a bracket of the
///    true one, per position (`calendar_solve`: each kind nondecreasing in
///    time, a read at a time between nodes bounded by the node below and
///    the node above it, C and C^R split by sign), and a read errs by at
///    most its bracket's half width, plus the removal law's left-out tails
///    (`removal_bound`) and the pieces' resolution (`resolution_bound`)
///    times the table's magnitude;
/// 3. the Cancel answer law's published discretization at every read of
///    the flight's answered share, and the fills an unanswered Cancel would
///    add past the last in-flight window (its unanswered share there, all
///    remaining lots);
/// 4. the terminal flight: a receding change inside it (its mass, all
///    lots), a Keep read past the last node (the uncut law less that node,
///    both monotone, and that node's reading error), a read between nodes
///    (the span of the two nodes' brackets);
/// 5. the Post's own answer delay s_P, not in the cycle: on one stream of
///    events the cycle that starts at the Post and the order that enters
///    the book at s_P agree from s_P on unless an event touches the order
///    before min(s_P, v), bounded with the first-event law at the Post law's
///    steps (`InventoryReview::first_touch`, `PostTouch`); plus the
///    rejections (their answer time is not retained) and the Post law's
///    discretization; the capital of an order not yet in the book over
///    E[min(s_P, v)].
/// 6. `mass` is a total variation: the law read at v (the ends by v, then
///    the terminal flight's ends) against the computed one, both of mass
///    one, so at most one, and a value read over them errs by at most
///    (max V − min V)·mass; `money` prices it at the states' money span;
///    each of the four capped at what the quantities themselves allow.
/// Every mass term is priced at the money any state can still add, as an
/// absolute value: the lots' edge and the uncut tables' |C|⁺, |C_R|⁺ and
/// the longest window's |K^C|⁺ over the positions read (each a conditional
/// expectation from that state, so a bound on the state's future |money|).
/// The model's own statements are not errors of this law: the review rows'
/// hazards and quantity laws, the frozen per-lot removal rate, the queue a
/// Post joins (the level displayed at the cut), and the answer law's
/// empirical CDF for the true one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct TruncationError {
    pub mass: f64,
    pub seconds: f64,
    pub money: f64,
    pub capital_seconds: f64,
    pub requests: f64,
}

impl InventoryReview {
    /// The cycle of a quote of `lots` at `price` posted at this review's cut
    /// behind `ahead` lots, from `origin` lots of inventory (which sets the
    /// margin of each added lot): its rows and rejection branch
    /// (`ReferenceCycle`). Unknown without a Post answer clock for its
    /// rejections, a point queue share, the Cancel answer law, or for a
    /// price behind its own touch (the published policy rests no order
    /// there).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reference_cycle(
        &mut self, execution: &ExecutionLaw, contract: &crate::contracts::Contract, side: i8, price: i64, lots: i64,
        ahead: i64, origin: i64, fee: &super::reward::MakerFee,
        work: &mut dyn SolverWork,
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
        let support = match self.post_rejection {
            Some(support) => support,
            None => {
                // A book-event diagnostic does not establish the cause of
                // every venue refusal or bound coverage across channels.
                let support = clock.post_rejection();
                self.post_rejection = Some(support);
                support
            }
        };
        if !(0.0 <= support.share.lower && support.share.lower <= support.share.upper && support.share.upper <= 1.0) {
            return Err("Unknown: the Post rejection support is not a share".into());
        }
        // The rejections' receipt clock: their own receipts for a point
        // share (all of it timed), else the clock of every Post answer.
        let fixed = support.share.lower == support.share.upper;
        let (receipts, tail_mean, total) = if fixed {
            (clock.closed_post_refusals()?, clock.post_answer_tail_seconds().ok(), support.share.lower)
        } else {
            let (points, mean) = clock.post_answer_clock()?;
            (points, mean, 1.0)
        };
        work.charge(receipts.len())?;
        let mut rejection_clock = Vec::with_capacity(receipts.len());
        let (mut from, mut below) = (0.0, 0.0);
        for point in receipts {
            if point.point > below {
                rejection_clock.push((from, point.seconds, point.point - below));
            }
            (from, below) = (point.seconds, point.point);
        }
        let (last_receipt, below_receipts) = (from, below);
        // A new Post joins the back of its level: the lots ahead are the
        // others' displayed lots there, a point (final design §6); the
        // continuation's removal moves it up from there.
        if !(0..i64::MAX / 4).contains(&ahead) {
            return Err("Unknown: queue position outside the queue service law".into());
        }
        let queue = ahead;
        let law = self.queue_law.clone()
            .ok_or("Unknown: the reference review has no queue service law (no released removal law)")?;
        let mut need = [0, 0];
        need[usize::from(side > 0)] = queue.saturating_add(lots);
        let solved = self.queue_continuation_calendar(&law, need, work)?;
        let side_index = usize::from(side > 0);
        let table = &solved.sides[side_index];
        let alive = |seconds: f64| clock.standing(super::fill::Life::Cancelling, 0.0, seconds).map(|node| node.live);
        let knots = clock.in_flight_knots()?;
        // One binary-searched node per knot (`CommandClock::standing`).
        let search = (usize::BITS - clock.points().leading_zeros()) as usize + 1;
        work.charge(knots.len().saturating_mul(search.saturating_mul(3)))?;
        let flight = solved.in_flight(&knots, &alive, 0.0)?;
        let u = self.money_per_lot_tick;
        let s = f64::from(side);
        let fee_per_lot = fee.per_lot(price).ok_or("Unknown: the maker fee of the reference quote has no exact value")?;
        let edge = s * u * (self.point_reference_ticks()? - price as f64) - fee_per_lot;
        // The margin each lot adds over the one before it.
        let mut margins = Vec::with_capacity(count + 1);
        margins.push(0.0);
        let mut below = point_capital_money(contract, self.touch.margin_mark_atoms, price, origin.unsigned_abs())?;
        for j in 1..=lots {
            let capital = point_capital_money(contract, self.touch.margin_mark_atoms, price, origin.unsigned_abs() + j as u64)?;
            margins.push(capital - below);
            below = capital;
        }
        // The Cancel flight at the front position j, (K, K_C) of its windows
        // (W, C at j for the Cancels never answered).
        let flown_at = |x: i64| -> Result<(f64, f64)> {
            let lot = table.lot(x)?;
            let (mut fill, mut mark) = (flight.unanswered * lot.fill, flight.unanswered * lot.mark);
            for (node, &weight) in flight.weights.iter().enumerate().skip(1) {
                let (within, within_mark) = table.window(node, x)?;
                fill += weight * within;
                mark += weight * within_mark;
            }
            Ok((fill, mark))
        };
        // Per first row of the review (the rows the continuation solved,
        // `law.events`): the lots' first steps through the row, then the
        // tables, so the rows' mixture is the whole cycle (`row_step`).
        let pmfs = &self.kernel.point_prices.as_ref()
            .ok_or("Unknown: the queue continuation has no joint law of the service quantity and its marks")?;
        let (pmfs, impacts) = (&pmfs.branch_service, &pmfs.branch_impact);
        let flown: Vec<(f64, f64)> = (1..=lots).map(|j| flown_at(j)).collect::<Result<_>>()?;
        reserve_solver_items::<CycleRow>(work, law.events.len())?;
        reserve_solver_items::<ContinuationLot>(work, count)?;
        reserve_solver_items::<f64>(work, law.events.len().saturating_mul(count).saturating_mul(2))?;
        let mut rows = Vec::with_capacity(law.events.len());
        let mut steps = Vec::with_capacity(count);
        for row in law.events.iter().filter(|row| row.probability > 0.0) {
            steps.clear();
            for j in 1..=lots {
                steps.push(table.row_step(row, side, queue + j, &law.removal, pmfs, impacts, work)?);
            }
            let row = cycle_branch(row.probability, &steps, &flown, flight.seconds, edge, s * u, &margins);
            if row.reach.iter().chain(&row.rest).any(|value| !value.is_finite())
                || !(row.profit.is_finite() && row.capital_seconds.is_finite())
            {
                return Err("Unknown: reference cycle row is not finite".into());
            }
            rows.push(row);
        }
        let mut cycle = ReferenceCycle {
            side, rows,
            rejection: RejectionLaw {
                share: support.share, clock: rejection_clock,
                tail: ((total - below_receipts).max(0.0), last_receipt, tail_mean), fixed, margin: margins.iter().sum(),
            },
            // The live decision's reads below its clock: its review's
            // longest row, then a remainder's mean fill time or a command's
            // flight (`select::score_live_candidates`).
            window_seconds: law.events.iter().map(|row| row.support_upper_seconds).fold(0.0, f64::max)
                + solved.fill_seconds.max(law.in_flight_seconds),
            truncated: Vec::new(),
        };
        // The truncation (#660's finite-horizon values) at the support's
        // lower share ρ_c with acceptance and service multiplied, and every
        // joint law of `rows` within its error (`truncated_cycle` (8)): the
        // rejections' receipts only for a point share.
        let live = 1.0 - support.share.lower;
        let rejected = if fixed { clock.closed_post_refusals()? } else { &[] };
        let joint = support.share.upper + support.share.lower;
        let months = solved.calendar.len() - 1;
        if months > 0 {
            // The touch bound of the order at its deepest lot (`first_touch`):
            // removal there is the fastest the cycle meets.
            let side_index = usize::from(side > 0);
            let ahead = (queue + lots - law.removal.own_lots).max(0);
            let removal_per_second = ahead as f64 * law.removal.per_lot_rate(side_index, ahead);
            // P(touched by s) ≤ the review events' bound plus the removals'
            // P(N(s) ≥ 1) ≤ λs, at most one.
            let mut touch = |seconds: f64, work: &mut dyn SolverWork| -> Result<f64> {
                Ok((self.first_touch(side, seconds, work)? + removal_per_second * seconds).min(1.0))
            };
            let (answers, never) = clock.post_answers(live)?;
            let mut steps = Vec::with_capacity(answers.len());
            for (seconds, mass) in answers {
                steps.push((seconds, mass, touch(seconds, work)?));
            }
            let mut nodes = vec![0.0];
            for &v in &solved.calendar[1..] {
                nodes.push(touch(v, work)?);
            }
            let post_touch = PostTouch { steps, never, calendar: solved.calendar.clone(), nodes };
            cycle.truncated = truncated_cycle(
                &solved, table, &clock, queue, lots, live, joint, edge, s * u, &margins, &post_touch, rejected, work,
            )?;
        }
        Ok(cycle)
    }
}

/// The Post's answer delay against the first event that touches its order
/// (`TruncationError` 5): the accepted Post answer law's steps (s, ΔF) with
/// the touch bound at s, the accepted share never answered, and the touch
/// bound at each calendar node.
pub(super) struct PostTouch {
    steps: Vec<(f64, f64, f64)>,
    never: f64,
    calendar: Vec<f64>,
    nodes: Vec<f64>,
}

impl PostTouch {
    /// Bound touch before min(answer, v) using the two available marginals.
    /// Each answer bucket bounds its own intersection with touch. The
    /// buckets are disjoint, including the unresolved tail at v.
    /// At any split s < v, a touch either occurs by s or its answer lies
    /// after s. Adding those two masses does not assume independence.
    fn coupling(&self, g: usize) -> Result<f64> {
        let (v, at_v) = (*self.calendar.get(g).ok_or("post touch lost its node")?, *self.nodes.get(g).ok_or("post touch lost its node")?);
        let mut later = self.never;
        let mut upper = at_v;
        let mut resolved_touch = 0.0;
        let mut tail_touch = None;
        for &(time, mass, touch) in self.steps.iter().rev() {
            if time < v {
                tail_touch.get_or_insert(at_v.min(later));
                upper = upper.min(touch + later);
                resolved_touch += touch.min(mass);
            }
            later += mass;
        }
        let by_bucket = resolved_touch + tail_touch.unwrap_or_else(|| at_v.min(later));
        Ok(upper.min(later).min(by_bucket))
    }
}

#[cfg(test)]
mod post_touch_tests {
    use super::PostTouch;

    #[test]
    fn bounds_touch_when_late_answers_and_touches_coincide() {
        let law = PostTouch {
            steps: vec![(0.5, 0.5, 0.0), (1.5, 0.5, 0.5)],
            never: 0.0,
            calendar: vec![1.0, 1.5],
            nodes: vec![0.5, 0.5],
        };
        // All touches at one second can coincide with the late answers.
        assert_eq!(law.coupling(0).unwrap(), 0.5);
        assert_eq!(law.coupling(1).unwrap(), 0.5);
    }
}

/// The cycle of `reference_cycle` cut at every calendar node of `solved`
/// (`CycleTruncation`). The cycle is the Keep phase of the continuation
/// tables, then, on an own-side change, the policy's Cancel in flight:
/// - Keep: the calendar tables at x_k = `queue` + k give, at node g, the
///   order resting with k filled, B(x_{k+1}) − B(x_k) with
///   B = 1 − A − E^I − E^R (B(x_0) = 0), the order filled in full by A(x_L),
///   its fills, prices and resting times.
/// - A change in (v_{h−1}, v_h] with k filled has mass ΔE(x_{k+1}) −
///   ΔE(x_k), ΔE the increment of E over the cell; it is taken at v_h
///   (at most one cell late: `TruncationError` 1). The Cancel flight then lasts until
///   the Cancel answer law answers (`alive`, its unanswered share for good).
///   After an improving change the order rests behind the touch and fills
///   nothing; after a receding change it is the best quote, its remaining
///   lots at the front positions 1, 2, … filled within θ seconds of the
///   change by the in-flight window law K_θ, K^C_θ (linear between the
///   published windows, held at the last one past it: it leaves out fills
///   of a Cancel unanswered past the last window, `TruncationError` 3), and the
///   price change to such a fill is C^R through the change plus K^C after.
/// - Rejected Posts end when their rejection is received, with no fills.
///   Until then they retain their command reservation.
/// The integrals over the flight are exact for K linear between windows and
/// the answer law constant between its steps.
///
/// Terminal flight (`terminal…`, the authorization end at v). An order
/// resting under Keep at v gets its Cancel at v (one request) and goes on
/// filling by the Keep tables at v + s for each answer step s (linear
/// between nodes, the last node past it), its never-answered share by the
/// whole Keep law. An order whose Cancel is already in flight at v gets no
/// new request and goes on filling by the windows until its answer. Lots
/// fill in queue order, so the inventory after the flight follows from the
/// lots' fill probabilities. A receding change inside the terminal flight
/// of a Keep order stops its fills (the Keep law's own end), where the
/// order would rest at the front, and the seconds of the never-answered
/// share are counted to the last answer step only: both within
/// `TruncationError` 3 and 4.
#[allow(clippy::too_many_arguments)]
fn truncated_cycle(
    solved: &QueueContinuationLaw, table: &QueueContinuation, clock: &super::fill::CommandClock<'_>,
    queue: i64, lots: i64, live: f64, joint: f64, edge: f64, money_per_tick: f64, margins: &[f64],
    post_touch: &PostTouch, rejected: &[super::model::ConfirmationLatencyPoint], work: &mut dyn SolverWork,
) -> Result<Vec<CycleTruncation>> {
    let months = solved.calendar.len() - 1;
    if months == 0 {
        return Ok(Vec::new());
    }
    let count = usize::try_from(lots).map_err(|_| "reference cycle quantity overflow")?;
    // Per node g, each cell h ≤ g booked twice (right and left end), each
    // change of each lot j over the flight's fills i ≤ L − j.
    work.charge(months.saturating_mul(months + 1).saturating_mul((count + 2).saturating_mul(count + 2)).saturating_mul(4))?;
    reserve_solver_items::<f64>(work, (months + 1).saturating_mul(count + 1).saturating_mul(8))?;
    let alive = |seconds: f64| clock.standing(super::fill::Life::Cancelling, 0.0, seconds).map(|node| node.live);
    let knots = clock.in_flight_knots()?;
    let windows = &solved.windows;
    let last = windows.len() - 1;
    // (K, K^C, |K^C|⁺) of the front position i at flight time θ: linear
    // between the published windows, the last one past them; position 0 is
    // filled.
    let read = |node: usize, i: usize| -> Result<(f64, f64, f64)> {
        let (k, k_mark) = table.window(node, i as i64)?;
        Ok((k, k_mark, table.window_abs(node, i as i64)?))
    };
    let window3 = |i: usize, theta: f64| -> Result<(f64, f64, f64)> {
        if i == 0 {
            return Ok((1.0, 0.0, 0.0));
        }
        if last == 0 || theta <= 0.0 {
            return Ok((0.0, 0.0, 0.0));
        }
        if theta >= windows[last] {
            return read(last, i);
        }
        let at = windows.partition_point(|&window| window <= theta) - 1;
        let low = if at == 0 { (0.0, 0.0, 0.0) } else { read(at, i)? };
        let high = read(at + 1, i)?;
        let share = (theta - windows[at]) / (windows[at + 1] - windows[at]);
        Ok((low.0 + share * (high.0 - low.0), low.1 + share * (high.1 - low.1), low.2 + share * (high.2 - low.2)))
    };
    let window = |i: usize, theta: f64| -> Result<(f64, f64)> { window3(i, theta).map(|(k, k_mark, _)| (k, k_mark)) };
    // The flight of θ seconds since the change, per front position i =
    // 0..=L (+1 a zero): answered K and K^C mixed over the answers by θ,
    // the same at θ for the unanswered mass, and ∫_0^θ alive(s) K_s(i) ds.
    // `later`, `later_mark` and `remaining` are the same flight carried on
    // to its answer: K and K^C mixed over the answers after θ (and the
    // unanswered share at the last window), and ∫_θ^{last answer} alive K.
    struct Flight {
        answered: Vec<f64>, answered_mark: Vec<f64>, open: Vec<f64>, open_mark: Vec<f64>, occupied: Vec<f64>, alive: f64,
        later: Vec<f64>, later_mark: Vec<f64>, remaining: Vec<f64>,
        /// |K^C|⁺ mixed as `answered_mark`, `open_mark`, `later_mark`.
        answered_abs: Vec<f64>, open_abs: Vec<f64>, later_abs: Vec<f64>,
    }
    let flight = |theta: f64| -> Result<Flight> {
        let mut flight = Flight {
            answered: vec![0.0; count + 2], answered_mark: vec![0.0; count + 2],
            open: vec![0.0; count + 2], open_mark: vec![0.0; count + 2], occupied: vec![0.0; count + 2],
            alive: alive(theta)?,
            later: vec![0.0; count + 2], later_mark: vec![0.0; count + 2], remaining: vec![0.0; count + 2],
            answered_abs: vec![0.0; count + 2], open_abs: vec![0.0; count + 2], later_abs: vec![0.0; count + 2],
        };
        let mut previous = 1.0;
        for &knot in knots.iter().filter(|&&knot| knot >= 0.0 && knot <= theta) {
            let now = alive(knot)?.min(previous);
            let mass = previous - now;
            previous = now;
            if mass > 0.0 {
                for i in 0..=count {
                    let (k, k_mark, k_abs) = window3(i, knot)?;
                    flight.answered[i] += mass * k;
                    flight.answered_mark[i] += mass * k_mark;
                    flight.answered_abs[i] += mass * k_abs;
                }
            }
        }
        for i in 0..=count {
            let (k, k_mark, k_abs) = window3(i, theta)?;
            flight.open[i] = flight.alive * k;
            flight.open_mark[i] = flight.alive * k_mark;
            flight.open_abs[i] = flight.alive * k_abs;
        }
        let mut previous = flight.alive;
        for &knot in knots.iter().filter(|&&knot| knot > theta) {
            let now = alive(knot)?.min(previous);
            let mass = previous - now;
            previous = now;
            if mass > 0.0 {
                for i in 0..=count {
                    let (k, k_mark, k_abs) = window3(i, knot)?;
                    flight.later[i] += mass * k;
                    flight.later_mark[i] += mass * k_mark;
                    flight.later_abs[i] += mass * k_abs;
                }
            }
        }
        for i in 0..=count {
            let (k, k_mark, k_abs) = window3(i, f64::INFINITY)?;
            flight.later[i] += previous * k;
            flight.later_mark[i] += previous * k_mark;
            flight.later_abs[i] += previous * k_abs;
        }
        let end = knots.last().copied().unwrap_or(theta).max(theta);
        let mut tail: Vec<f64> = windows.iter().chain(&knots).copied().filter(|&point| point > theta && point < end).collect();
        tail.push(theta);
        tail.push(end);
        tail.sort_by(f64::total_cmp);
        tail.dedup();
        for pair in tail.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let weight = alive(a)? * (b - a) / 2.0;
            for i in 0..=count {
                flight.remaining[i] += weight * (window(i, a)?.0 + window(i, b)?.0);
            }
        }
        // Breakpoints of the integrand on [0, θ].
        let mut points: Vec<f64> = windows.iter().chain(&knots).copied().filter(|&point| point > 0.0 && point < theta).collect();
        points.push(0.0);
        points.push(theta);
        points.sort_by(f64::total_cmp);
        points.dedup();
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let weight = alive(a)? * (b - a) / 2.0;
            for i in 0..=count {
                flight.occupied[i] += weight * (window(i, a)?.0 + window(i, b)?.0);
            }
        }
        Ok(flight)
    };
    let mut flights: std::collections::HashMap<u64, std::rc::Rc<Flight>> = std::collections::HashMap::new();
    // A flight reads the windows at every knot and breakpoint for every
    // front position, and the answer law (binary search) at each of those
    // times.
    let search = (usize::BITS - clock.points().leading_zeros()) as usize + 1;
    let flight_work = (knots.len() + windows.len() + 2).saturating_mul(3)
        .saturating_mul((count + 2).saturating_mul(8).saturating_add(search));
    // Past every answer step and in-flight window (θ_s) a flight differs
    // only in the never-answered share's holding, which grows by
    // never · K(last window) per second: derived from the flight at θ_s.
    let settled_at = knots.last().copied().unwrap_or(0.0).max(windows[last]);
    let mut flight_at = |theta: f64, work: &mut dyn SolverWork| -> Result<std::rc::Rc<Flight>> {
        if let Some(found) = flights.get(&theta.to_bits()) {
            return Ok(std::rc::Rc::clone(found));
        }
        let made = if theta > settled_at {
            let base = match flights.get(&settled_at.to_bits()) {
                Some(found) => std::rc::Rc::clone(found),
                None => {
                    work.charge(flight_work)?;
                    reserve_solver_items::<f64>(work, (count + 2).saturating_mul(12))?;
                    let made = std::rc::Rc::new(flight(settled_at)?);
                    flights.insert(settled_at.to_bits(), std::rc::Rc::clone(&made));
                    made
                }
            };
            work.charge((count + 2).saturating_mul(16))?;
            reserve_solver_items::<f64>(work, (count + 2).saturating_mul(12))?;
            let mut occupied = base.occupied.clone();
            for (i, held) in occupied.iter_mut().enumerate().take(count + 1) {
                *held += base.alive * (theta - settled_at) * window3(i, f64::INFINITY)?.0;
            }
            Flight {
                answered: base.answered.clone(), answered_mark: base.answered_mark.clone(),
                open: base.open.clone(), open_mark: base.open_mark.clone(), occupied, alive: base.alive,
                later: base.later.clone(), later_mark: base.later_mark.clone(), remaining: base.remaining.clone(),
                answered_abs: base.answered_abs.clone(), open_abs: base.open_abs.clone(), later_abs: base.later_abs.clone(),
            }
        } else {
            work.charge(flight_work)?;
            reserve_solver_items::<f64>(work, (count + 2).saturating_mul(12))?;
            flight(theta)?
        };
        let made = std::rc::Rc::new(made);
        flights.insert(theta.to_bits(), std::rc::Rc::clone(&made));
        Ok(made)
    };
    // The Keep tables at every node and lot, lot 0 filled.
    // Entry k is the order's k-th lot at x_k = queue + k; entry 0 is the
    // order with nothing to fill (all zero), not the lot ahead at x = queue.
    // Each also as its bracket, and the most its middle errs by.
    work.charge((months + 1).saturating_mul(count + 1).saturating_mul(CALENDAR))?;
    reserve_solver_items::<f64>(work, (months + 1).saturating_mul(count + 1).saturating_mul(3 * CALENDAR))?;
    let brackets: Vec<Vec<[[f64; CAL_KINDS]; 2]>> = (0..=months).map(|node| (0..=count)
        .map(|k| if k == 0 { Ok([[0.0; CAL_KINDS]; 2]) } else { table.calendar_bracket(node, queue + k as i64) })
        .collect::<Result<Vec<_>>>()).collect::<Result<_>>()?;
    let (keep, halves): (Vec<Vec<CalendarLot>>, Vec<Vec<CalendarLot>>) = brackets.iter()
        .map(|lots| lots.iter().enumerate().map(|(k, bracket)| if k == 0 { Default::default() } else { calendar_lot(bracket) }).unzip())
        .unzip();
    // The Keep tables at any time t ≥ 0: linear between nodes, the last
    // node past it (the cycle has ended there to the nodes' precision).
    let keep_at = |t: f64| -> Vec<CalendarLot> {
        let calendar = &solved.calendar;
        if t >= calendar[months] {
            return keep[months].clone();
        }
        let at = calendar.partition_point(|&node| node <= t).saturating_sub(1);
        let share = (t - calendar[at]) / (calendar[at + 1] - calendar[at]);
        keep[at].iter().zip(&keep[at + 1]).map(|(low, high)| {
            let mix = |a: f64, b: f64| a + share * (b - a);
            CalendarLot {
                fill: mix(low.fill, high.fill), mark: mix(low.mark, high.mark),
                rest_seconds: mix(low.rest_seconds, high.rest_seconds), improve: mix(low.improve, high.improve),
                recede: mix(low.recede, high.recede), recede_mark: mix(low.recede_mark, high.recede_mark),
                abs_mark: mix(low.abs_mark, high.abs_mark), abs_recede_mark: mix(low.abs_recede_mark, high.abs_recede_mark),
            }
        }).collect()
    };
    // The Cancel answer steps from its sending, and the share never answered.
    let mut answers: Vec<(f64, f64)> = Vec::new();
    let mut previous = 1.0;
    for &knot in knots.iter().filter(|&&knot| knot >= 0.0) {
        let now = alive(knot)?.min(previous);
        if previous - now > 0.0 {
            answers.push((knot, previous - now));
        }
        previous = now;
    }
    let never = previous;
    // The Keep tables read (months + 1)·(L + 1) lots of 6 tables, and the
    // terminal flight of a Keep order one interpolated Keep read per answer
    // step, node and lot.
    work.charge((months + 1).saturating_mul(count + 1).saturating_mul(6)
        .saturating_add(months.saturating_mul(answers.len() + 1).saturating_mul(count + 1).saturating_mul(4)))?;
    // Each lot's whole Keep law (no cut), for the share never answered.
    let whole: Vec<ContinuationLot> = (0..=count)
        .map(|k| if k == 0 { Ok(ContinuationLot::default()) } else { table.lot(queue + k as i64) }).collect::<Result<_>>()?;
    // A bound on the money any state of the cycle can still add, as an
    // absolute value (`TruncationError`): from a state, the expected
    // |money| of the rest of the cycle is at most its tables' values there
    // (each a conditional expectation from that state): every lot's edge,
    // plus the price changes of the uncut Keep law to its fill or receding
    // end (|C|⁺, |C_R|⁺) and of the Cancel flight after it (|K^C|⁺ at the
    // front, the longest window), over every position the cycle reads.
    let deepest = queue + lots;
    work.charge(usize::try_from(deepest).unwrap_or(usize::MAX).saturating_mul(2))?;
    let (mut abs_keep, mut abs_flight) = (0.0_f64, 0.0_f64);
    for x in 1..=deepest {
        let (fill_abs, recede_abs) = table.lot_abs(x)?;
        abs_keep = abs_keep.max(fill_abs + recede_abs);
    }
    if last > 0 {
        for i in 1..=lots {
            abs_flight = abs_flight.max(table.window_abs(last, i)?);
        }
    }
    let tails = table.removal_bound;
    let state_money = count as f64 * ((edge.abs() + money_per_tick.abs() * (abs_keep + abs_flight)) * (1.0 + tails));
    // The reading error of the calendar tables (`TruncationError`): each
    // table at node g and lot k within the half width of its bracket
    // (`calendar_lot`), plus the removal law's left-out tails and the node's
    // pieces' resolution times the table's magnitude (`left_out`): 1 for a
    // probability, the node's time for D, the uncut |C|⁺ + |C_R|⁺ for a
    // price change (each nondecreasing in time).
    let left_out = |node: usize| -> [f64; 3] {
        let share = if node == 0 { 0.0 } else { tails + table.resolution_bound.get(node - 1).copied().unwrap_or(0.0) };
        [share, share * solved.calendar[node], share * abs_keep]
    };
    let errors: Vec<Vec<CalendarLot>> = halves.iter().enumerate().map(|(node, lots)| {
        let [mass, seconds, money] = left_out(node);
        lots.iter().enumerate().map(|(k, half)| if k == 0 { CalendarLot::default() } else {
            CalendarLot {
                fill: half.fill + mass, mark: half.mark + money, rest_seconds: half.rest_seconds + seconds,
                improve: half.improve + mass, recede: half.recede + mass, recede_mark: half.recede_mark + money,
                abs_mark: half.abs_mark + money, abs_recede_mark: half.abs_recede_mark + money,
            }
        }).collect()
    }).collect();
    // Σ over the lots of a node's errors of one field.
    let summed = |node: usize, field: fn(&CalendarLot) -> f64| errors[node].iter().map(field).sum::<f64>();
    // A Keep read at a time inside the cell between nodes h and h + 1
    // (`keep_at`, linear between the middles): the true value and the read
    // both lie within the two nodes' brackets. Per cell, Σ over the lots of
    // that span for A and for D, with the upper node's left-out tails.
    let interpolation: Vec<[f64; 2]> = (0..months).map(|cell| {
        let span = |kind: usize, lot: usize| {
            let ([low, high], [next_low, next_high]) = (&brackets[cell][lot], &brackets[cell + 1][lot]);
            high[kind].max(next_high[kind]) - low[kind].min(next_low[kind])
        };
        let [mass, seconds, _] = left_out(cell + 1);
        [(1..=count).map(|lot| span(CAL_FILL, lot) + mass).sum(), (1..=count).map(|lot| span(CAL_REST, lot) + seconds).sum()]
    }).collect();
    // The Cancel answer law's discretization (`ConfirmationLatencyLaw`): every
    // read of the flight's answered share errs by at most it.
    let discretization = clock.discretization()?;
    let rejected_discretization = clock.post_rejected_discretization()?;
    // The share of Cancels still unanswered at the last published window:
    // their fills after it are left out of the flights.
    let unanswered_at_last = if last == 0 { 1.0 } else { alive(windows[last])? };
    let whole_rest = whole.iter().map(|lot| lot.rest_seconds.abs()).fold(0.0, f64::max);
    // A terminal flight's seconds, at most: to the Cancel law's last answer
    // step, and for a never-answered Cancel the Keep law's whole holding.
    // Past the last published receipt the settlement clock's unrolled
    // remainder (within `rejected_discretization`) is received by the
    // clock's tail bound on average (#409 M4): the horizon of that error.
    let rejection_last = match rejected.last() {
        Some(point) => point.seconds.max(clock.post_answer_tail_seconds()?),
        None => 0.0,
    };
    let order_seconds = (knots.last().copied().unwrap_or(0.0) + never * whole_rest)
        .max(rejection_last);
    // Each lot's |C|⁺ of the whole Keep law, for the never-answered share.
    let whole_abs: Vec<f64> = (0..=count)
        .map(|k| if k == 0 { Ok(0.0) } else { table.lot_abs(queue + k as i64).map(|(fill, _)| fill) }).collect::<Result<_>>()?;
    let mut truncated = Vec::with_capacity(months);
    work.charge(rejected.len().saturating_add(months))?;
    let rejection = 1.0 - live;
    let margin_total: f64 = margins.iter().sum();
    let mut previous_rejected = 0.0;
    let rejection_seconds: f64 = rejected.iter().map(|point| {
        let mass = point.point.min(rejection);
        let seconds = (mass - previous_rejected) * point.seconds;
        previous_rejected = mass;
        seconds
    }).sum();
    let mut rejected = rejected.iter().peekable();
    let (mut answered, mut holding, mut from) = (0.0, 0.0, 0.0);
    for g in 1..=months {
        let v = solved.calendar[g];
        while let Some(point) = rejected.next_if(|point| point.seconds <= v) {
            holding += (rejection - answered) * (point.seconds - from);
            answered = point.point.min(rejection);
            from = point.seconds;
        }
        let unanswered_rejection = rejection - answered;
        holding += unanswered_rejection * (v - from);
        from = v;
        let mut cut = CycleTruncation {
            seconds: v, running: vec![0.0; count + 1], unanswered_rejection, ended: vec![0.0; count + 1],
            profit: 0.0, requests: 1.0, capital_seconds: margin_total * holding, holding: vec![0.0; count + 1],
            terminal: vec![0.0; count + 1], terminal_profit: 0.0, terminal_requests: 0.0,
            terminal_capital_seconds: 0.0, terminal_holding: vec![0.0; count + 1],
            filled_lots: 0.0, price_moves: 0.0, recede_moves: 0.0, terminal_filled_lots: 0.0, terminal_price_moves: 0.0,
            terminal_order_money: state_money, terminal_order_seconds: order_seconds,
            terminal_order_capital_seconds: margin_total * order_seconds,
            error: TruncationError::default(),
        };
        cut.ended[0] += answered;
        cut.running[0] += unanswered_rejection;
        cut.holding[0] += holding;
        // On the rejection branch disposal follows the outstanding receipt,
        // without an additional Cancel request or a fill.
        cut.terminal[0] += unanswered_rejection;
        let rejection_tail = (rejection_seconds - holding).max(0.0);
        cut.terminal_holding[0] += rejection_tail;
        cut.terminal_capital_seconds += margin_total * rejection_tail;
        let at = &keep[g];
        let resting = |lot: &CalendarLot, k: usize| if k == 0 { 0.0 } else { 1.0 - lot.fill - lot.improve - lot.recede };
        for k in 0..count {
            cut.running[k] += live * (resting(&at[k + 1], k + 1) - resting(&at[k], k));
            cut.holding[k] += live * (at[k + 1].rest_seconds - at[k].rest_seconds);
        }
        cut.ended[count] += live * at[count].fill;
        for k in 1..=count {
            cut.profit += live * (at[k].fill * edge + money_per_tick * at[k].mark);
            cut.price_moves += live * money_per_tick.abs() * at[k].abs_mark;
            cut.recede_moves += live * money_per_tick.abs() * at[k].abs_recede_mark;
            cut.capital_seconds += live * margins[k] * at[k].rest_seconds;
        }
        cut.requests += live * (at[count].improve + at[count].recede);
        // The order resting under Keep at v: its Cancel is sent at v and the
        // lots keep filling by the Keep law until it is answered (a receding
        // change in that flight stops the fills, as Keep does: bounded below).
        // Lots fill in queue order, so the order resting at v with lot j
        // filled after the flight is B(x_L) − B(x_j) plus lot j's fills in
        // the flight.
        // The terminal flight's own errors: a receding change inside it
        // stops the fills (the mass of such changes, its lots left out), a
        // Keep read past the last node holds that node's value (the uncut
        // law, the limit, bounds what is left out), and a read between
        // nodes errs by at most the span of the two nodes' brackets.
        let (mut terminal_mass, mut terminal_seconds) = (0.0_f64, 0.0_f64);
        {
            let mut extra = vec![[0.0_f64; 4]; count + 1];
            for &(step, mass) in &answers {
                let t = v + step;
                let later = keep_at(t);
                for j in 1..=count {
                    extra[j][0] += mass * (later[j].fill - at[j].fill);
                    extra[j][1] += mass * (later[j].mark - at[j].mark);
                    extra[j][2] += mass * (later[j].rest_seconds - at[j].rest_seconds);
                    extra[j][3] += mass * (later[j].abs_mark - at[j].abs_mark).max(0.0);
                }
                terminal_mass += mass * (later[count].recede - at[count].recede).max(0.0) * count as f64;
                if t >= solved.calendar[months] {
                    for j in 1..=count {
                        terminal_mass += mass * (whole[j].fill - keep[months][j].fill).max(0.0);
                        terminal_seconds += mass * (whole[j].rest_seconds - keep[months][j].rest_seconds).max(0.0);
                    }
                    terminal_mass += mass * summed(months, |lot| lot.fill);
                    terminal_seconds += mass * summed(months, |lot| lot.rest_seconds);
                } else {
                    let cell = solved.calendar.partition_point(|&node| node <= t).saturating_sub(1).min(months - 1);
                    let [fill, seconds] = interpolation[cell];
                    terminal_mass += mass * fill;
                    terminal_seconds += mass * seconds;
                }
            }
            terminal_mass += never * ((whole[count].recede - at[count].recede).max(0.0) * count as f64
                + count as f64 * tails + summed(g, |lot| lot.fill));
            terminal_seconds += never * (count as f64 * tails * whole_rest + summed(g, |lot| lot.rest_seconds));
            for j in 1..=count {
                extra[j][0] += never * (whole[j].fill - at[j].fill).max(0.0);
                extra[j][1] += never * (whole[j].mark - at[j].mark);
                extra[j][2] += never * (whole[j].rest_seconds - at[j].rest_seconds).max(0.0);
                extra[j][3] += never * (whole_abs[j] - at[j].abs_mark).max(0.0);
            }
            let open = resting(&at[count], count);
            let filled_after = |j: usize| -> f64 {
                if j == 0 { open } else if j > count { 0.0 } else { open - resting(&at[j], j) + extra[j][0] }
            };
            for k in 0..=count {
                cut.terminal[k] += live * (filled_after(k) - filled_after(k + 1));
            }
            cut.terminal_requests += live * open;
            for j in 1..=count {
                cut.terminal_profit += live * (extra[j][0] * edge + money_per_tick * extra[j][1]);
                cut.terminal_price_moves += live * money_per_tick.abs() * extra[j][3];
                cut.terminal_capital_seconds += live * margins[j] * extra[j][2];
            }
            for k in 0..count {
                cut.terminal_holding[k] += live * (extra[k + 1][2] - if k == 0 { 0.0 } else { extra[k][2] });
            }
        }
        // Changes by cell, each followed by its Cancel flight: booked at the
        // cell's right end v_h (the published law), and again at its left
        // end v_{h−1} to bracket that booking (`TruncationError`).
        let mut early = cut.clone();
        for (target, left) in [(&mut cut, false), (&mut early, true)] {
        for h in 1..=g {
            let (now, before) = (&keep[h], &keep[h - 1]);
            let flown = flight_at(v - solved.calendar[if left { h - 1 } else { h }], work)?;
            for j in 0..count {
                let step = |lot: fn(&CalendarLot) -> f64| (lot(&now[j + 1]) - lot(&now[j])) - (lot(&before[j + 1]) - lot(&before[j]));
                let improved = live * step(|lot| lot.improve);
                let receded = live * step(|lot| lot.recede);
                let receded_mark = live * step(|lot| lot.recede_mark);
                let receded_abs = live * step(|lot| lot.abs_recede_mark);
                let unfilled_margin: f64 = margins[j + 1..].iter().sum();
                if improved != 0.0 {
                    target.ended[j] += improved * (1.0 - flown.alive);
                    target.running[j] += improved * flown.alive;
                    target.holding[j] += improved * flown.occupied[0];
                    target.capital_seconds += improved * unfilled_margin * flown.occupied[0];
                    // Its Cancel is already in flight: no new request.
                    target.terminal[j] += improved * flown.alive;
                    target.terminal_holding[j] += improved * flown.remaining[0];
                    target.terminal_capital_seconds += improved * unfilled_margin * flown.remaining[0];
                }
                if receded != 0.0 {
                    let remaining = count - j;
                    let k_at = |i: usize, table: &[f64]| if i > remaining { 0.0 } else { table[i] };
                    for i in 0..=remaining {
                        // Exactly i filled in the flight: answered by θ
                        // (ended), or still in flight at θ (running, unless
                        // every lot filled).
                        let answered = k_at(i, &flown.answered) - k_at(i + 1, &flown.answered);
                        let open = k_at(i, &flown.open) - k_at(i + 1, &flown.open);
                        target.ended[j + i] += receded * answered;
                        if i == remaining {
                            target.ended[j + i] += receded * open;
                        } else {
                            target.running[j + i] += receded * open;
                            target.holding[j + i] += receded * (flown.occupied[i] - flown.occupied[i + 1]);
                        }
                    }
                    // Still in flight at v, not yet filled in full: its
                    // Cancel was sent at the change and the lots go on
                    // filling until it is answered. (An order filled in full
                    // by v has ended: it is in `later` and in `open` alike.)
                    let full = k_at(remaining, &flown.open);
                    for i in 0..=remaining {
                        let after = (k_at(i, &flown.later) - full)
                            - if i < remaining { k_at(i + 1, &flown.later) - full } else { 0.0 };
                        target.terminal[j + i] += receded * after;
                        if i < remaining {
                            target.terminal_holding[j + i] += receded * (flown.remaining[i] - flown.remaining[i + 1]);
                        }
                    }
                    for i in 1..=remaining {
                        let gained = flown.later[i] - flown.open[i];
                        target.terminal_profit += receded * gained * edge
                            + money_per_tick * (receded_mark * gained + receded * (flown.later_mark[i] - flown.open_mark[i]));
                        target.terminal_price_moves += money_per_tick.abs()
                            * (receded_abs * gained + receded * (flown.later_abs[i] - flown.open_abs[i]));
                        target.terminal_capital_seconds += receded * margins[j + i] * (flown.remaining[0] - flown.remaining[i]);
                    }
                    for i in 1..=remaining {
                        let filled = flown.answered[i] + flown.open[i];
                        let filled_mark = flown.answered_mark[i] + flown.open_mark[i];
                        target.profit += receded * filled * edge + money_per_tick * (receded_mark * filled + receded * filled_mark);
                        target.price_moves += money_per_tick.abs()
                            * (receded_abs * filled + receded * (flown.answered_abs[i] + flown.open_abs[i]));
                        target.capital_seconds += receded * margins[j + i] * (flown.occupied[0] - flown.occupied[i]);
                    }
                }
            }
        }
        }
        cut.filled_lots = cut.running.iter().chain(&cut.ended).enumerate().map(|(index, mass)| (index % (count + 1)) as f64 * mass).sum();
        cut.terminal_filled_lots = cut.terminal.iter().enumerate().map(|(k, mass)| k as f64 * mass).sum();
        // The masses telescope to one (and the terminal law to the running
        // mass) exactly; in binary64 each added term, a difference of table
        // reads times a mass (each ≤ 1), carries at most four roundings
        // (`reward::branch_mass_tolerance` per rounding). Terms added at
        // node g: running and ended L + 2 + g·L(L + 5), terminal
        // L + 1 + g·L(L + 3).
        let terms = |extra: usize| 4 * (count + 2 + g.saturating_mul(count).saturating_mul(count + extra));
        let terminal: f64 = cut.terminal.iter().sum();
        let running: f64 = cut.running.iter().sum();
        if !((terminal - running).abs() <= super::reward::branch_mass_tolerance(terms(3) + terms(5)) && cut.terminal_profit.is_finite() && cut.terminal_capital_seconds.is_finite()
            && cut.terminal.iter().chain(&cut.terminal_holding).all(|value| value.is_finite()))
        {
            return Err(format!("Unknown: terminal flight of the reference cycle at {v} s is not the running mass"));
        }
        let total: f64 = cut.running.iter().chain(&cut.ended).sum();
        if !(total.is_finite() && (total - 1.0).abs() <= super::reward::branch_mass_tolerance(terms(5)) && cut.profit.is_finite() && cut.capital_seconds.is_finite()
            && cut.running.iter().chain(&cut.ended).chain(&cut.holding).all(|value| value.is_finite()))
        {
            return Err(format!("Unknown: truncated reference cycle at {v} s is not one law (mass {total})"));
        }
        let mut error = TruncationError::default();
        // Each term: Σ |error| over the law's entries it moves (`moved`, twice
        // the probability it moves between states) and over the holdings.
        let mut moved = 0.0_f64;
        let mut add = |mass: f64, seconds: f64| {
            moved += mass;
            error.seconds += seconds;
        };
        // (1) The cell booking: the published law against the same law
        // booked at the cells' left ends; masses and seconds are monotone in
        // the booking time.
        let gap = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum::<f64>();
        add(
            gap(&cut.running, &early.running) + gap(&cut.ended, &early.ended) + gap(&cut.terminal, &early.terminal),
            gap(&cut.holding, &early.holding) + gap(&cut.terminal_holding, &early.terminal_holding),
        );
        // (2) The tables' reads (`errors`, per node and lot): an entry
        // B(x_{k+1}) − B(x_k) within the errors of its two reads, so the
        // resting law within 2 Σ_k of them (B = 1 − A − E^I − E^R) and the
        // filled end within A's at the last lot; a change cell's masses
        // within the errors of their four reads, Σ_j at most twice each
        // node's sum; the price changes C and C^R through their own errors.
        // A change in a cell that ends at least the flights' settling time
        // θ_s before v (every Cancel answer step and in-flight window past)
        // leads to the same states at v, whichever such cell: those cells'
        // masses enter by their sum, the table at the last of them, so
        // within that node's errors alone (not each cell's).
        let settling = knots.last().copied().unwrap_or(0.0).max(windows[last]);
        let settled = (1..=g).filter(|&h| v - solved.calendar[h] >= settling).last().unwrap_or(0);
        let cells = |field: fn(&CalendarLot) -> f64| (summed(settled, field)
            + (settled + 1..=g).map(|h| summed(h, field) + summed(h - 1, field)).sum::<f64>()) * 2.0 * live;
        let every_cell = |field: fn(&CalendarLot) -> f64| (1..=g).map(|h| summed(h, field) + summed(h - 1, field)).sum::<f64>() * 2.0 * live;
        let changes = cells(|lot| lot.improve) + cells(|lot| lot.recede);
        let resting_error = summed(g, |lot| lot.fill + lot.improve + lot.recede);
        let last_fill = errors[g].last().map_or(0.0, |lot| lot.fill);
        // The holdings of changed orders differ with the cell (the
        // never-answered share's), so every cell's errors count there.
        add(
            2.0 * (live * (2.0 * resting_error + last_fill) + changes),
            2.0 * (live * 2.0 * summed(g, |lot| lot.rest_seconds)
                + (every_cell(|lot| lot.improve) + every_cell(|lot| lot.recede)) * v),
        );
        let mark_money = 2.0 * money_per_tick.abs() * (live * summed(g, |lot| lot.mark) + cells(|lot| lot.recede_mark));
        // (3) The Cancel flights: each read of the answered share within the
        // law's discretization; the fills an unanswered Cancel would add past
        // the last window, at most its lots; the holding of a never-answered
        // Cancel past its last answer step, at most its whole Keep holding.
        let receded_total: f64 = (1..=g).map(|h| (0..count).map(|j| {
            let (now, before) = (&keep[h], &keep[h - 1]);
            live * ((now[j + 1].recede - now[j].recede) - (before[j + 1].recede - before[j].recede)).abs()
        }).sum::<f64>()).sum();
        let improved_total: f64 = (1..=g).map(|h| (0..count).map(|j| {
            let (now, before) = (&keep[h], &keep[h - 1]);
            live * ((now[j + 1].improve - now[j].improve) - (before[j + 1].improve - before[j].improve)).abs()
        }).sum::<f64>()).sum();
        let flying = receded_total + improved_total + live * resting(&at[count], count);
        let flight_seconds = knots.last().copied().unwrap_or(0.0);
        add(
            4.0 * discretization[1] * flying + 2.0 * unanswered_at_last * receded_total * count as f64,
            2.0 * discretization[1] * flying * flight_seconds + 2.0 * never * flying * whole_rest,
        );
        // (4) The terminal flight of a Keep order (above).
        add(2.0 * live * terminal_mass, 2.0 * live * terminal_seconds);
        // (5) The Post's own answer delay s_P, not in the cycle. On one stream
        // of events the cycle started at the Post and the order that enters
        // the book at s_P stand alike from s_P on unless an event touches the
        // order before min(s_P, v) (`InventoryReview::first_touch`: a trade
        // on its side, an own-side change, a removal ahead). A rejected
        // order never enters the queue. The rejected receipt CDF above
        // moves its mass between running and ended at inventory zero,
        // with a holding error bounded by its CDF error integrated to v.
        let touched = post_touch.coupling(g)? + discretization[0];
        add(2.0 * touched, 2.0 * v * touched);
        add(2.0 * rejected_discretization, rejection_last * rejected_discretization);
        // (8) Acceptance and service are not independent (final design §6):
        // the true law is Σ_r α_r P_r(v) + Rej(v), α_r ∈ [0, π_r] with
        // Σ_r π_r − α_r = ρ in the support, Rej the rejected branch of mass ρ
        // (`ReferenceCycle`). Against the computed (1 − ρ_c) Σ_r π_r P_r(v) +
        // ρ_c R_c(v): |α_r − (1 − ρ_c) π_r| ≤ (π_r − α_r) + ρ_c π_r, so the
        // accepted parts differ by at most ρ + ρ_c in total, the rejected
        // ones by at most ρ + ρ_c: `joint` = ρ̄ + ρ_c, twice, and the time
        // each moved mass may hold to v.
        add(2.0 * joint, 2.0 * v * joint);
        // (6) The law read at v (the ends by v, then the terminal flight's
        // ends) and the computed one both have mass one, so a value V read
        // over them errs by at most (max V − min V) times their total
        // variation, half of Σ |error| over the entries, and that is at most
        // one: `mass`. The states' money spans at most 2 `state_money` (an
        // expected sum of absolute changes from any state), their capital
        // the margin to v, both over that moved probability.
        error.mass = (moved / 2.0).min(1.0);
        error.money = 2.0 * state_money * error.mass + mark_money;
        error.capital_seconds = margin_total * (error.seconds + 2.0 * v * error.mass) + margin_total * clock.post_delay(v, live)?.0;
        // (7) And no sum exceeds what the quantities themselves allow: the
        // true holding to v at most v and the terminal flight's at most its
        // seconds (`terminal_order_seconds`); the true money of either part
        // at most `state_money`; the true capital the margin over those
        // seconds.
        let absolute = |entries: &[f64]| entries.iter().map(|entry| entry.abs()).sum::<f64>();
        error.seconds = error.seconds.min(v + order_seconds + absolute(&cut.holding) + absolute(&cut.terminal_holding));
        error.money = error.money.min(2.0 * state_money + cut.profit.abs() + cut.terminal_profit.abs());
        error.capital_seconds = error.capital_seconds.min(margin_total * (v + order_seconds)
            + cut.capital_seconds.abs() + cut.terminal_capital_seconds.abs());
        // The Post request is certain. This policy sends at most one Cancel,
        // either within the cycle or at authorization end. Bound the joint
        // count error by the farthest vertex of that two-coordinate simplex.
        let requested = cut.requests - 1.0;
        let at_exit = cut.terminal_requests;
        error.requests = (requested.abs() + at_exit.abs())
            .max((1.0 - requested).abs() + at_exit.abs())
            .max(requested.abs() + (1.0 - at_exit).abs());
        cut.error = error;
        if !(cut.error.mass.is_finite() && cut.error.seconds.is_finite() && cut.error.money.is_finite()
            && cut.error.capital_seconds.is_finite() && requested.is_finite() && at_exit.is_finite() && cut.error.requests.is_finite())
        {
            return Err(format!("Unknown: truncated reference cycle at {v} s has no finite error"));
        }
        truncated.push(cut);
    }
    Ok(truncated)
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
    /// M̃ at the cut and the row's mean change of it (`PointPrice`), ticks.
    reference_ticks: f64,
    price_change: f64,
    variance: f64,
    elapsed: f64,
    money_per_lot_tick: f64,
    requests: f64,
    capital_money: f64,
}

impl PointRowReward {
    #[allow(clippy::too_many_arguments)]
    fn with(
        row: &StepRow, origin: i64, reference_ticks: Option<f64>, variation: super::mark_risk::MarkVariation,
        money_per_lot_tick: f64, requests: f64, capital_money: f64,
    ) -> Option<Self> {
        let point = row.point;
        let price = point.price?;
        Some(Self {
            origin, reference_ticks: reference_ticks?,
            price_change: price.change_ticks,
            variance: variation.point_variance(point.elapsed_seconds)?,
            elapsed: point.elapsed_seconds,
            money_per_lot_tick, requests, capital_money,
        }).filter(|reward| capital_money.is_finite() && reward.price_change.is_finite() && reward.variance.is_finite())
    }

    /// A waiting row of an inventory-only review: no request, no fees.
    fn of_review(review: &InventoryReview, row: &StepRow, origin: i64, capital_money: f64) -> Option<Self> {
        Self::with(
            row, origin, review.kernel.point_prices.as_ref().map(|prices| prices.reference_ticks), review.mark_variation,
            review.money_per_lot_tick, 0.0, capital_money,
        )
    }

    /// The reward of holding the origin position through the row: its
    /// price change, path risk and margin (`reward::StepReward::hold`).
    fn reward(&self) -> ValueVector {
        let mut step = super::reward::StepReward::at(
            self.origin, self.reference_ticks, self.money_per_lot_tick, self.requests,
        );
        step.hold(self.price_change, self.variance, self.capital_money, self.elapsed);
        step.finish()
    }
}

/// The hazards of one market state, with the first-arrival integrals of
/// each time segment memoized across the live order configurations at a cut.
pub(super) struct InventoryReviewKernel {
    beta: Vec<f64>,
    features: Vec<f64>,
    baseline_parameters: Vec<(f64, Vec<f64>)>,
    memory_h: Vec<Vec<f64>>,
    excitation: Vec<Vec<Vec<f64>>>,
    channels: usize,
    quantity_laws: Vec<AggregateQuantityLaw>,
    /// The hazards of the step; None where the evidence leaves a rate
    /// Unknown, and then the review has no rows.
    point: Option<PointHazards>,
    point_cache: std::collections::HashMap<(u64, u64), PointIntegrals>,
    /// Σ of the mass the quadratures of this cut left out of any one source
    /// (`PointIntegrals::omitted`): a bound on the error of a row's mass.
    omitted: f64,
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
    /// The same law weighted by the absolute class mark |d_i(S) + ḡ_i(S)·e_i|:
    /// the measure of |price change| per trade (`queue_continuation`'s |C|⁺).
    branch_abs_impact: Vec<ServicePmf>,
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
        let mut branch_abs_impact = Vec::new();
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
                branch_abs_impact.push(law.weighted(|lots| scale * outcome(lots) * source.class_of(channel, lots)
                    .map_or(0.0, |class| (class.jump_ticks + class.excitation_strength * excitation).abs())));
                branch_service.push(conditional.weighted(|_| scale));
            }
        }
        (base_ticks.is_finite() && service.len() == input.law.parameters.channels.len())
            .then(|| Self {
                response, beta, reference_ticks: mid_ticks + base_ticks, base_ticks, impact,
                branch_mass, branch_service, branch_impact, branch_abs_impact,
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

impl InventoryReviewKernel {
    pub(super) fn new(input: &KernelInput<'_>, work: &mut dyn SolverWork) -> Result<Self> {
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
            .saturating_add(mark_bins);
        work.charge(work_units)?;
        reserve_solver_buffers(work, &[
            (coefficient_count, std::mem::size_of::<f64>()),
            (beta_count, std::mem::size_of::<f64>()),
            (input.features.len(), std::mem::size_of::<f64>()),
            (input.memory_h.len(), std::mem::size_of::<Vec<f64>>()),
            (memory_values, std::mem::size_of::<f64>()),
            (n, std::mem::size_of::<(f64, Vec<f64>)>()),
            (weight_values, std::mem::size_of::<f64>()),
            (p.excitation.len(), std::mem::size_of::<Vec<Vec<f64>>>()),
            (excitation_rows, std::mem::size_of::<Vec<f64>>()),
            (excitation_values, std::mem::size_of::<f64>()),
            (n, std::mem::size_of::<AggregateQuantityLaw>()),
            (mark_bins, std::mem::size_of::<crate::joint::hawkes::MarkBin>()),
        ])?;
        // The baseline of each channel: its logistic at the cut's covariates.
        let baseline_points = p.channels.iter().map(|channel| {
            let predictor: f64 = channel.weights.iter().zip(input.features).map(|(&weight, &feature)| weight * feature).sum();
            let logistic = if predictor >= 0.0 {
                1.0 / (1.0 + (-predictor).exp())
            } else {
                predictor.exp() / (1.0 + predictor.exp())
            };
            (logistic * channel.cap).clamp(0.0, channel.cap)
        }).collect::<Vec<_>>();
        // λ_i(u) = b_i + Σ_k c_ik e^{−β_k u}, from the filter's observed memory.
        let mut coefficient_points = vec![vec![0.0_f64; p.beta.len()]; n];
        for (i, row) in p.excitation.iter().enumerate() {
            for (j, a) in row.iter().enumerate() {
                for (k, v) in a.iter().enumerate() {
                    coefficient_points[i][k] = (coefficient_points[i][k] + input.memory_h[j][k] * v).max(0.0);
                }
            }
        }
        let quantity_laws = p.channels.iter().map(|channel| AggregateQuantityLaw::new(&channel.marks))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            beta: p.beta.clone(),
            features: input.features.to_vec(),
            baseline_parameters: p.channels.iter().map(|channel| (channel.cap, channel.weights.clone())).collect(),
            channels: n,
            memory_h: input.memory_h.to_vec(),
            excitation: p.excitation.clone(),
            point_prices: PointPrices::new(input),
            price_response: input.price_response.cloned(),
            quantity_laws,
            point: PointHazards::new(input, &baseline_points, &coefficient_points),
            point_cache: std::collections::HashMap::new(),
            omitted: 0.0,
        })
    }
    /// Whether `input` shares this kernel's market state and laws.
    fn matches(&self, input: &KernelInput<'_>) -> bool {
        let p = &input.law.parameters;
        p.channels.len() == self.channels
            && p.beta == self.beta
            && self.point.as_ref().map(|point| (point.shift, point.up_fraction))
                == PointHazards::shift_law(input.execution)
            && input.features == self.features.as_slice()
            && p.channels.iter().zip(&self.baseline_parameters)
                .all(|(channel, (cap, weights))| channel.cap == *cap && channel.weights.as_slice() == weights.as_slice())
            && input.memory_h == self.memory_h
            && p.excitation == self.excitation
            && p.channels.iter().map(|channel| &channel.marks)
                .eq(self.quantity_laws.iter().map(|law| &law.marks))
            && input.price_response == self.price_response.as_ref()
    }
    /// First-arrival integrals of one segment, memoized across the rows and
    /// command nodes of the cut; None when the evidence leaves the hazards
    /// Unknown.
    fn point_integrals(&mut self, a: f64, b: f64, work: &mut dyn SolverWork) -> Result<Option<PointIntegrals>> {
        let Some(point) = &self.point else { return Ok(None) };
        let key = (a.to_bits(), b.to_bits());
        if let Some(integrals) = self.point_cache.get(&key) {
            return Ok(Some(integrals.clone()));
        }
        reserve_solver_items::<((u64, u64), PointIntegrals)>(work, 1)?;
        reserve_solver_items::<(f64, f64)>(work, self.channels.saturating_add(2))?;
        let integrals = point.integrals(a, b, work)?;
        self.omitted += integrals.omitted;
        self.point_cache.insert(key, integrals.clone());
        Ok(Some(integrals))
    }

    /// The rows of one step from the cut: per time bucket (the shared
    /// arrival strata below the horizon) one row per aggregate channel and
    /// per touch shift with positive mass, and the row on which nothing
    /// happens by the horizon. Unknown without the cut's hazards.
    fn review_rows(&mut self, input: &KernelInput<'_>, work: &mut dyn SolverWork) -> Result<Vec<StepRow>> {
        input.validate()?;
        if !self.matches(input) {
            return Err("kernel input does not share the review's market state".into());
        }
        let horizon = input.horizon_seconds;
        work.charge(ARRIVAL_BOUNDARIES_NS.len().saturating_add(2))?;
        reserve_solver_items::<f64>(work, ARRIVAL_BOUNDARIES_NS.len().saturating_add(2))?;
        let breaks: Vec<f64> = std::iter::once(0.0)
            .chain(ARRIVAL_BOUNDARIES_NS.into_iter().map(|ns| ns as f64 / 1e9).filter(|&seconds| seconds < horizon))
            .chain(std::iter::once(horizon))
            .collect();
        let unknown = || -> String { "Unknown: the cut has no point hazards (no covered touch exposure, or a rate that is not finite)".into() };
        let (up_fraction, survival) = self.point.as_ref()
            .map(|point| (point.up_fraction, point.survival(horizon))).ok_or_else(unknown)?;
        let spread = input.touch.spread_ticks();
        let rows_per_segment = self.channels.saturating_add(4);
        let capacity = (breaks.len() - 1).saturating_mul(rows_per_segment).saturating_add(1);
        reserve_solver_items::<StepRow>(work, capacity)?;
        let mut rows = Vec::with_capacity(capacity);
        for segment in breaks.windows(2) {
            let (a, b) = (segment[0], segment[1]);
            if b <= a {
                continue;
            }
            work.charge(rows_per_segment)?;
            let integrals = self.point_integrals(a, b, work)?.ok_or_else(unknown)?;
            let support = Interval::new(a, b)?;
            // Same-price aggregate notifications on each channel.
            for channel in 0..self.channels {
                let aggressor = input.law.aggressor_of_channel(channel)?;
                let point = PointIntegrals::row(&integrals.channels[channel], a, b);
                if point.probability > 0.0 {
                    rows.push(StepRow {
                        event: EventTag::AggregateTrade { aggressor },
                        time_support_seconds: support,
                        aggregate_channel: Some(channel),
                        bid_after_ticks: input.touch.bid_ticks,
                        ask_after_ticks: input.touch.ask_ticks,
                        measure: None,
                        touch_changed: false,
                        point,
                    });
                }
            }
            // Touch shifts on each side: improving by one tick inside the
            // spread, or receding to the next displayed level.
            for side_index in 0..2 {
                let side: i8 = if side_index == 0 { 1 } else { -1 };
                let whole = PointIntegrals::row(&integrals.shifts[side_index], a, b);
                let up_share = if spread <= 1 { 0.0 } else { up_fraction[side_index] };
                for up in [true, false] {
                    let probability = whole.probability * if up { up_share } else { 1.0 - up_share };
                    if !(probability > 0.0) {
                        continue;
                    }
                    let delta = if up { 1 } else { -input.touch.next_gap_ticks[side_index] };
                    let (mut bid, mut ask) = (input.touch.bid_ticks, input.touch.ask_ticks);
                    if side > 0 { bid += delta } else { ask -= delta }
                    rows.push(StepRow {
                        event: EventTag::TouchShift { side, up },
                        time_support_seconds: support,
                        aggregate_channel: None,
                        bid_after_ticks: bid,
                        ask_after_ticks: ask,
                        measure: None,
                        touch_changed: false,
                        point: PointRow { probability, ..whole },
                    });
                }
            }
        }
        // Nothing by the horizon.
        rows.push(StepRow {
            event: EventTag::Horizon,
            time_support_seconds: Interval::point(horizon),
            aggregate_channel: None,
            bid_after_ticks: input.touch.bid_ticks,
            ask_after_ticks: input.touch.ask_ticks,
            measure: None,
            touch_changed: false,
            point: PointRow { probability: survival, elapsed_seconds: horizon, price: None },
        });
        // The conditional price of every row at this cut's memory.
        if let Some(prices) = &self.point_prices {
            work.charge(rows.len().saturating_mul(prices.response.len()))?;
            for row in rows.iter_mut() {
                let price = prices.price(&self.memory_h, &input.touch, row, row.point.elapsed_seconds)?;
                row.point.price = Some(price);
            }
            // A trade row is two event nodes (final design §5): the touch
            // unchanged after the trade, or changed with it, each with its
            // own service quantity law and price change, split here once for
            // every consumer.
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
                    branch.measure = Some(measure);
                    branch.touch_changed = changed;
                    branch.point.probability *= mass;
                    if let Some(price) = branch.point.price.as_mut() {
                        price.change_ticks = prices.branch_impact[measure].tail(0) + price.carried_ticks;
                    }
                    split.push(branch);
                }
            }
            rows = split;
        } else if rows.iter().any(|row| matches!(row.event, EventTag::AggregateTrade { .. })) {
            // Without the published joint law a trade row cannot be split by
            // its touch outcome, and the touch shifts leave out the changes
            // of trade milliseconds (they belong to the trade's node): an
            // unsplit row would keep every order past a change the law
            // counts nowhere. No path values such a review.
            return Err("Unknown: no published joint law splits the review's trade rows by their touch outcome".into());
        }
        Ok(rows)
    }
}

impl KernelInput<'_> {
    fn validate(&self) -> Result<()> {
        self.mark_variation.validate()?;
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
            || self.touch.bid_ticks >= self.touch.ask_ticks
            || self.touch.mark_ticks.validate().is_err()
            || self.touch.mark_ticks.lower <= 0.0
            || self.touch.mark_floor_ticks <= 0
            || self.touch.margin_mark_atoms <= 0
        {
            return Err("invalid kernel input".into());
        }
        Ok(())
    }
}

/// The hazards of one step with frozen covariates (#407 K1): the analytic
/// Hawkes intensities λ_i(u) = μ_i + Σ_k c_ik e^{−β_k u} at the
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
    /// A bound on the mass the quadrature left out of any one source
    /// (`gauss_kronrod`).
    omitted: f64,
}

impl PointIntegrals {
    /// The integrals over two adjacent segments: their sum.
    fn plus(&self, other: &Self) -> Self {
        Self {
            channels: self.channels.iter().zip(&other.channels).map(|(a, b)| (a.0 + b.0, a.1 + b.1)).collect(),
            shifts: [0, 1].map(|side| (self.shifts[side].0 + other.shifts[side].0, self.shifts[side].1 + other.shifts[side].1)),
            omitted: self.omitted + other.omitted,
        }
    }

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

    /// λ_i(u) of aggregate channel `channel` at `time` from the cut.
    fn rate(&self, channel: usize, time: f64) -> f64 {
        self.baseline[channel] + self.coefficients[channel].iter().zip(&self.beta)
            .map(|(&coefficient, &beta)| coefficient * (-beta * time).exp()).sum::<f64>()
    }

    /// The basis integrals ∫ φ_m S and ∫ u φ_m S over [a, b] with φ_0 = 1,
    /// φ_k = e^{−β_k u}, combined into each source's mass and moment.
    fn integrals(&self, a: f64, b: f64, work: &mut dyn SolverWork) -> Result<PointIntegrals> {
        let decays = self.beta.len();
        // Every basis value is at most S(a), times u ≤ b for the moments.
        let start = self.survival(a);
        let mut scales = vec![start; decays + 1];
        scales.extend(std::iter::repeat_n(start * b, decays + 1));
        let (basis, left_out) = gauss_kronrod(a, b, &scales, work, &mut |time, values: &mut [f64]| {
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
        // The mass left out of a source: its rates times the basis bounds.
        let omitted_of = |baseline: f64, coefficients: &[f64]| baseline * left_out[0]
            + coefficients.iter().enumerate().map(|(k, &coefficient)| coefficient.abs() * left_out[k + 1]).sum::<f64>();
        let omitted = self.baseline.iter().zip(&self.coefficients).map(|(&baseline, row)| omitted_of(baseline, row))
            .chain(self.shift.iter().map(|&rate| omitted_of(rate, &none))).fold(0.0, f64::max);
        Ok(PointIntegrals {
            channels: self.baseline.iter().zip(&self.coefficients)
                .map(|(&baseline, row)| source(baseline, row)).collect(),
            shifts: [source(self.shift[0], &none), source(self.shift[1], &none)],
            omitted,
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
/// whose component c never exceeds scales[c] on [a, b], with a bound on
/// what it leaves out (the second vector). A panel is accepted when the
/// Kronrod–Gauss difference of every component is within the
/// floating-point rounding bound of a 15-term sum of values of that size
/// (15·2ε times the larger of Σ w|f| and the component's scale), or within
/// the resolution binary64 has at all for the result: the larger of
/// MIN_POSITIVE/ε (below it the rounding of the test itself falls into the
/// subnormal range, where a relative test never holds) and ε times the
/// result so far; a panel accepted on that floor leaves its difference in
/// the bound. A panel whose whole integral, at most its width times the
/// scale, is below that resolution is not split: it contributes 0 and its
/// bound. Otherwise it is split, until it can no longer be halved. Work is
/// charged per evaluation, so the solver budget bounds the effort.
fn gauss_kronrod(
    a: f64, b: f64, scales: &[f64], work: &mut dyn SolverWork,
    integrand: &mut dyn FnMut(f64, &mut [f64]),
) -> Result<(Vec<f64>, Vec<f64>)> {
    let dimension = scales.len();
    if !(a.is_finite() && b.is_finite() && a <= b) {
        return Err("invalid point quadrature segment".into());
    }
    let mut total = vec![0.0; dimension];
    let mut omitted = vec![0.0; dimension];
    if a == b {
        return Ok((total, omitted));
    }
    let rounding = KRONROD_NODES.len() as f64 * 2.0 * f64::EPSILON;
    let floor = f64::MIN_POSITIVE / f64::EPSILON;
    let resolution = |total: f64| floor.max(f64::EPSILON * total.abs());
    let mut panels = vec![(a, b)];
    let mut values = vec![0.0; dimension];
    let mut kronrod = vec![0.0; dimension];
    let mut gauss = vec![0.0; dimension];
    let mut magnitude = vec![0.0; dimension];
    while let Some((left, right)) = panels.pop() {
        // The whole panel below the result's resolution: nothing to split.
        if (0..dimension).all(|component| (right - left) * scales[component] <= resolution(total[component])) {
            for component in 0..dimension {
                omitted[component] += (right - left) * scales[component];
            }
            continue;
        }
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
        let relative = (0..dimension).all(|component| {
            (kronrod[component] - gauss[component]).abs() <= rounding * magnitude[component].max(scales[component])
        });
        let resolved = (0..dimension).all(|component| {
            half * (kronrod[component] - gauss[component]).abs() <= resolution(total[component])
        });
        if relative || resolved || center <= left || center >= right {
            for component in 0..dimension {
                total[component] += half * kronrod[component];
                if !relative {
                    omitted[component] += half * (kronrod[component] - gauss[component]).abs();
                }
            }
        } else {
            panels.push((center, right));
            panels.push((left, center));
        }
    }
    Ok((total, omitted))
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

#[cfg(test)]
mod cycle_row_tests {
    use super::{
        ContinuationLot, QueueContinuationRemoval, QueueEventRow, ServicePmf, cycle_branch, queue_continuation,
    };

    fn row(probability: f64, elapsed: f64, change: f64, carried: f64, trade: Option<(i8, usize)>, touch_changed: bool,
        shift: Option<(i8, bool)>) -> QueueEventRow {
        QueueEventRow {
            probability, elapsed_seconds: elapsed, support_upper_seconds: 2.0 * elapsed, price_change_ticks: change,
            carried_ticks: carried, trade, touch_changed, shift,
        }
    }

    /// The bin sums published with the tables give, for a quantity law of
    /// the same bins but other masses (another cut's class law), bit for
    /// bit the convolution of the tables themselves.
    #[test]
    fn bin_sums_read_as_the_convolution() {
        let rows = [
            row(0.08, 0.30, -1.0, 0.0, None, true, Some((1, false))),
            row(0.07, 0.25, 1.0, 0.0, None, true, Some((-1, true))),
            row(0.06, 0.20, 0.5, 0.0, None, true, Some((1, true))),
            row(0.05, 0.35, -0.5, 0.0, None, true, Some((-1, false))),
            row(0.12, 0.15, 0.0, 0.4, Some((-1, 0)), true, Some((1, false))),
            row(0.10, 0.40, 0.0, -0.3, Some((1, 1)), true, Some((-1, true))),
            row(0.20, 0.10, 0.0, 0.2, Some((-1, 1)), false, None),
            row(0.17, 0.05, 0.0, -0.1, Some((1, 0)), false, None),
            row(0.15, 0.50, 0.25, 0.0, None, false, None),
        ];
        let pmfs = vec![
            ServicePmf { zero: 0.2, bins: vec![(1, 2, 0.15), (3, 5, 0.1)], tail: Some((6, 0.1, 0.5)) },
            ServicePmf { zero: 0.1, bins: vec![(1, 1, 0.3), (2, 4, 0.1)], tail: Some((5, 0.15, 0.6)) },
        ];
        let impacts: Vec<ServicePmf> = pmfs.iter().map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { -1.5 })).collect();
        let abs: Vec<ServicePmf> = pmfs.iter().map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { 1.5 })).collect();
        let removal = QueueContinuationRemoval {
            per_lot_rates: [0.3, 0.4], ahead_odds: 1.5, level_lots: [8, 10], own_lots: 3, position_limits: [40, 40],
        };
        let mut work = usize::MAX / 4;
        let solved = queue_continuation(
            &rows, 0.3, &[], &[], &[], &[], [&[], &[]], &pmfs, &impacts, &abs, &removal, None, &mut work,
        ).unwrap();
        let mut checked = 0;
        for side in &solved.sides {
            let nodes = (side.calendar_base - super::WINDOWS) / super::WINDOW_TABLES;
            assert!(nodes > 0 && !side.reads.is_empty());
            for (measure, reads) in &side.reads {
                let tables = side.tables(*measure).unwrap();
                let cut = pmfs[*measure].weighted(|k| 1.0 / (1.0 + k as f64));
                for x in 1..=reads.positions as i64 {
                    for table in 0..tables.len() {
                        let Some(slot) = super::BinReads::slot(table, nodes) else { continue };
                        for law in [&cut, &impacts[*measure]] {
                            let direct = law.convolve(&tables[table], x, x - 1).unwrap();
                            assert_eq!(reads.convolve(law, slot, x).to_bits(), direct.to_bits(), "x {x} table {table}");
                            assert_eq!(side.convolve(*measure, tables, law, table, x).unwrap().to_bits(), direct.to_bits());
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert!(checked > 1000, "{checked}");
    }

    /// Every class of first row against the whole tables: the rows'
    /// branches mix into the cycle the tables give (`row_step`,
    /// `cycle_branch`), on both sides and over positions with removal.
    #[test]
    fn rows_mix_into_the_whole_cycle() {
        let rows = [
            row(0.08, 0.30, -1.0, 0.0, None, true, Some((1, false))),
            row(0.07, 0.25, 1.0, 0.0, None, true, Some((-1, true))),
            row(0.06, 0.20, 0.5, 0.0, None, true, Some((1, true))),
            row(0.05, 0.35, -0.5, 0.0, None, true, Some((-1, false))),
            row(0.12, 0.15, 0.0, 0.4, Some((-1, 0)), true, Some((1, false))),
            row(0.10, 0.40, 0.0, -0.3, Some((1, 1)), true, Some((-1, true))),
            row(0.20, 0.10, 0.0, 0.2, Some((-1, 1)), false, None),
            row(0.17, 0.05, 0.0, -0.1, Some((1, 0)), false, None),
            row(0.15, 0.50, 0.25, 0.0, None, false, None),
        ];
        assert!((rows.iter().map(|row| row.probability).sum::<f64>() - 1.0).abs() < 1e-12);
        let pmfs = vec![
            ServicePmf { zero: 0.2, bins: vec![(1, 2, 0.15), (3, 5, 0.1)], tail: Some((6, 0.1, 0.5)) },
            ServicePmf { zero: 0.1, bins: vec![(1, 1, 0.3), (2, 4, 0.1)], tail: Some((5, 0.15, 0.6)) },
        ];
        let impacts: Vec<ServicePmf> = pmfs.iter().map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { -1.5 })).collect();
        let abs: Vec<ServicePmf> = pmfs.iter().map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { 1.5 })).collect();
        let removal = QueueContinuationRemoval {
            per_lot_rates: [0.3, 0.4], ahead_odds: 1.5, level_lots: [8, 10], own_lots: 3, position_limits: [24, 24],
        };
        let mut work = usize::MAX / 4;
        let solved = queue_continuation(
            &rows, 0.0, &[], &[], &[], &[], [&[], &[]], &pmfs, &impacts, &abs, &removal, None, &mut work,
        ).unwrap();
        let (queue, lots) = (5_i64, 3_usize);
        let flown: Vec<(f64, f64)> = (1..=lots).map(|j| (0.4 - 0.05 * j as f64, 0.03 * j as f64)).collect();
        let margins = [0.0, 1.0, 1.1, 1.25];
        for side in [-1_i8, 1] {
            let table = &solved.sides[usize::from(side > 0)];
            for x in 1..=20 {
                let whole = table.lot(x).unwrap();
                assert!(whole.fill > 0.0 && whole.fill < 1.0 && whole.recede > 0.0 && whole.mark != 0.0);
                let mut mixed = ContinuationLot::default();
                for row in &rows {
                    mixed.add(&table.row_step(row, side, x, &removal, &pmfs, &impacts, &mut work).unwrap(), row.probability);
                }
                for (name, ours, theirs) in [
                    ("W", mixed.fill, whole.fill), ("C", mixed.mark, whole.mark), ("F", mixed.fill_seconds, whole.fill_seconds),
                    ("D", mixed.rest_seconds, whole.rest_seconds), ("R", mixed.recede, whole.recede),
                    ("C_R", mixed.recede_mark, whole.recede_mark),
                ] {
                    assert!((ours - theirs).abs() <= 1e-12 * theirs.abs().max(1.0), "side {side} x {x} {name}: {ours} vs {theirs}");
                }
            }
            let steps = |row: Option<&QueueEventRow>| -> Vec<ContinuationLot> {
                (1..=lots as i64).map(|j| match row {
                    Some(row) => table.row_step(row, side, queue + j, &removal, &pmfs, &impacts, &mut usize::MAX.clone()).unwrap(),
                    None => table.lot(queue + j).unwrap(),
                }).collect()
            };
            let whole = cycle_branch(1.0, &steps(None), &flown, 0.02, 0.7, 1.3, &margins);
            let branches: Vec<_> = rows.iter()
                .map(|row| cycle_branch(row.probability, &steps(Some(row)), &flown, 0.02, 0.7, 1.3, &margins)).collect();
            let mix = |field: &dyn Fn(&super::CycleRow) -> f64| branches.iter().map(|row| row.probability * field(row)).sum::<f64>();
            let close = |ours: f64, theirs: f64| (ours - theirs).abs() <= 1e-12 * theirs.abs().max(1.0);
            assert!(close(mix(&|row| row.profit), whole.profit), "side {side} profit");
            assert!(close(mix(&|row| row.requests), whole.requests), "side {side} requests");
            assert!(close(mix(&|row| row.capital_seconds), whole.capital_seconds), "side {side} capital");
            for j in 0..lots {
                assert!(close(mix(&|row| row.reach[j]), whole.reach[j]), "side {side} reach {j}");
                assert!(close(mix(&|row| row.rest[j]), whole.rest[j]), "side {side} rest {j}");
            }
        }
    }

    /// The greedy allocation is the least total over every joint law of
    /// the support (`ReferenceCycle::worst`), against random feasible ones:
    /// rows' accepted masses, the rejected share inside its support and its
    /// receipts any part of the settlement clock of that mass.
    #[test]
    fn the_greedy_allocation_is_the_least() {
        use super::{CycleRow, ReferenceCycle, RejectionLaw};
        let branch = |probability: f64| CycleRow {
            probability, reach: vec![0.5], rest: vec![1.0], profit: 0.0, requests: 1.0, capital_seconds: 0.0,
        };
        let cycle = ReferenceCycle {
            side: 1, rows: vec![branch(0.2), branch(0.3), branch(0.5)],
            rejection: RejectionLaw {
                share: super::Interval::new(0.1, 0.45).unwrap(),
                clock: vec![(0.0, 0.1, 0.3), (0.1, 0.4, 0.3), (0.4, 1.5, 0.4)], tail: (0.0, 1.5, None), fixed: false, margin: 1.0,
            },
            window_seconds: 1.0, truncated: Vec::new(),
        };
        let accepted = [(0.0, 2.0), (0.0, -1.0), (0.0, 0.5)];
        let rejected = (0.0, 0.25);
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut uniform = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        for per_second in [-0.8, 0.0, 0.6] {
            let mut work = usize::MAX / 4;
            let greedy = cycle.worst(&accepted, rejected, per_second, 0.0, &mut work).unwrap();
            let total = |accepted_mass: &[f64], rejected_mass: f64, seconds: f64| -> f64 {
                accepted_mass.iter().zip(&accepted).map(|(mass, value)| mass * value.1).sum::<f64>()
                    + rejected_mass * rejected.1 + per_second * seconds
            };
            let least = total(&greedy.accepted, greedy.rejected, greedy.rejected_seconds);
            let rejected_mass: f64 = cycle.rows.iter().zip(&greedy.accepted).map(|(row, mass)| row.probability - mass).sum();
            assert!((rejected_mass - greedy.rejected).abs() < 1e-12);
            assert!((0.1 - 1e-12..=0.45 + 1e-12).contains(&greedy.rejected), "{per_second}: {greedy:?}");
            for _ in 0..20_000 {
                let share = 0.1 + 0.35 * uniform();
                // Rows: rejected masses in their capacities summing to `share`.
                let mut left = share;
                let mut masses: Vec<f64> = cycle.rows.iter().map(|row| row.probability).collect();
                let mut order = [0usize, 1, 2];
                order.sort_by(|_, _| if uniform() < 0.5 { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater });
                for (index, &row) in order.iter().enumerate() {
                    let take = if index == 2 { left.min(masses[row]) } else { (uniform() * masses[row]).min(left) };
                    masses[row] -= take;
                    left -= take;
                }
                if left > 1e-12 {
                    continue;
                }
                // Receipts: any part of the clock of mass `share`, anywhere inside each atom.
                let clock = &cycle.rejection.clock;
                let mut used: Vec<f64> = clock.iter().map(|&(_, _, mass)| uniform() * mass).collect();
                let mut placed: f64 = used.iter().sum();
                if placed > share {
                    used.iter_mut().for_each(|part| *part *= share / placed);
                    placed = share;
                }
                for (part, &(_, _, mass)) in used.iter_mut().zip(clock) {
                    let take = (mass - *part).min(share - placed);
                    *part += take;
                    placed += take;
                }
                let seconds: f64 = used.iter().zip(clock).map(|(part, &(lo, hi, _))| part * (lo + (hi - lo) * uniform())).sum();
                assert!(total(&masses, placed, seconds) >= least - 1e-12, "{per_second}: {masses:?} {placed} {seconds} below {least}");
            }
        }
    }
}

#[cfg(test)]
mod calendar_collocation_tests {
    use super::{
        CAL_FILL, CAL_IMPROVE, CAL_KINDS, CAL_RECEDE, CAL_REST, CalendarGrid, CalendarPiece, QueueContinuationRemoval,
        QueueEventRow, ServicePmf, StepTimeLaw, calendar_collocation, queue_continuation,
    };

    fn row(probability: f64, elapsed: f64, change: f64, carried: f64, trade: Option<(i8, usize)>, touch_changed: bool,
        shift: Option<(i8, bool)>) -> QueueEventRow {
        QueueEventRow {
            probability, elapsed_seconds: elapsed, support_upper_seconds: f64::INFINITY, price_change_ticks: change,
            carried_ticks: carried, trade, touch_changed, shift,
        }
    }

    /// P(Γ(k, 1) ≤ y) for integer k ≥ 1: 1 − e^{−y} Σ_{i<k} yⁱ/i!.
    fn gamma_cdf(k: usize, y: f64) -> f64 {
        let (mut term, mut sum) = (1.0_f64, 0.0_f64);
        for i in 0..k {
            sum += term;
            term *= y / (i + 1) as f64;
        }
        (1.0 - (-y).exp() * sum).max(0.0)
    }

    /// A Poisson step law of total rate `rate`: every row's density is its
    /// probability times rate·e^{−rate·t}.
    fn poisson<R>(rows: &[QueueEventRow], rate: f64, run: impl FnOnce(&StepTimeLaw<'_>) -> R) -> R {
        let survival = |t: f64| (-rate * t).exp();
        let density = |t: f64, out: &mut Vec<CalendarPiece>| -> crate::Result<()> {
            for (index, row) in rows.iter().enumerate() {
                out.push(CalendarPiece {
                    row: index, mass: row.probability * rate * (-rate * t).exp(), seconds: t,
                    change_ticks: row.price_change_ticks, carried_ticks: row.carried_ticks,
                });
            }
            Ok(())
        };
        run(&StepTimeLaw {
            scale: 1.0 / rate, horizon: f64::INFINITY, rate_bound: rate, change_bound: 2.0,
            survival: &survival, density: &density, atoms: Vec::new(),
        })
    }

    /// Without removal and with one lot per serving trade the truncated
    /// law is in closed form: with λ the serving rate and μ = λ + the
    /// own-side changes' rate, the lot at x fills by v with
    /// (λ/μ)ˣ P(Γ(x, μ) ≤ v), ends by v on an improving change with
    /// Σ_{k<x} (λ_I/μ)(λ/μ)ᵏ P(Γ(k + 1, μ) ≤ v), and rests
    /// Σ_{k<x} λᵏ/μ^{k+1} P(Γ(k + 1, μ) ≤ v) seconds. The collocation's
    /// error bound holds against it and falls spectrally with the order.
    #[test]
    fn collocation_meets_the_closed_form_within_its_bound() {
        let rate = 4.0;
        let (serve, leave, improve, recede) = (0.35, 0.40, 0.10, 0.15);
        let rows = [
            row(serve, 1.0 / rate, 0.0, 0.2, Some((-1, 0)), false, None),
            row(leave, 1.0 / rate, 0.25, 0.25, Some((1, 1)), false, None),
            row(improve, 1.0 / rate, 0.5, 0.5, None, true, Some((1, true))),
            row(recede, 1.0 / rate, -1.0, -1.0, None, true, Some((1, false))),
        ];
        let pmfs = vec![
            ServicePmf { zero: 0.0, bins: vec![(1, 1, 1.0)], tail: None },
            ServicePmf { zero: 0.0, bins: vec![(1, 1, 1.0)], tail: None },
        ];
        let impacts: Vec<ServicePmf> = pmfs.iter().map(|pmf| pmf.weighted(|_| 0.5)).collect();
        let removal = QueueContinuationRemoval { per_lot_rates: [0.0, 0.0], ahead_odds: 1.0, level_lots: [8, 8], own_lots: 3, position_limits: [12, 12] };
        let (lambda, mu) = (serve * rate, (serve + improve + recede) * rate);
        let last = 30.0;
        let mut bounds = Vec::new();
        for order in [8_usize, 16, 32] {
            let mut work = usize::MAX / 4;
            let tables = poisson(&rows, rate, |time| {
                let grid = CalendarGrid::new(time.scale, vec![0.0, last], order, 0).unwrap();
                calendar_collocation(1, &rows, time, &grid, &pmfs, &impacts, &impacts, &removal, 12, None, &mut work).unwrap()
            });
            assert_eq!(tables.positions, 12);
            let (mut worst, mut bound) = (0.0_f64, 0.0_f64);
            for x in 1..=12_i64 {
                let (error, limit_error) = tables.error(x).unwrap();
                let whole = tables.limit(x).unwrap();
                let ratio = (lambda / mu).powi(x as i32);
                assert!((whole[CAL_FILL] - ratio).abs() <= limit_error[CAL_FILL] + 1e-13, "limit x {x}: {} against {ratio}", whole[CAL_FILL]);
                for step in 1..=400 {
                    let v = last * (f64::from(step) / 400.0).powi(3);
                    let value = tables.at(v, x).unwrap();
                    let fill = ratio * gamma_cdf(x as usize, mu * v);
                    let (mut ended, mut rest) = (0.0, 0.0);
                    for k in 0..x as usize {
                        let reached = (lambda / mu).powi(k as i32) * gamma_cdf(k + 1, mu * v);
                        ended += improve * rate / mu * reached;
                        rest += reached / mu;
                    }
                    for (kind, truth) in [(CAL_FILL, fill), (CAL_IMPROVE, ended), (CAL_RECEDE, ended * recede / improve), (CAL_REST, rest)] {
                        let off = (value[kind] - truth).abs();
                        assert!(off <= error[kind] + 1e-13, "order {order} x {x} v {v} kind {kind}: off {off:e}, bound {:e}", error[kind]);
                        if kind != CAL_REST {
                            worst = worst.max(off);
                        }
                    }
                }
                bound = bound.max(error[CAL_FILL]).max(error[CAL_IMPROVE]).max(error[CAL_RECEDE]);
            }
            eprintln!("order {order}: true error {worst:.2e}, bound {bound:.2e}");
            bounds.push((worst, bound));
        }
        // Spectral: each doubling of the order gains orders of magnitude.
        assert!(bounds[1].1 < bounds[0].1 / 30.0 && bounds[2].1 < bounds[1].1 / 30.0, "{bounds:?}");
        assert!(bounds[2].1 < 1e-6, "{bounds:?}");
    }

    /// Against the node brackets (the method it replaces), on a law with
    /// removal, two serving measures, trades that move the touch and price
    /// marks: at the brackets' own nodes every monotone kind lies within
    /// its bracket to the collocation's bound, and that bound is far below
    /// the brackets' half width.
    #[test]
    fn collocation_lies_within_the_node_brackets() {
        let rate = 5.0;
        let rows = [
            row(0.08, 1.0 / rate, -1.0, 0.0, None, true, Some((1, false))),
            row(0.07, 1.0 / rate, 1.0, 0.0, None, true, Some((-1, true))),
            row(0.06, 1.0 / rate, 0.5, 0.0, None, true, Some((1, true))),
            row(0.05, 1.0 / rate, -0.5, 0.0, None, true, Some((-1, false))),
            row(0.12, 1.0 / rate, 0.0, 0.4, Some((-1, 0)), true, Some((1, false))),
            row(0.10, 1.0 / rate, 0.0, -0.3, Some((1, 1)), true, Some((-1, true))),
            row(0.20, 1.0 / rate, 0.0, 0.2, Some((-1, 1)), false, None),
            row(0.17, 1.0 / rate, 0.0, -0.1, Some((1, 0)), false, None),
            row(0.15, 1.0 / rate, 0.25, 0.25, None, false, None),
        ];
        let pmfs = vec![
            ServicePmf { zero: 0.2, bins: vec![(1, 2, 0.15), (3, 5, 0.1)], tail: Some((6, 0.1, 0.5)) },
            ServicePmf { zero: 0.1, bins: vec![(1, 1, 0.3), (2, 4, 0.1)], tail: Some((5, 0.15, 0.6)) },
        ];
        let impacts: Vec<ServicePmf> = pmfs.iter().map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { -1.5 })).collect();
        let abs: Vec<ServicePmf> = pmfs.iter().map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { 1.5 })).collect();
        let removal = QueueContinuationRemoval {
            per_lot_rates: [0.3, 0.4], ahead_odds: 1.5, level_lots: [8, 10], own_lots: 3, position_limits: [30, 30],
        };
        let last = 6.0;
        let order = 24;
        let mut work = usize::MAX / 4;
        let tables = poisson(&rows, rate, |time| {
            let grid = CalendarGrid::new(time.scale, vec![0.0, last], order, 0).unwrap();
            [-1_i8, 1].map(|side| calendar_collocation(side, &rows, time, &grid, &pmfs, &impacts, &abs, &removal, 30, None, &mut work).unwrap())
        });
        // The brackets on a doubling grid to the same last time, each row's
        // pieces at a node with their exact masses and mean times.
        let nodes: Vec<f64> = (0..8).map(|g| last / f64::from(1 << (7 - g))).collect();
        let mut pieces = Vec::new();
        for (g, &v) in nodes.iter().enumerate() {
            let mut cuts: Vec<f64> = std::iter::once(0.0).chain(nodes[..=g].iter().copied()).map(|node| v - node).collect();
            cuts.sort_by(f64::total_cmp);
            let mut node = Vec::new();
            for pair in cuts.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let mass = (-rate * a).exp() - (-rate * b).exp();
                let mean = ((a + 1.0 / rate) * (-rate * a).exp() - (b + 1.0 / rate) * (-rate * b).exp()) / mass;
                for (index, row) in rows.iter().enumerate() {
                    node.push(CalendarPiece {
                        row: index, mass: row.probability * mass, seconds: mean,
                        change_ticks: row.price_change_ticks, carried_ticks: row.carried_ticks,
                    });
                }
            }
            pieces.push(node);
        }
        let bracketed = queue_continuation(
            &rows, 0.0, &nodes, &pieces, &vec![0.0; nodes.len()], &vec![[1.0, 1.0]; nodes.len()], [&[], &[]],
            &pmfs, &impacts, &abs, &removal, None, &mut work,
        ).unwrap();
        let (mut bound, mut half) = (0.0_f64, 0.0_f64);
        for (index, table) in tables.iter().enumerate() {
            assert_eq!(table.positions, 30);
            for x in 1..=30_i64 {
                let (error, _) = table.error(x).unwrap();
                for (g, &v) in nodes.iter().enumerate() {
                    let [low, high] = bracketed.sides[index].calendar_bracket(g + 1, x).unwrap();
                    let value = table.at(v, x).unwrap();
                    for kind in [CAL_FILL, CAL_REST, CAL_IMPROVE, CAL_RECEDE] {
                        assert!(low[kind] - error[kind] - 1e-12 <= value[kind] && value[kind] <= high[kind] + error[kind] + 1e-12,
                            "side {index} x {x} node {g} kind {kind}: {} outside [{}, {}] by more than {:e}", value[kind], low[kind], high[kind], error[kind]);
                        if kind != CAL_REST {
                            half = half.max((high[kind] - low[kind]) / 2.0);
                        }
                    }
                }
                for kind in 0..CAL_KINDS {
                    assert!(error[kind].is_finite() && error[kind] >= 0.0);
                }
                bound = bound.max(error[CAL_FILL]).max(error[CAL_IMPROVE]).max(error[CAL_RECEDE]);
            }
        }
        eprintln!("collocation bound {bound:.2e}, bracket half width {half:.2e}");
        assert!(bound < half / 100.0, "bound {bound:e} against the half width {half:e}");
    }
}
