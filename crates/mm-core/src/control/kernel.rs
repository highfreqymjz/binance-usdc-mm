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
        let spread = self.touch.spread_ticks();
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
            work.charge(prices.response.len())?;
            let price = prices.price(&self.kernel.memory_h, &self.touch, row, point.elapsed_seconds)?;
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

    /// (T(x), I(x)) at x = ⌈threshold⌉ on `channel`: P(S ≥ x) and
    /// E[d(S) + ḡ(S)e; S ≥ x] (ticks) of one aggregate trade's quantity
    /// (#407 K1/K4), from one evaluation of the threshold. With a row's
    /// `carried_ticks` k they give E[ΔM̃ · 1{S ≥ x}] = I + k·T.
    pub(super) fn point_service(&self, channel: usize, threshold: f64) -> Result<(f64, f64)> {
        let quantities = self.kernel.quantity_laws.get(channel).ok_or("point service channel outside the market law")?;
        let x = service_threshold(threshold, 0)?;
        Ok((quantities.point_tail(x), self.impact_pmf(channel)?.tail(x.max(1))))
    }

    /// The quantity law of `channel` weighted by the class mark
    /// d(S) + ḡ(S)e, for convolutions over the trade's quantity.
    pub(super) fn impact_pmf(&self, channel: usize) -> Result<&ServicePmf> {
        self.kernel.point_prices.as_ref().and_then(|prices| prices.impact.get(channel))
            .ok_or_else(|| "Unknown: no conditional price response by quantity for this channel".into())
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
    pub(crate) fn queue_service_law(
        &mut self, in_flight_seconds: f64, calendar_seconds: &[f64], work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueServiceLaw>> {
        if let Some(law) = self.queue_law.as_ref()
            .filter(|law| law.in_flight_seconds == in_flight_seconds && law.calendar_seconds == calendar_seconds)
        {
            return Ok(std::sync::Arc::clone(law));
        }
        let rows = self.live_point_rows(work)?;
        let expected_seconds = rows.iter().map(|row| row.probability * row.elapsed_seconds).sum();
        let events = rows.iter().map(|row| QueueEventRow {
            probability: row.probability,
            elapsed_seconds: row.elapsed_seconds,
            support_lower_seconds: row.support_lower_seconds,
            support_upper_seconds: row.support_upper_seconds,
            price_change_ticks: row.price_change_ticks,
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
            calendar_seconds: calendar_seconds.to_vec(),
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
            .ok_or("Unknown: the queue continuation has no conditional price response by quantity")?.impact;
        let solved = queue_continuation(
            &law.events, law.in_flight_seconds, &law.calendar_seconds, &self.kernel.quantity_laws, impacts, work,
        )?;
        let charged = budget.saturating_sub(work.remaining());
        static LAST_LOG_SECONDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now_seconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs());
        if now_seconds.saturating_sub(LAST_LOG_SECONDS.load(std::sync::atomic::Ordering::Relaxed)) >= 60 {
            LAST_LOG_SECONDS.store(now_seconds, std::sync::atomic::Ordering::Relaxed);
            eprintln!("queue continuation: positions ask {} bid {}, duration {:.3} s, own-touch change per event ask {:?} bid {:?} (improve, recede), {} in-flight windows to {:.4} s, {} calendar nodes, solve {:.2} ms, work {charged}",
                solved.sides[0].positions, solved.sides[1].positions, solved.duration_seconds,
                solved.sides[0].ends, solved.sides[1].ends, solved.windows.len() - 1, law.in_flight_seconds,
                law.calendar_seconds.len(), started.elapsed().as_secs_f64() * 1e3);
        }
        Ok(law.continuation.install(std::sync::Arc::new(solved)))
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
/// The tables of each calendar node, after the in-flight windows: the
/// lot's Keep law truncated at the node (`queue_continuation`).
const CAL_FILL: usize = 0;
const CAL_MARK: usize = 1;
const CAL_REST: usize = 2;
const CAL_IMPROVE: usize = 3;
const CAL_RECEDE: usize = 4;
const CAL_RECEDE_MARK: usize = 5;
const CALENDAR: usize = 6;

/// One calendar node v of `queue_continuation`: the rows whose event falls
/// by v, by the node their remaining time v − t falls to (linear between
/// adjacent nodes), as the truncated recursion reads them.
struct CalendarNode {
    /// Mass of the own-side changes by v: improving, receding, and the
    /// receding ones times their price change.
    improve: f64,
    recede: f64,
    recede_mark: f64,
    /// Σ w·t over the events by v and Σ w·v over the later ones: the lot's
    /// resting time to min(event, v) of the first event.
    seconds: f64,
    /// (mass, mass × change) of the rows that leave the lot where it is, by
    /// node of the remaining time.
    leave: Vec<(f64, f64)>,
    /// Per serving channel: (mass, mass × carried) of its rows by v, and by
    /// node of the remaining time.
    serve_direct: Vec<[f64; 2]>,
    serve: Vec<Vec<[f64; 2]>>,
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
///   A_g(x)  P(the lot fills by v_g before an own-side change),
///   C_g(x)  E[price change from the start to that fill; it],
///   D_g(x)  E[min(time the lot rests, v_g)],
///   E^I_g(x), E^R_g(x)  P(an improving / receding own-side change by v_g
///           finds the lot unfilled),
///   C^R_g(x) E[price change from the start through that receding change; it].
/// The lot is still resting at v_g with 1 − A − E^I − E^R. The event times
/// form the renewal process of the same rows: each row's time is the law
/// on its support [a, b] with the row's mass and conditional mean, as two
/// atoms at a and b (an atom at a counts by v when a < v, one at b when
/// b ≤ v: the bucket's open and closed ends), and a value at the remaining
/// time v − t is read linearly between adjacent nodes (v_0 = 0, where every
/// table is 0). With, for node g, the counted atoms (t, w) by row class and
/// by the node their remaining time falls to:
///   A_g(x) = Σ_serving w [T(x) + (p ∗ A_{v−t})(x)] + Σ_leaving w A_{v−t}(x),
///   E^I_g(x) = Σ_improving w + Σ_serving w (p ∗ E^I_{v−t})(x) + Σ_leaving w E^I_{v−t}(x),
///   D_g(x) = Σ_counted w t + Σ_later w v_g + Σ_serving w (p ∗ D_{v−t})(x) + Σ_leaving w D_{v−t}(x),
/// E^R like E^I, and C, C^R carry the row's change as C and C_R do above.
/// A row whose remaining time falls in (v_{g−1}, v_g] enters its own node's
/// equation, solved as p₀ is. As x → ∞ (a lot no trade reaches) A and C
/// are 0 and E, D, C^R are the limits of the same recursion with every
/// trade leaving the lot where it is; each node's tables end where A and C
/// are below precision and E, D, C^R within it of those limits. Declared
/// approximation: the two-atom law of an event inside its time bucket and
/// the linear reading between nodes; at a node that is a bucket boundary,
/// the first event's law is exact (a deterministic step of 1 s has no mass
/// by 0.5 s; an Exp(1) step has 1 − e^{−0.5} by the boundary 0.5 s).
fn queue_continuation(
    rows: &[QueueEventRow], in_flight_seconds: f64, calendar: &[f64], quantity_laws: &[AggregateQuantityLaw],
    impacts: &[ServicePmf], work: &mut dyn SolverWork,
) -> Result<QueueContinuationLaw> {
    if calendar.iter().any(|seconds| !(seconds.is_finite() && *seconds > 0.0))
        || calendar.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err("invalid queue continuation calendar".into());
    }
    let months = calendar.len();
    let cal: Vec<f64> = std::iter::once(0.0).chain(calendar.iter().copied()).collect();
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
    let base = WINDOWS + 2 * nodes;
    let tables = base + CALENDAR * months;
    // What each table's stopping rule waits for: a probability or a time
    // that falls to zero, a price change that settles at its limit, or a
    // table that is within a probability of its limit (`Limit`).
    #[derive(PartialEq)]
    enum Precision { Probability, Seconds, Mark, Limit }
    let precision = |table: usize| -> Precision {
        match table {
            FILL => Precision::Probability,
            FILL_SECONDS => Precision::Seconds,
            REST_SECONDS | RECEDE_MARK => Precision::Limit,
            MARK => Precision::Mark,
            table if table < base => if (table - WINDOWS) % 2 == 0 { Precision::Probability } else { Precision::Mark },
            table => match (table - base) % CALENDAR {
                CAL_FILL => Precision::Probability,
                CAL_MARK => Precision::Mark,
                _ => Precision::Limit,
            },
        }
    };
    work.charge(rows.len().saturating_mul(2 * nodes + 2 * months))?;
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
        // (channel, mass, mass × k, mass × time) of the serving rows.
        let mut channels: Vec<(usize, f64, f64, f64)> = Vec::new();
        let (mut idle_mark, mut idle_seconds) = (0.0, 0.0);
        let (mut improve, mut recede, mut recede_mark) = (0.0, 0.0, 0.0);
        for row in rows {
            if let Some(receding) = ends(row) {
                if receding {
                    recede += row.probability;
                    recede_mark += row.probability * row.price_change_ticks;
                } else {
                    improve += row.probability;
                }
            } else if let Some(channel) = serves(row) {
                if channel >= quantity_laws.len() {
                    return Err("queue service channel outside the market law".into());
                }
                let add = (row.probability, row.probability * row.carried_ticks, row.probability * row.elapsed_seconds);
                match channels.iter_mut().find(|entry| entry.0 == channel) {
                    Some(entry) => {
                        entry.1 += add.0;
                        entry.2 += add.1;
                        entry.3 += add.2;
                    }
                    None => channels.push((channel, add.0, add.1, add.2)),
                }
            } else {
                idle_mark += row.probability * row.price_change_ticks;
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
        let totals: Vec<f64> = channels.iter().map(|&(channel, ..)| impacts[channel].tail(1)).collect();
        let passing_mark = idle_mark + channels.iter().zip(&totals)
            .map(|(&(_, mass, carried, _), impact)| mass * impact + carried).sum::<f64>();
        let mut beyond = vec![0.0; tables];
        beyond[REST_SECONDS] = beyond_rest;
        beyond[RECEDE_MARK] = (recede_mark + share * passing_mark) / terminal;
        // In-flight windows: per window g, the rows inside it by the window
        // their remaining time falls to. `leave[g][h]`: (mass, mass × change)
        // of the rows that leave the order where it is; `serve[g][channel]`:
        // their (mass, mass × k) in total and by remaining window.
        let mut leave = vec![vec![(0.0_f64, 0.0_f64); nodes + 1]; nodes + 1];
        let mut serve = vec![vec![([0.0_f64; 2], vec![[0.0_f64; 2]; nodes + 1]); channels.len()]; nodes + 1];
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
                        let masses = [row.probability, row.probability * row.carried_ticks];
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
                        leave[g][node].1 += weight * row.probability * row.price_change_ticks;
                    },
                }
            }
            if !(leave[g][g].0 < 1.0) {
                return Err("Unknown: a queue in-flight window has no event that moves it".into());
            }
        }
        // Calendar nodes: the counted atoms of every row, by class and by
        // the node their remaining time falls to.
        let mut calendar_nodes = Vec::with_capacity(months);
        for g in 1..=months {
            let v = cal[g];
            let mut node = CalendarNode {
                improve: 0.0, recede: 0.0, recede_mark: 0.0, seconds: 0.0,
                leave: vec![(0.0, 0.0); g + 1],
                serve_direct: vec![[0.0; 2]; channels.len()],
                serve: vec![vec![[0.0; 2]; g + 1]; channels.len()],
            };
            for row in rows {
                let (low, high) = (row.support_lower_seconds, row.support_upper_seconds);
                // (time, weight, counted by v) of the row's two atoms.
                let atoms = if high > low {
                    let upper = row.probability * (row.elapsed_seconds - low) / (high - low);
                    [(low, row.probability - upper, low < v), (high, upper, high <= v)]
                } else {
                    [(high, row.probability, high <= v), (high, 0.0, false)]
                };
                for (time, weight, counted) in atoms {
                    if weight <= 0.0 {
                        continue;
                    }
                    if !counted {
                        node.seconds += weight * v;
                        continue;
                    }
                    node.seconds += weight * time;
                    let remaining = v - time;
                    let at = cal[..=g].partition_point(|&node| node <= remaining) - 1;
                    let split = if at == g {
                        [(g, 1.0), (g, 0.0)]
                    } else {
                        let upper = (remaining - cal[at]) / (cal[at + 1] - cal[at]);
                        [(at, 1.0 - upper), (at + 1, upper)]
                    };
                    if let Some(receding) = ends(row) {
                        if receding {
                            node.recede += weight;
                            node.recede_mark += weight * row.price_change_ticks;
                        } else {
                            node.improve += weight;
                        }
                    } else if let Some(channel) = serves(row) {
                        let index = channels.iter().position(|entry| entry.0 == channel)
                            .ok_or("queue calendar lost its serving channel")?;
                        node.serve_direct[index][0] += weight;
                        node.serve_direct[index][1] += weight * row.carried_ticks;
                        for (h, share) in split {
                            node.serve[index][h][0] += share * weight;
                            node.serve[index][h][1] += share * weight * row.carried_ticks;
                        }
                    } else {
                        for (h, share) in split {
                            node.leave[h].0 += share * weight;
                            node.leave[h].1 += share * weight * row.price_change_ticks;
                        }
                    }
                }
            }
            if !(node.leave[g].0 < 1.0) {
                return Err("Unknown: a queue calendar node has no event that moves it".into());
            }
            calendar_nodes.push(node);
        }
        // The limits as x → ∞: every trade leaves the lot where it is.
        let mut limits = vec![[0.0_f64; CALENDAR]; months + 1];
        for g in 1..=months {
            let node = &calendar_nodes[g - 1];
            let passing = |h: usize| -> (f64, f64) {
                let mut mass = node.leave[h].0;
                let mut change = node.leave[h].1;
                for (at, serve) in node.serve.iter().enumerate() {
                    mass += serve[h][0];
                    change += serve[h][0] * totals[at] + serve[h][1];
                }
                (mass, change)
            };
            let (mut improve, mut recede, mut rest) = (node.improve, node.recede, node.seconds);
            let mut recede_mark = node.recede_mark;
            for h in 1..g {
                let (mass, change) = passing(h);
                improve += mass * limits[h][CAL_IMPROVE];
                recede += mass * limits[h][CAL_RECEDE];
                rest += mass * limits[h][CAL_REST];
                recede_mark += mass * limits[h][CAL_RECEDE_MARK] + change * limits[h][CAL_RECEDE];
            }
            let (mass, change) = passing(g);
            let own = 1.0 - mass;
            if !(own > 0.0) {
                return Err("Unknown: a queue calendar node has no event that moves it".into());
            }
            limits[g][CAL_IMPROVE] = (improve / own).clamp(0.0, 1.0);
            limits[g][CAL_RECEDE] = (recede / own).clamp(0.0, 1.0);
            limits[g][CAL_REST] = rest / own;
            limits[g][CAL_RECEDE_MARK] = (recede_mark + change * limits[g][CAL_RECEDE]) / own;
            for kind in 0..CALENDAR {
                beyond[base + CALENDAR * (g - 1) + kind] = limits[g][kind];
            }
        }
        let mut calendar_closed = vec![false; months + 1];
        let mut series: Vec<Vec<Series>> = channels.iter().map(|&(channel, ..)| {
            let ratio = pmfs[channel].ratio();
            beyond.iter().map(|&value| Series::new(ratio, value)).collect()
        }).collect();
        let per_position = channels.iter().map(|&(channel, ..)| pmfs[channel].work()).sum::<usize>()
            .saturating_mul(8 + 2 * nodes * (nodes + 1) + 9 * months * (months + 1)).saturating_add(tables);
        let (mut mark_scale, mut time_scale) = (0.0_f64, 0.0_f64);
        let mut values = vec![0.0; tables];
        // An in-flight window whose tables have fallen below precision: it
        // is zero from there on and holds no further position.
        let mut closed = vec![false; nodes + 1];
        // (T, I) of each serving channel at the current position.
        let mut tails = vec![[0.0_f64; 2]; channels.len()];
        let mut x: i64 = 0;
        loop {
            x = x.checked_add(1).ok_or("queue continuation position overflow")?;
            work.charge(per_position)?;
            reserve_solver_items::<f64>(work, series.len().saturating_mul(3 * tables))?;
            let (mut fill, mut mark, mut seconds, mut rest, mut receded) = (0.0, 0.0, 0.0, resting_seconds, 0.0);
            for (at, (&(channel, mass, mass_carried, mass_seconds), tables)) in channels.iter().zip(&series).enumerate() {
                let pmf = &pmfs[channel];
                let impact = &impacts[channel];
                let tail = [quantity_laws[channel].point_tail(x), impact.tail(x)];
                tails[at] = tail;
                let w = &tables[FILL];
                let passed = [pmf.convolve(w, x, x - 1)?, impact.convolve(w, x, x - 1)?];
                let reached = tail[0] + passed[0];
                fill += mass * reached;
                mark += mass * (tail[1] + passed[1]) + mass_carried * reached + mass * pmf.convolve(&tables[MARK], x, x - 1)?;
                seconds += mass_seconds * reached + mass * pmf.convolve(&tables[FILL_SECONDS], x, x - 1)?;
                rest += mass * pmf.convolve(&tables[REST_SECONDS], x, x - 1)?;
                // (· ∗ R)(x) with R = share (1 − W): the measure below x less its convolution with W.
                receded += share * (mass * (totals[at] - tail[1] - passed[1]) + mass_carried * (1.0 - tail[0] - passed[0]))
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
                    let impact = &impacts[channel];
                    let (direct, by_node) = &serve[g][at];
                    within += direct[0] * tails[at][0];
                    within_mark += direct[0] * tails[at][1] + direct[1] * tails[at][0];
                    for (node, masses) in by_node.iter().enumerate().skip(1).take(g) {
                        if masses.iter().all(|&mass| mass == 0.0) {
                            continue;
                        }
                        let (k, k_mark) = (&tables[WINDOWS + 2 * (node - 1)], &tables[WINDOWS + 2 * (node - 1) + 1]);
                        let passed = pmf.convolve(k, x, x - 1)?;
                        within += masses[0] * passed;
                        within_mark += masses[0] * impact.convolve(k, x, x - 1)? + masses[1] * passed
                            + masses[0] * pmf.convolve(k_mark, x, x - 1)?;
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
            for g in 1..=months {
                let index = |kind: usize| base + CALENDAR * (g - 1) + kind;
                if calendar_closed[g] {
                    for kind in 0..CALENDAR {
                        values[index(kind)] = beyond[index(kind)];
                    }
                    continue;
                }
                let node = &calendar_nodes[g - 1];
                let (mut fill, mut mark, mut rest) = (0.0, 0.0, node.seconds);
                let (mut improve, mut recede, mut recede_mark) = (node.improve, node.recede, node.recede_mark);
                for (at, (&(channel, ..), held)) in channels.iter().zip(&series).enumerate() {
                    let pmf = &pmfs[channel];
                    let impact = &impacts[channel];
                    let direct = node.serve_direct[at];
                    fill += direct[0] * tails[at][0];
                    mark += direct[0] * tails[at][1] + direct[1] * tails[at][0];
                    for h in 1..=g {
                        let [mass, carried] = node.serve[at][h];
                        if mass == 0.0 && carried == 0.0 {
                            continue;
                        }
                        let table = |kind: usize| &held[base + CALENDAR * (h - 1) + kind];
                        let reached = pmf.convolve(table(CAL_FILL), x, x - 1)?;
                        fill += mass * reached;
                        mark += mass * (impact.convolve(table(CAL_FILL), x, x - 1)? + pmf.convolve(table(CAL_MARK), x, x - 1)?)
                            + carried * reached;
                        rest += mass * pmf.convolve(table(CAL_REST), x, x - 1)?;
                        improve += mass * pmf.convolve(table(CAL_IMPROVE), x, x - 1)?;
                        let receded = pmf.convolve(table(CAL_RECEDE), x, x - 1)?;
                        recede += mass * receded;
                        recede_mark += mass * (impact.convolve(table(CAL_RECEDE), x, x - 1)?
                            + pmf.convolve(table(CAL_RECEDE_MARK), x, x - 1)?) + carried * receded;
                    }
                }
                for h in 1..g {
                    let (mass, change) = node.leave[h];
                    let earlier = |kind: usize| values[base + CALENDAR * (h - 1) + kind];
                    fill += mass * earlier(CAL_FILL);
                    mark += mass * earlier(CAL_MARK) + change * earlier(CAL_FILL);
                    rest += mass * earlier(CAL_REST);
                    improve += mass * earlier(CAL_IMPROVE);
                    recede += mass * earlier(CAL_RECEDE);
                    recede_mark += mass * earlier(CAL_RECEDE_MARK) + change * earlier(CAL_RECEDE);
                }
                let (mass, change) = node.leave[g];
                let own = 1.0 - mass;
                let fill = (fill / own).clamp(0.0, 1.0);
                let recede = (recede / own).clamp(0.0, 1.0);
                values[index(CAL_FILL)] = fill;
                values[index(CAL_MARK)] = (mark + change * fill) / own;
                values[index(CAL_REST)] = rest / own;
                values[index(CAL_IMPROVE)] = (improve / own).clamp(0.0, 1.0);
                values[index(CAL_RECEDE)] = recede;
                values[index(CAL_RECEDE_MARK)] = (recede_mark + change * recede) / own;
            }
            if values.iter().any(|value| !value.is_finite()) {
                return Err("Unknown: queue continuation is not finite".into());
            }
            for tables in &mut series {
                for (index, (table, &value)) in tables.iter_mut().zip(&values).enumerate() {
                    let open = if index < WINDOWS {
                        true
                    } else if index < base {
                        !closed[(index - WINDOWS) / 2 + 1]
                    } else {
                        !calendar_closed[(index - base) / CALENDAR + 1]
                    };
                    if open {
                        table.push(value);
                    }
                }
            }
            mark_scale = (0..tables).filter(|&table| precision(table) == Precision::Mark)
                .map(|table| (values[table] - beyond[table]).abs()).fold(mark_scale, f64::max);
            time_scale = time_scale.max(values[FILL_SECONDS]);
            if fill > 0.0 {
                longest_fill = longest_fill.max(values[FILL_SECONDS] / fill);
            }
            // D(∞) − D(x) = W(x) D(∞) and C_R(∞) − C_R(x) is of the order of
            // W(x) times the mark scale: once every probability is below
            // precision, every table is its limit to the same precision.
            let settled = (0..tables).all(|table| match precision(table) {
                Precision::Limit => true,
                Precision::Probability => values[table] <= f64::EPSILON,
                Precision::Seconds => values[table] <= f64::EPSILON * time_scale,
                Precision::Mark => (values[table] - beyond[table]).abs() <= f64::EPSILON * mark_scale.max(beyond[table].abs()),
            });
            if settled || channels.is_empty() {
                break;
            }
            for g in 1..=nodes {
                closed[g] = closed[g] || (values[WINDOWS + 2 * (g - 1)] <= f64::EPSILON
                    && values[WINDOWS + 2 * (g - 1) + 1].abs() <= f64::EPSILON * mark_scale);
            }
            // A calendar node whose lot law is its limit to precision: no
            // trade reaches the lot by v_g any more.
            for g in 1..=months {
                let index = |kind: usize| base + CALENDAR * (g - 1) + kind;
                let near = |kind: usize, scale: f64| (values[index(kind)] - beyond[index(kind)]).abs() <= f64::EPSILON * scale;
                calendar_closed[g] = calendar_closed[g] || (values[index(CAL_FILL)] <= f64::EPSILON
                    && values[index(CAL_MARK)].abs() <= f64::EPSILON * mark_scale
                    && near(CAL_IMPROVE, 1.0) && near(CAL_RECEDE, 1.0)
                    && near(CAL_RECEDE_MARK, mark_scale.max(beyond[index(CAL_RECEDE_MARK)].abs()))
                    && near(CAL_REST, time_scale.max(beyond[index(CAL_REST)])));
            }
            // The stopping rule is reachable only while a bin sum resolves
            // finer than what it waits for (`Series::resolution`). Past that
            // the table cannot be completed in binary64: reported, not run
            // until the work budget ends.
            // A rounding r of the bin sums holds a table at about
            // r (1 − p₀)/ω, the equation's own amplification.
            let unresolved = series.first().is_some_and(|tables| (0..tables.len()).any(|table| {
                let waits_for = match precision(table) {
                    Precision::Limit => return false,
                    Precision::Seconds => f64::EPSILON * time_scale,
                    Precision::Probability => f64::EPSILON,
                    Precision::Mark => f64::EPSILON * mark_scale,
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
            calendar_base: base,
        });
    }
    let [ask, bid]: [QueueContinuation; 2] = sides.try_into().map_err(|_| "queue continuation lost a side")?;
    let duration_seconds = duration_seconds.max(longest_fill);
    if !(duration_seconds.is_finite() && duration_seconds > 0.0) {
        return Err("Unknown: queue continuation duration is not finite".into());
    }
    Ok(QueueContinuationLaw { sides: [ask, bid], duration_seconds, windows, calendar: cal })
}

/// ⌈queue + lots⌉: the served volume at which lot `lots` of an order with
/// point queue `queue` ahead fills.
fn service_threshold(queue: f64, lots: i64) -> Result<i64> {
    let threshold = (queue + lots as f64).ceil();
    if !(threshold.is_finite() && threshold < i64::MAX as f64) {
        return Err("Unknown: point service threshold outside the quantity law".into());
    }
    Ok(threshold as i64)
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
    /// The calendar nodes of the reference's finite-horizon values, seconds
    /// after a quote's Post, increasing and positive: the continuation also
    /// holds each lot's law truncated at every one of them
    /// (`queue_continuation`, `ReferenceCycle::truncated`). Empty: no
    /// truncated law.
    pub calendar_seconds: Vec<f64>,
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
    /// The row's time support [lower, upper), seconds: its time bucket (the
    /// horizon itself for the row on which nothing happened).
    pub support_lower_seconds: f64,
    pub support_upper_seconds: f64,
    /// `PointPrice::change_ticks` and `carried_ticks` of the row.
    pub price_change_ticks: f64,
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
    /// The calendar nodes, seconds, increasing from 0 (no node).
    pub(super) calendar: Vec<f64>,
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
    /// Index of the first calendar table.
    calendar_base: usize,
}

/// One lot's Keep law truncated at a calendar node (`queue_continuation`):
/// A, C, D, E^I, E^R, C^R.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CalendarLot {
    pub fill: f64,
    pub mark: f64,
    pub rest_seconds: f64,
    pub improve: f64,
    pub recede: f64,
    pub recede_mark: f64,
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

    /// The lot at position x ≥ 1 truncated at calendar node `node` (node 0,
    /// the start, and position 0, a lot already filled, are all zero).
    pub(super) fn calendar(&self, node: usize, x: i64) -> CalendarLot {
        if node == 0 || x <= 0 {
            return CalendarLot::default();
        }
        let at = |kind: usize| self.value(self.calendar_base + CALENDAR * (node - 1) + kind, x);
        CalendarLot {
            fill: at(CAL_FILL),
            mark: at(CAL_MARK),
            rest_seconds: at(CAL_REST),
            improve: at(CAL_IMPROVE),
            recede: at(CAL_RECEDE),
            recede_mark: at(CAL_RECEDE_MARK),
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
    /// that quantity (the class mark of `impact` plus `carried`, ticks)
    /// carried into the later fill or receding end. `pmf` and `impact` are
    /// the channel's quantity law and its class-mark measure.
    pub(super) fn lot_after(
        &self, channel: usize, pmf: &ServicePmf, impact: &ServicePmf, carried: f64, x: i64,
    ) -> Result<ContinuationLot> {
        let tables = self.tables(channel)?;
        let w = &tables[FILL];
        let passed = [pmf.convolve(w, x, x - 1)?, impact.convolve(w, x, x - 1)?];
        let share = self.recede_share();
        // The measure of S < x, by the trade's price change.
        let below = (impact.tail(1) - impact.tail(x)) + carried * (pmf.tail(1) - pmf.tail(x));
        let change = passed[1] + carried * passed[0];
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
        &self, node: usize, channel: usize, pmf: &ServicePmf, impact: &ServicePmf, carried: f64, x: i64,
    ) -> Result<(f64, f64)> {
        let tables = self.tables(channel)?;
        let (k, k_mark) = (&tables[WINDOWS + 2 * (node - 1)], &tables[WINDOWS + 2 * (node - 1) + 1]);
        let passed = pmf.convolve(k, x, x - 1)?;
        Ok((passed, pmf.convolve(k_mark, x, x - 1)? + impact.convolve(k, x, x - 1)? + carried * passed))
    }

    /// Work of one `lot_after` or `window_after` with this quantity law.
    pub(super) fn work(pmf: &ServicePmf) -> usize {
        pmf.work().saturating_mul(6)
    }
}

impl QueueServiceLaw {
    pub fn validate(&self) -> Result<()> {
        let event_mass: f64 = self.events.iter().map(|row| row.probability).sum();
        if !super::model::is_sha256(&self.market_parameters_sha256)
            || !(self.expected_seconds.is_finite() && self.expected_seconds > 0.0)
            || !(self.in_flight_seconds.is_finite() && self.in_flight_seconds >= 0.0)
            || self.calendar_seconds.iter().any(|seconds| !(seconds.is_finite() && *seconds > 0.0))
            || self.calendar_seconds.windows(2).any(|pair| pair[0] >= pair[1])
            || !(event_mass <= 1.0 + self.events.len() as f64 * f64::EPSILON)
            || self.events.iter().any(|row| row.trade.is_some_and(|(aggressor, _)| !matches!(aggressor, -1 | 1))
                || row.shift.is_some_and(|(side, _)| !matches!(side, -1 | 1))
                || !(row.probability.is_finite() && row.probability >= 0.0)
                || !(row.elapsed_seconds.is_finite() && row.elapsed_seconds >= 0.0)
                || !(row.support_lower_seconds.is_finite() && row.support_lower_seconds >= 0.0
                    && row.support_lower_seconds <= row.elapsed_seconds)
                || !(row.support_upper_seconds.is_finite() && row.support_upper_seconds >= row.elapsed_seconds)
                || !row.price_change_ticks.is_finite() || !row.carried_ticks.is_finite())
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
    /// The cycle truncated at each calendar node of its queue service law
    /// (`QueueServiceLaw::calendar_seconds`), in node order.
    pub truncated: Vec<CycleTruncation>,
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
        ahead: Interval, origin: i64, fee: &super::reward::MakerFee, calendar_seconds: &[f64], work: &mut dyn SolverWork,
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
        let law = self.queue_service_law(clock.in_flight_seconds()?, calendar_seconds, work)?;
        let solved = self.queue_continuation(&law, work)?;
        let table = &solved.sides[usize::from(side > 0)];
        let alive = |seconds: f64| clock.standing(super::fill::Life::Cancelling, 0.0, seconds).map(|node| node.live);
        let flight = solved.in_flight(&clock.in_flight_knots()?, &alive, 0.0)?;
        work.charge(count.saturating_mul(flight.weights.len() + 4))?;
        reserve_solver_items::<f64>(work, count.saturating_mul(2))?;
        let u = self.money_per_lot_tick;
        let s = f64::from(side);
        let fee_per_lot = fee.per_lot(price).ok_or("Unknown: the maker fee of the reference quote has no exact value")?;
        let edge = s * u * (self.point_reference_ticks()? - price as f64) - fee_per_lot;
        // Over the whole cycle an accepted Post rests: its answer time only
        // delays the cycle's start, which the cycle does not carry.
        let live = accepted;
        let mut cycle = ReferenceCycle {
            side, reach: Vec::with_capacity(count), rest: Vec::with_capacity(count),
            profit: 0.0, requests: 1.0, capital_seconds: 0.0, seconds: 0.0,
            window_seconds: solved.duration_seconds + law.in_flight_seconds,
            truncated: Vec::new(),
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
        // The margin each lot adds over the one before it.
        let mut margins = Vec::with_capacity(count + 1);
        margins.push(0.0);
        let mut below = point_capital_money(contract, self.touch.margin_mark_atoms, price, origin.unsigned_abs())?;
        for j in 1..=lots {
            let capital = point_capital_money(contract, self.touch.margin_mark_atoms, price, origin.unsigned_abs() + j as u64)?;
            margins.push(capital - below);
            below = capital;
        }
        cycle.truncated = truncated_cycle(
            &solved, table, &clock, queue as i64, lots, live, edge, s * u, &margins, work,
        )?;
        if !(cycle.seconds.is_finite() && cycle.seconds > 0.0 && cycle.profit.is_finite() && cycle.capital_seconds.is_finite()) {
            return Err("Unknown: reference cycle is not finite or has no duration".into());
        }
        Ok(cycle)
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
///   (declared: at most one cell late). The Cancel flight then lasts until
///   the Cancel answer law answers (`alive`, its unanswered share for good).
///   After an improving change the order rests behind the touch and fills
///   nothing; after a receding change it is the best quote, its remaining
///   lots at the front positions 1, 2, … filled within θ seconds of the
///   change by the in-flight window law K_θ, K^C_θ (linear between the
///   published windows, held at the last one past it: declared, it leaves
///   out fills of a never-answered Cancel past the last window), and the
///   price change to such a fill is C^R through the change plus K^C after.
/// - Rejected Posts end the cycle at once with nothing filled; the Post's
///   own answer time is not carried (as in `reference_cycle`).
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
/// lots' fill probabilities. Declared: a receding change inside the
/// terminal flight of a Keep order stops its fills (the Keep law's own
/// end), where the order would rest at the front; the seconds of the
/// never-answered share are counted to the last answer step only.
#[allow(clippy::too_many_arguments)]
fn truncated_cycle(
    solved: &QueueContinuationLaw, table: &QueueContinuation, clock: &super::fill::CommandClock<'_>,
    queue: i64, lots: i64, live: f64, edge: f64, money_per_tick: f64, margins: &[f64],
    work: &mut dyn SolverWork,
) -> Result<Vec<CycleTruncation>> {
    let months = solved.calendar.len() - 1;
    if months == 0 {
        return Ok(Vec::new());
    }
    let count = usize::try_from(lots).map_err(|_| "reference cycle quantity overflow")?;
    work.charge(months.saturating_mul(months).saturating_mul(count + 2).saturating_mul(4))?;
    reserve_solver_items::<f64>(work, (months + 1).saturating_mul(count + 1).saturating_mul(8))?;
    let alive = |seconds: f64| clock.standing(super::fill::Life::Cancelling, 0.0, seconds).map(|node| node.live);
    let knots = clock.in_flight_knots()?;
    let windows = &solved.windows;
    let last = windows.len() - 1;
    // (K, K^C) of the front position i at flight time θ: linear between the
    // published windows, the last one past them; position 0 is filled.
    let window = |i: usize, theta: f64| -> (f64, f64) {
        if i == 0 {
            return (1.0, 0.0);
        }
        if last == 0 || theta <= 0.0 {
            return (0.0, 0.0);
        }
        if theta >= windows[last] {
            return table.window(last, i as i64);
        }
        let at = windows.partition_point(|&window| window <= theta) - 1;
        let low = if at == 0 { (0.0, 0.0) } else { table.window(at, i as i64) };
        let high = table.window(at + 1, i as i64);
        let share = (theta - windows[at]) / (windows[at + 1] - windows[at]);
        (low.0 + share * (high.0 - low.0), low.1 + share * (high.1 - low.1))
    };
    // The flight of θ seconds since the change, per front position i =
    // 0..=L (+1 a zero): answered K and K^C mixed over the answers by θ,
    // the same at θ for the unanswered mass, and ∫_0^θ alive(s) K_s(i) ds.
    // `later`, `later_mark` and `remaining` are the same flight carried on
    // to its answer: K and K^C mixed over the answers after θ (and the
    // unanswered share at the last window), and ∫_θ^{last answer} alive K.
    struct Flight {
        answered: Vec<f64>, answered_mark: Vec<f64>, open: Vec<f64>, open_mark: Vec<f64>, occupied: Vec<f64>, alive: f64,
        later: Vec<f64>, later_mark: Vec<f64>, remaining: Vec<f64>,
    }
    let flight = |theta: f64| -> Result<Flight> {
        let mut flight = Flight {
            answered: vec![0.0; count + 2], answered_mark: vec![0.0; count + 2],
            open: vec![0.0; count + 2], open_mark: vec![0.0; count + 2], occupied: vec![0.0; count + 2],
            alive: alive(theta)?,
            later: vec![0.0; count + 2], later_mark: vec![0.0; count + 2], remaining: vec![0.0; count + 2],
        };
        let mut previous = 1.0;
        for &knot in knots.iter().filter(|&&knot| knot >= 0.0 && knot <= theta) {
            let now = alive(knot)?.min(previous);
            let mass = previous - now;
            previous = now;
            if mass > 0.0 {
                for i in 0..=count {
                    let (k, k_mark) = window(i, knot);
                    flight.answered[i] += mass * k;
                    flight.answered_mark[i] += mass * k_mark;
                }
            }
        }
        for i in 0..=count {
            let (k, k_mark) = window(i, theta);
            flight.open[i] = flight.alive * k;
            flight.open_mark[i] = flight.alive * k_mark;
        }
        let mut previous = flight.alive;
        for &knot in knots.iter().filter(|&&knot| knot > theta) {
            let now = alive(knot)?.min(previous);
            let mass = previous - now;
            previous = now;
            if mass > 0.0 {
                for i in 0..=count {
                    let (k, k_mark) = window(i, knot);
                    flight.later[i] += mass * k;
                    flight.later_mark[i] += mass * k_mark;
                }
            }
        }
        for i in 0..=count {
            let (k, k_mark) = window(i, f64::INFINITY);
            flight.later[i] += previous * k;
            flight.later_mark[i] += previous * k_mark;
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
                flight.remaining[i] += weight * (window(i, a).0 + window(i, b).0);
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
                flight.occupied[i] += weight * (window(i, a).0 + window(i, b).0);
            }
        }
        Ok(flight)
    };
    let mut flights: std::collections::HashMap<u64, std::rc::Rc<Flight>> = std::collections::HashMap::new();
    let mut flight_at = |theta: f64| -> Result<std::rc::Rc<Flight>> {
        if let Some(found) = flights.get(&theta.to_bits()) {
            return Ok(std::rc::Rc::clone(found));
        }
        let made = std::rc::Rc::new(flight(theta)?);
        flights.insert(theta.to_bits(), std::rc::Rc::clone(&made));
        Ok(made)
    };
    // The Keep tables at every node and lot, lot 0 filled.
    let lots_at = |node: usize| -> Vec<CalendarLot> {
        (0..=count).map(|k| table.calendar(node, queue + k as i64)).collect()
    };
    let keep: Vec<Vec<CalendarLot>> = (0..=months).map(lots_at).collect();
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
    // Each lot's whole Keep law (no cut), for the share never answered.
    let whole: Vec<ContinuationLot> = (0..=count).map(|k| table.lot(queue + k as i64)).collect();
    let mut truncated = Vec::with_capacity(months);
    for g in 1..=months {
        let v = solved.calendar[g];
        let mut cut = CycleTruncation {
            seconds: v, running: vec![0.0; count + 1], ended: vec![0.0; count + 1],
            profit: 0.0, requests: 1.0, capital_seconds: 0.0, holding: vec![0.0; count + 1],
            terminal: vec![0.0; count + 1], terminal_profit: 0.0, terminal_requests: 0.0,
            terminal_capital_seconds: 0.0, terminal_holding: vec![0.0; count + 1],
        };
        cut.ended[0] += 1.0 - live;
        let at = &keep[g];
        let resting = |lot: &CalendarLot, k: usize| if k == 0 { 0.0 } else { 1.0 - lot.fill - lot.improve - lot.recede };
        for k in 0..count {
            cut.running[k] += live * (resting(&at[k + 1], k + 1) - resting(&at[k], k));
            cut.holding[k] += live * (at[k + 1].rest_seconds - at[k].rest_seconds);
        }
        cut.ended[count] += live * at[count].fill;
        for k in 1..=count {
            cut.profit += live * (at[k].fill * edge + money_per_tick * at[k].mark);
            cut.capital_seconds += live * margins[k] * at[k].rest_seconds;
        }
        cut.requests += live * (at[count].improve + at[count].recede);
        // The order resting under Keep at v: its Cancel is sent at v and the
        // lots keep filling by the Keep law until it is answered (declared:
        // a receding change in that flight stops the fills, as Keep does).
        // Lots fill in queue order, so the order resting at v with lot j
        // filled after the flight is B(x_L) − B(x_j) plus lot j's fills in
        // the flight.
        {
            let mut extra = vec![[0.0_f64; 3]; count + 1];
            for &(step, mass) in &answers {
                let later = keep_at(v + step);
                for j in 1..=count {
                    extra[j][0] += mass * (later[j].fill - at[j].fill);
                    extra[j][1] += mass * (later[j].mark - at[j].mark);
                    extra[j][2] += mass * (later[j].rest_seconds - at[j].rest_seconds);
                }
            }
            for j in 1..=count {
                extra[j][0] += never * (whole[j].fill - at[j].fill).max(0.0);
                extra[j][1] += never * (whole[j].mark - at[j].mark);
                extra[j][2] += never * (whole[j].rest_seconds - at[j].rest_seconds).max(0.0);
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
                cut.terminal_capital_seconds += live * margins[j] * extra[j][2];
            }
            for k in 0..count {
                cut.terminal_holding[k] += live * (extra[k + 1][2] - if k == 0 { 0.0 } else { extra[k][2] });
            }
        }
        // Changes by cell, each followed by its Cancel flight.
        for h in 1..=g {
            let (now, before) = (&keep[h], &keep[h - 1]);
            let flown = flight_at(v - solved.calendar[h])?;
            for j in 0..count {
                let step = |lot: fn(&CalendarLot) -> f64| (lot(&now[j + 1]) - lot(&now[j])) - (lot(&before[j + 1]) - lot(&before[j]));
                let improved = live * step(|lot| lot.improve);
                let receded = live * step(|lot| lot.recede);
                let receded_mark = live * step(|lot| lot.recede_mark);
                let unfilled_margin: f64 = margins[j + 1..].iter().sum();
                if improved != 0.0 {
                    cut.ended[j] += improved * (1.0 - flown.alive);
                    cut.running[j] += improved * flown.alive;
                    cut.holding[j] += improved * flown.occupied[0];
                    cut.capital_seconds += improved * unfilled_margin * flown.occupied[0];
                    // Its Cancel is already in flight: no new request.
                    cut.terminal[j] += improved * flown.alive;
                    cut.terminal_holding[j] += improved * flown.remaining[0];
                    cut.terminal_capital_seconds += improved * unfilled_margin * flown.remaining[0];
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
                        cut.ended[j + i] += receded * answered;
                        if i == remaining {
                            cut.ended[j + i] += receded * open;
                        } else {
                            cut.running[j + i] += receded * open;
                            cut.holding[j + i] += receded * (flown.occupied[i] - flown.occupied[i + 1]);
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
                        cut.terminal[j + i] += receded * after;
                        if i < remaining {
                            cut.terminal_holding[j + i] += receded * (flown.remaining[i] - flown.remaining[i + 1]);
                        }
                    }
                    for i in 1..=remaining {
                        let gained = flown.later[i] - flown.open[i];
                        cut.terminal_profit += receded * gained * edge
                            + money_per_tick * (receded_mark * gained + receded * (flown.later_mark[i] - flown.open_mark[i]));
                        cut.terminal_capital_seconds += receded * margins[j + i] * (flown.remaining[0] - flown.remaining[i]);
                    }
                    for i in 1..=remaining {
                        let filled = flown.answered[i] + flown.open[i];
                        let filled_mark = flown.answered_mark[i] + flown.open_mark[i];
                        cut.profit += receded * filled * edge + money_per_tick * (receded_mark * filled + receded * filled_mark);
                        cut.capital_seconds += receded * margins[j + i] * (flown.occupied[0] - flown.occupied[i]);
                    }
                }
            }
        }
        let terminal: f64 = cut.terminal.iter().sum();
        let running: f64 = cut.running.iter().sum();
        if !((terminal - running).abs() <= 1e-9 && cut.terminal_profit.is_finite() && cut.terminal_capital_seconds.is_finite()
            && cut.terminal.iter().chain(&cut.terminal_holding).all(|value| value.is_finite()))
        {
            return Err(format!("Unknown: terminal flight of the reference cycle at {v} s is not the running mass"));
        }
        let total: f64 = cut.running.iter().chain(&cut.ended).sum();
        if !(total.is_finite() && (total - 1.0).abs() <= 1e-9 && cut.profit.is_finite() && cut.capital_seconds.is_finite()
            && cut.running.iter().chain(&cut.ended).chain(&cut.holding).all(|value| value.is_finite()))
        {
            return Err(format!("Unknown: truncated reference cycle at {v} s is not one law (mass {total})"));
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
    /// Per channel, the point quantity law weighted by d_i(S) + ḡ_i(S)·e_i.
    /// The only place a class meets a quantity law: each lot of the law is
    /// read as the keyed quantity of `joint::response::ClassKey`, so the
    /// law weighted here and the key must describe the same quantity.
    impact: Vec<ServicePmf>,
}

impl PointPrices {
    /// None (Unknown) without a response published for this market law.
    fn new(input: &KernelInput<'_>, quantity_laws: &[AggregateQuantityLaw]) -> Option<Self> {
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
        let impact = quantity_laws.iter().enumerate().map(|(channel, law)| {
            let excitation = operator.excited(&response, channel, &beta).ok()?;
            source.class_of(channel, 1)?;
            Some(law.point_pmf().weighted(|lots| source.class_of(channel, lots)
                .map_or(0.0, |class| class.jump_ticks + class.excitation_strength * excitation)))
        }).collect::<Option<Vec<_>>>()?;
        base_ticks.is_finite().then(|| Self { response, beta, reference_ticks: mid_ticks + base_ticks, base_ticks, impact })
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
                // The mean over the quantity law: the measure at S ≥ 1.
                (carried, impact.tail(1) + carried)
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
            point_prices: PointPrices::new(input, &quantity_laws),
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
            point: PointRow { probability: survival, elapsed_seconds: horizon, price: None },
        });
        // The conditional price of every row at this cut's memory.
        if let Some(prices) = &self.point_prices {
            work.charge(rows.len().saturating_mul(prices.response.len()))?;
            for row in rows.iter_mut() {
                let price = prices.price(&self.memory_h, &input.touch, row, row.point.elapsed_seconds)?;
                row.point.price = Some(price);
            }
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
