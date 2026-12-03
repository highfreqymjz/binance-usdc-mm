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
use super::model::{ExecutionLaw, MarketLaw};
use crate::joint::control::OrderKey;
use super::reward::{ValueVector, validate_mixture_mass_iter};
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
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn queue_service_law(
        &mut self, in_flight_seconds: f64, removal: &super::model::QueueRemovalLaw, own_lots: i64,
        level_lots: [i64; 2], position_limits: [i64; 2], deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueServiceLaw>> {
        let removal = QueueContinuationRemoval {
            // `per_lot_second` is by bid (0), ask (1).
            per_lot_rates: [removal.per_lot_second[1], removal.per_lot_second[0]],
            ahead_odds: removal.ahead_odds,
            level_lots,
            own_lots,
            position_limits,
        };
        if let Some(law) = self.queue_law.as_ref()
            .filter(|law| law.in_flight_seconds == in_flight_seconds && law.removal == removal)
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
            continuation: SolvedContinuation::default(),
        };
        law.validate()?;
        self.solve_queue_continuation(&law, law.removal.position_limits, deadline, work)?;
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
        self.solve_queue_continuation(law, law.removal.position_limits, None, work)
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
        self.solve_queue_continuation(law, need, None, work)
    }

    fn solve_queue_continuation(
        &self, law: &QueueServiceLaw, need: [i64; 2], deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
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
        let solved = queue_continuation(
            &law.events, law.in_flight_seconds, &prices.branch_service, &prices.branch_impact, &removal, deadline, work,
        )?;
        let charged = budget.saturating_sub(work.remaining());
        static LAST_LOG_SECONDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now_seconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs());
        if now_seconds.saturating_sub(LAST_LOG_SECONDS.load(std::sync::atomic::Ordering::Relaxed)) >= 60 {
            LAST_LOG_SECONDS.store(now_seconds, std::sync::atomic::Ordering::Relaxed);
            eprintln!("queue continuation: positions ask {} bid {}, longest mean fill time {:.3} s, own-touch change per event ask {:?} bid {:?} (improve, recede), {} in-flight windows to {:.4} s, solve {:.2} ms, work {charged}",
                solved.sides[0].positions, solved.sides[1].positions, solved.fill_seconds,
                solved.sides[0].ends, solved.sides[1].ends, solved.windows.len() - 1, law.in_flight_seconds,
                started.elapsed().as_secs_f64() * 1e3);
        }
        Ok(law.continuation.install(std::sync::Arc::new(solved)))
    }

    /// Rows of the review: the work of one Wait law, and of reading the
    /// review once for a quote's cycle.
    pub(crate) fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// The work the queue continuation of `queue_service_law` charges, as
    /// an upper bound: every position up to the limits at the work of one
    /// position with every measure serving. None without the joint law.
    pub(crate) fn queue_continuation_work(&self, in_flight_seconds: f64, position_limits: [i64; 2]) -> Option<f64> {
        let prices = self.kernel.point_prices.as_ref()?;
        let nodes = if in_flight_seconds > 0.0 {
            1 + ARRIVAL_BOUNDARIES_NS.iter().filter(|&&ns| (ns as f64 / 1e9) < in_flight_seconds).count()
        } else {
            0
        };
        let measures: usize = prices.branch_service.iter().map(ServicePmf::work).sum();
        let per_position = measures.saturating_mul(10 + 3 * nodes).saturating_add(WINDOWS + 2 * nodes + nodes * nodes);
        Some(position_limits.iter().map(|limit| limit.max(&1)).sum::<i64>() as f64 * per_position as f64)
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
pub(super) const WINDOWS: usize = 6;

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
/// lot by a removal of own lots. A removal is a single-lot jump x → x − 1
/// that competes with the review step as two exponential clocks (rates
/// n(x) r(n(x)) and 1/τ̄, τ̄ the step's mean time; an equivalent-CTMC
/// statement of the step, final design §10): with g(x) = τ̄ n(x) r(n(x))
/// the next jump is a removal with probability
/// g/(1 + g) and a review step otherwise, and either lasts τ̄/(1 + g) in
/// expectation, the rows' own times scaled by 1/(1 + g). A removal carries
/// no price change of its own: the change accrues on the review rows.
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
fn queue_continuation(
    rows: &[QueueEventRow], in_flight_seconds: f64, pmfs: &[ServicePmf], impacts: &[ServicePmf],
    removal: &QueueContinuationRemoval, deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
) -> Result<QueueContinuationLaw> {
    if impacts.len() != pmfs.len() {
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
    let tables = WINDOWS + 2 * nodes;
    work.charge(rows.len().saturating_mul(2 * nodes))?;
    let mut longest_fill = 0.0_f64;
    let mut sides = Vec::with_capacity(2);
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
        // (measure, mass, mass × k, mass × time) of the serving trades that
        // keep the touch, and of those that end the order.
        let mut channels: Vec<(usize, f64, f64, f64)> = Vec::new();
        let mut ending: Vec<(usize, f64, f64, f64)> = Vec::new();
        let (mut idle_mark, mut idle_seconds) = (0.0, 0.0);
        let (mut improve, mut recede, mut recede_mark) = (0.0, 0.0, 0.0);
        for row in rows {
            if let Some(receding) = shifts(row) {
                if receding {
                    recede += row.probability;
                    recede_mark += row.probability * row.price_change_ticks;
                } else {
                    improve += row.probability;
                }
            } else if let Some((measure, ends)) = serves(row) {
                if measure >= pmfs.len() {
                    return Err("queue service measure outside the market law".into());
                }
                let list = if ends { &mut ending } else { &mut channels };
                let add = (row.probability, row.probability * row.carried_ticks, row.probability * row.elapsed_seconds);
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
                idle_seconds += row.probability * row.elapsed_seconds;
            }
        }
        // A serving trade of no ordinary quantity (S = 0) leaves the lot
        // where it is: it counts with the rows that leave it, with its marks.
        let (mut empty, mut empty_mark, mut empty_seconds) = (0.0, 0.0, 0.0);
        for &(measure, mass, carried, seconds) in &channels {
            let zero = pmfs[measure].zero();
            empty += mass * zero;
            empty_mark += mass * impacts[measure].zero() + carried * zero;
            empty_seconds += seconds * zero;
        }
        let (idle_mark, idle_seconds) = (idle_mark + empty_mark, idle_seconds + empty_seconds);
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
        // + M_R + Σ_e [π_e I_e(0) + κ_e].
        let receded_limit = (recede + ended) / terminal;
        let passing_mark = idle_mark + channels.iter()
            .map(|&(measure, mass, carried, _)| mass * impacts[measure].tail(1) + carried * (1.0 - pmfs[measure].zero())).sum::<f64>();
        let ending_mark: f64 = ending.iter().map(|&(measure, mass, carried, _)| mass * impacts[measure].tail(0) + carried).sum();
        let mut beyond = vec![0.0; tables];
        beyond[REST_SECONDS] = beyond_rest;
        beyond[RECEDE] = receded_limit;
        beyond[RECEDE_MARK] = (receded_limit * passing_mark + recede_mark + ending_mark) / terminal;
        // In-flight windows: per window g, the rows inside it by the window
        // their remaining time falls to. `leave[g][h]`: (mass, mass × change)
        // of the rows that leave the order where it is; `serve[g][measure]`:
        // their (mass, mass × k) in total and by remaining window. A Cancel
        // in flight leaves the order exposed whatever the touch does, except
        // that an improving own-side change puts it behind the touch, which
        // a same-price trade does not reach. Every serving trade serves it.
        let mut serving: Vec<usize> = channels.iter().chain(&ending).map(|entry| entry.0).collect();
        serving.sort_unstable();
        serving.dedup();
        let mut leave = vec![vec![(0.0_f64, 0.0_f64); nodes + 1]; nodes + 1];
        let mut serve = vec![vec![([0.0_f64; 2], vec![[0.0_f64; 2]; nodes + 1]); serving.len()]; nodes + 1];
        for g in 1..=nodes {
            for row in rows.iter().filter(|row| row.elapsed_seconds < windows[g] || row.elapsed_seconds == 0.0) {
                if shifts(row) == Some(false) {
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
                match serves(row) {
                    Some((measure, _)) => {
                        let at = serving.iter().position(|&entry| entry == measure).ok_or("queue window lost its serving measure")?;
                        let masses = [row.probability, row.probability * row.carried_ticks];
                        for (total, mass) in serve[g][at].0.iter_mut().zip(masses) {
                            *total += mass;
                        }
                        // S = 0 leaves the lot where it is.
                        let zero = pmfs[measure].zero();
                        let zero_mark = row.probability * impacts[measure].zero() + row.probability * row.carried_ticks * zero;
                        for (node, weight) in split {
                            for (total, mass) in serve[g][at].1[node].iter_mut().zip(masses) {
                                *total += weight * mass;
                            }
                            leave[g][node].0 += weight * row.probability * zero;
                            leave[g][node].1 += weight * zero_mark;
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
        // One copy of every table per serving measure, carrying its ratio.
        let mut series: Vec<Vec<Series>> = serving.iter().map(|&measure| {
            let ratio = pmfs[measure].ratio();
            beyond.iter().map(|&value| Series::new(ratio, value)).collect()
        }).collect();
        let at_of = |measure: usize| serving.iter().position(|&entry| entry == measure);
        let per_position = serving.iter().map(|&measure| pmfs[measure].work()).sum::<usize>()
            .saturating_mul(10 + 3 * nodes).saturating_add(tables.saturating_add(nodes * nodes));
        let side_index = usize::from(side > 0);
        let removal_rate = removal.per_lot_rates[side_index];
        let (odds, level) = (removal.ahead_odds, removal.level_lots[side_index]);
        let position_limit = removal.position_limits[side_index].max(1);
        let (mut mark_scale, mut time_scale) = (0.0_f64, 0.0_f64);
        let mut values = vec![0.0; tables];
        let mut before = vec![0.0; WINDOWS];
        let mut complete = true;
        // An in-flight window whose tables have fallen below precision: it
        // is zero from there on and holds no further position.
        let mut closed = vec![false; nodes + 1];
        // (T, I) of each serving measure at the current position.
        let mut tails = vec![[0.0_f64; 2]; serving.len()];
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
                .and_then(|()| reserve_solver_items::<f64>(work, series.len().saturating_mul(3 * tables)));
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
                tails[at] = [pmfs[measure].tail(x), impacts[measure].tail(x)];
            }
            // Removal, a single-lot jump x → x − 1 competing with the review
            // step: g(x) = τ̄ n r(n), n = max(x − Q̄, 0) the external lots
            // ahead, r(n) = ωκL/(ωn + L − n) the rate of each with
            // L = max(level, n) others at the level
            // (`QueueRemovalLaw::ahead_rate`): zero at x = 1.
            let ahead = (x - removal.own_lots).max(0) as f64;
            let others = (level as f64).max(ahead);
            let removals = if ahead > 0.0 {
                resting_seconds * ahead * removal_rate * odds * others / (odds * ahead + others - ahead)
            } else {
                0.0
            };
            let leave_mass = stay + removals;
            let (mut fill, mut mark, mut row_seconds, mut seconds, mut rest, mut receded, mut receded_mark) =
                (0.0, 0.0, 0.0, 0.0, resting_seconds, recede, recede_mark);
            for &(measure, mass, mass_carried, mass_seconds) in &channels {
                let at = at_of(measure).ok_or("queue continuation lost a serving measure")?;
                let (pmf, impact, tables) = (&pmfs[measure], &impacts[measure], &series[at]);
                let w = &tables[FILL];
                let r = &tables[RECEDE];
                let passed = [pmf.convolve(w, x, x - 1)?, impact.convolve(w, x, x - 1)?];
                let reached = tails[at][0] + passed[0];
                fill += mass * reached;
                mark += mass * (tails[at][1] + passed[1]) + mass_carried * reached + mass * pmf.convolve(&tables[MARK], x, x - 1)?;
                row_seconds += mass_seconds * reached;
                seconds += mass * pmf.convolve(&tables[FILL_SECONDS], x, x - 1)?;
                rest += mass * pmf.convolve(&tables[REST_SECONDS], x, x - 1)?;
                let moved = pmf.convolve(r, x, x - 1)?;
                receded += mass * moved;
                receded_mark += mass * impact.convolve(r, x, x - 1)? + mass_carried * moved
                    + mass * pmf.convolve(&tables[RECEDE_MARK], x, x - 1)?;
            }
            for &(measure, mass, mass_carried, mass_seconds) in &ending {
                let at = at_of(measure).ok_or("queue continuation lost an ending measure")?;
                let [reached, reached_mark] = tails[at];
                fill += mass * reached;
                mark += mass * reached_mark + mass_carried * reached;
                row_seconds += mass_seconds * reached;
                // Unfilled, the trade's own-side change ends the order.
                receded += mass * (1.0 - reached);
                receded_mark += mass * (impacts[measure].tail(0) - reached_mark) + mass_carried * (1.0 - reached);
            }
            let fill = ((fill + removals * before[FILL]) / leave_mass).clamp(0.0, 1.0);
            let r_value = ((receded + removals * before[RECEDE]) / leave_mass).clamp(0.0, 1.0);
            values[FILL] = fill;
            values[MARK] = (idle_mark * fill + mark + removals * before[MARK]) / leave_mass;
            values[FILL_SECONDS] = ((removals * resting_seconds * before[FILL] + idle_seconds * fill + row_seconds) / (1.0 + removals)
                + seconds + removals * before[FILL_SECONDS]) / leave_mass;
            values[REST_SECONDS] = (rest + removals * before[REST_SECONDS]) / leave_mass;
            values[RECEDE] = r_value;
            values[RECEDE_MARK] = (idle_mark * r_value + receded_mark + removals * before[RECEDE_MARK]) / leave_mass;
            // The convolutions of each window's tables at x, once per measure
            // and window: every longer window reads the same ones.
            let mut convolved = vec![vec![[0.0_f64; 3]; nodes + 1]; serving.len()];
            for (at, &measure) in serving.iter().enumerate() {
                let (pmf, impact, tables) = (&pmfs[measure], &impacts[measure], &series[at]);
                for node in 1..=nodes {
                    if serve.iter().skip(node).all(|by_window| by_window[at].1[node].iter().all(|&mass| mass == 0.0)) {
                        continue;
                    }
                    let (k, k_mark) = (&tables[WINDOWS + 2 * (node - 1)], &tables[WINDOWS + 2 * (node - 1) + 1]);
                    convolved[at][node] = [pmf.convolve(k, x, x - 1)?, impact.convolve(k, x, x - 1)?, pmf.convolve(k_mark, x, x - 1)?];
                }
            }
            for g in 1..=nodes {
                if closed[g] {
                    (values[WINDOWS + 2 * (g - 1)], values[WINDOWS + 2 * (g - 1) + 1]) = (0.0, 0.0);
                    continue;
                }
                let (mut within, mut within_mark) = (0.0, 0.0);
                for at in 0..serving.len() {
                    let (direct, by_node) = &serve[g][at];
                    within += direct[0] * tails[at][0];
                    within_mark += direct[0] * tails[at][1] + direct[1] * tails[at][0];
                    for (node, masses) in by_node.iter().enumerate().skip(1).take(g) {
                        if masses.iter().all(|&mass| mass == 0.0) {
                            continue;
                        }
                        let [passed, impacted, carried_mark] = convolved[at][node];
                        within += masses[0] * passed;
                        within_mark += masses[0] * (impacted + carried_mark) + masses[1] * passed;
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
            before.copy_from_slice(&values[..WINDOWS]);
            mark_scale = (0..tables).filter(|table| [MARK, RECEDE_MARK].contains(table) || (*table >= WINDOWS && (*table - WINDOWS) % 2 == 1))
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
            // rounding of their own scale. R and C_R are settled when they
            // are their limits to that precision.
            let amplification = stay / terminal;
            let totals: Option<&Vec<Series>> = series.first();
            let settled_probability = |table: usize| totals.is_none_or(|tables|
                values[table] * amplification <= f64::EPSILON * tables[table].total());
            let settled = removal_rate == 0.0 && (0..tables).all(|table| match table {
                REST_SECONDS => true,
                FILL => settled_probability(FILL),
                FILL_SECONDS => values[table] * amplification <= f64::EPSILON * time_scale,
                RECEDE => (values[table] - beyond[table]).abs() * amplification <= f64::EPSILON * beyond[table].max(f64::MIN_POSITIVE),
                table if table >= WINDOWS && (table - WINDOWS) % 2 == 0 => settled_probability(table),
                table => (values[table] - beyond[table]).abs() * amplification <= f64::EPSILON * mark_scale.max(beyond[table].abs()),
            });
            if settled || serving.is_empty() {
                break;
            }
            for g in 1..=nodes {
                closed[g] = closed[g] || (settled_probability(WINDOWS + 2 * (g - 1))
                    && values[WINDOWS + 2 * (g - 1) + 1].abs() * amplification <= f64::EPSILON * mark_scale);
            }
            // With removals a deep lot still advances, so the tables end
            // where the published law has to reach, or where the solver
            // budget does: past that they have no value (incomplete), not a
            // failed publication.
            if removal_rate > 0.0 && (x >= position_limit || work.remaining() < per_position.saturating_mul(2)) {
                complete = false;
                break;
            }
            // The stopping rule is reachable only while a bin sum resolves
            // finer than what it waits for (`Series::resolution`): a
            // rounding r of the bin sums holds a table at about
            // r (1 − p₀)/ω. Past that the deeper positions are not resolved:
            // only an order that needs one lacks its continuation.
            let unresolved = series.first().is_some_and(|tables| (0..tables.len()).any(|table| {
                let waits_for = match table {
                    REST_SECONDS | RECEDE | RECEDE_MARK => return false,
                    FILL_SECONDS => f64::EPSILON * time_scale,
                    FILL => f64::EPSILON * tables[FILL].total(),
                    table if table >= WINDOWS && (table - WINDOWS) % 2 == 0 => f64::EPSILON * tables[table].total(),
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
        sides.push(QueueContinuation {
            channels: serving.into_iter().zip(series).collect(),
            positions,
            complete,
            beyond,
            ends: [improve, recede + ended],
        });
    }
    let [ask, bid]: [QueueContinuation; 2] = sides.try_into().map_err(|_| "queue continuation lost a side")?;
    if !(longest_fill.is_finite() && longest_fill >= 0.0) {
        return Err("Unknown: queue continuation duration is not finite".into());
    }
    Ok(QueueContinuationLaw { sides: [ask, bid], fill_seconds: longest_fill, windows, ended_by_budget })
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
    pub(super) positions: usize,
    /// The tables reached their settled limit. Otherwise their sums stopped
    /// resolving the precision the stopping rule waits for at `positions`,
    /// and no position past it has a value.
    complete: bool,
    beyond: Vec<f64>,
    /// Mass per event of an own-side touch change: [improving, receding
    /// (the trades that move it included)].
    pub(super) ends: [f64; 2],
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

impl QueueContinuation {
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
        Ok((self.value(WINDOWS + 2 * (node - 1), x)?, self.value(WINDOWS + 2 * (node - 1) + 1, x)?))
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
            Ok(pmf.convolve(&tables[table], x, x - 1)? + pmf.zero() * tables[table].value(x))
        };
        let marked = |table: usize| -> Result<f64> {
            Ok(impact.convolve(&tables[table], x, x - 1)? + impact.zero() * tables[table].value(x))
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
        let (k, k_mark) = (&tables[WINDOWS + 2 * (node - 1)], &tables[WINDOWS + 2 * (node - 1) + 1]);
        let passed = pmf.convolve(k, x, x - 1)? + pmf.zero() * k.value(x);
        Ok((passed, pmf.convolve(k_mark, x, x - 1)? + pmf.zero() * k_mark.value(x)
            + impact.convolve(k, x, x - 1)? + impact.zero() * k.value(x) + carried * passed))
    }

    /// Work of one `lot_after` or `window_after` with this quantity law.
    pub(super) fn work(pmf: &ServicePmf) -> usize {
        pmf.work().saturating_mul(10)
    }
}

impl QueueServiceLaw {
    /// The live decision's reads of V below its clock under this law: its
    /// review's longest row, then a remainder's mean fill time
    /// (`QueueContinuationLaw::fill_seconds`) or a command's flight. None
    /// before the continuation is solved.
    pub fn read_window_seconds(&self) -> Option<f64> {
        let longest = self.events.iter().map(|row| row.support_upper_seconds).fold(0.0, f64::max);
        self.continuation.state().0.map(|solved| longest + solved.fill_seconds.max(self.in_flight_seconds))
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
    /// The live decision's reads of V below its clock (review, then a remainder's mean fill time or a command's flight), seconds.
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
        ahead: i64, origin: i64, fee: &super::reward::MakerFee, work: &mut dyn SolverWork,
    ) -> Result<ReferenceCycle> {
        use super::model::CommandOperation;
        let count = usize::try_from(lots).ok().filter(|&count| count > 0).ok_or("reference cycle has no quantity")?;
        if if side > 0 { price < self.touch.bid_ticks } else { price > self.touch.ask_ticks } {
            return Err("Unknown: the published continuation policy rests no order behind its own touch".into());
        }
        // The policy's Cancel flight needs the Cancel answer law
        // (`ExecutionLaw::confirmation_latency`, the Cancel points). Only
        // the mass of the receding end and the flight's seconds depend on
        // it; W, C, F, D do not.
        let latency = execution.confirmation_latency.as_ref()
            .ok_or("Unknown: no Cancel answer law (ExecutionLaw::confirmation_latency) for the continuation policy's Cancel flight")?;
        let rejection = point_post_rejection(execution)
            .ok_or("Unknown: no point Post rejection law before the first own attempt")?;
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
        let solved = self.queue_continuation_covering(&law, need, work)?;
        let table = &solved.sides[usize::from(side > 0)];
        let alive = |seconds: f64| latency.confirmed_point(CommandOperation::Cancel, seconds).map(|answered| 1.0 - answered)
            .ok_or_else(|| -> String { "Unknown: the Cancel answer law lacks a point".into() });
        let flight = solved.in_flight(&latency.in_flight_knots(), &alive, 0.0)?;
        work.charge(count.saturating_mul(flight.weights.len() + 4))?;
        reserve_solver_items::<f64>(work, count.saturating_mul(2))?;
        let u = self.money_per_lot_tick;
        let s = f64::from(side);
        let fee_per_lot = fee.per_lot(price).ok_or("Unknown: the maker fee of the reference quote has no exact value")?;
        let edge = s * u * (self.point_reference_ticks()? - price as f64) - fee_per_lot;
        let live = 1.0 - rejection;
        let mut cycle = ReferenceCycle {
            side, reach: Vec::with_capacity(count), rest: Vec::with_capacity(count),
            profit: 0.0, requests: 1.0, capital_seconds: 0.0, seconds: 0.0,
            // The live decision's reads below its clock: its review's
            // longest row, then a remainder's mean fill time or a command's
            // flight (`select::score_live_candidates`).
            window_seconds: law.events.iter().map(|row| row.support_upper_seconds).fold(0.0, f64::max)
                + solved.fill_seconds.max(law.in_flight_seconds),
        };
        let mut previous_capital = point_capital_money(contract, self.touch.margin_mark_atoms, price, origin.unsigned_abs())?;
        let mut unfilled = 1.0;
        for j in 1..=lots {
            let lot = table.lot(queue + j)?;
            // The Cancel flight at the front position j.
            let front = table.lot(j)?;
            let (mut flown, mut flown_mark) = (flight.unanswered * front.fill, flight.unanswered * front.mark);
            for (node, &weight) in flight.weights.iter().enumerate().skip(1) {
                let (fill, mark) = table.window(node, j)?;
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
        let point = row.point?;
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
                reserve_solver_items::<Fill>(work, fills.len())?;
                rows.push(StepRow {
                    event: EventTag::AggregateTrade { aggressor },
                    probability,
                    elapsed_seconds: elapsed,
                    time_support_seconds: Interval::new(a, b)?,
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
                    rows.push(StepRow {
                        event: EventTag::TouchShift { side, up },
                        probability: row_probability,
                        elapsed_seconds: elapsed,
                        time_support_seconds: Interval::new(a, b)?,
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
        let point_survival = self.point.as_ref()
            .map(|point| PointRow { probability: point.survival(horizon), elapsed_seconds: horizon, price: None });
        rows.push(StepRow {
            point: point_survival,
            event: EventTag::Horizon,
            probability: survival,
            elapsed_seconds: elapsed,
            time_support_seconds: elapsed,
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
